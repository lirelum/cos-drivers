//! VirtIO MMIO v2 block device hardware transport (single-outstanding-request).

use core::arch::asm;
use core::ptr;

use cos_sdk::IpcError;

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

// Layout inside `dma0`: desc[16] at 0x000, avail at 0x100, used at 0x200.
const DESC_OFF: usize = 0x000;
const AVAIL_OFF: usize = 0x100;
const USED_OFF: usize = 0x200;

// Layout inside `dma1`: header at 0x000, status at 0x010, bounce buffer at 0x200.
const REQ_HDR_OFF: usize = 0x000;
const REQ_STATUS_OFF: usize = 0x010;
const REQ_DATA_OFF: usize = 0x200;
pub const MAX_CHUNK_SECTORS: usize = 4;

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

pub struct VirtioBlkDevice {
    mmio_base: usize,
    dma0_vaddr: usize,
    dma1_vaddr: usize,
    dma1_paddr: u64,
    capacity_sectors: u64,
    avail_idx: u16,
    last_used_idx: u16,
}

impl VirtioBlkDevice {
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    pub fn discover_and_init(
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
            if mmio_read32(base, REG_MAGIC) == VIRTIO_MMIO_MAGIC
                && mmio_read32(base, REG_VERSION) == VIRTIO_MMIO_VERSION_MODERN
                && mmio_read32(base, REG_DEVICE_ID) == VIRTIO_DEV_BLOCK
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
        let _ = mmio_read32(base, REG_DEVICE_FEATURES);
        mmio_write32(base, REG_DEVICE_FEATURES_SEL, 1);
        if (mmio_read32(base, REG_DEVICE_FEATURES) & 1) == 0 {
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
        if mmio_read32(base, REG_QUEUE_READY) != 0
            || mmio_read32(base, REG_QUEUE_NUM_MAX) < QUEUE_SIZE as u32
        {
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

        Ok(Self {
            mmio_base: base,
            dma0_vaddr,
            dma1_vaddr,
            dma1_paddr,
            capacity_sectors: cap_lo | (cap_hi << 32),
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

    fn submit_request(
        &mut self,
        is_write: bool,
        sector: u64,
        byte_len: usize,
    ) -> Result<(), IpcError> {
        let req_type = if is_write {
            VIRTIO_BLK_T_OUT
        } else {
            VIRTIO_BLK_T_IN
        };

        dma_write_u32(self.dma1_vaddr, REQ_HDR_OFF, req_type);
        dma_write_u32(self.dma1_vaddr, REQ_HDR_OFF + 4, 0);
        dma_write_u64(self.dma1_vaddr, REQ_HDR_OFF + 8, sector);
        dma_write_u8(self.dma1_vaddr, REQ_STATUS_OFF, 0xFF);

        // 3-descriptor chain: header -> data -> status.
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

        mmio_write32(self.mmio_base, REG_QUEUE_NOTIFY, 0);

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

        if dma_read_u8(self.dma1_vaddr, REQ_STATUS_OFF) != VIRTIO_BLK_S_OK {
            return Err(IpcError::Internal);
        }
        Ok(())
    }

    pub fn read_chunk(&mut self, start_sector: u64, dst: &mut [u8]) -> Result<(), IpcError> {
        self.submit_request(false, start_sector, dst.len())?;
        for (i, b) in dst.iter_mut().enumerate() {
            *b = dma_read_u8(self.dma1_vaddr, REQ_DATA_OFF + i);
        }
        Ok(())
    }

    pub fn write_chunk(&mut self, start_sector: u64, src: &[u8]) -> Result<(), IpcError> {
        for (i, &b) in src.iter().enumerate() {
            dma_write_u8(self.dma1_vaddr, REQ_DATA_OFF + i, b);
        }
        dsb_sy();
        self.submit_request(true, start_sector, src.len())
    }
}
