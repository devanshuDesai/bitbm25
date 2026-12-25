//! The merge that ends a build: the runs a build cut, as one segment, written front to back.
//!
//! The segment is byte for byte the one of `Merge::as_one_build`. That merge holds arrays as long as the table;
//! this one reads every section of the output from the runs in the order it is written, since each
//! run already has its rows, its terms and its keywords in the output's order. What it holds is a
//! cursor per run, and buffers and arrays it can put in files (`scratch`).

use std::io;
use std::sync::Arc;

use crate::seg::stream::{self, Against, Env, FieldPlan, Gather, Lexicon, Output, Part, RowOrder, Section, Stretch, Summary, Target};
use crate::seg::{self, Index, Meta, Order, SegMeta};
use crate::scratch::{called, sorted, vector, Block, Finished, Kept, Regions, Room, Scratch, Spool, Stop};
use crate::walk::{Key, Walk};
use crate::{bad_input, column, interrupted, invalid, refuse, Buf, ColumnSpec, Schema, SegmentInfo, Ties};

/// The merge that ends a CREATE INDEX: `Merge::as_one_build` for the runs one build wrote, inside a
/// budget at any size, its working state in the host's temporary files.
///
/// The runs are segment files of this build's `Builder`, oldest first, none of their rows left out. The
/// output's rows go by length, equal lengths by id, and all by id without a text field: a run whose rows
/// don't, since its builder wasn't asked for that (`Builder::as_one_build`), is put in order anew.
pub struct BuildMerge {
    schema: Option<Arc<Schema>>,
    order: Order,
    runs: Vec<Run>,
    memory: usize,
    stop: Box<dyn Fn() -> bool>,
}

/// A segment to merge, in a file: one of the host's runs, or what a pass made of several.
struct Run {
    bytes: Buf,
    name: String, // what the host calls the file
}

impl BuildMerge {
    /// `runs`: each one's bytes, at an address aligned to 8 bytes, as `ScratchFile::map` gives them.
    /// They are opened as they are merged, and let go as soon as they have been. `schema`: the
    /// index's current one, as for `Merge::in_schema`; None for runs built without one.
    pub fn new(schema: Option<Arc<Schema>>, runs: Vec<Arc<dyn AsRef<[u8]> + Send + Sync>>) -> BuildMerge {
        let runs = runs.into_iter().map(|bytes| Run { bytes, name: String::new() }).collect();
        BuildMerge { schema, order: Order::Length, runs, memory: usize::MAX, stop: Box::new(|| false) }
    }

    /// The tuning that the build gave its builders (`BuildOptions::tuning`; default: none). Under
    /// `order=added` the rows stay as they came, run after run.
    pub fn tuning(mut self, text: &str) -> io::Result<BuildMerge> {
        self.order = seg::parse_tuning(text)?;
        Ok(self)
    }

    /// What the host calls each run's file, in the runs' order, for the error of one whose bytes have
    /// changed.
    pub fn names(mut self, names: impl IntoIterator<Item = String>) -> BuildMerge {
        self.runs.iter_mut().zip(names).for_each(|(run, name)| run.name = name);
        self
    }

    /// The most heap the merge may hold (default: no limit), whatever the runs' size and number. It
    /// makes temporary files for the rest. Mapped runs and files don't count, nor does what the
    /// host's own `Scratch` allocates.
    ///
    /// It needs some whatever it is given: 256 KiB; three times the output's header; for each of the two
    /// largest runs, what opening it takes (`Segment::metadata_bytes`), its longest term twice, or 8 KiB
    /// if that is more, and 4 KiB; and 256 KiB for keywords, if a column has any, which a dictionary
    /// puts together up to 64 KiB long. A budget under that is taken as that.
    pub fn memory(mut self, bytes: usize) -> BuildMerge {
        self.memory = bytes;
        self
    }

    /// Calls `f` at least every 65,536 rows or postings and every 4,096 terms; the merge fails with
    /// `Interrupted` as soon as it returns true.
    pub fn interrupt(mut self, f: impl Fn() -> bool + 'static) -> BuildMerge {
        self.stop = Box::new(f);
        self
    }

