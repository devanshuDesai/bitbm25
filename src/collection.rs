//! A collection: an index that takes adds and deletes, built on the engine contract like any host.
//! It is a directory of immutable segment files, an exclusion per segment with deletes, and a
//! MANIFEST naming the current ones.
//!
//! Adds go to an in-memory builder and deletes to a pending list; `commit` writes the builder out as
//! a new segment, applies the deletes, merges segments, and then replaces the MANIFEST, which is the
//! commit point: a crash before it leaves the previous commit, and unreferenced files are removed on
//! the next open or commit. A commit that fails before that keeps its adds and deletes for the next
//! one. One whose MANIFEST is in place but not known to be durable (its directory sync failed) is
//! visible, as it would be after a reopen, and the collection takes no more writes until reopened.
//! Queries see the last commit and never wait for one.
//!
//! Each row has an id, assigned in increasing order and kept through merges. Segments hold disjoint,
//! increasing ranges of ids, so a delete is applied only to the segments whose range holds it.
//!
//! Deleted rows still count toward n, df and avgdl until a merge drops them (as in Lucene, Tantivy
//! and ParadeDB); a segment more than a fifth deleted is rewritten at the next commit.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::{incompatible, invalid, merge_plan, replace_file, AllVisible, Analyzer, Builder, Exclusion, Merge, Params, Part, Query, Replace, Search, Segment, SegmentStats};

const MANIFEST_VERSION: u32 = 2;
const MANIFEST_HEADER: &str = "bitbm25-collection 2";

// ponytail: merges run inside commit on a fixed 2 threads, leaving the other cores to queries; make it
// a setting if hosts need to trade commit time against query latency differently.
const MERGE_THREADS: usize = 2;

/// One segment as of one commit.
#[derive(Clone)]
struct Seg {
    file: String, // "<n>.seg", in the collection's directory
    seg: Segment,
    ex: Option<Exclusion>, // its deleted rows, if any
    ids: (u64, u64),       // its least and greatest id
    del_file: Option<String>, // where `ex` is saved; None if not yet
}

impl Seg {
    fn new(file: String, seg: Segment, ex: Option<Exclusion>, del_file: Option<String>) -> Seg {
        let ids = seg.live_ids(None).fold((u64::MAX, 0), |(lo, hi), id| (lo.min(id), hi.max(id)));
        Seg { file, seg, ex, ids, del_file }
    }

    fn rows(&self) -> u64 {
        self.seg.info().rows
    }

    fn deleted(&self) -> u64 {
        self.ex.as_ref().map_or(0, Exclusion::excluded)
    }

    fn live(&self) -> u64 {
        self.rows() - self.deleted()
    }

    fn part(&self) -> Part {
        Part::new(self.seg.clone(), self.ex.clone())
    }
}

struct Writer {
    buf: Builder,
    // Rows a commit took from `buf` and then failed to commit, oldest first: saved as segment files,
    // then (if saving failed) one still in memory. The next commit starts from them.
    staged: Vec<Seg>,
    unsaved: Option<Segment>,
    pending: Vec<u64>, // ids to delete at the next commit
    next_id: u64,
    next_file: u64,
    // A commit put its MANIFEST in place and failed to make it durable: as with a failed fsync in
    // Postgres, what survives a crash is unknown, so nothing more is written until a reopen.
    unsynced: bool,
}

impl Writer {
    fn writable(&self) -> io::Result<()> {
        match self.unsynced {
            false => Ok(()),
            true => Err(durability_unknown("an earlier commit's MANIFEST may not be durable: reopen the collection to write again")),
        }
    }
}

pub struct Collection {
    dir: PathBuf,
    _lock: File, // held for the collection's lifetime: one writer per directory
    snap: RwLock<Arc<Vec<Seg>>>,
    w: Mutex<Writer>,
}

