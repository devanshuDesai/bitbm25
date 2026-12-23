//! highlight_ansi's width pass, three ways: 98eb1cb's (`old`, then its clip pass), 3b787d0's
//! (`new`, F7), and a candidate (`opt`) that must equal `new` on every input. Instructions counted
//! in process, as bench/analysis_ab counts them.
use std::ops::Range;

extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    fn getpid() -> i32;
}
fn instructions() -> u64 {
    let mut b = [0u64; 64];
    let r = unsafe { proc_pid_rusage(getpid(), 4, b.as_mut_ptr()) };
    assert_eq!(r, 0);
    b[2 + 29]
}

fn joined(document: &str, marks: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut units: Vec<Range<usize>> = Vec::new();
    let mut at = None;
    for (i, c) in document.char_indices().chain([(document.len(), ' ')]) {
        match (c.is_whitespace(), at) {
            (false, None) => at = Some(i),
            (true, Some(s)) => {
                units.push(s..i);
                at = None;
            }
            _ => {}
        }
    }
    let mut joined: Vec<Range<usize>> = Vec::new();
    let mut next = 0;
    for u in units.into_iter() {
        while marks.get(next).is_some_and(|m| m.end <= u.start) {
            next += 1;
        }
        match joined.last_mut() {
            Some(last) if marks.get(next).is_some_and(|m| m.start < last.end) => last.end = u.end,
            _ => joined.push(u),
        }
    }
    joined
}

#[inline(never)]
fn old(document: &str, marks: &[Range<usize>], width: usize) -> Vec<Range<usize>> {
    let mut breaks: Vec<Range<usize>> = Vec::new();
    let joined = joined(document, marks);
    let chars = |r: Range<usize>| document[r].chars().count();
    let mut line = 0usize;
    let mut prev_end = 0usize;
    for (n, u) in joined.iter().enumerate() {
        if n % 4096 == 0 {
            std::hint::black_box(());
        }
        let gap = prev_end..u.start;
        let gap_text = &document[gap.clone()];
        let w = chars(u.clone());
        if let Some(nl) = gap_text.rfind('\n') {
            line = chars(gap.start + nl + 1..gap.end) + w;
        } else if n > 0 && line + chars(gap.clone()) + w > width && line > 0 {
            breaks.push(gap);
            line = w;
        } else {
            line += chars(gap) + w;
        }
        prev_end = u.end;
    }
    let mut next = 0;
    for b in breaks.iter_mut() {
        while marks.get(next).is_some_and(|m| m.end <= b.start) {
            next += 1;
        }
        let (first, second) = (marks.get(next), marks.get(next + 1));
        let after = match first {
            Some(m) if m.start <= b.start => {
                if m.end > b.end {
                    b.end = b.start;
                    None
                } else {
                    b.start = m.end;
                    second
                }
            }
            _ => first,
        };
        if let Some(m) = after.filter(|m| m.start < b.end) {
            b.end = m.start;
        }
    }
    breaks
}

#[inline(never)]
fn new(document: &str, marks: &[Range<usize>], width: usize) -> Vec<Range<usize>> {
    let mut breaks: Vec<Range<usize>> = Vec::new();
    let joined = joined(document, marks);
    let chars = |r: Range<usize>| document[r].chars().count();
    let mut next = 0;
    let mut cut = |mut b: Range<usize>| {
        while marks.get(next).is_some_and(|m| m.end <= b.start) {
            next += 1;
        }
        let (first, second) = (marks.get(next), marks.get(next + 1));
        let after = match first {
            Some(m) if m.start <= b.start => {
                if m.end > b.end {
                    b.end = b.start;
                    None
                } else {
                    b.start = m.end;
                    second
                }
            }
            _ => first,
        };
        if let Some(m) = after.filter(|m| m.start < b.end) {
            b.end = m.start;
        }
        b
    };
    let mut line = 0usize;
    let mut run: Option<(Range<usize>, Option<usize>, Range<usize>)> = None;
    for (n, u) in joined.iter().enumerate() {
        if n % 4096 == 0 {
            std::hint::black_box(());
        }
        let (gap, nl, replaced) = run.take().unwrap_or_else(|| (0..u.start, document[..u.start].rfind('\n'), u.start..u.start));
        run = joined.get(n + 1).map(|v| (u.end..v.start, document[u.end..v.start].rfind('\n'), cut(u.end..v.start)));
        let tail = match &run {
            Some((_, None, after)) => chars(u.end..after.start),
            _ => 0,
        };
        let w = chars(u.clone());
        if let Some(nl) = nl {
            line = chars(gap.start + nl + 1..gap.end) + w;
        } else if n > 0 && line + chars(gap.clone()) + w + tail > width && line > 0 {
            line = chars(replaced.end..gap.end) + w;
            breaks.push(replaced);
        } else {
            line += chars(gap) + w;
        }
    }
    breaks
}

