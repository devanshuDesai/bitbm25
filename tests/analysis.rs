//! Analysis conformance: Lead's terms and positions for TIN's options (fixtures/tin-analysis),
//! ParadeDB's tokens for its tokenizers and filters (fixtures/pdb-analysis), text forms, and
//! degenerate input for every tokenizer.

use std::collections::HashMap;

use bitbm25::{try_field_tokens, Analyzer, PositionGaps, TextValue};

fn fixture_lines(path: &str) -> Vec<serde_json::Value> {
    let path = format!("{}/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// Our text form for a Lead option set of `matrix.jsonl`.
fn lead_form(o: &serde_json::Value) -> String {
    let tok = match o["tokenizer"].as_str().unwrap() {
        "unicode" => "standard",
        t => t,
    };
    let mut form = format!("{tok} case=fold accents=fold");
    if let Some(stem) = o["stemmer"].as_str() {
        let name = match stem {
            "en" => "english",
            "fr" => "french",
            s => panic!("no name for stemmer {s}"),
        };
        form += &format!(" stem={name}");
    }
    form += &format!(" maxtoken={}", o["max_token_bytes"]);
    match o["long_tokens"].as_str().unwrap() {
        "split" => {}
        long => form += &format!(" long={long}"),
    }
    match o["graphemes"].as_str().unwrap() {
        "emoji" => {}
        _ if tok == "whitespace" => {}
        g => form += &format!(" graphemes={g}"),
    }
    form
}

fn gaps(o: &serde_json::Value) -> PositionGaps {
    match o["gaps"].as_str().unwrap() {
        "preserve" => PositionGaps::Preserve,
        _ => PositionGaps::Collapse,
    }
}

#[test]
fn lead_matrix() {
    let mut wrong = Vec::new();
    let mut sets = HashMap::new();
    for o in fixture_lines("tin-analysis/matrix.jsonl") {
        let form = lead_form(&o);
        let text = o["text"].as_str().unwrap();
        *sets.entry((form.clone(), o["gaps"].to_string())).or_insert(0) += 1;
        let a: Analyzer = match form.parse() {
            Ok(a) => a,
            Err(e) => {
                wrong.push(format!("{form}: {e}"));
                continue;
            }
        };
        let want: Vec<&str> = o["terms"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
        let mut placed = Vec::new();
        try_field_tokens(&a, gaps(&o), TextValue::One(text), |t, p| placed.push((t.to_string(), p))).unwrap();
        let got: Vec<&str> = placed.iter().map(|t| t.0.as_str()).collect();
        if got != want {
            wrong.push(format!("{form} {:?}: {text:?}: got {got:?}, Lead {want:?}", o["gaps"]));
            continue;
        }
        for (term, first) in o["first"].as_object().unwrap() {
            let Some(first) = first.as_u64() else { continue };
            let ours = placed.iter().find(|t| t.0 == *term).map(|t| t.1 as u64);
            if ours != Some(first) {
                wrong.push(format!("{form} {:?}: {text:?}: {term:?} first at {ours:?}, Lead {first}", o["gaps"]));
            }
        }
    }
    assert_eq!(sets.len(), 76, "the matrix covers every option set");
    assert!(wrong.is_empty(), "{} fixture lines differ from Lead, first 30:\n{}", wrong.len(), wrong[..wrong.len().min(30)].join("\n"));
}

fn an(form: &str) -> Analyzer {
    form.parse().unwrap_or_else(|e| panic!("{form}: {e}"))
}

/// (term, range, increment) of each token.
fn tokens(form: &str, text: &str) -> Vec<(String, std::ops::Range<usize>, u32)> {
    let mut out = Vec::new();
    an(form).for_each_token(text, |t, r, inc| out.push((t.to_string(), r, inc)));
    out
}

fn tok(t: &str, r: std::ops::Range<usize>, inc: u32) -> (String, std::ops::Range<usize>, u32) {
    (t.to_string(), r, inc)
}

#[test]
fn case_fold_is_per_character() {
    assert_eq!(an("standard").terms("ΟΔΟΣ σΣ"), ["οδοσ", "σσ"]);
    assert_eq!(an("whitespace case=fold").terms("ΟΔΟΣ"), ["οδοσ"]);
}

#[test]
fn nfc_before_stemming_only() {
    let fr = an("standard stem=french");
    assert_eq!(fr.terms("été"), fr.terms("e\u{301}te\u{301}"));
    assert_eq!(an("standard accents=preserve").terms("e\u{301}te\u{301}"), ["e\u{301}te\u{301}"]);
}

#[test]
fn long_tokens_policies() {
    assert_eq!(tokens("standard maxtoken=4", "abcdefghij x"), [tok("abcd", 0..10, 1), tok("efgh", 10..10, 1), tok("ij", 10..10, 1), tok("x", 11..12, 1)]);
    let c = "e\u{301}\u{302}\u{303}"; // one 7-byte cluster, folds to `e`; keep it with accents
    assert_eq!(an("standard accents=preserve maxtoken=4").terms(c), ["e\u{301}", "\u{302}\u{303}"]);
    assert_eq!(tokens("standard maxtoken=4 long=truncate", "abcdefghij x"), [tok("abcd", 0..10, 1), tok("x", 11..12, 1)]);
    let family = "👩\u{200d}👩\u{200d}👧\u{200d}👦";
    assert_eq!(tokens("standard maxtoken=4 long=truncate", &format!("{family} x")), [tok("x", family.len() + 1..family.len() + 2, 2)]);
    assert_eq!(tokens("standard maxtoken=4 long=discard", "abcdefghij x"), [tok("x", 11..12, 2)]);
}

#[test]
fn graphemes_policies() {
    let text = "a © ℃ ™ ← ✓ … ¿ \u{200b} $ 🍕 b";
    assert_eq!(an("standard").terms(text), ["a", "©", "™", "🍕", "b"]);
    assert_eq!(an("standard graphemes=retain").terms(text), ["a", "©", "℃", "™", "←", "✓", "$", "🍕", "b"]);
    assert_eq!(an("standard graphemes=discard").terms(text), ["a", "b"]);
    assert!("whitespace graphemes=retain".parse::<Analyzer>().is_err());
}

#[test]
fn combining_mark_words() {
    // U+0363 is Alphabetic, so ` \u{363}\u{364}` is a word: its space is trimmed under every policy
    for g in ["", " graphemes=retain", " graphemes=discard"] {
        assert_eq!(tokens(&format!("standard{g}"), "x \u{363}\u{364} y"), [tok("x", 0..1, 1), tok("y", 7..8, 2)], "{g}");
        assert_eq!(tokens(&format!("standard accents=preserve{g}"), "x \u{363}\u{364} y"), [tok("x", 0..1, 1), tok("\u{363}\u{364}", 2..6, 1), tok("y", 7..8, 1)], "{g}");
    }
}

fn refusal(form: &str) -> (String, Vec<(&'static str, String)>) {
    let e = form.parse::<Analyzer>().expect_err(form);
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{form}");
    match bitbm25::diagnostic(&e) {
        Some(bitbm25::Diagnostic::Refused { id, values, .. }) => (id.to_string(), values.clone()),
        d => panic!("{form}: {d:?}"),
    }
}

#[test]
fn stopwords_before_stemming() {
    // `this` stems to `thi`, which no list holds: stopwords are matched before stemming
    assert_eq!(an("standard stem=english stop=english").terms("this is running"), ["run"]);
    assert_eq!(an("standard stop=english,french").terms("the les chat cat"), ["chat", "cat"]);
    assert_eq!(an("whitespace stop=english").terms("the cat"), ["cat"]);
    assert_eq!(an("whitespace case=fold stop=english").terms("The cat"), ["cat"]);
    // the comparison is on the NFC, case-folded form: `été` is a French stopword, decomposed too
    assert_eq!(an("standard stop=french").terms("ÉTÉ e\u{301}te\u{301} chat"), ["chat"]);
    // with case=preserve the match is exact-case
    assert_eq!(an("standard case=preserve stop=english").terms("The the"), ["The"]);
    // a dropped stopword leaves a gap
    assert_eq!(tokens("standard stop=english", "the cat"), [tok("cat", 4..7, 2)]);
}

#[test]
fn stoplist_canonical() {
    let a = an("standard stoplist=Zebra%2C%20apple%20%20%C3%89T%C3%89%20zebra");
    assert_eq!(a.to_string(), "standard case=fold accents=fold stoplist=apple%20zebra%20%C3%A9t%C3%A9 maxtoken=256"); // sorted bytewise
    assert_eq!(a.terms("Apple pie été ZEBRA"), ["pie"]);
    let b = an("standard stop=english stoplist=pie");
    assert_eq!(b.terms("the apple pie"), ["apple"]);
    let p = an("standard case=preserve stoplist=Pie");
    assert_eq!(p.terms("pie Pie"), ["pie"]);
    assert_eq!(an("whitespace stoplist=a%3Db").terms("a=b c"), ["c"]);
}

#[test]
fn czech_and_polish() {
    use tantivy_stemmers::algorithms::{czech_dolamic_aggressive as cs, polish_yarovoy as pl};
    for w in ["hrady", "městech", "ženami"] {
        assert_eq!(an("standard accents=preserve stem=czech").terms(w), [cs(w).into_owned()], "{w}");
    }
    for w in ["książkami", "miastach", "kobietami"] {
        assert_eq!(an("standard accents=preserve stem=polish").terms(w), [pl(w).into_owned()], "{w}");
    }
    assert_eq!(an("standard stop=czech").terms("a pes"), ["pes"]);
    assert_eq!(an("standard stop=polish").terms("i kot"), ["kot"]);
}

/// rust-stemmers 1.2.0's Greek stemmer panicked on "ισα" followed by one of step s3's suffixes
/// (it wrote to a slice the step had just deleted), so a text holding such a word could be
/// neither indexed nor searched under `stem=greek` (B2). Each stems, and a search for it finds
/// the text: index and search stem it alike.
#[test]
fn greek_stems_every_word() {
    let a = an("standard stem=greek");
    for w in ["ισαισα", "ισαισες", "ισαισε", "ισαισαμε", "ισαισατε", "ισαισαν", "ισαισανε"] {
        let text = format!("το {w} εδώ");
        let indexed = std::panic::catch_unwind(|| a.terms(&text)).unwrap_or_else(|_| panic!("{w}: the stemmer panicked"));
        let searched = a.terms(w);
        assert_eq!(searched.len(), 1, "{w}: {searched:?}");
        assert!(indexed.contains(&searched[0]), "{w}: {indexed:?} lacks {searched:?}");
    }
}

#[test]
fn ascii_folding() {
    assert_eq!(an("standard accents=ascii").terms("Straße ﬁn ① café"), ["strasse", "fin", "1", "cafe"]);
    assert_eq!(an("standard case=preserve accents=ascii").terms("Ａ"), ["A"]);
    assert_eq!(an("standard").terms("Straße ﬁn"), ["straße", "ﬁn"]);
}

#[test]
fn drop_filters() {
    assert_eq!(an("standard accents=preserve alnum_only=on").terms("café cafe x1"), ["cafe", "x1"]);
    assert_eq!(an("standard alnum_only=on").terms("café"), ["cafe"]);
    assert_eq!(tokens("standard mintoken=3", "ab abc"), [tok("abc", 3..6, 2)]);
    assert_eq!(an("whitespace trim=on").terms("x"), ["x"]);
}

/// Each value of each key, to cross.
const KEY_VALUES: &[&[&str]] = &[
    &["", " case=fold", " case=preserve"],
    &["", " accents=fold", " accents=preserve", " accents=ascii"],
    &["", " stem=english", " stem=czech"],
    &["", " stop=french", " stop=german,english,german", " stop=hinglish"],
    &["", " stoplist=b%20a", " stoplist=x%3Dy%25%20%C3%A9"],
    &["", " mintoken=3", " mintoken=0"],
    &["", " maxtoken=4", " maxtoken=2692", " maxtoken=none"],
    &["", " long=truncate", " long=split"],
    &["", " graphemes=retain"],
    &["", " alnum_only=on", " trim=on alnum_only=off"],
];

#[test]
fn text_forms_round_trip_every_option() {
    let mut forms = vec![String::new()];
    for values in KEY_VALUES {
        forms = forms.iter().flat_map(|f| values.iter().map(move |v| format!("{f}{v}"))).collect();
    }
    let mut ok = 0;
    for tok in ["standard", "whitespace"] {
        for keys in &forms {
            let form = format!("{tok}{keys}");
            match form.parse::<Analyzer>() {
                Ok(a) => {
                    let canonical = a.to_string();
                    let again: Analyzer = canonical.parse().unwrap_or_else(|e| panic!("{form} -> {canonical}: {e}"));
                    assert_eq!(again, a, "{form}");
                    assert_eq!(again.to_string(), canonical, "{form}");
                    ok += 1;
                }
                Err(_) => {
                    let (id, _) = refusal(&form);
                    assert_eq!(id, "analyzer-config-invalid");
                    // the only refusals in this cross: a stemmer without case folding, graphemes off standard
                    let preserve = keys.contains("case=preserve") || tok == "whitespace" && !keys.contains("case=fold");
                    assert!(preserve && keys.contains("stem=") || tok != "standard" && keys.contains("graphemes"), "{form}");
                }
            }
        }
    }
    assert!(ok > 10_000, "{ok}");
    assert_eq!(Analyzer::default().to_string(), "standard case=fold accents=fold maxtoken=256");
    assert_eq!(an("standard stop=german,english,german").to_string(), "standard case=fold accents=fold stop=english,german maxtoken=256");
    for (bad, key) in [
        ("standard color=red", "color"),
        ("standard case=fold case=fold", "case"),
        ("standard case=preserve stem=english", "stem"),
        ("standard stem=albanian", "stem"),
        ("standard stop=klingon", "stop"),
        ("standard stoplist=%zz", "stoplist"),
        ("standard stoplist=%ff", "stoplist"),
        ("standard stoplist=%2C", "stoplist"),
        ("standard mintoken=2693", "mintoken"),
        ("standard maxtoken=3", "maxtoken"),
        ("standard trim=yes", "trim"),
        ("fancy", "tokenizer"),
    ] {
        let (id, values) = refusal(bad);
        assert_eq!(id, "analyzer-config-invalid", "{bad}");
        assert_eq!(values.first().map(|v| (v.0, v.1.as_str())), Some(("option", key)), "{bad}");
    }
    let big = format!("standard stoplist={}", "a".repeat(65 << 10));
    assert_eq!(refusal(&big).0, "analyzer-config-invalid");
    // what parses writes a form that parses back: the cap is on the canonical form
    let words: Vec<String> = (0..10_000).map(|i| format!("w{i:04}")).collect();
    let commas = format!("standard stoplist={}", words.join(","));
    match commas.parse::<Analyzer>() {
        Ok(a) => assert_eq!(a.to_string().parse::<Analyzer>().unwrap(), a),
        Err(_) => assert_eq!(refusal(&commas).1[0].1, "stoplist"),
    }
    assert_eq!(refusal("standard convert=t2s").0, "analyzer-config-invalid");
    // 10,001 short distinct words, under the byte cap: the word cap refuses them
    let words: Vec<String> = (0..10_001).map(|i| format!("{i:x}")).collect();
    let many = format!("standard stoplist={}", words.join(","));
    assert!(many.len() < 64 << 10);
    let (id, values) = refusal(&many);
    assert_eq!((id.as_str(), values[0].1.as_str()), ("analyzer-config-invalid", "stoplist"));
    assert!(format!("{}", many.parse::<Analyzer>().unwrap_err()).contains("10000 words"));
    // a crafted form with very many keys is refused at once, not parsed quadratically
    let keys = format!("standard {}", (0..100_000).map(|i| format!("k{i}=x")).collect::<Vec<_>>().join(" "));
    let t = std::time::Instant::now();
    assert_eq!(refusal(&keys).0, "analyzer-config-invalid");
    assert!(t.elapsed() < std::time::Duration::from_millis(100));
}

#[test]
fn simple_runs() {
    assert_eq!(an("simple").terms("wi-fi l'amour 3.14 Café"), ["wi", "fi", "l", "amour", "3", "14", "cafe"]);
}

#[test]
fn literal_whole_value() {
    let lit = "literal case=preserve accents=preserve maxtoken=2692";
    assert_eq!(tokens(lit, "New York"), [tok("New York", 0..8, 1)]);
    assert_eq!(tokens("literal trim=on", "  x  "), [tok("x", 2..3, 1)]);
    assert!(an("literal trim=on").terms("   ").is_empty());
    // an element that emits nothing adds nothing: the next sits at the ordinary preserve gap
    let mut placed = Vec::new();
    try_field_tokens(&an("literal trim=on"), PositionGaps::Preserve, TextValue::Many(&["a", "   ", "b"]), |t, p| placed.push((t.to_string(), p))).unwrap();
    assert_eq!(placed, [("a".to_string(), 0), ("b".to_string(), 100)]);
}

#[test]
fn regex_matches() {
    assert_eq!(an("regex regex=%5Cw%2B").terms("a-bc d"), ["a", "bc", "d"]);
    // empty matches are skipped and the scan resumes one character later
    assert_eq!(tokens("regex regex=a%2A", "baab"), [tok("aa", 1..3, 1)]);
    assert_eq!(an("regex regex=%7Ca").terms("aaa"), Vec::<String>::new());
    // a pattern that backtracks catastrophically elsewhere runs in linear time here
    let text = format!("{}!", "a".repeat(10_000));
    let t = std::time::Instant::now();
    assert_eq!(an("regex regex=%28a%2B%29%2B%24").terms(&text).len(), 0);
    assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
    // a pattern whose every search would scan to the end of the text: windowed, so linear
    let text = "A".repeat(1 << 20);
    let t = std::time::Instant::now();
    assert_eq!(an("regex regex=.%2A%5B%5EA-Z%5D%7C%5BA-Z%5D case=preserve").terms(&text).len(), 1 << 20);
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
    // a match longer than a window is cut at the window's end; others are found whole, also
    // across window edges
    let long = format!("{} {} {}", "a".repeat(1500), "b".repeat(500), "c".repeat(300));
    assert_eq!(an("regex regex=%5Cw%2B maxtoken=none").terms(&long).iter().map(String::len).collect::<Vec<_>>(), [1024, 476, 500, 300]);
    let spaced = format!("{}{}", " ".repeat(1000), "x".repeat(400));
    assert_eq!(an("regex regex=x%2B maxtoken=none").terms(&spaced).iter().map(String::len).collect::<Vec<_>>(), [400]);
    // ParadeDB's documented kind of pattern compiles under the limits
    an("regex regex=%5B%5Cw-%5D%7B2%2C10%7D");
    let long = format!("regex regex={}", "a".repeat(4097));
    let huge = "regex regex=%28%5Cw%7B100%7D%29%7B100%7D"; // (\w{100}){100}
    for (bad, key) in [(long.as_str(), "regex"), (huge, "regex"), ("regex regex=%28", "regex"), ("regex", "regex"), ("standard regex=x", "regex")] {
        let (id, values) = refusal(bad);
        assert_eq!((id.as_str(), values[0].1.as_str()), ("analyzer-config-invalid", key), "{bad}");
    }
}

#[test]
fn source_code_words() {
    assert_eq!(an("source_code").terms("PigCaféFactory2"), ["pig", "cafe", "factory", "2"]);
    assert_eq!(an("source_code").terms("HTTPServer snake_case_x aB"), ["http", "server", "snake", "case", "x", "a", "b"]);
    assert_eq!(tokens("source_code case=preserve", "getX2y"), [tok("get", 0..3, 1), tok("X", 3..4, 1), tok("2", 4..5, 1), tok("y", 5..6, 1)]);
}

#[test]
fn chinese_compatible_chars() {
    assert_eq!(an("chinese_compatible").terms("中文abc 𠀀x, 東京!"), ["中", "文", "abc", "𠀀", "x", "東", "京"]);
}

/// Every tokenizer this build has, as a bare text form.
fn every_tokenizer() -> Vec<&'static str> {
    let mut all = vec!["standard", "whitespace", "simple", "literal", "regex regex=%5Cw%2B", "source_code", "chinese_compatible", "ngram ngram=1,3", "edge_ngram ngram=2,4"];
    all.extend(cfg!(feature = "icu").then_some("icu"));
    all.extend(if cfg!(feature = "jieba") { vec!["jieba", "jieba search_mode=off"] } else { vec![] });
    all.extend(cfg!(feature = "chinese-convert").then_some("chinese_compatible convert=t2s"));
    all.extend(if cfg!(all(feature = "jieba", feature = "chinese-convert")) { vec!["jieba convert=s2twp"] } else { vec![] });
    all.extend(cfg!(feature = "lindera-zh").then_some("lindera_zh"));
    all.extend(if cfg!(feature = "lindera-ja") { vec!["lindera_ja", "lindera_ja nfkc=on reading_form=on"] } else { vec![] });
    all.extend(cfg!(feature = "lindera-ko").then_some("lindera_ko"));
    all
}

#[test]
fn every_filter_on_every_tokenizer() {
    for tok in every_tokenizer() {
        for keys in ["stem=english", "stop=english", "stoplist=x", "mintoken=2", "alnum_only=on", "trim=on", "long=truncate", "case=preserve", "accents=ascii"] {
            let form = format!("{tok} case=fold {keys}").replace("case=fold case=preserve", "case=preserve");
            // n-gram tokenizers refuse the token-dropping filters and the long-token policy, and
            // ngram the stemmer
            let refused = tok.contains("ngram") && ["stop=", "stoplist=", "mintoken=", "alnum_only=", "trim=", "long="].iter().any(|k| keys.starts_with(k))
                || tok.starts_with("ngram") && keys.starts_with("stem=");
            assert_eq!(form.parse::<Analyzer>().is_err(), refused, "{form}");
        }
        let graphemes = format!("{tok} graphemes=retain");
        assert_eq!(graphemes.parse::<Analyzer>().is_ok(), tok == "standard", "{graphemes}");
    }
}

#[test]
fn every_tokenizer_survives_degenerate_text() {
    let big = "x".repeat(1 << 20);
    let texts = ["", " ", "\u{301}\u{301}", " \u{363}", "\u{200d}", "\u{fe0f}", "\0", "a\0b", big.as_str(), "mixed 東京 العربية ελληνικά 🇯🇵 e\u{301}"];
    for tok in every_tokenizer() {
        for extra in ["", " stop=english trim=on mintoken=2", " graphemes=retain long=truncate maxtoken=4"] {
            let Ok(a) = format!("{tok}{extra}").parse::<Analyzer>() else { continue };
            // these tokenizers' ranges ascend without overlapping; n-grams, Jieba's search mode
            // and rewritten text (convert=, nfkc=on) may overlap
            let ascending = ["standard", "whitespace", "simple", "literal", "regex", "source_code", "chinese_compatible"].contains(&tok.split(' ').next().unwrap())
                && !tok.contains("convert=");
            for text in texts {
                let (mut first, mut end) = (true, 0);
                a.for_each_token(text, |t, r, inc| {
                    assert!(!ascending || r.is_empty() || r.start >= end, "{tok}{extra}: {r:?} overlaps in {:?}", &text[..text.len().min(40)]);
                    end = end.max(r.end);
                    assert!(r.start <= r.end && r.end <= text.len() && text.is_char_boundary(r.start) && text.is_char_boundary(r.end), "{tok}{extra}: {r:?}");
                    assert!(!t.is_empty());
                    assert!(!first || inc >= 1, "{tok}{extra}: first increment {inc}");
                    first = false;
                });
            }
        }
    }
}

/// The spec's list of deliberate differences from ParadeDB ("ParadeDB fixtures").
const PDB_DIFFERENCES: &[&str] = &[
    "literal-over-2692",
    "combining-mark-trim",
    "stopword-place",
    "length-after-normalization",
    "default-accent-folding",
    "max-token-cap",
    "ngram-positions",
    "ngram-folding",
    "jieba-positions",
    "empty-regex-match",
    "refused-ngram-filter",
    "stemmer-version",
    "unicode-whitespace",
    "remove-long-below-4",
    // Builder rulings beyond the spec's list (reported with the piece):
    // ParadeDB emits empty tokens (an empty literal value; a Czech stem of `i`); we never emit an
    // empty term, which no query could name.
    "empty-token",
    // Which graphemes are emoji follows Lead's fixtures (spec, "TIN's options"), and Lead's emoji
    // data is older than ParadeDB's (`⭐\u{fe0f}`).
    "emoji-set",
];

#[test]
fn pdb_cases() {
    let dir = format!("{}/fixtures/pdb-analysis", env!("CARGO_MANIFEST_DIR"));
    let tsv = |name: &str| -> Vec<Vec<String>> {
        std::fs::read_to_string(format!("{dir}/{name}")).unwrap().lines().skip(1).map(|l| l.split('\t').map(String::from).collect()).collect()
    };
    let mut listed: HashMap<(String, usize), String> = HashMap::new();
    for row in tsv("differences.tsv") {
        assert!(PDB_DIFFERENCES.contains(&row[2].as_str()), "differences.tsv: {:?} is not one of the spec's differences", row[2]);
        listed.insert((row[0].clone(), row[1].parse().unwrap()), row[2].clone());
    }
    let (mut wrong, mut ran, mut skipped) = (Vec::new(), 0, Vec::new());
    for case in tsv("cases.tsv") {
        let (name, form) = (&case[0], &case[2]);
        let a: Analyzer = match form.parse() {
            Ok(a) => a,
            Err(e) => match bitbm25::diagnostic(&e) {
                Some(bitbm25::Diagnostic::Refused { id: "analyzer-not-built", .. }) => {
                    skipped.push(format!("{name} (feature {})", case[3]));
                    continue;
                }
                _ => panic!("{name}: our form {form:?}: {e}"),
            },
        };
        ran += 1;
        for (n, o) in fixture_lines(&format!("pdb-analysis/{name}.jsonl")).iter().enumerate() {
            let line = n + 1;
            let text = o["text"].as_str().unwrap();
            let theirs: Vec<&str> = o["tokens"].as_array().unwrap().iter().map(|t| t.as_str().unwrap()).collect();
            let ours = a.terms(text);
            let differs = ours != theirs;
            match (differs, listed.get(&(name.clone(), line))) {
                (true, None) => wrong.push(format!("{name}:{line} {text:?}\n  ours   {ours:?}\n  theirs {theirs:?}")),
                (false, Some(d)) => wrong.push(format!("{name}:{line}: listed as {d} but no longer differs")),
                _ => {}
            }
        }
    }
    eprintln!("pdb_cases: {ran} cases ran; skipped for features this build lacks: {skipped:?}");
    assert!(wrong.is_empty(), "{} unexplained differences from ParadeDB, first 40:\n{}", wrong.len(), wrong[..wrong.len().min(40)].join("\n"));
}

#[test]
fn ngram_positions() {
    assert_eq!(tokens("ngram ngram=2,3", "Abc"), [tok("ab", 0..2, 1), tok("abc", 0..3, 0), tok("bc", 1..3, 1)]);
    for gaps in [PositionGaps::Collapse, PositionGaps::Preserve] {
        let mut placed = Vec::new();
        try_field_tokens(&an("ngram ngram=2,3"), gaps, TextValue::One("Abc"), |t, p| placed.push((t.to_string(), p))).unwrap();
        assert_eq!(placed, [("ab".to_string(), 0), ("abc".to_string(), 0), ("bc".to_string(), 1)]);
    }
    assert_eq!(an("ngram ngram=2,3 prefix_only=on").terms("Abcd"), ["ab", "abc"]);
    // İ lowercases to i + U+0307, whose dot folds away: one character, the source's two bytes
    assert_eq!(tokens("ngram ngram=1,1", "İx"), [tok("i", 0..2, 1), tok("x", 2..3, 1)]);
    // grams are never cut by the long-token policy
    assert_eq!(an("ngram ngram=5,5 maxtoken=4").terms("abcde"), ["abcde"]);
}

#[test]
fn edge_ngram_prefixes() {
    let a = "edge_ngram ngram=2,4";
    assert_eq!(
        tokens(a, "Hello wörld x"),
        [tok("he", 0..2, 1), tok("hel", 0..3, 0), tok("hell", 0..4, 0), tok("wo", 6..9, 1), tok("wor", 6..10, 0), tok("worl", 6..11, 0)]
    );
    // marks are alphabetic and fold away: emptied prefixes are not emitted and are not drops
    assert_eq!(tokens(a, "\u{363}\u{364}xy z"), [tok("x", 0..5, 1), tok("xy", 0..6, 0)]);
    assert_eq!(an("edge_ngram ngram=2,4 token_chars=letter,digit,symbol").terms("c++"), ["c+", "c++"]);
    assert!(an("edge_ngram ngram=2,4 token_chars=letter,digit,punctuation").terms("c++").is_empty());
    assert_eq!(an("edge_ngram ngram=2,10 stem=english").terms("running"), ["ru", "run", "runn", "runni", "runnin", "run"]);
}

#[test]
fn ngram_refusals() {
    for bad in [
        "ngram ngram=2,3 stop=english",
        "edge_ngram ngram=2,3 stoplist=x",
        "ngram ngram=2,3 mintoken=2",
        "edge_ngram ngram=2,3 alnum_only=on",
        "ngram ngram=2,3 trim=on",
        "ngram ngram=2,3 stem=english",
        "ngram ngram=0,3",
        "ngram ngram=4,3",
        "ngram ngram=1,256",
        "ngram",
        "edge_ngram ngram=2,3 prefix_only=on",
        "ngram ngram=2,3 token_chars=letter",
        "edge_ngram ngram=2,3 token_chars=",
    ] {
        assert_eq!(refusal(bad).0, "analyzer-config-invalid", "{bad}");
    }
    assert!(an("edge_ngram ngram=2,3 stem=english").stacks());
    assert!(!an("standard").stacks());
}

#[test]
fn tokenizers_not_built_say_which_feature() {
    let want = [("icu", "icu"), ("jieba", "jieba"), ("lindera_zh", "lindera-zh"), ("lindera_ja", "lindera-ja"), ("lindera_ko", "lindera-ko"), ("chinese_compatible convert=t2s", "chinese-convert")];
    for (form, feature) in want {
        let built = match feature {
            "icu" => cfg!(feature = "icu"),
            "jieba" => cfg!(feature = "jieba"),
            "lindera-zh" => cfg!(feature = "lindera-zh"),
            "lindera-ja" => cfg!(feature = "lindera-ja"),
            "lindera-ko" => cfg!(feature = "lindera-ko"),
            _ => cfg!(feature = "chinese-convert"),
        };
        if built {
            assert!(form.parse::<Analyzer>().is_ok(), "{form}");
            continue;
        }
        let (id, values) = refusal(form);
        assert_eq!(id, "analyzer-not-built", "{form}");
        assert_eq!(values[1], ("feature", feature.to_string()), "{form}");
    }
}

#[cfg(feature = "icu")]
#[test]
fn icu_words() {
    // dictionary segmentation; segments without a letter or digit are not tokens
    assert_eq!(an("icu accents=preserve").terms("ภาษาไทย, hello!"), ["ภาษา", "ไทย", "hello"]);
}

#[cfg(feature = "jieba")]
#[test]
fn jieba_modes() {
    let t = "南京市长江大桥";
    assert_eq!(an("jieba search_mode=off").terms(t), ["南京市", "长江大桥"]);
    let got: Vec<(String, u32)> = tokens("jieba", t).into_iter().map(|(t, _, inc)| (t, inc)).collect();
    let want = [("南京", 1), ("京市", 0), ("南京市", 0), ("长江", 1), ("大桥", 0), ("长江大桥", 0)];
    assert_eq!(got, want.map(|(t, i)| (t.to_string(), i)));
    // a group whose every token is dropped is one dropped position
    let dropped = "jieba stoplist=%E5%8D%97%E4%BA%AC%2C%E4%BA%AC%E5%B8%82%2C%E5%8D%97%E4%BA%AC%E5%B8%82"; // 南京,京市,南京市
    assert_eq!(tokens(dropped, t)[0].2, 2);
    assert!(an("jieba").stacks() && !an("jieba search_mode=off").stacks());
}

#[cfg(feature = "jieba")]
#[test]
fn jieba_highlight() {
    // a word and its sub-words overlap: one highlighted range
    let a = an("jieba");
    let q = bitbm25::Query::parse(&a, "长江").unwrap();
    let text = "南京市长江大桥";
    assert_eq!(bitbm25::highlight(&a, &q, text), [9..15]);
}

#[cfg(feature = "chinese-convert")]
#[test]
fn convert_ranges() {
    // 漢字 converts to 汉字 as one phrase: each character's range is the phrase's source bytes
    assert_eq!(tokens("chinese_compatible convert=t2s", "漢字 x"), [tok("汉", 0..6, 1), tok("字", 0..6, 1), tok("x", 7..8, 1)]);
    assert_eq!(an("chinese_compatible convert=t2s").to_string(), "chinese_compatible convert=t2s case=fold accents=fold maxtoken=256");
    // overlapping ranges at increment 1: highlights merge them, snippets don't panic
    let a = an("chinese_compatible convert=t2s");
    let q = bitbm25::Query::parse(&a, "漢字").unwrap();
    assert_eq!(bitbm25::highlight(&a, &q, "漢字 x"), [0..6]);
    for max in 0..10 {
        bitbm25::snippet(&a, &q, "x 漢字 y", max, "[", "]");
    }
}

#[cfg(feature = "lindera-ja")]
#[test]
fn lindera_ja() {
    assert_eq!(an("lindera_ja accents=preserve").terms("東京都に住む"), ["東京", "都", "に", "住む"]);
    assert_eq!(an("lindera_ja accents=preserve keep_whitespace=on").terms("東京 都").len(), 3);
    assert_eq!(an("lindera_ja accents=preserve reading_form=on").terms("東京"), ["トウキョウ"]);
    // NFKC through a source map: halfwidth katakana become fullwidth, ranges stay the source's
    let got = tokens("lindera_ja nfkc=on accents=preserve", "ｶﾀｶﾅ");
    assert_eq!(got.iter().map(|t| t.0.as_str()).collect::<String>(), "カタカナ");
    assert!(got.iter().all(|t| t.1.end <= "ｶﾀｶﾅ".len()));
}

#[cfg(feature = "lindera-ko")]
#[test]
fn lindera_ko() {
    assert!(!an("lindera_ko").terms("한국어 형태소 분석기").is_empty());
}

/// CC-CEDICT (CC BY-SA 4.0) comes only with `lindera-zh`: a build with the other Lindera
/// dictionaries has no Chinese Lindera analyzer, not even its dictionary's URI (which
/// `packaging/no-cc-cedict.sh` looks for), and refuses `lindera_zh` naming the feature
/// (`tokenizers_not_built_say_which_feature`).
#[cfg(any(feature = "lindera-zh", feature = "lindera-ja", feature = "lindera-ko"))]
#[test]
fn cc_cedict_only_with_its_feature() {
    // the URI reversed at run time, so this test's own text doesn't hold it
    let uri: Vec<u8> = std::hint::black_box("tcidec-cc//:deddebme").bytes().rev().collect();
    let exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(exe.windows(uri.len()).any(|w| w == uri), cfg!(feature = "lindera-zh"));
}

#[cfg(feature = "lindera-zh")]
#[test]
fn lindera_zh() {
    assert!(!an("lindera_zh").terms("我来到北京清华大学").is_empty());
    let (id, values) = refusal("lindera_zh reading_form=on");
    assert_eq!((id.as_str(), values[0].1.as_str()), ("analyzer-config-invalid", "reading_form"));
}

mod synonyms {
    use super::*;
    use bitbm25::{check_synonym_rule, expand_synonyms, SynonymMode};

    fn ex(form: &str, words: &str, rules: &[&str]) -> String {
        let rules: Vec<Option<&str>> = rules.iter().map(|r| Some(*r)).collect();
        expand_synonyms(&an(form), true, words, &rules, SynonymMode::All, 32, &|| false).unwrap_or_else(|e| panic!("{words:?}: {e}"))
    }

    fn err(form: &str, positions: bool, words: &str, rules: &[&str], max: usize) -> (String, Vec<(&'static str, String)>) {
        let rules: Vec<Option<&str>> = rules.iter().map(|r| Some(*r)).collect();
        let e = expand_synonyms(&an(form), positions, words, &rules, SynonymMode::All, max, &|| false).expect_err(words);
        match bitbm25::diagnostic(&e) {
            Some(bitbm25::Diagnostic::Refused { id, values, .. }) => (id.to_string(), values.clone()),
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn spec_example() {
        // sorted by analyzed form, bytewise
        assert_eq!(ex("standard", "sofa bed", &["sofa, couch, settee chair"]), r#"["couch" "settee chair" "sofa"] "bed""#);
        // the typed alternative is the words as typed
        assert_eq!(ex("standard", "Sofa bed", &["sofa, couch"]), r#"["couch" "Sofa"] "bed""#);
        assert_eq!(expand_synonyms(&an("standard"), true, "sofa bed", &[Some("sofa, couch")], SynonymMode::Any, 32, &|| false).unwrap(), r#"[["couch" "sofa"] "bed"]"#);
    }

    #[test]
    fn no_run_is_empty_in_both_modes() {
        // `[]` would be TINQL's "empty [ ]" error: words with no run give the empty query
        for words in ["", "the a", "  "] {
            for mode in [SynonymMode::All, SynonymMode::Any] {
                assert_eq!(expand_synonyms(&an("standard stop=english"), true, words, &[Some("sofa, couch")], mode, 32, &|| false).unwrap(), "", "{words:?} {mode:?}");
            }
        }
    }

    #[test]
    fn longest_match_and_union() {
        let rules = ["new york, ny", "new york => big apple", "new, fresh"];
        // the two-word rules win over `new`, and both contribute
        assert_eq!(ex("standard", "new york city", &rules), r#"["big apple" "new york" "ny"] "city""#);
        // a no-op longest match falls back to the next shorter one
        assert_eq!(ex("standard", "new york", &["new york => new york", "new, fresh"]), r#"["fresh" "new"] "york""#);
    }

    #[test]
    fn directed_rules_and_no_chaining() {
        // the typed words are dropped unless the rule lists them
        assert_eq!(ex("standard", "tv", &["tv => television"]), r#"["television"]"#);
        assert_eq!(ex("standard", "tv", &["tv => tv, television"]), r#"["television" "tv"]"#);
        // rules don't chain: television's own rule isn't applied to the output
        assert_eq!(ex("standard", "tv", &["tv => television", "television => telly"]), r#"["television"]"#);
    }

    #[test]
    fn rule_syntax() {
        assert_eq!(ex("whitespace", "a,b", &[r"a\,b, c"]), r#"["a,b" "c"]"#);
        assert_eq!(ex("standard", "cat", &["# a comment", "", "  ", "cat, feline\n# another"]), r#"["cat" "feline"]"#);
        assert_eq!(ex("whitespace", "x_y", &["x_y, [z]"]), r#"["[z]" "x\_y"]"#.replace("[z]", r"\[z\]"));
        for bad in ["=>", "a =>", "=> b", ", ,", "a, , b", r"a\", "a => b => c"] {
            assert!(check_synonym_rule(bad).is_err(), "{bad}");
            let (id, values) = err("standard", true, "a", &["x, y", bad], 32);
            assert_eq!((id.as_str(), values[0].clone()), ("synonym-rule-invalid", ("rule", "2".to_string())), "{bad}");
            assert_eq!(values[1].0, "offset");
        }
        check_synonym_rule("a, b => c").unwrap();
        let wide = (0..257).map(|i| format!("w{i}")).collect::<Vec<_>>().join(", ");
        assert!(check_synonym_rule(&wide).is_err());
        assert!(check_synonym_rule(&wide[..wide.rfind(',').unwrap()]).is_ok());
    }

    #[test]
    fn dropped_and_empty_words() {
        // a rule word the analyzer drops (a stopword), or one with no word at all
        for rule in ["the, a", "cat, the cat", "!!!, cat"] {
            let (id, values) = err("standard stop=english", true, "cat", &[rule], 32);
            assert_eq!((id.as_str(), values[0].0, values[1].0), ("synonym-rule-invalid", "rule", "word"), "{rule}");
        }
        // a stopword in the words is dropped, as the TINQL parser would drop it
        assert_eq!(ex("standard stop=english", "the cat", &["cat, feline"]), r#"["cat" "feline"]"#);
    }

    #[test]
    fn arguments_and_limits() {
        let five = ["a, b, c, d, e"];
        assert_eq!(ex("standard", "a", &five).matches('"').count(), 10);
        let (id, values) = err("standard", true, "a", &five, 4);
        assert_eq!((id.as_str(), values[1].clone()), ("synonym-too-many-alternatives", ("needed", "5".to_string())));
        assert_eq!(err("standard", true, "a", &five, 0).0, "synonym-argument-invalid");
        assert_eq!(err("edge_ngram ngram=2,4", true, "abc", &five, 32).0, "synonym-argument-invalid");
        assert_eq!(err("standard", false, "a", &["a, b c"], 32).0, "synonym-argument-invalid");
        assert_eq!(expand_synonyms(&an("standard"), false, "a", &[Some("a, b"), None], SynonymMode::All, 32, &|| false).unwrap(), r#"["a" "b"]"#);
    }

    #[test]
    fn huge_alternative_lists_refuse_quickly() {
        // one left side with 200,000 alternatives, half of them repeated: loading dedups as it
        // goes, and the run is refused at once
        let alts: Vec<String> = (0..200_000).map(|i| format!("x{}", i % 100_000)).collect();
        let rule = format!("a => {}", alts[..250].join(", "));
        let rules: Vec<String> = (0..800).map(|k| format!("a => {}", alts[k * 250..(k + 1) * 250].join(", "))).chain([rule]).collect();
        let rules: Vec<Option<&str>> = rules.iter().map(|r| Some(r.as_str())).collect();
        let t = std::time::Instant::now();
        let e = expand_synonyms(&an("standard"), true, "a", &rules, SynonymMode::All, 4096, &|| false).unwrap_err();
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?}", t.elapsed());
        match bitbm25::diagnostic(&e) {
            Some(bitbm25::Diagnostic::Refused { id, values, .. }) => {
                assert_eq!(*id, "synonym-too-many-alternatives");
                assert_eq!(values[1], ("needed", "more than 4096".to_string()));
            }
            d => panic!("{d:?}"),
        }
        // duplicates count once: 300 rules repeating the same 10 alternatives fit in 11
        let same: Vec<String> = (0..300).map(|_| format!("a => {}", (0..10).map(|i| format!("y{i}")).collect::<Vec<_>>().join(", "))).collect();
        let same: Vec<Option<&str>> = same.iter().map(|r| Some(r.as_str())).collect();
        assert_eq!(expand_synonyms(&an("standard"), true, "a", &same, SynonymMode::All, 10, &|| false).unwrap().matches('"').count(), 20);
    }

    #[test]
    fn words_split_by_the_analyzer_stay_one_phrase() {
        // `wi-fi` and `東京` are several tokens of one word: unmatched, they stay one quoted word
        assert_eq!(ex("standard", "wi-fi 東京 x", &["y, z"]), r#""wi-fi" "東京" "x""#);
        // a matched run in between splits them
        assert_eq!(ex("standard", "wi-fi", &["wi, wireless"]), r#"["wi" "wireless"] "fi""#);
    }

    #[test]
    fn long_left_sides_are_bounded() {
        // a left side of more than 256 words is refused; matching tries only lengths that exist
        let long = vec!["w"; 257].join(" ");
        let (id, _) = err("standard", true, "w", &[&format!("{long}, x")], 32);
        assert_eq!(id, "synonym-rule-invalid");
        let side = vec!["w"; 256].join(" ");
        let rule = format!("{side}, x");
        let words = vec!["w"; 20_000].join(" ");
        let t = std::time::Instant::now();
        let out = expand_synonyms(&an("standard"), true, &words, &[Some(rule.as_str())], SynonymMode::All, 32, &|| false).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
        assert_eq!(out.matches("[").count(), 20_000 / 256);
    }

    #[test]
    fn many_rules_take_linear_time() {
        let rules: Vec<String> = (0..100_000).map(|i| format!("w{i}, v{i}")).collect();
        let rules: Vec<Option<&str>> = rules.iter().map(|r| Some(r.as_str())).collect();
        let t = std::time::Instant::now();
        let out = expand_synonyms(&an("standard"), true, "w5 w99999 x", &rules, SynonymMode::All, 32, &|| false).unwrap();
        assert_eq!(out, r#"["v5" "w5"] ["v99999" "w99999"] "x""#);
        assert!(t.elapsed() < std::time::Duration::from_secs(3), "{:?}", t.elapsed());
    }

    /// The host's interrupt is asked as the expansion goes (every 4,096 steps of loading rules or
    /// matching words), and stops it: a huge expansion is cancellable (cleanup-1 item 6).
    #[test]
    fn interrupt_stops_an_expansion() {
        let rules: Vec<String> = (0..100_000).map(|i| format!("w{i}, v{i}")).collect();
        let rules: Vec<Option<&str>> = rules.iter().map(|r| Some(r.as_str())).collect();
        let words = vec!["w1"; 100_000].join(" ");
        for (words, rules) in [("x", &rules[..]), (words.as_str(), &rules[..2])] {
            let calls = std::cell::Cell::new(0);
            expand_synonyms(&an("standard"), true, words, rules, SynonymMode::All, 32, &|| {
                calls.set(calls.get() + 1);
                false
            })
            .unwrap();
            assert!((24..=100).contains(&calls.get()), "{} checks", calls.get());
            calls.set(0);
            let e = expand_synonyms(&an("standard"), true, words, rules, SynonymMode::All, 32, &|| {
                calls.set(calls.get() + 1);
                true
            })
            .unwrap_err();
            assert_eq!((e.kind(), calls.get()), (std::io::ErrorKind::Interrupted, 1));
        }
    }

    #[test]
    fn synonyms_against_brute_force() {
        // the whitespace analyzer, small random rule sets over five words: every expansion is
        // re-derived by a naive reading of the rules
        let vocab = ["a", "b", "c", "d", "e"];
        let mut s = 99u64;
        let mut next = move |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        for _ in 0..500 {
            let mut rules = Vec::new();
            for _ in 0..1 + next(4) {
                let phrase = |next: &mut dyn FnMut(u64) -> u64| (0..1 + next(2)).map(|_| vocab[next(5) as usize]).collect::<Vec<_>>().join(" ");
                let left: Vec<String> = (0..1 + next(2)).map(|_| phrase(&mut next)).collect();
                let rule = if next(2) == 0 { left.join(", ") } else { format!("{} => {}", left.join(", "), (0..1 + next(2)).map(|_| phrase(&mut next)).collect::<Vec<_>>().join(", ")) };
                rules.push(rule);
            }
            let words: Vec<&str> = (0..1 + next(5)).map(|_| vocab[next(5) as usize]).collect();
            let text = words.join(" ");
            let got = ex("whitespace", &text, &rules.iter().map(String::as_str).collect::<Vec<_>>());
            assert_eq!(got, brute(&text, &rules), "{text:?} {rules:?}");
        }
    }

    /// The spec's matching rules, read naively: at each word, for each length from the longest,
    /// collect what every rule with that left side gives.
    fn brute(text: &str, rules: &[String]) -> String {
        let words: Vec<&str> = text.split(' ').collect();
        let parsed: Vec<(Vec<String>, Vec<String>, bool)> = rules
            .iter()
            .map(|r| match r.split_once(" => ") {
                Some((l, rt)) => (l.split(", ").map(String::from).collect(), rt.split(", ").map(String::from).collect(), false),
                None => (r.split(", ").map(String::from).collect(), r.split(", ").map(String::from).collect(), true),
            })
            .collect();
        let (mut out, mut i) = (Vec::new(), 0);
        'outer: while i < words.len() {
            for len in (1..=words.len() - i).rev() {
                let typed = words[i..i + len].join(" ");
                let mut alts: Vec<String> = Vec::new();
                let mut lists = false;
                for (lefts, rights, same) in &parsed {
                    if lefts.contains(&typed) {
                        lists |= *same || rights.contains(&typed);
                        alts.extend(rights.iter().cloned());
                    }
                }
                if alts.is_empty() {
                    continue;
                }
                if lists {
                    alts.push(typed.clone());
                }
                alts.sort();
                alts.dedup();
                if alts == [typed.clone()] {
                    continue;
                }
                let sorted = {
                    let mut v: Vec<(Vec<String>, String)> = alts.iter().map(|a| (a.split(' ').map(String::from).collect(), a.clone())).collect();
                    v.sort();
                    v.into_iter().map(|(_, a)| format!("\"{a}\"")).collect::<Vec<_>>()
                };
                out.push(format!("[{}]", sorted.join(" ")));
                i += len;
                continue 'outer;
            }
            out.push(format!("\"{}\"", words[i]));
            i += 1;
        }
        out.join(" ")
    }
}