impl Collection {
    /// Opens the collection in `dir`, creating it if needed. Fails if another `Collection` (in this
    /// process or another) has it open, and refuses a directory without a MANIFEST that holds
    /// anything (a file, link or directory) with a name a collection writes.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let manifest = dir.join("MANIFEST");
        // Only a MANIFEST, a regular file, shows that the directory is a collection's, so that
        // regular files with the names a collection writes are its own. Without one, an entry of
        // any kind with such a name may be a host's: refuse, before LOCK is made, so that nothing
        // of theirs is overwritten or removed and nothing is added.
        if !entry(&manifest)?.is_some_and(|t| t.is_file()) {
            if let Some((name, _)) = our_names(&dir)?.first() {
                return Err(invalid(format!(
                    "{} holds {name}, a name a collection writes, but no MANIFEST file to show it is a collection; nothing \
                     was removed (an older version leaves such files in a collection it never committed: remove them to open it)",
                    dir.display()
                )));
            }
        }
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("LOCK"))?;
        lock.try_lock().map_err(|_| crate::refused(io::ErrorKind::WouldBlock, "collection-locked", "collection is open elsewhere", None))?;
        // A new collection's MANIFEST, written under the lock so that it never replaces one that
        // another `Collection` committed after the check above.
        if !entry(&manifest)?.is_some_and(|t| t.is_file()) {
            write_manifest(&dir, 0, 0, &[])?;
        }
        let text = fs::read_to_string(&manifest)?;
        let mut lines = text.lines();
        let num = |line: Option<&str>, key: &str| line.and_then(|l| l.strip_prefix(key)).and_then(|v| v.parse().ok()).ok_or_else(|| invalid("bad MANIFEST"));
        match lines.next().and_then(|l| l.strip_prefix("bitbm25-collection ")).map(str::parse::<u32>) {
            Some(Ok(MANIFEST_VERSION)) => {}
            Some(Ok(v)) => return Err(incompatible("collection", v, MANIFEST_VERSION..=MANIFEST_VERSION)),
            _ => return Err(invalid("not a bitbm25 collection")),
        }
        let next_id = num(lines.next(), "next_id ")?;
        let next_file = num(lines.next(), "next_file ")?;
        let mut segs = Vec::new();
        for line in lines {
            let (file, del_file) = line.split_once(' ').ok_or_else(|| invalid("bad MANIFEST"))?;
            let seg = Segment::open(dir.join(own_file(file)?))?;
            let (ex, del_file) = match del_file {
                "-" => (None, None),
                f => (Some(read_del(&dir.join(own_file(f)?), &seg)?), Some(f.to_string())),
            };
            segs.push(Seg::new(file.to_string(), seg, ex, del_file));
        }
        // The MANIFEST read may be one a commit put in place without making it durable; until it
        // is, a crash could bring back the previous one, so the files only that one names stay.
        crate::sync_parent(&manifest)?;
        remove_unreferenced(&dir, &segs);
        Ok(Collection {
            dir,
            _lock: lock,
            snap: RwLock::new(Arc::new(segs)),
            w: Mutex::new(Writer { buf: new_builder(), staged: Vec::new(), unsaved: None, pending: Vec::new(), next_id, next_file, unsynced: false }),
        })
    }

    /// Adds a row (pre-tokenized: whitespace-separated terms) and returns its id. Visible to
    /// queries after the next `commit`. Ids of rows not yet committed are reused after a crash.
    pub fn add(&self, doc: &str) -> io::Result<u64> {
        let mut w = self.w.lock().unwrap();
        w.writable()?;
        let id = w.next_id;
        w.buf.add(id, doc)?;
        w.next_id += 1;
        Ok(id)
    }

    /// Deletes the row with this id at the next `commit`; ids that don't exist are ignored, including
    /// ones not assigned yet (a later `add` gets them).
    pub fn delete(&self, id: u64) {
        let mut w = self.w.lock().unwrap();
        if id < w.next_id {
            w.pending.push(id);
        }
    }

    /// Makes adds and deletes since the last commit durable and visible, and merges segments.
    /// An error with id `commit-durability-unknown` means the commit is visible, and is what a
    /// reopen reads, but may not survive a crash; the collection then refuses writes until it is
    /// reopened. Any other error leaves the previous commit and keeps the adds and deletes.
    pub fn commit(&self) -> io::Result<()> {
        let mut guard = self.w.lock().unwrap();
        let w = &mut *guard;
        w.writable()?;
        // Nothing below changes `w` but file numbers until the MANIFEST is written: a commit that
        // fails leaves its rows staged and its deletes pending, and the next one does it all again.
        loop {
            if w.unsaved.is_none() {
                if w.buf.rows() == 0 {
                    break;
                }
                w.unsaved = Some(std::mem::replace(&mut w.buf, new_builder()).finish()?);
            }
            let seg = self.write_segment(&mut w.next_file, w.unsaved.as_ref().expect("set above"))?;
            w.staged.push(seg);
            w.unsaved = None; // the mapped file serves the rows now, so the heap copy goes
        }
        let mut segs: Vec<Seg> = self.snapshot().as_ref().clone();
        segs.extend(w.staged.iter().cloned());
        let pending: HashSet<u64> = w.pending.iter().copied().collect();
        for s in segs.iter_mut().filter(|s| pending.iter().any(|id| (s.ids.0..=s.ids.1).contains(id))) {
            let ex = s.seg.exclude(s.ex.as_ref(), |id| pending.contains(&id))?;
            if ex.excluded() != s.deleted() {
                (s.ex, s.del_file) = (Some(ex), None);
            }
        }

        // ponytail: merges run inside commit, blocking adds (not queries); a background merger if that hurts.
        segs.retain(|s| s.live() > 0);
        // `merge_plan` keeps O(log rows) segments and rewrites each row O(log rows) times; segments
        // past a fifth deleted are rewritten. Applied until it has nothing more to do.
        loop {
            let stats: Vec<SegmentStats> = segs.iter().map(|s| SegmentStats::new(s.rows(), s.deleted(), 0)).collect();
            let groups = merge_plan(&stats, 0.2);
            if groups.is_empty() {
                break;
            }
            for g in groups.iter().rev() {
                let m = self.merged(&mut w.next_file, &segs[g[0]..=g[g.len() - 1]])?;
                segs.splice(g[0]..=g[g.len() - 1], [m]);
            }
        }

        for s in segs.iter_mut().filter(|s| s.deleted() > 0 && s.del_file.is_none()) {
            let file = new_file(&self.dir, &mut w.next_file, "del")?;
            let ex = s.ex.as_ref().expect("deleted rows have an exclusion");
            replace_file(&self.dir.join(&file), |f| ex.write_to(f))?;
            s.del_file = Some(file);
        }
        let durable = match write_manifest(&self.dir, w.next_id, w.next_file, &segs) {
            Err(Replace::Unchanged(e)) => return Err(e),
            Err(Replace::Unsynced(e)) => Err(e),
            Ok(()) => Ok(()),
        };
        // The new MANIFEST is in place, and a reopen reads it, so queries see it too.
        (w.staged, w.pending) = (Vec::new(), Vec::new()); // committed
        *self.snap.write().unwrap() = Arc::new(segs.clone());
        if let Err(e) = durable {
            // Nothing is removed: a crash may still bring back the previous MANIFEST and its files.
            w.unsynced = true;
            return Err(durability_unknown(format!(
                "the commit is visible, but syncing {} failed, so whether it survives a crash is unknown; reopen the \
                 collection to write again: {e}",
                self.dir.display()
            )));
        }
        // Open snapshots keep their files mapped. Files left here are removed by the next commit or open.
        remove_unreferenced(&self.dir, &segs);
        Ok(())
    }

    /// Saves `seg` (built in memory) as the next segment file and maps it.
    fn write_segment(&self, next_file: &mut u64, seg: &Segment) -> io::Result<Seg> {
        let file = new_file(&self.dir, next_file, "seg")?;
        // a built segment has no public writer (only builders and merges write); the crate saves it
        seg.index().save(self.dir.join(&file))?;
        Ok(Seg::new(file.clone(), Segment::open(self.dir.join(&file))?, None, None))
    }

    /// Merges `segs` into the next segment file, a term at a time, and maps it.
    fn merged(&self, next_file: &mut u64, segs: &[Seg]) -> io::Result<Seg> {
        let file = new_file(&self.dir, next_file, "seg")?;
        let merge = Merge::new(segs.iter().map(Seg::part).collect())?.scratch(&self.dir).threads(MERGE_THREADS);
        replace_file(&self.dir.join(&file), |f| merge.write_to(f).map(drop))?;
        Ok(Seg::new(file.clone(), Segment::open(self.dir.join(&file))?, None, None))
    }

    fn search(&self, q: &Query) -> io::Result<Search> {
        Search::new(self.snapshot().iter().map(Seg::part).collect(), q.clone())
    }

    fn snapshot(&self) -> Arc<Vec<Seg>> {
        self.snap.read().unwrap().clone()
    }

    /// Exact BM25 top-k over committed rows as (id, score), best first. Ties go to the lower id.
    pub fn top_k(&self, q: &Query, k: usize) -> io::Result<Vec<(u64, f32)>> {
        self.search(q)?.top_k(k)
    }

    /// `top_k` without early stopping, for checking.
    pub fn top_k_exhaustive(&self, q: &Query, k: usize) -> io::Result<Vec<(u64, f32)>> {
        self.search(q)?.exhaustive(k)
    }

    /// Exact number of matching committed rows.
    pub fn count(&self, q: &Query) -> io::Result<u64> {
        self.search(q)?.count(&mut AllVisible)
    }

    /// Committed rows that are not deleted.
    pub fn len(&self) -> u64 {
        self.snapshot().iter().map(Seg::live).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Checks every segment file and deleted-rows file against its checksums.
    pub fn verify(&self) -> io::Result<()> {
        self.snapshot().iter().try_for_each(|s| {
            s.seg.verify()?;
            s.del_file.as_ref().map_or(Ok(()), |f| read_del(&self.dir.join(f), &s.seg).map(drop))
        })
    }
}

