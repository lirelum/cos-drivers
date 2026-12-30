#![no_std]
#![no_main]

//! VirtIO MMIO v2 block driver object (zero seL4 dependencies).
//!
//! Exposes:
//! - `OwnerFacet` (badge 1) to mint `BlockFactory`
//! - `BlockFactory` to mint independently badged `BlockDevice` client caps
//! - `BlockDevice` for synchronous sector I/O backed by cross-VSpace `Buffer`s

mod device;

use cos_sdk::{
    BLOCK_DEVICE_SCHEMA_HASH, BLOCK_FACTORY_SCHEMA_HASH, BlockDevice, BlockFactory, CAP_NONE,
    CapHandle, FacetTable, IpcError, MAX_INLINE_PAYLOAD, OWNER_FACET_BADGE,
    OWNER_FACET_SCHEMA_HASH, OwnerFacet, SECTOR_SIZE, SchemaHash, buffer_map, buffer_unmap,
    dispatch_block_device, dispatch_block_factory, dispatch_owner_facet, drop_cap, mint_facet,
    recv_raw, reply_recv_raw, self_info,
};
use device::{MAX_CHUNK_SECTORS, VirtioBlkDevice};

const FACET_OWNER: u32 = 1;
const FACET_FACTORY: u32 = 2;
const FACET_BLOCK_DEVICE: u32 = 3;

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
        if end > dev.capacity_sectors() {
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
        Ok(self.dev.as_ref().ok_or(IpcError::Internal)?.capacity_sectors())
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
        let total_bytes = self.validate_range(start_sector, sector_count)?;
        let (vaddr, mapped_size) = buffer_map(buf_cap, true)?;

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
        let total_bytes = self.validate_range(start_sector, sector_count)?;
        let (vaddr, mapped_size) = buffer_map(buf_cap, false)?;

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
        res
    }
}

fn virtio_blk_main() {
    let info = self_info();
    let self_ep = info.self_endpoint;
    let mut facets = FacetTable::new();
    let _ = facets.insert_fixed(OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, FACET_OWNER, 0);

    let dev_info = substrate_abi::device_info();
    let dev = VirtioBlkDevice::discover_and_init(
        dev_info.mmio_vaddr as usize,
        dev_info.mmio_size as usize,
        dev_info.dma0_vaddr as usize,
        dev_info.dma0_paddr,
        dev_info.dma1_vaddr as usize,
        dev_info.dma1_paddr,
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

        if req.recv_cap != CAP_NONE {
            let _ = drop_cap(req.recv_cap);
        }
        let (send_len, sent_cap) = match &res {
            Ok((n, c)) => (*n, *c),
            Err(_) => (0, CAP_NONE),
        };
        req = reply_recv_raw(self_ep, res, &reply_buf[..send_len], &mut req_buf);
        if sent_cap != CAP_NONE {
            let _ = drop_cap(sent_cap);
        }
    }
}

cos_sdk::entry!(virtio_blk_main);
