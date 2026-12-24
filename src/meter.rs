//! What an aggregate holds, against its budget. Every byte is charged before it is allocated, and
//! what a charge admits is reserved fallibly: the allocator's refusal is the budget's own.

use std::collections::HashMap;
use std::io;

use crate::heap_bound::table_heap;
use crate::{RangeValue, Value};

/// The bytes held now, the most held at once, and the most that may be.
pub(crate) struct Meter {
    used: usize,
    peak: usize,
    budget: usize,
    shares: usize, // the budget that caches and buffers take shares of (`share`)
    beside: usize, // what `beside` says is taken
    limbs: usize, // the largest vector of a sum's limbs, in bytes (`limbs`)
}

/// The bytes of a table of `K` and `V` whose `capacity()` is `capacity`. Exact, but for a control
/// group of 8 bytes taken as 16 (`heap_bound::table`).
fn table_bytes<K, V>(capacity: usize) -> usize {
    table_heap(capacity, std::mem::size_of::<(K, V)>()) as usize
}

/// The bytes `m`'s table takes, to give back once it is gone.
pub(crate) fn table_of<K, V, S>(m: &HashMap<K, V, S>) -> usize {
    table_bytes::<K, V>(m.capacity())
}

/// The bytes `v`'s buffer takes.
pub(crate) fn buffer_of<T>(v: &Vec<T>) -> usize {
    v.capacity() * std::mem::size_of::<T>()
}

impl Meter {
    pub(crate) fn new(budget: usize) -> Meter {
        Meter { used: 0, peak: 0, budget, shares: budget, beside: 0, limbs: 0 }
    }

    /// A meter of `budget` bytes of which `held` are taken: caches and buffers share what is left.
    pub(crate) fn beside(budget: usize, held: usize) -> io::Result<Meter> {
        let mut m = Meter { shares: budget.saturating_sub(held), ..Meter::new(budget) };
        m.beside_now(held)?;
        Ok(m)
    }

    /// What was taken beside is `held` bytes now.
    pub(crate) fn beside_now(&mut self, held: usize) -> io::Result<()> {
        self.give(self.beside);
        self.beside = 0;
        self.take(held)?;
        self.beside = held;
        Ok(())
    }

    /// A meter for states no budget holds. There is nothing for a cache to take a share of.
    pub(crate) fn unlimited() -> Meter {
        Meter { shares: 0, ..Meter::new(usize::MAX) }
    }

    /// An `n`th of the budget, or of what `beside` left of it: the most a cache or a buffer may be,
    /// whose size is a choice.
    pub(crate) fn share(&self, n: usize) -> usize {
        self.shares / n
    }

    pub(crate) fn used(&self) -> usize {
        self.used
    }

    pub(crate) fn peak(&self) -> usize {
        self.peak
    }

    /// Whether `bytes` more would pass the budget.
    pub(crate) fn passes(&self, bytes: usize) -> bool {
        self.used.saturating_add(bytes) > self.budget
    }

    /// `agg-memory-exceeded`, for `bytes` more than is held.
    #[cold]
    pub(crate) fn refusal(&self, bytes: usize) -> io::Error {
        let used = self.used.saturating_add(bytes);
        crate::agg::refusal(io::ErrorKind::OutOfMemory, "agg-memory-exceeded", format!("the aggregate's groups and states passed their budget of {} bytes", self.budget), vec![("used", used.to_string()), ("budget", self.budget.to_string())])
    }

    /// Charges `bytes`, to be allocated next.
    #[inline]
    pub(crate) fn take(&mut self, bytes: usize) -> io::Result<()> {
        if self.passes(bytes) {
            return Err(self.refusal(bytes));
        }
        self.used += bytes;
        self.peak = self.peak.max(self.used);
        Ok(())
    }

    /// Gives back `bytes`, freed. (What no budget holds, another meter may have charged.)
    #[inline]
    pub(crate) fn give(&mut self, bytes: usize) {
        self.used = self.used.saturating_sub(bytes);
    }

    /// `x` after `v`'s items, with `room` for it.
    #[inline]
    pub(crate) fn push<T>(&mut self, v: &mut Vec<T>, x: T) -> io::Result<()> {
        if v.len() == v.capacity() {
            self.grow(v, 1)?;
        }
        v.push(x);
        Ok(())
    }

    /// Room for `more` items after `v`'s, by doubling. The old buffer and the new are both charged
    /// while the items move.
    #[inline]
    pub(crate) fn room<T>(&mut self, v: &mut Vec<T>, more: usize) -> io::Result<()> {
        if v.capacity() - v.len() >= more {
            return Ok(());
        }
        self.grow(v, more)
    }

    #[inline(never)]
    fn grow<T>(&mut self, v: &mut Vec<T>, more: usize) -> io::Result<()> {
        let size = std::mem::size_of::<T>();
        let (len, old) = (v.len(), v.capacity());
        let new = len.saturating_add(more).max(old.saturating_mul(2)).max(4);
        self.reserve(new.saturating_mul(size), || v.try_reserve_exact(new - len))?;
        self.give(old * size);
        Ok(())
    }

    /// `room` for a sum's limbs. Building a sum's value copies them (`sum_room`).
    #[inline]
    pub(crate) fn limbs<T>(&mut self, v: &mut Vec<T>, more: usize) -> io::Result<()> {
        if v.capacity() - v.len() >= more {
            return Ok(());
        }
        self.grow(v, more)?;
        self.limbs = self.limbs.max(v.capacity() * std::mem::size_of::<T>());
        Ok(())
    }

