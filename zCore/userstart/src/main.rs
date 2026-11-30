//! userstart: The first userspace process in zCore's Zircon mode.
//!
//! This is zCore's equivalent of Fuchsia's `userboot`. It:
//! 1. Receives bootstrap handles from the kernel via a channel
//! 2. Reads the ZBI VMO to find the bootfs
//! 3. Finds the init program in the bootfs
//! 4. Creates a new process, maps the program code, and starts it
//!
//! The init program (e.g., petal's hello) receives its own channel
//! with the bootstrap handles forwarded from the kernel.

#![no_std]
#![no_main]

use core::panic::PanicInfo;
use zerocopy::IntoBytes;
use zircon_abi::consts::*;
use zircon_abi::errors::*;
use zircon_abi::processargs::*;
use zircon_abi::syscall::*;
use zircon_abi::zbi;

/// Maximum number of handles we expect from the bootstrap message.
const MAX_HANDLES: usize = 16;

// vDSO data page offset (matches Fuchsia's ELF layout)
const VDSO_DATA_OFFSET: usize = 0x7000;

/// Get the system page size at runtime via syscall.
fn page_size() -> usize {
    zircon_abi::syscall::zx_system_get_page_size()
}

/// Debug print helper.
fn debug_print(msg: &[u8]) {
    debug_write(msg);
}

/// Check a syscall result, panic on error.
fn check(name: &str, status: ZxStatus) {
    if status != ZX_OK {
        debug_print(b"userstart: syscall failed: ");
        debug_print(name.as_bytes());
        debug_print(b"\n");
        process_exit(1);
    }
}

