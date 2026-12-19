#[inline(never)]
fn opt(document: &str, marks: &[Range<usize>], width: usize) -> Vec<Range<usize>> {
    let mut breaks: Vec<Range<usize>> = Vec::new();
    let joined = joined(document, marks);
    let chars = |r: Range<usize>| document[r].chars().count();
    // a run's last line feed, by byte: a line feed is never part of a longer UTF-8 sequence
    let feed = |r: Range<usize>| document.as_bytes()[r].iter().rposition(|&b| b == b'\n');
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
    let Some(first) = joined.first() else { return breaks };
    let mut line = 0usize;
    // the run before this unit, its last line feed, and what of it a break replaces
    let (mut gap, mut nl, mut replaced) = (0..first.start, feed(0..first.start), first.start..first.start);
    for (n, u) in joined.iter().enumerate() {
        if n % 4096 == 0 {
            std::hint::black_box(());
        }
        let w = chars(u.clone());
        // the run after this unit; the whitespace a mark holds at its start stays on this line
        // when it breaks
        let (after, after_nl, after_replaced, tail) = match joined.get(n + 1) {
            Some(v) => {
                let (r, f) = (cut(u.end..v.start), feed(u.end..v.start));
                let tail = if f.is_none() && r.start > u.end { chars(u.end..r.start) } else { 0 };
                (u.end..v.start, f, r, tail)
            }
            None => (u.end..u.end, None, u.end..u.end, 0),
        };
        match nl {
            Some(nl) => line = chars(gap.start + nl + 1..gap.end) + w,
            None => {
                let g = chars(gap.clone());
                if line > 0 && line + g + w + tail > width {
                    line = chars(replaced.end..gap.end) + w;
                    breaks.push(replaced);
                } else {
                    line += g + w;
                }
            }
        }
        (gap, nl, replaced) = (after, after_nl, after_replaced);
    }
    breaks
}