    /// Writes the merged segment to `out`, from its first byte, and says what it wrote. `out` holds
    /// a segment only if this returns one.
    pub fn write_to(self, scratch: &dyn Scratch, out: &mut (impl io::Write + io::Seek)) -> io::Result<SegmentInfo> {
        let BuildMerge { schema, order, runs, memory, stop } = self;
        let schema = schema.as_deref();
        crate::check_inputs(runs.len())?;
        if runs.is_empty() {
            // no rows: the schema's segment, which has nothing to stream
            let seg = crate::merged_in_memory(&[], schema, Ties::Ids, 1, &*stop)?;
            seg.write_to(out)?;
            return Ok(seg.info());
        }
        let env = Env::new(memory, scratch, &*stop);
        env.stop.call()?;
        let numbering = Numbering::new(&env, schema, order, &runs)?;
        let runs = passes(&env, schema, &numbering, runs)?;
        let info = merge(&env, schema, &numbering, runs, out)?;
        #[cfg(feature = "oracle")]
        crate::oracle::BUILD_MERGE_HELD.store(env.heap.peak(), std::sync::atomic::Ordering::Relaxed);
        Ok(info)
    }
}

/// What a merge has left after its runs, at least, for everything else it holds.
const WORK: usize = 256 << 10;
/// What a run takes beside its header's tables and its longest keys: its places in the merge's
/// tables, a block of a column's codes, a buffer of a table in a file.
const RUN: usize = 4 << 10;

/// The most of the heap that `idx`, opened, takes while it is merged.
fn cost(env: &Env, idx: &Index, tables: usize) -> io::Result<usize> {
    let keyword = idx.columns.iter().map(column::rebuilt_entry_bound).max().unwrap_or(0);
    Ok(tables + 2 * idx.key_room(&env.stop)? + keyword + RUN)
}

