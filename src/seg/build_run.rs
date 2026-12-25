//! A run of a build: a builder's rows as a segment, written front to back as they are encoded, so
//! that the segment is never in memory; and how much memory that takes.
//!
//! The bytes are `Builder::finish`'s. What the builder holds goes as soon as it is written: the
//! terms, then the ids, then a field or a column at a time. The sections that come after the one
//! being written are kept in spools, which move to files past their share of the memory left.
//!
//! `work` bounds what writing takes beside the builder, and `fits` asks it before every row, so a
//! build can always write what it holds within its memory. The bound follows the steps of `write`:
//! 1. The order of the rows, as the added row at each of the segment's and the segment's row of each
//!    added one, and room to sort by id: 12 bytes a row. Then only the second array stays.
//! 2. The terms: beside it one field's lengths in that order (and its extents, if it has any), 16 bytes
//!    for each term to sort them, where their table was, and the postings of one term, put together
//!    (`BuildTerms::postings`) and in order (`Ordered`).
//! 3. The ids and the fields: the terms are gone, and the first array of step 1 is made again.
//! 4. The columns: only that array is left of these, and each column takes what `ColumnBuild::work` says.

use std::io::{self, Seek, Write};

use super::build_terms::Ordered;
use super::stream::{class, header_room, put_terms, write_positions, write_term, Against, Env, FieldPlan, Lexicon, Output, Section, Summary};
use super::*;
use crate::scratch::{Block, Kept, Scratch, Spool};

/// What a run's buffers take at most, where no more memory is left for them: 8 KiB for the file's and as
/// much for the section being written, 12 for a spool, and 8 for `Against`'s table. The terms have two
/// spools, and two more with positions, and a column has three.
fn buffers(b: &Builder) -> usize {
    match (b.fields.is_empty(), b.fields.iter().any(|f| f.cfg.positions)) {
        (true, _) => 48 << 10,
        (_, false) => 52 << 10,
        (_, true) => 76 << 10,
    }
}

/// The rows, terms and so on that a builder has, or would have with a row more.
struct Size {
    rows: usize,
    terms: usize,
    /// The bytes of the postings of the term that has the most.
    most: usize,
    /// Whether a field with positions has rows whose extent passes their length.
    wide: bool,
    /// The largest `ColumnBuild::work`.
    column: usize,
}

/// What writing a run of `b`, grown to `n`, takes at most beside what `b` holds.
fn work_of(b: &Builder, n: &Size) -> usize {
    let row = taken(n.rows * 4);
    let any = |positions: bool| b.fields.iter().any(|f| f.cfg.positions == positions);
    let lengths = if n.wide { 2 * row } else { row };
    let terms = match b.fields.is_empty() {
        true => 0,
        false => row + lengths + b.terms.sorting(n.terms) + taken(n.most) + Ordered::heap(n.rows, n.most, any(false), any(true)),
    };
    // (an array of 8 bytes a row, the ids, is gone by the time that the columns are written)
    let columns = (row + n.column).saturating_sub(b.ids.bytes());
    // (the next builder is there already where it has the row that this one has no room for)
    buffers(b) + settings(b) + b.empty + taken(b.terms.longest()) + (3 * row).max(terms).max(columns)
}

/// What several things take in all: `usize::MAX` if one says that it can't be had.
fn sum(of: impl IntoIterator<Item = usize>) -> usize {
    of.into_iter().fold(0, usize::saturating_add)
}

/// What a run's header takes, and what is kept of each field and column to make it.
fn settings(b: &Builder) -> usize {
    let (nf, nc) = (b.fields.len(), b.columns.len());
    let sections = 4 + 7 * nf + 4 * nc;
    let field = size_of::<FieldPlan>() + size_of::<(u64, u64)>() + 64;
    let column = size_of::<(ColumnSpec, bool)>() + size_of::<(&ColumnSpec, bool, [u16; 4])>() + 64;
    b.settings + taken(nf * field) + taken(nc * column) + 2 * taken(sections * 40) + (8 << 10)
}

