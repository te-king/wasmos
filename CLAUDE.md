# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

wasmos is an experimental bare-metal kernel that boots via UEFI on x86_64 and AArch64 and runs WebAssembly programs (interpreted with wasmi) as its applications.

## Commands

The toolchain is a pinned nightly (`rust-toolchain.toml`); rustup installs it and all three targets automatically. Nightly is required for cargo's `bindeps` and the `x86-interrupt` ABI. When bumping it, move to a specific dated nightly, never floating `nightly`, since unstable-feature churn has broken the build before.

```sh
cargo build                # builds the runner, which builds the kernel and wshell as artifact deps
cargo run                  # boots the kernel in QEMU (needs qemu-system-x86_64)
cargo run -- --arch aarch64 # single-CPU Arm virt with GICv2 (needs qemu-system-aarch64)
cargo run -- --arch aarch64 --cpus 4 # PSCI startup and two Wasm shells
cargo run -- --help         # clap options for architecture, machine, firmware and timeout
cargo run -- --cpus 1       # try the single-processor path
cargo run --no-default-features  # without optional PCI drivers
cargo run -- --edu --edu  # bind two EDU cards and one entropy device
cargo run -- --no-virtio-rng --edu  # same kernel without the entropy device
cargo run --release        # wasmi uses a different dispatch loop when optimised; check both
WASMOS_TIMEOUT=10 cargo run  # QEMU is killed after N seconds (default 60, 0 = no limit)
```

For x86_64, `cargo run` exits 0 only if the kernel wrote `driver_qemu_exit::ExitCode::Success` to the isa-debug-exit port. It fails if the kernel reports failure (including any panic), if QEMU exits some other way, or on timeout. QEMU runs with `-no-reboot`, so a triple fault on any processor ends the run straight away ("the machine reset or shut down") instead of rebooting in a loop until the timeout.

Lint and format. The kernel and the wasm crates must be checked against their own targets. CI runs all of these and fails on any warning:

```sh
cargo fmt --all
cargo fmt --all --check
cargo clippy -p kernel --tests -- -D warnings
cargo clippy -p kernel --target x86_64-unknown-uefi -- -D warnings
cargo clippy -p kernel --target x86_64-unknown-uefi --no-default-features -- -D warnings
cargo clippy -p kernel --target aarch64-unknown-uefi --all-features -- -D warnings
cargo clippy -p wlib -p wshell --target wasm32-unknown-unknown -- -D warnings
cargo clippy -p wasmos -p wasmos-abi --all-targets -- -D warnings
cargo clippy -p virtqueue -p kernel-interrupts -p kernel-devices -p 'driver-*' -p kernel-time -p kernel-runtime -p kernel-wasm --all-targets -- -D warnings
```

### Testing

The kernel binary runs host tests for firmware discovery, board layouts, UEFI memory selection, stack allocation, the x86 page walk and guest shutdown. The harness uses the host allocator and panic handler. Boot in QEMU to test the kernel allocator, firmware exit and CPU startup. The libraries run host tests with fake devices and real WebAssembly modules. Only the tests use `wat` to compile guest fixtures.

```sh
cargo test -p kernel --bin kernel
cargo test -p wasmos  # run separately to avoid unifying critical-section restore types
cargo test -p virtqueue -p kernel-interrupts -p kernel-devices -p 'driver-*' -p kernel-time -p kernel-runtime -p kernel-wasm
# After changing its unsafe code (needs the miri and rust-src components):
MIRIFLAGS="-Zmiri-ignore-leaks -Zmiri-permissive-provenance" cargo miri test -p virtqueue -p kernel-devices
```

For the rest, the test is booting: after formatting and clippy, CI (`.github/workflows/ci.yml`) runs `cargo build --locked` and `cargo run --locked`, which fails on any kernel panic, reported failure or hang. CI checks that the expected drivers ran, including multiple instances. Unmatched PCI functions and absent devices are normal. A failed driver makes the boot fail.

