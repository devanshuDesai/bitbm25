//! What the merge that ends a build holds in memory, and the host's temporary files, where the rest
//! goes.
//!
//! Every array whose size follows the table's is one of two kinds: a `Block`, allocated once at its
//! exact size, or a `Spool`, written front to back, which moves to a file once it passes its share.
//! Both charge the merge's `Heap` for as long as they live. The merge sizes what it may choose (a
//! buffer, a share, a sort's chunk) by what the heap has left, so its choices never pass the budget.
//! What it can't do without (two runs opened, one posting's positions) is charged like the rest, and
//! is the floor that `BuildMerge::memory` documents.

use std::cell::Cell;
use std::cmp::Ordering;
use std::io::{self, Seek, Write};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;

use crate::{as_bytes, interrupted, Arr, Plain};

/// Where a build's merge puts its working files: the host's temporary files.
///
/// The merge reads them through their maps. It compares every byte with a checksum of what was written
/// the first time it reads it, the runs' too, so that one the storage has changed by then is an error
/// (`InvalidData`) with the file's name. A page that the storage can't read at all is a fault of the
/// mapping, which no error stands for: SIGBUS on Unix.
pub trait Scratch {
    /// A new, empty file. It is deleted when it is dropped, or when what `ScratchFile::map` made of
    /// it is.
    fn create(&self) -> io::Result<Box<dyn ScratchFile>>;
}

/// One temporary file: written, then mapped. A write that can't be made whole (a full disk, a
/// limit on temporary files) is an error.
pub trait ScratchFile: Write + Seek {
    /// What the host calls it, for the error of one whose bytes have changed.
    fn name(&self) -> String {
        String::new()
    }

    /// The finished file's bytes, mapped read-only at an address aligned to 8 bytes. The file is
    /// deleted when the last user drops them. The merge doesn't flush a file before this: bytes that the
    /// host still holds back go to the file here.
    fn map(self: Box<Self>) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>>;
}

/// Rows, postings or bytes worked on between two calls of the host's interrupt check, at most.
pub(crate) const PIECE: usize = 1 << 16;

/// The host's interrupt check, called once in `PIECE` units of work.
pub(crate) struct Stop<'s> {
    f: &'s dyn Fn() -> bool,
    done: Cell<usize>,
}

impl<'s> Stop<'s> {
    pub(crate) fn new(f: &'s dyn Fn() -> bool) -> Stop<'s> {
        Stop { f, done: Cell::new(0) }
    }

    /// `n` more units, at most `PIECE`, are about to be worked on.
    #[inline]
    pub(crate) fn tick(&self, n: usize) -> io::Result<()> {
        self.done.set(self.done.get() + n);
        if self.done.get() > PIECE {
            return self.call();
        }
        Ok(())
    }

    #[cold]
    pub(crate) fn call(&self) -> io::Result<()> {
        self.done.set(0);
        match (self.f)() {
            true => Err(interrupted()),
            false => Ok(()),
        }
    }
}

/// The heap a merge may hold, and what it holds now.
#[derive(Clone)]
pub(crate) struct Heap(Rc<Cells>);

struct Cells {
    budget: Cell<usize>,
    used: Cell<usize>,
    peak: Cell<usize>,
}

impl Heap {
    pub(crate) fn new(budget: usize) -> Heap {
        Heap(Rc::new(Cells { budget: Cell::new(budget), used: Cell::new(0), peak: Cell::new(0) }))
    }

    /// What the budget has left: the most a choice may take.
    pub(crate) fn left(&self) -> usize {
        self.0.budget.get().saturating_sub(self.0.used.get())
    }

    /// Raises the budget to leave at least `bytes`: what a merge needs however little it was given.
    pub(crate) fn leave(&self, bytes: usize) {
        self.0.budget.set(self.0.budget.get().max(self.0.used.get().saturating_add(bytes)));
    }

    /// The most held at once so far.
    #[cfg_attr(not(feature = "oracle"), allow(dead_code))]
    pub(crate) fn peak(&self) -> usize {
        self.0.peak.get()
    }