impl Builder {
    /// What `write_run` takes at most beside what the builder holds, with a budget of the two.
    pub fn run_bytes(&self) -> usize {
        let column = self.columns.iter().map(|c| c.work(0, 0)).max().unwrap_or(0);
        work_of(self, &Size { rows: self.ids.len(), terms: self.terms.len(), most: self.terms.most_bytes(), wide: self.wide(false), column })
    }

    /// `Size::wide`; `row`: with the row being added, whose lengths and extents are known.
    fn wide(&self, row: bool) -> bool {
        self.fields.iter().enumerate().any(|(f, field)| field.cfg.positions && (field.ext.len() > 0 || row && self.exts[f] > self.lens[f]))
    }
}

/// What rows to come add to a builder, at most.
#[derive(Clone, Copy, Default)]
struct More {
    rows: usize,
    /// Their words, and the bytes of those.
    words: usize,
    text: usize,
    /// The bytes that their values take, but for those of a word (`ColumnBuild::weight`).
    values: usize,
}

impl More {
    /// Takes `row` off; false, and nothing taken, if it is more than there is.
    fn take(&mut self, row: &More) -> bool {
        let fits = self.rows >= row.rows && self.words >= row.words && self.text >= row.text && self.values >= row.values;
        if fits {
            *self = More { rows: self.rows - row.rows, words: self.words - row.words, text: self.text - row.text, values: self.values - row.values };
        }
        fits
    }
}

/// Rows that a builder has room for, as of the last time that was worked out.
#[derive(Default)]
pub(super) struct Allowance {
    room: usize,
    spare: usize,
    /// `Size::wide` as it was then.
    wide: bool,
    left: More,
}

/// The most units that a word adds to the terms: a new name's slice but for its bytes, and a slice of the
/// largest size.
const WORD: usize = 140;

/// `Builder::add_row_within`'s question, of the row whose terms are in `text`, `spans` and `by_text`: whether
/// the builder with it, and a run of that or `spare` bytes, take at most `room`. `key` is room for a
/// term's name, and `a` is what the builder keeps between two rows.
///
/// Counting all that is too much for every row. So it is worked out for many rows like this one, as if each
/// of their words were a new term and needed a slice of the largest size too, and the next ones are taken off
/// that. Only the last rows of a run are counted one by one.
pub(super) fn fits(b: &Builder, a: &mut Allowance, room: usize, spare: usize, texts: &[Option<TextValue>], values: &[Value], key: &mut Vec<u8>) -> bool {
    let row = More { rows: 1, words: b.spans.len(), text: b.text.len(), values: values.iter().zip(&b.columns).map(|(v, c)| c.weight(v)).sum() };
    let wide = b.wide(true);
    if a.room <= room && a.spare >= spare && a.wide == wide && a.left.take(&row) {
        return true;
    }
    let left = room.saturating_sub(total(b, spare, wide, &More::default()));
    let each = 8 * WORD * row.words + 4 * (row.text + row.values) + 16 * (1 + b.fields.len() + b.columns.len());
    let mut n = (left / each).min(1 << 16);
    while n > 0 {
        let mut left = More { rows: n, words: n * row.words, text: n * row.text, values: n * row.values };
        if total(b, spare, wide, &left) <= room {
            left.take(&row);
            *a = Allowance { room, spare, wide, left };
            return true;
        }
        n /= 2;
    }
    *a = Allowance::default();
    fits_exactly(b, room, spare, wide, texts, values, key)
}

