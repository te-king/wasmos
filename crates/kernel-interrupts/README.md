# kernel-interrupts

Cross-platform `no_std` interrupt abstractions for bare-metal Rust kernels.

`kernel-interrupts` uses Rust's type system to represent critical sections, interrupt-context-only operations, end-of-interrupt (EOI) completion, and lock-free async wakeups.

## Supported Architectures

- `x86_64`
- `aarch64`

## Modules & Abstractions

- `critical` — Capability-based critical sections (`CriticalSection`, `without_interrupts`).
- `sync` — `IrqMutex`, a spin lock that disables local interrupts while held.
- `signal` — `IrqSignal`, a zero-allocation, lock-free bridge from interrupt handlers to `async`/`.await` tasks.
- `context` — Execution context markers (`Context`, `IrqContext`, `TaskContext`) for compile-time context tracking, and `handle`, which runs a handler and acknowledges its interrupt.
- `arch` — Low-level interrupt masking and idle primitives (`enable_interrupts`, `disable_interrupts`, `interrupts_enabled`, `wait_for_interrupt`).

## How to Use

Add `kernel-interrupts` to your `Cargo.toml`:

```toml
[dependencies]
kernel-interrupts = { path = "../kernel-interrupts" }
```

### 1. Critical Sections (`without_interrupts`)

Use `without_interrupts` to run a closure with interrupts masked on the current processor and restore the previous interrupt state on return. The `CriticalSection` token proves they are masked, and can't leave the closure:

```rust
use kernel_interrupts::{CriticalSection, IrqSignal, without_interrupts};

fn raise_unobserved(signal: &IrqSignal) {
    without_interrupts(|cs: CriticalSection<'_>| signal.raise(&cs));
}
```

### 2. Cross-Processor IRQ-Safe Locking (`IrqMutex`)

When data is shared across multiple processors *and* accessed from interrupt handlers, use `IrqMutex<T>`. It disables local interrupts before acquiring the spin lock and restores them afterwards, so an interrupt handler can't deadlock on a lock its own processor holds:

```rust
use kernel_interrupts::IrqMutex;

static SHARED_STATE: IrqMutex<u64> = IrqMutex::new(0);

fn update_shared() {
    SHARED_STATE.with(|state| *state += 1);
}
```

Each `IrqMutex` wraps an Embassy Sync blocking mutex with its own Maitake spinlock. The closure finishes and releases the lock before local interrupts are restored. This also works during early boot, before the global critical-section hooks are available. Use `try_with` to return immediately if the lock is busy, as the panic logger does.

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

The signal pairs a pending bit with `atomic_waker::AtomicWaker`. A waiter checks the bit again after registering to catch raises racing registration. Use an interrupt-safe waker and call `clear_waker` when the service stops. Clearing the waker preserves pending work.

### 4. Handling Interrupts (`handle`)

Wrap each handler's body in `handle`. It passes the body an `IrqContext` that can't outlive the handler, then acknowledges the interrupt exactly once. Spurious interrupts must not be acknowledged, so their handlers don't use it:

```rust
use kernel_interrupts::{IrqSignal, handle};

static TICK_SIGNAL: IrqSignal = IrqSignal::new();

fn timer_handler(acknowledge: impl FnOnce()) {
    // SAFETY: Only called from the timer's interrupt handler, for an interrupt in service.
    unsafe { handle(acknowledge, |ctx| TICK_SIGNAL.raise(ctx)) };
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