/// Entry point -- receives the bootstrap channel handle from the kernel.
///
/// The kernel passes the channel handle as the first argument (in x0/rdi).
/// The second argument (x1/rsi) is 0.
#[no_mangle]
pub extern "C" fn _start(bootstrap_handle: HandleValue, _arg2: usize) -> ! {
    debug_print(b"userstart: starting\n");

    // Step 1: Read bootstrap handles from the channel (processargs format)
    let mut data_buf = [0u8; 1024]; // for processargs header + handle_info + argv
    let mut handles = [ZX_HANDLE_INVALID; MAX_HANDLES];
    let mut actual_bytes: u32 = 0;
    let mut actual_handles: u32 = 0;

    check(
        "channel_read",
        zx_channel_read(
            bootstrap_handle,
            0, // options
            &mut data_buf,
            &mut handles,
            Some(&mut actual_bytes),
            Some(&mut actual_handles),
        ),
    );

    debug_print(b"userstart: received bootstrap handles\n");

    // Message 2: the extended system handles (sub-resources,
    // boot-options, UTC clock) that the kernel sends after the
    // program-bootstrap message (#884). userstart does not use them
    // itself — it forwards them to the program it starts, so programs
    // loaded via the ZBI path see the same pair as the rootfs path.
    // A read failure (older kernel, single message) is tolerated:
    // nothing is forwarded.
    //
    // Buffer invariant: message 2 never exceeds message 1 — both
    // carry the same argv, and message 2 has fewer handle_info
    // entries (6 vs 15). Message 1 already fit in 1024 bytes, so
    // message 2 does too; the same buffer size makes the invariant
    // obvious.
    let mut data_buf2 = [0u8; 1024];
    let mut handles2 = [ZX_HANDLE_INVALID; MAX_HANDLES];
    let mut actual_bytes2: u32 = 0;
    let mut actual_handles2: u32 = 0;
    let msg2_status = zx_channel_read(
        bootstrap_handle,
        0, // options
        &mut data_buf2,
        &mut handles2,
        Some(&mut actual_bytes2),
        Some(&mut actual_handles2),
    );
    let num_handles2 = if msg2_status == ZX_OK {
        actual_handles2 as usize
    } else {
        0
    };

    // Close the bootstrap channel -- we've read all the messages.
    zx_handle_close(bootstrap_handle);

    // Parse the processargs header to find handles by type tag.
    let msg_data = &data_buf[..actual_bytes as usize];
    let num_handles = actual_handles as usize;
    let header = ZxProcArgs::from_bytes(msg_data).expect("bad processargs header");

    /// Look up a handle by PA_* type. Panics if not found.
    fn find_handle(
        header: &ZxProcArgs,
        data: &[u8],
        handles: &[HandleValue],
        num: usize,
        pa_type: u32,
    ) -> HandleValue {
        match header.find_handle(data, num, pa_type) {
            Some(idx) if idx < handles.len() => handles[idx],
            _ => {
                debug_write(b"userstart: missing bootstrap handle\n");
                process_exit(1);
            }
        }
    }

    let _proc_self = find_handle(&header, msg_data, &handles, num_handles, PA_PROC_SELF);
    let vmar_self = find_handle(&header, msg_data, &handles, num_handles, PA_VMAR_ROOT);
    let root_job = find_handle(&header, msg_data, &handles, num_handles, PA_JOB_DEFAULT);
    let root_resource = find_handle(&header, msg_data, &handles, num_handles, PA_RESOURCE);
    let zbi_vmo = find_handle(&header, msg_data, &handles, num_handles, PA_VMO_BOOTDATA);
    let vdso_vmo = find_handle(&header, msg_data, &handles, num_handles, PA_VMO_VDSO);

    // Extract the extended handles from message 2 by tag. Missing
    // entries stay invalid and are simply not forwarded.
    // Guard the slice: a failed (BUFFER_TOO_SMALL) read leaves
    // actual_bytes2 holding the *needed* size, which may exceed the
    // buffer — slicing with it would panic. Only a successful read's
    // length (clamped as defense) indexes valid bytes.
    let msg2_data = if msg2_status == ZX_OK {
        &data_buf2[..(actual_bytes2 as usize).min(data_buf2.len())]
    } else {
        &data_buf2[..0]
    };
    let find_ext = |pa_type: u32| -> HandleValue {
        if num_handles2 == 0 {
            return ZX_HANDLE_INVALID;
        }
        match ZxProcArgs::from_bytes(msg2_data)
            .and_then(|h| h.find_handle(msg2_data, num_handles2, pa_type))
        {
            Some(idx) if idx < handles2.len() => handles2[idx],
            _ => ZX_HANDLE_INVALID,
        }
    };
    let ext_mmio = find_ext(PA_MMIO_RESOURCE);
    let ext_irq = find_ext(PA_IRQ_RESOURCE);
    let ext_ioport = find_ext(PA_IOPORT_RESOURCE);
    let ext_system = find_ext(PA_SYSTEM_RESOURCE);
    let ext_boot_opts = find_ext(PA_VMO_KERNEL_FILE);
    let ext_utc = find_ext(PA_CLOCK_UTC);

    // Step 2: Read the ZBI VMO to find the init program
    let mut zbi_size: usize = 0;
    check("vmo_get_size", zx_vmo_get_size(zbi_vmo, &mut zbi_size));

    if zbi_size == 0 || zbi_size > 16 * 1024 * 1024 {
        debug_print(b"userstart: ZBI size invalid\n");
        zx_process_exit(1);
    }

    // Map the ZBI VMO into our address space to read it
    let mut zbi_addr: usize = 0;
    // SAFETY: fresh mapping into our own root VMAR — no live mapping
    // is replaced.
    check("vmar_map(zbi)", unsafe {
        zx_vmar_map(
            vmar_self,
            ZX_VM_PERM_READ,
            0, // vmar_offset (anywhere)
            zbi_vmo,
            0, // vmo_offset
            zbi_size,
            &mut zbi_addr,
        )
    });

    let zbi_data =
        // SAFETY: [zbi_addr, zbi_addr + zbi_size) is the mapping of
        // `zbi_vmo` just installed above — the length is the VMO's
        // own size, so the slice cannot exceed the mapping.
        unsafe { core::slice::from_raw_parts(zbi_addr as *const u8, zbi_size) };

    // Step 3: Find the init program in the bootfs
    let (name, program_data) = match zbi::find_first_bootfs_entry(zbi_data) {
        Some(entry) => entry,
        None => {
            debug_print(b"userstart: no program found in ZBI bootfs\n");
            zx_process_exit(1);
        }
    };

    debug_print(b"userstart: loading '");
    debug_print(name);
    debug_print(b"'\n");

    // Step 4: Create a new process for the init program
    let proc_name = b"init";
    let mut init_proc: HandleValue = ZX_HANDLE_INVALID;
    let mut init_vmar: HandleValue = ZX_HANDLE_INVALID;
    check(
        "process_create",
        zx_process_create(
            root_job,
            proc_name,
            0, // options
            &mut init_proc,
            &mut init_vmar,
        ),
    );

    // Step 5: Create a thread in the new process
    let thread_name = b"init-main";
    let mut init_thread: HandleValue = ZX_HANDLE_INVALID;
    check(
        "thread_create",
        zx_thread_create(
            init_proc,
            thread_name,
            0, // options
            &mut init_thread,
        ),
    );

    // Step 6: Load program as ELF, mapping each PT_LOAD segment
    // with correct permissions (RX for code, RW for data).
    let (entry_addr, _map_end) = load_elf(program_data, init_vmar);

    // Step 7: Create a stack for the init program
    let stack_pages = 8;
    let stack_size = stack_pages * page_size();
    let mut stack_vmo: HandleValue = ZX_HANDLE_INVALID;
    check(
        "vmo_create(stack)",
        zx_vmo_create(stack_size as u64, 0, &mut stack_vmo),
    );

    // Map stack (VMAR allocator chooses address)
    let mut stack_base: usize = 0;
    // SAFETY: fresh mapping into the init process's new VMAR — no
    // live mapping is replaced.
    check("vmar_map(stack)", unsafe {
        zx_vmar_map(
            init_vmar,
            ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
            0,
            stack_vmo,
            0,
            stack_size,
            &mut stack_base,
        )
    });

    let stack_top = stack_base + stack_size;

    // Step 7b: Map vDSO into the init process.
    // Map as a single contiguous block (VMAR allocator chooses the address).
    let mut vdso_code_addr: usize = 0;
    // SAFETY: fresh mapping into the init process's new VMAR — no
    // live mapping is replaced.
    let s = unsafe {
        zx_vmar_map(
            init_vmar,
            ZX_VM_PERM_READ | ZX_VM_PERM_EXECUTE,
            0,
            vdso_vmo,
            0,
            VDSO_DATA_OFFSET + page_size(), // code pages + data page
            &mut vdso_code_addr,
        )
    };
    if s != ZX_OK {
        debug_print(b"userstart: vDSO map failed\n");
        vdso_code_addr = 0;
    } else {
        debug_print(b"userstart: vDSO mapped\n");
    }

    // Step 8: Create a channel to forward bootstrap handles to init
    let mut init_channel_local: HandleValue = ZX_HANDLE_INVALID;
    let mut init_channel_remote: HandleValue = ZX_HANDLE_INVALID;
    check(
        "channel_create",
        zx_channel_create(0, &mut init_channel_local, &mut init_channel_remote),
    );

    // Duplicate the process and thread handles: the originals stay
    // with userstart (process_start borrows them by handle value);
    // the copies go into init's message 1.
    let mut init_proc_self: HandleValue = ZX_HANDLE_INVALID;
    check(
        "handle_duplicate(proc_self)",
        zx_handle_duplicate(init_proc, ZX_RIGHT_SAME_RIGHTS, &mut init_proc_self),
    );
    let mut init_thread_self: HandleValue = ZX_HANDLE_INVALID;
    check(
        "handle_duplicate(thread_self)",
        zx_handle_duplicate(init_thread, ZX_RIGHT_SAME_RIGHTS, &mut init_thread_self),
    );

    // Forward the bootstrap pair to init (#884), using the shared
    // processargs writer — the same structure the rootfs-spawn path
    // sends. Message 1 (program bootstrap) transfers ownership of
    // vmar/job/resource/zbi/vdso to init; message 2 passes through
    // the extended handles userstart received.
    // ZBI_BOOTFS_MAX_NAME_LEN is 256, so a 257-byte buffer (name +
    // NUL) never truncates a valid bootfs name; the min() remains
    // pure defense against malformed images.
    let mut argv_buf = [0u8; 257];
    let argv_len = name.len().min(argv_buf.len() - 1);
    argv_buf[..argv_len].copy_from_slice(&name[..argv_len]);
    // argv_buf[argv_len] is already 0 (NUL terminator).
    let msg1_handles: [HandleValue; 7] = [
        init_proc_self,
        init_thread_self,
        init_vmar,
        root_job,
        vdso_vmo,
        root_resource,
        zbi_vmo,
    ];
    let msg1_info: [u32; 7] = [
        pa_hnd(PA_PROC_SELF, 0),
        pa_hnd(PA_THREAD_SELF, 0),
        pa_hnd(PA_VMAR_ROOT, 0),
        pa_hnd(PA_JOB_DEFAULT, 0),
        pa_hnd(PA_VMO_VDSO, 0),
        pa_hnd(PA_RESOURCE, 0),
        pa_hnd(PA_VMO_BOOTDATA, 0),
    ];
    let mut msg1_buf = [0u8; 256];
    let msg1_len = write_message(&msg1_info, &argv_buf[..argv_len + 1], &mut msg1_buf);
    if msg1_len == 0 {
        debug_print(b"userstart: message 1 buffer too small\n");
        process_exit(1);
    }
    check(
        "channel_write(msg1)",
        zx_channel_write(init_channel_local, 0, &msg1_buf[..msg1_len], &msg1_handles),
    );

    // Message 2: forward the extended handles that were received.
    let ext_pairs: [(u32, HandleValue); 6] = [
        (PA_MMIO_RESOURCE, ext_mmio),
        (PA_IRQ_RESOURCE, ext_irq),
        (PA_IOPORT_RESOURCE, ext_ioport),
        (PA_SYSTEM_RESOURCE, ext_system),
        (PA_VMO_KERNEL_FILE, ext_boot_opts),
        (PA_CLOCK_UTC, ext_utc),
    ];
    let mut msg2_handles = [ZX_HANDLE_INVALID; 6];
    let mut msg2_info = [0u32; 6];
    let mut msg2_n = 0usize;
    for &(tag, h) in &ext_pairs {
        if h != ZX_HANDLE_INVALID {
            msg2_handles[msg2_n] = h;
            msg2_info[msg2_n] = pa_hnd(tag, 0);
            msg2_n += 1;
        }
    }
    if msg2_n > 0 {
        let mut msg2_buf = [0u8; 128];
        let msg2_len = write_message(&msg2_info[..msg2_n], &[], &mut msg2_buf);
        if msg2_len == 0 {
            debug_print(b"userstart: message 2 buffer too small\n");
            process_exit(1);
        }
        check(
            "channel_write(msg2)",
            zx_channel_write(
                init_channel_local,
                0,
                &msg2_buf[..msg2_len],
                &msg2_handles[..msg2_n],
            ),
        );
    }
    // Close any message-2 handles that were not forwarded.
    for &h in handles2.iter().take(num_handles2) {
        if h != ZX_HANDLE_INVALID && !msg2_handles[..msg2_n].contains(&h) {
            zx_handle_close(h);
        }
    }

    debug_print(b"userstart: starting init process\n");
    check(
        "process_start",
        zx_process_start(
            init_proc,
            init_thread,
            entry_addr,
            stack_top,
            init_channel_remote, // pass channel to init
            vdso_code_addr,      // vDSO base address
        ),
    );

    debug_print(b"userstart: init process started, waiting for it to exit\n");

    // Wait for the init process to terminate
    let mut observed: u32 = 0;
    check(
        "object_wait_one",
        zx_object_wait_one(
            init_proc,
            ZX_PROCESS_TERMINATED,
            i64::MAX, // ZX_TIME_INFINITE
            Some(&mut observed),
        ),
    );

    debug_print(b"userstart: init process exited, shutting down\n");

    // Small delay to let any pending UART output from init drain
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }

    // Close our handles and exit. init_vmar, zbi_vmo, vdso_vmo,
    // root_job, and root_resource were transferred to init via
    // message 1 — closing them here would close already-transferred
    // (invalid) handles.
    zx_handle_close(init_proc);
    zx_handle_close(init_thread);
    // code_vmo is local to load_elf/load_flat and already consumed
    zx_handle_close(stack_vmo);
    // Close remaining bootstrap handles, skipping transferred ones.
    let transferred = [root_job, root_resource, zbi_vmo, vdso_vmo];
    for &h in &handles[..num_handles] {
        if h != ZX_HANDLE_INVALID && !transferred.contains(&h) {
            zx_handle_close(h);
        }
    }
    zx_process_exit(0);
}