    /// Charges `bytes` that something other than a `Block` allocates, until the `Room` is dropped.
    pub(crate) fn room(&self, bytes: usize) -> Room {
        let used = self.0.used.get().saturating_add(bytes);
        self.0.used.set(used);
        self.0.peak.set(self.0.peak.get().max(used));
        Room { heap: self.clone(), bytes }
    }

    /// An empty block with room for exactly `n` items.
    pub(crate) fn block<T>(&self, n: usize) -> io::Result<Block<T>> {
        let room = self.room(n.saturating_mul(std::mem::size_of::<T>()));
        Ok(Block { v: vector(n)?, _room: room })
    }

    /// A block of `n` items, all `x`.
    pub(crate) fn filled<T: Clone>(&self, n: usize, x: T) -> io::Result<Block<T>> {
        let mut b = self.block(n)?;
        b.v.resize(n, x);
        Ok(b)
    }
}

/// An empty vector with room for exactly `n` items, for a caller that has charged them.
pub(crate) fn vector<T>(n: usize) -> io::Result<Vec<T>> {
    #[cfg(feature = "oracle")]
    let _site = crate::oracle::Site::enter(crate::oracle::BUILD_MERGE_SITE);
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| io::Error::new(io::ErrorKind::OutOfMemory, format!("{} bytes for a build's merge", n.saturating_mul(std::mem::size_of::<T>()))))?;
    Ok(v)
}

/// Bytes charged to a heap until this is dropped.
pub(crate) struct Room {
    heap: Heap,
    bytes: usize,
}

impl Room {
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Charges `bytes` from now on, at most what it did so far.
    pub(crate) fn shrink(&mut self, bytes: usize) {
        debug_assert!(bytes <= self.bytes);
        self.heap.0.used.set(self.heap.0.used.get() - (self.bytes - bytes));
        self.bytes = bytes;
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.shrink(0);
    }
}

/// A vector that never grows past the room it was made with.
pub(crate) struct Block<T> {
    v: Vec<T>,
    _room: Room,
}

impl<T> Block<T> {
    /// `x` after its items, for which there is room.
    #[inline]
    pub(crate) fn push(&mut self, x: T) {
        assert!(self.v.len() < self.v.capacity(), "a block is made with room for all its items");
        self.v.push(x);
    }

    pub(crate) fn clear(&mut self) {
        self.v.clear();
    }

    pub(crate) fn truncate(&mut self, n: usize) {
        self.v.truncate(n);
    }

    pub(crate) fn capacity(&self) -> usize {
        self.v.capacity()
    }
}

impl<T: Copy> Block<T> {
    pub(crate) fn extend(&mut self, more: &[T]) {
        assert!(self.v.capacity() - self.v.len() >= more.len(), "a block is made with room for all its items");
        self.v.extend_from_slice(more);
    }
}

impl<T> Deref for Block<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.v
    }
}

impl<T> std::ops::DerefMut for Block<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.v
    }
}

/// A finished array: in memory, or a mapped file.
pub(crate) struct Kept<T> {
    a: Arr<T>,
    room: Option<Room>,
}

impl<T> Kept<T> {
    /// What it takes of the heap.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.room.as_ref().map_or(0, Room::bytes)
    }
}

impl<T> From<Block<T>> for Kept<T> {
    fn from(b: Block<T>) -> Kept<T> {
        Kept { a: b.v.into(), room: Some(b._room) }
    }
}

impl<T> Deref for Kept<T> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        &self.a
    }
}

/// A finished array that nothing has read since it was written. Where it is in a file, its bytes are
/// compared with those written, by their checksum, the first time they are read: a disk can change one
/// without a word, and the merge would make a wrong segment of it.
pub(crate) struct Finished<T> {
    a: Kept<T>,
    crc: Option<u32>, // of what was written to its file
    name: String,     // its file's
}

impl<T: Plain> Finished<T> {
    /// The array, read once for its checksum.
    pub(crate) fn checked(self, stop: &Stop) -> io::Result<Kept<T>> {
        if self.crc.is_some() {
            let mut crc = crc32fast::Hasher::new();
            for b in self.bytes().chunks(1 << 20) {
                stop.call()?;
                crc.update(b);
            }
            self.check(crc)?;
        }
        Ok(self.a)
    }

