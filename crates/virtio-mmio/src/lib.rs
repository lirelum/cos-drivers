#![no_std]

//! VirtIO MMIO v2 transport with one queue and one request at a time.

use core::arch::asm;
use core::ptr;

use cos_sdk::IpcError;

// VirtIO MMIO v2 constants (VirtIO 1.2 §4.2.2)
const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_MMIO_VERSION_MODERN: u32 = 2;
const VIRTIO_MMIO_STRIDE: usize = 0x200;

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
pub const REG_CONFIG: usize = 0x100;

const STATUS_ACKNOWLEDGE: u32 = 1;
const STATUS_DRIVER: u32 = 2;
const STATUS_DRIVER_OK: u32 = 4;
const STATUS_FEATURES_OK: u32 = 8;

const VRING_DESC_F_NEXT: u16 = 1;
const VRING_DESC_F_WRITE: u16 = 2;

const QUEUE_SIZE: u16 = 16;
pub const DMA_PAGE_SIZE: usize = 0x1000;

// Layout inside the queue page: desc[16] at 0x000, avail at 0x100, used at 0x200.
const DESC_OFF: usize = 0x000;
const AVAIL_OFF: usize = 0x100;
const USED_OFF: usize = 0x200;

#[inline]
pub fn dsb_sy() {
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
pub fn dma_write_u8(base: usize, offset: usize, val: u8) {
    unsafe { ptr::write_volatile((base + offset) as *mut u8, val) }
}

#[inline]
pub fn dma_read_u8(base: usize, offset: usize) -> u8 {
    unsafe { ptr::read_volatile((base + offset) as *const u8) }
}

#[inline]
fn dma_read_u32(base: usize, offset: usize) -> u32 {
    unsafe { ptr::read_volatile((base + offset) as *const u32) }
}

#[inline]
pub fn dma_write_u16(base: usize, offset: usize, val: u16) {
    unsafe { ptr::write_volatile((base + offset) as *mut u16, val) }
}

#[inline]
pub fn dma_read_u16(base: usize, offset: usize) -> u16 {
    unsafe { ptr::read_volatile((base + offset) as *const u16) }
}

#[inline]
pub fn dma_write_u32(base: usize, offset: usize, val: u32) {
    unsafe { ptr::write_volatile((base + offset) as *mut u32, val) }
}

#[inline]
pub fn dma_write_u64(base: usize, offset: usize, val: u64) {
    unsafe { ptr::write_volatile((base + offset) as *mut u64, val) }
}

pub fn dma_zero_page(base: usize) {
    let mut off = 0usize;
    while off < DMA_PAGE_SIZE {
        dma_write_u64(base, off, 0);
        off += 8;
    }
    dsb_sy();
}

/// One memory range in a request.
#[derive(Copy, Clone)]
pub struct Segment {
    pub paddr: u64,
    pub len: u32,
    /// The device writes this range, rather than reading it.
    pub device_writes: bool,
}

/// A live device and its queue 0, which fills one DMA page.
pub struct VirtioDevice {
    mmio_base: usize,
    queue_vaddr: usize,
    avail_idx: u16,
    last_used_idx: u16,
}

impl VirtioDevice {
    /// Find the first device of type `device_id` in the mapped registers and
    /// start it.
    pub fn discover_and_init(
        device_id: u32,
        mmio_vaddr: usize,
        mmio_size: usize,
        queue_vaddr: usize,
        queue_paddr: u64,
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
                && mmio_read32(base, REG_DEVICE_ID) == device_id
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

        dma_zero_page(queue_vaddr);

        let desc_paddr = queue_paddr + DESC_OFF as u64;
        let avail_paddr = queue_paddr + AVAIL_OFF as u64;
        let used_paddr = queue_paddr + USED_OFF as u64;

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

        Ok(Self {
            mmio_base: base,
            queue_vaddr,
            avail_idx: 0,
            last_used_idx: 0,
        })
    }

    pub fn read_config32(&self, offset: usize) -> u32 {
        mmio_read32(self.mmio_base, REG_CONFIG + offset)
    }

    /// Submit one request and wait for it. Returns the number of bytes that the
    /// device says it wrote.
    pub fn submit(&mut self, segments: &[Segment]) -> Result<u32, IpcError> {
        if segments.is_empty() || segments.len() > QUEUE_SIZE as usize {
            return Err(IpcError::InvalidArg);
        }
        for (i, segment) in segments.iter().enumerate() {
            let last = i + 1 == segments.len();
            let mut flags = if last { 0 } else { VRING_DESC_F_NEXT };
            if segment.device_writes {
                flags |= VRING_DESC_F_WRITE;
            }
            let off = DESC_OFF + i * 16;
            dma_write_u64(self.queue_vaddr, off, segment.paddr);
            dma_write_u32(self.queue_vaddr, off + 8, segment.len);
            dma_write_u16(self.queue_vaddr, off + 12, flags);
            let next = if last { 0 } else { i as u16 + 1 };
            dma_write_u16(self.queue_vaddr, off + 14, next);
        }

        let ring_slot = (self.avail_idx % QUEUE_SIZE) as usize;
        dma_write_u16(self.queue_vaddr, AVAIL_OFF + 4 + ring_slot * 2, 0);
        dsb_sy();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        dma_write_u16(self.queue_vaddr, AVAIL_OFF + 2, self.avail_idx);
        dsb_sy();

        mmio_write32(self.mmio_base, REG_QUEUE_NOTIFY, 0);

        let used_slot = (self.last_used_idx % QUEUE_SIZE) as usize;
        loop {
            dsb_sy();
            let used_idx = dma_read_u16(self.queue_vaddr, USED_OFF + 2);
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
        Ok(dma_read_u32(
            self.queue_vaddr,
            USED_OFF + 4 + used_slot * 8 + 4,
        ))
    }
}