/// Apply ELF dynamic relocations from the PT_DYNAMIC segment.
///
/// Scans program headers for PT_DYNAMIC, reads DT_RELA/DT_RELASZ entries,
/// and applies R_X86_64_RELATIVE / R_AARCH64_RELATIVE relocations.
///
/// `mapped_addr` is the address where VMO offset 0 is mapped.
/// `elf_base` is the minimum p_vaddr (the ELF's link base).
/// The load bias is `mapped_addr - elf_base`.
///
/// Each R_*_RELATIVE relocation: write `load_bias + r_addend` at
/// VMO offset `r_offset - elf_base`.
fn apply_elf_relocations(
    data: &[u8],
    e_phoff: usize,
    e_phentsize: usize,
    e_phnum: usize,
    vmo: HandleValue,
    mapped_addr: usize,
    elf_base: usize,
) {
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const DT_NULL: u64 = 0;
    const DT_RELA: u64 = 7;
    const DT_RELASZ: u64 = 8;

    // R_X86_64_RELATIVE = 8, R_AARCH64_RELATIVE = 0x403
    #[cfg(target_arch = "x86_64")]
    const R_RELATIVE: u32 = 8;
    #[cfg(target_arch = "aarch64")]
    const R_RELATIVE: u32 = 0x403;
    #[cfg(target_arch = "riscv64")]
    const R_RELATIVE: u32 = 3;

    // Find the PT_DYNAMIC segment.
    let mut dyn_offset: usize = 0;
    let mut dyn_size: usize = 0;
    for i in 0..e_phnum {
        let ph = &data[e_phoff + i * e_phentsize..];
        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
        if p_type == PT_DYNAMIC {
            // Use p_offset (file offset) to find the DYNAMIC entries in `data`.
            dyn_offset = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
            dyn_size = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;
            break;
        }
    }
    if dyn_size == 0 {
        return; // No DYNAMIC segment -- static binary, nothing to relocate.
    }

    // Parse DYNAMIC entries to find DT_RELA and DT_RELASZ.
    let mut rela_vaddr: usize = 0;
    let mut rela_size: usize = 0;
    let mut pos = dyn_offset;
    while pos + 16 <= dyn_offset + dyn_size && pos + 16 <= data.len() {
        let d_tag = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        let d_val = u64::from_le_bytes(data[pos + 8..pos + 16].try_into().unwrap());
        if d_tag == DT_NULL {
            break;
        } else if d_tag == DT_RELA {
            rela_vaddr = d_val as usize;
        } else if d_tag == DT_RELASZ {
            rela_size = d_val as usize;
        }
        pos += 16;
    }
    if rela_size == 0 {
        return; // No RELA entries.
    }

    // The DT_RELA value is a virtual address. Convert to the file offset
    // by finding which PT_LOAD segment contains it.
    let mut rela_file_offset = rela_vaddr; // fallback
    for i in 0..e_phnum {
        let ph = &data[e_phoff + i * e_phentsize..];
        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
        let p_vaddr = u64::from_le_bytes(ph[16..24].try_into().unwrap()) as usize;
        let p_filesz = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;
        if rela_vaddr >= p_vaddr && rela_vaddr < p_vaddr + p_filesz {
            rela_file_offset = p_offset + (rela_vaddr - p_vaddr);
            break;
        }
    }

    // Apply each Elf64_Rela entry: { r_offset(8), r_info(8), r_addend(8) }
    const RELA_ENTRY_SIZE: usize = 24;
    let mut i = 0;
    while i < rela_size {
        let entry = rela_file_offset + i;
        if entry + RELA_ENTRY_SIZE > data.len() {
            break;
        }
        let r_offset = u64::from_le_bytes(data[entry..entry + 8].try_into().unwrap()) as usize;
        let r_info = u64::from_le_bytes(data[entry + 8..entry + 16].try_into().unwrap());
        let r_addend = i64::from_le_bytes(data[entry + 16..entry + 24].try_into().unwrap());
        let r_type = (r_info & 0xFFFFFFFF) as u32;

        if r_type == R_RELATIVE {
            // R_*_RELATIVE: write (load_bias + r_addend) at VMO offset (r_offset - elf_base).
            let load_bias = mapped_addr as i64 - elf_base as i64;
            let value = (load_bias + r_addend) as u64;
            let vmo_off = (r_offset - elf_base) as u64;
            check(
                "vmo_write(reloc)",
                zx_vmo_write(vmo, value.as_bytes(), vmo_off),
            );
        }
        // Other relocation types are not expected in static-pie petal binaries.
        i += RELA_ENTRY_SIZE;
    }
}

