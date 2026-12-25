//! A run of a build: a builder's rows as a segment, written front to back as they are encoded, so
//! that the segment is never in memory.
//!
//! The bytes are `Builder::finish`'s. What the builder holds goes as soon as it is written: the
//! terms, then the ids, then a field or a column at a time. The sections that come after the one
//! being written are kept in spools, which move to files past their share of the memory left.

use std::io::{self, Seek, Write};

use super::build_terms::Ordered;
use super::stream::{class, header_room, put_terms, write_positions, write_term, Against, Env, FieldPlan, Lexicon, Output, Section, Summary};
use super::*;
use crate::scratch::{Block, Kept, Scratch, Spool};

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
    // the buffers share what the builder leaves
    let mut held = env.heap.room(b.memory_bytes());
    let order = b.settle_order();
    let new_of = (order == Order::Length).then(|| b.row_order().1);
    let new_of = new_of.as_deref();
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
    drop(rest);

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