To check a specific behaviour, temporarily inject code and boot, then revert. Examples used here: a `panic!` to test the failure path, a read from an unmapped address (e.g. `0x7000_0000_0000`) or `mov rsp, <unmapped>; push rax` to test fault reports and the double-fault stack, a `hlt` loop with a short `WASMOS_TIMEOUT` to test hangs, `asm!("int 32")` to fire the timer handler, a bad pointer passed to `wlib::sys::wasmos_print` from wshell to test guest traps, a `loop {}` in wshell to check that the other futures still finish while a guest runs, and not setting `arrived` in `trampoline::enter` to test the processor startup timeout. Use `cargo run -- --cpus 1` to exercise the single-CPU path. See `README.md` for more runner configurations.

The runner downloads OVMF firmware (via `ovmf-prebuilt`, SHA-256 pinned) into `target/ovmf` on first run, so `cargo clean` forces a re-download. To use other images instead (a distribution's OVMF, or when the download can't work, e.g. behind a proxy that re-signs TLS, since `ovmf-prebuilt` only trusts its built-in roots), set both `WASMOS_OVMF_CODE` and `WASMOS_OVMF_VARS` to their paths.

## Architecture

### Workspace and build pipeline
- The root package (`src/main.rs`, `build.rs`) is the **host runner**, not the kernel. `build.rs` receives the x86_64 kernel's `.efi` path through a cargo artifact dependency (`bindeps`, enabled in `.cargo/config.toml`). By default the runner copies it to `EFI/BOOT/BOOTX64.EFI` on a temporary FAT drive and boots QEMU with `-smp 4`, `-no-reboot`, a virtio-rng device and OVMF as read-only pflash. The runner receives a second artifact directly from Cargo for AArch64. It boots the bundled or supplied image on QEMU virt using `EFI/BOOT/BOOTAA64.EFI`, a virtio disk and a writable snapshot of the variable store. The bundled Arm run requires QEMU status zero, an online message per requested CPU and a final serial completion message.
- `crates/kernel` is the UEFI kernel (`x86_64-unknown-uefi` or `aarch64-unknown-uefi`, `no_std`). It depends on `crates/wshell` as a `wasm32-unknown-unknown` artifact and embeds it with `include_bytes!`.
- `crates/wshell` is the first guest program. `crates/wlib` is the guest-side standard library: raw host imports in `wlib::sys`, safe wrappers (`wlib::print`), the `print!`/`println!` macros, and `entry!(main)`, which exports a guest's entry point with the C ABI.
- **Guests** run as futures in `crates/kernel-wasm`. Compile the embedded image once with `kernel_wasm::Program::compile` before driver startup. Each `Program::run` creates a fresh limited Wasmi store and checks the exported `main() -> ()`. Keep at most two stores alive in the shell workload. The 4 MiB image cap includes debug sections. Use Wasmi’s strict module checks and install the store limiter before instantiation (one 2 MiB memory and one 256-entry table). Fuel exhaustion in the entry point yields through `embassy_futures::yield_now` before resuming. The start function has a fixed budget and cannot suspend. `crates/kernel/src/smoke.rs` embeds the shell, supplies logging and tick sleeps through `kernel_wasm::Host` and runs the tick probe. `kernel_main` schedules an additional shell on the first available AP.
- **Guest shutdown** lives in `crates/kernel/src/run.rs`. Check for a service fault before submitting work. Use `try_join3` to stop on the first guest error. Keep the remote join handle outside the losing futures. A separate oneshot wakes a sleeping guest and takes priority over starting a queued guest. Keep servicing healthy devices until the worker acknowledges dropping the guest. The 100-tick shutdown deadline starts on cancellation. A stalled worker triggers a fatal panic with the original cause.
- **Guest ABI** constants live in `crates/abi`. The guest library `wlib` checks its import and export literals against these constants at compile time. `wlib::print` splits long strings at UTF-8 boundaries. `crates/kernel-wasm/src/host.rs` checks the memory range and 4 KiB import limit before validating all text. A guest can issue four writes of up to 256 bytes per poll. Refill only after a guaranteed yield. A sleep may complete immediately. The start function shares the first allowance and cannot suspend. During `main`, a private `Request` suspends a sleep or a pending print. Keep memory offsets across yields and reborrow when resuming. Panic output is independent.
- `x86_64-unknown-uefi` is a Windows-style (COFF) target: `#[thread_local]` fails to link (`_tls_index`), which is why per-CPU data uses the GS base instead.

