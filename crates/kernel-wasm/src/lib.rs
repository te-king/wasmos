//! Run wasmos WebAssembly guests as cooperative futures.
//!
//! Each guest has its own Wasmi store. The entry point yields between fuel
//! slices and suspends for asynchronous host calls. Start functions cannot
//! suspend, so they run with a separate, fixed fuel budget.
#![no_std]

mod host;

use host::Request;
pub use wasmi::Error;
use wasmi::{
    CompilationMode, Config, EnforcedLimits, Engine, Func, Module, ResumableCall, Store,
    StoreLimits, StoreLimitsBuilder,
};

/// Services available to one guest. The host chooses where output goes and
/// which clock supplies the guest's ticks.
pub trait Host {
    /// Write one valid UTF-8 chunk of at most 256 bytes without suspending.
    fn print(&self, text: &str);

    /// Wait for at least this many full timer periods.
    fn sleep(&self, ticks: u64) -> impl Future<Output = ()> + Send;
}

/// All imports share this allowance, including the start function and
/// the first slice of main. Refill only after a guaranteed yield.
const WRITES: usize = 4;

struct State<'h, H> {
    host: &'h H,
    writes: usize,
    starting: bool,
    limits: StoreLimits,
}

/// The fuel a guest runs on between yields. Under QEMU without KVM, wasmi
/// gets through about 300,000 a second, so this is about 35 ms; on hardware
/// it's far less, and a smaller slice would spend more time resuming.
const SLICE: u64 = 10_000;

/// The fuel a guest's start function gets. It can't be suspended, so
/// running out traps the guest.
const START_FUEL: u64 = 100 * SLICE;

/// Validate, instantiate and run a fresh guest's `main() -> ()`.
///
/// Invalid modules, failed host calls and guest traps return an error.
/// Dropping the future drops the guest and any pending sleep.
pub async fn run(wasm: &[u8], host: &impl Host) -> Result<(), Error> {
    Program::compile(wasm)?.run(host).await
}

/// Eagerly validated guest code. Clones share the compiled module and engine.
/// Each invocation has its own memory, tables, host state and fuel.
#[derive(Clone)]
pub struct Program(Module);

impl Program {
    /// Bound the input before parsing, including any debug sections.
    pub fn compile(wasm: &[u8]) -> Result<Self, Error> {
        if wasm.len() > 4 * 1024 * 1024 {
            return Err(Error::new("guest module exceeds 4 MiB"));
        }
        // Lazy compilation can run out of fuel in a non-resumable call.
        let engine = Engine::new(
            Config::default()
                .enforced_limits(EnforcedLimits::strict())
                .consume_fuel(true)
                .compilation_mode(CompilationMode::Eager),
        );
        Module::new(&engine, wasm).map(Self)
    }

    /// Run a fresh instance through its start function and `main`.
    pub async fn run(&self, host: &impl Host) -> Result<(), Error> {
        let (mut store, entry) = self.instantiate(host)?;
        let mut call = entry.call_resumable(&mut store, &[], &mut [])?;
        loop {
            call = match call {
                ResumableCall::Finished => return Ok(()),
                ResumableCall::OutOfFuel(call) => {
                    embassy_futures::yield_now().await;
                    store.data_mut().writes = WRITES;
                    store.set_fuel(refill(call.required_fuel()))?;
                    call.resume(&mut store, &mut [])?
                }
                ResumableCall::HostTrap(call) => {
                    // Only requests suspend the guest. Invalid guest input is
                    // a real trap and must propagate to the caller.
                    match call.host_error().downcast_ref::<Request>().copied() {
                        Some(Request::Sleep(ticks)) => host.sleep(ticks).await,
                        Some(Request::Print(mut output)) => loop {
                            embassy_futures::yield_now().await;
                            store.data_mut().writes = WRITES;
                            if output.write((&mut store).into())? {
                                break;
                            }
                        },
                        None => return Err(call.into_host_error()),
                    }
                    call.resume(&mut store, &[], &mut [])?
                }
            };
        }
    }

    fn instantiate<'h, H: Host>(&self, host: &'h H) -> Result<(Store<State<'h, H>>, Func), Error> {
        let engine = self.0.engine();
        let limits = StoreLimitsBuilder::new()
            .instances(1)
            .memories(1)
            .memory_size(2 * 1024 * 1024)
            .tables(1)
            .table_elements(256)
            .build();
        let mut store = Store::new(
            engine,
            State {
                host,
                writes: WRITES,
                starting: true,
                limits,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(START_FUEL)?;
        let instance = host::linker(engine)?.instantiate_and_start(&mut store, &self.0)?;
        // Typed, to check the entry point's signature.
        let entry = *instance
            .get_typed_func::<(), ()>(&store, wasmos_abi::ENTRY)?
            .func();
        store.data_mut().starting = false;
        store.set_fuel(SLICE)?;
        Ok((store, entry))
    }
}

/// The fuel for the next slice of a guest whose next step needs `required`.
/// A single step can need more than a slice (bulk memory operations cost
/// fuel per byte), and a guest refilled with less would never progress.
fn refill(required: u64) -> u64 {
    SLICE.max(required)
}
