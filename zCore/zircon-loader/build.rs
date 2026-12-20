//! Build script for zircon-loader.
//!
//! When `VDSO_BIN` is not set, generates a minimal ELF shared library
//! containing syscall trampolines from `zx-syscall-numbers.h`. This
//! avoids requiring a C cross-compiler — the ELF is constructed as
//! raw bytes in pure Rust.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

/// Copy `src` into `OUT_DIR` under a content-hashed name and return the
/// destination.
///
/// `include_bytes!(env!("…"))` does not make rustc track the binary file
/// unless `-Zbinary-dep-depinfo` is enabled. `cargo:rerun-if-changed` only
/// re-runs this build script; it does not force the crate to recompile when
/// the script emits the same directives. Passing a content-hashed path via
/// `rustc-env` makes the emitted value change whenever the bytes change, so
/// cargo rebuilds the crate and embeds the new binary (zBI/userstart/vDSO).
fn embed_hashed(out: &Path, src: &Path) -> PathBuf {
    let bytes = std::fs::read(src).unwrap_or_else(|e| panic!("cannot read {}: {e}", src.display()));
    println!("cargo:rerun-if-changed={}", src.display());
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let name = format!(
        "{}-{:016x}",
        src.file_name().unwrap_or_default().to_string_lossy(),
        hasher.finish()
    );
    let dst = out.join(name);
    if !dst.exists() {
        std::fs::write(&dst, &bytes).unwrap();
    }
    dst
}

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    println!("cargo:rerun-if-env-changed=USERSTART_ELF");
    println!("cargo:rerun-if-env-changed=ZCORE_MAX_CPUS");
    if let Ok(path) = std::env::var("USERSTART_ELF") {
        let dst = embed_hashed(&out, Path::new(&path));
        println!("cargo:rustc-env=USERSTART_ELF={}", dst.display());
    } else {
        let stub = out.join("empty_userstart.elf");
        std::fs::write(stub.as_path(), b"").unwrap();
        println!("cargo:rustc-env=USERSTART_ELF={}", stub.display());
    }

    // For Zircon mode: if USERSPACE_ZBI is not set, generate an empty stub
    // so include_bytes! doesn't fail. The rootfs-based boot path doesn't
    // need the embedded ZBI.
    println!("cargo:rerun-if-env-changed=USERSPACE_ZBI");
    if let Ok(path) = std::env::var("USERSPACE_ZBI") {
        let dst = embed_hashed(&out, Path::new(&path));
        println!("cargo:rustc-env=USERSPACE_ZBI={}", dst.display());
    } else {
        let stub = out.join("empty.zbi");
        std::fs::write(stub.as_path(), b"").unwrap();
        println!("cargo:rustc-env=USERSPACE_ZBI={}", stub.display());
    }

    println!("cargo:rerun-if-env-changed=VDSO_BIN");
    if let Ok(vdso_path) = std::env::var("VDSO_BIN") {
        let dst = embed_hashed(&out, Path::new(&vdso_path));
        println!("cargo:rustc-env=VDSO_BIN={}", dst.display());
    } else {
        let target = std::env::var("TARGET").unwrap_or_default();

        // Use prebuilt Fuchsia vDSO for x86_64 if available.
        // Prefer the matching prebuilt Fuchsia vDSO for the target
        // architecture. These carry Fuchsia's fixed VDSO_SYSCALL_*
        // layout and dynsym, which the prebuilt core-tests binaries use
        // (a generated layout makes internal-vDSO calls land in the
        // wrong place). Fall back to generating one only when no
        // prebuilt exists for the target.
        let prebuilt_vdso = if target.contains("x86_64") {
            Some(PathBuf::from(
                "../../prebuilt/zircon-test/x86_64/libzircon-vdso.so",
            ))
        } else if target.contains("aarch64") {
            Some(PathBuf::from(
                "../../prebuilt/zircon-test/aarch64/libzircon-vdso.so",
            ))
        } else {
            None
        };

        if let Some(path) = prebuilt_vdso.as_ref().filter(|p| p.exists()) {
            let vdso_path = path.canonicalize().unwrap();
            let dst = embed_hashed(&out, &vdso_path);
            println!("cargo:rustc-env=VDSO_BIN={}", dst.display());
            // aarch64 prebuilt selected
        } else if target.contains("x86_64") {
            panic!(
                "Prebuilt Fuchsia vDSO not found at {}. \
                 x86_64 requires prebuilt/zircon-test/x86_64/libzircon-vdso.so",
                prebuilt_vdso.unwrap().display()
            );
        } else {
            // Generate vDSO ELF from syscall numbers header for other archs.
            let header_path = PathBuf::from("../zircon-syscall/src/zx-syscall-numbers.h");
            println!("cargo:rerun-if-changed={}", header_path.display());

            let vdso_path = out.join("vdso.so");
            if target.contains("aarch64") {
                generate_vdso_elf(&header_path, &vdso_path, Arch::Aarch64);
            } else if target.contains("riscv64") {
                generate_vdso_elf(&header_path, &vdso_path, Arch::Riscv64);
            } else {
                // Host build or unknown arch — empty stub
                std::fs::write(&vdso_path, b"").unwrap();
            }
            let dst = embed_hashed(&out, &vdso_path);
            println!("cargo:rustc-env=VDSO_BIN={}", dst.display());
        }
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Arch {
    X86_64,
    Aarch64,
    Riscv64,
}

/// Parse syscall names and numbers from zx-syscall-numbers.h.
fn parse_syscalls(header: &std::path::Path) -> Vec<(String, u32)> {
    let data = std::fs::read_to_string(header).expect("cannot read zx-syscall-numbers.h");
    let mut syscalls = Vec::new();
    for line in data.lines() {
        if !line.starts_with("#define ZX_SYS_") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let name = &parts[1][7..]; // strip "ZX_SYS_"
        if name == "COUNT" {
            continue;
        }
        let num: u32 = match parts[2].parse() {
            Ok(n) => n,
            Err(_) => continue,
        };
        syscalls.push((name.to_string(), num));
    }
    syscalls
}

/// Syscalls Fuchsia's vDSO marks BLOCKING_SYSCALL: a suspension can make
/// them return ZX_ERR_INTERNAL_INTR_RETRY (-6) and the wrapper must
/// re-issue the call with the original arguments.
fn is_blocking_syscall(name: &str) -> bool {
    matches!(
        name,
        "futex_wait"
            | "interrupt_wait"
            | "nanosleep"
            | "object_wait_many"
            | "object_wait_one"
            | "port_wait"
            | "process_read_memory"
            | "process_write_memory"
            | "restricted_enter"
            | "stream_readv"
            | "stream_readv_at"
            | "stream_writev"
            | "stream_writev_at"
            | "vcpu_enter"
            | "vmo_op_range"
            | "vmo_read"
            | "vmo_write"
    )
}

/// Generate trampoline machine code for one syscall.
fn trampoline_code(arch: Arch, num: u32, retry: bool) -> Vec<u8> {
    match arch {
        Arch::X86_64 => {
            // mov %rcx, %r10; mov $num, %eax; syscall; ret
            // The C calling convention puts arg4 in rcx, but the
            // `syscall` instruction clobbers rcx (saves RIP there).
            // We save rcx to r10 before syscall.
            let mut code = vec![
                0x49, 0x89, 0xca, // mov %rcx, %r10
                0xb8, // mov imm32, %eax
            ];
            code.extend_from_slice(&num.to_le_bytes());
            code.extend_from_slice(&[0x0f, 0x05]); // syscall
            code.push(0xc3); // ret
            code
        }
        Arch::Aarch64 => {
            // movz x16, #num; svc #0; ret
            // movz x16, #num => 0xd2800010 | (num << 5)
            let movz = 0xd280_0010u32 | ((num & 0xFFFF) << 5);
            let svc = 0xd400_0001u32; // svc #0
            let ret = 0xd65f_03c0u32; // ret
            let mut code = Vec::new();
            if !retry {
                code.extend_from_slice(&movz.to_le_bytes());
                code.extend_from_slice(&svc.to_le_bytes());
                code.extend_from_slice(&ret.to_le_bytes());
                return code;
            }
            // Blocking syscall: retry while x0 == ZX_ERR_INTERNAL_INTR_RETRY
            // (-6). x0-x7 are clobbered by the syscall (x0 is the return
            // value), so save them on the stack and restore before each
            // svc. This mirrors Fuchsia's C++ syscall-wrapper retry loop.
            let stp = |rt: u32, rt2: u32, imm7: u32| {
                0xA900_0000u32 | (imm7 << 15) | (rt2 << 10) | (31 << 5) | rt
            };
            let ldp = |rt: u32, rt2: u32, imm7: u32| {
                0xA940_0000u32 | (imm7 << 15) | (rt2 << 10) | (31 << 5) | rt
            };
            let sub_sp = 0xD101_03FFu32; // sub sp, sp, #64
            let add_sp = 0x9101_03FFu32; // add sp, sp, #64
            let cmn_x0_6 = 0xB100_181Fu32; // cmn x0, #6
                                           // b.eq back to the first ldp (7 instructions back from itself)
            let b_eq_loop = 0x5400_0000u32 | ((-7i32 as u32 & 0x7FFFF) << 5);
            code.extend_from_slice(&sub_sp.to_le_bytes());
            code.extend_from_slice(&stp(0, 1, 0).to_le_bytes());
            code.extend_from_slice(&stp(2, 3, 2).to_le_bytes());
            code.extend_from_slice(&stp(4, 5, 4).to_le_bytes());
            code.extend_from_slice(&stp(6, 7, 6).to_le_bytes());
            code.extend_from_slice(&ldp(0, 1, 0).to_le_bytes());
            code.extend_from_slice(&ldp(2, 3, 2).to_le_bytes());
            code.extend_from_slice(&ldp(4, 5, 4).to_le_bytes());
            code.extend_from_slice(&ldp(6, 7, 6).to_le_bytes());
            code.extend_from_slice(&movz.to_le_bytes());
            code.extend_from_slice(&svc.to_le_bytes());
            code.extend_from_slice(&cmn_x0_6.to_le_bytes());
            code.extend_from_slice(&b_eq_loop.to_le_bytes());
            code.extend_from_slice(&add_sp.to_le_bytes());
            code.extend_from_slice(&ret.to_le_bytes());
            code
        }
        Arch::Riscv64 => {
            // li a7, num; ecall; ret
            let mut code = Vec::new();
            if num < 2048 {
                // addi a7, x0, num
                let addi = 0x0000_0893u32 | (num << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            } else {
                let hi = (num + 0x800) >> 12;
                let lo = (num as i32) - ((hi << 12) as i32);
                let lui = 0x0000_08b7u32 | (hi << 12);
                code.extend_from_slice(&lui.to_le_bytes());
                let addi = 0x0008_8893u32 | (((lo as u32) & 0xFFF) << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            }
            code.extend_from_slice(&0x0000_0073u32.to_le_bytes()); // ecall
            code.extend_from_slice(&0x0000_8067u32.to_le_bytes()); // ret
            code
        }
    }
}

enum VdsoFunc {
    Syscall(&'static str),
    ReturnConst(u64),
    /// thread_self: read the thread handle from TLS (fs:[0x20] on x86_64,
    /// [tpidr_el0, #0x20] on aarch64). Falls back to pseudo-handle
    /// 0xFFFF0001 if TLS is not yet initialized (value is 0).
    ThreadSelf,
    /// deadline_after: call clock_get_monotonic_via_kernel, add the
    /// first argument (nanoseconds duration) to the result, and return
    /// the absolute deadline.  Saturates to i64::MAX on overflow.
    DeadlineAfter(&'static str),
    /// Return a zx_string_view_t {data, length} pointing to an
    /// embedded NUL-terminated string.
    StringView(&'static str),
}

/// Generate code that returns a `zx_string_view_t` `{data, length}`
/// pointing to an embedded NUL-terminated string.
///
/// On x86_64: `rax` = data pointer, `rdx` = length.
/// On aarch64: `x0` = data pointer, `x1` = length.
fn string_view_code(arch: Arch, s: &str) -> Vec<u8> {
    let len = s.len();
    match arch {
        Arch::X86_64 => {
            // lea rax, [rip + <disp>]  ; 7 bytes: 48 8d 05 <disp32>
            // mov rdx, <len>           ; 10 bytes: 48 ba <imm64>
            // ret                      ; 1 byte: c3
            // <string bytes>\0
            let lea_size = 7usize;
            let mov_size = 10usize;
            let ret_size = 1usize;
            let code_size = lea_size + mov_size + ret_size;
            // RIP-relative displacement: from end of LEA instruction to string data
            let disp = (mov_size + ret_size) as i32;
            let mut code = Vec::new();
            // lea rax, [rip + disp]
            code.extend_from_slice(&[0x48, 0x8d, 0x05]);
            code.extend_from_slice(&disp.to_le_bytes());
            // mov rdx, len
            code.extend_from_slice(&[0x48, 0xba]);
            code.extend_from_slice(&(len as u64).to_le_bytes());
            // ret
            code.push(0xc3);
            assert_eq!(code.len(), code_size);
            // string data (NUL-terminated)
            code.extend_from_slice(s.as_bytes());
            code.push(0);
            code
        }
        Arch::Aarch64 => {
            // adr x0, #<offset>   ; PC-relative load of string address
            // mov x1, #<len>      ; string length
            // ret
            // <string bytes>\0
            let instr_size = 4usize;
            let num_instrs = 3usize; // adr, mov, ret
            let code_size = num_instrs * instr_size;
            let str_offset = code_size as i32; // offset from adr to string

            let mut code = Vec::new();
            // adr x0, #str_offset: 0x10000000 | (immlo << 29) | (immhi << 5) | Rd
            let immlo = (str_offset & 0x3) as u32;
            let immhi = ((str_offset >> 2) & 0x7FFFF) as u32;
            let adr = 0x10000000u32 | (immlo << 29) | (immhi << 5) | 0; // x0
            code.extend_from_slice(&adr.to_le_bytes());
            // movz x1, #len
            let movz = 0xD2800001u32 | ((len as u32 & 0xFFFF) << 5);
            code.extend_from_slice(&movz.to_le_bytes());
            // ret
            code.extend_from_slice(&0xD65F03C0u32.to_le_bytes());
            assert_eq!(code.len(), code_size);
            // string data
            code.extend_from_slice(s.as_bytes());
            code.push(0);
            code
        }
        Arch::Riscv64 => {
            // auipc a0, 0          ; load PC
            // addi a0, a0, <off>   ; add offset to string
            // li a1, <len>         ; length
            // ret
            // <string bytes>\0
            let instr_size = 4usize;
            let num_instrs = 4usize;
            let code_size = num_instrs * instr_size;
            let str_offset = code_size as i32;

            let mut code = Vec::new();
            // auipc a0, 0: 0x00000517
            code.extend_from_slice(&0x00000517u32.to_le_bytes());
            // addi a0, a0, str_offset: imm[11:0] | rs1 | funct3=000 | rd | 0010011
            let addi =
                ((str_offset as u32 & 0xFFF) << 20) | (10 << 15) | (0 << 12) | (10 << 7) | 0x13;
            code.extend_from_slice(&addi.to_le_bytes());
            // li a1, len: addi a1, x0, len
            let li = ((len as u32 & 0xFFF) << 20) | (0 << 15) | (0 << 12) | (11 << 7) | 0x13;
            code.extend_from_slice(&li.to_le_bytes());
            // ret: jalr x0, x1, 0
            code.extend_from_slice(&0x00008067u32.to_le_bytes());
            assert_eq!(code.len(), code_size);
            code.extend_from_slice(s.as_bytes());
            code.push(0);
            code
        }
    }
}

/// Generate code that returns a constant value in rax/x0/a0.
fn return_const_code(arch: Arch, val: u64) -> Vec<u8> {
    match arch {
        Arch::X86_64 => {
            // mov $val, %rax; ret
            let mut code = vec![0x48, 0xb8]; // movabs imm64, %rax
            code.extend_from_slice(&val.to_le_bytes());
            code.push(0xc3); // ret
            code
        }
        Arch::Aarch64 => {
            // movz x0, #lo16; movk x0, #hi16, lsl #16; ret
            let lo = (val & 0xFFFF) as u32;
            let hi = ((val >> 16) & 0xFFFF) as u32;
            let movz = 0xd280_0000u32 | (lo << 5); // movz x0, #lo
            let ret = 0xd65f_03c0u32;
            let mut code = Vec::new();
            code.extend_from_slice(&movz.to_le_bytes());
            if hi != 0 {
                let movk = 0xf2a0_0000u32 | (hi << 5); // movk x0, #hi, lsl #16
                code.extend_from_slice(&movk.to_le_bytes());
            }
            code.extend_from_slice(&ret.to_le_bytes());
            code
        }
        Arch::Riscv64 => {
            // li a0, val; ret
            let mut code = Vec::new();
            if val < 2048 {
                let addi = 0x0000_0513u32 | ((val as u32) << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            } else {
                // lui + addi for larger values
                let hi = ((val as u32) + 0x800) >> 12;
                let lo = (val as i32) - ((hi << 12) as i32);
                let lui = 0x0000_0537u32 | (hi << 12);
                code.extend_from_slice(&lui.to_le_bytes());
                let addi = 0x0005_0513u32 | (((lo as u32) & 0xFFF) << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            }
            code.extend_from_slice(&0x0000_8067u32.to_le_bytes()); // ret
            code
        }
    }
}

/// Generate code for `zx_deadline_after(nanoseconds)`:
/// calls clock_get_monotonic_via_kernel to get `now`, adds `nanoseconds`,
/// and returns `now + nanoseconds` (saturated to i64::MAX on overflow).
fn deadline_after_code(arch: Arch, clock_syscall_num: u32) -> Vec<u8> {
    match arch {
        Arch::X86_64 => {
            // x86-64 C ABI: rdi = nanoseconds (first arg)
            //   push %rbx                    ; save callee-saved reg
            //   mov  %rdi, %rbx              ; save nanoseconds
            //   mov  $num, %eax              ; clock_get_monotonic syscall num
            //   syscall                      ; rax = now
            //   add  %rbx, %rax              ; rax = now + nanoseconds
            //   jno  +10                     ; skip saturation if no overflow
            //   movabs $0x7FFFFFFFFFFFFFFF, %rax  ; saturate to i64::MAX
            //   pop  %rbx
            //   ret
            let mut code = Vec::new();
            code.push(0x53); // push %rbx
            code.extend_from_slice(&[0x48, 0x89, 0xfb]); // mov %rdi, %rbx
            code.push(0xb8); // mov imm32, %eax
            code.extend_from_slice(&clock_syscall_num.to_le_bytes());
            code.extend_from_slice(&[0x0f, 0x05]); // syscall
            code.extend_from_slice(&[0x48, 0x01, 0xd8]); // add %rbx, %rax
            code.extend_from_slice(&[0x71, 0x0a]); // jno +10 (skip saturation)
            code.extend_from_slice(&[0x48, 0xb8]); // movabs imm64, %rax
            code.extend_from_slice(&i64::MAX.to_le_bytes()); // 0x7FFFFFFFFFFFFFFF
            code.push(0x5b); // pop %rbx
            code.push(0xc3); // ret
            code
        }
        Arch::Aarch64 => {
            // aarch64: x0 = nanoseconds
            //   mov  x9, x0                   ; save nanoseconds in scratch reg
            //   mov  x16, #num                ; syscall number
            //   svc  #0                       ; x0 = now
            //   adds x0, x0, x9               ; x0 = now + nanoseconds, set flags
            //   b.vc +8                       ; skip saturation if no overflow
            //   mov  x0, #0x7FFFFFFFFFFFFFFF  ; saturate
            //   ret
            let mut code = Vec::new();
            // mov x9, x0 => aa0003e9
            code.extend_from_slice(&0xaa00_03e9u32.to_le_bytes());
            // movz x16, #num
            let movz = 0xd280_0010u32 | ((clock_syscall_num & 0xFFFF) << 5);
            code.extend_from_slice(&movz.to_le_bytes());
            // svc #0
            code.extend_from_slice(&0xd400_0001u32.to_le_bytes());
            // adds x0, x0, x9
            code.extend_from_slice(&0xab09_0000u32.to_le_bytes());
            // b.vc +20: skip 4 movz/movk saturation instructions + jump to ret
            // b.cond encoding: 0x54000007 | (imm19 << 5), imm19 = 20/4 = 5
            code.extend_from_slice(&0x5400_00a7u32.to_le_bytes());
            // Load i64::MAX into x0: movz + movk sequence
            // i64::MAX = 0x7FFF_FFFF_FFFF_FFFF
            // movz x0, #0xFFFF
            code.extend_from_slice(&0xd29f_ffe0u32.to_le_bytes());
            // movk x0, #0xFFFF, lsl #16
            code.extend_from_slice(&0xf2bf_ffe0u32.to_le_bytes());
            // movk x0, #0xFFFF, lsl #32
            code.extend_from_slice(&0xf2df_ffe0u32.to_le_bytes());
            // movk x0, #0x7FFF, lsl #48
            code.extend_from_slice(&0xf2ef_ffe0u32.to_le_bytes());
            // ret
            code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes());
            code
        }
        Arch::Riscv64 => {
            // riscv64: a0 = nanoseconds
            //   mv   t0, a0       ; save nanoseconds
            //   li   a7, num      ; syscall number
            //   ecall             ; a0 = now
            //   add  a0, a0, t0   ; a0 = now + nanoseconds
            //   ret
            // (no overflow saturation for riscv — practical timestamps won't overflow)
            let mut code = Vec::new();
            // mv t0, a0 => addi t0, a0, 0 => 0x00050293
            code.extend_from_slice(&0x0005_0293u32.to_le_bytes());
            if clock_syscall_num < 2048 {
                // addi a7, x0, num
                let addi = 0x0000_0893u32 | (clock_syscall_num << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            } else {
                let hi = (clock_syscall_num + 0x800) >> 12;
                let lo = (clock_syscall_num as i32) - ((hi << 12) as i32);
                let lui = 0x0000_08b7u32 | (hi << 12);
                code.extend_from_slice(&lui.to_le_bytes());
                let addi = 0x0008_8893u32 | (((lo as u32) & 0xFFF) << 20);
                code.extend_from_slice(&addi.to_le_bytes());
            }
            code.extend_from_slice(&0x0000_0073u32.to_le_bytes()); // ecall
                                                                   // add a0, a0, t0 => 0x00550533
            code.extend_from_slice(&0x0055_0533u32.to_le_bytes());
            code.extend_from_slice(&0x0000_8067u32.to_le_bytes()); // ret
            code
        }
    }
}

/// Generate code for `_zx_thread_self()`:
/// Reads the thread handle from TLS at offset 0x20.
/// If the value is 0 (TLS not yet initialized by libc), returns the
/// pseudo-handle 0xFFFF0001 as a fallback for the bootstrap period.
fn thread_self_code(arch: Arch) -> Vec<u8> {
    match arch {
        Arch::X86_64 => {
            // mov eax, dword ptr fs:[0x20]   ; read TLS thread handle
            // test eax, eax                   ; is it zero?
            // jnz done                        ; if not, return it
            // mov eax, 0xFFFF0001             ; fallback pseudo-handle
            // done: ret
            let mut code = Vec::new();
            code.extend_from_slice(&[0x64, 0x8b, 0x04, 0x25]); // mov eax, fs:[imm32]
            code.extend_from_slice(&0x20u32.to_le_bytes()); // offset 0x20
            code.extend_from_slice(&[0x85, 0xc0]); // test eax, eax
            code.extend_from_slice(&[0x75, 0x05]); // jnz +5 (skip mov)
            code.push(0xb8); // mov eax, imm32
            code.extend_from_slice(&0xFFFF_0001u32.to_le_bytes());
            code.push(0xc3); // ret
            code
        }
        Arch::Aarch64 => {
            // Fuchsia's aarch64 libc places `struct pthread` *below* the
            // thread pointer (TLS_ABOVE_TP): the 16-byte tcbhead_t and the
            // tp_abi_t sit at the very end, and `handle_` is the first data
            // member of the struct.  So the thread handle is at
            //   tp - (sizeof(struct pthread) - ABI_TCBHEAD_SIZE)
            // rather than the small positive offset used on x86_64.
            //
            // For the pinned aarch64 prebuilt libc, sizeof(struct pthread) is
            // 1232 and ABI_TCBHEAD_SIZE is 16, so the handle lives at
            // tp - 1216.  This mirrors the x86_64 `fs:[0x20]` read above.
            //
            // mrs x0, tpidr_el0              ; read TLS/thread pointer
            // sub x0, x0, #1216              ; point at struct pthread base
            // ldr w0, [x0]                   ; load handle_ (first member)
            // cbnz w0, done                  ; if non-zero, return it
            // mov w0, #0x0001                ; fallback pseudo-handle
            // movk w0, #0xFFFF, lsl #16
            // done: ret
            let mut code = Vec::new();
            // mrs x0, tpidr_el0 = 0xd53bd040
            code.extend_from_slice(&0xd53b_d040u32.to_le_bytes());
            // sub x0, x0, #1216 = 0xd1130000
            code.extend_from_slice(&0xd113_0000u32.to_le_bytes());
            // ldr w0, [x0] = 0xb9400000
            code.extend_from_slice(&0xb940_0000u32.to_le_bytes());
            // cbnz w0, +12 (skip movz+movk) = 0x35000060
            code.extend_from_slice(&0x3500_0060u32.to_le_bytes());
            // movz w0, #0x0001 = 0x52800020
            code.extend_from_slice(&0x5280_0020u32.to_le_bytes());
            // movk w0, #0xFFFF, lsl #16 = 0x72bfffe0
            code.extend_from_slice(&0x72bf_ffe0u32.to_le_bytes());
            // ret = 0xd65f03c0
            code.extend_from_slice(&0xd65f_03c0u32.to_le_bytes());
            code
        }
        Arch::Riscv64 => {
            // Read thread pointer register (tp) and load handle at offset 0x20
            // lw a0, 0x20(tp)               ; load handle from TLS
            // bnez a0, done                  ; if non-zero, return
            // li a0, 0xFFFF0001              ; fallback
            // done: ret
            let mut code = Vec::new();
            // lw a0, 0x20(tp) => 0x02042503
            code.extend_from_slice(&0x0204_2503u32.to_le_bytes());
            // bnez a0, +8 => 0x00051463
            code.extend_from_slice(&0x0005_1463u32.to_le_bytes());
            // lui a0, 0x00010 (upper 20 bits of 0xFFFF0001)
            // This is tricky for riscv. Just use the pseudo-handle as a simple constant.
            // lui a0, 0xFFFF0 => split into lui + addi
            let val = 0xFFFF_0001u32;
            let hi = ((val as i32 + 0x800) >> 12) as u32;
            let lo = (val as i32 - ((hi << 12) as i32)) as u32;
            let lui = 0x0000_0537u32 | (hi << 12);
            code.extend_from_slice(&lui.to_le_bytes());
            let addi = 0x0005_0513u32 | ((lo & 0xFFF) << 20);
            code.extend_from_slice(&addi.to_le_bytes());
            // fix bnez offset: now need to skip lui+addi = 8 bytes = 2 instrs
            // bnez a0, +12 (skip lui+addi+ret? no, skip to ret after them)
            // Actually bnez should jump to ret which is after the fallback.
            // Let me restructure: bnez jumps past lui+addi to ret.
            // bnez a0, +12 => 0x00051663
            code[4..8].copy_from_slice(&0x0005_1663u32.to_le_bytes());
            code.extend_from_slice(&0x0000_8067u32.to_le_bytes()); // ret
            code
        }
    }
}

/// ELF constants
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_R: u32 = 4;
const PF_X: u32 = 1;
const DT_HASH: i64 = 4;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_STRSZ: i64 = 10;
const DT_SYMENT: i64 = 11;
const DT_SONAME: i64 = 14;
const DT_NULL: i64 = 0;
const STB_GLOBAL: u8 = 1;
const STT_FUNC: u8 = 2;

/// Generate a minimal ELF shared library with syscall trampolines.
fn generate_vdso_elf(header: &std::path::Path, output: &std::path::Path, arch: Arch) {
    let syscalls = parse_syscalls(header);
    if syscalls.is_empty() {
        std::fs::write(output, b"").unwrap();
        return;
    }

    let (ei_class, ei_data, e_machine, ehdr_size, phdr_size, sym_size) = match arch {
        Arch::X86_64 => (2u8, 1u8, 62u16, 64usize, 56usize, 24usize),
        Arch::Aarch64 => (2, 1, 183, 64, 56, 24),
        Arch::Riscv64 => (2, 1, 243, 64, 56, 24),
    };

    // Build symbol names: for each syscall, _zx_foo and zx_foo
    let mut dynstr = vec![0u8]; // start with null byte
    let soname_off = dynstr.len();
    dynstr.extend_from_slice(b"libzircon.so\0");

    struct SymEntry {
        name_off: u32,
        code_offset: usize,
    }

    let mut text = Vec::new();
    let mut sym_entries = Vec::new();

    for (name, num) in &syscalls {
        let code = trampoline_code(arch, *num, is_blocking_syscall(name));
        let code_off = text.len();

        let name1 = format!("_zx_{name}\0");
        let name1_off = dynstr.len();
        dynstr.extend_from_slice(name1.as_bytes());
        sym_entries.push(SymEntry {
            name_off: name1_off as u32,
            code_offset: code_off,
        });

        let name2 = format!("zx_{name}\0");
        let name2_off = dynstr.len();
        dynstr.extend_from_slice(name2.as_bytes());
        sym_entries.push(SymEntry {
            name_off: name2_off as u32,
            code_offset: code_off,
        });

        text.extend_from_slice(&code);
    }

    // Add vDSO-only wrapper functions.
    // These are userspace functions in Fuchsia's vDSO that either:
    // - Return constants (page_size, num_cpus, physmem)
    // - Wrap kernel syscalls (clock_get_monotonic, deadline_after)
    // - Provide convenience APIs (channel_call, cprng_draw)
    //
    // For now, map them to their underlying syscalls or return constants.
    // This is sufficient for ld.so.1 to bootstrap.
    let vdso_wrappers: &[(&str, VdsoFunc)] = &[
        // Map to underlying kernel syscalls
        (
            "clock_get_monotonic",
            VdsoFunc::Syscall("clock_get_monotonic_via_kernel"),
        ),
        (
            "clock_get_boot",
            VdsoFunc::Syscall("clock_get_boot_via_kernel"),
        ),
        ("ticks_get", VdsoFunc::Syscall("ticks_get_via_kernel")),
        (
            "deadline_after",
            VdsoFunc::DeadlineAfter("clock_get_monotonic_via_kernel"),
        ),
        ("channel_call", VdsoFunc::Syscall("channel_call_noretry")),
        ("cprng_draw", VdsoFunc::Syscall("cprng_draw_once")),
        // Return constants
        (
            "system_get_page_size",
            VdsoFunc::ReturnConst({
                // Must match hal::PAGE_SIZE for the target architecture.
                let target = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
                let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
                if target == "aarch64" && target_os == "macos" {
                    16384
                } else {
                    4096
                }
            }),
        ),
        (
            "system_get_num_cpus",
            VdsoFunc::ReturnConst({
                let max_cpus: u64 = std::env::var("ZCORE_MAX_CPUS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                max_cpus
            }),
        ),
        ("system_get_physmem", VdsoFunc::ReturnConst(0)),
        ("ticks_per_second", VdsoFunc::ReturnConst(1_000_000_000)),
        // thread_self reads the real per-thread handle from TLS
        // (fs:[0x20] on x86_64). Falls back to pseudo-handle 0xFFFF0001
        // during early bootstrap before libc's SetStartHandles runs.
        ("thread_self", VdsoFunc::ThreadSelf),
        // The aarch64 prebuilt libzircon.so is a stub whose
        // _zx_process_self/_zx_vmar_root_self entries must resolve to
        // vDSO trampolines (the x86_64 prebuilt carries real code).
        // Return the kernel-recognized pseudo-handles.
        ("process_self", VdsoFunc::ReturnConst(0xFFFF_0002)),
        ("vmar_root_self", VdsoFunc::ReturnConst(0xFFFF_0003)),
        // status_get_string: returns a pointer to a status string.
        // Stub returns NULL — callers must handle NULL. This is needed
        // because ld.so.1 calls it via PLT before lazy binding works.
        ("status_get_string", VdsoFunc::ReturnConst(0)),
        (
            "utc_reference_swap",
            VdsoFunc::Syscall("utc_reference_swap"),
        ),
        ("utc_reference_get", VdsoFunc::Syscall("utc_reference_get")),
        ("system_get_dcache_line_size", VdsoFunc::ReturnConst(64)),
        ("system_get_features", VdsoFunc::ReturnConst(0)),
        // Newer Fuchsia symbols needed by core-tests-standalone
        (
            "channel_call_etc",
            VdsoFunc::Syscall("channel_call_etc_noretry"),
        ),
        (
            "handle_check_valid",
            VdsoFunc::Syscall("handle_check_valid"),
        ),
        (
            "system_get_version_string",
            VdsoFunc::StringView("zcore-0.1.0"),
        ),
        ("exception_get_string", VdsoFunc::ReturnConst(0)), // stub: null
        (
            "ticks_get_boot",
            VdsoFunc::Syscall("clock_get_boot_via_kernel"),
        ),
    ];

    for (name, func) in vdso_wrappers {
        let code = match func {
            VdsoFunc::Syscall(target) => {
                // Find the syscall number for the target
                if let Some((_, num)) = syscalls.iter().find(|(n, _)| n == target) {
                    trampoline_code(arch, *num, is_blocking_syscall(target))
                } else {
                    return_const_code(arch, 0) // fallback
                }
            }
            VdsoFunc::ReturnConst(val) => return_const_code(arch, *val),
            VdsoFunc::DeadlineAfter(clock_syscall) => {
                if let Some((_, num)) = syscalls.iter().find(|(n, _)| n == clock_syscall) {
                    deadline_after_code(arch, *num)
                } else {
                    return_const_code(arch, 0) // fallback
                }
            }
            VdsoFunc::ThreadSelf => thread_self_code(arch),
            VdsoFunc::StringView(s) => string_view_code(arch, s),
        };
        let code_off = text.len();

        // Check if symbol already exists (some might overlap with syscalls)
        let name1 = format!("_zx_{name}\0");
        let already_exists = sym_entries.iter().any(|e| {
            let existing = &dynstr[e.name_off as usize..];
            let end = existing.iter().position(|&b| b == 0).unwrap_or(0);
            &existing[..end] == name1[..name1.len() - 1].as_bytes()
        });
        if already_exists {
            continue;
        }

        let name1_off = dynstr.len();
        dynstr.extend_from_slice(name1.as_bytes());
        sym_entries.push(SymEntry {
            name_off: name1_off as u32,
            code_offset: code_off,
        });

        let name2 = format!("zx_{name}\0");
        let name2_off = dynstr.len();
        dynstr.extend_from_slice(name2.as_bytes());
        sym_entries.push(SymEntry {
            name_off: name2_off as u32,
            code_offset: code_off,
        });

        text.extend_from_slice(&code);
    }

    let nsyms = sym_entries.len() + 1; // +1 for null symbol

    // Layout: [ELF header] [Phdrs] [.hash] [.dynsym] [.dynstr] [.text] [.dynamic]
    let num_phdrs = 2u16;
    let headers_end = ehdr_size + phdr_size * num_phdrs as usize;

    let hash_off = headers_end;
    let nbuckets = (nsyms * 4 / 3).max(1);
    let hash_size = (2 + nbuckets + nsyms) * 4;

    let dynsym_off = hash_off + hash_size;
    let dynsym_size = nsyms * sym_size;

    let dynstr_off = dynsym_off + dynsym_size;
    let dynstr_size = dynstr.len();

    let text_off = (dynstr_off + dynstr_size + 15) & !15; // align 16
    let text_size = text.len();

    let dynamic_off = (text_off + text_size + 7) & !7; // align 8
    let num_dyn_entries = 7;
    let dynamic_size = num_dyn_entries * 16;

    let file_size = dynamic_off + dynamic_size;
    let text_vaddr = text_off;

    let mut elf = vec![0u8; file_size];

    // ELF header
    elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    elf[4] = ei_class;
    elf[5] = ei_data;
    elf[6] = 1; // EV_CURRENT
    elf[16..18].copy_from_slice(&ET_DYN.to_le_bytes());
    elf[18..20].copy_from_slice(&e_machine.to_le_bytes());
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes());
    elf[52..54].copy_from_slice(&(ehdr_size as u16).to_le_bytes());
    elf[54..56].copy_from_slice(&(phdr_size as u16).to_le_bytes());
    elf[56..58].copy_from_slice(&num_phdrs.to_le_bytes());

    // Program headers
    let mut ph = ehdr_size;
    // A single read+execute PT_LOAD covers the whole image (headers, hash,
    // dynsym, dynstr, text and the dynamic section).  Keeping the dynamic
    // section in an separate read-only LOAD that starts mid-page makes
    // loaders that map each PT_LOAD with distinct permissions (Fuchsia's
    // elfldltl in libmini-process) reject the image, and page-aligning it
    // would push it into the reserved vDSO data pages at 0x7000/0x8000.
    let load0_size = dynamic_off + dynamic_size;
    write_phdr(
        &mut elf,
        ph,
        PT_LOAD,
        PF_R | PF_X,
        0,
        0,
        load0_size as u64,
        load0_size as u64,
        0x1000,
    );
    ph += phdr_size;
    write_phdr(
        &mut elf,
        ph,
        PT_DYNAMIC,
        PF_R,
        dynamic_off as u64,
        dynamic_off as u64,
        dynamic_size as u64,
        dynamic_size as u64,
        8,
    );

    // .hash (SysV)
    let mut hash_data = vec![0u32; 2 + nbuckets + nsyms];
    hash_data[0] = nbuckets as u32;
    hash_data[1] = nsyms as u32;
    for (i, sym) in sym_entries.iter().enumerate() {
        let sym_idx = i + 1;
        let name_bytes = &dynstr[sym.name_off as usize..];
        let name_end = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len());
        let h = elf_hash(&name_bytes[..name_end]);
        let bucket = (h as usize) % nbuckets;
        hash_data[2 + nbuckets + sym_idx] = hash_data[2 + bucket];
        hash_data[2 + bucket] = sym_idx as u32;
    }
    for (i, val) in hash_data.iter().enumerate() {
        let off = hash_off + i * 4;
        elf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    // .dynsym
    for (i, sym) in sym_entries.iter().enumerate() {
        let off = dynsym_off + (i + 1) * sym_size;
        let sym_vaddr = (text_vaddr + sym.code_offset) as u64;
        elf[off..off + 4].copy_from_slice(&sym.name_off.to_le_bytes());
        elf[off + 4] = (STB_GLOBAL << 4) | STT_FUNC;
        elf[off + 6..off + 8].copy_from_slice(&1u16.to_le_bytes()); // st_shndx
        elf[off + 8..off + 16].copy_from_slice(&sym_vaddr.to_le_bytes());
    }

    // .dynstr
    elf[dynstr_off..dynstr_off + dynstr_size].copy_from_slice(&dynstr);

    // .text
    elf[text_off..text_off + text_size].copy_from_slice(&text);

    // .dynamic
    let mut dyn_off = dynamic_off;
    write_dyn(&mut elf, &mut dyn_off, DT_SONAME, soname_off as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_HASH, hash_off as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_SYMTAB, dynsym_off as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_STRTAB, dynstr_off as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_STRSZ, dynstr_size as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_SYMENT, sym_size as u64);
    write_dyn(&mut elf, &mut dyn_off, DT_NULL, 0);

    std::fs::write(output, &elf).unwrap();
    eprintln!(
        "vDSO: generated {}-byte ELF with {} symbols ({} syscalls)",
        elf.len(),
        nsyms - 1,
        syscalls.len()
    );
}

fn write_phdr(
    elf: &mut [u8],
    off: usize,
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
) {
    elf[off..off + 4].copy_from_slice(&p_type.to_le_bytes());
    elf[off + 4..off + 8].copy_from_slice(&p_flags.to_le_bytes());
    elf[off + 8..off + 16].copy_from_slice(&p_offset.to_le_bytes());
    elf[off + 16..off + 24].copy_from_slice(&p_vaddr.to_le_bytes());
    elf[off + 24..off + 32].copy_from_slice(&p_vaddr.to_le_bytes());
    elf[off + 32..off + 40].copy_from_slice(&p_filesz.to_le_bytes());
    elf[off + 40..off + 48].copy_from_slice(&p_memsz.to_le_bytes());
    elf[off + 48..off + 56].copy_from_slice(&p_align.to_le_bytes());
}

fn write_dyn(elf: &mut [u8], off: &mut usize, tag: i64, val: u64) {
    elf[*off..*off + 8].copy_from_slice(&tag.to_le_bytes());
    elf[*off + 8..*off + 16].copy_from_slice(&val.to_le_bytes());
    *off += 16;
}

/// SysV ELF hash function.
fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in name {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}
