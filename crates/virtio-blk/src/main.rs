#![no_std]
#![no_main]

//! VirtIO MMIO v2 block driver object (zero seL4 dependencies).
//!
//! Runs isolated in its own VSpace with the VirtIO MMIO pages mapped at
//! `self_info().mmio_vaddr` and two uncached 4 KiB DMA pages mapped at
//! `self_info().dma0_vaddr` (virtqueue rings) and `self_info().dma1_vaddr`
//! (request header, status byte, and 2 KiB bounce buffer).
//!
//! Exposes:
//! - `OwnerFacet` (badge 1) to mint `BlockFactory`
//! - `BlockFactory` to mint independently badged `BlockDevice` client caps
//! - `BlockDevice` for synchronous sector I/O backed by cross-VSpace `Buffer`s

use core::arch::asm;
use core::ptr;

use cos_sdk::{
    BLOCK_DEVICE_SCHEMA_HASH, BLOCK_FACTORY_SCHEMA_HASH, BlockDevice, BlockFactory, CAP_NONE,
    CapHandle, FacetTable, IpcError, MAX_INLINE_PAYLOAD, OWNER_FACET_BADGE,
    OWNER_FACET_SCHEMA_HASH, OwnerFacet, SECTOR_SIZE, SchemaHash, buffer_map, buffer_unmap,
    dispatch_block_device, dispatch_block_factory, dispatch_owner_facet, drop_cap, mint_facet,
    recv_raw, reply_recv_raw, self_info,
};

const FACET_OWNER: u32 = 1;
const FACET_FACTORY: u32 = 2;
const FACET_BLOCK_DEVICE: u32 = 3;

// VirtIO MMIO v2 constants (VirtIO 1.2 §4.2.2)
const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION_MODERN: u32 = 2;
const VIRTIO_MMIO_STRIDE: usize = 0x200;
const VIRTIO_DEV_BLOCK: u32 = 2;

const REG_MAGIC: usize = 0x000;
const REG_VERSION: usize = 0x004;
const REG_DEVICE_ID: usize = 0x008;
const REG_DEVICE_FEATURES: usize = 0x010;
const REG_DEVICE_FEATURES_SEL: usize = 0x014;
const REG_DRIVER_FEATURES: usize = 0x020;
const REG_DRIVER_FEATURES_SEL: usize = 0x024;
const REG_QUEUE_SEL: usize = 0x030;
const REG_QUEUE_NUM_MAX: usize = 0x034;
const REG_QUEUE_NUM: usize = 0x038;
const REG_QUEUE_READY: usize = 0x044;
const REG_QUEUE_NOTIFY: usize = 0x050;
const REG_INTERRUPT_STATUS: usize = 0x060;
const REG_INTERRUPT_ACK: usize = 0x064;
const REG_STATUS: usize = 0x070;
const REG_QUEUE_DESC_LOW: usize = 0x080;
const REG_QUEUE_DESC_HIGH: usize = 0x084;
const REG_QUEUE_DRIVER_LOW: usize = 0x090;
const REG_QUEUE_DRIVER_HIGH: usize = 0x094;
const REG_QUEUE_DEVICE_LOW: usize = 0x0a0;
const REG_QUEUE_DEVICE_HIGH: usize = 0x0a4;
const REG_CONFIG: usize = 0x100;

const STATUS_ACKNOWLEDGE: u32 = 1;
const STATUS_DRIVER: u32 = 2;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FEATURES_OK: u32 = 8;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_S_OK: u8 = 0;

const QUEUE_SIZE: u16 = 16;
const DMA_PAGE_SIZE: usize = 0x1000;

// Layout inside `dma0` (all naturally aligned):
// - desc[16]:  16 * 16 = 256 bytes at 0x000
// - avail:     6 + 2 * 16 = 38 bytes at 0x100
// - used:      6 + 8 * 16 = 134 bytes at 0x200
const DESC_OFF: usize = 0x000;
const AVAIL_OFF: usize = 0x100;
const USED_OFF: usize = 0x200;

// Layout inside `dma1`:
// - header:    16 bytes at 0x000 (type: u32, reserved: u32, sector: u64)
// - status:    1 byte at 0x010
// - data:      4 * 512 = 2048 bytes at 0x200
const REQ_HDR_OFF: usize = 0x000;
const REQ_STATUS_OFF: usize = 0x010;
const REQ_DATA_OFF: usize = 0x200;
const MAX_CHUNK_SECTORS: usize = 4;

#[inline]
fn dsb_sy() {
    unsafe {
        asm!("dsb sy", options(nostack, preserves_flags));
    }
}

