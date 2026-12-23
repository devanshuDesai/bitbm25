//! Write path, Task 0 (R14, I27): freezes W0's merge results into `tests/data/w0_merge.json`.
//!
//! Built and run only at W0 (3896a05), with the local walk-count patch
//! (`.superpowers/sdd/2026-12-14-write-path/freeze_w0_walks.patch`) applied to `src/lib.rs`: the
//! patch adds the public counters `W0_WALKS_CONSUMED` and `W0_WALKS_YIELDED` this program reads.
//! It is a ledger artifact (`.superpowers/sdd/2026-12-14-write-path/freeze_w0.rs`), never left in
//! `examples/`: `cargo test` builds every example, and Tasks 1–9 change the API it calls.
//!
//! Rerun at W0: apply the patch, copy this file to `examples/`, then
//! `BITBM25_W0_WALKS_QUIET=1 cargo run --release --example freeze_w0`, then delete the copy and
//! revert the patch. The `create_index` section (measured in Postgres, not here) is carried over
//! from the existing JSON, or read from the file `FREEZE_CREATE_INDEX` names.
//!
//! Every input is generated here from fixed seeds with the public API alone (`Builder`,
//! `BuildOptions`, `Schema`, `FieldSpec`, `ColumnSpec`, `Part`, `Merge`), so a test at head can
//! build the same inputs by copying `cases()` and its helpers.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

use bitbm25::{Analyzer, BuildOptions, Builder, ColumnKind, ColumnSpec, FieldSpec, Merge, Part, Schema, SchemaId, SegmentInfo, TextValue, Value, W0_WALKS_CONSUMED, W0_WALKS_YIELDED};
use serde_json::{json, Value as Json};

// ---- inputs ----