    /// Its bytes, for a reader that takes them all, in order, and then calls `check`.
    pub(crate) fn bytes(&self) -> &[u8] {
        as_bytes(&self.a)
    }

    /// Whether `crc`, of the bytes read, is of those written.
    pub(crate) fn check(&self, crc: crc32fast::Hasher) -> io::Result<()> {
        match self.crc {
            Some(want) if crc.finalize() != want => Err(damaged(&self.name)),
            _ => Ok(()),
        }
    }
}

/// The error of the temporary file `name`, whose bytes aren't those that were written to it.
pub(crate) fn damaged(name: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the bytes of {} differ from what was written to it", called(name)))
}

/// `name`, or what stands for a file the host has no name for.
pub(crate) fn called(name: &str) -> &str {
    if name.is_empty() { "a temporary file" } else { name }
}

/// The least a spool's first buffer holds, in bytes.
const FIRST: usize = 1 << 10;

/// An array written front to back. It is held in memory up to its share, and past that in a file,
/// written through a buffer of that size.
pub(crate) struct Spool<'s, T> {
    heap: Heap,
    scratch: &'s dyn Scratch,
    buf: Block<T>,
    share: usize, // items: the most `buf` holds
    file: Option<Box<dyn ScratchFile + 's>>,
    written: u64, // items in the file
    crc: Option<crc32fast::Hasher>, // of those; None if it writes through to a file that has its own
}

