//! fixes-fr7 M2: OpenCC converts on a pool of the calling thread alone (`analysis::cjk`), so a
//! conversion starts no thread, even where a round's input reaches OpenCC's parallel threshold
//! (5,000 bytes, opencc-jieba-rs 9dd99ec src/opencc.rs:195): rayon's global pool, which its
//! parallel path would build, is still unbuilt afterwards, so building it here succeeds. Its own
//! test binary, so no other test builds the global pool first.
#![cfg(feature = "chinese-convert")]

use bitbm25::Analyzer;

#[test]
fn conversion_starts_no_thread() {
    // 1,333 U+34C6, one piece of 3,999 bytes, 5,332 after ST: s2tw's and s2twp's second rounds
    // read past the threshold
    let long = "\u{34C6}".repeat(1333);
    for form in ["chinese_compatible convert=s2tw", "chinese_compatible convert=s2twp", "chinese_compatible convert=t2s"] {
        let a: Analyzer = form.parse().unwrap();
        let mut n = 0;
        a.for_each_token(&long, |_, _, _| n += 1);
        assert_eq!(n, 1333, "{form}");
    }
    assert!(rayon_core::ThreadPoolBuilder::new().num_threads(1).build_global().is_ok(), "a conversion built rayon's global pool");
}
