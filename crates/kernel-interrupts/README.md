# kernel-interrupts

Cross-platform `no_std` interrupt abstractions for bare-metal Rust kernels.

`kernel-interrupts` uses Rust's type system to represent critical sections, interrupt-context-only operations, end-of-interrupt (EOI) completion, and lock-free async wakeups.

## Supported Architectures

- `x86_64`
- `aarch64`
- `riscv32` / `riscv64`

## Modules & Abstractions

- `critical` — Capability-based critical sections (`CriticalSection`, `without_interrupts`) and per-CPU interior mutability (`IrqCell`).
- `sync` — `IrqMutex` and `RawIrqMutex` (`lock_api`-based spin locks that disable local interrupts while held).
- `signal` — `IrqSignal`, a zero-allocation, lock-free bridge from interrupt handlers to `async`/`.await` tasks.
- `context` — Execution context markers (`Context`, `IrqContext`, `TaskContext`) for compile-time context tracking.
- `controller` — `InterruptController` trait and a `#[must_use]` `PendingEoi` token that reminds handlers to complete non-spurious interrupts.
- `line` — Owned device interrupt sources, masked setup, level-triggered servicing, and conditional line reuse.
- `arch` — Low-level interrupt masking and idle primitives (`enable_interrupts`, `disable_interrupts`, `interrupts_enabled`, `wait_for_interrupt`).

## Device interrupt lifecycle

An `IrqSource` owns a device source and its route. Its unsafe implementation
must mask and bind the source without enabling it, and provide bounded,
interrupt-safe operations. An `IrqLine` starts masked; after device setup, the
driver explicitly unmasks it. For level-triggered sources, the handler masks
before EOI, and the driver clears the device condition before unmasking again.
Sources that cannot mask in interrupt context must not claim level support.

On drop, the line masks the source and tries to drain deliveries, including
those already accepted or running on another processor. A successful drain
allows the signal to be reset and the line reused. If the source cannot prove
that all such deliveries have completed, its line and source are retired
permanently. A mask alone or a software signal reset is not a drain.
The current x86 kernel has no hardware `IrqSource` implementation; a real
device/controller driver must supply these guarantees before using this API.

## How to Use

Add `kernel-interrupts` to your `Cargo.toml`:

```toml
[dependencies]
kernel-interrupts = { path = "../kernel-interrupts" }
```

### 1. Critical Sections & Per-CPU Data (`without_interrupts`, `IrqCell`)

Use `without_interrupts` to run a closure with interrupts masked on the current processor and restore the previous interrupt state on return. Combine it with `IrqCell<T>` for data shared between normal code and interrupt handlers on the *same* processor:

```rust
use kernel_interrupts::{CriticalSection, IrqCell, without_interrupts};

struct PerCpu {
    counter: IrqCell<u64>,
}

fn increment(per_cpu: &PerCpu) {
    without_interrupts(|cs: CriticalSection<'_>| {
        per_cpu.counter.with(cs, |count| {
            *count += 1;
        });
    });
}
```

### 2. Cross-Processor IRQ-Safe Locking (`IrqMutex`)

When data is shared across multiple processors *and* accessed from interrupt handlers, use `IrqMutex<T>`. It disables local interrupts before acquiring the spin lock and restores the previous interrupt state when the guard is dropped, preventing an interrupt handler on the same processor from deadlocking on a lock it interrupted:

```rust
use kernel_interrupts::IrqMutex;

static SHARED_STATE: IrqMutex<u64> = IrqMutex::new(0);

fn update_shared() {
    let mut guard = SHARED_STATE.lock();
    *guard += 1;
}
```

### 3. Signaling Async Tasks from Interrupts (`IrqSignal`)

Use `IrqSignal` to wake an `async` task from an interrupt handler without allocating or spinning. Multiple raises before the task polls are coalesced into a single wakeup, and one task may wait on a signal at a time:

```rust
use kernel_interrupts::{IrqContext, IrqSignal};

static TICK_SIGNAL: IrqSignal = IrqSignal::new();

// Called inside an interrupt handler:
fn on_timer_interrupt(ctx: &IrqContext<'_>) {
    TICK_SIGNAL.raise(ctx);
}

// Awaited in an async task:
async fn wait_for_ticks() {
    loop {
        TICK_SIGNAL.wait().await;
        // Handle tick in task context...
    }
}
```

### 4. Interrupt Controllers & EOI Completion (`InterruptController`, `PendingEoi`)

Implement `InterruptController` for your hardware controller (such as an x86_64 LAPIC, AArch64 GIC, or RISC-V PLIC/CLINT), then wrap delivered non-spurious interrupts in `PendingEoi`. Its `#[must_use]` attribute reminds handlers to call `complete()`; it does not prevent the token from being dropped without completing it. Calling `complete()` consumes the token, so that token can issue EOI only once. Spurious handlers should never receive one:

```rust
use kernel_interrupts::{InterruptController, IrqContext, PendingEoi};

struct MyController;

impl InterruptController for MyController {
    type Line = u8;
    type Destination = u32;

    unsafe fn end_of_interrupt(&self, _line: Self::Line) {
        // Issue hardware EOI for `_line`
    }
}

fn handle_irq(controller: &MyController, line: u8) {
    // SAFETY: Executing inside an active, non-spurious interrupt handler for `line`.
    let ctx = unsafe { IrqContext::enter() };
    // SAFETY: `line` is in service on `controller` and requires an EOI.
    let eoi = unsafe { PendingEoi::new(&ctx, controller, line) };

    // ... handle the interrupt using `&ctx` ...

    eoi.complete();
}
```

### 5. Low-Level Masking & Idle (`arch`, `TaskContext`)

For executor idle loops or early boot setup, use the re-exported architecture primitives:

```rust
use kernel_interrupts::{
    TaskContext, disable_interrupts, enable_interrupts, interrupts_enabled, wait_for_interrupt,
};

fn idle_until_ready(has_work: impl FnOnce() -> bool) {
    // SAFETY: Called from normal task/executor context, outside any interrupt handler.
    let task_ctx = unsafe { TaskContext::new() };

    // SAFETY: No `CriticalSection` token is live and `task_ctx` is non-interrupt context.
    unsafe {
        wait_for_interrupt(&task_ctx, has_work);
    }
}

fn toggle_interrupts() {
    let were_enabled = interrupts_enabled();
    disable_interrupts();
    if were_enabled {
        // SAFETY: No `CriticalSection` token is live on this processor.
        unsafe { enable_interrupts() };
    }
}
```