impl<'s, T: Plain> Spool<'s, T> {
    /// An empty one with a share of `bytes`.
    pub(crate) fn new(heap: &Heap, scratch: &'s dyn Scratch, bytes: usize) -> io::Result<Spool<'s, T>> {
        Ok(Spool { heap: heap.clone(), scratch, buf: heap.block(0)?, share: (bytes / std::mem::size_of::<T>()).max(1), file: None, written: 0, crc: Some(Default::default()) })
    }

    /// An empty one whose buffer is made now, for exactly `items`: the whole array, or a part of it
    /// at a time.
    pub(crate) fn sized(heap: &Heap, scratch: &'s dyn Scratch, items: usize) -> io::Result<Spool<'s, T>> {
        Ok(Spool { heap: heap.clone(), scratch, buf: heap.block(items.max(1))?, share: items.max(1), file: None, written: 0, crc: Some(Default::default()) })
    }

    /// One that writes through to `file`, `bytes` at a time.
    pub(crate) fn through(heap: &Heap, scratch: &'s dyn Scratch, bytes: usize, file: Box<dyn ScratchFile + 's>) -> io::Result<Spool<'s, T>> {
        Ok(Spool { file: Some(file), crc: None, ..Spool::sized(heap, scratch, bytes / std::mem::size_of::<T>())? })
    }

    /// How many items it has been given.
    pub(crate) fn len(&self) -> u64 {
        self.written + self.buf.len() as u64
    }

    #[inline]
    pub(crate) fn push(&mut self, x: T) -> io::Result<()> {
        if self.buf.v.len() == self.buf.v.capacity() {
            self.full()?;
        }
        let v = &mut self.buf.v;
        // SAFETY: there was room for an item, or `full` made it.
        unsafe {
            v.as_mut_ptr().add(v.len()).write(x);
            v.set_len(v.len() + 1);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn extend(&mut self, mut more: &[T]) -> io::Result<()> {
        loop {
            let room = self.buf.v.capacity() - self.buf.v.len();
            if more.len() <= room {
                self.buf.v.extend_from_slice(more);
                return Ok(());
            }
            self.buf.v.extend_from_slice(&more[..room]);
            more = &more[room..];
            self.full()?;
        }
    }

    #[inline]
    pub(crate) fn extend_from(&mut self, more: impl ExactSizeIterator<Item = T>) -> io::Result<()> {
        if more.len() <= self.buf.v.capacity() - self.buf.v.len() {
            self.buf.v.extend(more);
            return Ok(());
        }
        for x in more {
            self.push(x)?;
        }
        Ok(())
    }

    /// Room for an item more: a larger buffer within the share, or the full one written out. The
    /// buffers are the share halved so many times, so a spool that grows holds at most one and a
    /// half times its share.
    #[cold]
    fn full(&mut self) -> io::Result<()> {
        if self.buf.capacity() < self.share {
            let least = self.buf.capacity().max(FIRST / std::mem::size_of::<T>());
            let mut n = self.share;
            while n / 2 > least {
                n /= 2;
            }
            let mut buf = self.heap.block(n)?;
            buf.extend(&self.buf);
            self.buf = buf;
            return Ok(());
        }
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(self.scratch.create()?);
        }
        let file = self.file.as_mut().expect("just made");
        file.write_all(as_bytes(&self.buf.v))?;
        if let Some(crc) = &mut self.crc {
            crc.update(as_bytes(&self.buf.v));
        }
        self.written += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }

    /// The whole array.
    pub(crate) fn finish(mut self) -> io::Result<Finished<T>> {
        if self.file.is_none() {
            return Ok(Finished { a: self.buf.into(), crc: None, name: String::new() });
        }
        self.flush()?;
        let (file, written, crc) = (self.file.take().expect("checked above"), self.written, self.crc.take());
        drop(self); // its buffer, before anything reads the file
        mapped(file, written, crc.map(crc32fast::Hasher::finalize))
    }

    /// `finish`, the array kept in memory only if it takes at most `bytes` of it.
    pub(crate) fn finish_within(mut self, bytes: usize) -> io::Result<Finished<T>> {
        if self.file.is_none() && !self.buf.is_empty() && self.buf.capacity() * std::mem::size_of::<T>() > bytes {
            self.flush()?;
        }
        self.finish()
    }

    /// Writes what is left to the file it writes through to, and lets that go.
    pub(crate) fn close(mut self) -> io::Result<()> {
        self.flush()
    }
}

/// An array of regions of known sizes, each written front to back, all at once: in memory, or in a
/// file through a small buffer a region.
pub(crate) struct Regions<T> {
    /// The array, or the regions' buffers one after another.
    items: Block<T>,
    file: Option<Box<dyn ScratchFile>>,
    each: usize, // items a buffer holds
    /// Per region: how many items its buffer holds (or has got, in memory), and where in the array
    /// the first of them goes.
    held: Block<u32>,
    at: Block<u64>,
    /// Per region of a file, the checksum of what it was given.
    crcs: Block<crc32fast::Hasher>,
    total: u64,
}

/// The bytes of a region's buffer, at least; and at most, whatever there is.
pub(crate) const REGION: usize = 1 << 10;
const LARGE_REGION: usize = 64 << 10;

impl<T: Plain + Default> Regions<T> {
    /// Regions of these `sizes`, in memory if `fits`, else with buffers of `buffers` bytes in all, or
    /// of `REGION` each.
    pub(crate) fn new(heap: &Heap, scratch: &dyn Scratch, sizes: impl ExactSizeIterator<Item = usize>, fits: bool, buffers: usize) -> io::Result<Regions<T>> {
        let n = sizes.len();
        let mut at = heap.block(n)?;
        let mut total = 0;
        for size in sizes {
            at.push(total);
            total += size as u64;
        }
        let each = (buffers / n.max(1)).clamp(REGION, LARGE_REGION) / std::mem::size_of::<T>();
        let (items, file) = match fits {
            true => (heap.filled(total as usize, T::default())?, None),
            false => (heap.filled(n * each, T::default())?, Some(scratch.create()?)),
        };
        let crcs = heap.filled(if fits { 0 } else { n }, crc32fast::Hasher::new())?;
        Ok(Regions { items, file, each, held: heap.filled(n, 0)?, at, crcs, total })
    }

    /// `more` after what region `k` has.
    #[inline]
    pub(crate) fn extend(&mut self, k: usize, mut more: impl ExactSizeIterator<Item = T>) -> io::Result<()> {
        if self.file.is_none() {
            let (at, n) = (self.at[k] as usize, more.len());
            self.at[k] += n as u64;
            self.items[at..at + n].iter_mut().zip(more).for_each(|(to, x)| *to = x);
            return Ok(());
        }
        while more.len() > 0 {
            let held = self.held[k] as usize;
            let n = more.len().min(self.each - held);
            self.items[k * self.each + held..][..n].iter_mut().zip(&mut more).for_each(|(to, x)| *to = x);
            self.held[k] += n as u32;
            if held + n == self.each {
                self.flush(k)?;
            }
        }
        Ok(())
    }

    fn flush(&mut self, k: usize) -> io::Result<()> {
        let n = std::mem::take(&mut self.held[k]) as usize;
        if let (Some(file), true) = (&mut self.file, n > 0) {
            file.seek(io::SeekFrom::Start(self.at[k] * std::mem::size_of::<T>() as u64))?;
            let bytes = as_bytes(&self.items[k * self.each..][..n]);
            file.write_all(bytes)?;
            self.crcs[k].update(bytes);
            self.at[k] += n as u64;
        }
        Ok(())
    }

    /// The whole array, once every region is full; read once for the regions' checksums.
    pub(crate) fn finish(mut self, stop: &Stop) -> io::Result<Kept<T>> {
        for k in 0..self.at.len() {
            self.flush(k)?;
        }
        let Some(file) = self.file.take() else { return Ok(self.items.into()) };
        let Regions { items, at: ends, crcs, total, .. } = self;
        drop(items);
        let Finished { a, name, .. } = mapped(file, total, None)?;
        let mut from = 0;
        for (&end, crc) in ends.iter().zip(crcs.iter()) {
            let mut read = crc32fast::Hasher::new();
            for b in as_bytes(&a[from..end as usize]).chunks(1 << 20) {
                stop.call()?;
                read.update(b);
            }
            if read.finalize() != crc.clone().finalize() {
                return Err(damaged(&name));
            }
            from = end as usize;
        }
        Ok(a)
    }
}

/// The `n` items written to `file`, `crc` their bytes' checksum.
fn mapped<T: Plain>(file: Box<dyn ScratchFile + '_>, n: u64, crc: Option<u32>) -> io::Result<Finished<T>> {
    if n == 0 {
        return Ok(Finished { a: Kept { a: Vec::new().into(), room: None }, crc: None, name: String::new() });
    }
    let name = file.name();
    let bytes = file.map()?;
    let (want, got) = (n * std::mem::size_of::<T>() as u64, (*bytes).as_ref().len() as u64);
    if got != want {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} holds {got} of the {want} bytes written to it", called(&name))));
    }
    Ok(Finished { a: Kept { a: Arr::mapped(&bytes, 0, want)?, room: None }, crc, name })
}

/// Calls `each` with the `n` items that `fill` gives its argument, ascending by `cmp`, in about
/// `share` bytes of memory: they are sorted a piece at a time, and the pieces merged, from a file
/// unless they all fit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sorted<T: Plain>(
    heap: &Heap,
    scratch: &dyn Scratch,
    stop: &Stop,
    n: usize,
    share: usize,
    cmp: impl Fn(&T, &T) -> Ordering,
    fill: impl FnOnce(&mut dyn FnMut(T) -> io::Result<()>) -> io::Result<()>,
    mut each: impl FnMut(T) -> io::Result<()>,
) -> io::Result<()> {
    let size = std::mem::size_of::<T>();
    // the merge of the pieces keeps a u32 and a u64 for each: a sixteenth of the share, and the rest
    // is the items', or as much of them as makes a piece
    let most = (share / 16 / 12).max(2);
    let fits = n <= (share - share / 16) / size && n.div_ceil(PIECE) <= most;
    let piece = if fits { PIECE } else { PIECE.min((share - share / 16) / size).max(2) };
    let mut buf = heap.block::<T>(if fits { n } else { piece })?;
    let mut file: Option<Box<dyn ScratchFile>> = None;
    let mut crc = crc32fast::Hasher::new();
    fill(&mut |x| {
        if buf.len() == buf.capacity() {
            buf.sort_unstable_by(&cmp);
            stop.tick(buf.len())?;
            if file.is_none() {
                file = Some(scratch.create()?);
            }
            file.as_mut().expect("just made").write_all(as_bytes(&buf))?;
            crc.update(as_bytes(&buf));
            buf.clear();
        }
        buf.push(x);
        Ok(())
    })?;
    for piece in buf.chunks_mut(piece) {
        piece.sort_unstable_by(&cmp);
        stop.tick(piece.len())?;
    }
    let Some(mut file) = file else { return merge_pieces(heap, stop, &buf, piece, &cmp, &mut each) };
    file.write_all(as_bytes(&buf))?;
    crc.update(as_bytes(&buf));
    drop(buf);
    let mut items: Kept<T> = mapped(file, n as u64, Some(crc.finalize()))?.checked(stop)?;
    let mut piece = piece;
    while n.div_ceil(piece) > most {
        // larger pieces, `most` made one at a time
        let mut out: Spool<T> = Spool::sized(heap, scratch, (share / 2 / size).max(1))?;
        for some in items.chunks(piece * most) {
            merge_pieces(heap, stop, some, piece, &cmp, &mut |x| out.push(x))?;
        }
        items = out.finish()?.checked(stop)?;
        piece *= most;
    }
    merge_pieces(heap, stop, &items, piece, &cmp, &mut each)
}