/// What `b` and a run of it, or `spare` bytes, take at most with `more`.
fn total(b: &Builder, spare: usize, wide: bool, more: &More) -> usize {
    let rows = b.ids.len() + more.rows;
    let fields = sum(b.fields.iter().map(|f| f.dl.growth(more.rows) + f.nulls.growth(rows) + f.ext.growth(more.rows)));
    let columns = sum(b.columns.iter().map(|c| c.growth(more.rows, more.values)));
    let column = b.columns.iter().map(|c| c.work(more.rows, more.values)).max().unwrap_or(0);
    let own = if more.text > crate::names::LONG { 2 * more.text + 64 * more.words } else { 0 };
    let terms = b.terms.growth(more.words, WORD * more.words + more.text.div_ceil(8), own);
    // (the arrays that a row is split into grow with the longest row)
    let words = 2 * (more.words * (size_of::<Span>() + size_of::<u32>()) + more.text);
    // one term has a posting a row, of two varints and one for each word if it has positions; what its
    // slices leave unused is under a third of them, and the last
    let longest = if more.rows == 0 { 0 } else { (10 * more.rows + 5 * more.words) * 3 / 2 + 8 * WORD };
    let size = Size { rows, terms: b.terms.len() + more.words, most: b.terms.most_bytes() + longest, wide, column };
    sum([b.held(), b.ids.growth(more.rows), fields, columns, terms, words, work_of(b, &size).max(spare)])
}

/// `fits`, of this row alone and what it does add.
fn fits_exactly(b: &Builder, room: usize, spare: usize, wide: bool, texts: &[Option<TextValue>], values: &[Value], key: &mut Vec<u8>) -> bool {
    let row = b.ids.len();
    let fields = sum(b.fields.iter().enumerate().map(|(f, field)| {
        let null = texts.get(f).is_none_or(Option::is_none);
        field.dl.growth(1) + if null { field.nulls.growth(row) } else { 0 } + if b.exts[f] > b.lens[f] { field.ext.growth(1) } else { 0 }
    }));
    let (mut columns, mut column) = (0usize, 0);
    for (c, col) in b.columns.iter().enumerate() {
        let weight = values.get(c).map_or(0, |v| col.weight(v));
        (columns, column) = (columns.saturating_add(col.growth(1, weight)), column.max(col.work(1, weight)));
    }
    let multi = b.fields.len() > 1;
    let (mut new, mut units, mut own, mut most) = (0, 0, 0, b.terms.most_bytes());
    for run in b.by_text.chunk_by(same_term(&b.text, &b.spans, multi)) {
        let (span, _, f) = &b.spans[run[0] as usize];
        key.clear();
        if multi {
            key.extend_from_slice(&f.to_be_bytes());
        }
        key.extend_from_slice(&b.text.as_bytes()[span.clone()]);
        let mut last = 0;
        let gaps = match b.fields[*f as usize].cfg.positions {
            true => run.iter().map(|&i| varint_len(u64::from(b.spans[i as usize].1 - std::mem::replace(&mut last, b.spans[i as usize].1)))).sum(),
            false => 0,
        };
        let step = b.terms.step(key, row as u32, run.len() as u32, gaps);
        (new, units, own, most) = (new + step.new as usize, units + step.units, own + step.own, most.max(step.held * 8));
    }
    let run = work_of(b, &Size { rows: row + 1, terms: b.terms.len() + new, most, wide, column });
    sum([b.held(), b.ids.growth(1), fields, columns, b.terms.growth(new, units, own), run.max(spare)]) <= room
}

