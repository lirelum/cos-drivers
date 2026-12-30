#![no_std]
#![no_main]

//! PL011 UART driver. `Driver::attach` maps the registers of the device it is
//! given.
//!
//! The owner mints a `SerialFactory`, which opens a `ByteSink` for output and a
//! `ByteSource` for input. The driver expands LF to CRLF on output. Input is
//! raw, and reading returns `WouldBlock` when nothing has arrived. All readers
//! take from the same input, so only one object should hold a `ByteSource`.

use core::ptr;

use cos_sdk::{
    BYTE_SINK_SCHEMA_HASH, BYTE_SOURCE_SCHEMA_HASH, ByteSink, ByteSource, CAP_NONE, CapHandle,
    DRIVER_SCHEMA_HASH, DeviceClient, Driver, FacetTable, IpcError, MAX_INLINE_PAYLOAD,
    OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, OwnerFacet, SERIAL_FACTORY_SCHEMA_HASH, SchemaHash,
    SerialFactory, dispatch_byte_sink, dispatch_byte_source, dispatch_driver, dispatch_owner_facet,
    dispatch_serial_factory, drop_cap, erase, map_device_region, mint_facet, recv_raw,
    reply_recv_raw, self_info,
};

const FACET_OWNER: u32 = 1;
const FACET_FACTORY: u32 = 2;
const FACET_BYTE_SINK: u32 = 3;
const FACET_DRIVER: u32 = 4;
const FACET_BYTE_SOURCE: u32 = 5;

// Clients share one badge for each interface, so opening more takes no space.
const BADGE_FACTORY: u64 = OWNER_FACET_BADGE + 1;
const BADGE_BYTE_SINK: u64 = OWNER_FACET_BADGE + 2;
const BADGE_DRIVER: u64 = OWNER_FACET_BADGE + 3;
const BADGE_BYTE_SOURCE: u64 = OWNER_FACET_BADGE + 4;

const PL011_DR_OFFSET: usize = 0x000;
const PL011_FR_OFFSET: usize = 0x018;
const PL011_FR_RXFE: u32 = 1 << 4;
const PL011_FR_TXFF: u32 = 1 << 5;
const PL011_LCRH_OFFSET: usize = 0x02C;
const PL011_LCRH_8N1_FIFO: u32 = 0b111 << 4;
const PL011_CR_OFFSET: usize = 0x030;
const PL011_CR_ENABLE: u32 = 1 | 1 << 8 | 1 << 9; // UART, transmit, receive

struct Pl011Uart {
    base: usize,
}

impl Pl011Uart {
    fn new(base: usize) -> Self {
        unsafe {
            ptr::write_volatile((base + PL011_LCRH_OFFSET) as *mut u32, PL011_LCRH_8N1_FIFO);
            ptr::write_volatile((base + PL011_CR_OFFSET) as *mut u32, PL011_CR_ENABLE);
        }
        Self { base }
    }

    fn get_byte(&self) -> Option<u8> {
        unsafe {
            let fr = ptr::read_volatile((self.base + PL011_FR_OFFSET) as *const u32);
            (fr & PL011_FR_RXFE == 0)
                .then(|| ptr::read_volatile((self.base + PL011_DR_OFFSET) as *const u32) as u8)
        }
    }

    fn put_byte(&self, b: u8) {
        unsafe {
            let fr = (self.base + PL011_FR_OFFSET) as *const u32;
            let dr = (self.base + PL011_DR_OFFSET) as *mut u32;
            while (ptr::read_volatile(fr) & PL011_FR_TXFF) != 0 {
                core::hint::spin_loop();
            }
            ptr::write_volatile(dr, b as u32);
        }
    }

    fn write_bytes(&self, data: &[u8]) {
        for &b in data {
            if b == b'\n' {
                self.put_byte(b'\r');
            }
            self.put_byte(b);
        }
    }
}

struct Pl011Server {
    self_ep: CapHandle,
    uart: Option<Pl011Uart>,
    facets: FacetTable<5>,
}