    /// What making one sum's value takes at most beside its state, whose largest vector of limbs
    /// has `L` bytes. Decimal limbs of `L` bytes, 8 for each 30 bits, are a binary integer of
    /// `F` = 15/32 `L` bytes. A sum copies its binary share (at most `L`), makes the integer of its
    /// decimal share (3 `F` while its vector doubles), adds it to the copy (`F`) and writes the
    /// value (`F`): 3.4 `L`. Moments at a running scale have no binary share, and hold the squares'
    /// integer (2 `F`) meanwhile: 3.3 `L`.
    pub(crate) fn sum_room(&self) -> usize {
        self.limbs.saturating_mul(4)
    }

    /// An empty vector with room for exactly `n` items.
    pub(crate) fn exact<T>(&mut self, n: usize) -> io::Result<Vec<T>> {
        let bytes = n.saturating_mul(std::mem::size_of::<T>());
        self.take(bytes)?;
        reserved(n).inspect_err(|_| self.give(bytes))
    }

    /// A default value in a box.
    pub(crate) fn one<T: Default>(&mut self) -> io::Result<Box<T>> {
        let mut v = self.exact(1)?;
        v.push(T::default());
        Ok(sole(v))
    }

    /// Room for one more entry in `m`. A full table's successor is charged beside it while the
    /// entries move.
    #[inline]
    pub(crate) fn entry<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(&mut self, m: &mut HashMap<K, V, S>) -> io::Result<()> {
        if m.len() < m.capacity() {
            return Ok(());
        }
        self.entries(m, 1)
    }

    /// Room for `more` entries in `m`.
    #[inline(never)]
    pub(crate) fn entries<K: Eq + std::hash::Hash, V, S: std::hash::BuildHasher>(&mut self, m: &mut HashMap<K, V, S>, more: usize) -> io::Result<()> {
        let old = m.capacity();
        if old - m.len() >= more {
            return Ok(());
        }
        // as hashbrown sizes it: for the entries, and at least one past the table it has
        let new = m.len().saturating_add(more).max(old + 1);
        self.reserve(table_bytes::<K, V>(new), || m.try_reserve(more))?;
        self.give(table_bytes::<K, V>(old));
        Ok(())
    }

    /// `bytes` as a boxed slice, exactly as long.
    pub(crate) fn boxed(&mut self, bytes: &[u8]) -> io::Result<Box<[u8]>> {
        let mut v = self.exact(bytes.len())?;
        v.extend_from_slice(bytes);
        Ok(v.into_boxed_slice())
    }

    /// Charges `bytes`, then has `alloc` reserve them.
    fn reserve(&mut self, bytes: usize, alloc: impl FnOnce() -> Result<(), std::collections::TryReserveError>) -> io::Result<()> {
        self.take(bytes)?;
        alloc().map_err(|_| {
            self.give(bytes);
            self.refusal(bytes)
        })
    }
}

/// The refusal of an allocator that was asked for `bytes`: the budget's, whatever that was.
#[cold]
pub(crate) fn refused(bytes: usize) -> io::Error {
    crate::agg::refusal(io::ErrorKind::OutOfMemory, "agg-memory-exceeded", format!("the allocator refused the aggregate {bytes} bytes"), vec![("used", bytes.to_string()), ("budget", bytes.to_string())])
}

/// An empty vector with room for exactly `n` items. An allocator that refuses it is the budget's
/// refusal, whatever the budget said. (`Vec::try_reserve_exact`, which has a buffer to grow in mind,
/// takes 40 instructions more: a group makes three of these.)
#[inline]
pub(crate) fn reserved<T>(n: usize) -> io::Result<Vec<T>> {
    if n == 0 || std::mem::size_of::<T>() == 0 {
        return Ok(Vec::new());
    }
    let layout = std::alloc::Layout::array::<T>(n).map_err(|_| refused(usize::MAX))?;
    // SAFETY: the layout has bytes, and it is the one a vector of capacity `n` frees its buffer by.
    unsafe {
        let p = std::alloc::alloc(layout).cast::<T>();
        match p.is_null() {
            true => Err(refused(layout.size())),
            false => Ok(Vec::from_raw_parts(p, 0, n)),
        }
    }
}

/// The one item of `v`, whose capacity is one, in a box: `Box::new` can't be refused memory.
pub(crate) fn sole<T>(v: Vec<T>) -> Box<T> {
    assert!(v.len() == 1 && v.capacity() == 1);
    let b: Box<[T]> = v.into_boxed_slice();
    // SAFETY: a slice of one item has the layout of the item, and the box gives up its pointer.
    unsafe { Box::from_raw(Box::into_raw(b).cast()) }
}

/// The heap bytes `v` holds beyond its own size.
pub(crate) fn held(v: &Value<'static>) -> usize {
    use std::borrow::Cow;
    match v {
        Value::Keyword(Cow::Owned(k)) | Value::WideNumeric(Cow::Owned(k)) => k.capacity(),
        Value::Range(r) => std::mem::size_of::<RangeValue>() + held(&r.lower) + held(&r.upper),
        Value::Multi(Cow::Owned(els)) => els.capacity() * std::mem::size_of::<Value>() + els.iter().map(held).sum::<usize>(),
        _ => 0,
    }
}