### Architecture layer (`crates/kernel/src/arch/`)
- `arch/mod.rs` picks the architecture module with `#[cfg(target_arch)]` and re-exports the only interface the rest of the kernel may use: `Console` (the log's serial port type), `EmergencyConsole` (the same port without the lock, for a panic while the log is held), `CpuId`, `WakeTarget` and `wake` (for the executor's cross-processor wake-ups), `disable_interrupts` for the log. What drivers need goes through `kernel_devices::Platform` instead, implemented in each architecture’s `pci.rs`.
- Code outside `arch/` must not use `x86_64`, `x2apic` or other architecture crates directly. Those are `cfg(target_arch = "x86_64")` dependencies in `crates/kernel/Cargo.toml`. If neutral code needs something new, add it to the interface.
- Each architecture owns its preparation before firmware exit, early hardware initialization, stack switch, interrupt handling, panic handler and shutdown policy.
- Both targets share the UEFI entry point in `boot.rs`, the allocator in `memory/mod.rs`, stack allocation in `memory/stack.rs` and logical CPU IDs.

### Shared UEFI handoff (`crates/kernel/src/boot.rs`)
- The entry point passes the only `BootServices` token to `arch::start`. Borrow it for discovery and close all protocols before passing it to `exit`. The token stays on the bootstrap processor.
- `platform::discover` borrows the token inside `BootServices::exit`. A temporary UEFI memory map bounds table reads to firmware data. Drop it and all table borrows before taking the final map. Only owned descriptions leave discovery.
- `platform/acpi.rs` reads RSDT or XSDT using Rust OSDev's packed layouts with AML and allocation disabled. Check lengths and checksums before using fields. `platform/dtb.rs` uses the fallible `fdt` parser and reads the virt root devices, CPU nodes and GICv2m frame. Arm prefers a complete ACPI description, then a complete Device Tree. Both architectures keep board defaults as a fallback. The segment-zero ECAM description comes from MCFG or a generic PCI host node. The base in MCFG always corresponds to bus zero.
- `BootServices::exit` consumes the token, takes the final memory map, masks interrupts and calls `arch::early_init` to take over the console. It installs logging before adding usable conventional pages to the heap. Both targets retain the firmware's identity mappings.
- The architecture receives a fresh stack through a non-returning continuation. Switch stacks immediately. A guest needs about 340 KiB, while OVMF supplies a 128 KiB stack and the allocator can own the memory below it.

### AArch64 boot (`arch/aarch64/`)
- `boot.rs` borrows the owned virt description in x0 across the stack switch. The old stack remains live until those values have been copied into the drivers. On the kernel stack it hands the unique GICv2 and EL1 virtual timer handles to `Interrupts::start` in `interrupts.rs`. The BSP transfers `Interrupts` to the vector handler before unmasking IRQs. `mod.rs` runs the kernel and handles shutdown.
- QEMU virt with GICv2 supports one to eight CPUs. After ExitBootServices the kernel keeps the firmware's identity mappings, takes over the PL011 and moves to its own stack. The PL011 requires exclusive access, so a panic inside a locked log write skips the fallback diagnostic.
- `pci.rs` checks the firmware mappings with AT and PAR_EL1 before accessing ECAM. Each page must be readable device memory at its physical address. The kernel skips enumeration on a missing or unsuitable window. Driver binding requires writable ECAM and a GICv2m MSI frame from MADT or Device Tree. The supported virt host uses coherent identity DMA. An SMMU, missing route or read-only ECAM leaves only the read-only scan.
- The BSP reserves up to 16 edge-triggered SPIs for MSI-X. Each allocated SPI has a permanent signal. The BSP IRQ handler raises the signal for the acknowledged SPI before ending the interrupt. Debug builds record the first delivery and log it later in task context. BARs must be identity-mapped device memory and DMA buffers must be identity-mapped write-back RAM. Order ring writes before queue enable and notification with `Platform::dma_write_barrier`.
- `smp.rs` uses `smccc` for PSCI CPU_ON via HVC at EL1. Check FADT flags and enabled MADT GICC entries or the Device Tree PSCI method and CPU nodes. Keep the BSP at logical index zero regardless of firmware order. Every AP gets a permanent handoff and stack. The trampoline restores the BSP's identity mappings and FP access before entering Rust. Wait up to 100 ticks for the first executor poll before opening each mailbox. Keep the handoff alive even on timeout.
- `exception.rs` installs the 2 KiB-aligned EL1 table in `vectors.S` on the BSP. APs inherit VBAR_EL1 in the PSCI trampoline. The UEFI target disables the red zone. Entry uses the interrupted kernel stack, preserves volatile integer registers, all NEON registers, FPCR, FPSR and return state, and calls Rust with IRQs masked. Only current-EL IRQs and the exact debug probe breakpoint may resume. Keep the handler allocation-free and leave serial output to tasks except on fatal faults.
- Only the BSP unmasks IRQs. The handler alone services GICv2, rearms the timer and publishes ticks. Mask IRQs before the final executor readiness check. Single-CPU boots use WFI. SMP uses WFE and a barrier before SEV so remote jobs and completions can wake idle executors. Debug boots test exception return on each CPU, timer delivery inside a non-yielding poll, each AP's mailbox and timer, and lock contention.

