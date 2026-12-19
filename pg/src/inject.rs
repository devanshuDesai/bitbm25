//! Postgres's injection points (17+), the first-party way to pause a backend at a named place in
//! a test. Without the `injection_points` feature they are nothing. Names are
//! `bitbm25-<operation>-<place>`.

#[cfg(feature = "injection_points")]
mod imp {
    use std::ffi::CStr;

    // Not in pgrx's bindings; declared as injection_point.h has it (17: name; 18: name, arg).
    #[cfg(feature = "pg17")]
    unsafe extern "C-unwind" {
        fn InjectionPointRun(name: *const std::ffi::c_char);
    }
    #[cfg(not(feature = "pg17"))]
    unsafe extern "C-unwind" {
        fn InjectionPointRun(name: *const std::ffi::c_char, arg: *mut std::ffi::c_void);
    }

    pub(super) fn run(name: &CStr) {
        // SAFETY: a NUL-terminated name; Postgres runs whatever is attached to it, which may wait
        // or raise an error, which the FFI guard turns into a Rust panic and back.
        unsafe {
            pgrx::pg_sys::ffi::pg_guard_ffi_boundary(|| {
                #[cfg(feature = "pg17")]
                InjectionPointRun(name.as_ptr());
                #[cfg(not(feature = "pg17"))]
                InjectionPointRun(name.as_ptr(), std::ptr::null_mut());
            })
        }
    }
}

/// Runs the injection point `name`, if one is attached. Measurement builds restart the merge
/// attempt's check-gap clock when it returns, so a deliberate park never counts as a gap.
#[allow(dead_code)]
pub(crate) fn injection_point(name: &std::ffi::CStr) {
    #[cfg(feature = "injection_points")]
    imp::run(name);
    #[cfg(not(feature = "injection_points"))]
    let _ = name;
    #[cfg(feature = "measure")]
    crate::measure::gap_restart();
}
