//! `bitbm25.verify(index)`: reads every chain and the pending list from pages and checks them
//! (spec "Cache files").

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::page::chain::{copy_chain, read_chain, stamp_mismatch_error_in, ChainRef, ReadError};
use crate::page::manifest::read_manifest;
use crate::page::stamp::Kind;

pub(crate) fn corrupt(index: &PgRelation, what: &str, chain: &ChainRef, detail: String) -> ! {
    crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: {what} chain {} is corrupt", index.name(), chain.chain_id))
        .detail(detail)
        .hint("Run REINDEX INDEX on the index.")
        .raise()
}

/// A chain that doesn't read as its reference says: during recovery, or in a verify that began in
/// it, replay reusing its pages, a serialization failure to retry (`replica-page-reused`) as every
/// reader has it, since a standby can't tell reuse from damage; corruption on a primary.
fn unreadable(index: &PgRelation, what: &str, chain: &ChainRef, err: ReadError, began_in_recovery: bool) -> ! {
    // SAFETY: a plain read of the recovery state.
    if began_in_recovery || unsafe { pg_sys::RecoveryInProgress() } {
        stamp_mismatch_error_in(err, true)
    }
    corrupt(index, what, chain, err.summary())
}

/// A sink that only computes the CRC32 of what is written to it.
struct Crc(crc32fast::Hasher);
impl std::io::Write for Crc {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.update(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `deep`: the engine's `verify_deep` of each segment (every term re-encoded); else its `verify`
/// (checksums and layout). The rest is the same either way. On a standby a page that replay reused
/// meanwhile ends it (`unreadable`), where a query reads the index again (`reread::current`): each try
/// would read the whole index, and only the caller can tell reuse from a damaged page, by whether the
/// index changes between two runs.
pub(crate) fn verify(oid: pg_sys::Oid, deep: bool) {
    let index = crate::am::open_bitbm25_index(oid);
    verify_captured(&index, crate::page::meta::read_meta(&index), deep)
}

/// `verify` under a metapage already read (tests: one a promoted standby read in recovery).
pub(crate) fn verify_captured(index: &PgRelation, meta: crate::page::meta::Meta, deep: bool) {
    let capture = crate::pending::Capture::of(&meta);
    let m = read_manifest(index, &meta);
    // an index of another format is old, not damaged: reindex-required, as a query says, before
    // any checksum below (try_read_descriptor refuses another analysis version before the pending
    // list is read)
    crate::view::require_current_format(&m.segments);
    // the descriptor's chain, read and decoded (a bad stamp raises; a bad body is corrupt)
    let bytes = read_chain(index, &meta.schema, Kind::Schema, meta.blocks).unwrap_or_else(|err| unreadable(index, "schema", &meta.schema, err, capture.began_in_recovery));
    crate::descriptor::Descriptor::decode(bytes.as_ref(), &crate::row::key_types(index));
    // every pending record decoded strictly (a bad stamp, CRC or body raises), each analyzed
    // section validated whole
    let desc = crate::descriptor::try_read_descriptor(index, &meta).unwrap_or_else(|err| unreadable(index, "schema", &meta.schema, *err, capture.began_in_recovery));
    let rows = crate::pending::read_pending_under(index, &meta.pending, &desc, capture).unwrap_or_else(|err| stamp_mismatch_error_in(*err, capture.began_in_recovery));
    crate::pending::check_sections(index, &desc, &rows);
    for e in &m.segments {
        // the pages' bytes, streamed through a CRC (a segment can be larger than memory)
        let mut crc = Crc(crc32fast::Hasher::new());
        match copy_chain(index, &e.chain, Kind::Segment, meta.blocks, &mut crc) {
            Ok(_) => {}
            Err(err) => unreadable(index, "segment", &e.chain, err, capture.began_in_recovery),
        }
        if crc.0.finalize() != e.header_crc {
            corrupt(index, "segment", &e.chain, "its bytes differ from what was written (CRC)".into());
        }
        // the cache file: the same bytes (built from the pages now if there is none), and the
        // engine's own checks of the segment, on the mapped file
        let path = crate::cache::segment_path(index, meta.incarnation, e);
        match crate::cache::file_crc(&path) {
            Some(Ok(crc)) if crc != e.header_crc => {
                crate::diag::Diag::new("index-corrupted", PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: a cache file is corrupt", index.name())).detail_log(path.display().to_string()).hint("Run REINDEX INDEX on the index; the server log names the file.").raise();
            }
            Some(Err(err)) => crate::diag::raise_io(&format!("read {}", path.display()), err),
            _ => {}
        }
        let seg = crate::cache::ensure(index, meta.incarnation, meta.blocks, e, crate::cache::Build::WaitForBuilder).unwrap_or_else(|err| stamp_mismatch_error_in(*err, capture.began_in_recovery));
        let checked = if deep { seg.verify_deep() } else { seg.verify() };
        checked.unwrap_or_else(|err| corrupt(index, "segment", &e.chain, err.to_string()));
        if let Some(c) = e.exclusion {
            let b = read_chain(index, &c, Kind::Exclusion, meta.blocks).unwrap_or_else(|err| unreadable(index, "exclusion", &c, err, capture.began_in_recovery));
            if crc32fast::hash(b.as_ref()) != e.exclusion_crc {
                corrupt(index, "exclusion", &c, "its bytes differ from what was written (CRC)".into());
            }
            // another exclusion format is old too, as the query's view raises it
            seg.exclusion_from_bytes(b.as_ref()).unwrap_or_else(|err| match bitbm25::diagnostic(&err) {
                Some(bitbm25::Diagnostic::Incompatible(_)) => crate::diag::raise_engine(err, crate::diag::EngineAt::Other),
                _ => corrupt(index, "exclusion", &c, err.to_string()),
            });
        }
    }
}