/// A collection's segments: pre-split text, default k1/b.
fn new_builder() -> Builder {
    Builder::raw(Params::default(), Analyzer::whitespace()).expect("default params are valid")
}

/// Replaces the MANIFEST, the commit point, with one naming `segs`: durable when this returns `Ok`.
fn write_manifest(dir: &Path, next_id: u64, next_file: u64, segs: &[Seg]) -> Result<(), Replace> {
    let mut text = format!("{MANIFEST_HEADER}\nnext_id {next_id}\nnext_file {next_file}\n");
    for s in segs {
        text += &format!("{} {}\n", s.file, s.del_file.as_deref().unwrap_or("-"));
    }
    replace_file(&dir.join("MANIFEST"), |f| f.write_all(text.as_bytes()))
}

/// A file name from the MANIFEST, refused if it could point outside the directory.
fn own_file(name: &str) -> io::Result<&str> {
    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') && !name.starts_with('.');
    ok.then_some(name).ok_or_else(|| invalid(format!("bad file name in MANIFEST: {name:?}")))
}

fn read_del(path: &Path, seg: &Segment) -> io::Result<Exclusion> {
    seg.exclusion_from_bytes(&fs::read(path)?).map_err(|e| invalid(format!("{} is corrupt: {e}", path.display())))
}

