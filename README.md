# wasmos

wasmos is an experimental UEFI kernel that runs WebAssembly applications.
Cargo builds x86_64 and AArch64 kernels with the same guest shell. The runner
stages a temporary UEFI boot drive, then starts QEMU with serial output on the terminal.

## Run the kernel

Install Rust with rustup and put `qemu-system-x86_64` or `qemu-system-aarch64`
on your path. Cargo uses the pinned nightly and targets in
`rust-toolchain.toml`. The first boot downloads
and verifies the firmware unless you supply local images.

```sh
cargo run
cargo run -- --arch aarch64
cargo run -- --arch aarch64 --cpus 4
cargo run -- --help
cargo run -- --cpus 1
cargo run --release -- --machine q35 --cpu max --cpus 2 --memory 256
cargo run --no-default-features -- --cpus 1 --no-virtio-rng
```

## Verify a change

Run [`scripts/check`](scripts/check) for the full CI suite. The same groups
can run independently from the repository root.

| Command | Coverage |
| --- | --- |
| `scripts/check host` | Formatting, target-specific Clippy, kernel-devices rustdoc, grouped host tests including doctests and locked build |
| `scripts/check x86_64` | Default and release kernels, multiple EDU and RNG cards, missing RNG, disabled drivers, one and 24 CPUs |
| `scripts/check aarch64` | ACPI, Device Tree, two RNGs, SMMU fallback, SMP and release |
| `scripts/check faults` | x86 breakpoint return, invalid opcode, general protection, page and double faults, startup deadlines, sparse CPU IDs, single-slot entropy reads, x86 and Arm guest traps with output imitating success, stalled entropy retry, unavailable console, masked TX interrupt and log overflow |

The boot groups require Bash and the corresponding QEMU executable.
The fault group uses both x86_64 and AArch64 QEMU. It builds modified
images in a temporary directory and leaves the checkout unchanged. The host group keeps Cargo test invocations separate to avoid
mixing incompatible `critical-section` restore types.

To run the whole suite with local firmware, set `WASMOS_OVMF_CODE` and
`WASMOS_OVMF_VARS` for the PC and `WASMOS_ARM_OVMF_CODE` and
`WASMOS_ARM_OVMF_VARS` for Arm. The runner prefers an explicit pair of
command-line paths, then the Arm pair on AArch64, then the generic pair.
A partial pair is an error.

## Platform discovery

The kernel reads UEFI hardware descriptions before leaving boot services.
On AArch64 it looks for a PL011 console, GICv2 and virtual timer in ACPI,
then tries the Device Tree if ACPI lacks a complete description. On x86_64
it accepts an ACPI 16550 console on COM1 or COM2. The supported
[board layouts](crates/kernel/src/platform/) supply defaults when discovery
fails.

The boot log shows which tables were available and which supplied the
early devices. A QEMU Arm boot can report

```text
platform: UEFI acpi=2+ dtb=false
platform: devices=ACPI
platform: ECAM 0x4010000000 buses 0-255
```

ECAM is the PCI Express configuration window. The Arm kernel checks that
firmware left the entire advertised bus range identity-mapped as readable
device memory. Both read-only and driver-capable scans stay within the
advertised bus range. If the window is missing or fails that check, the
kernel logs the reason and continues without scanning PCI. The x86_64
kernel continues to use the standard configuration ports.

## Kernel log and console

The kernel keeps a 64 KiB in-memory [log](crates/kernel-log/) from entry.
Each record owns its text, level, target, CPU identifier and available tick
count. Long messages are truncated at a UTF-8 boundary. Each reader has
its own cursor and can count exactly how many records it missed.

Before leaving UEFI the kernel replays the history to firmware stdout if
available. It then buffers messages until a [console](crates/kernel/src/console.rs)
binds on the bootstrap processor. The console replays all retained records,
so a serial terminal shared with firmware can show the boot banner twice.

The console starts alongside secondary CPUs and runs through PCI startup and guest work. Its asynchronous
writer returns the number of bytes accepted by the FIFO. When the port
cannot accept more, the writer waits for a transmit interrupt. The PC uses
the standard COM1 or COM2 pin on the IOAPIC. Arm virt uses a GICv2 SPI
from ACPI SPCR or the PL011 Device Tree node. Missing or unsupported
routing leaves the log in RAM. A stalled write times out after 100 ticks.
Other drivers and guests continue in either case.

At shutdown the console has 100 ticks to finish the backlog and drain the
transmitter. The kernel then masks UART interrupts and sends the terminal
result. One polling budget covers the whole result, including the wait
for the final byte to leave the UART. Panics also use this path and
skip output when the port is busy. A broken serial link can still
prevent the runner from verifying the result. No log is saved to disk.

## PCI drivers

The [kernel-devices guide](crates/kernel-devices/README.md) walks through
writing a driver, registering it and keeping its hardware alive while clients
use it.

