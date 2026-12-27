use std::{
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use kernel_wasm::{Error, Host, Program, run};
use wasmi::TrapCode;

#[derive(Default)]
struct TestHost {
    output: Mutex<Vec<String>>,
    sleeps: Mutex<Vec<u64>>,
}

impl Host for TestHost {
    fn print(&self, text: &str) {
        self.output.lock().unwrap().push(text.to_owned());
    }

    async fn sleep(&self, ticks: u64) {
        self.sleeps.lock().unwrap().push(ticks);
        embassy_futures::yield_now().await;
    }
}

fn module(body: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module
        (import "host" "wasmos_print" (func $print (param i32 i32)))
        (import "host" "wasmos_sleep" (func $sleep (param i64)))
        {body})"#
    ))
    .unwrap()
}

// A trap or short synchronous guest must complete on the first poll.
fn immediate(wasm: &[u8], host: &TestHost) -> Result<(), Error> {
    let Poll::Ready(result) = pin!(run(wasm, host)).poll(&mut Context::from_waker(Waker::noop()))
    else {
        panic!("unexpected suspension");
    };
    result
}

#[test]
fn sleep_suspends_then_resumes_at_the_next_instruction() {
    let wasm = module(
        r#"
        (memory (export "memory") 1)
        (data (i32.const 0) "ab")
        (func (export "main")
            i32.const 0 i32.const 1 call $print
            i64.const 5 call $sleep
            i32.const 1 i32.const 1 call $print
            i64.const -1 call $sleep)"#,
    );
    let host = TestHost::default();
    let mut guest = pin!(run(&wasm, &host));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(guest.as_mut().poll(&mut cx).is_pending());
    assert_eq!(*host.output.lock().unwrap(), ["a"]);
    assert_eq!(*host.sleeps.lock().unwrap(), [5]);
    assert!(guest.as_mut().poll(&mut cx).is_pending());
    assert_eq!(*host.output.lock().unwrap(), ["a", "b"]);
    assert_eq!(*host.sleeps.lock().unwrap(), [5, u64::MAX]);
    assert!(matches!(guest.poll(&mut cx), Poll::Ready(Ok(()))));
}

#[test]
fn print_chunks_at_utf8_boundaries() {
    let prefix = "x".repeat(255);
    let wasm = module(&format!(
        r#"
        (memory (export "memory") 1)
        (data (i32.const 0) "{prefix}🦀!")
        (func (export "main") i32.const 0 i32.const 260 call $print)"#
    ));
    let host = TestHost::default();
    immediate(&wasm, &host).unwrap();
    assert_eq!(*host.output.lock().unwrap(), [prefix, "🦀!".into()]);
}

#[test]
fn invalid_utf8_is_rejected_before_any_output() {
    let wasm = module(
        r#"
        (memory (export "memory") 1)
        (data (i32.const 4095) "\ff")
        (func (export "main") i32.const 0 i32.const 4096 call $print)"#,
    );
    let host = TestHost::default();
    assert!(
        immediate(&wasm, &host)
            .unwrap_err()
            .to_string()
            .contains("UTF-8")
    );
    assert!(host.output.lock().unwrap().is_empty());
}

#[test]
fn print_checks_the_entire_memory_range() {
    let host = TestHost::default();
    for (ptr, len) in [(65535, 2), (-1, 2), (1, -1)] {
        let wasm = module(&format!(
            r#"
            (memory (export "memory") 1)
            (func (export "main") i32.const {ptr} i32.const {len} call $print)"#
        ));
        assert_eq!(
            immediate(&wasm, &host).unwrap_err().as_trap_code(),
            Some(TrapCode::MemoryOutOfBounds)
        );
    }
    assert!(host.output.lock().unwrap().is_empty());
}

