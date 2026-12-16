//! The pending list's test helpers (features `pg_test` and `injection_points`): reading its
//! records' heads, bodies and places, rewriting one, and linking a record of any head.

use super::*;

/// The index's pending rows as the metapage gives them now (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn pending_rows(index: &PgRelation) -> Vec<PendingRow> {
    let meta = read_meta(index);
    read_pending_under(index, &meta.pending, &crate::descriptor::read_descriptor(index, &meta), Capture::of(&meta))
}

/// A record's head, as the list holds it (tests: `heads`).
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct HeadInfo {
    pub(crate) kind: RecordKind,
    pub(crate) len: u32,
    pub(crate) paths: u32,
    pub(crate) overflow: bool,
    /// An overflow record's chain.
    pub(crate) chain: Option<ChainRef>,
    /// The record's bytes on its page.
    pub(crate) stored: usize,
}

/// The heads of the records between the metapage's head and tail, parsed only: no CRC, no
/// overflow chain read (tests).
pub(crate) fn heads(index: &PgRelation) -> Vec<HeadInfo> {
    let meta = read_meta(index);
    let mut out = Vec::new();
    walk_records(index, &meta.pending, meta.blocks, |_, _, head, stored, _| {
        let chain = head.overflow.then(|| overflow_ref(&head, stored));
        out.push(HeadInfo { kind: head.kind, len: head.len, paths: head.schema.paths, overflow: head.overflow, chain, stored: HEAD + head.stored() + 4 });
    });
    out
}

/// The bodies of the records between the metapage's head and tail, CRCs and chains checked, not
/// decoded (tests).
pub(crate) fn bodies(index: &PgRelation) -> Vec<Vec<u8>> {
    let meta = read_meta(index);
    scan(index, &meta.pending, meta.blocks).rows.into_iter().map(|r| r.1).collect()
}

/// Every record between the metapage's head and tail as (page, offset into its data, record
/// bytes), CRCs unchecked (tests: rewriting one).
pub(crate) fn record_places(index: &PgRelation) -> Vec<(pg_sys::BlockNumber, usize, usize)> {
    let meta = read_meta(index);
    let mut out = Vec::new();
    walk_records(index, &meta.pending, meta.blocks, |block, offset, _, _, whole| out.push((block, offset, whole.len())));
    out
}

/// The overflow chains of the records between `r`'s head and tail (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn overflow_chains(index: &PgRelation, r: &PendingRef) -> Vec<ChainRef> {
    scan(index, r, read_meta(index).blocks).overflow
}

/// Every page the list between `r`'s head and tail is on: its own pages, the tail's too, and each
/// long body's chain (no walk reads at or past `blocks`; tests).
pub(crate) fn pages(index: &PgRelation, r: &PendingRef, blocks: u32) -> Vec<pg_sys::BlockNumber> {
    let s = scan(index, r, blocks);
    let mut pages = s.pages;
    pages.extend((r.tail.block != 0).then_some(r.tail.block));
    pages.extend(s.overflow.iter().flat_map(|c| crate::page::manifest::chain_pages(index, c, Kind::Overflow, blocks)));
    pages
}

/// Rewrites inline record `n` (in list order) with `body` in its place: its head's length set,
/// its CRC recomputed, the records after it on its page moved, and the page's `pd_lower`, the
/// tail's offset (on the tail page) and the list's body bytes adjusted, in one Generic WAL record
/// (tests: a record of any shape).
pub(crate) fn rewrite_body(index: &PgRelation, n: usize, body: &[u8]) {
    let places = record_places(index);
    let Some(&(block, offset, len)) = places.get(n) else { panic!("the list holds {} records, not {}", places.len(), n + 1) };
    let rel = index.as_ptr();
    let meta_buf = Buf::read(rel, 0, pg_sys::BUFFER_LOCK_EXCLUSIVE);
    let b = Buf::read(rel, block, pg_sys::BUFFER_LOCK_EXCLUSIVE);
    // SAFETY: the metapage and the record's page, locked exclusively, changed through Generic
    // WAL's copies; the record's place was found by walking the list.
    unsafe {
        let mut m = meta::get(meta_buf.page());
        let data = page_data(b.page()).to_vec();
        let old = &data[offset..offset + len];
        let mut head = Head::parse(old[..HEAD].try_into().expect("a head"));
        assert!(!head.overflow, "only an inline record is rewritten");
        let old_len = head.len as usize;
        head.len = body.len() as u32;
        let mut record = Vec::with_capacity(HEAD + body.len() + 4);
        head.encode(&mut record);
        record.extend_from_slice(body);
        record.extend_from_slice(&crc32fast::hash(&record).to_le_bytes());
        let mut page = data[..offset].to_vec();
        page.extend_from_slice(&record);
        page.extend_from_slice(&data[offset + len..]);
        assert!(page.len() <= CAPACITY, "the rewritten record leaves its page");
        if block == m.pending.tail.block {
            m.pending.tail.offset = page.len() as u16;
        }
        m.pending.bytes = (m.pending.bytes + body.len() as u64).saturating_sub(old_len as u64);
        let s = stamp::get(b.page()).expect("a pending page");
        let bytes = meta::bytes_of(&m);
        let state = pg_sys::GenericXLogStart(rel);
        meta::put(pg_sys::GenericXLogRegisterBuffer(state, meta_buf.buf, 0).cast(), &bytes);
        let p = pg_sys::GenericXLogRegisterBuffer(state, b.buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32).cast::<u8>();
        format_page(p, &page, s);
        pg_sys::GenericXLogFinish(state);
    }
    crate::view::forget(index);
}

/// Links a record with a head of these raw fields (tests: W0-era and malformed heads). With the
/// overflow bit set in `len_field`, `bytes` is written as an overflow chain whose reference
/// declares `chain_pages` pages; otherwise `bytes` is the inline body, whatever `len_field` says.
pub(crate) fn append_head(index: &PgRelation, len_field: u32, paths_field: u32, bytes: &[u8], chain_pages: u32) -> PendingRef {
    let desc = crate::descriptor::read_descriptor(index, &read_meta(index));
    let mut entry = Vec::with_capacity(HEAD + bytes.len() + 4);
    entry.extend_from_slice(&1u64.to_le_bytes()); // the row at (0,1)
    entry.extend_from_slice(&desc.id().base.to_le_bytes());
    entry.extend_from_slice(&paths_field.to_le_bytes());
    entry.extend_from_slice(&len_field.to_le_bytes());
    let mut claimed = None;
    if len_field & OVERFLOW != 0 {
        let (chain, crc, claim) = write_overflow(index, bytes);
        entry.extend_from_slice(&chain.first.to_le_bytes());
        entry.extend_from_slice(&chain.chain_id.to_le_bytes());
        entry.extend_from_slice(&chain_pages.to_le_bytes());
        entry.extend_from_slice(&crc.to_le_bytes());
        claimed = Some(claim);
    } else {
        entry.extend_from_slice(bytes);
    }
    entry.extend_from_slice(&crc32fast::hash(&entry).to_le_bytes());
    let after = link(index, &entry, bytes.len() as u64, claimed);
    crate::view::forget(index);
    after
}