/// Whether a collection gives files this name: `<n>.seg`, `<n>.del`, `MANIFEST`, and those with
/// `.tmp` added.
fn ours(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    let num = name.strip_suffix(".seg").or_else(|| name.strip_suffix(".del"));
    name == "MANIFEST" || num.is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// The entries in `dir`, of any kind, with names a collection writes, and whether each is a
/// regular file (only those can be the collection's: it makes no links or directories).
fn our_names(dir: &Path) -> io::Result<Vec<(String, bool)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().filter(|n| ours(n)) {
            out.push((name.to_string(), entry.file_type()?.is_file()));
        }
    }
    Ok(out)
}

/// What kind of entry `path` is, if there is one, without following a link.
fn entry(path: &Path) -> io::Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The next `<n>.<ext>` that no entry in `dir` has, so that a new file never replaces one.
fn new_file(dir: &Path, next_file: &mut u64, ext: &str) -> io::Result<String> {
    loop {
        let name = format!("{next_file}.{ext}");
        *next_file += 1;
        if entry(&dir.join(&name))?.is_none() {
            return Ok(name);
        }
    }
}

/// Removes the regular files with collection names that `segs` doesn't use: left by merges, or by
/// a commit that failed or crashed before writing its MANIFEST. Links and directories stay. Best
/// effort: a file it can't remove is unreferenced, and no new file takes its name (`new_file`;
/// `replace_file` fails rather than open an existing temporary), so it costs disk space, and at
/// worst a commit that fails naming it, never a wrong result. The next commit or open tries again.
fn remove_unreferenced(dir: &Path, segs: &[Seg]) {
    let keep: HashSet<&str> = segs.iter().flat_map(|s| [Some(s.file.as_str()), s.del_file.as_deref()]).flatten().collect();
    for (name, regular) in our_names(dir).unwrap_or_default() {
        if regular && name != "MANIFEST" && !keep.contains(name.as_str()) {
            let _ = fs::remove_file(dir.join(&name));
        }
    }
}