Both kernels list PCI functions at boot. A default Arm boot shows the QEMU
host bridge, VirtIO boot disk and entropy device.

```text
pci: 0000:00:00.0 1b36:0008
pci: 0000:00:01.0 1af4:1001
pci: 0000:00:02.0 1af4:1044
pci: 0000:00:02.0 -> virtio-rng
entropy: 0000:00:02.0 two 16-byte reads passed
```

On Arm, driver binding requires a writable ECAM window, coherent direct
DMA and a GICv2m frame for MSI-X interrupts. The kernel falls back to
read-only enumeration and reports which requirement failed. For example,
an Arm SMMU produces `pci: coherent direct DMA unavailable, scanning read-only`.
Missing or unreadable ECAM skips the scan entirely.

Both architectures bind each function to the first compiled-in driver
that supports it. A driver can handle multiple
devices. Unmatched functions are listed and left alone. Missing devices
do not fail the boot.

Each matched device has 500 kernel ticks (nominally five seconds) to
start and pass its boot check. The timeout is cooperative. Drivers must
yield while waiting for hardware. Once a device passes its check, the kernel
services its interrupts without a deadline while other checks continue.

If a start, check or live service fails during startup, the kernel logs the
driver, PCI address and cause immediately and drops the failed device.
The log target is `pci`. Discovery and successful checks use `Info`, and
startup, live service and shutdown failures use `Error`.
Other checks keep their original deadlines. The first error fails the boot
once all checks finish or time out.

After successful startup, the same device services run alongside the guest
shells. A failed device stops immediately. A device fault or guest trap
ends the run and cancels any remaining guest, even if it is asleep. The
kernel keeps healthy devices running until the remote processor confirms
that it has dropped the guest. Later faults are logged separately.

After the clock check, the boot CPU uses the entropy device with the
lowest PCI address. It cancels one pending read and retries through
`embedded_io_async::Read`, allowing 500 ticks to fill 16 bytes. A failed
read or timeout ends the run. A successful read logs only the PCI address
and status. With no bound entropy device the kernel skips this check.

Cancellation is cooperative. If the remote processor fails to acknowledge
within 100 ticks of cancellation, the kernel panics with the original error
and the unresponsive CPU number.

Cargo features select drivers at build time. Runner options after `--`
select hardware at boot. The default build includes `virtio-rng` and `edu`.
QEMU supplies an entropy device by default and adds one EDU test card for
each `--edu` flag.

```sh
cargo run -- --arch aarch64 --edu     # one EDU card and the entropy device
cargo run -- --edu --edu              # two EDU cards and the entropy device
cargo run -- --no-virtio-rng --edu    # same kernel, only the EDU card
cargo run --no-default-features -- --edu  # enumerate without binding
cargo run --no-default-features --features edu -- --edu
```

The [smoke workload](crates/kernel/src/smoke.rs) chooses the boot checks and shell placement.
The [driver registry](crates/kernel/src/drivers.rs) selects drivers and retains their interfaces.
Each result identifies the PCI function. The entropy check starts two
16-byte reads together with Embassy and discards the bytes. On a single-slot
queue the second read waits for the first to release its descriptor. Both
drivers run on the bootstrap processor.

```text
pci: 0000:00:03.0 -> edu
edu: 0000:00:03.0 version 1.0, liveness passed
entropy: 0000:00:02.0 two 16-byte reads passed
```

Driver crates live under [drivers/](drivers/). The platform selects the
console, PCI configuration ports and QEMU exit device during startup.
The console binds directly to the board's resources. PCI drivers match
enumerated functions. Both use the [same startup routine](crates/kernel-devices/src/driver.rs)
to start the driver, run any diagnostic and publish the typed interface
after success. All drivers are compiled in. Hotplug is unsupported.

## WebAssembly limits

The kernel compiles the embedded shell once before starting PCI drivers.
At most two guests run concurrently. They share compiled code and have
separate Wasmi stores, memory, tables, fuel and output allowances.

| Resource | Limit |
| --- | --- |
| Module before validation | 4 MiB including debug sections |
| Linear memory per guest | One memory of up to 32 standard pages (2 MiB) |
| Table per guest | One table of up to 256 entries |
| Raw `wasmos_print` import | 4,096 bytes of valid UTF-8 |
| Guest output per poll | Four writes of up to 256 bytes each |

Wasmi applies its strict module checks. Oversized initial resources fail
before the start function runs. Growth beyond a limit returns `-1` and
leaves the previous size intact. These limits cover guest resources.
Compilation and interpreter overhead also consume kernel memory.

Use `wlib::print` for longer strings. It splits them at character boundaries.
The kernel validates each import before writing any of its text. During
`main`, output yields when the allowance runs out and resumes from the
next character. The start function shares the first poll's allowance and
cannot suspend, so an import that would exceed it traps before writing.

## Choose a guest

