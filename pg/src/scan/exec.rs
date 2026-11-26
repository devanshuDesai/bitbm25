//! Execution of the custom scan (Task 18). For now, planning only: executing errors.

use pgrx::prelude::*;

pub(crate) static mut EXEC_METHODS: pg_sys::CustomExecMethods = pg_sys::CustomExecMethods {
    CustomName: c"bitbm25".as_ptr(),
    BeginCustomScan: Some(begin),
    ExecCustomScan: Some(exec),
    EndCustomScan: Some(end),
    ReScanCustomScan: Some(rescan),
    MarkPosCustomScan: None,
    RestrPosCustomScan: None,
    EstimateDSMCustomScan: None,
    InitializeDSMCustomScan: None,
    ReInitializeDSMCustomScan: None,
    InitializeWorkerCustomScan: None,
    ShutdownCustomScan: None,
    ExplainCustomScan: Some(crate::scan::plan::explain),
};

#[pg_guard]
unsafe extern "C-unwind" fn begin(_node: *mut pg_sys::CustomScanState, _estate: *mut pg_sys::EState, _eflags: std::ffi::c_int) {}

#[pg_guard]
unsafe extern "C-unwind" fn exec(_node: *mut pg_sys::CustomScanState) -> *mut pg_sys::TupleTableSlot {
    error!("the bitbm25 scan is not implemented yet")
}

#[pg_guard]
unsafe extern "C-unwind" fn end(_node: *mut pg_sys::CustomScanState) {}

#[pg_guard]
unsafe extern "C-unwind" fn rescan(_node: *mut pg_sys::CustomScanState) {}
