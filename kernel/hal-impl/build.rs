fn main() {
    // ZCORE_MAX_CPUS sets the maximum number of CPUs to use.
    // Also sizes per-CPU static arrays, so needs a finite default.
    // Default 256 allows up to 256 CPUs; actual count comes from
    // hardware discovery (ACPI / device tree / host parallelism)
    // capped at this value.
    let max_cpus: usize = std::env::var("ZCORE_MAX_CPUS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);

    println!("cargo:rustc-cfg=max_cpus=\"{max_cpus}\"");
    println!("cargo:rustc-env=MAX_CPUS={max_cpus}");
    println!("cargo:rerun-if-env-changed=ZCORE_MAX_CPUS");
    // ZCORE_CMDLINE is embedded at compile time via option_env!() in
    // arch-specific entry points. rerun-if-env-changed alone is NOT
    // enough: it re-runs this script, but if the emitted directives
    // are unchanged cargo keeps hal-impl "fresh" and option_env!
    // keeps the old value baked into the compiled rlib — every
    // kernel built after a cmdline change silently booted the stale
    // one (#1108: the zircon-hello gicv3 kernel lacked timer=virtual,
    // so it used the physical timer, which HVF traps as an
    // unhandled-sysreg storm). Emitting the value as rustc-env makes
    // it part of the crate fingerprint — a change forces a real
    // recompile — and matches the MAX_CPUS pattern above.
    println!("cargo:rerun-if-env-changed=ZCORE_CMDLINE");
    if let Ok(cmdline) = std::env::var("ZCORE_CMDLINE") {
        // Cargo build-script directives cannot carry newlines: the
        // text after the first newline would be parsed as a separate
        // directive and the embedded value would silently truncate.
        // Cmdline consumers split on whitespace, so normalize any
        // newline/tab to spaces (#1119 review).
        let normalized = cmdline.replace(['\n', '\r', '\t'], " ");
        println!("cargo:rustc-env=ZCORE_CMDLINE={normalized}");
    }

    // Track the linker script so that changes to section layout or
    // load addresses trigger a kernel rebuild.
    println!("cargo:rerun-if-env-changed=ZCORE_LINKER_SCRIPT");
    if let Ok(script) = std::env::var("ZCORE_LINKER_SCRIPT") {
        if !script.is_empty() {
            println!("cargo:rerun-if-changed={script}");
        }
    }
}