| `--arch` | QEMU defaults | Boot image |
| --- | --- | --- |
| `x86_64` (default) | `qemu-system-x86_64`, PC, 4 CPUs, 128 MiB | Bundled, `--wasmos-kernel PATH` or `--kernel PATH` |
| `aarch64` | `qemu-system-aarch64`, virt, Cortex-A72, 1 CPU, 512 MiB | Bundled, `--wasmos-kernel PATH` or `--kernel PATH` |

On both architectures the bootstrap processor waits up to 100 ticks for
each secondary CPU to poll its mailbox worker before admitting jobs. On
x86_64 this follows a separate wait for the CPU to release the startup
trampoline. A timeout in either phase fails the boot, even on a CPU with
no guest. Arm debug builds also give each admitted CPU a fresh 100-tick
deadline to complete its mailbox and timer check. A PSCI error or a missed
deadline reports the CPU and its MPIDR and ends boot before any guest runs.
The second shell runs on the first available secondary CPU,
skipping disabled or unhealthy entries in the PC firmware list.

The bundled AArch64 kernel supports one to eight CPUs on QEMU `virt`
with GICv2. It defaults to one CPU. With `--cpus 4`, expect four
`online` messages and two Wasm shells. Each prints `Hello, world!` and
`Slept for 5 ticks`. The remaining CPUs wait for mailbox jobs.

The bootstrap processor discovers CPU affinities through ACPI or Device
Tree and starts secondary CPUs with PSCI via HVC. Each CPU runs its own
Embassy executor. All CPUs use the kernel's EL1 exception vectors. The
bootstrap processor handles virtual timer and PCI interrupts even while
a task is running. Tasks still yield cooperatively, so a long poll can
delay the work that an interrupt wakes.

Debug boots check exception return on each CPU, timer progress within a
single poll, secondary mailboxes and lock contention. Unexpected exceptions
stop the boot and report the CPU affinity, vector and saved program counter.
The kernel keeps the firmware mappings and uses PL011 for the console.
Only QEMU `virt` at EL1 is supported. Firmware
boots from a VirtIO disk and uses a temporary snapshot for its variables.

To test a locally built wasmos image, use `--wasmos-kernel PATH`. This keeps
the bundled machine defaults, device order and serial checks. Build the
x86_64 image with the `qemu-exit` feature.

```sh
cargo build -p kernel --target aarch64-unknown-uefi
cargo run -- --arch aarch64 --wasmos-kernel target/aarch64-unknown-uefi/debug/kernel.efi
```

To boot your own AArch64 UEFI executable, supply `--kernel`. External images
retain the four-CPU default and can override the machine and CPU count.

```sh
cargo run -- --arch aarch64 --kernel ./guest.efi --cpus 2 --memory 1024
```

On x86_64 the runner requires the success code from `isa-debug-exit`.
On AArch64 it requires QEMU to exit with status zero. These exit rules
also apply to external EFI images supplied with `--kernel`.

Bundled and replacement wasmos kernels must also end the serial stream with exactly one
[versioned result](crates/abi/src/boot.rs). For example, a four-CPU run
ends with `wasmos/1 ready=0,1,2,3 guests=0,1 status=ok` preceded by the
ASCII record separator (0x1e). The runner checks the exact requested CPU
set and the guest completions. The kernel escapes the separator in every
guest write, including writes containing newlines. Human-readable output
alone cannot certify a boot. External EFI images have their own serial
formats and are exempt from this check.

The fault suite uses `--wasmos-kernel PATH --cpus 5 --expect-ready 0,2,3`
to exercise disabled and unhealthy processors. The expected IDs must start
at zero and increase strictly within the requested CPU count. This option
is available only with an explicit replacement wasmos image. The runner
still checks the exact guest completions and the entire final record.

## Configure a run

Reproduce the Arm Device Tree and SMMU checks directly with the runner.

```sh
cargo run -- --arch aarch64 --cpus 2 --no-acpi --virtio-rng-count 2 --edu
cargo run -- --arch aarch64 --iommu smmuv3
```

The board options require a bundled or replacement wasmos Arm image.
`--virtio-rng-count` defaults to one on both architectures and conflicts
with `--no-virtio-rng`. RNG devices precede any EDU cards.

Use `--qemu PATH` to override the executable. Use `--ovmf-code PATH` and
`--ovmf-vars PATH` together for local firmware matching the guest architecture.
The runner stores downloaded firmware under `wasmos/ovmf/<release>` in
the user cache directory. Override the cache root with `--ovmf-cache DIR`
or `WASMOS_OVMF_CACHE`. Local firmware pairs bypass the cache entirely.
Bundled kernel images still come from Cargo's build output. To run a copied
runner without that output, supply an EFI file with `--wasmos-kernel` or `--kernel`.

The timeout defaults to 60 seconds. Set `--timeout 0` to disable it.

The runner also reads `WASMOS_OVMF_CODE`, `WASMOS_OVMF_VARS` and `WASMOS_TIMEOUT`.
Command-line options take precedence over the corresponding environment variables.