#[inline]
fn mmio_read32(base: usize, offset: usize) -> u32 {
    unsafe { ptr::read_volatile((base + offset) as *const u32) }
}

#[inline]
fn mmio_write32(base: usize, offset: usize, val: u32) {
    unsafe { ptr::write_volatile((base + offset) as *mut u32, val) }
}

#[inline]
fn dma_write_u8(base: usize, offset: usize, val: u8) {
    unsafe { ptr::write_volatile((base + offset) as *mut u8, val) }
}

#[inline]
fn dma_read_u8(base: usize, offset: usize) -> u8 {
    unsafe { ptr::read_volatile((base + offset) as *const u8) }
}

#[inline]
fn dma_write_u16(base: usize, offset: usize, val: u16) {
    unsafe { ptr::write_volatile((base + offset) as *mut u16, val) }
}

#[inline]
fn dma_read_u16(base: usize, offset: usize) -> u16 {
    unsafe { ptr::read_volatile((base + offset) as *const u16) }
}

#[inline]
fn dma_write_u32(base: usize, offset: usize, val: u32) {
    unsafe { ptr::write_volatile((base + offset) as *mut u32, val) }
}

#[inline]
fn dma_write_u64(base: usize, offset: usize, val: u64) {
    unsafe { ptr::write_volatile((base + offset) as *mut u64, val) }
}

fn dma_zero_page(base: usize) {
    let mut off = 0usize;
    while off < DMA_PAGE_SIZE {
        dma_write_u64(base, off, 0);
        off += 8;
    }
    dsb_sy();
}

struct VirtioBlkDevice {
    mmio_base: usize,
    dma0_vaddr: usize,
    dma1_vaddr: usize,
    dma1_paddr: u64,
    capacity_sectors: u64,
    avail_idx: u16,
    last_used_idx: u16,
}