/// Calls `each` with the items of sorted pieces of `piece` items, ascending.
fn merge_pieces<T: Plain>(heap: &Heap, stop: &Stop, items: &[T], piece: usize, cmp: &impl Fn(&T, &T) -> Ordering, each: &mut impl FnMut(T) -> io::Result<()>) -> io::Result<()> {
    let n = items.len().div_ceil(piece);
    if n <= 1 {
        for items in items.chunks(PIECE) {
            stop.tick(items.len())?;
            items.iter().try_for_each(|&x| each(x))?;
        }
        return Ok(());
    }
    // a heap of the pieces, by the item each is at
    let (mut order, mut at) = (heap.block::<u32>(n)?, heap.filled(n, 0u64)?);
    let sink = |order: &mut [u32], at: &[u64], mut i: usize| {
        let item = |k: u32| &items[k as usize * piece + at[k as usize] as usize];
        loop {
            let mut least = i;
            for child in [2 * i + 1, 2 * i + 2] {
                if child < order.len() && cmp(item(order[child]), item(order[least])).is_lt() {
                    least = child;
                }
            }
            if least == i {
                return;
            }
            order.swap(i, least);
            i = least;
        }
    };
    (0..n as u32).for_each(|k| order.push(k));
    (0..n / 2).rev().for_each(|i| sink(&mut order, &at, i));
    let mut done = 0;
    while let Some(&k) = order.first() {
        if done % 1024 == 0 {
            stop.tick(1024)?;
        }
        done += 1;
        let i = k as usize * piece + at[k as usize] as usize;
        each(items[i])?;
        at[k as usize] += 1;
        if i + 1 == items.len() || at[k as usize] as usize == piece {
            let last = order.len() - 1;
            order.swap(0, last);
            order.truncate(last);
        }
        sink(&mut order, &at, 0);
    }
    Ok(())
}

