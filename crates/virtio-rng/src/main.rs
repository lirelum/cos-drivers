#![no_std]
#![no_main]

//! VirtIO random number generator driver. Every holder of its `RandomSource`
//! shares one device, and no two reads return the same bytes.

use cos_sdk::{
    CapHandle, DRIVER_SCHEMA_HASH, DeviceClient, Driver, IpcError, RANDOM_SOURCE_SCHEMA_HASH,
    RandomSource, dispatch_driver, dispatch_random_source, map_device_region,
};
use virtio_mmio::{
    DMA_PAGE_SIZE, Segment, VirtioDevice, dma_read_u8, dma_write_u8, dma_zero_page, dsb_sy,
};

const VIRTIO_DEV_ENTROPY: u32 = 4;
/// Bytes requested from the device at a time.
const CHUNK: usize = 256;

struct Rng {
    device: VirtioDevice,
    data_vaddr: usize,
    data_paddr: u64,
}

#[derive(Default)]
struct RngServer(Option<Rng>);

impl RandomSource for RngServer {
    fn random(&mut self, out: &mut [u8]) -> Result<u32, IpcError> {
        let rng = self.0.as_mut().ok_or(IpcError::Internal)?;
        let want = out.len().min(CHUNK);
        if want == 0 {
            return Err(IpcError::InvalidArg);
        }
        let written = rng.device.submit(&[Segment {
            paddr: rng.data_paddr,
            len: want as u32,
            device_writes: true,
        }])? as usize;
        if written == 0 || written > want {
            return Err(IpcError::Internal);
        }
        for (i, byte) in out[..written].iter_mut().enumerate() {
            *byte = dma_read_u8(rng.data_vaddr, i);
            // These bytes may become a key, so leave no copy behind.
            dma_write_u8(rng.data_vaddr, i, 0);
        }
        dsb_sy();
        Ok(written as u32)
    }
}

impl Driver for RngServer {
    fn attach(&mut self, device: CapHandle) -> Result<(), IpcError> {
        if self.0.is_some() {
            return Err(IpcError::Busy);
        }
        let mut device = DeviceClient::from_cap(device);
        let (registers, size) = map_device_region(device.registers()?)?;
        let (dma, dma_size) = map_device_region(device.dma()?)?;
        if dma_size < 2 * DMA_PAGE_SIZE {
            return Err(IpcError::InvalidArg);
        }
        let queue_paddr = device.dma_address(0)?;
        let data_paddr = device.dma_address(DMA_PAGE_SIZE as u64)?;
        dma_zero_page(dma + DMA_PAGE_SIZE);
        self.0 = Some(Rng {
            device: VirtioDevice::discover_and_init(
                VIRTIO_DEV_ENTROPY,
                registers,
                size,
                dma,
                queue_paddr,
            )?,
            data_vaddr: dma + DMA_PAGE_SIZE,
            data_paddr,
        });
        Ok(())
    }
}

fn rng_main() -> ! {
    cos_std::serve_object!(RngServer::default(), {
        RANDOM_SOURCE_SCHEMA_HASH => dispatch_random_source,
        DRIVER_SCHEMA_HASH, grant = true => dispatch_driver,
    })
}

cos_std::object_entry!(rng_main);
