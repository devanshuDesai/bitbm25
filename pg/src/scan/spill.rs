//! The engine's temporary files (`bitbm25::Tapes`) over logtape.c, as HashAggregate has them. They are
//! Postgres's own temporary files, so `temp_tablespaces`, `temp_file_limit`, `log_temp_files` and
//! `pg_stat_database` hold for them.
//!
//! The tapes written side by side share a file, a tape set. A tape may have to be read again, so
//! logtape.c can't use its blocks for another tape. Instead a set is closed with the last of its
//! tapes, and its file is gone. So of what is written there is on disk at once only each split's
//! tapes, for the splits that are being read: about the first split's, with a part of them again.
//! An open set takes memory, though (`SET`). Where those of many levels would take a share of a small
//! budget that the groups need, a split's tapes join the file of the tape that is split.
//!
//! The files are the resource owner's that is current when the first tape is made. An error, a cancel,
//! a rolled back savepoint and an abort delete them there. The statement's memory goes before that
//! (a suspended cursor's, `AtAbort_Portals`) or after it, so there is no `Drop` here: it would close a
//! file that is another's by then, or close it twice. `close_all` is called where an execution ends, or
//! goes on, without its tapes.

use std::cell::Cell;
use std::ffi::c_void;
use std::io;

use bitbm25::{TapeId, Tapes};
use pgrx::prelude::*;

const BLOCK: usize = pg_sys::BLCKSZ as usize;

/// The most an open tape takes: its buffer, a block, in an allocation of its own; and up to 2.5 kB
/// for its struct, its place in `LogTapes::tapes` and, while it is written, the numbers of up to 128
/// blocks taken ahead (a list that has doubled from 8).
const OPEN: usize = BLOCK + 2560;

/// The most a new set takes beside its tapes: its file's buffer, a block, its struct and its context's
/// first blocks, and the rest of the last block its tapes' small allocations are in.
const SET: usize = BLOCK + 6144;

