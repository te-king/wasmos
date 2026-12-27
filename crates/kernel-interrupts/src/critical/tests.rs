extern crate std;

use super::without_interrupts;
use crate::IrqMutex;
use std::panic::catch_unwind;

// Model each host thread as a CPU. Only the privileged instructions are
// replaced, so the tests run the real masking, guard and mutex code.
pub(super) mod arch {
    use super::std;
    use core::cell::Cell;

    std::thread_local! {
        static ENABLED: Cell<bool> = const { Cell::new(true) };
    }

    pub fn interrupts_enabled() -> bool {
        ENABLED.get()
    }

    pub fn disable_interrupts() {
        ENABLED.set(false);
    }

    pub unsafe fn enable_interrupts() {
        ENABLED.set(true);
    }
}

#[test]
fn nested_masks_return_the_result_and_restore_only_on_outer_exit() {
    let result = without_interrupts(|| {
        assert!(!arch::interrupts_enabled());
        let value = without_interrupts(|| {
            assert!(!arch::interrupts_enabled());
            42
        });
        assert!(!arch::interrupts_enabled());
        value
    });
    assert_eq!(result, 42);
    assert!(arch::interrupts_enabled());
}

#[test]
fn unwinding_restores_the_callers_mask() {
    for enabled in [true, false] {
        if !enabled {
            arch::disable_interrupts();
        }
        let result = catch_unwind(|| without_interrupts(|| panic!("leave the section")));
        assert!(result.is_err());
        assert_eq!(arch::interrupts_enabled(), enabled);
    }
}

#[test]
fn failed_try_lock_preserves_the_outer_mask() {
    let lock = IrqMutex::new(0);
    lock.with(|value| {
        assert!(!arch::interrupts_enabled());
        *value = 1;
        assert!(lock.try_with(|_| ()).is_none());
        assert!(!arch::interrupts_enabled());
    });
    assert!(arch::interrupts_enabled());
    assert_eq!(lock.try_with(|v| *v), Some(1));
    assert!(arch::interrupts_enabled());
}