/// `Builder::write_run`, for a builder that no row failed in.
pub(super) fn write(mut b: Builder, memory: usize, scratch: &dyn Scratch, out: &mut (impl Write + Seek)) -> io::Result<SegmentInfo> {
    let never = || false;
    let stop = b.stop.take();
    let stop: &dyn Fn() -> bool = match &stop {
        Some(f) => &**f,
        None => &never,
    };
    let env = Env::new(memory, scratch, stop);
    env.stop.call()?;
    // what isn't the buffers' is taken as it was counted; the buffers share what is left
    let mut held = env.heap.room(b.held());
    let _work = env.heap.room(b.run_bytes() - buffers(&b) - settings(&b) - b.empty);
    let order = b.settle_order();
    let new_rows = (order == Order::Length).then(|| b.row_order().1);
    let new_of = new_rows.as_deref();
    let Builder { meta, fields, mut terms, ids, columns, .. } = b;
    let rows = ids.len();

    let mut plans = env.heap.block(fields.len())?;
    for f in &fields {
        plans.push(FieldPlan::of(f.cfg.clone(), !f.nulls.is_empty(), f.ext.len() > 0, f.dl.iter().copied().max().unwrap_or(0), f.rows(), f.total_len()));
    }
    let sections = 4 + plans.iter().map(FieldPlan::sections).sum::<usize>() + 4 * columns.len();
    let secs = env.heap.block(sections)?;
    let head = header_room(&env, fields.len(), columns.len(), sections);
    env.size_buffers();
    let mut out = Output::new(&env, out, header_bytes(fields.len(), columns.len(), sections), secs)?;

    let rest = put_postings(&env, &mut terms, &plans, &fields, new_of, &mut out)?;
    let n_terms = terms.len();
    let bytes = terms.bytes();
    drop(terms);
    let mut free = |bytes: usize| {
        held.shrink(held.bytes().saturating_sub(bytes));
        env.size_buffers();
    };
    free(bytes);

    let by_new: Option<Vec<u32>> = new_of.map(|new| {
        let mut by = vec![0; rows];
        new.iter().enumerate().for_each(|(r, &new)| by[new as usize] = r as u32);
        by
    });
    let by_new = by_new.as_deref();
    let row = |r: usize| by_new.map_or(r, |by| by[r] as usize);
    // the ids, as wide as the largest needs (`Column::try_new`)
    let ids_code = if ids.iter().any(|&id| id > u64::from(u32::MAX)) { 3 } else { 2 };
    put_numbers(&env, rows, |r| ids[row(r)], ids_code, &mut out)?;
    out.close(S_IDS, 0)?;
    let bytes = ids.bytes();
    drop(ids);
    free(bytes);

    let mut read = crc32fast::Hasher::new();
    for (f, (field, plan)) in fields.into_iter().zip(plans.iter()).enumerate() {
        if plan.cfg.positions && f > 0 {
            let (from, to) = rest.spans[f];
            let pos = rest.pos.as_ref().map_or(&[][..], |p| &p.bytes()[8 * from as usize..8 * to as usize]);
            read.combine(&out.copy_summed(pos, &env.stop)?);
            out.close(S_POS, f)?;
        }
        let bytes = field.dl.bytes() + field.nulls.bytes() + field.ext.bytes();
        put_field(&env, f, &field, plan, row, new_of, &mut out)?;
        drop(field);
        free(bytes);
    }
    if let Some(pos) = &rest.pos {
        pos.check(read)?; // every field's, one after another
    }
    drop((rest, new_rows));

    let mut specs = env.heap.block(columns.len())?;
    let mut tags = env.heap.block(columns.len())?;
    for (c, column) in columns.into_iter().enumerate() {
        specs.push((column.spec.clone(), column.impure));
        let bytes = column.bytes();
        tags.push(column.write(&env, by_new, &mut out, c)?);
        free(bytes);
    }
    let mut heads = env.heap.block(specs.len())?;
    specs.iter().zip(tags.iter()).for_each(|((spec, impure), tags)| heads.push((spec, *impure, *tags)));
    let summary = Summary { order, ids_code, rows, terms: n_terms, meta: &meta, fields: &plans, columns: &heads };
    let bytes = out.finish(&env, &summary, head)?;
    Ok(summary.info(bytes))
}

/// What the terms leave for the fields after the first: their positions, one field's after another's,
/// and where each field's are.
struct Rest {
    pos: Option<crate::scratch::Finished<u64>>,
    spans: Block<(u64, u64)>,
}

