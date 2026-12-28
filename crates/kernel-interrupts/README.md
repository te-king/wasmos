# kernel-interrupts

Cross-platform `no_std` interrupt abstractions for bare-metal Rust kernels.

Use `IrqContext` for operations that require a handler, `without_interrupts` for CPU-local state, and `IrqMutex` for shared state.

## Supported Architectures

- `x86_64`
- `aarch64`

## Modules & Abstractions

- `critical` — Local interrupt masking with `without_interrupts`.
- `sync` — `IrqMutex`, a spin lock that disables local interrupts while held.
- `signal` — `IrqSignal`, a zero-allocation, lock-free bridge from interrupt handlers to `async`/`.await` tasks.
- `context` — `handle` gives the handler an `IrqContext` and acknowledges the interrupt when the handler returns.
- `arch` — Low-level interrupt masking with `disable_interrupts`, `enable_interrupts` and `interrupts_enabled`.

## How to Use

Add `kernel-interrupts` to your `Cargo.toml`:

```toml
[dependencies]
kernel-interrupts = { path = "../kernel-interrupts" }
```

### 1. Critical Sections (`without_interrupts`)

Pass a synchronous, zero-argument closure. When interrupts are enabled on entry, a `scopeguard` restores them on return or unwind. Nested calls and calls from masked handlers leave interrupts masked. Other processors can keep running.

```rust
use kernel_interrupts::{interrupts_enabled, without_interrupts};

without_interrupts(|| {
    assert!(!interrupts_enabled());
});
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

Either a task or an interrupt handler can call `IrqSignal::raise()` without a context token. Multiple raises before the task polls are coalesced into a single wakeup, and one task may wait on a signal at a time:

```rust
use kernel_interrupts::{IrqContext, IrqSignal};

static TICK_SIGNAL: IrqSignal = IrqSignal::new();

// Called inside an interrupt handler:
fn on_timer_interrupt(_ctx: &IrqContext<'_>) {
    TICK_SIGNAL.raise();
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
    unsafe { handle(acknowledge, |_| TICK_SIGNAL.raise()) };
}
```

### 5. Low-level masking

Use `unsafe { enable_interrupts() }` only after the CPU can handle interrupts and all sections relying on the mask have ended. Keep the final readiness check and sleep instruction together in the architecture's executor loop. On x86_64, the idle path pairs STI with HLT. On AArch64, the kernel chooses WFI or WFE based on the wake sources.
