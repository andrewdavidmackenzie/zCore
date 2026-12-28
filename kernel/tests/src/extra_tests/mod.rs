//! Tests from other Fuchsia test binaries (not core-tests-standalone).
//!
//! These test suites exist in the Fuchsia tree but are compiled into
//! separate binaries (IOB tests, RSEQ tests, restricted-mode tests, etc.).
//! They are kept here for reference and future use.

mod address_tagging_tbi;
mod cpu_features;
mod exceptions_arch;
mod iob;
mod iob_shared_region;
mod process_shared;
mod restricted_mode;
mod rseq;
mod thread_extra;

/// Run all extra tests.
pub async fn run_all() {
    if crate::selected("address_tagging_tbi") {
        address_tagging_tbi::run_all();
    }
    if crate::selected("cpu_features") {
        cpu_features::run_all();
    }
    if crate::selected("iob") {
        iob::run_all();
    }
    if crate::selected("iob_shared_region") {
        iob_shared_region::run_all();
    }
    if crate::selected("restricted_mode") {
        restricted_mode::run_all();
    }
    if crate::selected("rseq") {
        rseq::run_all();
    }
    // Declared but previously never invoked (dead coverage).
    if crate::selected("exceptions_arch") {
        exceptions_arch::run_all();
    }
    if crate::selected("process_shared") {
        process_shared::run_all();
    }
    if crate::selected("thread_extra") {
        thread_extra::run_all().await;
    }

    // Syscall tests (need user-mode buffers)
    // Syscall-layer tests ported to petal user-mode binaries.
}