/// Load an ELF binary into a process, mapping each PT_LOAD segment.
/// Returns (entry_addr, map_end) where map_end is the highest mapped address.
fn load_elf(data: &[u8], vmar: HandleValue) -> (usize, usize) {
    // Minimal ELF64 header parsing (no external crate).
    // Check magic
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        // Not an ELF -- fall back to flat binary loading
        debug_print(b"userstart: not ELF, loading as flat binary\n");
        return load_flat(data, vmar);
    }

    let e_entry = u64::from_le_bytes(data[24..32].try_into().unwrap()) as usize;
    let e_phoff = u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize;
    let e_phentsize = u16::from_le_bytes(data[54..56].try_into().unwrap()) as usize;
    let e_phnum = u16::from_le_bytes(data[56..58].try_into().unwrap()) as usize;

    const PT_LOAD: u32 = 1;

    // Find the ELF's address range: minimum and maximum vaddr across
    // all PT_LOAD segments. The min_vaddr is the link base — the
    // address the ELF expects to be loaded at.
    let mut min_vaddr: usize = usize::MAX;
    let mut max_vaddr: usize = 0;
    for i in 0..e_phnum {
        let ph = &data[e_phoff + i * e_phentsize..];
        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
        if p_type != PT_LOAD {
            continue;
        }
        let p_vaddr = u64::from_le_bytes(ph[16..24].try_into().unwrap()) as usize;
        let p_memsz = u64::from_le_bytes(ph[40..48].try_into().unwrap()) as usize;
        if p_vaddr < min_vaddr {
            min_vaddr = p_vaddr;
        }
        let seg_end = p_vaddr + p_memsz;
        if seg_end > max_vaddr {
            max_vaddr = seg_end;
        }
    }
    if min_vaddr == usize::MAX {
        min_vaddr = 0;
    }
    // Page-align the base down.
    let elf_base = min_vaddr & !(page_size() - 1);

    let total_size = max_vaddr - elf_base;
    let total_pages = total_size.div_ceil(page_size());
    let vmo_size = total_pages * page_size();

    let mut code_vmo: HandleValue = ZX_HANDLE_INVALID;
    check(
        "vmo_create(elf)",
        zx_vmo_create(vmo_size as u64, 0, &mut code_vmo),
    );

    // Write each PT_LOAD segment into the VMO at (p_vaddr - elf_base).
    // The VMO starts at the page-aligned ELF base, so segment data is
    // at the correct offset within the VMO.
    for i in 0..e_phnum {
        let ph = &data[e_phoff + i * e_phentsize..];
        let p_type = u32::from_le_bytes(ph[0..4].try_into().unwrap());
        if p_type != PT_LOAD {
            continue;
        }
        let p_offset = u64::from_le_bytes(ph[8..16].try_into().unwrap()) as usize;
        let p_vaddr = u64::from_le_bytes(ph[16..24].try_into().unwrap()) as usize;
        let p_filesz = u64::from_le_bytes(ph[32..40].try_into().unwrap()) as usize;

        if p_filesz > 0 && p_offset + p_filesz <= data.len() {
            check(
                "vmo_write(seg)",
                zx_vmo_write(
                    code_vmo,
                    &data[p_offset..p_offset + p_filesz],
                    (p_vaddr - elf_base) as u64,
                ),
            );
        }
    }

    // Make executable before mapping so PERM_EXECUTE is allowed.
    let mut exec_vmo: HandleValue = ZX_HANDLE_INVALID;
    check(
        "vmo_replace_as_executable",
        zx_vmo_replace_as_executable(code_vmo, ZX_HANDLE_INVALID, &mut exec_vmo),
    );
    code_vmo = exec_vmo;

    // Map the entire VMO into the child process's VMAR.
    // Let the VMAR allocator choose the address — the entry point is
    // computed as mapped_addr + (e_entry - elf_base). For PIE binaries
    // (elf_base=0), any address works because relocations are applied.
    // For non-PIE binaries, this only works if the link base matches
    // the VMAR's allocation (which it does when the link base equals
    // USER_ASPACE_BASE and the VMAR is empty).
    let vm_flags = ZX_VM_MAP_RANGE | ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE;

    let mut mapped_addr: usize = 0;
    // SAFETY: fresh mapping into the target process's VMAR — no live
    // mapping is replaced.
    check("vmar_map(elf)", unsafe {
        zx_vmar_map(
            vmar,
            vm_flags,
            0, // offset ignored for non-SPECIFIC maps
            code_vmo,
            0,
            vmo_size,
            &mut mapped_addr,
        )
    });

    // Apply ELF relocations. The load bias = mapped_addr - elf_base.
    // For PIE binaries (elf_base=0), load_bias = mapped_addr.
    // For non-PIE binaries, there are no RELA entries so this is a no-op.
    apply_elf_relocations(
        data,
        e_phoff,
        e_phentsize,
        e_phnum,
        code_vmo,
        mapped_addr,
        elf_base,
    );

    // Return the entry point (absolute address) and the end of the
    // mapping (absolute address, for placing stack/vDSO after it).
    let map_end_offset = mapped_addr + vmo_size;
    let entry = mapped_addr + (e_entry - elf_base);
    debug_print(b"userstart: ELF loaded\n");
    (entry, map_end_offset)
}