/// splitmix64: the inputs' only randomness.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// A row's text: 4 to 40 words `<prefix><n>`, n the smaller of two uniform draws below `vocab`.
fn text(rng: &mut Rng, vocab: u64, prefix: &str) -> String {
    let n = 4 + rng.next() % 37;
    (0..n)
        .map(|_| {
            let (a, b) = (rng.next() % vocab, rng.next() % vocab);
            format!("{prefix}{}", a.min(b))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A whitespace field with positions, default k1 and b, `Collapse`.
fn field() -> FieldSpec {
    let mut f = FieldSpec::new(Analyzer::whitespace());
    f.positions = true;
    f
}

/// `fields` such fields and `columns`, identity (base, paths), ordered by field 0.
fn schema(base: u64, paths: u32, fields: usize, columns: Vec<ColumnSpec>) -> Schema {
    let mut s = Schema::new(SchemaId { base, paths }, (0..fields).map(|_| field()).collect(), columns);
    s.order_field = Some(0);
    s
}

/// The columns `kinds` names: Int (`i`) or Keyword (`k`), none an array.
fn columns(kinds: impl Iterator<Item = char>) -> Vec<ColumnSpec> {
    kinds.map(|k| ColumnSpec::new(if k == 'i' { ColumnKind::Int } else { ColumnKind::Keyword }, false)).collect()
}

/// One input: what it was built from, for the JSON.
struct Input {
    part: Part,
    about: Json,
}

/// A segment of rows `ids`, built under `s` (None: today's one field, `BuildOptions` alone);
/// `row(id, rng)` gives each row's texts and values.
fn input(s: Option<&Schema>, ids: std::ops::Range<u64>, seed: u64, mut row: impl FnMut(u64, &mut Rng) -> (Vec<Option<String>>, Vec<Value<'static>>)) -> Input {
    let mut o = BuildOptions::default();
    o.analyzer = Analyzer::whitespace();
    o.positions = true;
    o.schema = s.cloned();
    let mut b = Builder::new(o).unwrap();
    let mut rng = Rng(seed);
    for id in ids.clone() {
        let (texts, values) = row(id, &mut rng);
        let texts: Vec<Option<TextValue>> = texts.iter().map(|t| t.as_deref().map(TextValue::One)).collect();
        b.add_row(id, &texts, &values).unwrap();
    }
    let seg = b.finish().unwrap();
    let about = json!({
        "ids": [ids.start, ids.end],
        "seed": seed,
        "schema": s.map(|s| json!({"base": s.id.base, "paths": s.id.paths, "fields": s.fields.len(), "columns": s.columns.len()})),
        "info": info_json(&seg.info()),
    });
    Input { part: Part::new(seg, None), about }
}

/// One frozen case: its inputs and the schema the merge runs under (None: `Merge::new`).
struct Case {
    name: &'static str,
    what: &'static str,
    inputs: Vec<Input>,
    schema: Option<Arc<Schema>>,
}

fn cases() -> Vec<Case> {
    let mut all = Vec::new();

    // two one-field inputs, no schema (Merge::new), overlapping vocabularies
    all.push(Case {
        name: "two_one_field",
        what: "two one-field inputs (BuildOptions, no schema) of 6,000 rows each, merged with Merge::new",
        inputs: vec![
            input(None, 0..6_000, 1, |_, r| (vec![Some(text(r, 20_000, "w"))], vec![])),
            input(None, 6_000..12_000, 2, |_, r| (vec![Some(text(r, 20_000, "w"))], vec![])),
        ],
        schema: None,
    });

    // a one-field input and a three-field input under a four-field schema: the one-field input's
    // lexicon keys get field 0's prefix (promoted); field 3 is NULL everywhere
    let (s1, s3, s4) = (schema(2002, 0, 1, vec![]), schema(2002, 2, 3, vec![]), schema(2002, 3, 4, vec![]));
    all.push(Case {
        name: "promoted_keys",
        what: "a one-field input (schema 2002/0) and a three-field input (schema 2002/2) of 3,000 rows each, merged under a four-field schema (2002/3): keys promoted",
        inputs: vec![
            input(Some(&s1), 0..3_000, 3, |_, r| (vec![Some(text(r, 8_000, "w"))], vec![])),
            input(Some(&s3), 3_000..6_000, 4, |id, r| {
                let f2 = (id % 3 != 0).then(|| text(r, 2_000, "b"));
                (vec![Some(text(r, 8_000, "w")), Some(text(r, 4_000, "a")), f2], vec![])
            }),
        ],
        schema: Some(Arc::new(s4)),
    });

    // two one-field inputs merged under a schema of 1,000 more fields (all NULL)
    let (narrow, wide) = (schema(2003, 0, 1, vec![]), schema(2003, 1_000, 1_001, vec![]));
    all.push(Case {
        name: "extra_fields_1000",
        what: "two one-field inputs (schema 2003/0) of 2,000 rows each, merged under a schema of 1,001 fields (2003/1000): 1,000 extra fields",
        inputs: vec![
            input(Some(&narrow), 0..2_000, 5, |_, r| (vec![Some(text(r, 6_000, "w"))], vec![])),
            input(Some(&narrow), 2_000..4_000, 6, |_, r| (vec![Some(text(r, 6_000, "w"))], vec![])),
        ],
        schema: Some(Arc::new(wide)),
    });

    // two inputs of one field and two columns merged under a schema of 2,000 columns (1,998 NULL)
    let (narrow, wide) = (schema(2004, 0, 1, columns("ik".chars())), schema(2004, 1, 1, columns("ik".chars().chain(std::iter::repeat_n('k', 1_998)))));
    let row = |id: u64, r: &mut Rng| (vec![Some(text(r, 6_000, "w"))], vec![Value::Int(id as i64 * 7 - 5_000), Value::Keyword(format!("k{}", id % 97).into_bytes().into())]);
    all.push(Case {
        name: "columns_2000_extra",
        what: "two inputs of one field and columns (int, keyword) (schema 2004/0), 2,000 rows each, merged under a schema of one field and 2,000 columns (2004/1): 1,998 extra keyword columns",
        inputs: vec![input(Some(&narrow), 0..2_000, 7, row), input(Some(&narrow), 2_000..4_000, 8, row)],
        schema: Some(Arc::new(wide)),
    });

    // two inputs that hold 2,000 columns (int and keyword alternating), each row 50 of them
    let s = schema(2005, 0, 1, columns("ik".chars().cycle().take(2_000)));
    let row = |id: u64, r: &mut Rng| {
        let values = (0..2_000u64)
            .map(|c| match ((id + c) % 40 == 0, c % 2) {
                (false, _) => Value::Null,
                (true, 0) => Value::Int((id * 31 + c) as i64),
                (true, _) => Value::Keyword(format!("v{}", (id + c) % 13).into_bytes().into()),
            })
            .collect();
        (vec![Some(text(r, 4_000, "w"))], values)
    };
    all.push(Case {
        name: "columns_2000_inputs",
        what: "two inputs of one field and 2,000 columns (int and keyword alternating; row i holds column c iff (i + c) % 40 = 0) (schema 2005/0), 500 rows each, merged under that schema",
        inputs: vec![input(Some(&s), 0..500, 9, row), input(Some(&s), 500..1_000, 10, row)],
        schema: Some(Arc::new(s)),
    });
    all
}

// ---- measuring ----

fn info_json(i: &SegmentInfo) -> Json {
    json!({"rows": i.rows, "format_version": i.format_version, "positions": i.positions, "bytes": i.bytes, "fields": i.fields, "columns": i.columns, "schema": {"base": i.schema.base, "paths": i.schema.paths}, "order_field": i.order_field})
}

/// The merge of `c`'s inputs on `threads` threads, as the host sets it up.
fn merge(c: &Case, threads: usize) -> Merge {
    let parts: Vec<Part> = c.inputs.iter().map(|i| i.part.clone()).collect();
    let m = match &c.schema {
        Some(s) => Merge::in_schema(s.clone(), parts),
        None => Merge::new(parts),
    };
    m.unwrap().threads(threads)
}

/// `f`'s result and the term-dictionary entries its merge walks consumed and yielded.
fn walked<T>(f: impl FnOnce() -> T) -> (T, Json) {
    let (c0, y0) = (W0_WALKS_CONSUMED.load(Relaxed), W0_WALKS_YIELDED.load(Relaxed));
    let t = f();
    let (c1, y1) = (W0_WALKS_CONSUMED.load(Relaxed), W0_WALKS_YIELDED.load(Relaxed));
    (t, json!({"consumed": c1 - c0, "yielded": y1 - y0}))
}

/// A `write_to`'s outcome: the output's SHA-256 and length, or the error's kind, id and message;
/// with its walks.
fn outcome(r: io::Result<SegmentInfo>, out: &[u8], walks: Json) -> Json {
    match r {
        Ok(info) => {
            assert_eq!(info.bytes, out.len() as u64, "info.bytes is what was written");
            json!({"ok": true, "sha256": hex(&sha256(out)), "len": out.len(), "info": info_json(&info), "term_walks": walks})
        }
        Err(e) => {
            let id = match bitbm25::diagnostic(&e) {
                Some(bitbm25::Diagnostic::Refused { id, .. }) => Some(*id),
                _ => None,
            };
            json!({"ok": false, "kind": format!("{:?}", e.kind()), "id": id, "message": e.to_string(), "bytes_written": out.len(), "term_walks": walks})
        }
    }
}

fn run(c: &Case, threads: usize, scratch: &Path) -> Json {
    let (need, need_walks) = walked(|| merge(c, threads).memory_needed());
    let go = |m: Merge| {
        let mut out = Vec::new();
        let (r, w) = walked(|| m.write_to(&mut out));
        outcome(r, &out, w)
    };
    let no_scratch = go(merge(c, threads));
    let with_scratch = go(merge(c, threads).scratch(scratch));
    let with_memory = go(merge(c, threads).memory(need).scratch(scratch));
    let memory_without_scratch = go(merge(c, threads).memory(need));
    let budget_one_under = go(merge(c, threads).memory(need - 1).scratch(scratch));
    assert!(std::fs::read_dir(scratch).unwrap().next().is_none(), "every merge removed its scratch files");
    json!({
        "threads": threads,
        "memory_needed": need,
        "memory_needed_term_walks": need_walks,
        "write_to_no_scratch": no_scratch,
        "write_to_scratch": with_scratch,
        "write_to_memory_needed": with_memory,
        "memory_without_scratch": memory_without_scratch,
        "budget_one_under": budget_one_under,
    })
}

// ---- SHA-256 (FIPS 180-4), so the program needs no new dependency ----

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn main() {
    // the SHA-256 test vectors of FIPS 180-4's examples
    assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    assert_eq!(hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let scratch = root.join("target/freeze_w0_scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let path = root.join("tests/data/w0_merge.json");
    let create_index = match std::env::var_os("FREEZE_CREATE_INDEX") {
        Some(p) => serde_json::from_str::<Json>(&std::fs::read_to_string(p).unwrap()).unwrap(),
        None => std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<Json>(&s).ok()).and_then(|j| j.get("create_index").cloned()).unwrap_or(Json::Null),
    };

    // FREEZE_DUMP: the first case's output bytes, for checking `sha256` against another tool
    if let Some(p) = std::env::var_os("FREEZE_DUMP") {
        let mut out = Vec::new();
        merge(&cases()[0], 1).write_to(&mut out).unwrap();
        std::fs::write(p, &out).unwrap();
        eprintln!("dumped {} bytes, sha256 {}", out.len(), hex(&sha256(&out)));
    }

    let mut frozen = Vec::new();
    for c in cases() {
        let runs: Vec<Json> = [1, 4].iter().map(|&t| run(&c, t, &scratch)).collect();
        // one output whatever the path or the number of threads
        let shas: Vec<&str> = runs.iter().flat_map(|r| ["write_to_no_scratch", "write_to_scratch", "write_to_memory_needed"].map(|k| r[k]["sha256"].as_str().unwrap())).collect();
        let same = shas.iter().all(|s| *s == shas[0]);
        eprintln!("{}: memory_needed {} / {}, sha256 {} (all paths and threads equal: {same})", c.name, runs[0]["memory_needed"], runs[1]["memory_needed"], shas[0]);
        frozen.push(json!({
            "name": c.name,
            "what": c.what,
            "merge": match &c.schema {
                Some(s) => json!({"in_schema": {"base": s.id.base, "paths": s.id.paths, "fields": s.fields.len(), "columns": s.columns.len(), "order_field": s.order_field}}),
                None => json!("Merge::new"),
            },
            "inputs": c.inputs.iter().map(|i| i.about.clone()).collect::<Vec<_>>(),
            "output_identical_across_paths_and_threads": same,
            "runs": runs,
        }));
    }
    std::fs::remove_dir(&scratch).unwrap();

    let doc = json!({
        "w0": "3896a05",
        "generator": ".superpowers/sdd/2026-12-14-write-path/freeze_w0.rs, with freeze_w0_walks.patch applied at W0",
        "definitions": {
            "memory_needed": "Merge::memory_needed() on the merge as set up (threads set, nothing else)",
            "write_to_no_scratch": "write_to without scratch or memory: W0's in-memory path (lib.rs:2763-2766), the one Merge::finish extracts",
            "write_to_scratch": "write_to with Merge::scratch, without memory",
            "write_to_memory_needed": "write_to with Merge::memory(memory_needed()) and Merge::scratch: W0's admission walk (merge_needs) runs first",
            "memory_without_scratch": "write_to with Merge::memory(memory_needed()) and no scratch",
            "budget_one_under": "write_to with Merge::memory(memory_needed() - 1) and Merge::scratch",
            "sha256": "SHA-256 of the bytes write_to wrote",
            "term_walks.consumed": "term-dictionary entries the merge's walks advanced past after processing them: each input entry once per walk, in merge_needs (lib.rs:2811) and in merged's batches (lib.rs:2999). This is TERM_WALKS.",
            "term_walks.yielded": "every entry a TermIter::next returned in those walks (initial heads included): consumed plus the entries a batch read past its end and the next batch reads again",
            "inputs.seed": "splitmix64 seed of the input's rows (freeze_w0.rs: Rng, text)",
        },
        "cases": frozen,
        "create_index": create_index,
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap() + "\n").unwrap();
    eprintln!("wrote {}", path.display());
}