### x86_64 boot sequence (`crates/kernel/src/arch/x86_64/boot.rs`, `mod.rs`)
The order is load-bearing, so it is enforced with typestates. Each stage is a token (zero-sized, apart from an application processor's id) that only the previous stage can produce, and each transition consumes it:

```rust
// In x86_64's start(firmware)
let startup = smp::prepare(&firmware); // MP Services and a page below 1 MiB
firmware.exit(move |top| {
    stack::run_on(top, move || super::bsp_main(Heap(Bsp(())), startup))
});
// in bsp_main:
let (clock, pci) = heap
    .init_cpu()           // own GDT + TSS, per-CPU block, then IDT, LAPIC (timer stopped), sti; logs "online"
    .start_clock();       // only on Interrupts<Bsp>: its LAPIC timer drives `kernel-time`; also makes the one PciRoot
let local = clock.local();
// SAFETY: The BSP is now in normal task context.
let task_context = unsafe { TaskContext::new() };
let startup = match startup {
    Ok(startup) => startup,
    Err(err) => finish(Err(KernelError::Prepare(err))),
};
work::init(startup.processors.iter().count());
run(local, task_context, async move {
    let result = clock.service.serve(async move |timer| {
        let first_ap = startup.start(local, timer, ap_main).await?;
        kernel_main(timer, Some(pci), first_ap).await?;
        Ok::<_, KernelError>(())
    }).await;
    finish(result)
})
```

- Anything that needs a stage should take its token (as `smp::prepare` takes `&BootServices`) rather than rely on call order. The `unsafe` steps live inside the transitions, each with its own `SAFETY` comment.
- `finish` turns the `Result` of preparing and starting the processors and running `kernel_main` into the QEMU exit code. It's the only place the kernel decides success or failure. It never returns: after `exit()` there is no firmware to return to, so outside QEMU it powers off (runtime `ResetSystem`) on success and halts on failure. The panic handler halts too.
- Before `exit()`, allocation is served only by a 1 MiB static early heap (`memory/mod.rs`, talc `Claim` source). A panic there is silent, because the serial port isn't up yet.
- Reaching a CPU's block before `cpu::init` on that CPU is undefined behaviour, so safe code can only do it with the `Local` that `init` returns (see Per-CPU data).
- Stacks (`memory/stack.rs`) are 1 MiB (`KERNEL_SIZE`) on every processor. `stack::leak` returns a `Top`, which isn't `Copy`, so each stack has one user, and `stack::run_on` can safely switch to it. Nothing guards their bottoms yet: that needs the kernel to own the page tables, which OVMF maps read-only.
- Tokens carry a role, `Bsp` or `Ap`. The continuation creates `Heap<Bsp>` on the new stack. Application processors run the same chain from `Heap<Ap>` to `Interrupts<Ap>`, started after `exit()`, so `trampoline::enter` makes their token (`Heap::application_processor(id)`, unsafe) and passes it to `ap_main`. The role holds the processor's `CpuId` (the BSP is `CpuId::BSP`), so `init_cpu` takes no argument. BSP-only steps exist only for `Bsp`: `start_clock` on `Interrupts<Bsp>`, so an AP can't reach `Clock` at all.

### Application processors (`smp.rs`, `trampoline.rs`)
- Every application processor joins an executor on startup: `ap_main` brings it online, then runs `work::serve(id)` as its root future. That runs the jobs in the processor's mailbox one at a time, and halts in between (its timer is stopped, so only a wake-up IPI ends the halt). `work::mailbox(cpu)` looks up the mailbox. Its `spawn` method accepts a `Send` future and returns a `JoinHandle` for its output, or `None` if admission is closed. Debug SMP probes use the `work::spawn_on` shorthand. `bsp_main` sets up the runtime and mailboxes with `work::init` before the first spawn. On both architectures `work::wait_for_worker` gives each AP 100 ticks to poll its worker. Only the BSP opens the mailbox, using `Mailbox::try_open_running` so a stalled AP cannot block the readiness check. On x86 this deadline starts after trampoline arrival. Run `bash scripts/test-smp.sh` to check both phases and sparse CPU IDs.
- `kernel-runtime` owns the growable per-CPU FIFO. `Mailbox::take_worker` grants exactly one worker and `Worker::serve` consumes it. The worker can be claimed before the BSP opens the mailbox. Dropping the worker permanently closes the mailbox and cancels running and queued jobs. `JoinHandle` and `JoinError` re-export `futures_channel::oneshot::Receiver` and `Canceled`. A cancelled job returns `Err(JoinError)`. Dropping or closing the handle leaves the job running.
- Each mailbox uses an Embassy `Signal` to wake the worker. Notifications may coalesce. The queue and signal use Maitake spinlocks in task context. Interrupts keep using `IrqSignal`. Embassy clones wakers while holding a signal lock, so executor waker clones must remain free of callbacks into these signals.
- UEFI MP Services only runs code on application processors until boot services are exited, after which the firmware parks them again. So it is only used for discovery. The kernel starts them itself with INIT and startup IPIs.
- `smp::prepare` gathers everything before `exit()`: the processors, each startable one's IPI destination, and the trampoline page, which is only reserved if there are application processors to start. Any failure there fails the boot, so starting (`Startup::start`, which consumes the `Startup`) can only fail with `Timeout`.
- A startup IPI starts a processor in real mode at a page below 1 MiB. The trampoline code (`global_asm!`) is copied into that page and takes the processor through protected mode into long mode. It uses the BSP's CR0, CR3, CR4 and EFER (minus PCIDE and LMA, which can't be set yet), then calls `trampoline::enter` on a fresh kernel stack. That switches to the kernel's boot GDT (`gdt::load_boot`), so the processor stops depending on the handoff before it signals arrival, and calls `ap_main(heap)`, whose `Heap<Ap>` carries the id.
- The trampoline code only addresses memory relative to its page. Its data is a `repr(C)` `Handoff` at a fixed offset in the same page, whose field offsets the assembly gets from `offset_of!` `const` operands.
- `Startup::start` is async: a loop over the processors to start, one at a time, timing each on the `Timer`. `Armed::launch` consumes the trampoline and writes the next processor's part of the handoff; the processor signals `arrived` once it no longer needs it, and only then does `Launch::land` give the trampoline back. A processor that doesn't arrive within about a second fails the boot, and its launch never gives the trampoline back, since the processor might still turn up and read its handoff.
- The handoff has two parts: `shared`, written once by `Trampoline::arm(main)` (the trampoline's GDT and far pointers, the BSP's control registers, `enter` and `main`), and `next`, written for each processor by `Armed::launch(id)` (its stack, `id` and `arrived`). `Launch::land` gives back the `Armed` trampoline, so the next launch only writes `next`.
- Both parts are built as plain data (`Shared::new`, `Next::new`), the shared one from `ControlRegisters::read().for_startup()`. The trampoline's selectors are computed from the positions its GDT is filled in by.