/// Merges neighbouring runs into files until one merge can take what is left: every run costs some
/// memory, and all of them together get half of the budget. As few are merged before the last
/// merge as that allows. Neighbours, so that rows that tie by length and id keep their runs' order.
fn passes(env: &Env, schema: Option<&Schema>, numbering: &Numbering, mut runs: Vec<Run>) -> io::Result<Vec<Run>> {
    let budget = env.heap.left();
    let limit = (budget / 2).min(budget.saturating_sub(WORK));
    let cost_of = |run: &Run| -> io::Result<usize> {
        let (idx, room) = open(env, run)?;
        cost(env, &idx, room.bytes())
    };
    let mut total = 0usize;
    for run in &runs {
        total += cost_of(run)?;
        env.stop.call()?;
    }
    #[cfg(feature = "oracle")]
    crate::oracle::BUILD_MERGE_PASSES.store(0, std::sync::atomic::Ordering::Relaxed);
    let mut at = 0;
    while total > limit && runs.len() > 2 {
        // as many runs as fit, or as few as leave the rest to fit with what they become
        let (mut n, mut sum, mut most) = (0, 0, 0);
        for run in &runs[at..] {
            let c = cost_of(run)?;
            if n >= 2 && (sum + c > limit || total - sum + most <= limit) {
                break;
            }
            (n, sum, most) = (n + 1, sum + c, most.max(c));
        }
        if n < 2 {
            at = 0; // the last run alone: from the first one on again
            continue;
        }
        let mut file = env.scratch.create()?;
        let mut some = vector(n)?;
        some.extend(runs.drain(at..at + n)); // their files go with them, before this one is read
        merge(env, schema, numbering, some, &mut file)?;
        let merged = Run { name: file.name(), bytes: file.map()? };
        total = total - sum + cost_of(&merged)?;
        runs.insert(at, merged); // (where at least two were)
        at = if at + 1 < runs.len() { at + 1 } else { 0 };
        #[cfg(feature = "oracle")]
        crate::oracle::BUILD_MERGE_PASSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(runs)
}

/// How the output numbers its rows, and what its header says of that: decided once over all runs, so
/// that a merge in passes comes to the same rows.
struct Numbering {
    order: Order,
    meta: SegMeta,
}

impl Numbering {
    fn new(env: &Env, schema: Option<&Schema>, order: Order, runs: &[Run]) -> io::Result<Numbering> {
        let mut first = None;
        let mut rows = 0;
        // each field's tokens and non-NULL rows, for the longest where the schema names no order field
        let count = schema.filter(|s| s.order_field.is_none()).map_or(0, |s| s.fields.len());
        let mut lens = env.heap.filled(count, (0u64, 0u64))?;
        for run in runs {
            let (idx, _room) = open(env, run)?;
            if let Some(s) = schema {
                crate::check_schema(s, std::iter::once(&idx))?;
            }
            rows += idx.rows();
            if order == Order::Added && idx.order() != order {
                return Err(bad_input("a run's rows go by length, where its build keeps them as they came"));
            }
            first.get_or_insert(idx.meta.clone());
            for (sum, fd) in lens.iter_mut().zip(&idx.fields) {
                *sum = (sum.0 + fd.stats.total_len, sum.1 + fd.stats.n as u64);
            }
            env.stop.call()?;
        }
        if rows >= u32::MAX as usize {
            return Err(refuse("builder-limit", "a segment holds at most 2^32 - 1 rows"));
        }
        let meta = first.expect("a merge of no runs is made elsewhere");
        let meta = match schema {
            Some(s) => SegMeta { schema: s.id, order_field: s.order_field.or_else(|| seg::longest(lens.iter().copied())) },
            None => meta,
        };
        Ok(Numbering { order, meta })
    }

    /// The field whose lengths order the rows.
    fn by(&self) -> usize {
        self.meta.order_field.unwrap_or(0) as usize
    }

    /// Whether the rows of `idx` already ascend in the output's order. Its header says which field's
    /// lengths they go by: a run built before any row had this one goes by another. It doesn't say
    /// whether equal lengths go by id, so the ids are read: where one doesn't pass the last, its row must
    /// be the longer. (Without a text field all lengths are 0.)
    fn ascends(&self, idx: &Index, stop: &Stop) -> io::Result<bool> {
        if self.order != Order::Length {
            return Ok(true);
        }
        if !idx.fields.is_empty() && (idx.order() != Order::Length || idx.meta.order_field != self.meta.order_field) {
            return Ok(false);
        }
        let len = |r: usize| idx.fields.get(self.by()).map_or(0, |f| f.dl(r));
        idx.ids_ascend_but(stop, |r| len(r - 1) < len(r))
    }
}

/// A run opened, and the room for what that holds.
fn open(env: &Env, run: &Run) -> io::Result<(Index, Room)> {
    let named = |e: io::Error| match e.kind() {
        io::ErrorKind::InvalidData => io::Error::new(e.kind(), format!("{}: {e}", called(&run.name))),
        _ => e,
    };
    let m = seg::metadata_bytes((*run.bytes).as_ref()).map_err(named)?;
    let mut room = env.heap.room(m.peak() as usize);
    let idx = Index::from_bytes(run.bytes.clone()).map_err(named)?;
    room.shrink(m.retained() as usize);
    Ok((idx, room))
}

/// A row's place in the output's order among the rows of all runs: its length in the order field,
/// its id, its run.
type Rank = (u32, u64, u32);

/// The order of the output's rows: the runs', merged by length and id where that numbers them.
///
/// A run's rows stand one after another in the output for as long as they come before the next run's
/// first, and where they stop is searched for: in a serial build, whose runs hold ascending ids,
/// that is once a length.
fn number<'a>(env: &Env, runs: &'a [Index], numbering: &Numbering) -> io::Result<RowOrder<'a>> {
    let by = numbering.by();
    let mut ascends = env.heap.block(runs.len())?;
    for idx in runs {
        ascends.push(numbering.ascends(idx, &env.stop)?);
    }
    let anew: usize = runs.iter().zip(&ascends[..]).filter(|r| !r.1).map(|r| r.0.rows()).sum();
    let fits = anew * size_of::<u32>() <= env.share() / 4;
    let mut sorted = env.heap.block(runs.len())?;
    for (idx, &ascends) in runs.iter().zip(&ascends[..]) {
        sorted.push(match ascends {
            true => None,
            false => Some(sort_rows(env, idx, by, fits)?),
        });
    }
    let total = runs.iter().map(Index::rows).sum();
    let mut stretches: Spool<Stretch> = env.spool()?;
    if numbering.order != Order::Length {
        for (k, idx) in runs.iter().enumerate() {
            stretches.push(Stretch { run: k as u32, len: idx.rows() as u32 })?;
        }
        return Ok(RowOrder { runs, sorted, stretches: stretches.finish()?.checked(&env.stop)?, total });
    }
    let rank = |k: usize, place: usize| -> Rank {
        let r = sorted[k].as_ref().map_or(place, |s| s[place] as usize);
        (runs[k].fields.get(by).map_or(0, |f| f.dl(r)), runs[k].id(r), k as u32)
    };
    let mut at = env.heap.filled(runs.len(), 0u32)?;
    let _room = env.heap.room(runs.len() * size_of::<std::cmp::Reverse<Rank>>());
    let mut next = std::collections::BinaryHeap::from(vector(runs.len())?);
    next.extend((0..runs.len()).filter(|&k| runs[k].rows() > 0).map(|k| std::cmp::Reverse(rank(k, 0))));
    while let Some(std::cmp::Reverse((_, _, run))) = next.pop() {
        let (k, n) = (run as usize, runs[run as usize].rows());
        let from = at[k] as usize;
        let end = match next.peek() {
            None => n,
            // past the first row, in steps that double, then between the last two
            Some(&std::cmp::Reverse(until)) => {
                let (mut lo, mut step) = (from, 1);
                while lo + step < n && rank(k, lo + step) < until {
                    lo += step;
                    step *= 2;
                }
                let mut hi = n.min(lo + step);
                while hi - lo > 1 {
                    let mid = (lo + hi) / 2;
                    if rank(k, mid) < until {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                hi
            }
        };
        env.stop.tick(64)?; // the rows looked at
        stretches.push(Stretch { run, len: (end - from) as u32 })?;
        at[k] = end as u32;
        if end < n {
            next.push(std::cmp::Reverse(rank(k, end)));
        }
    }
    Ok(RowOrder { runs, sorted, stretches: stretches.finish()?.checked(&env.stop)?, total })
}

/// A row of a run whose rows are put in order anew.
#[derive(Clone, Copy)]
#[repr(C)]
struct Row {
    id: u64,
    len: u32,
    row: u32,
}

/// Where a row of such a run goes.
#[derive(Clone, Copy)]
#[repr(C)]
struct Place {
    run: u32,
    row: u32,
    new: u32,
}

// SAFETY: integers with no padding between them or after them.
unsafe impl crate::Plain for Row {}
unsafe impl crate::Plain for Place {}

/// The rows of a run that doesn't ascend, by length in field `by` and id; in memory if `fits`.
fn sort_rows(env: &Env, idx: &Index, by: usize, fits: bool) -> io::Result<Kept<u32>> {
    let mut out: Spool<u32> = Spool::sized(&env.heap, env.scratch, if fits { idx.rows() } else { env.write() / 4 })?;
    let len = |r: usize| idx.fields.get(by).map_or(0, |f| f.dl(r));
    let fill = |push: &mut dyn FnMut(Row) -> io::Result<()>| (0..idx.rows()).try_for_each(|r| push(Row { id: idx.id(r), len: len(r), row: r as u32 }));
    let by = |a: &Row, b: &Row| (a.len, a.id, a.row).cmp(&(b.len, b.id, b.row));
    sorted(&env.heap, env.scratch, &env.stop, idx.rows(), env.share() / 2, by, fill, |r| out.push(r.row))?;
    out.finish()?.checked(&env.stop)
}

/// For each run, the output's row of each of its rows; one run's after another's. In memory if
/// `fits`.
fn row_map(env: &Env, rows: &RowOrder, fits: bool) -> io::Result<Kept<u32>> {
    let sizes = rows.runs.iter().map(Index::rows);
    if fits {
        let mut map = env.heap.filled(rows.total, 0u32)?;
        let mut base = env.heap.block(rows.runs.len())?;
        sizes.fold(0, |at, n| {
            base.push(at);
            at + n
        });
        rows.pieces(env, |p| {
            let new = p.new as u32..(p.new + p.n) as u32;
            match p.range() {
                Some(r) => map[base[p.run] + r.start..base[p.run] + r.end].iter_mut().zip(new).for_each(|(m, new)| *m = new),
                None => new.enumerate().for_each(|(i, new)| map[base[p.run] + p.row(i)] = new),
            }
            Ok(())
        })?;
        return Ok(map.into());
    }
    let mut map = Regions::new(&env.heap, env.scratch, sizes, false, env.write())?;
    rows.pieces(env, |p| match p.range() {
        Some(_) => map.extend(p.run, p.new as u32..(p.new + p.n) as u32),
        None => Ok(()),
    })?;
    // the rows of a run sorted anew come here and there: by row, first
    let anew = rows.runs.iter().zip(rows.sorted.iter()).filter(|r| r.1.is_some()).map(|r| r.0.rows()).sum();
    if anew > 0 {
        let fill = |push: &mut dyn FnMut(Place) -> io::Result<()>| {
            rows.pieces(env, |p| match p.range() {
                Some(_) => Ok(()),
                None => (0..p.n).try_for_each(|i| push(Place { run: p.run as u32, row: p.row(i) as u32, new: (p.new + i) as u32 })),
            })
        };
        let by = |a: &Place, b: &Place| (a.run, a.row).cmp(&(b.run, b.row));
        sorted(&env.heap, env.scratch, &env.stop, anew, env.share() / 2, by, fill, |x| map.extend(x.run as usize, std::iter::once(x.new)))?;
    }
    map.finish(&env.stop)
}

/// Merges `runs` into one segment.
fn merge(env: &Env, schema: Option<&Schema>, numbering: &Numbering, runs: Vec<Run>, out: &mut dyn Target) -> io::Result<SegmentInfo> {
    let mut rooms = env.heap.block(runs.len())?;
    let mut opened = env.heap.block(runs.len())?;
    for run in runs {
        let (idx, room) = open(env, &run)?;
        idx.check_sections(&env.stop, &run.name)?; // the reads that follow trust what they find
        opened.push(idx);
        rooms.push(room);
    }
    let runs = &opened[..];
    let nf = schema.map_or(runs[0].fields.len(), |s| s.fields.len());
    let nc = schema.map_or(runs[0].columns.len(), |s| s.columns.len());
    if schema.is_none() && runs.iter().any(|s| s.fields.len() != nf) {
        return Err(bad_input("segments with different text fields merge only under the index's current schema: Merge::in_schema"));
    }
    if schema.is_none() && runs.iter().any(|s| s.columns.len() != nc) {
        return Err(bad_input("segments with different columns merge only under the index's current schema: Merge::in_schema"));
    }
    let mut fields = env.heap.block(nf)?;
    for f in 0..nf {
        fields.push(FieldPlan::new(runs, schema, f)?);
    }
    let mut columns: Block<(&ColumnSpec, bool, [u16; 4])> = env.heap.block(nc)?;
    for c in 0..nc {
        let having = || runs.iter().filter_map(|s| s.columns.get(c));
        let spec = having().next().map(|col| &col.spec).or(schema.map(|s| &s.columns[c])).expect("a column is a run's or the schema's");
        if having().any(|col| col.spec != *spec) {
            return Err(bad_input(format!("segments whose column {c} differs in kind can't be merged")));
        }
        columns.push((spec, having().any(|col| col.impure), [0; 4]));
    }
    let sections = 4 + fields.iter().map(FieldPlan::sections).sum::<usize>() + 4 * nc;
    let secs = env.heap.block(sections)?;
    let head = stream::header_room(env, nf, nc, sections);
    env.heap.leave(WORK);
    env.size_buffers();
    let mut out = Output::new(env, out, seg::header_bytes(nf, nc, sections), secs)?;

    let rows = number(env, runs, numbering)?;
    let Terms { n: terms, pos, spans } = Terms::write(env, &rows, &fields, &mut out)?;
    let ids_code = stream::put_ids(env, &rows, &mut out)?;
    let mut read = crc32fast::Hasher::new();
    for f in 0..nf {
        let (from, to) = (8 * spans[f].0 as usize, 8 * spans[f].1 as usize);
        stream::put_field(env, &rows, schema, f, &fields[f], pos.as_ref().map_or(&[], |p| &p.bytes()[from..to]), &mut read, &mut out)?;
    }
    if let Some(pos) = pos {
        pos.check(read)?; // every field's, one after another
    }
    drop(spans);
    let mut inputs = env.heap.block(runs.len())?;
    for c in 0..nc {
        inputs.clear();
        runs.iter().for_each(|s| inputs.push(s.columns.get(c)));
        columns[c].2 = column::stream::merge(env, columns[c].0, &inputs, &rows, &mut out, c)?;
    }
    let summary = Summary { order: numbering.order, ids_code, rows: rows.total, terms, meta: &numbering.meta, fields: &fields, columns: &columns };
    let bytes = out.finish(env, &summary, head)?;
    Ok(summary.info(bytes))
}

/// What the terms leave for the sections after them.
struct Terms {
    n: usize,
    /// The positions of every field after the first, one field's after another's, and where each
    /// field's are.
    pos: Option<Finished<u64>>,
    spans: Block<(u64, u64)>,
}

/// Run `k`'s next key in the output, if it has a term left.
fn next_key<'k>(runs: &[Index], nf: usize, heads: &[Option<Meta>], iters: &'k [seg::TermIter], k: usize) -> Option<Key<'k>> {
    heads[k].map(|_| Key::new(promoted(runs, nf, k), iters[k].term()))
}