/// The error of a commit whose MANIFEST is in place but may not be durable, and of every write
/// after it until the collection is reopened.
fn durability_unknown(msg: impl Into<String>) -> io::Error {
    crate::refused(io::ErrorKind::Other, "commit-durability-unknown", msg, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{brute_rows, check_query, corpus, TempPath};
    use crate::{Analyzer, Params};
    use std::collections::{BTreeMap, HashMap};

    #[test]
    fn matches_brute_force_through_adds_deletes_merges_and_reopens() {
        let dir = TempPath::new("collection");
        // Short and long rows in alternate batches give segments very different average lengths,
        // so their bounds need scaling to the collection's.
        let pools = [corpus(3_000, 0x5EED, 6), corpus(3_000, 0xFEED, 150)];
        let mut c = Collection::open(&dir.0).unwrap();
        assert!(Collection::open(&dir.0).is_err(), "a second writer is refused");
        // The model: committed live rows, and the text of every row ever committed (deleted rows
        // still count toward statistics until merged away).
        let mut live: BTreeMap<u64, String> = BTreeMap::new();
        let mut text: HashMap<u64, String> = HashMap::new();
        let mut rng = 0x2545F4914F6CDD1Du64;
        let mut rand = move |n: u64| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng % n
        };
        let queries: &[&[&str]] = &[&["t0"], &["t1", "t3"], &["t2", "t150", "t299"], &["t5", "t40", "t80", "t200"], &["t0", "missing"]];
        let mut next = 0;
        let mut phrase_hits = 0;
        for round in 0..14 {
            // Batches of very different sizes, so the merge policy has work to do.
            let mut added = Vec::new();
            for _ in 0..[1, 40, 700, 5, 300, 0, 2][round % 7] {
                let doc = &pools[round % 2][next % 3_000];
                next += 1;
                added.push((c.add(doc).unwrap(), doc.clone()));
            }
            let assigned = live.keys().last().map_or(0, |&id| id + 1) + added.len() as u64;
            let deleted: Vec<u64> = (0..rand(150)).map(|_| rand(assigned + 20)).collect(); // some twice, uncommitted or unassigned
            deleted.iter().for_each(|&id| c.delete(id));
            if round == 6 {
                drop(c); // a crash: the adds and deletes are never committed
                c = Collection::open(&dir.0).unwrap();
            } else {
                c.commit().unwrap();
                text.extend(added.iter().cloned());
                live.extend(added);
                deleted.iter().for_each(|id| drop(live.remove(id)));
            }
            if round % 5 == 4 {
                drop(c);
                c = Collection::open(&dir.0).unwrap();
            }
            c.verify().unwrap();
            assert_eq!(c.len(), live.len() as u64);
            let segs = c.snapshot();
            let rows: Vec<(u64, &str, bool)> = segs
                .iter()
                .flat_map(|s| s.seg.live_ids(None).map(|id| (id, text[&id].as_str(), live.contains_key(&id))))
                .collect();
            assert_eq!(rows.iter().filter(|r| r.2).count(), live.len(), "every live row is stored");
            assert!(segs.len() as f64 <= (live.len().max(1) as f64).log2() + 2.0, "{} segments", segs.len());
            for w in segs.windows(2) {
                let ids = |s: &Seg| s.seg.live_ids(None).collect::<Vec<_>>();
                assert!(w[0].live() > w[1].live() && ids(&w[0]).iter().max() < ids(&w[1]).iter().min());
            }
            for q in queries {
                for and in [false, true] {
                    let q = Query::words(q, and);
                    check_query(&crate::views(&segs.iter().map(Seg::part).collect::<Vec<_>>()), &q, &brute_rows(&rows, &q, Params::default(), &Analyzer::whitespace()));
                }
            }
            // positions survive merges: phrases of common words, which occur in a row
            for phrase in [&["t0", "t0"][..], &["t1", "t0"], &["t0", "t2", "t0"]] {
                let q = Query::Phrase(phrase.iter().map(|t| t.to_string()).collect());
                let want = brute_rows(&rows, &q, Params::default(), &Analyzer::whitespace());
                phrase_hits += want.len();
                check_query(&crate::views(&segs.iter().map(Seg::part).collect::<Vec<_>>()), &q, &want);
            }
        }
        assert!(phrase_hits > 100, "the phrases match: {phrase_hits}");
        let files: HashSet<String> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        let used = c.snapshot().iter().flat_map(|s| [Some(s.file.clone()), s.del_file.clone()]).flatten().count();
        assert_eq!(files.len(), used + 2, "only live files, MANIFEST and LOCK remain: {files:?}");
    }

    #[test]
    fn a_failed_commit_keeps_its_adds_and_deletes() {
        let dir = TempPath::new("late-fail");
        let c = Collection::open(&dir.0).unwrap();
        let keep = c.add("alpha beta").unwrap();
        c.commit().unwrap();
        c.add("gamma delta").unwrap();
        c.delete(keep);
        let count = |c: &Collection, w: &str| c.count(&Query::words(&[w], false)).unwrap();
        // The MANIFEST can't be replaced (its temp file can't be created over a directory), and a
        // segment can't be saved either (its temp name is taken the same way): two kinds of failure.
        for blocked in ["MANIFEST.tmp", "2.seg.tmp"] {
            fs::create_dir(dir.0.join(blocked)).unwrap();
            assert!(c.commit().is_err());
            fs::remove_dir(dir.0.join(blocked)).unwrap();
            assert_eq!((count(&c, "gamma"), count(&c, "alpha")), (0, 1), "a failed commit changes nothing visible");
            c.add("epsilon").unwrap(); // rows added after a failed commit come after its rows
        }
        c.commit().unwrap();
        let check = |c: &Collection| {
            assert_eq!((count(c, "gamma"), count(c, "alpha"), count(c, "epsilon")), (1, 0, 2), "the retry committed what failed");
            assert_eq!(c.len(), 3);
        };
        check(&c);
        drop(c);
        check(&Collection::open(&dir.0).unwrap());
    }

    #[test]
    fn deletes_touch_only_assigned_ids_and_open_only_its_own_files() {
        let dir = TempPath::new("foreign");
        fs::create_dir_all(&dir.0).unwrap();
        let theirs = ["wiki.seg", "download.tmp", "rows.del"];
        theirs.iter().for_each(|f| fs::write(dir.0.join(f), b"someone else's file").unwrap());
        let c = Collection::open(&dir.0).unwrap();
        c.delete(0); // nothing has id 0 yet: ignored, not left to delete the row that gets it
        c.add("alpha").unwrap();
        c.commit().unwrap();
        assert_eq!(c.count(&Query::words(&["alpha"], false)).unwrap(), 1);
        drop(c);
        drop(Collection::open(&dir.0).unwrap());
        assert!(theirs.iter().all(|f| dir.0.join(f).exists()), "files a collection never names are left alone");
        // A directory that holds a file named as a collection's, and never was one, is refused,
        // and its files are left as they were.
        let host = TempPath::new("host-segments");
        fs::create_dir_all(&host.0).unwrap();
        crate::Index::build(&["a b"]).save(host.0.join("0.seg")).unwrap();
        let before = fs::read(host.0.join("0.seg")).unwrap();
        assert!(Collection::open(&host.0).is_err());
        assert!(fs::read(host.0.join("0.seg")).unwrap() == before && !host.0.join("LOCK").exists());
    }

    /// Every entry in `dir`: a regular file with its bytes, a link with its target, a directory.
    fn entries(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let what = |e: fs::DirEntry| {
            let (t, p) = (e.file_type().unwrap(), e.path());
            let v = match () {
                _ if t.is_symlink() => format!("link to {}", fs::read_link(&p).unwrap().display()).into_bytes(),
                _ if t.is_dir() => b"directory".to_vec(),
                _ => fs::read(&p).unwrap(),
            };
            (e.file_name().into_string().unwrap(), v)
        };
        fs::read_dir(dir).unwrap().map(|e| what(e.unwrap())).collect()
    }

    /// The stable id of an engine refusal, or "" for any other error.
    fn refusal(e: &io::Error) -> &'static str {
        match crate::diagnostic(e) {
            Some(crate::Diagnostic::Refused { id, .. }) => id,
            _ => "",
        }
    }

    fn count(c: &Collection, word: &str) -> u64 {
        c.count(&Query::words(&[word], false)).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_without_a_manifest_is_refused_whatever_kind_of_entry_has_a_collection_name() {
        // A link, dangling or not, or a directory with a name a collection writes is no more the
        // collection's than a regular file; nor is a link named MANIFEST its MANIFEST.
        use std::os::unix::fs::symlink;
        let outside = TempPath::new("entry-kinds-outside");
        fs::create_dir_all(&outside.0).unwrap();
        let (target, other) = (outside.0.join("hosts-file"), outside.0.join("MANIFEST"));
        fs::write(&target, b"a host's file").unwrap();
        fs::write(&other, format!("{MANIFEST_HEADER}\nnext_id 0\nnext_file 0\n")).unwrap();
        let make: [(&str, &dyn Fn(&Path)); 4] = [
            ("0.seg", &|p| symlink(&target, p).unwrap()),
            ("1.del.tmp", &|p| symlink(outside.0.join("missing"), p).unwrap()),
            ("MANIFEST", &|p| symlink(&other, p).unwrap()),
            ("MANIFEST.tmp", &|p| fs::create_dir(p).unwrap()),
        ];
        for (i, (name, make)) in make.iter().enumerate() {
            let dir = TempPath::new(&format!("entry-kinds-{i}"));
            fs::create_dir_all(&dir.0).unwrap();
            make(&dir.0.join(name));
            let before = entries(&dir.0);
            let e = Collection::open(&dir.0).err().unwrap_or_else(|| panic!("{name}: refused"));
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{name}: {e}");
            assert_eq!(entries(&dir.0), before, "{name}: nothing in the directory is removed, changed or added");
        }
        assert_eq!(fs::read(&target).unwrap(), b"a host's file", "a link's target is untouched");
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_never_writes_through_a_link_at_its_temporary_name() {
        let outside = TempPath::new("tmp-link-outside");
        fs::create_dir_all(&outside.0).unwrap();
        let target = outside.0.join("hosts-file");
        fs::write(&target, b"a host's file").unwrap();
        let dir = TempPath::new("tmp-link");
        let c = Collection::open(&dir.0).unwrap();
        c.add("alpha").unwrap();
        c.commit().unwrap();
        let manifest = fs::read(dir.0.join("MANIFEST")).unwrap();
        std::os::unix::fs::symlink(&target, dir.0.join("MANIFEST.tmp")).unwrap();
        c.add("beta").unwrap();
        let r = c.commit();
        assert_eq!(String::from_utf8_lossy(&fs::read(&target).unwrap()), "a host's file", "the link's target is untouched");
        assert!(r.is_err(), "the MANIFEST can't be replaced while something else holds its temporary name");
        assert!(fs::symlink_metadata(dir.0.join("MANIFEST.tmp")).unwrap().file_type().is_symlink(), "the link stays");
        assert_eq!(fs::read(dir.0.join("MANIFEST")).unwrap(), manifest, "the previous MANIFEST stays");
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (1, 0));
        fs::remove_file(dir.0.join("MANIFEST.tmp")).unwrap();
        c.commit().unwrap();
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (1, 1), "the retry commits the row");
    }

    #[cfg(unix)]
    #[test]
    fn a_commit_never_replaces_an_entry_it_did_not_make() {
        // A link and a directory where the next segments would go: a new file takes the next free
        // number instead of replacing, or failing on, what is there.
        let outside = TempPath::new("taken-outside");
        fs::create_dir_all(&outside.0).unwrap();
        let target = outside.0.join("hosts-file");
        fs::write(&target, b"a host's file").unwrap();
        let dir = TempPath::new("taken");
        let c = Collection::open(&dir.0).unwrap();
        c.add("alpha").unwrap();
        c.commit().unwrap(); // 0.seg
        std::os::unix::fs::symlink(&target, dir.0.join("1.seg")).unwrap();
        fs::create_dir(dir.0.join("2.seg")).unwrap();
        let theirs = || entries(&dir.0).into_iter().filter(|(n, _)| n == "1.seg" || n == "2.seg").collect::<Vec<_>>();
        let before = theirs();
        c.add("beta").unwrap();
        let r = c.commit();
        assert_eq!(theirs(), before, "the link and the directory stay as they were");
        r.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"a host's file");
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (1, 1));
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (1, 1));
        assert_eq!(theirs(), before, "an open leaves them too");
    }

    #[test]
    fn a_commit_whose_directory_sync_fails_is_published_and_stops_writes() {
        let dir = TempPath::new("sync-fails");
        let c = Collection::open(&dir.0).unwrap();
        let alpha = c.add("alpha").unwrap();
        c.commit().unwrap();
        c.add("beta").unwrap();
        c.delete(alpha);
        crate::seam::fail_next(crate::seam::Step::Sync, &dir.0.join("MANIFEST"));
        let e = c.commit().err().expect("the commit reports the failed sync");
        // The new MANIFEST is in place, so queries see what a reopen would.
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (0, 1), "queries see the MANIFEST on disk");
        assert_eq!(refusal(&e), "commit-durability-unknown", "{e}");
        // Whether that commit survives a crash is unknown: no more writes until a reopen.
        assert_eq!(refusal(&c.add("gamma").err().expect("add refused")), "commit-durability-unknown");
        assert_eq!(refusal(&c.commit().err().expect("commit refused")), "commit-durability-unknown");
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!((count(&c, "alpha"), count(&c, "beta"), c.len()), (0, 1, 1), "a reopen shows the same rows");
        c.add("gamma").unwrap();
        c.commit().unwrap();
        assert_eq!(count(&c, "gamma"), 1, "reopened, it takes writes again");
    }

    #[test]
    fn a_commit_whose_rename_fails_changes_nothing() {
        let dir = TempPath::new("rename-fails");
        let c = Collection::open(&dir.0).unwrap();
        let alpha = c.add("alpha").unwrap();
        c.commit().unwrap();
        let manifest = fs::read(dir.0.join("MANIFEST")).unwrap();
        c.add("beta").unwrap();
        c.delete(alpha);
        crate::seam::fail_next(crate::seam::Step::Rename, &dir.0.join("MANIFEST"));
        let e = c.commit().err().expect("the commit fails");
        assert_ne!(refusal(&e), "commit-durability-unknown", "{e}");
        assert_eq!(fs::read(dir.0.join("MANIFEST")).unwrap(), manifest, "the previous MANIFEST stays");
        assert!(fs::symlink_metadata(dir.0.join("MANIFEST.tmp")).is_err(), "the commit removes the temporary file it made");
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (1, 0), "queries see the previous commit");
        c.commit().unwrap();
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (0, 1), "the retry commits the same adds and deletes");
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!((count(&c, "alpha"), count(&c, "beta")), (0, 1));
    }

    #[test]
    fn an_open_removes_nothing_until_its_manifest_is_durable() {
        // After a commit whose durability is unknown, the MANIFEST a reopen reads may not survive a
        // crash, so files only the previous one names must outlive the open until it does.
        let dir = TempPath::new("open-sync");
        drop(Collection::open(&dir.0).unwrap());
        fs::write(dir.0.join("7.seg"), b"named by the previous MANIFEST, say").unwrap();
        crate::seam::fail_next(crate::seam::Step::Sync, &dir.0.join("MANIFEST"));
        assert!(Collection::open(&dir.0).is_err(), "an open that can't make its MANIFEST durable fails");
        assert!(dir.0.join("7.seg").exists(), "and removes nothing");
        drop(Collection::open(&dir.0).unwrap());
        assert!(!dir.0.join("7.seg").exists(), "the next open removes the leftover");
    }

    #[test]
    fn a_directory_without_a_manifest_is_refused_whatever_else_it_holds() {
        // An unlocked file named LOCK proves nothing about whose files sit next to it: a host's,
        // or those an older version left when it opened a collection and never committed.
        let dir = TempPath::new("lock-no-manifest");
        fs::create_dir_all(&dir.0).unwrap();
        fs::write(dir.0.join("LOCK"), b"").unwrap();
        crate::Index::build(&["a b"]).save(dir.0.join("0.seg")).unwrap();
        fs::write(dir.0.join("1.del"), b"a host's file").unwrap();
        fs::write(dir.0.join("2.seg.tmp"), b"a host's file").unwrap();
        let before = entries(&dir.0);
        let e = Collection::open(&dir.0).err().expect("refused");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(entries(&dir.0), before, "nothing in the directory is removed, changed or added");
    }

    #[test]
    fn a_fresh_directory_is_a_collection_from_its_first_open() {
        let dir = TempPath::new("fresh");
        let c = Collection::open(&dir.0).unwrap();
        // Its MANIFEST (the on-disk format's commit point) exists before any commit, so a later
        // open can tell this directory's leftovers from a host's files.
        assert!(dir.0.join("MANIFEST").is_file(), "a MANIFEST from the first open: {:?}", entries(&dir.0).keys());
        assert!(c.is_empty());
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        c.add("alpha beta").unwrap();
        c.commit().unwrap();
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!((c.len(), c.count(&Query::words(&["alpha"], false)).unwrap()), (1, 1));
    }

    #[test]
    fn a_crash_before_the_first_commit_keeps_the_directory_a_collection() {
        // The first commit writes its segment and fails before its MANIFEST, and the process
        // ends. Whether or not LOCK survives (an operator may remove a stale one), the reopen
        // takes the segment for its own leftover and removes it, and keeps the host's file.
        for lock_survives in [true, false] {
            let dir = TempPath::new("first-commit-crash");
            let c = Collection::open(&dir.0).unwrap();
            fs::write(dir.0.join("notes.txt"), b"a host's file").unwrap();
            c.add("alpha").unwrap();
            fs::create_dir(dir.0.join("MANIFEST.tmp")).unwrap(); // the MANIFEST can't be replaced
            assert!(c.commit().is_err());
            drop(c);
            fs::remove_dir(dir.0.join("MANIFEST.tmp")).unwrap();
            assert!(dir.0.join("0.seg").is_file(), "the failed commit left its segment");
            if !lock_survives {
                fs::remove_file(dir.0.join("LOCK")).unwrap();
            }
            let c = Collection::open(&dir.0).unwrap_or_else(|e| panic!("lock_survives {lock_survives}: {e}"));
            assert!(c.is_empty() && !dir.0.join("0.seg").exists(), "the leftover is removed");
            assert_eq!(fs::read(dir.0.join("notes.txt")).unwrap(), b"a host's file");
            assert_eq!(c.add("beta").unwrap(), 0, "uncommitted ids are reused");
            c.commit().unwrap();
            assert_eq!(c.count(&Query::words(&["beta"], false)).unwrap(), 1);
        }
    }

    #[test]
    fn an_error_after_the_commit_point_is_not_the_commit_s() {
        // A leftover the collection can't remove (here a directory where one of its files would be)
        // fails neither the commit that made it unreferenced nor later opens.
        let dir = TempPath::new("after-commit");
        let c = Collection::open(&dir.0).unwrap();
        c.add("alpha").unwrap();
        c.commit().unwrap();
        fs::create_dir(dir.0.join("77.seg")).unwrap();
        c.add("beta").unwrap();
        c.commit().unwrap();
        drop(c);
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!(c.len(), 2);
        c.verify().unwrap();
    }

    #[test]
    fn a_crash_before_the_manifest_leaves_the_last_commit() {
        let dir = TempPath::new("crash");
        let c = Collection::open(&dir.0).unwrap();
        c.add("a b").unwrap();
        c.commit().unwrap();
        c.add("a c").unwrap();
        c.commit().unwrap();
        drop(c);
        // Simulate a crash mid-commit: a later segment and a temp file exist, the MANIFEST doesn't name them.
        fs::write(dir.0.join("99.seg"), b"partial").unwrap();
        fs::write(dir.0.join("MANIFEST.tmp"), b"partial").unwrap();
        let c = Collection::open(&dir.0).unwrap();
        assert_eq!(c.count(&Query::words(&["a"], false)).unwrap(), 2);
        assert!(!dir.0.join("99.seg").exists() && !dir.0.join("MANIFEST.tmp").exists());
    }

    #[test]
    fn collection_shrinking_commits_stay_logarithmic() {
        let dir = TempPath::new("shrinking");
        let c = Collection::open(&dir.0).unwrap();
        let mut rows = 0u64;
        for size in (1..=1000u64).rev() {
            for _ in 0..size {
                c.add("a b").unwrap();
            }
            c.commit().unwrap();
            rows += size;
            let segs = c.snapshot().len();
            assert!(segs as f64 <= 2.0 * (rows as f64).log2() + 2.0, "{segs} segments for {rows} rows");
        }
        assert_eq!(c.count(&Query::Term("a".into())).unwrap(), rows);
    }

    #[test]
    fn old_manifest_refused_as_incompatible() {
        let dir = TempPath::new("old-manifest");
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("MANIFEST"), "bitbm25-collection 1\nnext_id 0\nnext_file 0\n").unwrap();
        let e = Collection::open(&dir.0).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let Some(crate::Diagnostic::Incompatible(i)) = crate::diagnostic(&e) else { panic!("an Incompatible payload") };
        assert_eq!((i.what, i.found), ("collection", 1));
    }
}