/// Bytes after those it has.
impl Write for Spool<'_, u8> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.extend(b)?;
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    /// Unlinked files in the system's temporary directory; how many were made.
    #[derive(Default)]
    pub(crate) struct Files(pub(crate) Cell<usize>);

    /// `n` items, zeros but for `some`: a table with an entry a row, for as many rows as a segment
    /// holds, which takes no more memory than what is looked at.
    pub(crate) fn zeros_but(n: usize, some: impl Iterator<Item = (usize, u32)>) -> Kept<u32> {
        let mut map = memmap2::MmapMut::map_anon(4 * n.max(1)).unwrap();
        some.for_each(|(i, x)| map[4 * i..][..4].copy_from_slice(&x.to_ne_bytes()));
        let bytes: crate::Buf = Arc::new(map.make_read_only().unwrap());
        Kept { a: Arr::mapped(&bytes, 0, 4 * n as u64).unwrap(), room: None }
    }

    struct File(std::fs::File);

    impl Scratch for Files {
        fn create(&self) -> io::Result<Box<dyn ScratchFile>> {
            static N: AtomicUsize = AtomicUsize::new(0);
            self.0.set(self.0.get() + 1);
            let path = std::env::temp_dir().join(format!("bitbm25-spill-{}-{}", std::process::id(), N.fetch_add(1, Relaxed)));
            let f = std::fs::File::options().read(true).write(true).create_new(true).open(&path)?;
            std::fs::remove_file(path)?;
            Ok(Box::new(File(f)))
        }
    }

    impl Write for File {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for File {
        fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    impl ScratchFile for File {
        fn map(self: Box<Self>) -> io::Result<Arc<dyn AsRef<[u8]> + Send + Sync>> {
            crate::Segment::map_file(&self.0)
        }
    }

    fn next(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x >> 11
    }

    /// `sorted` is a sort, in one piece, in pieces in memory, in a file, and in a file whose pieces
    /// are too many to merge at once; and it holds about its share.
    #[test]
    fn sorted_is_a_sort() {
        let mut x = 0x9e37_79b9_7f4a_7c15;
        for n in [0, 1, 2, 3, 100, 5_000, 200_000] {
            let items: Vec<u64> = (0..n).map(|_| next(&mut x) % 50_000).collect();
            let mut want = items.clone();
            want.sort_unstable();
            for share in [64, 1 << 10, 40 << 10, 1 << 20, 16 << 20] {
                let (heap, files) = (Heap::new(share), Files::default());
                let mut got = Vec::new();
                let stop = Stop::new(&|| false);
                sorted(&heap, &files, &stop, n, share, |a: &u64, b| a.cmp(b), |push| items.iter().try_for_each(|&x| push(x)), |x| {
                    got.push(x);
                    Ok(())
                })
                .unwrap();
                assert!(got == want, "{n} items in {share} bytes");
                assert!(heap.peak() <= share.max(256), "{n} items in {share} bytes: {}", heap.peak());
                assert_eq!(files.0.get() > 0, 8 * n > share - share / 16, "{n} items in {share} bytes: {} files", files.0.get());
            }
        }
    }

    /// Regions filled in any order, in memory and through their buffers.
    #[test]
    fn regions_hold_what_they_are_given() {
        let mut x = 0x2545_f491_4f6c_dd1d;
        for fits in [true, false] {
            let sizes = [0usize, 1, 900, 0, 255, 256, 257, 10_000];
            let (heap, files) = (Heap::new(usize::MAX), Files::default());
            let mut r = Regions::<u32>::new(&heap, &files, sizes.into_iter(), fits, 9_000).unwrap();
            let mut got = [0; 8];
            while got != sizes {
                let k = next(&mut x) as usize % 8;
                let n = (next(&mut x) as usize % 400).min(sizes[k] - got[k]);
                r.extend(k, (got[k]..got[k] + n).map(|i| (k * 100_000 + i) as u32).collect::<Vec<_>>().into_iter()).unwrap();
                got[k] += n;
            }
            let stop = Stop::new(&|| false);
            let want: Vec<u32> = sizes.iter().enumerate().flat_map(|(k, &n)| (0..n).map(move |i| (k * 100_000 + i) as u32)).collect();
            assert!(r.finish(&stop).unwrap()[..] == want, "in memory: {fits}");
        }
    }

    /// A spool in memory, past its share, and in one buffer.
    #[test]
    fn spools_hold_what_they_are_given() {
        for share in [8, 1 << 10, 5_000, 1 << 20] {
            let (heap, files) = (Heap::new(usize::MAX), Files::default());
            let mut s: Spool<u32> = Spool::new(&heap, &files, share).unwrap();
            let want: Vec<u32> = (0..30_000).collect();
            for some in want.chunks(777) {
                match some[0] % 3 {
                    0 => s.extend(some).unwrap(),
                    1 => s.extend_from(some.iter().copied()).unwrap(),
                    _ => some.iter().for_each(|&x| s.push(x).unwrap()),
                }
            }
            assert_eq!(s.len(), 30_000);
            assert!(s.finish().unwrap().checked(&Stop::new(&|| false)).unwrap()[..] == want, "{share} bytes");
            assert_eq!(files.0.get(), (share < 120_000) as usize);
            assert!(heap.peak() <= share * 3 / 2, "{share}: {}", heap.peak());
        }
    }
}
