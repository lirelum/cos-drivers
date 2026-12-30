#![no_std]
#![no_main]

//! The VirtIO MMIO v2 driver serves synchronous sector I/O over shared buffers.
//! The owner mints a `BlockFactory`, which opens a `BlockDevice` for each client.

mod device;

use cos_sdk::{
    BLOCK_DEVICE_SCHEMA_HASH, BLOCK_FACTORY_SCHEMA_HASH, BlockDevice, BlockFactory, CAP_NONE,
    CapHandle, DRIVER_SCHEMA_HASH, DeviceClient, Driver, FacetTable, IpcError, MAX_INLINE_PAYLOAD,
    OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, OwnerFacet, SECTOR_SIZE, SchemaHash, buffer_map,
    buffer_unmap, dispatch_block_device, dispatch_block_factory, dispatch_driver,
    dispatch_owner_facet, drop_cap, map_device_region, mint_facet, recv_raw, reply_recv_raw,
    self_info,
};
use device::{MAX_CHUNK_SECTORS, VirtioBlkDevice};

/// The device puts its queue in the first DMA page and its data in the second.
const PAGE: usize = 0x1000;

const FACET_OWNER: u32 = 1;
const FACET_FACTORY: u32 = 2;
const FACET_BLOCK_DEVICE: u32 = 3;
const FACET_DRIVER: u32 = 4;

// Clients share one badge for each interface, so opening more takes no space.
const BADGE_FACTORY: u64 = OWNER_FACET_BADGE + 1;
const BADGE_BLOCK_DEVICE: u64 = OWNER_FACET_BADGE + 2;
const BADGE_DRIVER: u64 = OWNER_FACET_BADGE + 3;

enum Operation {
    Read,
    Write,
}

struct VirtioBlkServer {
    self_ep: CapHandle,
    dev: Option<VirtioBlkDevice>,
    facets: FacetTable<4>,
}

impl VirtioBlkServer {
    fn transfer(
        &mut self,
        operation: Operation,
        start_sector: u64,
        sector_count: u32,
        buf_cap: CapHandle,
    ) -> Result<u32, IpcError> {
        if buf_cap == CAP_NONE || sector_count == 0 {
            return Err(IpcError::InvalidArg);
        }
        let dev = self.dev.as_mut().ok_or(IpcError::Internal)?;
        let end = start_sector
            .checked_add(sector_count as u64)
            .ok_or(IpcError::InvalidArg)?;
        if end > dev.capacity_sectors() {
            return Err(IpcError::InvalidArg);
        }
        let total_bytes = (sector_count as usize)
            .checked_mul(SECTOR_SIZE)
            .ok_or(IpcError::InvalidArg)?;

        // A disk read writes to the caller's buffer. A write only reads it.
        let (vaddr, mapped_size) = buffer_map(buf_cap, matches!(operation, Operation::Read))?;
        let result = if mapped_size < total_bytes {
            Err(IpcError::BufferTooSmall)
        } else {
            const CHUNK_BYTES: usize = MAX_CHUNK_SECTORS * SECTOR_SIZE;
            let sectors = (start_sector..end).step_by(MAX_CHUNK_SECTORS);
            // SAFETY: the mapping covers the entire transfer. Only disk reads
            // use a writable mapping, and both slices expire before unmapping.
            match operation {
                Operation::Read => {
                    let dst =
                        unsafe { core::slice::from_raw_parts_mut(vaddr as *mut u8, total_bytes) };
                    sectors
                        .zip(dst.chunks_mut(CHUNK_BYTES))
                        .try_for_each(|(sector, chunk)| dev.read_chunk(sector, chunk))
                }
                Operation::Write => {
                    let src =
                        unsafe { core::slice::from_raw_parts(vaddr as *const u8, total_bytes) };
                    sectors
                        .zip(src.chunks(CHUNK_BYTES))
                        .try_for_each(|(sector, chunk)| dev.write_chunk(sector, chunk))
                }
            }
        };
        let _ = buffer_unmap(vaddr);
        result.map(|()| sector_count)
    }
}

