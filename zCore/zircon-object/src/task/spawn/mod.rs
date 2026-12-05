//! Process spawning from ELF binaries.
//!
//! Provides a reusable `spawn_process` function that creates a Zircon
//! process from raw ELF data. Used by:
//! - `zircon-loader` for Zircon init and rootfs programs
//! - `linux-syscall` for cross-flavour execve (Linux -> Zircon)
//!
//! The `SpawnConfig` is created by `zircon-loader` (which owns the vDSO
//! and thread_fn) and can be registered globally via `set_spawn_config`
//! so that `linux-syscall` can spawn Zircon processes without depending
//! on `zircon-loader` directly.
//!
//! ## Module structure
//!
//! - `mod.rs` (this file): Core process spawning, config registration,
//!   cross-flavour dispatch.
//! - `loader_service.rs`: Fuchsia `fuchsia.ldsvc/Loader` FIDL service
//!   for dynamically-linked binaries. Only compiled with the
//!   `dynamic-linking` feature.
//! - `vdso_plt.rs`: Eager vDSO PLT resolution for `ld.so.1`. Only
//!   compiled with the `dynamic-linking` feature.

#[cfg(feature = "dynamic-linking")]
mod loader_service;
#[cfg(feature = "dynamic-linking")]
pub mod vdso_plt;

use alloc::format;
use alloc::sync::Arc;
use spin::Once;

use super::{Job, Process, Thread};
use crate::ipc::Channel;
use crate::object::KernelObject;
use crate::object::{Handle, Rights};
use crate::vm::{MMUFlags, VmObject, VmarFlags, PAGE_SIZE};
use hal_impl::mem::PhysFrame;

/// Global spawn config, set once at kernel init by `zircon-loader`.
/// Allows `linux-syscall` to spawn Zircon processes without a direct
/// dependency on `zircon-loader`.
static GLOBAL_SPAWN_CONFIG: Once<SpawnConfig> = Once::new();

/// Function type for reading a file from the rootfs.
type RootfsReadFn = fn(&str) -> Option<alloc::vec::Vec<u8>>;

/// Callback to read a file from the rootfs.
/// Registered at boot by the kernel.
static ROOTFS_READ_FN: Once<RootfsReadFn> = Once::new();

/// Register the rootfs file reader.
pub fn set_rootfs_reader(f: fn(&str) -> Option<alloc::vec::Vec<u8>>) {
    ROOTFS_READ_FN.call_once(|| f);
}

/// Read a file from the rootfs.
pub fn read_rootfs_file(path: &str) -> Option<alloc::vec::Vec<u8>> {
    ROOTFS_READ_FN.get().and_then(|f| f(path))
}

/// Register the global Zircon spawn configuration.
/// Called once at kernel init by `zircon-loader`.
pub fn set_spawn_config(config: SpawnConfig) {
    GLOBAL_SPAWN_CONFIG.call_once(|| config);
}

/// Function type for spawning a Linux process from ELF data.
/// Takes (elf_data, args) and returns the process.
/// args[0] is the program path.
#[cfg(feature = "linux")]
type LinuxSpawnFn = fn(&[u8], &[&str]) -> crate::ZxResult<Arc<Process>>;

/// Global Linux spawn function, registered at boot when the linux
/// feature is enabled. Allows Zircon syscalls to spawn Linux processes.
#[cfg(feature = "linux")]
static LINUX_SPAWN_FN: Once<LinuxSpawnFn> = Once::new();

/// Register the Linux spawn function.
#[cfg(feature = "linux")]
pub fn set_linux_spawn_fn(f: LinuxSpawnFn) {
    LINUX_SPAWN_FN.call_once(|| f);
}

/// Spawn a Linux process from ELF data with a single path argument.
/// Returns None if no Linux spawn function has been registered
/// (or if the `linux` feature is not enabled).
#[cfg(feature = "linux")]
pub fn spawn_linux(elf_data: &[u8], path: &str) -> Option<crate::ZxResult<Arc<Process>>> {
    LINUX_SPAWN_FN.get().map(|f| f(elf_data, &[path]))
}