### Per-CPU data (`cpu.rs`)
- Each CPU's `Cpu` block is reached through its GS base (`gs:[0]` holds a self-pointer).
- Access needs a `cpu::Local`, the proof that this processor's block exists, which `cpu::init` returns and the `Interrupts`/`Clock` tokens carry. It is `Copy` but not `Send`, since it only holds on the processor that made it. `local.with(|cpu| ...)` disables interrupts and, being a closure, can't be held across an `.await`; `local.with_lapic` is the one place that borrows the LAPIC. Interrupt and exception handlers, which can't be handed one, use `unsafe { Local::assume() }`, sound because `init_cpu` only loads the IDT after `cpu::init`.
- The block's contents need not be `Send`/`Sync`. The LAPIC handle (x2apic's `LocalApic` is deliberately `!Send`) lives there.

### Descriptor tables and exceptions (`gdt.rs`, `exception.rs`)
- The kernel owns its GDT; nothing uses the firmware's after `init_cpu`. Every processor has its own table (for its own TSS), but all start with the same `SEGMENTS`, built with `from_raw_entries`, so `KERNEL_CODE`/`KERNEL_DATA` mean the same thing everywhere. IDT entries name `KERNEL_CODE` explicitly (`exception::gate`) rather than copying whatever CS holds.
- Double fault, NMI and machine check each run on their own 32 KiB interrupt stack (`gdt::InterruptStack`), so a double fault from a bad stack pointer is reported instead of triple faulting. The TSS must be loaded before the IDT, which `init_cpu` does in that order, in one step.
- A breakpoint logs and resumes. Every other exception becomes a `Fault` (plain data with a `Display` impl) and panics as `cpu N: <fault> at <rip>`, with CR2 and the error code where the processor gives them. The `exceptions!` list in `exception.rs` is the one place that names every exception: it generates the plain handlers and the whole IDT wiring, including which exceptions get their own interrupt stack.