/// Writes the sections before the ids.
fn put_postings(env: &Env, terms: &mut BuildTerms, plans: &[FieldPlan], fields: &[FieldBuild], new_of: Option<&[u32]>, out: &mut Output) -> io::Result<Rest> {
    let nf = plans.len();
    let names = terms.sorted();
    let mut lex = Lexicon::new(env, terms.longest())?;
    let mut spans = env.heap.filled(nf, (0u64, 0u64))?;
    // the first field's positions, or else the postings, are the file's first section
    let mut post: Option<Spool<u64>> = match plans.first().is_some_and(|f| f.cfg.positions) {
        true => Some(env.spool()?),
        false => None,
    };
    let mut section = Spool::through(&env.heap, env.scratch, env.write(), Box::new(Section(out)))?;
    let mut rest: Spool<u64> = env.spool()?;
    let mut term = Ordered::new(new_of, terms.most_bytes());
    let mut buf = Vec::new();
    let mut against: Option<(usize, Against)> = None;
    for (i, t) in names.into_iter().map(|t| t as u32).enumerate() {
        if i % 1024 == 1023 {
            env.stop.call()?;
        }
        let name = terms.name(t);
        let f = key_field(name, nf > 1) as usize;
        let positions = plans[f].cfg.positions;
        let bytes = terms.postings(t, &mut buf);
        if let Some((two, n)) = few(bytes, new_of, positions) {
            lex.push_inline(&[], name, &two[..n])?;
            continue;
        }
        term.read(bytes, positions);
        env.stop.tick(term.rows.len())?;
        if against.as_ref().is_none_or(|a| a.0 != f) {
            drop(against.take()); // the last field's lengths, before this one's
            against = Some((f, lengths(env, &plans[f], &fields[f], new_of)?));
        }
        let against = &mut against.as_mut().expect("made above").1;
        let (rows, tfs) = (&term.rows[..], &term.tfs[..]);
        let mut meta = match &mut post {
            Some(post) => write_term(rows, tfs, against, post, &env.stop)?,
            None => write_term(rows, tfs, against, &mut section, &env.stop)?,
        };
        if positions && f == 0 {
            meta.set_pos(section.len());
            write_positions(rows, tfs, |i, _| term.positions(i), against, &mut section, &env.stop)?;
        } else if positions {
            if spans[f] == (0, 0) {
                spans[f].0 = rest.len();
            }
            meta.set_pos(rest.len() - spans[f].0);
            write_positions(rows, tfs, |i, _| term.positions(i), against, &mut rest, &env.stop)?;
            spans[f].1 = rest.len();
        }
        lex.push(&[], name, &meta, positions)?;
    }
    section.close()?;
    drop((against, term, buf));
    put_terms(env, out, post, lex.heads, lex.bytes)?;
    Ok(Rest { pos: if rest.len() > 0 { Some(rest.finish()?) } else { None }, spans })
}

