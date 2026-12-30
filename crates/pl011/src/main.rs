#![no_std]
#![no_main]

//! PL011 UART driver. `Driver::attach` maps the registers of the device it is
//! given.
//!
//! The owner mints a `SerialFactory`, which opens a separately badged
//! `ByteSink` for each client. The driver expands LF to CRLF on output.

use core::ptr;

use cos_sdk::{
    BYTE_SINK_SCHEMA_HASH, ByteSink, CAP_NONE, CapHandle, DRIVER_SCHEMA_HASH, DeviceClient, Driver,
    FacetTable, IpcError, MAX_INLINE_PAYLOAD, OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH,
    OwnerFacet, SERIAL_FACTORY_SCHEMA_HASH, SchemaHash, SerialFactory, dispatch_byte_sink,
    dispatch_driver, dispatch_owner_facet, dispatch_serial_factory, drop_cap, map_device_region,
    mint_facet, recv_raw, reply_recv_raw, self_info,
};

const FACET_OWNER: u32 = 1;
const FACET_FACTORY: u32 = 2;
const FACET_BYTE_SINK: u32 = 3;
const FACET_DRIVER: u32 = 4;

const PL011_DR_OFFSET: usize = 0x000;
const PL011_FR_OFFSET: usize = 0x018;
const PL011_FR_TXFF: u32 = 1 << 5;

struct Pl011Uart {
    base: usize,
}

impl Pl011Uart {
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
    facets: FacetTable<32>,
    next_client_id: u64,
}

impl OwnerFacet for Pl011Server {
    fn mint_facet(&mut self, schema_hash: SchemaHash, _config: u64) -> Result<CapHandle, IpcError> {
        if schema_hash == DRIVER_SCHEMA_HASH {
            let badge = self.facets.allocate(DRIVER_SCHEMA_HASH, FACET_DRIVER, 0)?;
            return mint_facet(self.self_ep, badge, true);
        }
        if schema_hash != SERIAL_FACTORY_SCHEMA_HASH {
            return Err(IpcError::InterfaceMismatch);
        }
        let badge = self
            .facets
            .allocate(SERIAL_FACTORY_SCHEMA_HASH, FACET_FACTORY, 0)?;
        mint_facet(self.self_ep, badge, false)
    }

    fn interface_count(&mut self) -> Result<u32, IpcError> {
        Ok(3)
    }

    fn interface_at(&mut self, index: u32) -> Result<SchemaHash, IpcError> {
        match index {
            0 => Ok(SERIAL_FACTORY_SCHEMA_HASH),
            1 => Ok(BYTE_SINK_SCHEMA_HASH),
            2 => Ok(DRIVER_SCHEMA_HASH),
            _ => Err(IpcError::InvalidArg),
        }
    }
}

impl SerialFactory for Pl011Server {
    fn open_byte_sink(&mut self) -> Result<CapHandle, IpcError> {
        let client_id = self.next_client_id;
        self.next_client_id += 1;
        let badge = self
            .facets
            .allocate(BYTE_SINK_SCHEMA_HASH, FACET_BYTE_SINK, client_id)?;
        // ByteSink never accepts incoming capabilities, so grant = false.
        mint_facet(self.self_ep, badge, false)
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

impl Driver for Pl011Server {
    fn attach(&mut self, device: CapHandle) -> Result<(), IpcError> {
        if self.uart.is_some() {
            return Err(IpcError::Busy);
        }
        let (base, _) = map_device_region(DeviceClient::from_cap(device).registers()?)?;
        self.uart = Some(Pl011Uart { base });
        Ok(())
    }
}

fn pl011_main() {
    let self_ep = self_info().self_endpoint;
    let mut facets = FacetTable::new();
    let _ = facets.insert_fixed(OWNER_FACET_BADGE, OWNER_FACET_SCHEMA_HASH, FACET_OWNER, 0);

    let mut server = Pl011Server {
        self_ep,
        uart: None,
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

cos_sdk::entry!(pl011_main);