### Interrupts and async
- Handlers (`int.rs`) do the minimum: record the event and wake a waker, inside `serve`, which sends the EOI afterwards. The spurious handler must not EOI, so it doesn't use it.
- Anything a handler wakes must be interrupt-safe (lock-free). Logic belongs in async tasks.
- `kernel-time` provides the single Embassy time driver. Only the BSP runs its LAPIC timer. Each interrupt advances the atomic tick count and raises an `IrqSignal`. Boot takes the sole `kernel_time::Clock` and consumes it in `serve`, which dispatches alarms alongside kernel work. The static `Timer` handle can be shared across processors while the service runs.
- The nominal 100 Hz rate is uncalibrated. Use ticks for guest sleeps and driver timeouts. `sleep(n)` waits until the next tick plus n full periods, `next_tick()` waits for one tick, and `within` checks through the deadline. Poll timers with Embassy executor wakers. All CPUs share one integrated timer queue, which stores the earliest deadline in each task. Cancellation can cause an early wake, after which polling registers any remaining alarms. The queue wakes tasks under its lock, so `__pender` must never poll or schedule timers inline.
- `kernel_runtime::Runtime` starts one `embassy_executor::raw::Executor` and one permanent root task per processor. Embassy owns the task wakers and runnable queue. The root can hold processor-local state. Futures within it use `embassy-futures` for concurrency and `futures-util` for fallible joins. Dynamic jobs share the mailbox worker's task storage. Dropping a plain job handle detaches the job.
- `work::run` derives the logical CPU from the wake target and polls the local executor. After every batch the architecture gets a shared reference to the executor for its readiness check. Keep the final check inside the interrupt mask on x86_64. On Arm, the BSP masks IRQs around the final readiness check and wait. APs keep IRQs masked.
- Register the CPU's `WakeTarget` in an Embassy Sync `OnceLock` before spawning, since spawn immediately calls `__pender`. The callback in `work.rs` uses the logical CPU index to look up the target without locking, sets readiness and calls `arch::wake`. On x86_64 a remote wake sends an IPI on vector 35. The handler only acknowledges it.
- Only the owning CPU polls the executor. `Executor::poll` clears readiness before polling so wakes during the poll survive. The x86_64 loop checks `is_pending` with interrupts masked in `kernel_interrupts::wait_for_interrupt` before enabling interrupts and halting. Keep polling out of `__pender` and interrupt handlers.
- `arch/critical.rs` supplies the global `critical-section` hooks required when linking Embassy Sync on UEFI. They mask interrupts and use a nonzero key for nested ownership across CPUs. On x86_64 this is the unique GS base installed by `cpu::init`. On Arm it is the MPIDR affinity plus one. Keep them out of early startup, NMI and fault handlers. Debug boots exercise interrupt restoration on every processor. When an AP is available it holds the global section until the BSP observes contention, then both check ownership and interrupt restoration.
- Data shared across CPUs and interrupt handlers goes behind a `kernel_interrupts::IrqMutex`. It masks local interrupts around an Embassy Sync blocking mutex with a per-lock Maitake spinlock. Debug boots check interrupt restoration on each CPU and exercise `try_with` against a lock held by an AP when available. Its data is only reachable in a closure (`with`), not through a guard, so locks and critical sections always end in reverse order. If the log is held when the kernel panics (`try_with`), the message goes through `arch::EmergencyConsole` instead. The allocator (`memory/mod.rs`) and the log use it, so handlers may allocate, free and log. Per-CPU data keeps `RefCell` behind `Local::with` instead: there, contention can only be re-entry on the same processor, which a `RefCell` reports and a spin lock would hang on.