/// Whether run `k`'s keys, being of its one field, take that field's number in a merge into several.
fn promoted(runs: &[Index], nf: usize, k: usize) -> bool {
    nf > 1 && !runs[k].multi()
}

impl Terms {
    /// Merges the runs' terms, one at a time, into the sections before the ids.
    fn write(env: &Env, rows: &RowOrder, fields: &[FieldPlan], out: &mut Output) -> io::Result<Terms> {
        let (runs, nf, n) = (rows.runs, fields.len(), rows.runs.len());
        // the walk over the runs' keys
        let mut longest = env.heap.block(n)?;
        for idx in runs {
            longest.push(idx.key_room(&env.stop)?);
        }
        let _keys = env.heap.room(longest.iter().sum::<usize>() + Walk::bytes(n) as usize);
        let longest_key = longest.iter().max().map_or(0, |n| n + 2);
        let mut iters = env.heap.block(n)?;
        let mut heads = env.heap.block(n)?;
        for (idx, &longest) in runs.iter().zip(longest.iter()) {
            let mut it = idx.terms_in(vector(longest)?);
            heads.push(it.next());
            iters.push(it);
        }
        let mut walk = Walk::new(n).map_err(|_| no_memory("the runs' next terms"))?;
        let mut parts = env.heap.block(n)?;
        let mut lex = Lexicon::new(env, longest_key)?;
        let mut spans = env.heap.filled(nf, (0u64, 0u64))?;
        // The first field's positions, or else the postings, go straight to the file, whose first
        // section they are.
        let mut post: Option<Spool<u64>> = match fields.first().is_some_and(|f| f.cfg.positions) {
            true => Some(Spool::sized(&env.heap, env.scratch, env.write() / 8)?),
            false => None,
        };
        let mut section = Spool::through(&env.heap, env.scratch, env.write(), Box::new(Section(out)))?;
        let mut rest: Spool<u64> = env.spool()?;

        // The arrays as long as the rows go to memory while half of what is left holds them, else to
        // files; and what they leave is a term's.
        let bytes = rows.total * size_of::<u32>();
        let mut arrays = env.share() / 2;
        let mut fits = || {
            let fits = bytes <= arrays;
            arrays -= if fits { bytes } else { 0 };
            fits
        };
        let (map_fits, dl_fits) = (fits(), fits());
        let wid_fits = fields.iter().any(|f| f.cfg.positions && f.ext) && fits();
        let map = row_map(env, rows, map_fits)?;
        let mut maps = env.heap.block(n)?;
        runs.iter().fold(&map[..], |map, idx| {
            let (own, rest) = map.split_at(idx.rows());
            maps.push(own);
            rest
        });
        let later = bytes * (dl_fits as usize + wid_fits as usize);
        let mut gather = Gather::new(&env.heap, n, env.share().saturating_sub(later).max(4 << 10))?;

        let mut against: Option<(usize, Against)> = None;
        let mut since = 0;
        let tick = |n: usize| env.stop.tick(n).is_err();
        walk.reset(n, |k| next_key(runs, nf, &heads, &iters, k), tick).ok_or_else(interrupted)?;
        while let Some(&first) = walk.holders().first() {
            let first = first as usize;
            let term = iters[first].term();
            let field: &[u8] = if promoted(runs, nf, first) { &[0, 0] } else { &[] };
            let f = if field.is_empty() { seg::key_field(term, nf > 1) as usize } else { 0 };
            let positions = fields.get(f).ok_or_else(|| invalid("a run's term is of a field it lacks"))?.cfg.positions;
            let df: usize = walk.holders().iter().map(|&k| heads[k as usize].map_or(0, |m| m.df as usize)).sum();
            if df <= 2 {
                let mut two = [(0, 0, None); 2];
                let mut n = 0;
                for &k in walk.holders() {
                    let k = k as usize;
                    for (row, tf, gaps) in runs[k].inline(&heads[k].expect("a holder has a term")) {
                        two[n] = (*maps[k].get(row as usize).ok_or_else(|| invalid("a run's term is in a row it lacks"))?, tf, gaps);
                        n += 1;
                    }
                }
                if n == 2 && two[1].0 < two[0].0 {
                    two.swap(0, 1);
                }
                lex.push_inline(field, term, &two[..n])?;
            } else {
                parts.clear();
                for &k in walk.holders() {
                    parts.push(Part::new(k as usize, &runs[k as usize], &heads[k as usize].expect("a holder has a term"))?);
                }
                if against.as_ref().is_none_or(|a| a.0 != f) {
                    drop(against.take()); // the last field's lengths, before this one's
                    let dl = stream::lengths(env, rows, f, false, dl_fits)?;
                    let wid = if positions && fields[f].ext { Some(stream::lengths(env, rows, f, true, wid_fits)?) } else { None };
                    against = Some((f, Against::new(env, fields[f].cfg.params, fields[f].avgdl, dl, wid)?));
                }
                let against = &mut against.as_mut().expect("made above").1;
                let spilled;
                let got = match gather.read(env, &parts, df, positions, &maps, &rows.sorted)? {
                    Some(got) => got,
                    None => {
                        spilled = gather.read_stretches(env, &mut parts, positions, &maps, &rows.sorted, rows.total)?;
                        spilled.view()
                    }
                };
                if got.rows.len() != df {
                    return Err(invalid("a run's term holds other rows than its lexicon says"));
                }
                let mut meta = match &mut post {
                    Some(post) => stream::write_term(got.rows, got.tfs, against, post, &env.stop)?,
                    None => stream::write_term(got.rows, got.tfs, against, &mut section, &env.stop)?,
                };
                if positions && f == 0 {
                    meta.set_pos(section.len());
                    stream::write_positions(got.rows, got.tfs, got.positions(), against, &mut section, &env.stop)?;
                } else if positions {
                    if spans[f] == (0, 0) {
                        spans[f].0 = rest.len();
                    }
                    meta.set_pos(rest.len() - spans[f].0);
                    stream::write_positions(got.rows, got.tfs, got.positions(), against, &mut rest, &env.stop)?;
                    spans[f].1 = rest.len();
                }
                lex.push(field, term, &meta, positions)?;
            }
            for &k in walk.holders() {
                heads[k as usize] = iters[k as usize].next();
            }
            walk.advance(|k| next_key(runs, nf, &heads, &iters, k), tick).ok_or_else(interrupted)?;
            since += 1;
            if since == 4096 {
                since = 0;
                env.stop.call()?;
            }
        }
        section.close()?;
        drop((against, gather, map, iters, parts));
        stream::put_terms(env, out, post, lex.heads, lex.bytes)?;
        let pos = if rest.len() > 0 { Some(rest.finish()?) } else { None };
        Ok(Terms { n: lex.n, pos, spans })
    }
}