impl VirtioBlkDevice {
    fn discover_and_init(
        mmio_vaddr: usize,
        mmio_size: usize,
        dma0_vaddr: usize,
        dma0_paddr: u64,
        dma1_vaddr: usize,
        dma1_paddr: u64,
    ) -> Result<Self, IpcError> {
        let mut found_base: Option<usize> = None;
        for slot in 0..32usize {
            let off = slot * VIRTIO_MMIO_STRIDE;
            if off + VIRTIO_MMIO_STRIDE > mmio_size {
                break;
            }
            let base = mmio_vaddr + off;
            let magic = mmio_read32(base, REG_MAGIC);
            let version = mmio_read32(base, REG_VERSION);
            let device_id = mmio_read32(base, REG_DEVICE_ID);
            if magic == VIRTIO_MMIO_MAGIC
                && version == VIRTIO_MMIO_VERSION_MODERN
                && device_id == VIRTIO_DEV_BLOCK
            {
                found_base = Some(base);
                break;
            }
        }

        let base = found_base.ok_or(IpcError::NotFound)?;

        // 1. Reset device.
        mmio_write32(base, REG_STATUS, 0);
        dsb_sy();
        while mmio_read32(base, REG_STATUS) != 0 {
            core::hint::spin_loop();
        }

        // 2. Acknowledge and declare driver presence.
        mmio_write32(base, REG_STATUS, STATUS_ACKNOWLEDGE);
        mmio_write32(base, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        // 3. Negotiate minimal modern feature set (VIRTIO_F_VERSION_1 = bit 32).
        mmio_write32(base, REG_DEVICE_FEATURES_SEL, 0);
        let _f0 = mmio_read32(base, REG_DEVICE_FEATURES);
        mmio_write32(base, REG_DEVICE_FEATURES_SEL, 1);
        let f1 = mmio_read32(base, REG_DEVICE_FEATURES);
        if (f1 & 1) == 0 {
            return Err(IpcError::Internal);
        }
        mmio_write32(base, REG_DRIVER_FEATURES_SEL, 0);
        mmio_write32(base, REG_DRIVER_FEATURES, 0);
        mmio_write32(base, REG_DRIVER_FEATURES_SEL, 1);
        mmio_write32(base, REG_DRIVER_FEATURES, 1);

        // 4. Confirm features.
        let status_features = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
        mmio_write32(base, REG_STATUS, status_features);
        if (mmio_read32(base, REG_STATUS) & STATUS_FEATURES_OK) == 0 {
            return Err(IpcError::Internal);
        }

        // 5. Configure virtqueue 0.
        mmio_write32(base, REG_QUEUE_SEL, 0);
        if mmio_read32(base, REG_QUEUE_READY) != 0 {
            return Err(IpcError::Internal);
        }
        let max_q = mmio_read32(base, REG_QUEUE_NUM_MAX);
        if max_q < QUEUE_SIZE as u32 {
            return Err(IpcError::Internal);
        }
        mmio_write32(base, REG_QUEUE_NUM, QUEUE_SIZE as u32);

        dma_zero_page(dma0_vaddr);
        dma_zero_page(dma1_vaddr);

        let desc_paddr = dma0_paddr + DESC_OFF as u64;
        let avail_paddr = dma0_paddr + AVAIL_OFF as u64;
        let used_paddr = dma0_paddr + USED_OFF as u64;

        mmio_write32(base, REG_QUEUE_DESC_LOW, desc_paddr as u32);
        mmio_write32(base, REG_QUEUE_DESC_HIGH, (desc_paddr >> 32) as u32);
        mmio_write32(base, REG_QUEUE_DRIVER_LOW, avail_paddr as u32);
        mmio_write32(base, REG_QUEUE_DRIVER_HIGH, (avail_paddr >> 32) as u32);
        mmio_write32(base, REG_QUEUE_DEVICE_LOW, used_paddr as u32);
        mmio_write32(base, REG_QUEUE_DEVICE_HIGH, (used_paddr >> 32) as u32);

        mmio_write32(base, REG_QUEUE_READY, 1);

        // 6. Mark driver live.
        mmio_write32(base, REG_STATUS, status_features | STATUS_DRIVER_OK);
        dsb_sy();

        let cap_lo = mmio_read32(base, REG_CONFIG) as u64;
        let cap_hi = mmio_read32(base, REG_CONFIG + 4) as u64;
        let capacity_sectors = cap_lo | (cap_hi << 32);

        Ok(Self {
            mmio_base: base,
            dma0_vaddr,
            dma1_vaddr,
            dma1_paddr,
            capacity_sectors,
            avail_idx: 0,
            last_used_idx: 0,
        })
    }

    fn write_desc(&self, idx: usize, addr: u64, len: u32, flags: u16, next: u16) {
        let off = DESC_OFF + idx * 16;
        dma_write_u64(self.dma0_vaddr, off, addr);
        dma_write_u32(self.dma0_vaddr, off + 8, len);
        dma_write_u16(self.dma0_vaddr, off + 12, flags);
        dma_write_u16(self.dma0_vaddr, off + 14, next);
    }

    fn submit_request(&mut self, is_write: bool, sector: u64, byte_len: usize) -> Result<(), IpcError> {
        let req_type = if is_write {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        };

        // Populate header and sentinel status byte in `dma1` using volatile writes.
        dma_write_u32(self.dma1_vaddr, REQ_HDR_OFF, req_type);
        dma_write_u32(self.dma1_vaddr, REQ_HDR_OFF + 4, 0);
        dma_write_u64(self.dma1_vaddr, REQ_HDR_OFF + 8, sector);
        dma_write_u8(self.dma1_vaddr, REQ_STATUS_OFF, 0xFF);

        // Build 3-descriptor chain: header -> data -> status.
        self.write_desc(0, self.dma1_paddr + REQ_HDR_OFF as u64, 16, VRING_DESC_F_NEXT, 1);
        let data_flags = if is_write {
            VRING_DESC_F_NEXT
        } else {
            VRING_DESC_F_NEXT | VRING_DESC_F_WRITE
        };
        self.write_desc(
            1,
            self.dma1_paddr + REQ_DATA_OFF as u64,
            byte_len as u32,
            data_flags,
            2,
        );
        self.write_desc(
            2,
            self.dma1_paddr + REQ_STATUS_OFF as u64,
            1,
            VRING_DESC_F_WRITE,
            0,
        );

        let ring_slot = (self.avail_idx % QUEUE_SIZE) as usize;
        dma_write_u16(self.dma0_vaddr, AVAIL_OFF + 4 + ring_slot * 2, 0);
        dsb_sy();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        dma_write_u16(self.dma0_vaddr, AVAIL_OFF + 2, self.avail_idx);
        dsb_sy();

        // Kick queue 0.
        mmio_write32(self.mmio_base, REG_QUEUE_NOTIFY, 0);

        // Poll used ring until device completes the request.
        loop {
            dsb_sy();
            let used_idx = dma_read_u16(self.dma0_vaddr, USED_OFF + 2);
            if used_idx != self.last_used_idx {
                self.last_used_idx = self.last_used_idx.wrapping_add(1);
                break;
            }
            core::hint::spin_loop();
        }
        dsb_sy();

        let intr = mmio_read32(self.mmio_base, REG_INTERRUPT_STATUS);
        if intr != 0 {
            mmio_write32(self.mmio_base, REG_INTERRUPT_ACK, intr);
        }

        let status = dma_read_u8(self.dma1_vaddr, REQ_STATUS_OFF);
        if status != VIRTIO_BLK_S_OK {
            return Err(IpcError::Internal);
        }
        Ok(())
    }

    fn read_chunk(&mut self, start_sector: u64, dst: &mut [u8]) -> Result<(), IpcError> {
        self.submit_request(false, start_sector, dst.len())?;
        for (i, b) in dst.iter_mut().enumerate() {
            *b = dma_read_u8(self.dma1_vaddr, REQ_DATA_OFF + i);
        }
        Ok(())
    }

    fn write_chunk(&mut self, start_sector: u64, src: &[u8]) -> Result<(), IpcError> {
        for (i, &b) in src.iter().enumerate() {
            dma_write_u8(self.dma1_vaddr, REQ_DATA_OFF + i, b);
        }
        dsb_sy();
        self.submit_request(true, start_sector, src.len())
    }
}

struct VirtioBlkServer {
    self_ep: CapHandle,
    dev: Option<VirtioBlkDevice>,
    facets: FacetTable<32>,
    next_client_id: u64,
}

impl VirtioBlkServer {
    fn validate_range(&self, start_sector: u64, sector_count: u32) -> Result<usize, IpcError> {
        if sector_count == 0 {
            return Err(IpcError::InvalidArg);
        }
        let dev = self.dev.as_ref().ok_or(IpcError::Internal)?;
        let end = start_sector
            .checked_add(sector_count as u64)
            .ok_or(IpcError::InvalidArg)?;
        if end > dev.capacity_sectors {
            return Err(IpcError::InvalidArg);
        }
        (sector_count as usize)
            .checked_mul(SECTOR_SIZE)
            .ok_or(IpcError::InvalidArg)
    }
}

impl OwnerFacet for VirtioBlkServer {
    fn mint_facet(&mut self, schema_hash: SchemaHash, _config: u64) -> Result<CapHandle, IpcError> {
        if schema_hash != BLOCK_FACTORY_SCHEMA_HASH {
            return Err(IpcError::InterfaceMismatch);
        }
        let badge = self
            .facets
            .allocate(BLOCK_FACTORY_SCHEMA_HASH, FACET_FACTORY, 0)?;
        // BlockFactory::open_device takes no incoming caps.
        mint_facet(self.self_ep, badge, false)
    }