/// Calls on the tapes of the last run in this backend (`bitbm25.test_agg_tape_calls`).
#[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
pub(crate) static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts a call (test builds), with a cancel at the one that a test names.
#[inline(always)]
fn called() {
    #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
    crate::mutations::spill_cancel(CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
}

pub(crate) struct LogTapes {
    /// The execution's memory: each set's context is below it.
    run: pg_sys::MemoryContext,
    /// The most sets, unless there is none to join.
    most: usize,
    /// The resource owner at the first tape. Later sets are its too, as a file's later segments are.
    owner: pg_sys::ResourceOwner,
    sets: Vec<Set>, // a closed one's place goes to a later set
    writing: Option<usize>, // the set that the next tape joins, in the middle of a pass
    reading: usize, // the set of the tape read last
    tapes: Vec<Tape>, // by `TapeId`; a closed one's place goes to a later tape
    closed: Vec<u32>,
    disk: u64, // the most blocks that the sets had at once, as far as a set was closed since
    held: Cell<usize>, // what `held` said last
    opened: Cell<usize>, // the times a tape got a buffer since: the engine has charged `OPEN` for each
}

struct Set {
    set: *mut pg_sys::LogicalTapeSet, // null: closed
    cx: pg_sys::MemoryContext,
    tapes: usize, // not closed
}

struct Tape {
    tape: *mut pg_sys::LogicalTape,
    set: usize,
    written: bool, // rewound since
    open: bool,
}

impl LogTapes {
    /// Tapes in the memory of `run`, for an aggregate of `budget` bytes. Nothing is made before the first.
    pub(crate) fn new(run: pg_sys::MemoryContext, budget: usize) -> LogTapes {
        #[cfg(any(test, feature = "pg_test", feature = "injection_points"))]
        CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        LogTapes { run, most: budget / 8 / SET, owner: std::ptr::null_mut(), sets: Vec::new(), writing: None, reading: 0, tapes: Vec::new(), closed: Vec::new(), disk: 0, held: Cell::new(0), opened: Cell::new(0) }
    }

    /// The most bytes that were on disk at once.
    pub(crate) fn disk(&self) -> u64 {
        self.disk.max(self.blocks()) * BLOCK as u64
    }

    fn open(&self) -> impl Iterator<Item = &Set> {
        self.sets.iter().filter(|s| !s.set.is_null())
    }

    /// The blocks on disk now. They only get more until a set is closed.
    fn blocks(&self) -> u64 {
        // SAFETY: open sets.
        self.open().map(|s| unsafe { pg_sys::LogicalTapeSetBlocks(s.set) } as u64).sum()
    }

    /// Deletes every file and frees the tapes. Not after an error, where the resource owner does it.
    /// Again, it does nothing.
    pub(crate) fn close_all(&mut self) {
        for i in 0..self.sets.len() {
            self.close_set(i);
        }
        (self.sets, self.tapes, self.closed) = (Vec::new(), Vec::new(), Vec::new());
    }

    fn close_set(&mut self, i: usize) {
        if !self.sets[i].set.is_null() {
            self.disk = self.disk.max(self.blocks());
            let s = &mut self.sets[i];
            // SAFETY: an open set; what is left of its tapes goes with their context.
            unsafe {
                pg_sys::LogicalTapeSetClose(s.set);
                pg_sys::MemoryContextDelete(s.cx);
            }
            s.set = std::ptr::null_mut();
        }
        if self.writing == Some(i) {
            self.writing = None;
        }
    }

    /// A new set, for the tapes written next.
    fn make_set(&mut self) -> usize {
        // SAFETY: a context below the execution's, and a set made in it for this process alone. Its
        // blocks are small, so that a buffer and a long list are allocations of their own, which go
        // back to the system when they are freed. (aset.c reuses contexts of its usual first sizes,
        // whose limit for that can be another's: this one's is none of them.)
        let set = unsafe {
            if self.owner.is_null() {
                self.owner = pg_sys::CurrentResourceOwner;
            }
            let cx = pg_sys::AllocSetContextCreateExtended(self.run, c"bitbm25 aggregate tapes".as_ptr(), 0, 2048, 2048);
            let old = pg_sys::MemoryContextSwitchTo(cx);
            let owner = std::mem::replace(&mut *(&raw mut pg_sys::CurrentResourceOwner), self.owner);
            let set = pg_sys::LogicalTapeSetCreate(true, std::ptr::null_mut(), -1);
            pg_sys::CurrentResourceOwner = owner;
            pg_sys::MemoryContextSwitchTo(old);
            // (every tape is written before one is read: no block that is freed would be used again)
            pg_sys::LogicalTapeSetForgetFreeSpace(set);
            Set { set, cx, tapes: 0 }
        };
        crate::inject::injection_point(c"bitbm25-agg-spill-pass");
        match self.sets.iter().position(|s| s.set.is_null()) {
            Some(i) => {
                self.sets[i] = set;
                i
            }
            None => {
                self.sets.push(set);
                self.sets.len() - 1
            }
        }
    }

    /// The bytes that the sets have of the system.
    fn allocated(&self) -> usize {
        // SAFETY: the open sets' contexts.
        self.open().map(|s| unsafe { pg_sys::MemoryContextMemAllocated(s.cx, false) }).sum()
    }

    /// Calls `f` with tape `t`, in its set's memory, as logtape.c asks. From then on the tape has a
    /// buffer (`open`) or none.
    fn with<T>(&mut self, t: TapeId, open: bool, f: impl FnOnce(*mut pg_sys::LogicalTape) -> T) -> T {
        let tape = &mut self.tapes[t.0 as usize];
        self.opened.set(self.opened.get() + (open && !tape.open) as usize);
        tape.open = open;
        // SAFETY: a tape of an open set.
        let out = unsafe {
            let old = pg_sys::MemoryContextSwitchTo(self.sets[tape.set].cx);
            let out = f(tape.tape);
            pg_sys::MemoryContextSwitchTo(old);
            out
        };
        debug_assert!(self.allocated() <= self.held.get() + self.opened.get() * OPEN, "{} bytes, {} tapes opened and {} bytes beside them", self.allocated(), self.opened.get(), self.held.get());
        out
    }
}

impl Tapes for LogTapes {
    fn buffer(&self) -> usize {
        OPEN
    }

    /// What the sets have now, and the next one.
    fn held(&self) -> usize {
        let places = self.tapes.capacity() * std::mem::size_of::<Tape>() + self.closed.capacity() * std::mem::size_of::<u32>() + self.sets.capacity() * std::mem::size_of::<Set>();
        self.opened.set(0);
        self.held.set(self.allocated() + places + SET);
        self.held.get()
    }

    fn create(&mut self) -> io::Result<TapeId> {
        let set = match self.writing {
            Some(i) => i,
            None if self.open().count() >= self.most && self.sets.get(self.reading).is_some_and(|s| !s.set.is_null()) => self.reading,
            None => self.make_set(),
        };
        self.writing = Some(set);
        let s = &mut self.sets[set];
        s.tapes += 1;
        // SAFETY: an open set, in its memory.
        let tape = unsafe {
            let old = pg_sys::MemoryContextSwitchTo(s.cx);
            let tape = pg_sys::LogicalTapeCreate(s.set);
            pg_sys::MemoryContextSwitchTo(old);
            Tape { tape, set, written: false, open: true }
        };
        self.opened.set(self.opened.get() + 1);
        Ok(TapeId(match self.closed.pop() {
            Some(t) => {
                self.tapes[t as usize] = tape;
                t
            }
            None => {
                self.tapes.push(tape);
                self.tapes.len() as u32 - 1
            }
        }))
    }

    fn write(&mut self, t: TapeId, bytes: &[u8]) -> io::Result<()> {
        called();
        // SAFETY: a tape that hasn't been rewound yet.
        self.with(t, true, |tape| unsafe { pg_sys::LogicalTapeWrite(tape, bytes.as_ptr().cast::<c_void>(), bytes.len()) });
        Ok(())
    }

    fn rewind(&mut self, t: TapeId, keep: bool) -> io::Result<()> {
        let first = !std::mem::replace(&mut self.tapes[t.0 as usize].written, true);
        // SAFETY: a tape with something on it. Freezing keeps its blocks for the reads after the next
        // one. It leaves the tape a buffer, which the rewind frees.
        self.with(t, false, |tape| unsafe {
            if first && keep {
                pg_sys::LogicalTapeFreeze(tape, std::ptr::null_mut());
            }
            pg_sys::LogicalTapeRewindForRead(tape, BLOCK);
        });
        if first {
            self.writing = None;
        }
        Ok(())
    }

    fn read(&mut self, t: TapeId, buf: &mut [u8]) -> io::Result<usize> {
        crate::inject::injection_point(c"bitbm25-agg-spill-batch");
        called();
        self.reading = self.tapes[t.0 as usize].set;
        // SAFETY: a tape that was rewound.
        Ok(self.with(t, true, |tape| unsafe { pg_sys::LogicalTapeRead(tape, buf.as_mut_ptr().cast::<c_void>(), buf.len()) }))
    }

    fn close(&mut self, t: TapeId) {
        // SAFETY: a tape whose handle isn't used again.
        self.with(t, false, |tape| unsafe { pg_sys::LogicalTapeClose(tape) });
        self.closed.push(t.0);
        let set = self.tapes[t.0 as usize].set;
        self.sets[set].tapes -= 1;
        if self.sets[set].tapes == 0 {
            self.close_set(set);
        }
    }
}
