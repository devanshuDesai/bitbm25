use std::num::Saturating as S;
#[inline(never)]
pub fn tags_old(begin: &str, end: &str, bytes: usize, longest: usize, parts: usize) -> (u64, u64) {
    let n = |k: usize| S(k as u64);
    let count = |p: &str| n(begin.matches(p).count()) + n(end.matches(p).count());
    let tags = n(begin.len()) + n(end.len()) + count("$QUERY_PART") * (S(1) + S(6) * n(longest)) + count("$QUERY_LABEL") * (S(1) + S(2) * n(longest));
    ((S(3) * n(bytes) + S(2) * n(longest) + n(1) * S(56) + n(parts / 8) + S(64)).0, (S(100) + S(3) * tags).0)
}
#[inline(never)]
pub fn tags_new(begin: &str, end: &str, bytes: usize, longest: usize, parts: usize) -> (u64, u64) {
    let n = |k: usize| S(k as u64);
    let count = |p: &str| n(begin.matches(p).count()) + n(end.matches(p).count());
    let (fill, label) = if begin.contains('$') || end.contains('$') { (count("$QUERY_PART"), count("$QUERY_LABEL")) } else { (S(0), S(0)) };
    let tags = n(begin.len()) + n(end.len()) + fill * (S(1) + S(6) * n(longest)) + label * (S(1) + S(2) * n(longest));
    ((S(3) * n(bytes) + S(2) * n(longest) + n(1) * S(56) + n(parts / 8) + S(64)).0, (S(100) + S(3) * tags).0)
}