include!("opt.rs");
mod tags;

fn rng(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Random documents of letters, spaces, tabs, line feeds and two-byte letters, with merged
/// marks (ascending, apart, on character boundaries, some holding whitespace).
fn check() {
    let pieces = ["a", "bb", " ", " ", "\n", "\t", "é", "ccc", "  "];
    let mut st = 0x9e3779b97f4a7c15u64;
    for case in 0..400_000 {
        let n = (rng(&mut st) % 40) as usize;
        let doc: String = (0..n).map(|_| pieces[(rng(&mut st) % pieces.len() as u64) as usize]).collect();
        let bounds: Vec<usize> = doc.char_indices().map(|(i, _)| i).chain([doc.len()]).collect();
        let mut marks = Vec::new();
        let mut at = 0usize;
        while at + 1 < bounds.len() {
            let s = at + (rng(&mut st) % 6) as usize;
            let e = s + 1 + (rng(&mut st) % 4) as usize;
            if e >= bounds.len() {
                break;
            }
            marks.push(bounds[s]..bounds[e]);
            at = e + 1;
        }
        for width in [1, 2, 3, 4, 6, 9, 80] {
            let (a, b) = (new(&doc, &marks, width), opt(&doc, &marks, width));
            assert_eq!(a, b, "case {case}: {doc:?} marks {marks:?} width {width}");
        }
    }
    println!("check: opt equals new on 400,000 random documents x 7 widths");
}

fn main() {
    for (name, f) in [("tags_old", tags::tags_old as fn(&str, &str, usize, usize, usize) -> (u64, u64)), ("tags_new", tags::tags_new)] {
        let i0 = instructions();
        let mut acc = 0u64;
        for k in 0..1_000_000usize {
            let (a, b) = f(std::hint::black_box("<b>"), std::hint::black_box("</b>"), k & 255, 5, 1);
            acc = acc.wrapping_add(a ^ b);
        }
        println!("{name}: {} instructions a call ({acc})", (instructions() - i0) / 1_000_000);
    }
    check();
    // hd: 500 documents of 400 words, `apple` every 50th, each apple a mark
    let docs: Vec<(String, Vec<Range<usize>>)> = (1..=500u64)
        .map(|g| {
            let mut s = String::new();
            let mut marks = Vec::new();
            for i in 1..=400u64 {
                if i > 1 {
                    s.push(' ');
                }
                if (g * 31 + i) % 50 == 0 {
                    marks.push(s.len()..s.len() + 5);
                    s.push_str("apple");
                } else {
                    s.push_str(&format!("w{}", (g * 7 + i * 13) % 997));
                }
            }
            (s, marks)
        })
        .collect();
    let fs: [(&str, fn(&str, &[Range<usize>], usize) -> Vec<Range<usize>>); 3] = [("old", old), ("new", new), ("opt", opt)];
    for round in 0..3 {
        for (name, f) in fs {
            let i0 = instructions();
            let mut k = 0;
            for _ in 0..3 {
                for (d, m) in &docs {
                    k += std::hint::black_box(f(d, m, 80)).len();
                }
            }
            println!("round {round} {name}: {} instructions ({k} breaks)", instructions() - i0);
        }
    }
}
