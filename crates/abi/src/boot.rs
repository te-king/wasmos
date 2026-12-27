//! Serial result framing shared by the kernel and the QEMU runner.
//! The ASCII record separator is reserved even in the middle of a line.

use core::fmt;

pub const SEPARATOR: char = '\x1e';
pub const FAILED: &str = "\x1ewasmos/1 status=failed";

/// Ready logical CPUs in startup order, then the CPUs whose guests returned.
pub struct Success<'a, Id> {
    pub ready: &'a [Id],
    pub remote: Option<Id>,
}

impl<Id: fmt::Display> fmt::Display for Success<'_, Id> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SEPARATOR}wasmos/1 ready=")?;
        for (index, id) in self.ready.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            write!(f, "{id}")?;
        }
        // The local guest always runs on the bootstrap processor.
        f.write_str(" guests=0")?;
        if let Some(id) = &self.remote {
            write!(f, ",{id}")?;
        }
        f.write_str(" status=ok")
    }
}

/// Escape each chunk independently. No concatenation of guest writes,
/// even across newlines or CPUs, can introduce a record separator.
pub struct GuestText<'a>(pub &'a str);

impl fmt::Display for GuestText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest = self.0;
        while let Some((before, after)) = rest.split_once(SEPARATOR) {
            f.write_str(before)?;
            f.write_str("\\x1e")?;
            rest = after;
        }
        f.write_str(rest)
    }
}
