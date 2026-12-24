//! The pending list's test helpers (features `pg_test` and `injection_points`): reading its
//! records' heads, bodies and places, rewriting one, and linking a record of any head.

use super::*;

/// The index's pending rows as the metapage gives them now (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn pending_rows(index: &PgRelation) -> Vec<PendingRow> {
    let (meta, capture) = Capture::read(index);
    read_pending_under(index, &meta.pending, &crate::descriptor::read_descriptor(index, &meta), capture).unwrap_or_else(|e| stamp_mismatch_error(*e))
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
    let push = |_, _, head: Head, stored: &[u8], _: &[u8]| {
        let chain = head.overflow.then(|| overflow_ref(&head, stored));
        out.push(HeadInfo { kind: head.kind, len: head.len, paths: head.schema.paths, overflow: head.overflow, chain, stored: HEAD + head.stored() + 4 });
        Ok(())
    };
    walk_records(index, &meta.pending, meta.blocks, |_| (), push).unwrap_or_else(|e| stamp_mismatch_error(*e));
    out
}

/// The bodies of the records between the metapage's head and tail, CRCs and chains checked, not
/// decoded (tests).
pub(crate) fn bodies(index: &PgRelation) -> Vec<Vec<u8>> {
    let meta = read_meta(index);
    scan(index, &meta.pending, meta.blocks).unwrap_or_else(|e| stamp_mismatch_error(*e)).rows.into_iter().map(|r| r.1).collect()
}

/// Every record between the metapage's head and tail as (page, offset into its data, record
/// bytes), CRCs unchecked (tests: rewriting one).
pub(crate) fn record_places(index: &PgRelation) -> Vec<(pg_sys::BlockNumber, usize, usize)> {
    let meta = read_meta(index);
    let mut out = Vec::new();
    let push = |block, offset, _: Head, _: &[u8], whole: &[u8]| {
        out.push((block, offset, whole.len()));
        Ok(())
    };
    walk_records(index, &meta.pending, meta.blocks, |_| (), push).unwrap_or_else(|e| stamp_mismatch_error(*e));
    out
}

/// The overflow chains of the records between `r`'s head and tail (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn overflow_chains(index: &PgRelation, r: &PendingRef) -> Vec<ChainRef> {
    scan(index, r, read_meta(index).blocks).unwrap_or_else(|e| stamp_mismatch_error(*e)).overflow
}


/// Rewrites inline record `n` (in list order) with `body` in its place: its head's length set,
/// its CRC recomputed, the records after it on its page moved, and the page's `pd_lower`, the
/// tail's offset (on the tail page) and the list's body bytes adjusted, in one Generic WAL record
/// (tests: a record of any shape).
pub(crate) fn rewrite_body(index: &PgRelation, n: usize, body: &[u8]) {
    let places = record_places(index);
    let Some(&(block, offset, len)) = places.get(n) else { panic!("the list holds {} records, not {}", places.len(), n + 1) };
    let rel = index.as_ptr();
    let meta_buf = Buf::read(rel, 0, Lock::Exclusive);
    let b = Buf::read(rel, block, Lock::Exclusive);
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
        record.extend_from_slice(&head.bytes());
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

/// A record's head bytes (tests).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) const RECORD_HEAD: usize = HEAD;

/// The raw record of `row`, in a buffer made for it as `append` makes the backend's first.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn raw_record(index: &PgRelation, row: &OwnedRow) -> Vec<u8> {
    let mut buf = Vec::new();
    raw_entry(index, crate::ids::unpack(1), row, body_limit(), &mut buf);
    buf
}

/// An analyzed record of `row` around `section`, built as `append` builds one in the record
/// buffer (`start_analyzed`, the section written in place within its room, `finish_analyzed`)
/// under a body limit of `limit`: the buffer, where the record starts in it and the slot's width;
/// or why there is none (tests: the length varint's slot at its width edges).
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn frame_analyzed(section: &[u8], row: &OwnedRow, limit: usize) -> Result<(Vec<u8>, usize, usize), String> {
    let mut buf = Vec::new();
    let values_len = row.values_len();
    let slot = start_analyzed(&mut buf, limit);
    let mut out = bitbm25::BoundedBuf::from_vec(buf, HEAD + slot + section_room(limit, values_len));
    out.extend(section).map_err(|e| e.to_string())?;
    let mut buf = out.into_inner();
    match finish_analyzed(&mut buf, slot, row, values_len, limit) {
        Ok(at) => Ok((buf, at, slot)),
        Err(NoRecord::TooLarge(what)) => Err(what),
        Err(NoRecord::Refused(e)) => Err(e.to_string()),
    }
}