    fn interface_count(&mut self) -> Result<u32, IpcError> {
        Ok(2)
    }

    fn interface_at(&mut self, index: u32) -> Result<SchemaHash, IpcError> {
        match index {
            0 => Ok(BLOCK_FACTORY_SCHEMA_HASH),
            1 => Ok(BLOCK_DEVICE_SCHEMA_HASH),
            _ => Err(IpcError::InvalidArg),
        }
    }
}

impl BlockFactory for VirtioBlkServer {
    fn open_device(&mut self) -> Result<CapHandle, IpcError> {
        let client_id = self.next_client_id;
        self.next_client_id += 1;
        let badge =
            self.facets
                .allocate(BLOCK_DEVICE_SCHEMA_HASH, FACET_BLOCK_DEVICE, client_id)?;
        // BlockDevice methods accept incoming `Buffer` capabilities, so grant = true.
        mint_facet(self.self_ep, badge, true)
    }
}

impl BlockDevice for VirtioBlkServer {
    fn capacity_sectors(&mut self) -> Result<u64, IpcError> {
        Ok(self.dev.as_ref().ok_or(IpcError::Internal)?.capacity_sectors)
    }

    fn read_sectors(
        &mut self,
        start_sector: u64,
        sector_count: u32,
        buf_cap: CapHandle,
    ) -> Result<u32, IpcError> {
        if buf_cap == CAP_NONE {
            return Err(IpcError::InvalidArg);
        }
        let total_bytes = match self.validate_range(start_sector, sector_count) {
            Ok(n) => n,
            Err(e) => {
                let _ = drop_cap(buf_cap);
                return Err(e);
            }
        };

        let (vaddr, mapped_size) = match buffer_map(buf_cap, true) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = drop_cap(buf_cap);
                return Err(e);
            }
        };

