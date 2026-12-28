//! Panic output cannot wait for interrupts or the timer.
use super::Uart;
use core::fmt::{self, Write};

pub(super) trait PolledTx {
    fn try_send(&mut self, byte: u8) -> bool;
    fn drained(&mut self) -> bool;
}

impl PolledTx for Uart {
    fn try_send(&mut self, byte: u8) -> bool {
        Uart::try_send(self, byte)
    }
    fn drained(&mut self) -> bool {
        Uart::drained(self)
    }
}

// One budget covers every formatting fragment and the final drain.
struct Bounded<'a, T> {
    port: &'a mut T,
    remaining: core::ops::Range<usize>,
}

impl<T: PolledTx> Bounded<'_, T> {
    fn wait(&mut self, mut ready: impl FnMut(&mut T) -> bool) -> fmt::Result {
        for _ in &mut self.remaining {
            if ready(self.port) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(fmt::Error)
    }
}

impl<T: PolledTx> Write for Bounded<'_, T> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.wait(|port| port.try_send(byte))?;
        }
        Ok(())
    }
}

pub(super) fn send(
    port: &mut impl PolledTx,
    args: fmt::Arguments<'_>,
    budget: usize,
) -> fmt::Result {
    let mut out = Bounded {
        port,
        remaining: 0..budget,
    };
    out.write_fmt(args)?;
    out.wait(PolledTx::drained)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        ready: bool,
        delay: bool,
        polls: usize,
        bytes: alloc::vec::Vec<u8>,
        idle: bool,
    }

    impl Fake {
        fn poll(&mut self) -> bool {
            self.polls += 1;
            !self.delay || self.polls.is_multiple_of(2)
        }
    }

    impl PolledTx for Fake {
        fn try_send(&mut self, byte: u8) -> bool {
            if !self.poll() || !self.ready {
                return false;
            }
            self.bytes.push(byte);
            true
        }
        fn drained(&mut self) -> bool {
            self.poll() && self.idle
        }
    }

    #[test]
    fn stalled_writes_and_final_drain_share_the_budget() {
        for ready in [false, true] {
            let mut port = Fake {
                ready,
                ..Fake::default()
            };
            assert!(send(&mut port, format_args!("{}{}", 1, 2), 4).is_err());
            assert_eq!(port.polls, 4);
            assert_eq!(port.bytes.len(), if ready { 2 } else { 0 });
        }
    }

    #[test]
    fn waits_for_each_byte_and_the_shift_register() {
        for delay in [false, true] {
            let cost = if delay { 2 } else { 1 };
            for budget in 0..=7 {
                let mut port = Fake {
                    ready: true,
                    idle: true,
                    delay,
                    ..Fake::default()
                };
                assert_eq!(
                    send(&mut port, format_args!("λ"), budget).is_ok(),
                    budget >= 3 * cost
                );
                assert_eq!(port.polls, budget.min(3 * cost));
                assert_eq!(port.bytes, "λ".as_bytes()[..(budget / cost).min(2)]);
            }
        }
    }
}