/// The postings of a term in one or two rows, as the lexicon keeps them: their positions are the
/// gaps that the builder has. None for a term in more.
fn few<'b>(bytes: &'b [u8], new_of: Option<&[u32]>, positions: bool) -> Option<([stream::Inline<'b>; 2], usize)> {
    let (mut two, mut n, mut at, mut row) = ([(0, 0, None); 2], 0, 0, 0u32);
    while at < bytes.len() {
        let to = two.get_mut(n)?;
        row += get_varint(bytes, &mut at) as u32;
        let tf = get_varint(bytes, &mut at) as u32;
        let from = at;
        if positions {
            skip_varints(bytes, &mut at, tf as usize);
        }
        *to = (new_of.map_or(row, |new| new[row as usize]), tf, positions.then_some(&bytes[from..at]));
        n += 1;
    }
    if n == 2 && two[1].0 < two[0].0 {
        two.swap(0, 1);
    }
    Some((two, n))
}

/// What field `f`'s terms are encoded against: its lengths in the segment's order.
fn lengths(env: &Env, plan: &FieldPlan, field: &FieldBuild, new_of: Option<&[u32]>) -> io::Result<Against> {
    let all = || -> io::Result<Block<u32>> {
        let mut dl = env.heap.filled(field.dl.len(), 0)?;
        match new_of {
            Some(new) => field.dl.iter().zip(new).for_each(|(&d, &new)| dl[new as usize] = d),
            None => field.dl.iter().zip(dl.iter_mut()).for_each(|(&d, to)| *to = d),
        }
        Ok(dl)
    };
    let wid: Option<Kept<u32>> = match plan.cfg.positions && plan.ext {
        true => {
            let mut wid = all()?;
            for &(r, e) in field.ext.iter() {
                let at = &mut wid[new_of.map_or(r, |new| new[r as usize]) as usize];
                *at = e.max(*at);
            }
            Some(wid.into())
        }
        false => None,
    };
    Against::new(env, plan.cfg.params, plan.avgdl, all()?.into(), wid)
}

/// `n` numbers, each `2 << code` bytes wide, into the open section.
fn put_numbers(env: &Env, n: usize, at: impl Fn(usize) -> u64, code: u32, out: &mut Output) -> io::Result<()> {
    let wide = 1usize << code;
    let mut some = [0u8; 512];
    for from in (0..n).step_by(some.len() / 8) {
        env.stop.tick(some.len() / 8)?;
        let to = n.min(from + some.len() / 8);
        some.chunks_exact_mut(wide).zip(from..to).for_each(|(b, i)| b.copy_from_slice(&at(i).to_le_bytes()[..wide]));
        out.put(&some[..(to - from) * wide])?;
    }
    Ok(())
}

/// Field `f`'s sections, but for its positions; `row` gives the added row at each of the segment's.
fn put_field(env: &Env, f: usize, field: &FieldBuild, plan: &FieldPlan, row: impl Fn(usize) -> usize, new_of: Option<&[u32]>, out: &mut Output) -> io::Result<()> {
    let n = field.dl.len();
    put_numbers(env, n, |r| u64::from(field.dl[row(r)]), plan.dl_code, out)?;
    out.close(S_LENGTHS, f)?;
    // each block's class: of its shortest row that isn't NULL
    for from in (0..n).step_by(64) {
        let least = (from..n.min(from + 64)).map(&row).filter(|&r| !field.nulls.has(r)).map(|r| field.dl[r]).min();
        out.put(&[class(least)])?;
    }
    out.close(S_BLEN, f)?;
    out.put(&plan.cfg.texts())?;
    out.close(S_TEXTS, f)?;
    if plan.nulls {
        for from in (0..n).step_by(64) {
            let word = (from..n.min(from + 64)).fold(0u64, |w, r| w | (field.nulls.has(row(r)) as u64) << (r - from));
            out.put(&word.to_le_bytes())?;
        }
        out.close(S_NULLS, f)?;
    }
    if plan.ext {
        let mut ext = env.heap.block(field.ext.len())?;
        field.ext.iter().for_each(|&(r, e)| ext.push((new_of.map_or(r, |new| new[r as usize]), e)));
        ext.sort_unstable();
        ext.iter().try_for_each(|x| out.put(&x.0.to_le_bytes()))?;
        out.close(S_EXT_ROWS, f)?;
        ext.iter().try_for_each(|x| out.put(&x.1.to_le_bytes()))?;
        out.close(S_EXT, f)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColumnKind;

    /// Whatever the memory, a run ends before its terms or a column's keywords take more than addresses
    /// reach, which would refuse the row.
    #[test]
    fn a_nearly_full_arena_ends_a_run() {
        for keywords in [false, true] {
            let mut schema = Schema::new(SchemaId { base: 1, paths: 0 }, vec![], vec![ColumnSpec::new(ColumnKind::Keyword, false)]);
            schema.order_field = None;
            let options = BuildOptions { schema: Some(schema), ..Default::default() };
            let mut b = Builder::new(if keywords { options } else { BuildOptions::default() }).unwrap();
            let arena = if keywords { b.columns[0].arena() } else { b.terms.arena() };
            arena.most = 16 * (32 << 10);
            let mut row = 0;
            loop {
                let word = format!("word{row}");
                let (texts, values) = match keywords {
                    true => (vec![], vec![Value::Keyword(word.as_bytes().into())]),
                    false => (vec![Some(TextValue::One(&word))], vec![]),
                };
                if !b.add_row_within(1 << 50, 0, row, &texts, &values).unwrap() {
                    break;
                }
                row += 1;
            }
            assert!(row > 10_000 && b.rows() as u64 == row, "{row} rows");
        }
    }
}
