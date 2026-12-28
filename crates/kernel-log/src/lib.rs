//! Bounded log history. Producers never call a sink while holding the ring lock.
//! Each reader owns its position and can fall behind independently.
#![no_std]

use core::fmt::{self, Write};
use heapless::String;
use log::Level;
use spin::Mutex;

#[derive(Clone, Debug)]
pub struct Record {
    pub sequence: u64,
    pub ticks: Option<u64>,
    pub cpu: Option<u64>,
    pub level: Level,
    pub target: String<48>,
    pub message: String<1024>,
    pub truncated: bool,
}

struct Text<const N: usize>(String<N>);

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.floor_char_boundary((N - self.0.len()).min(s.len()));
        self.0.push_str(&s[..n]).map_err(|_| fmt::Error)?;
        if n == s.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

impl Record {
    /// Render immediately. Neither the arguments nor the target need to be static.
    pub fn new(level: Level, target: &str, args: fmt::Arguments<'_>) -> Self {
        let mut message = Text(String::new());
        let mut target_name = Text(String::new());
        let truncated = message.write_fmt(args).is_err() | target_name.write_str(target).is_err();
        Self {
            sequence: 0,
            ticks: None,
            cpu: None,
            level,
            target: target_name.0,
            message: message.0,
            truncated,
        }
    }
    /// Borrow the text and optional suffix without copying the record into a second buffer.
    pub fn parts(&self) -> impl Iterator<Item = &str> {
        core::iter::once(self.message.as_str()).chain(self.truncated.then_some(" [truncated]\n"))
    }
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.parts().try_for_each(|part| f.write_str(part))
    }
}

/// Start at boot. If records were overwritten, the first read reports the gap.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor(u64);

#[derive(Debug, PartialEq, Eq)]
pub struct Lost(pub u64);

struct Ring<const N: usize> {
    slots: [Option<Record>; N],
    next: u64,
}

pub struct History<const N: usize>(Mutex<Ring<N>>);

/// Number of complete records that fit in a 64 KiB static allocation.
pub const SLOTS: usize = (65536 - size_of::<History<0>>()) / size_of::<Option<Record>>();
const _: () = assert!(size_of::<History<SLOTS>>() <= 65536);

impl<const N: usize> History<N> {
    pub const fn new() -> Self {
        assert!(N != 0);
        Self(Mutex::new(Ring {
            slots: [const { None }; N],
            next: 0,
        }))
    }

    fn with<T>(&self, f: impl FnOnce(&mut Ring<N>) -> T) -> T {
        let access = || f(&mut self.0.lock());
        #[cfg(target_os = "uefi")]
        return kernel_interrupts::without_interrupts(access);
        #[cfg(not(target_os = "uefi"))]
        access()
    }

    pub fn append(&self, mut record: Record) {
        self.with(|ring| {
            record.sequence = ring.next;
            ring.slots[ring.next as usize % N] = Some(record);
            ring.next += 1;
        });
    }

    /// Subscribe to future records, skipping existing history.
    pub fn tail(&self) -> Cursor {
        self.with(|ring| Cursor(ring.next))
    }

    /// Copy the retained boot history to a temporary output. Snapshot
    /// the end first so logging by the writer cannot prolong replay.
    pub fn replay(&self, output: &mut impl Write) -> fmt::Result {
        let end = self.tail();
        let mut cursor = Cursor::default();
        while cursor.0 < end.0 {
            let Some(record) = self.read_for_output(&mut cursor) else {
                break;
            };
            write!(output, "{record}")?;
        }
        Ok(())
    }

    /// Present a gap once to this reader without logging it back into the ring.
    pub fn read_for_output(&self, cursor: &mut Cursor) -> Option<Record> {
        match self.read(cursor) {
            Ok(record) => record,
            Err(Lost(n)) => Some(Record::new(
                Level::Warn,
                "log",
                format_args!("log: lost {n} records\n"),
            )),
        }
    }

    /// Return an owned snapshot. On loss, position the cursor at the oldest
    /// remaining record for the following read.
    pub fn read(&self, cursor: &mut Cursor) -> Result<Option<Record>, Lost> {
        self.with(|ring| {
            let oldest = ring.next.saturating_sub(N as u64);
            if cursor.0 < oldest {
                let skipped = oldest - cursor.0;
                cursor.0 = oldest;
                return Err(Lost(skipped));
            }
            if cursor.0 >= ring.next {
                return Ok(None);
            }
            let record = ring.slots[cursor.0 as usize % N].clone();
            cursor.0 += 1;
            Ok(record)
        })
    }
}

impl<const N: usize> Default for History<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