#[test]
fn print_requires_an_exported_memory() {
    let wasm = module(r#"(memory 1) (func (export "main") i32.const 0 i32.const 0 call $print)"#);
    let err = immediate(&wasm, &TestHost::default()).unwrap_err();
    assert!(err.to_string().contains("memory"));
}

#[test]
fn validation_and_entry_signature_are_enforced() {
    let host = TestHost::default();
    assert!(immediate(b"malformed", &host).is_err());
    for body in [
        r#"(func (export "main") i32.add)"#,
        r#"(func (export "other"))"#,
        r#"(func (export "main") (param i32))"#,
        r#"(func (export "main") (result i32) i32.const 0)"#,
    ] {
        assert!(immediate(&module(body), &host).is_err(), "{body}");
    }
}

#[test]
fn start_cannot_suspend() {
    let wasm = module(
        r#"
        (func $init i64.const 1 call $sleep)
        (start $init)
        (func (export "main"))"#,
    );
    let host = TestHost::default();
    assert!(
        immediate(&wasm, &host)
            .unwrap_err()
            .to_string()
            .contains("wasmos_sleep")
    );
    assert!(host.sleeps.lock().unwrap().is_empty());
}

// A finite loop keeps the tests bounded even if metering is disabled.
const BUSY: &str = r#"
    (func $busy (local $n i32)
        i32.const 2000000 local.set $n
        (loop
            local.get $n i32.const 1 i32.sub local.tee $n br_if 0))"#;

#[test]
fn start_has_a_finite_fuel_budget() {
    let wasm = module(&format!(r#"{BUSY} (start $busy) (func (export "main"))"#));
    let err = immediate(&wasm, &TestHost::default()).unwrap_err();
    assert_eq!(err.as_trap_code(), Some(TrapCode::OutOfFuel));
}

#[derive(Default)]
struct Wakes(AtomicUsize);
impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn busy_guest_yields_and_requests_a_repoll_each_slice() {
    let wasm = module(&format!(r#"{BUSY} (export "main" (func $busy))"#));
    let host = TestHost::default();
    let mut guest = pin!(run(&wasm, &host));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(wakes.clone());
    for expected in 1..=3 {
        assert!(
            guest
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!(wakes.0.load(Ordering::Relaxed), expected);
    }
}

#[test]
fn a_bulk_operation_larger_than_one_slice_makes_progress() {
    // At 64 bytes per fuel unit this fill needs more than 10,000 fuel.
    let wasm = module(
        r#"
        (memory (export "memory") 16)
        (func (export "main")
            i32.const 0 i32.const 65 i32.const 1048576 memory.fill
            i32.const 1048575 i32.const 1 call $print)"#,
    );
    let host = TestHost::default();
    let mut guest = pin!(run(&wasm, &host));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(guest.as_mut().poll(&mut cx).is_pending());
    for _ in 0..4 {
        if let Poll::Ready(result) = guest.as_mut().poll(&mut cx) {
            result.unwrap();
            assert_eq!(*host.output.lock().unwrap(), ["A"]);
            return;
        }
    }
    panic!("guest never received enough fuel to resume");
}

#[test]
fn shared_program_keeps_full_stores_and_output_separate() {
    let wasm = module(
        r#"
        (memory (export "memory") 32)
        (table 256 funcref)
        (data (i32.const 0) "A")
        (func (export "main")
            i32.const 0 i32.const 1 call $print
            i32.const 0 i32.const 66 i32.store8
            i64.const 1 call $sleep
            i32.const 0 i32.const 1 call $print)"#,
    );
    let program = Program::compile(&wasm).unwrap();
    let other = program.clone();
    let a = TestHost::default();
    let b = TestHost::default();
    let mut first = pin!(program.run(&a));
    let mut second = pin!(other.run(&b));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert!(matches!(second.poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(*a.output.lock().unwrap(), ["A"]);
    assert_eq!(*b.output.lock().unwrap(), ["A", "B"]);
    assert!(matches!(first.poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(*a.output.lock().unwrap(), ["A", "B"]);
}

#[test]
fn cancelling_a_guest_releases_its_pending_sleep() {
    struct Sleeping<'a>(&'a Arc<()>);
    impl Host for Sleeping<'_> {
        fn print(&self, _: &str) {
            panic!("guest resumed before sleep completed");
        }

        async fn sleep(&self, _: u64) {
            let _registration = self.0.clone();
            std::future::pending::<()>().await;
        }
    }
    let wasm = module(
        r#"
        (memory (export "memory") 1)
        (func (export "main")
            i64.const 1 call $sleep
            i32.const 0 i32.const 1 call $print)"#,
    );
    let registrations = Arc::new(());
    let host = Sleeping(&registrations);
    let mut guest = Box::pin(run(&wasm, &host));
    assert!(
        guest
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(Arc::strong_count(&registrations), 2);
    drop(guest);
    assert_eq!(Arc::strong_count(&registrations), 1);
}

#[test]
fn excessive_print_length_traps_before_utf8_validation_or_output() {
    let host = TestHost::default();
    for len in [4097, 1048576] {
        let wasm = module(&format!(
            r#"
            (memory (export "memory") 16)
            (data (i32.const 0) "\ff")
            (func (export "main") i32.const 0 i32.const {len} call $print)"#
        ));
        assert!(
            immediate(&wasm, &host)
                .unwrap_err()
                .to_string()
                .contains("length")
        );
    }
    assert!(host.output.lock().unwrap().is_empty());
}

#[test]
fn a_large_print_yields_to_a_ready_peer_and_resumes_on_character_boundaries() {
    let text = format!("{}🦀{}", "a".repeat(1023), "z".repeat(3069));
    let wasm = module(&format!(
        r#"
        (memory (export "memory") 1)
        (data (i32.const 7) "{text}")
        (func (export "main")
            i32.const 7 i32.const 4096 call $print
            i32.const 7 i32.const 1 call $print)"#
    ));
    let host = TestHost::default();
    let peer = async { assert_eq!(host.output.lock().unwrap().len(), 4) };
    let mut both = pin!(embassy_futures::join::join(run(&wasm, &host), peer));
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(wakes.clone());
    for turn in 1..=5 {
        let result = both.as_mut().poll(&mut Context::from_waker(&waker));
        if turn < 5 {
            assert!(result.is_pending());
            assert_eq!(wakes.0.load(Ordering::Relaxed), turn);
            assert_eq!(host.output.lock().unwrap().len(), turn * 4);
        } else {
            assert!(matches!(result, Poll::Ready((Ok(()), ()))));
        }
    }
    let chunks = host.output.lock().unwrap();
    assert!(chunks.iter().all(|s| s.len() <= 256));
    assert_eq!(chunks.concat(), text + "a");
}

#[test]
fn cancelling_a_suspended_print_drops_the_remaining_output() {
    let host = TestHost::default();
    let wasm = module(
        r#"
        (memory (export "memory") 1)
        (func (export "main")
            i32.const 0 i32.const 4096 call $print
            i64.const 1 call $sleep)"#,
    );
    let mut guest = Box::pin(run(&wasm, &host));
    assert!(
        guest
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(guest);
    assert_eq!(host.output.lock().unwrap().len(), 4);
    assert!(host.sleeps.lock().unwrap().is_empty());
}

#[test]
fn start_and_small_prints_share_the_first_poll_allowance() {
    let one = "i32.const 0 i32.const 1 call $print ";
    let wasm = module(&format!(
        r#"
        (memory (export "memory") 1)
        (func $init {one}) (start $init)
        (func (export "main") {})"#,
        one.repeat(8)
    ));
    let host = TestHost::default();
    let mut guest = pin!(run(&wasm, &host));
    let mut cx = Context::from_waker(Waker::noop());
    for count in [4, 8] {
        assert!(guest.as_mut().poll(&mut cx).is_pending());
        assert_eq!(host.output.lock().unwrap().len(), count);
    }
    assert!(matches!(guest.poll(&mut cx), Poll::Ready(Ok(()))));
    assert_eq!(host.output.lock().unwrap().len(), 9);
}

#[test]
fn start_traps_before_an_over_budget_print() {
    let wasm = module(
        r#"
        (memory (export "memory") 1)
        (func $init
            i32.const 0 i32.const 1 call $print
            i32.const 0 i32.const 1024 call $print)
        (start $init) (func (export "main"))"#,
    );
    let host = TestHost::default();
    assert!(
        immediate(&wasm, &host)
            .unwrap_err()
            .to_string()
            .contains("start")
    );
    assert_eq!(host.output.lock().unwrap().len(), 1);
}

#[test]
fn oversized_image_is_rejected_before_parsing() {
    let bytes = vec![0; 4 * 1024 * 1024 + 1];
    let err = immediate(&bytes, &TestHost::default()).unwrap_err();
    assert!(err.to_string().contains("4 MiB"));
}

#[test]
fn resource_limits_apply_before_start_and_rejection_leaves_the_host_usable() {
    let host = TestHost::default();
    for resources in [
        "(memory 33)",
        "(memory 1) (memory 1)",
        "(table 257 funcref)",
        "(table 1 funcref) (table 1 funcref)",
    ] {
        let wasm = module(&format!(
            r#"{resources}
            (func $init unreachable) (start $init) (func (export "main"))"#
        ));
        let err = immediate(&wasm, &host).expect_err(resources);
        assert_ne!(
            err.as_trap_code(),
            Some(TrapCode::UnreachableCodeReached),
            "{resources}"
        );
    }
    immediate(&module(r#"(memory 1) (func (export "main"))"#), &host).unwrap();
}

#[test]
fn growth_up_to_the_limit_succeeds_and_excess_returns_minus_one() {
    // Exercise both start and main. A rejected grow must preserve the size.
    let wasm = module(
        r#"
        (memory 31)
        (table 255 funcref)
        (func $init
            i32.const 1 memory.grow i32.const 31 i32.ne if unreachable end
            ref.null func i32.const 1 table.grow i32.const 255 i32.ne if unreachable end
            i32.const 1 memory.grow i32.const -1 i32.ne if unreachable end
            ref.null func i32.const 1 table.grow i32.const -1 i32.ne if unreachable end)
        (start $init)
        (func (export "main")
            i32.const 1 memory.grow i32.const -1 i32.ne if unreachable end
            ref.null func i32.const 1 table.grow i32.const -1 i32.ne if unreachable end
            memory.size i32.const 32 i32.ne if unreachable end
            table.size i32.const 256 i32.ne if unreachable end)"#,
    );
    immediate(&wasm, &TestHost::default()).unwrap();
}
