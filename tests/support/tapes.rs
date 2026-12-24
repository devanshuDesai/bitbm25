//! `Tapes` in memory, for tests. They hold the engine to the trait's contract (it panics where
//! logtape.c would read or free the wrong block), and count what it does.

use std::io;

use bitbm25::{TapeId, Tapes};

/// A buffer as large as one of Postgres's blocks.
pub const BLOCK: usize = 8 << 10;

#[derive(Default)]
struct Tape {
    data: Vec<u8>,
    at: usize,
    reads: Option<bool>, // once rewound: whether it was kept
    buffer: Option<Vec<u8>>,
    closed: bool,
}

/// `apart` runs what isn't the engine's: a test that counts the heap leaves the tapes' data out of
/// it. The buffers are in it.
pub struct MemTapes {
    tapes: Vec<Tape>,
    buffer: usize, // a tape's
    apart: fn(&mut dyn FnMut()),
    pub written: u64,
    pub read: u64,
    pub most_open: usize, // the most buffers at once
    /// What the tapes hold beside their buffers, from the first one on.
    pub beside: usize,
    store: Vec<u8>,
    /// Fails the n-th call from now (1 the next), once.
    pub fail_in: Option<u64>,
    /// Ends every tape after this many bytes read of it, as if there were no more.
    pub ends_after: usize,
}

#[allow(dead_code)] // each test binary uses its share
impl MemTapes {
    pub fn new(buffer: usize) -> MemTapes {
        MemTapes::apart(buffer, |f| f())
    }

    pub fn apart(buffer: usize, apart: fn(&mut dyn FnMut())) -> MemTapes {
        MemTapes { tapes: Vec::new(), buffer, apart, written: 0, read: 0, most_open: 0, beside: 0, store: Vec::new(), fail_in: None, ends_after: usize::MAX }
    }

    pub fn made(&self) -> usize {
        self.tapes.len()
    }

    /// The tapes not closed yet.
    pub fn left(&self) -> usize {
        self.tapes.iter().filter(|t| !t.closed).count()
    }

    fn open(&mut self, t: usize) {
        if self.tapes[t].buffer.is_none() {
            self.tapes[t].buffer = Some(Vec::with_capacity(self.buffer));
            self.most_open = self.most_open.max(self.tapes.iter().filter(|t| t.buffer.is_some()).count());
        }
    }

    fn call(&mut self) -> io::Result<()> {
        self.fail_in = self.fail_in.map(|n| n - 1);
        match self.fail_in {
            Some(0) => {
                self.fail_in = None;
                Err(io::Error::new(io::ErrorKind::StorageFull, "the test's disk is full"))
            }
            _ => Ok(()),
        }
    }
}

impl Tapes for MemTapes {
    fn buffer(&self) -> usize {
        self.buffer
    }

    fn held(&self) -> usize {
        self.beside
    }

    fn create(&mut self) -> io::Result<TapeId> {
        self.call()?;
        if self.tapes.is_empty() {
            self.store = Vec::with_capacity(self.beside);
        }
        let apart = self.apart;
        apart(&mut || self.tapes.push(Tape::default()));
        self.open(self.tapes.len() - 1);
        Ok(TapeId(self.tapes.len() as u32 - 1))
    }

    fn write(&mut self, t: TapeId, bytes: &[u8]) -> io::Result<()> {
        self.call()?;
        let apart = self.apart;
        let tape = &mut self.tapes[t.0 as usize];
        assert!(tape.reads.is_none() && !tape.closed, "{t:?} is written after it was rewound or closed");
        apart(&mut || tape.data.extend_from_slice(bytes));
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn rewind(&mut self, t: TapeId, keep: bool) -> io::Result<()> {
        self.call()?;
        let tape = &mut self.tapes[t.0 as usize];
        assert!(!tape.closed && tape.reads != Some(false), "{t:?} is rewound after it was closed, or again though not kept");
        assert!(tape.reads.is_none() || keep, "{t:?} was kept");
        (tape.reads, tape.at, tape.buffer) = (Some(keep), 0, None);
        Ok(())
    }

    fn read(&mut self, t: TapeId, buf: &mut [u8]) -> io::Result<usize> {
        self.call()?;
        self.open(t.0 as usize);
        let tape = &mut self.tapes[t.0 as usize];
        assert!(tape.reads.is_some() && !tape.closed, "{t:?} is read before it was rewound, or after it was closed");
        let n = buf.len().min(tape.data.len().min(self.ends_after).saturating_sub(tape.at));
        buf[..n].copy_from_slice(&tape.data[tape.at..tape.at + n]);
        tape.at += n;
        self.read += n as u64;
        Ok(n)
    }

    fn close(&mut self, t: TapeId) {
        let apart = self.apart;
        let tape = &mut self.tapes[t.0 as usize];
        assert!(!tape.closed, "{t:?} is closed twice");
        (tape.closed, tape.buffer) = (true, None);
        apart(&mut || tape.data = Vec::new());
    }
}

impl Drop for MemTapes {
    fn drop(&mut self) {
        let apart = self.apart;
        self.tapes.iter_mut().for_each(|t| t.buffer = None);
        apart(&mut || self.tapes = Vec::new());
    }
}