### Device drivers (`crates/kernel-devices`, `drivers/*`, `crates/virtqueue`, `drivers.rs`)
The rule is that whoever can stop a device owns all the memory it can reach. A borrow can't guarantee that, since safe code can leak a future, and the device would then keep writing to freed memory.

- **Platform drivers** run without PCI discovery or allocation. AArch64 uses the firmware-configured PL011 via `driver-pl011`. On x86_64, `driver-pci-config` owns the configuration port pair and serializes each selector and data transaction. The x86_64 boot sequence opens the selected serial port through `driver-uart16550` and installs both its normal TTY and its bounded emergency writer. The runner enables the kernel's `qemu-exit` feature even with `--no-default-features`. Only enable it when the debug-exit port is reserved. The runner and kernel share the port and status codes through `driver-qemu-exit`.
- **PCI drivers:** each driver is its own crate, which depends on `kernel-devices` (PCI, virtio transport) and never on the kernel. What those need from the kernel comes through two traits: `Platform` (configuration space, mapping, DMA, interrupts; `unsafe` to implement) and `Timer`. The kernel’s `DeviceTimer` adapter keeps `kernel-time` independent of PCI.
- **Adding a PCI driver**. Create `drivers/<name>` with package name `driver-<name>`, implement `kernel_devices::pci::driver::Driver`, gate the optional kernel dependency with a feature and forward it from the root. Add a `Registration::new::<D, Boot>()` entry in `crates/kernel/src/drivers.rs` and implement `Diagnostic<D, Interface>` for `Boot`. Return `Ok(None)` for devices with no published reader. The workspace includes `drivers/*` and CI selects `driver-*` packages automatically.
- **Runtime binding**. The first matching registration wins. The registry collects one pinned task per matched PCI function before any device is claimed. Embassy polls them together on the BSP. Each task has one 500-tick budget shared by `Driver::start` and the kernel’s boot check. Drivers must yield while waiting and tolerate cancellation. Log every failure immediately with the driver name and PCI address and return the first error after draining all tasks. No other driver retries a claimed device. EDU uses only the first two registers in BAR 0. It needs neither DMA nor interrupts.
- **Device lifetime**. `Driver::start` returns the live device. Poll a checked device’s service alongside pending starts. If a service fails, drop it once and record the fault before draining the remaining starts. After successful startup, `Devices::next_failure` polls the same services alongside guest work without a startup deadline. It removes only the failed device so the kernel can keep polling survivors during shutdown. Dropping the set stops the remaining devices. Keep sample reads and serial output in the kernel. Never log entropy bytes.
- **Finding and claiming:** Both architectures use `pci::scan` to read PCI IDs and multifunction flags. Its `Identity` values contain only data. The architecture creates the only `PciRoot` in `start_clock` on x86_64 or `Pci::open` on Arm (`unsafe`, which is also where the firmware's BAR addresses are taken on trust). `pci::enumerate` consumes it and yields each function once, as a `Found`, which can only be looked at. `Found::claim` consumes that, stops whatever the firmware had the device doing, and returns the driver's `Function`.
- **Registers:** The unsafe `Function::registers` requires control of logical aliases across capabilities. It hands out each range of a BAR once, as a `safe-mmio` `UniqueMmioPointer`, after checking its bounds, alignment and mapping. Everything a device says about itself (offsets, lengths, indices) is checked before use. Registers that hold addresses stay private to the transport.
- **DMA:** `Function::start_dma` is `unsafe`, and only `virtio::Stopped` calls it. Drivers use `virtqueue`, whose `Running` owns the rings and every buffer in flight, stops the device when dropped, and leaks the memory if the device won't stop. Buffers go in whole and come back in a `Filled`, so dropping a request is always safe: the queue keeps the buffer until the device returns it.
- The kernel uses **protocol types** from `pci_types` for the command and status registers, along with its BAR count. Write zeros to the status half when changing the command to preserve write-one-to-clear flags. `virtio-spec` supplies device IDs, status flags, PCI capabilities and split-ring entries. `zerocopy` decodes bounded configuration snapshots. Live registers use `safe-mmio` and the rings retain their volatile accesses and atomic indices.
- **Entropy:** `&Entropy` implements `embedded_io_async::Read`. Nonempty reads wait for capacity with the FIFO semaphore in `Running::fill_wait`. Each descriptor stays reserved until both the device and the caller release it. `Running::fill` and `random::<N>()` still report a full queue immediately. Exact reads and `random::<N>()` reuse a bounded DMA allocation across short responses. The device never sees the caller's slice.
- **Set-up order** is a chain of typestates, like booting: `virtio::Reset`, `Negotiated`, then `Prepared`. `Prepared::start` safely pairs the stopped transport with its negotiated queue. The low-level `Running::start` is unsafe because the caller must establish queue size and DMA compatibility.
- **Interrupts** are MSI-X only, on vectors 48 to 63, which are never reused, so a late interrupt can't reach another driver. The handler only raises the vector's `IrqSignal`. `Interrupt::serve` runs a driver's service function first and then after every interrupt, so an event can't be missed.
- **The entropy driver** lends `&Entropy` through `VirtioRng::with_entropy` during the boot check. Both boot and live operation use the same `Driver::service` implementation. Only the registered task consumes interrupts after startup. `Devices::first_interface` selects the lowest-address reader. Its weak handle stays on the BSP. A pending read holds the queue until completion or cancellation, so keep it inside the supervised work. The smoke check cancels a read after one poll and allows 500 ticks for an exact 16-byte retry. A timeout or read error follows the guest cancellation and drain path.
- **Limits so far:** one queue per device, of single device-writable buffers; modern virtio devices only; no IOMMU.

### Dependency notes
- With `embassy-executor` 0.10.0 and `embassy-time-queue-utils` 0.3.2, Miri flags the first integrated timer registration in `TaskRef::timer_queue_item` (Stacked Borrows) or the write to `expires_at` (Tree Borrows). Recheck upgrades with `cargo miri test --locked -p kernel-time full_periods_and_coalesced_ticks` and again with `MIRIFLAGS="-Zmiri-tree-borrows"`.
- x2apic's IPI functions write `dest` into the upper half of the ICR as is, which is only right in x2APIC mode. In xAPIC mode the APIC ID belongs in the top byte, so always go through `int::ipi_destination`. Otherwise an IPI meant for APIC 1 goes to APIC 0, the BSP. QEMU without KVM gives xAPIC mode.
- `wasmi` is built with `default-features = false`. Keep `validate` (otherwise guest modules aren't validated) and `auto-dispatch` (otherwise unoptimised builds use tail-call dispatch that grows the kernel stack on every wasm instruction). Guests are compiled eagerly (`CompilationMode::Eager`): a lazy compile burns fuel, and running out there is a plain error rather than a resumable call. Running a guest takes about 340 KiB of kernel stack.

## Code style

The owner prefers **async**, **pure data / immutability**, and **functional style**:
- Keep side effects (hardware access, logging, global state) at the edges.
- Pass plain data between pure functions.
- Model event sources as futures/streams rather than callbacks.
- Prefer iterator/stream combinators and expression-oriented code over mutable loops where it reads naturally.

Other conventions in this codebase:
- Every `unsafe` block gets a `// SAFETY:` comment, and every `unsafe fn` a `# Safety` doc section. All crates are edition 2024, so the body of an `unsafe fn` isn't an unsafe context: wrap each unsafe operation in its own narrow `unsafe {}` block, whose `SAFETY` comment points back to the caller's obligations.
- Comments explain why, not what.
- `macro_rules!` expansions must not end in a trailing `;`: using such a macro in expression position is a hard error on current nightly.
- Build and boot both debug and release before committing. Keep dependency updates one crate per commit, each verified by a boot.
