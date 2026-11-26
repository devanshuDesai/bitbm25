//! `bitbm25.verify(index)`: reads every chain from pages and checks it (spec "Cache files").

use pgrx::prelude::*;
use pgrx::PgRelation;

use crate::page::chain::{read_chain, ChainRef};
use crate::page::manifest::read_manifest;
use crate::page::meta::read_meta;
use crate::page::stamp::Kind;

fn corrupt(index: &PgRelation, what: &str, chain: &ChainRef, detail: String) -> ! {
    ereport!(ERROR, PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: {what} chain {} is corrupt", index.name(), chain.chain_id), detail);
    unreachable!()
}

pub(crate) fn verify(oid: pg_sys::Oid) {
    // SAFETY: an index the caller names; AccessShareLock, as a read.
    let index = unsafe { PgRelation::with_lock(oid, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
    let meta = read_meta(&index);
    let m = read_manifest(&index, &meta);
    for e in &m.segments {
        let bytes = read_chain(&index, &e.chain, Kind::Segment).unwrap_or_else(|err| corrupt(&index, "segment", &e.chain, format!("{err:?}")));
        if crc32fast::hash(bytes.as_ref()) != e.header_crc {
            corrupt(&index, "segment", &e.chain, "its bytes differ from what was written (CRC)".into());
        }
        let path = crate::cache::segment_path(&index, meta.incarnation, e);
        match crate::cache::file_crc(&path) {
            Some(Ok(crc)) if crc != e.header_crc => {
                ereport!(ERROR, PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, format!("bitbm25 index {}: cache file {} is corrupt", index.name(), path.display()));
            }
            Some(Err(err)) => error!("could not read {}: {err}", path.display()),
            _ => {}
        }
        let seg = bitbm25::Segment::from_bytes(std::sync::Arc::new(bytes)).unwrap_or_else(|err| corrupt(&index, "segment", &e.chain, err.to_string()));
        seg.verify().unwrap_or_else(|err| corrupt(&index, "segment", &e.chain, err.to_string()));
        if let Some(c) = e.exclusion {
            let b = read_chain(&index, &c, Kind::Exclusion).unwrap_or_else(|err| corrupt(&index, "exclusion", &c, format!("{err:?}")));
            if crc32fast::hash(b.as_ref()) != e.exclusion_crc {
                corrupt(&index, "exclusion", &c, "its bytes differ from what was written (CRC)".into());
            }
            seg.exclusion_from_bytes(b.as_ref()).unwrap_or_else(|err| corrupt(&index, "exclusion", &c, err.to_string()));
        }
    }
}