/// Fallback: load flat binary (no ELF headers).
fn load_flat(data: &[u8], vmar: HandleValue) -> (usize, usize) {
    let code_size = data.len();
    let code_pages = code_size.div_ceil(page_size());
    let map_size = code_pages * page_size();

    let mut code_vmo: HandleValue = ZX_HANDLE_INVALID;
    check(
        "vmo_create",
        zx_vmo_create(map_size as u64, 0, &mut code_vmo),
    );
    check("vmo_write", zx_vmo_write(code_vmo, &data[..code_size], 0));
    let mut exec_vmo: HandleValue = ZX_HANDLE_INVALID;
    check(
        "vmo_replace_as_executable",
        zx_vmo_replace_as_executable(code_vmo, ZX_HANDLE_INVALID, &mut exec_vmo),
    );
    code_vmo = exec_vmo;

    let code_base: usize = 0x10000;
    let mut entry_addr: usize = 0;
    // SAFETY: fresh SPECIFIC mapping at code_base in the target
    // process's VMAR — the range was just allocated, nothing live is
    // replaced.
    check("vmar_map(flat)", unsafe {
        zx_vmar_map(
            vmar,
            ZX_VM_PERM_READ | ZX_VM_PERM_EXECUTE | ZX_VM_SPECIFIC | ZX_VM_MAP_RANGE,
            code_base,
            code_vmo,
            0,
            map_size,
            &mut entry_addr,
        )
    });
    (code_base, code_base + map_size)
}

/// Panic handler.
///
/// Prints a fixed message and exits. We intentionally avoid accessing
/// `PanicInfo::location()` because userstart is built with
/// `debug = false` in release mode, which can produce invalid string
/// pointers for the file path, causing a kernel GPF when passed to
/// `zx_debug_write`.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    debug_write(b"userstart: PANIC: ");
    // Use a fmt::Write adapter to capture formatted panic messages
    // (as_str() returns None for messages with format placeholders).
    struct DebugWriter;
    impl core::fmt::Write for DebugWriter {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            debug_write(s.as_bytes());
            Ok(())
        }
    }
    use core::fmt::Write;
    let _ = write!(DebugWriter, "{}", info.message());
    debug_write(b"\n");
    process_exit(1);
}
