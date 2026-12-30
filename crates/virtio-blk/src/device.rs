//! VirtIO block requests: a header, up to four sectors of data, and a status byte.

use cos_sdk::IpcError;
use virtio_mmio::{
    Segment, VirtioDevice, dma_read_u8, dma_write_u8, dma_write_u32, dma_write_u64, dma_zero_page,
    dsb_sy,
};

const VIRTIO_DEV_BLOCK: u32 = 2;
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_S_OK: u8 = 0;

// Layout inside the data page: header at 0x000, status at 0x010, bounce buffer at 0x200.
const REQ_HDR_OFF: usize = 0x000;
const REQ_STATUS_OFF: usize = 0x010;
const REQ_DATA_OFF: usize = 0x200;
pub const MAX_CHUNK_SECTORS: usize = 4;

pub struct VirtioBlkDevice {
    device: VirtioDevice,
    dma1_vaddr: usize,
    dma1_paddr: u64,
    capacity_sectors: u64,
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
        let device = VirtioDevice::discover_and_init(
            VIRTIO_DEV_BLOCK,
            mmio_vaddr,
            mmio_size,
            dma0_vaddr,
            dma0_paddr,
        )?;
        dma_zero_page(dma1_vaddr);
        let capacity_sectors =
            device.read_config32(0) as u64 | ((device.read_config32(4) as u64) << 32);
        Ok(Self {
            device,
            dma1_vaddr,
            dma1_paddr,
            capacity_sectors,
        })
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

        let segment = |offset: usize, len: usize, device_writes| Segment {
            paddr: self.dma1_paddr + offset as u64,
            len: len as u32,
            device_writes,
        };
        self.device.submit(&[
            segment(REQ_HDR_OFF, 16, false),
            segment(REQ_DATA_OFF, byte_len, !is_write),
            segment(REQ_STATUS_OFF, 1, true),
        ])?;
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
