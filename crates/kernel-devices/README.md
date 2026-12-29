# kernel-devices

`kernel-devices` connects the hardware a board discovers to the drivers
compiled into wasmos. A driver owns one device. It can give clients a typed
handle while keeping control of the registers, interrupts and memory the
device can access.

Start with the [QEMU EDU driver](../../drivers/edu/src/lib.rs) for a small
PCI example. For a board device with known resources, follow the
[serial console](../kernel/src/console.rs). For interrupt-driven I/O, see
[VirtIO RNG](../../drivers/virtio-rng/src/lib.rs).

## Where the crate fits

Arrows show the main code dependencies. The kernel selects drivers with
Cargo features and supplies the clock and hardware access at runtime.

```mermaid
flowchart TD
    K[kernel] --> D[kernel-devices]
    K --> E[driver-edu]
    K --> R[driver-virtio-rng]
    E --> D
    R --> D
    D --> I[kernel-interrupts]
    D --> Q[virtqueue]
    R --> Q
```

The crate uses `no_std` and needs a global allocator for collections, boxed
futures and DMA buffers. Drivers depend on this crate and can run against
simulated hardware in host tests. The [kernel registry](../kernel/src/drivers.rs)
is where the concrete drivers come together.

| Task | Start with |
| --- | --- |
| Start a device from reserved board resources | [`driver::Driver` and `driver::bind`](src/driver.rs) |
| List hardware or take exclusive control of a PCI function | [`pci::scan` and `pci::enumerate`](src/pci.rs) |
| Choose drivers, run checks and service devices | [`pci::driver`](src/pci/driver.rs) |
| Bring up a modern VirtIO PCI queue | [`virtio`](src/virtio.rs) |
| Add support for a board | [`Platform` and `Timer`](src/lib.rs) |

## From discovery to shutdown

```mermaid
flowchart TD
    Board[Reserved board resources] --> Start[Start driver]
    PCI[PCI enumeration] --> Match{Matching registration?}
    Match -->|No| Leave[Leave function untouched]
    Match -->|Yes| Claim[Claim function]
    Claim --> Start
    Start --> Check[Run optional diagnostic]
    Check --> Publish[Publish interface]
    Publish --> Live[Service device alongside clients]
    Live --> Stop[Drop owner and stop hardware]
```

Both paths use `driver::bind`. Each instance gets **one 500-tick deadline**
for startup and its check together, about five seconds on wasmos. Drivers
must yield while waiting for hardware. A timeout or cancelled bind drops
the partial state without publishing an interface.

The serial console takes a reserved UART directly. Its task owns the bound
device, so `Interface` is `()`. PCI adds discovery and matching before the
same startup sequence. The registry finishes scanning before it claims any
function, then polls the matched starts concurrently. A device that passes
its check can service interrupts while other devices are still starting.

During startup, the registry logs each failure immediately with the driver
name and PCI address. Other starts keep their deadlines. Once they finish,
the first observed error fails the batch and the remaining drivers drop.

## Writing a PCI driver

Follow [EDU](../../drivers/edu/src/lib.rs) from the ID match to its first
register access.

1. **Match the device.** Implement `PciDriver::supports` for the discovery
   snapshot. EDU matches vendor `0x1234` and device `0x11e8`. The first
   matching registration wins. A failed start ends that binding attempt.
2. **Take ownership.** Set `Driver::Resources` to `pci::Function`. In
   `Driver::start`, check the live ID again before interpreting any registers.
   EDU maps only the first eight bytes of BAR 0 and verifies the identification
   register. It needs neither interrupts nor bus mastering.
3. **Choose the interface.** EDU only needs a boot check, so it returns `()`.
   A driver with clients can return a handle such as the RNG's `Reader`.
   Implement `Publish` for the kernel's `Capabilities` to retain that handle.
4. **Register the driver.** Add the driver crate to the [kernel dependencies](../kernel/Cargo.toml)
   and a `Registration::new::<DriverType, Check>()` entry to
   [`DRIVERS`](../kernel/src/drivers.rs). Choose `()` for no check or implement
   `Diagnostic` for the workload. The [boot checks](../kernel/src/smoke.rs)
   verify that EDU inverts the bits written to its liveness register.
5. **Keep the device running.** A driver with background work implements
   `Driver::service`. The caller must poll `Devices::next_failure` alongside
   client work. That future drives the services. Waiting for a client read
   alone can leave its completion unprocessed.

### Following a VirtIO read

The RNG driver takes its claimed function through `Reset`, `Negotiated`
and `Prepared`. Only `Prepared::start` publishes the queue addresses and
enables DMA. The transport currently uses modern VirtIO PCI, split queue
zero and a single MSI-X entry shared by configuration and queue events.

During the boot check, `VirtioRng::with_entropy` services the queue while
the diagnostic borrows the driver. After startup, the kernel selects the
reader with the lowest PCI address and polls the services alongside the
read. Several interrupts can share a wakeup. Each service pass drains all
available completions.

Cancelling a read can leave a request in flight. The [queue](../virtqueue/src/running.rs)
owns its DMA buffer until completion, so the caller can immediately reuse
its destination slice. A retry on a one-slot queue waits for that slot.

## Safety boundaries

- **Discovery.** `pci::scan` yields copyable identities using reads alone.
  Claiming requires the unique `PciRoot`. Enumerating consumes the root and
  claiming consumes a `Found`. The platform must exclude other owners.
  The current scanner covers PCI segment zero. Hotplug is unsupported.
- **Registers.** The platform trusts the firmware's base address register
  (BAR) assignments. `Function::registers` checks bounds, alignment, mapping
  and overlap with ranges already taken from that function. The driver still
  has to establish the register layout, side effects and any hardware aliases.
- **DMA.** The platform must provide coherent, reachable memory and order
  buffer writes before notifications. On shutdown, the VirtIO transport
  attempts both reset and bus-master disable. If either cannot be confirmed,
  the queue retains its allocations so the device cannot write to freed memory.

See the [x86_64](../kernel/src/arch/x86_64/pci.rs) and
[AArch64](../kernel/src/arch/aarch64/pci.rs) platform implementations for
how each board meets these requirements. Arm can still list devices in
read-only mode when a driver cannot safely use DMA or interrupts.

## Build the docs and run the examples

Run these commands from the repository root with its pinned Rust toolchain.

```sh
cargo doc --locked -p kernel-devices --open
cargo test --locked -p kernel-devices --doc
cargo test --locked -p kernel-devices
```

The doctests and [PCI tests](tests/pci.rs) share a [simulated PCI function](tests/support/mod.rs).
The [direct binding tests](tests/direct.rs) exercise publication and cancellation.
For the full host suite, including rustdoc with warnings denied, run `scripts/check host`.

To see two EDU cards bind independently in QEMU, run `cargo run -- --edu --edu`.
Compare with `cargo run --no-default-features -- --edu --edu` to see the same
hardware listed without the optional drivers. The [repository guide](../../README.md#verify-a-change)
covers firmware, architecture-specific boots and fault injection.

For changes to unsafe device or queue code, install the `miri` and `rust-src`
components and run the host simulation under Miri. The tests use permanent
fake hardware and model DMA with process addresses.

```sh
MIRIFLAGS="-Zmiri-ignore-leaks -Zmiri-permissive-provenance" cargo miri test -p virtqueue -p kernel-devices
```
