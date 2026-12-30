# cos-drivers

Device drivers for Capability OS, written against
[`cos-sdk`](../cos-sdk/README.md).

| Driver | Device | Serves |
| --- | --- | --- |
| [`pl011`](crates/pl011/src/main.rs) | PL011 UART | `SerialFactory`, `ByteSink` |
| [`virtio-blk`](crates/virtio-blk/src/main.rs) | VirtIO block device (MMIO, version 2) | `BlockFactory`, `BlockDevice` |

A driver is an ordinary object. It starts with no access to hardware and serves
`Driver.attach`, which hands it a `Device` capability. From that it maps the
device's registers and DMA memory. The schemas are in
[`cos-sdk/idl/drivers`](../cos-sdk/idl/drivers/), and
[Devices and drivers](../capability-os/docs/architecture-layers.md#devices-and-drivers)
explains how a driver is started, replaced and retired.

## Build

Keep `cos-sdk` checked out beside this repository.

```sh
make            # every driver, as build/<name>.elf
```

There are no tests here, because the drivers need a device. The `capability-os`
integration suite boots both of them in QEMU.