fn no_memory(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::OutOfMemory, format!("memory for {what} of a build's merge"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared::{new_order, HostTicker};
    use crate::scratch::tests::Files;
    use crate::{Analyzer, BuildOptions, Builder, FieldSpec, SchemaId, TextValue};

    /// Runs of rows with few lengths, some NULL and some empty, `ids(i)` the `i`-th's: in one field
    /// or two, ordered by `by`.
    fn runs(n: usize, fields: usize, by: Option<u16>, x: &mut u64, mut to: impl FnMut(usize, u64) -> (usize, u64), k: usize) -> Vec<Index> {
        let mut s = Schema::new(SchemaId::default(), vec![FieldSpec::new(Analyzer::whitespace()); fields], vec![]);
        s.order_field = by;
        let mut b: Vec<Builder> = (0..k)
            .map(|_| {
                let mut o = BuildOptions::default();
                o.schema = Some(s.clone());
                Builder::new(o).unwrap().as_one_build()
            })
            .collect();
        for i in 0..n {
            let mut next = || {
                *x = x.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                *x >> 33
            };
            let texts: Vec<Option<String>> = (0..fields).map(|_| (next() % 8 > 0).then(|| "w ".repeat(next() as usize % 5))).collect();
            let texts: Vec<Option<TextValue>> = texts.iter().map(|t| t.as_deref().map(TextValue::One)).collect();
            let (run, id) = to(i, next());
            b[run].add_row(id, &texts, &[]).unwrap();
        }
        b.into_iter().map(|b| Arc::into_inner(b.finish().unwrap().0).unwrap()).collect()
    }

    /// The output's rows, and each run's rows in them, are what `Merge::as_one_build`'s sort gives: for a
    /// serial build's runs, a parallel one's, rows anywhere, no text, and runs in another field's
    /// order; in memory and in files.
    #[test]
    fn row_map_is_the_sort() {
        let mut x = 7;
        for (fields, by, own) in [(1, 0, Some(0)), (2, 1, Some(1)), (2, 1, Some(0)), (0, 0, None)] {
            for (name, how) in [("serial", 0), ("dealt", 1), ("anywhere", 2)] {
                let to = |i: usize, r: u64| match how {
                    0 => (i / 700, i as u64),
                    1 => ((i / 40 * 7 + i / 90) % 5, i as u64),
                    _ => (r as usize % 5, (i as u64 * 7919) % 100_003),
                };
                let runs = runs(3_500, fields, own, &mut x, to, 5);
                let views: Vec<crate::SegView> = runs.iter().map(|r| (r, &[][..])).collect();
                let (mut want, mut ids) = (Vec::new(), Vec::new());
                new_order(&views, Order::Length, Ties::Ids, by, &mut want, &mut ids, &mut HostTicker::new(&|| false)).unwrap();
                let numbering = Numbering { order: Order::Length, meta: SegMeta { schema: SchemaId::default(), order_field: (fields > 0).then_some(by as u16) } };
                let stop = Stop::new(&|| false);
                assert_eq!(numbering.ascends(&runs[0], &stop).unwrap(), own.is_none_or(|own| own as usize == by));
                for memory in [usize::MAX, 0] {
                    let files = Files::default();
                    let env = Env::new(memory, &files, &|| false);
                    let rows = number(&env, &runs, &numbering).unwrap();
                    let mut got = Vec::new();
                    rows.pieces(&env, |p| {
                        assert_eq!(p.new, got.len());
                        got.extend((0..p.n).map(|i| (p.run as u32, p.row(i) as u32)));
                        Ok(())
                    })
                    .unwrap();
                    assert!(got == want.iter().map(|&(_, k, r)| (k, r)).collect::<Vec<_>>(), "{name}, {fields} fields, by {by}, own {own:?}");
                    let map = row_map(&env, &rows, memory > 0).unwrap();
                    let base: Vec<usize> = runs.iter().scan(0, |at, r| Some(std::mem::replace(at, *at + r.rows()))).collect();
                    assert!(want.iter().enumerate().all(|(new, &(_, k, r))| map[base[k as usize] + r as usize] == new as u32), "{name}, {fields} fields, by {by}, own {own:?}: the map");
                    assert_eq!(files.0.get() > 0, memory == 0);
                }
            }
        }
    }
}