        let res = if mapped_size < total_bytes {
            Err(IpcError::BufferTooSmall)
        } else if let Some(dev) = self.dev.as_mut() {
            let dst = unsafe { core::slice::from_raw_parts_mut(vaddr as *mut u8, total_bytes) };
            let mut rem_sectors = sector_count as usize;
            let mut cur_sector = start_sector;
            let mut offset = 0usize;
            let mut io_res = Ok(sector_count);
            while rem_sectors > 0 {
                let chunk_sectors = rem_sectors.min(MAX_CHUNK_SECTORS);
                let chunk_bytes = chunk_sectors * SECTOR_SIZE;
                if let Err(e) = dev.read_chunk(cur_sector, &mut dst[offset..offset + chunk_bytes]) {
                    io_res = Err(e);
                    break;
                }
                cur_sector += chunk_sectors as u64;
                offset += chunk_bytes;
                rem_sectors -= chunk_sectors;
            }
            io_res
        } else {
            Err(IpcError::Internal)
        };

        let _ = buffer_unmap(vaddr);
        let _ = drop_cap(buf_cap);
        res
    }

    fn write_sectors(
        &mut self,
        start_sector: u64,
        sector_count: u32,
        buf_cap: CapHandle,
    ) -> Result<u32, IpcError> {
        if buf_cap == CAP_NONE {
            return Err(IpcError::InvalidArg);
        }
        let total_bytes = match self.validate_range(start_sector, sector_count) {
            Ok(n) => n,
            Err(e) => {
                let _ = drop_cap(buf_cap);
                return Err(e);
            }
        };

        let (vaddr, mapped_size) = match buffer_map(buf_cap, false) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = drop_cap(buf_cap);
                return Err(e);
            }
        };

        let res = if mapped_size < total_bytes {
            Err(IpcError::BufferTooSmall)
        } else if let Some(dev) = self.dev.as_mut() {
            let src = unsafe { core::slice::from_raw_parts(vaddr as *const u8, total_bytes) };
            let mut rem_sectors = sector_count as usize;
            let mut cur_sector = start_sector;
            let mut offset = 0usize;
            let mut io_res = Ok(sector_count);
            while rem_sectors > 0 {
                let chunk_sectors = rem_sectors.min(MAX_CHUNK_SECTORS);
                let chunk_bytes = chunk_sectors * SECTOR_SIZE;
                if let Err(e) = dev.write_chunk(cur_sector, &src[offset..offset + chunk_bytes]) {
                    io_res = Err(e);
                    break;
                }
                cur_sector += chunk_sectors as u64;
                offset += chunk_bytes;
                rem_sectors -= chunk_sectors;
            }
            io_res
        } else {
            Err(IpcError::Internal)
        };

        let _ = buffer_unmap(vaddr);
        let _ = drop_cap(buf_cap);
        res
    }
}

fn virtio_blk_main() {
    let info = self_info();
    let self_ep = info.self_endpoint;
    let mut facets = FacetTable::new();
    let _ = facets.insert_fixed(OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, FACET_OWNER, 0);

    let dev = VirtioBlkDevice::discover_and_init(
        info.mmio_vaddr as usize,
        info.mmio_size as usize,
        info.dma0_vaddr as usize,
        info.dma0_paddr,
        info.dma1_vaddr as usize,
        info.dma1_paddr,
    )
    .ok();

    let mut server = VirtioBlkServer {
        self_ep,
        dev,
        facets,
        next_client_id: 1,
    };

    let mut req_buf = [0u8; MAX_INLINE_PAYLOAD];
    let mut reply_buf = [0u8; MAX_INLINE_PAYLOAD];
    let mut req = recv_raw(self_ep, &mut req_buf);

    loop {
        let res = if req.error != IpcError::Ok as u32 {
            Err(IpcError::from_u32(req.error))
        } else {
            match server.facets.lookup(req.badge, req.schema_hash()) {
                Ok(entry) => {
                    let payload = &req_buf[..req.payload_len as usize];
                    match entry.kind {
                        FACET_OWNER => dispatch_owner_facet(
                            &mut server,
                            req.method_id,
                            payload,
                            req.recv_cap,
                            &mut reply_buf,
                        ),
                        FACET_FACTORY => dispatch_block_factory(
                            &mut server,
                            req.method_id,
                            payload,
                            req.recv_cap,
                            &mut reply_buf,
                        ),
                        FACET_BLOCK_DEVICE => dispatch_block_device(
                            &mut server,
                            req.method_id,
                            payload,
                            req.recv_cap,
                            &mut reply_buf,
                        ),
                        _ => Err(IpcError::InterfaceMismatch),
                    }
                }
                Err(e) => Err(e),
            }
        };

        let send_len = match &res {
            Ok((n, _)) => *n,
            Err(_) => 0,
        };
        req = reply_recv_raw(self_ep, res, &reply_buf[..send_len], &mut req_buf);
    }
}

cos_sdk::entry!(virtio_blk_main);