impl OwnerFacet for VirtioBlkServer {
    fn mint_facet(&mut self, schema_hash: SchemaHash, _config: u64) -> Result<CapHandle, IpcError> {
        if schema_hash == DRIVER_SCHEMA_HASH {
            return mint_facet(self.self_ep, BADGE_DRIVER, true);
        }
        if schema_hash != BLOCK_FACTORY_SCHEMA_HASH {
            return Err(IpcError::InterfaceMismatch);
        }
        mint_facet(self.self_ep, BADGE_FACTORY, false)
    }

    fn interface_count(&mut self) -> Result<u32, IpcError> {
        Ok(3)
    }

    fn interface_at(&mut self, index: u32) -> Result<SchemaHash, IpcError> {
        match index {
            0 => Ok(BLOCK_FACTORY_SCHEMA_HASH),
            1 => Ok(BLOCK_DEVICE_SCHEMA_HASH),
            2 => Ok(DRIVER_SCHEMA_HASH),
            _ => Err(IpcError::InvalidArg),
        }
    }
}

impl BlockFactory for VirtioBlkServer {
    fn open_device(&mut self) -> Result<CapHandle, IpcError> {
        // BlockDevice methods accept incoming `Buffer` capabilities, so grant = true.
        mint_facet(self.self_ep, BADGE_BLOCK_DEVICE, true)
    }
}

impl BlockDevice for VirtioBlkServer {
    fn capacity_sectors(&mut self) -> Result<u64, IpcError> {
        Ok(self
            .dev
            .as_ref()
            .ok_or(IpcError::Internal)?
            .capacity_sectors())
    }

    fn read_sectors(
        &mut self,
        start_sector: u64,
        sector_count: u32,
        buf_cap: CapHandle,
    ) -> Result<u32, IpcError> {
        self.transfer(Operation::Read, start_sector, sector_count, buf_cap)
    }

    fn write_sectors(
        &mut self,
        start_sector: u64,
        sector_count: u32,
        buf_cap: CapHandle,
    ) -> Result<u32, IpcError> {
        self.transfer(Operation::Write, start_sector, sector_count, buf_cap)
    }
}

impl Driver for VirtioBlkServer {
    fn attach(&mut self, device: CapHandle) -> Result<(), IpcError> {
        if self.dev.is_some() {
            return Err(IpcError::Busy);
        }
        let mut device = DeviceClient::from_cap(device);
        let (registers, size) = map_device_region(device.registers()?)?;
        let (dma, dma_size) = map_device_region(device.dma()?)?;
        if dma_size < 2 * PAGE {
            return Err(IpcError::InvalidArg);
        }
        self.dev = Some(VirtioBlkDevice::discover_and_init(
            registers,
            size,
            dma,
            device.dma_address(0)?,
            dma + PAGE,
            device.dma_address(PAGE as u64)?,
        )?);
        Ok(())
    }
}

fn virtio_blk_main() {
    let self_ep = self_info().self_endpoint;
    let mut facets = FacetTable::new();
    for (badge, schema, kind) in [
        (OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, FACET_OWNER),
        (BADGE_FACTORY, BLOCK_FACTORY_SCHEMA_HASH, FACET_FACTORY),
        (
            BADGE_BLOCK_DEVICE,
            BLOCK_DEVICE_SCHEMA_HASH,
            FACET_BLOCK_DEVICE,
        ),
        (BADGE_DRIVER, DRIVER_SCHEMA_HASH, FACET_DRIVER),
    ] {
        let _ = facets.insert_fixed(badge, schema, kind, 0);
    }

    let mut server = VirtioBlkServer {
        self_ep,
        dev: None,
        facets,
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
                        FACET_DRIVER => dispatch_driver(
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
        let (send_len, sent_cap) = res.unwrap_or((0, CAP_NONE));
        req = reply_recv_raw(self_ep, res, &reply_buf[..send_len], &mut req_buf);
        if sent_cap != CAP_NONE {
            let _ = drop_cap(sent_cap);
        }
    }
}

cos_sdk::entry!(virtio_blk_main);