impl OwnerFacet for Pl011Server {
    fn mint_facet(&mut self, schema_hash: SchemaHash, _config: u64) -> Result<CapHandle, IpcError> {
        if schema_hash == DRIVER_SCHEMA_HASH {
            return mint_facet(self.self_ep, BADGE_DRIVER, true);
        }
        if schema_hash != SERIAL_FACTORY_SCHEMA_HASH {
            return Err(IpcError::InterfaceMismatch);
        }
        mint_facet(self.self_ep, BADGE_FACTORY, false)
    }

    fn interface_count(&mut self) -> Result<u32, IpcError> {
        Ok(4)
    }

    fn interface_at(&mut self, index: u32) -> Result<SchemaHash, IpcError> {
        match index {
            0 => Ok(SERIAL_FACTORY_SCHEMA_HASH),
            1 => Ok(BYTE_SINK_SCHEMA_HASH),
            2 => Ok(DRIVER_SCHEMA_HASH),
            3 => Ok(BYTE_SOURCE_SCHEMA_HASH),
            _ => Err(IpcError::InvalidArg),
        }
    }
}

impl SerialFactory for Pl011Server {
    fn open_byte_sink(&mut self) -> Result<CapHandle, IpcError> {
        // Neither stream accepts incoming capabilities, so grant = false.
        mint_facet(self.self_ep, BADGE_BYTE_SINK, false)
    }

    fn open_byte_source(&mut self) -> Result<CapHandle, IpcError> {
        mint_facet(self.self_ep, BADGE_BYTE_SOURCE, false)
    }
}

impl ByteSink for Pl011Server {
    fn write(&mut self, data: &[u8]) -> Result<u32, IpcError> {
        self.uart
            .as_ref()
            .ok_or(IpcError::Internal)?
            .write_bytes(data);
        Ok(data.len() as u32)
    }
}

impl ByteSource for Pl011Server {
    fn read(&mut self, out: &mut [u8]) -> Result<u32, IpcError> {
        let uart = self.uart.as_ref().ok_or(IpcError::Internal)?;
        let mut len = 0;
        while len < out.len()
            && let Some(byte) = uart.get_byte()
        {
            out[len] = byte;
            len += 1;
        }
        if len == 0 && !out.is_empty() {
            return Err(IpcError::WouldBlock);
        }
        Ok(len as u32)
    }
}

impl Driver for Pl011Server {
    fn attach(&mut self, device: CapHandle) -> Result<(), IpcError> {
        if self.uart.is_some() {
            return Err(IpcError::Busy);
        }
        let (base, _) = map_device_region(DeviceClient::from_cap(device).registers()?)?;
        self.uart = Some(Pl011Uart::new(base));
        Ok(())
    }
}

fn pl011_main() {
    let self_ep = self_info().self_endpoint;
    let mut facets = FacetTable::new();
    for (badge, schema, kind) in [
        (OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, FACET_OWNER),
        (BADGE_FACTORY, SERIAL_FACTORY_SCHEMA_HASH, FACET_FACTORY),
        (BADGE_BYTE_SINK, BYTE_SINK_SCHEMA_HASH, FACET_BYTE_SINK),
        (BADGE_DRIVER, DRIVER_SCHEMA_HASH, FACET_DRIVER),
        (
            BADGE_BYTE_SOURCE,
            BYTE_SOURCE_SCHEMA_HASH,
            FACET_BYTE_SOURCE,
        ),
    ] {
        let _ = facets.insert_fixed(badge, schema, kind, 0);
    }

    let mut server = Pl011Server {
        self_ep,
        uart: None,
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
                        FACET_FACTORY => dispatch_serial_factory(
                            &mut server,
                            req.method_id,
                            payload,
                            req.recv_cap,
                            &mut reply_buf,
                        ),
                        FACET_BYTE_SINK => dispatch_byte_sink(
                            &mut server,
                            req.method_id,
                            payload,
                            req.recv_cap,
                            &mut reply_buf,
                        ),
                        FACET_BYTE_SOURCE => dispatch_byte_source(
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
        // Requests and replies may hold secrets, so keep them no longer than needed.
        erase(&mut req_buf[..req.payload_len as usize]);
        req = reply_recv_raw(self_ep, res, &reply_buf[..send_len], &mut req_buf);
        erase(&mut reply_buf[..send_len]);
        if sent_cap != CAP_NONE {
            let _ = drop_cap(sent_cap);
        }
    }
}

cos_sdk::entry!(pl011_main);