/// Spawn a Linux process -- stub when linux feature is disabled.
#[cfg(not(feature = "linux"))]
pub fn spawn_linux(_elf_data: &[u8], _path: &str) -> Option<crate::ZxResult<Arc<Process>>> {
    None
}

/// Spawn a Linux process with explicit arguments.
#[cfg(feature = "linux")]
pub fn spawn_linux_with_args(
    elf_data: &[u8],
    _path: &str,
    args: &[&str],
) -> Option<crate::ZxResult<Arc<Process>>> {
    LINUX_SPAWN_FN.get().map(|f| f(elf_data, args))
}

/// Spawn a Linux process with args -- stub when linux feature is disabled.
#[cfg(not(feature = "linux"))]
pub fn spawn_linux_with_args(
    _elf_data: &[u8],
    _path: &str,
    _args: &[&str],
) -> Option<crate::ZxResult<Arc<Process>>> {
    None
}

/// Spawn a process by flavour -- unified dispatch.
///
/// Detects the flavour and delegates to the appropriate spawn function.
/// Returns an error if the flavour's spawn function is not registered
/// (e.g. Linux flavour when `linux` feature is not compiled in).
pub fn spawn_by_flavour(
    flavour: super::Flavour,
    job: &Arc<Job>,
    path: &str,
    elf_data: &[u8],
) -> crate::ZxResult<Arc<Process>> {
    match flavour {
        super::Flavour::Zircon => {
            spawn_zircon(job, path, elf_data).unwrap_or_else(|| Err(crate::ZxError::BAD_STATE))
        }
        super::Flavour::Linux => {
            spawn_linux(elf_data, path).unwrap_or_else(|| Err(crate::ZxError::NOT_SUPPORTED))
        }
        super::Flavour::Wasi => {
            // WASI binaries need an interpreter. Spawn the interpreter
            // as a Linux process with the .wasm path as an argument.
            spawn_wasi_via_interpreter(path)
        }
    }
}

/// Spawn a WASI binary via the `/bin/wasi-runner` interpreter.
///
/// Reads the interpreter from rootfs, spawns it as a Linux process
/// with argv = `["/bin/wasi-runner", path]`.
fn spawn_wasi_via_interpreter(wasm_path: &str) -> crate::ZxResult<Arc<Process>> {
    const INTERPRETER: &str = "/bin/wasi-runner";
    let interp_data = read_rootfs_file(INTERPRETER).ok_or(crate::ZxError::NOT_FOUND)?;
    // Spawn the interpreter with the wasm path as an argument.
    // The spawn function sets argv[0] = path, so we encode both
    // the interpreter and wasm path in the args string.
    spawn_linux_with_args(&interp_data, INTERPRETER, &[INTERPRETER, wasm_path])
        .unwrap_or_else(|| Err(crate::ZxError::NOT_SUPPORTED))
}

/// Spawn a Zircon process using the globally registered config.
/// Returns `None` if no config has been registered.
pub fn spawn_zircon(
    job: &Arc<Job>,
    name: &str,
    elf_data: &[u8],
) -> Option<crate::ZxResult<Arc<Process>>> {
    GLOBAL_SPAWN_CONFIG
        .get()
        .map(|config| spawn_process(job, name, elf_data, config))
}

/// Configuration for spawning a process.
pub struct SpawnConfig {
    /// vDSO VMO (code + data pages).
    pub vdso_vmo: Arc<VmObject>,
    /// Size of vDSO code region (bytes before the data page).
    pub vdso_code_size: usize,
    /// Number of stack pages to allocate.
    pub stack_pages: usize,
    /// Thread function for the new process's threads.
    pub thread_fn: crate::task::thread::ThreadFn,
    /// Extra argv entries (appended after argv[0] = program name).
    pub extra_args: alloc::vec::Vec<alloc::string::String>,
    /// argv[0] override: the program name/path as invoked (Fuchsia
    /// semantics — launchers pass the resolved program path). When
    /// empty, the process `name` is used.
    pub argv0: alloc::string::String,
}

