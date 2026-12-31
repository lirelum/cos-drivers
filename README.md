# cos-drivers

Device drivers for Capability OS, written against
[`cos-sdk`](https://github.com/lirelum/cos-sdk/blob/main/README.md).

| Driver | Device | Serves |
| --- | --- | --- |
| [`pl011`](crates/pl011/src/main.rs) | PL011 UART | `SerialFactory`, `ByteSink`, `ByteSource` |
| [`virtio-blk`](crates/virtio-blk/src/main.rs) | VirtIO block device (MMIO, version 2) | `BlockFactory`, `BlockDevice` |
| [`virtio-rng`](crates/virtio-rng/src/main.rs) | VirtIO random number generator (MMIO, version 2) | `RandomSource` |

[`virtio-mmio`](crates/virtio-mmio/src/lib.rs) is the transport that the two VirtIO
drivers share.

A driver is an ordinary object. It starts with no access to hardware and serves
`Driver.attach`, which hands it a `Device` capability. From that it maps the
device's registers and DMA memory. The schemas are in
[`cos-sdk/idl/drivers`](https://github.com/lirelum/cos-sdk/tree/main/idl/drivers), and
[RunningDriver::start](https://github.com/lirelum/cos-sdk/blob/main/crates/cos-std/src/driver.rs) shows how the
launcher opens a device session and attaches the driver.

## Build and test

Use Git, rustup and GNU Make. The [Makefile](Makefile) fetches the pinned SDK
into `deps/cos-sdk`. Plain `make` only sets up that dependency.

```sh
make all        # Build every driver as build/<name>.elf
```

The [system tests](https://github.com/lirelum/cos-system/blob/main/README.md#choose-a-test) boot the drivers in
QEMU. In `cos-system`, run `just test-login` for the serial, disk and random
devices. `just test-m3` covers driver restart and recreates `build/disk.img`.
