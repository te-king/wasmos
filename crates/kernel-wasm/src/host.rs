//! Guest ABI imports. Validate guest memory before passing text to the host.
//! An asynchronous call returns a private request for [`crate::run`] to resume.

use core::{fmt, iter};

use wasmi::{
    AsContextMut, Caller, Engine, Error, Extern, Linker, Memory, StoreContextMut, TrapCode,
    errors::HostError,
};
use wasmos_abi as abi;

use crate::{Host, State};

/// The most text logged under one hold of the log's lock, which also holds
/// off interrupts. At least 4 bytes, so a piece always fits a character.
const PIECE: usize = 256;

/// A linker with every host function defined.
pub(super) fn linker<'h, H: Host>(engine: &Engine) -> Result<Linker<State<'h, H>>, Error> {
    let mut linker = Linker::new(engine);
    // Wasmi stores a 'static callback. The non-capturing closure gets
    // the borrowed host from the store, so H can borrow kernel services.
    linker.func_wrap(
        abi::MODULE,
        abi::PRINT,
        |caller: Caller<'_, State<'_, H>>, ptr, len| print(caller, ptr, len),
    )?;
    linker.func_wrap(abi::MODULE, abi::SLEEP, sleep)?;
    Ok(linker)
}

/// Something a guest asked for that takes time. A host function returns it
/// as its error so the runtime can await it and resume the guest.
#[derive(Clone, Copy, Debug)]
pub(super) enum Request {
    /// Wait for at least this many full timer periods. No results.
    Sleep(u64),
    /// Finish a validated write before resuming the next instruction.
    Print(Output),
}

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Request::Print(_) => write!(f, "{}: pending output", abi::PRINT),
            Request::Sleep(ticks) => write!(f, "{}: sleep for {ticks} ticks", abi::SLEEP),
        }
    }
}

impl HostError for Request {}

/// Suspends the guest for at least `ticks` full timer periods.
fn sleep(ticks: u64) -> Result<(), Error> {
    Err(Error::host(Request::Sleep(ticks)))
}

fn print<H: Host>(mut caller: Caller<'_, State<'_, H>>, ptr: u32, len: u32) -> Result<(), Error> {
    let memory = caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| Error::new("wasmos_print: guest has no 'memory' export"))?;
    let start = ptr as usize;
    let end = start
        .checked_add(len as usize)
        .ok_or(TrapCode::MemoryOutOfBounds)?;
    let mut output = Output { memory, start, end };
    if output.write(caller.as_context_mut())? {
        Ok(())
    } else {
        Err(Error::host(Request::Print(output)))
    }
}

/// The guest stays suspended until the entire import has completed. Keep
/// offsets in the request so no reference into memory survives a yield.
#[derive(Clone, Copy, Debug)]
pub(super) struct Output {
    memory: Memory,
    start: usize,
    end: usize,
}

impl Output {
    /// Validate before the first write, then reborrow the remaining suffix
    /// on each turn. Return true once the guest can resume.
    pub(super) fn write(
        &mut self,
        ctx: StoreContextMut<'_, State<'_, impl Host>>,
    ) -> Result<bool, Error> {
        let (memory, state) = self.memory.data_and_store_mut(ctx);
        let bytes = memory
            .get(self.start..self.end)
            .ok_or(TrapCode::MemoryOutOfBounds)?;
        if bytes.len() > abi::MAX_PRINT_BYTES {
            return Err(Error::new("wasmos_print: length exceeds import limit"));
        }
        let text = core::str::from_utf8(bytes)
            .map_err(|_| Error::new("wasmos_print: text is not valid UTF-8"))?;
        // Start functions cannot suspend. Reject the entire import if it
        // would need another turn, accounting for UTF-8 boundaries.
        if state.starting && pieces(text, PIECE).count() > state.writes {
            return Err(Error::new("wasmos_print: start output limit exceeded"));
        }
        for piece in pieces(text, PIECE) {
            if state.writes == 0 {
                return Ok(false);
            }
            state.writes -= 1;
            state.host.print(piece);
            self.start += piece.len();
        }
        Ok(true)
    }
}

/// `text` split at character boundaries into pieces of at most `max` bytes.
fn pieces(text: &str, max: usize) -> impl Iterator<Item = &str> {
    iter::successors(
        Some(text.split_at(text.floor_char_boundary(max))),
        move |(_, rest)| (!rest.is_empty()).then(|| rest.split_at(rest.floor_char_boundary(max))),
    )
    .map(|(piece, _)| piece)
}