/// Spawn a new Zircon process from raw ELF data.
///
/// Creates a process under `job`, loads the ELF, maps the vDSO,
/// allocates a stack, creates a bootstrap channel, and starts
/// execution. Returns the new process.
///
/// If the ELF has a `PT_INTERP` header (dynamically linked) and the
/// `dynamic-linking` feature is enabled, the interpreter (e.g.,
/// `ld.so.1`) is loaded from the rootfs instead. The original program
/// is passed as a VMO handle on the bootstrap channel so the dynamic
/// linker can load it.
///
/// The process entry point receives `(startup_handle, vdso_base)`
/// per the Zircon process startup protocol.
pub fn spawn_process(
    job: &Arc<Job>,
    name: &str,
    elf_data: &[u8],
    config: &SpawnConfig,
) -> crate::ZxResult<Arc<Process>> {
    use crate::util::elf_loader::*;
    use xmas_elf::program::Type;
    use xmas_elf::ElfFile;

    // Check for PT_INTERP (dynamic linking).
    let elf_check = ElfFile::new(elf_data).map_err(|_| crate::ZxError::INVALID_ARGS)?;

    // Detect and load the dynamic linker (PT_INTERP), if present.
    #[cfg(feature = "dynamic-linking")]
    let interp_data = {
        let interp_path = elf_check
            .get_interpreter()
            .ok()
            .map(alloc::string::String::from);
        if let Some(ref path) = interp_path {
            info!(
                "spawn_process: ELF has PT_INTERP '{}', loading interpreter",
                path
            );
            let data = read_rootfs_file(path)
                .or_else(|| read_rootfs_file(&format!("/lib/{}", path)))
                .ok_or_else(|| {
                    warn!("spawn_process: interpreter '{}' not found in rootfs", path);
                    crate::ZxError::NOT_FOUND
                })?;
            Some(data)
        } else {
            None
        }
    };
    #[cfg(not(feature = "dynamic-linking"))]
    let interp_data: Option<alloc::vec::Vec<u8>> = {
        // Warn if the binary requires dynamic linking but the feature is disabled.
        if elf_check.get_interpreter().is_ok() {
            warn!(
                "spawn_process: ELF has PT_INTERP but dynamic-linking feature is disabled; \
                 loading as static binary"
            );
        }
        None
    };

    let has_interp = interp_data.is_some();
    let load_data = interp_data.as_deref().unwrap_or(elf_data);
    let elf = ElfFile::new(load_data).map_err(|_| crate::ZxError::INVALID_ARGS)?;

    let proc = Process::create(job, name)?;
    let thread = Thread::create(&proc, &format!("{}-main", name))?;
    let vmar = proc.vmar();

    let size = elf.load_segment_size();

    // Fixed-base (non-PIE) static executables — e.g. petal programs,
    // linked at USER_ASPACE_BASE — contain absolute addresses and have
    // no relocations: they must be mapped AT their link base. userstart's
    // loader relies on the same convention (the first allocation of an
    // empty process VMAR is the link base).
    //
    // PIE executables (elf_base == 0) are position-independent: the
    // vDSO is mapped first at the low end of the address space and the
    // image is placed at a 1 MiB offset, then relocations are applied.
    let elf_base = {
        let min_vaddr = elf
            .program_iter()
            .filter(|ph| ph.get_type().ok() == Some(Type::Load))
            .map(|ph| ph.virtual_addr())
            .min()
            .unwrap_or(0) as usize;
        min_vaddr & !(PAGE_SIZE - 1)
    };
    let fixed_base = !has_interp && elf_base != 0;

    let (image_vmar, entry, vdso_code_addr) = if fixed_base {
        // Place the image VMAR at the ELF's link base (before the vDSO,
        // so the low addresses the code references belong to the image),
        // and map segments at (vaddr - elf_base) within it.
        let Some(offset) = elf_base.checked_sub(vmar.addr()) else {
            return Err(crate::ZxError::INVALID_ARGS);
        };
        let span = size.saturating_sub(elf_base);
        let image_vmar = vmar.allocate(
            Some(offset),
            span,
            VmarFlags::CAN_MAP_RXW | VmarFlags::CAN_MAP_SPECIFIC,
            PAGE_SIZE,
        )?;
        image_vmar.load_from_elf_rebased(&elf, elf_base)?;
        // No relocations to apply: a fixed-base executable has none.
        let entry = image_vmar.addr() as usize + (elf.header.pt2.entry_point() as usize - elf_base);
        // Map the vDSO after the image (first fit lands above it).
        let vdso_flags = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
        let vdso_code_addr = vmar.map(
            None,
            config.vdso_vmo.clone(),
            0,
            config.vdso_code_size,
            vdso_flags,
        )?;
        // No vdso_code_range here: fixed_base implies a static binary
        // (petal) whose raw syscalls are legitimate — see the comment
        // in the PIE branch below.
        (image_vmar, entry, vdso_code_addr)
    } else {
        // vDSO: map FIRST so it's at a low address that ld.so.1's unmap
        // of the image range won't reach. ld.so.1 unmaps the entire image
        // region when re-mapping shared libraries, which would destroy the
        // vDSO mapping if it was adjacent to the image.
        let vdso_flags = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
        let vdso_code_addr = vmar.map(
            None,
            config.vdso_vmo.clone(),
            0,
            config.vdso_code_size,
            vdso_flags,
        )?;
        // Record the vDSO code range so the kernel can verify syscalls
        // come from the vDSO (BAD_SYSCALL policy check —
        // Threads.BadSyscallCaller). Only for dynamically-linked
        // processes: they use the vDSO as their syscall gateway.
        // Static binaries (petal, busybox) issue raw syscalls
        // legitimately — recording the range would reject everyone
        // of their syscalls once an exception channel exists.
        if has_interp {
            proc.set_vdso_code_range(vdso_code_addr, config.vdso_code_size);
        }

        // Avoid allocating at vaddr 0: PIE binaries like ld.so.1 have PT_LOAD
        // starting at vaddr 0, and loading at base 0 causes fsbase=0 to alias
        // the ELF header, corrupting TLS accesses via %fs:0.
        let min_offset = if elf.header.pt2.entry_point() < size as u64 {
            Some(0x10_0000) // 1 MiB minimum offset for PIE/shared objects
        } else {
            None // Statically-linked at a fixed address
        };
        let image_vmar = vmar.allocate(
            min_offset,
            size,
            VmarFlags::CAN_MAP_RXW | VmarFlags::CAN_MAP_SPECIFIC,
            PAGE_SIZE,
        )?;
        let _vmo = image_vmar.load_from_elf(&elf)?;
        let base = image_vmar.addr();
        let entry = base + elf.header.pt2.entry_point() as usize;

        // Apply ELF relocations only for statically-linked executables.
        if !has_interp {
            if let Err(e) = elf.relocate(image_vmar.clone()) {
                warn!("spawn_process: ELF relocation failed: {}", e);
            }
        }
        (image_vmar, entry, vdso_code_addr)
    };

    // Stack
    let stack_size = config.stack_pages * PAGE_SIZE;
    let stack_vmo = VmObject::new_paged(config.stack_pages);
    stack_vmo.set_name(&format!("{}-stack", name));
    let stack_flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let stack_base = vmar.map(None, stack_vmo, 0, stack_size, stack_flags)?;
    let sp = stack_base + stack_size;

    // Eagerly resolve vDSO symbols in the loaded ELF's PLT.
    // ld.so.1 can't use lazy PLT binding before initializing its resolver.
    // We resolve _zx_* and zx_* JUMP_SLOT entries to their vDSO addresses.
    #[cfg(feature = "dynamic-linking")]
    if has_interp {
        vdso_plt::resolve_vdso_symbols(load_data, image_vmar.addr(), vdso_code_addr, &vmar);
    }

    // Bootstrap channel -- construct a Fuchsia processargs message.
    let (ch0, ch1) = Channel::create();

    let root_job = job.clone();
    use crate::dev::Resource;
    let root_resource = Resource::create(
        "root",
        crate::dev::ResourceKind::ROOT,
        0,
        0,
        crate::dev::ResourceFlags::empty(),
    );

    // Build the handle list and corresponding handle_info entries.
    // The handle_info array tells the receiver what each handle is.
    use zircon_abi::processargs::*;

    // Build argv early -- it's included in message 1 for the new-style
    // libc startup (StartCompilerAbi + _zx_startup_get_handles).
    // argv[0] is the program name/path as invoked (Fuchsia
    // semantics); the config's argv0 override wins over the process
    // name.
    let argv0 = if config.argv0.is_empty() {
        name
    } else {
        config.argv0.as_str()
    };
    let mut argv = format!("{}\0", argv0);
    for arg in &config.extra_args {
        argv.push_str(arg);
        argv.push('\0');
    }

    // TWO processargs messages on the bootstrap channel:
    // Message 1 (read by libc's _zx_startup_get_handles): loader
    //   handles + process identity + argv
    // Message 2 (read by old-style libc): duplicate handles + argv

    // --- Message 1: For ld.so.1 (old-style processargs_read) ---
    // Include ALL handles so ld.so.1 can process them.
    let root_resource2 = Resource::create(
        "root",
        crate::dev::ResourceKind::ROOT,
        0,
        0,
        crate::dev::ResourceFlags::empty(),
    );
    let msg1_base_handles = alloc::vec![
        Handle::new(proc.clone(), Rights::DEFAULT_PROCESS), // PA_PROC_SELF
        Handle::new(thread.clone(), Rights::DEFAULT_THREAD), // PA_THREAD_SELF
        Handle::new(proc.vmar(), Rights::all()),            // PA_VMAR_ROOT
        Handle::new(job.clone(), Rights::DEFAULT_JOB),      // PA_JOB_DEFAULT
        Handle::new(
            config.vdso_vmo.clone(),
            Rights::DEFAULT_VMO | Rights::EXECUTE
        ), // PA_VMO_VDSO
        Handle::new(root_resource2, Rights::DEFAULT_RESOURCE), // PA_RESOURCE
        Handle::new(
            image_vmar.clone(),
            Rights::DEFAULT_VMAR | Rights::READ | Rights::WRITE | Rights::EXECUTE,
        ), // PA_VMAR_LOADED
    ];
    let msg1_base_info = alloc::vec![
        pa_hnd(PA_PROC_SELF, 0),
        pa_hnd(PA_THREAD_SELF, 0),
        pa_hnd(PA_VMAR_ROOT, 0),
        pa_hnd(PA_JOB_DEFAULT, 0),
        pa_hnd(PA_VMO_VDSO, 0),
        pa_hnd(PA_RESOURCE, 0),
        pa_hnd(PA_VMAR_LOADED, 0),
    ];

    // When dynamic linking is enabled, add the executable VMO and
    // loader-service channel to message 1 for ld.so.1.
    #[cfg(feature = "dynamic-linking")]
    let (msg1_handles, msg1_info, ldsvc_kernel_end) = {
        let mut handles = msg1_base_handles;
        let mut info = msg1_base_info;
        let ldsvc = if has_interp {
            let prog_vmo = VmObject::new_paged(crate::vm::pages(elf_data.len()));
            prog_vmo.write(0, elf_data)?;
            prog_vmo.set_name(name);
            handles.push(Handle::new(prog_vmo, Rights::DEFAULT_VMO | Rights::EXECUTE));
            info.push(pa_hnd(PA_VMO_EXECUTABLE, 0));

            let (ldsvc_kernel, ldsvc_user) = Channel::create();
            handles.push(Handle::new(ldsvc_user, Rights::DEFAULT_CHANNEL));
            info.push(pa_hnd(PA_LDSVC_LOADER, 0));
            Some(ldsvc_kernel)
        } else {
            None
        };
        (handles, info, ldsvc)
    };
    #[cfg(not(feature = "dynamic-linking"))]
    let (msg1_handles, msg1_info) = (msg1_base_handles, msg1_base_info);

    let msg1_data = build_message(&msg1_info, argv.as_bytes());
    ch0.write(crate::ipc::MessagePacket {
        data: msg1_data,
        handles: msg1_handles,
        cancel_senders: alloc::vec::Vec::new(),
    })
    .map_err(|_| crate::ZxError::INTERNAL)?;

    // --- Message 2: For libc's _zx_startup_get_handles ---
    // Include sub-resource handles required by standalone tests.
    // Create ranged-root resources for each kind.
    // Ranged roots have base=0, size=0 (meaning "unlimited"), matching
    // Fuchsia's ResourceDispatcher::create_ranged_root convention.
    let mmio_resource = Resource::create(
        "mmio",
        crate::dev::ResourceKind::MMIO,
        0,
        0,
        crate::dev::ResourceFlags::empty(),
    );
    let irq_resource = Resource::create(
        "irq",
        crate::dev::ResourceKind::IRQ,
        0,
        0,
        crate::dev::ResourceFlags::empty(),
    );
    let ioport_resource = Resource::create(
        "ioport",
        crate::dev::ResourceKind::IOPORT,
        0,
        0,
        // Ranged root (base 0, size 0), matching Zircon's
        // ResourceDispatcher::create_ranged_root semantics for
        // kernel-minted kind resources: a bounded resource is not a
        // ranged root, and sys_resource_create only allows
        // ZX_RSRC_FLAG_EXCLUSIVE children of ranged roots (the PCI
        // bus driver mints such exclusive I/O-BAR resources).
        crate::dev::ResourceFlags::empty(),
    );
    let system_resource = Resource::create(
        "system",
        crate::dev::ResourceKind::SYSTEM,
        0,
        0,
        // Ranged root, same reasoning as ioport above.
        crate::dev::ResourceFlags::empty(),
    );
    // Create a minimal ZBI VMO for standalone test's GetOptions/GetBootOptions.
    // The VMO name must be "zbi" -- standalone-init.cc looks it up by name.
    // Allocate enough pages for the ZBI container + CMDLINE item.
    // The CMDLINE can be large (e.g., 8KB+ gtest_filter).
    let cmdline_estimate = config.extra_args.iter().map(|a| a.len() + 1).sum::<usize>();
    let zbi_size = 32 + 32 + ((cmdline_estimate + 7) & !7); // container + item header + padded payload
    let zbi_pages = zbi_size.max(PAGE_SIZE).div_ceil(PAGE_SIZE);
    let zbi_vmo = VmObject::new_paged(zbi_pages);
    // Write a minimal ZBI container header (empty, no items)
    // Build a ZBI cmdline string from extra_args (for gtest_filter etc.)
    // The standalone test framework reads options from ZBI_TYPE_CMDLINE items.
    let mut cmdline = alloc::string::String::new();
    for arg in &config.extra_args {
        if !cmdline.is_empty() {
            cmdline.push(' ');
        }
        cmdline.push_str(arg);
    }

    if cmdline.is_empty() {
        // Minimal ZBI: container header only, no items.
        let zbi_header: [u8; 32] = {
            let mut h = [0u8; 32];
            h[0..4].copy_from_slice(&0x544f4f42u32.to_le_bytes()); // ZBI_TYPE_CONTAINER
            h[4..8].copy_from_slice(&0u32.to_le_bytes()); // length = 0
            h[8..12].copy_from_slice(&0x868cf7e6u32.to_le_bytes()); // ZBI_CONTAINER_MAGIC
            h[12..16].copy_from_slice(&0x00010000u32.to_le_bytes()); // ZBI_FLAGS_VERSION
            h[24..28].copy_from_slice(&0xb5781729u32.to_le_bytes()); // ZBI_ITEM_MAGIC
            h[28..32].copy_from_slice(&0x4a87e8d6u32.to_le_bytes()); // ZBI_ITEM_NO_CRC32
            h
        };
        zbi_vmo.write(0, &zbi_header).ok();
    } else {
        // ZBI with a CMDLINE item containing the extra args.
        let payload = cmdline.as_bytes();
        let item_len = payload.len() as u32;
        // ZBI items are 8-byte aligned; pad payload.
        let padded = (payload.len() + 7) & !7;
        let total_items_size = (32 + padded) as u32; // item header + padded payload
                                                     // Container header
        let mut zbi = alloc::vec![0u8; 32 + 32 + padded];
        zbi[0..4].copy_from_slice(&0x544f4f42u32.to_le_bytes()); // ZBI_TYPE_CONTAINER
        zbi[4..8].copy_from_slice(&total_items_size.to_le_bytes()); // length = items size
        zbi[8..12].copy_from_slice(&0x868cf7e6u32.to_le_bytes()); // ZBI_CONTAINER_MAGIC
        zbi[12..16].copy_from_slice(&0x00010000u32.to_le_bytes()); // ZBI_FLAGS_VERSION
        zbi[24..28].copy_from_slice(&0xb5781729u32.to_le_bytes()); // ZBI_ITEM_MAGIC
        zbi[28..32].copy_from_slice(&0x4a87e8d6u32.to_le_bytes()); // ZBI_ITEM_NO_CRC32
                                                                   // CMDLINE item header (at offset 32)
        zbi[32..36].copy_from_slice(&0x4c444d43u32.to_le_bytes()); // ZBI_TYPE_CMDLINE
        zbi[36..40].copy_from_slice(&item_len.to_le_bytes()); // length
                                                              // extra = 0, flags = ZBI_FLAGS_VERSION
        zbi[44..48].copy_from_slice(&0x00010000u32.to_le_bytes()); // flags
        zbi[56..60].copy_from_slice(&0xb5781729u32.to_le_bytes()); // ZBI_ITEM_MAGIC
        zbi[60..64].copy_from_slice(&0x4a87e8d6u32.to_le_bytes()); // ZBI_ITEM_NO_CRC32
                                                                   // Payload (at offset 64)
        zbi[64..64 + payload.len()].copy_from_slice(payload);
        zbi_vmo.write(0, &zbi).ok();
    }
    zbi_vmo.set_name("zbi");

    // Create boot-options.txt VMO with test RAM reservation.
    // Reserve 64KB of contiguous physical RAM for tests that need
    // physical/contiguous VMOs (VmoTestCase.Physical*, etc.).
    let boot_opts_vmo = VmObject::new_paged(1);
    boot_opts_vmo.set_name("boot-options.txt");
    {
        // Reserve test RAM once (shared across all process spawns).
        static TEST_RAM: spin::Once<Option<(usize, usize)>> = spin::Once::new();
        let reservation = TEST_RAM.call_once(|| {
            const SIZE: usize = 64 * 1024;
            const PAGES: usize = SIZE / PAGE_SIZE;
            let frames = PhysFrame::new_contiguous(PAGES, 0);
            if frames.is_empty() {
                return None;
            }
            let paddr = frames[0].paddr();
            for f in frames {
                core::mem::forget(f);
            }
            Some((SIZE, paddr.0))
        });
        if let Some((size, paddr)) = reservation {
            let opt = alloc::format!("kernel.test.ram.reserve=0x{:x},0x{:x}\n", size, paddr);
            boot_opts_vmo.write(0, opt.as_bytes()).unwrap();
            let _ = boot_opts_vmo.set_content_size(opt.len());
        }
    }

    // Create a UTC clock for libc's clock_gettime(CLOCK_REALTIME).
    // Auto-started so it's immediately readable.
    use crate::signal::Clock;
    let utc_clock = Clock::new(crate::signal::ZX_CLOCK_OPT_AUTO_START)?;
    let utc_clock = alloc::sync::Arc::new(utc_clock);

    let msg2_handles = alloc::vec![
        Handle::new(proc.clone(), Rights::DEFAULT_PROCESS), // PA_PROC_SELF
        Handle::new(thread.clone(), Rights::DEFAULT_THREAD), // PA_THREAD_SELF
        Handle::new(proc.vmar(), Rights::all()),            // PA_VMAR_ROOT
        Handle::new(root_job, Rights::DEFAULT_JOB),         // PA_JOB_DEFAULT
        Handle::new(
            config.vdso_vmo.clone(),
            Rights::DEFAULT_VMO | Rights::EXECUTE
        ), // PA_VMO_VDSO
        Handle::new(root_resource, Rights::DEFAULT_RESOURCE), // PA_RESOURCE
        Handle::new(
            image_vmar.clone(),
            Rights::DEFAULT_VMAR | Rights::READ | Rights::WRITE | Rights::EXECUTE,
        ), // PA_VMAR_LOADED
        Handle::new(mmio_resource, Rights::DEFAULT_RESOURCE), // PA_MMIO_RESOURCE
        Handle::new(irq_resource, Rights::DEFAULT_RESOURCE), // PA_IRQ_RESOURCE
        Handle::new(ioport_resource, Rights::DEFAULT_RESOURCE), // PA_IOPORT_RESOURCE
        Handle::new(system_resource, Rights::DEFAULT_RESOURCE), // PA_SYSTEM_RESOURCE
        Handle::new(zbi_vmo, Rights::DEFAULT_VMO),          // PA_VMO_BOOTDATA
        Handle::new(boot_opts_vmo, Rights::DEFAULT_VMO),    // PA_VMO_KERNEL_FILE (boot-options.txt)
        Handle::new(
            utc_clock,
            Rights::DUPLICATE
                | Rights::TRANSFER
                | Rights::READ
                | Rights::WAIT
                | Rights::INSPECT
                | Rights::SIGNAL
                | Rights::MAP
        ), // PA_CLOCK_UTC
    ];
    let msg2_info = alloc::vec![
        pa_hnd(PA_PROC_SELF, 0),
        pa_hnd(PA_THREAD_SELF, 0),
        pa_hnd(PA_VMAR_ROOT, 0),
        pa_hnd(PA_JOB_DEFAULT, 0),
        pa_hnd(PA_VMO_VDSO, 0),
        pa_hnd(PA_RESOURCE, 0),
        pa_hnd(PA_VMAR_LOADED, 0),
        pa_hnd(PA_MMIO_RESOURCE, 0),
        pa_hnd(PA_IRQ_RESOURCE, 0),
        pa_hnd(PA_IOPORT_RESOURCE, 0),
        pa_hnd(PA_SYSTEM_RESOURCE, 0),
        pa_hnd(PA_VMO_BOOTDATA, 0),
        pa_hnd(PA_VMO_KERNEL_FILE, 0), // boot-options.txt
        pa_hnd(PA_CLOCK_UTC, 0),
    ];
    let msg2_data = build_message(&msg2_info, argv.as_bytes());

    ch0.write(crate::ipc::MessagePacket {
        data: msg2_data,
        handles: msg2_handles,
        cancel_senders: alloc::vec::Vec::new(),
    })
    .map_err(|_| crate::ZxError::INTERNAL)?;

    proc.add_handle(Handle::new(ch0, Rights::DEFAULT_CHANNEL));
    let handle = Handle::new(ch1, Rights::DEFAULT_CHANNEL);

    // Start: _start(startup_handle, vdso_base)
    proc.start(
        &thread,
        entry,
        sp,
        Some(handle),
        vdso_code_addr,
        config.thread_fn,
    )?;

    // Spawn the loader service if this is a dynamically linked binary.
    #[cfg(feature = "dynamic-linking")]
    if let Some(ldsvc) = ldsvc_kernel_end {
        loader_service::spawn_loader_service(ldsvc);
    }

    Ok(proc)
}
