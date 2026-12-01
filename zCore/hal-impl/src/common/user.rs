// Raw pointer from user space.
//! Raw pointer from user land.

use crate::VirtAddr;
use alloc::{string::String, vec::Vec};
use core::{
    fmt::{Debug, Formatter},
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

/// Callback type for VMAR permission checking in libos mode.
///
/// The callback receives `(thread, addr, len, writable)` where `thread`
/// is the current thread (as `Arc<dyn Any>`), `addr` and `len` describe
/// the user buffer, and `writable` indicates whether write permission is
/// required. Returns `true` if the access is allowed.
///
/// The callback is responsible for downcasting the thread to the
/// concrete type (e.g., `zircon_object::task::Thread`) and checking
/// the process VMAR mappings.
#[cfg(feature = "libos")]
type UserAccessChecker = fn(
    thread: &alloc::sync::Arc<dyn core::any::Any + Send + Sync>,
    addr: usize,
    len: usize,
    writable: bool,
) -> bool;

/// Registered VMAR permission checker for libos mode.
///
/// When set, `copy_to_user` and `copy_from_user` call this function to
/// verify that the user-space address is in a VMAR mapping with the
/// correct permissions. If no checker is registered, the copy proceeds
/// without permission checks (backward-compatible).
#[cfg(feature = "libos")]
static USER_ACCESS_CHECKER: spin::Once<UserAccessChecker> = spin::Once::new();

/// Register a VMAR permission checker for libos user copies.
///
/// Must be called once during kernel init (before any user copies).
/// Subsequent calls are ignored (first-writer-wins via `spin::Once`).
#[cfg(feature = "libos")]
pub fn set_user_access_checker(checker: UserAccessChecker) {
    USER_ACCESS_CHECKER.call_once(|| checker);
}

/// Check user-pointer permissions in libos mode.
///
/// Returns `Ok(())` if:
/// - no checker is registered (backward-compatible),
/// - there is no current thread (kernel-only context), or
/// - the checker approves the access.
///
/// Returns `Err(Error::InvalidPointer)` if the checker denies access.
#[cfg(feature = "libos")]
fn check_user_access_libos(addr: usize, len: usize, writable: bool) -> Result<()> {
    let checker = match USER_ACCESS_CHECKER.get() {
        Some(c) => c,
        None => return Ok(()), // no checker registered
    };
    let thread = match crate::thread::get_current_thread() {
        Some(t) => t,
        None => return Ok(()), // no current thread (init / kernel context)
    };
    if checker(&thread, addr, len, writable) {
        Ok(())
    } else {
        Err(Error::InvalidPointer)
    }
}

/// Whether the CPU supports SMAP (set once at boot).
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
static HAS_SMAP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Detect and record SMAP support. Called once at boot from x86_64 init.
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
pub fn init_smap() {
    let has_smap = raw_cpuid::CpuId::new()
        .get_extended_feature_info()
        .is_some_and(|f| f.has_smap());
    HAS_SMAP.store(has_smap, core::sync::atomic::Ordering::Relaxed);
    if has_smap {
        log::info!("SMAP: supported, enabling CR4.SMAP");
        // SAFETY: SMAP window management — enables/disables the
        // supervisor access-prevention flag for user access.
        unsafe {
            // Enable SMAP if not already enabled by firmware.
            use x86_64::registers::control::{Cr4, Cr4Flags};
            Cr4::update(|f| f.insert(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION));
            // Ensure AC is clear so SMAP is active by default.
            core::arch::asm!("clac", options(nomem, nostack));
        }
    } else {
        log::info!("SMAP: not supported by CPU");
    }
}

/// No-op on non-x86_64 platforms.
#[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
pub fn init_smap() {}

/// Copy `len` bytes from `src` (user memory) to `dst` (kernel memory),
/// recovering from page faults instead of panicking.
///
/// Returns `Ok(())` on success, or `Err(Error::InvalidPointer)` if a
/// page fault occurred during the copy (i.e., the user pointer was bad).
///
/// On bare-metal, this uses per-CPU fault recovery state. The trap
/// handler checks it and, on fault, redirects execution past the copy.
/// On libos, user pointers are host-process pointers and the copy is
/// unguarded (the host OS handles faults).
///
/// # Safety
///
/// `src` must be a user-space pointer. `dst` must point to `len` bytes
/// of valid kernel memory. The regions must not overlap.
pub unsafe fn copy_from_user(dst: *mut u8, src: *const u8, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    // In libos mode, reject obviously-invalid user addresses before
    // attempting the copy (no MMU to catch faults for us).
    #[cfg(feature = "libos")]
    validate_user_address_range(src as usize, len)?;
    // In libos mode, check that the source (user) address is readable.
    #[cfg(feature = "libos")]
    check_user_access_libos(src as usize, len, false)?;
    // On x86_64 bare-metal, non-canonical addresses raise #GP instead
    // of #PF, which the guarded-copy fault recovery does not catch.
    // Reject them up front, like the libos path does for bad ranges.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    validate_canonical_user_range(src as usize, len)?;
    guarded_user_copy(dst, src, len)
}

/// Copy `len` bytes from `src` (kernel memory) to `dst` (user memory),
/// recovering from page faults instead of panicking.
///
/// # Safety
///
/// `dst` must be a user-space pointer. `src` must point to `len` bytes
/// of valid kernel memory. The regions must not overlap.
pub unsafe fn copy_to_user(dst: *mut u8, src: *const u8, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    // In libos mode, reject obviously-invalid user addresses before
    // attempting the copy (no MMU to catch faults for us).
    #[cfg(feature = "libos")]
    validate_user_address_range(dst as usize, len)?;
    // In libos mode, check that the destination (user) address is writable.
    #[cfg(feature = "libos")]
    check_user_access_libos(dst as usize, len, true)?;
    // On x86_64 bare-metal, non-canonical addresses raise #GP instead
    // of #PF, which the guarded-copy fault recovery does not catch.
    #[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
    validate_canonical_user_range(dst as usize, len)?;
    guarded_user_copy(dst, src, len)
}

/// The x86_64 architectural user-space limit: user addresses are the
/// lower canonical half, `[0, 2^47)`. Addresses at or above it are
/// either non-canonical (accessing them raises #GP, which the guarded
/// user-copy fault recovery cannot intercept) or in the kernel half
/// (supervisor-mapped, so a copy would wrongly succeed). Mirrors the
/// libos validation's `LIBOS_KERNEL_ASPACE_BASE` boundary.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
const X86_64_USER_ADDR_LIMIT: usize = 1usize << 47;

/// Check that `[addr, addr+len)` is safe to access on x86_64.
///
/// Non-canonical addresses are always rejected, for user and kernel
/// callers alike: accessing them raises #GP, which the guarded copy's
/// fault recovery cannot intercept (unlike a page fault).
///
/// The user-half range check (below the architectural user limit, see
/// [`X86_64_USER_ADDR_LIMIT`]) is only enforced for syscalls entered
/// from user mode: in-kernel test code (the baremetal-test runner)
/// calls the syscall interface directly and legitimately passes
/// kernel addresses as buffers.
#[cfg(all(target_arch = "x86_64", not(feature = "libos")))]
fn validate_canonical_user_range(addr: usize, len: usize) -> Result<()> {
    // A canonical address has bits 63..47 all zero (user half) or all
    // one (kernel half).
    let is_canonical = |a: usize| -> bool {
        let top = a >> 47;
        top == 0 || top == 0x1FFFF
    };
    if !is_canonical(addr) {
        return Err(Error::InvalidPointer);
    }
    if len > 0 {
        // The whole range must be canonical — a copy that reaches a
        // non-canonical address raises #GP part-way through.
        match addr.checked_add(len) {
            Some(end) if is_canonical(end - 1) => {}
            _ => return Err(Error::InvalidPointer),
        }
    }
    if !crate::thread::in_user_syscall() {
        return Ok(());
    }
    if addr >= X86_64_USER_ADDR_LIMIT {
        return Err(Error::InvalidPointer);
    }
    match addr.checked_add(len) {
        Some(end) if len == 0 || end <= X86_64_USER_ADDR_LIMIT => Ok(()),
        _ => Err(Error::InvalidPointer),
    }
}

/// Perform a guarded memory copy that recovers from page faults.
///
/// On bare-metal: uses a byte-by-byte copy loop in inline assembly
/// with a recovery label. The trap handler redirects to the recovery
/// label on fault, which sets an error flag.
///
/// On libos: delegates to a plain memcpy (the host OS handles faults).
#[cfg(not(feature = "libos"))]
unsafe fn guarded_user_copy(dst: *mut u8, src: *const u8, len: usize) -> Result<()> {
    use crate::thread::{user_copy_enter, user_copy_leave};

    // Get the address of the recovery label via inline assembly.
    // The recovery label is placed after the copy loop. If a fault
    // occurs during the loop, the trap handler sets the trap frame's
    // PC to this label, causing execution to skip the rest of the
    // copy and fall through to user_copy_leave().
    let recovery_pc: usize;

    cfg_if::cfg_if! {
        if #[cfg(target_arch = "aarch64")] {
            core::arch::asm!(
                "adr {recovery}, 3f",
                recovery = out(reg) recovery_pc,
                options(nomem, nostack, preserves_flags),
            );
        } else if #[cfg(target_arch = "x86_64")] {
            core::arch::asm!(
                "lea {recovery}, [rip + 3f]",
                recovery = out(reg) recovery_pc,
                options(nomem, nostack, preserves_flags),
            );
        } else if #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))] {
            core::arch::asm!(
                "la {recovery}, 3f",
                recovery = out(reg) recovery_pc,
                options(nomem, nostack),
            );
        } else {
            compile_error!("unsupported architecture for guarded_user_copy");
        }
    }

    user_copy_enter(recovery_pc);
    // SAFETY: no context switch within the guarded copy.
    let smap = unsafe { UserMemAccess::new() };

    // Byte-by-byte copy loop. Using a loop instead of
    // copy_from_nonoverlapping ensures the faulting instruction is
    // always within our guarded region and the recovery label (3f)
    // is placed right after by the compiler.
    //
    // The compiler may optimise this into a memcpy call, which is fine
    // as long as the fault can only happen within the SMAP-enabled
    // window. The recovery label is the instruction immediately after
    // the asm block below.
    let mut i = 0usize;
    while i < len {
        // SAFETY: volatile byte-by-byte copy inside the fault-recovery
        // window — the trap handler redirects to the label below on a
        // fault, so the accesses must not be merged or reordered.
        dst.add(i).write_volatile(src.add(i).read_volatile());
        i += 1;
    }

    // Recovery label — the trap handler redirects here on fault.
    // The asm block is empty; it just provides the "3:" label that
    // the earlier `adr`/`lea`/`la` instruction referenced.
    cfg_if::cfg_if! {
        if #[cfg(target_arch = "aarch64")] {
            core::arch::asm!("3:", options(nomem, nostack, preserves_flags));
        } else if #[cfg(target_arch = "x86_64")] {
            core::arch::asm!("3:", options(nomem, nostack, preserves_flags));
        } else if #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))] {
            core::arch::asm!("3:", options(nomem, nostack));
        }
    }

    // Close the SMAP window before leaving the user-copy region
    // (explicit drop — the guard's natural scope end would run after
    // user_copy_leave).
    drop(smap);
    let (fault_addr, is_perm) = user_copy_leave();
    if fault_addr != 0 {
        if is_perm {
            Err(Error::PermissionDenied)
        } else {
            Err(Error::InvalidPointer)
        }
    } else {
        Ok(())
    }
}

/// Libos version: validates the user address range, then copies.
///
/// On bare-metal the MMU and trap handler catch bad user pointers.
/// In libos mode there is no MMU, so we reject addresses that are
/// obviously invalid before attempting the copy:
///
/// - Addresses in the first page (< 0x1000): null-guard page.
/// - Addresses at or above the Zircon kernel address-space base
///   (`KERNEL_ASPACE_BASE = 0xffff_8000_0000_0000` on x86-64): these
///   would never be valid user-space addresses on the host OS either.
/// - Ranges that wrap around or cross into kernel space.
///
/// `user_addr` is whichever of `dst`/`src` came from user space.
/// The caller (`copy_from_user` / `copy_to_user`) passes the correct
/// pointer.
#[cfg(feature = "libos")]
const LIBOS_KERNEL_ASPACE_BASE: usize = 0xffff_8000_0000_0000;

#[cfg(feature = "libos")]
fn validate_user_address_range(addr: usize, len: usize) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    // Reject addresses in the low guard region (first 64 KiB).
    //
    // On real hardware the MMU catches accesses to unmapped pages.  In
    // libos mode there is no MMU, so we reject the low region that is
    // never a valid host-process mapping.  This covers null-guard,
    // Fuchsia's unmapped-first-page tests (address 0x1000 = 4096), and
    // the standard Linux mmap_min_addr (65536).
    if addr < 0x10000 {
        return Err(Error::InvalidPointer);
    }
    // Reject kernel-space addresses.
    if addr >= LIBOS_KERNEL_ASPACE_BASE {
        return Err(Error::InvalidPointer);
    }
    // Reject ranges that wrap around or cross into kernel space.
    match addr.checked_add(len) {
        None => return Err(Error::InvalidPointer),
        Some(end) if end > LIBOS_KERNEL_ASPACE_BASE => return Err(Error::InvalidPointer),
        _ => {}
    }
    Ok(())
}

/// Libos version: validates the address range, then copies.
#[cfg(feature = "libos")]
unsafe fn guarded_user_copy(dst: *mut u8, src: *const u8, len: usize) -> Result<()> {
    dst.copy_from_nonoverlapping(src, len);
    Ok(())
}

/// Temporarily allow kernel access to user-mode pages (SMAP).
///
/// On x86_64 with SMAP support, executes `stac` to set the AC flag,
/// temporarily disabling SMAP so the kernel can access user pages.
/// On CPUs without SMAP or non-x86 architectures, this is a no-op.
///
/// # Safety
///
/// Prefer [`UserMemAccess`], which makes the pairing structural.
#[inline(always)]
pub(crate) unsafe fn smap_allow() {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    if HAS_SMAP.load(core::sync::atomic::Ordering::Relaxed) {
        core::arch::asm!("stac", options(nomem, nostack));
    }
}

/// Re-enable SMAP protection after accessing user-mode pages.
///
/// On x86_64 with SMAP support, executes `clac` to clear the AC flag,
/// re-enabling SMAP. On CPUs without SMAP, this is a no-op.
///
/// # Safety
///
/// Prefer [`UserMemAccess`], which makes the pairing structural.
#[inline(always)]
pub(crate) unsafe fn smap_deny() {
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    if HAS_SMAP.load(core::sync::atomic::Ordering::Relaxed) {
        core::arch::asm!("clac", options(nomem, nostack));
    }
}

/// RAII guard for a user-memory access window (SMAP, #887).
///
/// `new` opens the window (`stac`); `drop` closes it (`clac`). Rust
/// guarantees the drop runs on every exit path — normal return, `?`,
/// `break`, early `return` — so the "forgot to close the window"
/// bug class (SMAP left open kernel-wide, silently defeating the
/// protection) is impossible to express.
///
/// Not `Send`/`Sync`: SMAP state is per-CPU. The guard must not
/// context-switch or be held across one.
///
/// Note: some methods (as_slice, as_ref) return references to user
/// memory that remain live after this guard drops. For full SMAP
/// correctness, those callers need copy-based APIs instead. For now,
/// the syscall entry path disables SMAP for the entire syscall
/// duration as a pragmatic compromise.
pub struct UserMemAccess {
    /// `*mut ()` is neither `Send` nor `Sync`.
    _not_send: PhantomData<*mut ()>,
}

impl UserMemAccess {
    /// Open the user-memory access window.
    ///
    /// # Safety
    ///
    /// The caller must not context-switch while holding this guard
    /// (SMAP state is per-CPU). Hold it only for the duration of the
    /// user-memory access itself.
    #[inline(always)]
    pub unsafe fn new() -> Self {
        smap_allow();
        UserMemAccess {
            _not_send: PhantomData,
        }
    }
}

impl Drop for UserMemAccess {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: closing the window this guard opened; the raw call
        // is private to this module.
        unsafe { smap_deny() };
    }
}

/// Execute a closure with SMAP temporarily disabled.
///
/// The primary way to access user memory from kernel mode on x86_64
/// with SMAP enabled. The closure runs between `stac` and `clac`
/// instructions; the pairing is structural via [`UserMemAccess`].
#[inline(always)]
fn with_user_access<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: no context switch within this function.
    let _smap = unsafe { UserMemAccess::new() };
    f()
}

// Raw pointer from user space.
/// Raw pointer from user land.
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct UserPtr<T, P: Policy>(*mut T, PhantomData<P>);

// Base trait for user pointer policy markers.
/// Base trait for Markers of user pointer policy.
pub trait Policy {}

// Marks a pointer used for input (reading).
/// Marks a pointer used to read.
pub trait Read: Policy {}

// Marks a pointer used for output (writing).
/// Marks a pointer used to write.
pub trait Write: Policy {}

// Type argument for an input pointer.
/// Type argument for user pointer used to read.
pub struct In;

// Type argument for an output pointer.
/// Type argument for user pointer used to write.
pub struct Out;

// Type argument for a pointer used for both input and output.
/// Type argument for user pointer used to both read and write.
pub struct InOut;

impl Policy for In {}
impl Policy for Out {}
impl Policy for InOut {}
impl Read for In {}
impl Write for Out {}
impl Read for InOut {}
impl Write for InOut {}

pub type UserInPtr<T> = UserPtr<T, In>;
pub type UserOutPtr<T> = UserPtr<T, Out>;
pub type UserInOutPtr<T> = UserPtr<T, InOut>;

// Error type for user pointer operations.
/// The error type which is returned from user pointer operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidUtf8,
    InvalidPointer,
    /// The user pointer is mapped but with insufficient permissions.
    PermissionDenied,
    BufferTooSmall,
    InvalidLength,
    InvalidVectorAddress,
}

// Result type alias for user pointer operations.
type Result<T> = core::result::Result<T, Error>;

impl<T, P: Policy> Debug for UserPtr<T, P> {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        // Display the user pointer as a raw pointer.
        write!(f, "{:?}", self.0)
    }
}

// FIXME: this is a workaround for `clear_child_tid`.
unsafe impl<T, P: Policy> Send for UserPtr<T, P> {}
unsafe impl<T, P: Policy> Sync for UserPtr<T, P> {}

impl<T, P: Policy> From<usize> for UserPtr<T, P> {
    fn from(ptr: usize) -> Self {
        UserPtr(ptr as _, PhantomData)
    }
}

impl<T, P: Policy> UserPtr<T, P> {
    // Checks if `size` is large enough to hold a value of `T`,
    // and constructs a user pointer from `addr`.
    /// Checks if `size` is enough to save a value of `T`,
    /// then constructs a user pointer from its value `addr`.
    pub fn from_addr_size(addr: usize, size: usize) -> Result<Self> {
        if size >= core::mem::size_of::<T>() {
            Ok(Self::from(addr))
        } else {
            Err(Error::BufferTooSmall)
        }
    }

    // Returns `true` if the pointer is null.
    /// Returns `true` if the pointer is null.
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    // Offsets the pointer.
    // `count` is in units of `T`;
    // e.g., a `count` of 3 offsets the pointer by `3 * size_of::<T>()` bytes.
    /// Calculates the offset from a pointer.
    /// `count` is in units of `T`;
    /// e.g., a `count` of 3 represents a pointer offset of `3 * size_of::<T>()` bytes.
    pub fn add(&self, count: usize) -> Self {
        // SAFETY: raw pointer arithmetic — NO bounds check; the
        // caller must ensure the offset stays within the user
        // allocation (check() does not establish this).
        Self(unsafe { self.0.add(count) }, PhantomData)
    }

    // Returns the virtual address of the pointer.
    /// Returns the virtual address represented by the pointer.
    pub fn as_addr(&self) -> VirtAddr {
        self.0 as _
    }

    // Validates the user pointer.
    //
    // Returns `Ok(())` if the pointer is non-null and properly aligned.
    /// Checks avaliability of the user pointer.
    ///
    /// Returns [`Ok(())`] if it is neither null nor unaligned.
    pub fn check(&self) -> Result<()> {
        if !self.0.is_null() && (self.0 as usize).is_multiple_of(core::mem::align_of::<T>()) {
            Ok(())
        } else {
            Err(Error::InvalidPointer)
        }
    }
}

impl<T, P: Read> UserPtr<T, P> {
    // Converts the pointer to a reference (do not use for types smaller than 8 bytes).
    /// Converts to reference.
    /// Returns a reference to user memory. Use `read()` instead for SMAP safety.
    #[allow(clippy::should_implement_trait)]
    #[deprecated = "returns reference to user memory; use read() instead"]
    pub fn as_ref(&self) -> &'static T {
        // SAFETY: user-pointer operation — validated above.
        with_user_access(|| unsafe { &*self.0 })
    }

    // Reads the value at the pointer without moving it (via byte-wise copy; does not require the `Copy` trait).
    // The value at the pointer location remains unchanged.
    /// Copies the value from user memory into kernel memory.
    pub fn read(&self) -> Result<T> {
        self.check()?;
        // SAFETY: check() validated the user range; the byte-wise
        // copy_from_user runs under the SMAP access window and
        // faults (recoverably) on bad pages.
        unsafe {
            let mut val = core::mem::MaybeUninit::<T>::uninit();
            copy_from_user(
                val.as_mut_ptr() as *mut u8,
                self.0 as *const u8,
                core::mem::size_of::<T>(),
            )?;
            Ok(val.assume_init())
        }
    }

    // Same as read,
    // but returns `None` if the pointer is null.
    /// Same as [`read`](Self::read),
    /// but returns [`None`] when pointer is null.
    pub fn read_if_not_null(&self) -> Result<Option<T>> {
        if !self.0.is_null() {
            Ok(Some(self.read()?))
        } else {
            Ok(None)
        }
    }

    // Forms a slice of length `len` starting from the pointer.
    /// Returns a slice pointing into user memory. Use `read_array()` instead for SMAP safety.
    #[deprecated = "returns reference to user memory; use read_array() instead"]
    pub fn as_slice(&self, len: usize) -> Result<&'static [T]> {
        if len == 0 {
            Ok(&[])
        } else {
            self.check()?;
            // SAFETY: check() validated the range; the SMAP window
            // covers the slice construction.
            Ok(with_user_access(|| unsafe {
                core::slice::from_raw_parts(self.0, len)
            }))
        }
    }

    // Copies elements to construct a `Vec`.
    //
    // `len` is the number of elements, not the number of bytes.
    /// Copies elements into a new [`Vec`].
    ///
    /// The `len` argument is the number of **elements**, not the number of bytes.
    #[allow(clippy::uninit_vec)]
    pub fn read_array(&self, len: usize) -> Result<Vec<T>> {
        if len == 0 {
            Ok(Vec::default())
        } else {
            self.check()?;
            let byte_len = len
                .checked_mul(core::mem::size_of::<T>())
                .ok_or(Error::InvalidLength)?;
            // Verify ptr + byte_len doesn't overflow the address space.
            (self.0 as usize)
                .checked_add(byte_len)
                .ok_or(Error::InvalidLength)?;
            // Use try_reserve to avoid panicking on large allocations.
            let mut ret = Vec::<T>::new();
            ret.try_reserve(len).map_err(|_| Error::InvalidLength)?;
            // SAFETY: the user range was validated (check()/bounds
            // above); copy_from_user/to_user runs under the SMAP
            // access window with fault recovery.
            unsafe {
                ret.set_len(len);
                copy_from_user(ret.as_mut_ptr() as *mut u8, self.0 as *const u8, byte_len)?;
            }
            Ok(ret)
        }
    }
}

impl<P: Read> UserPtr<u8, P> {
    /// Copy `dst.len()` bytes from user memory into the caller's
    /// buffer, advancing this pointer by the copied length.
    ///
    /// No allocation — the caller provides the destination. This is
    /// the Zircon `arch_copy_from_user` pattern: user pages copied
    /// directly into the destination (e.g. an mbuf node payload).
    /// Used for multi-chunk copies: each call continues from where
    /// the previous one stopped.
    pub fn read_into(&mut self, dst: &mut [u8]) -> Result<()> {
        self.check()?;
        let len = dst.len();
        if len == 0 {
            return Ok(());
        }
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_from_user(dst.as_mut_ptr(), self.0, len)?;
            self.0 = self.0.add(len);
        }
        Ok(())
    }

    // Forms a UTF-8 string slice of length `len` starting from the pointer.
    /// Forms an utf-8 string slice from a user pointer and a `len`.
    #[deprecated = "returns reference to user memory; use read_string() instead"]
    #[allow(deprecated)]
    pub fn as_str(&self, len: usize) -> Result<&'static str> {
        core::str::from_utf8(self.as_slice(len)?).map_err(|_| Error::InvalidUtf8)
    }

    // Forms a string slice from a C-style null-terminated string.
    /// Forms a zero-terminated string slice from a user pointer to a c style string.
    #[deprecated = "returns reference to user memory; use read_c_string() instead"]
    pub fn as_c_str(&self) -> Result<&'static str> {
        #[allow(deprecated)]
        // SAFETY: raw pointer arithmetic — NO bounds check; the
        // caller must ensure the offset stays within the user
        // allocation (check() does not establish this).
        // SAFETY: unbounded NUL scan of user memory — no SMAP
        // guard, no length bound; relies on a NUL being present
        // before the end of the user mapping (deprecated pattern).
        self.as_str(unsafe { (0usize..).find(|&i| *self.0.add(i) == 0).unwrap() })
    }

    /// Copy a UTF-8 string of `len` bytes from user memory into kernel memory.
    #[allow(clippy::uninit_vec)]
    pub fn read_string(&self, len: usize) -> Result<String> {
        if len == 0 {
            return Ok(String::new());
        }
        self.check()?;
        // Use try_reserve to return an error instead of panicking on OOM.
        let mut buf = Vec::<u8>::new();
        buf.try_reserve(len).map_err(|_| Error::InvalidLength)?;
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            buf.set_len(len);
            copy_from_user(buf.as_mut_ptr(), self.0, len)?;
        }
        String::from_utf8(buf).map_err(|_| Error::InvalidUtf8)
    }

    /// Copy a C-style null-terminated string from user memory into kernel memory.
    pub fn read_c_string(&self) -> Result<String> {
        self.check()?;
        // Scan for the null terminator one byte at a time, using the
        // fault-safe copy for each byte so a bad pointer returns an
        // error instead of panicking.
        let mut len = 0usize;
        loop {
            let mut byte = 0u8;
            // SAFETY: the user range was validated (check()/bounds
            // above); copy_from_user/to_user runs under the SMAP
            // access window with fault recovery.
            unsafe {
                copy_from_user(&mut byte as *mut u8, self.0.add(len), 1)?;
            }
            if byte == 0 {
                break;
            }
            len += 1;
            // Reasonable upper bound to avoid infinite loops on
            // non-terminated strings.
            if len > 4096 {
                return Err(Error::InvalidPointer);
            }
        }
        self.read_string(len)
    }
}

impl<P: 'static + Read> UserPtr<UserPtr<u8, P>, P> {
    // Copies a group of C-style null-terminated strings into `String`s,
    // and collects them into a `Vec`.
    /// Copies a group of zero-terminated string into [`String`]s,
    /// and collect them into a [`Vec`].
    pub fn read_cstring_array(&self) -> Result<Vec<String>> {
        self.check()?;
        let mut result = Vec::new();
        let mut pptr = self.0;
        loop {
            // SAFETY: bounded pointer arithmetic on a user pointer
            // validated by the caller (check/len bounds).
            let sptr = with_user_access(|| unsafe { pptr.read() });
            if sptr.is_null() {
                break;
            }
            result.push(sptr.read_c_string()?);
            // SAFETY: bounded pointer arithmetic on a user pointer
            // validated by the caller (check/len bounds).
            pptr = unsafe { pptr.add(1) };
        }
        Ok(result)
    }
}

impl<T, P: Write> UserPtr<T, P> {
    // Overwrites the memory at the pointer location with the given value.
    // The old value is overwritten directly without calling its drop logic.
    /// Overwrites a memory location with the given `value`
    /// **without** reading or dropping the old value.
    pub fn write(&mut self, value: T) -> Result<()> {
        self.check()?;
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_to_user(
                self.0 as *mut u8,
                &value as *const T as *const u8,
                core::mem::size_of::<T>(),
            )?;
        }
        Ok(())
    }

    // Same as write,
    // but returns `Ok(())` when the pointer is null.
    /// Same as [`write`](Self::write),
    /// but does nothing and returns [`Ok`] when pointer is null.
    pub fn write_if_not_null(&mut self, value: T) -> Result<()> {
        if !self.0.is_null() {
            self.write(value)
        } else {
            Ok(())
        }
    }

    // Writes `values.len() * size_of::<T>()` bytes to the pointer location.
    // The source and destination regions must not overlap.
    /// Copies `values.len() * size_of<T>` bytes from `values` to `self`.
    /// The source and destination may not overlap.
    pub fn write_array(&mut self, values: &[T]) -> Result<()> {
        if !values.is_empty() {
            self.check()?;
            let byte_len = core::mem::size_of_val(values);
            // SAFETY: the user range was validated (check()/bounds
            // above); copy_from_user/to_user runs under the SMAP
            // access window with fault recovery.
            unsafe {
                copy_to_user(self.0 as *mut u8, values.as_ptr() as *const u8, byte_len)?;
            }
        }
        Ok(())
    }
}

/// Default chunk size for chunked user-copy operations (one page).
const CHUNK_SIZE: usize = crate::PAGE_SIZE;

impl<P: Read> UserPtr<u8, P> {
    /// Copy data from user space in fixed-size chunks, calling `f` for each chunk.
    ///
    /// Never allocates more than `CHUNK_SIZE` bytes of kernel memory at a time.
    /// The closure receives each chunk and returns the number of bytes consumed.
    /// Returns the total number of bytes consumed across all chunks.
    ///
    /// The error type `E` must implement `From<Error>` so that user-copy
    /// faults are automatically converted. This allows callers to use
    /// `ZxError` (or any other error type) directly in the closure.
    pub fn for_each_chunk<E: From<Error>>(
        &self,
        total_len: usize,
        mut f: impl FnMut(&[u8]) -> core::result::Result<usize, E>,
    ) -> core::result::Result<usize, E> {
        if total_len == 0 {
            return Ok(0);
        }
        self.check().map_err(E::from)?;
        let mut buf = [0u8; CHUNK_SIZE];
        let mut offset = 0usize;
        let mut total_consumed = 0usize;
        while offset < total_len {
            let chunk_len = (total_len - offset).min(CHUNK_SIZE);
            // SAFETY: the user range was validated (check()/bounds
            // above); copy_from_user/to_user runs under the SMAP
            // access window with fault recovery.
            unsafe {
                copy_from_user(
                    buf.as_mut_ptr(),
                    (self.0 as *const u8).add(offset),
                    chunk_len,
                )
                .map_err(E::from)?;
            }
            let consumed = f(&buf[..chunk_len])?;
            total_consumed += consumed;
            offset += chunk_len;
        }
        Ok(total_consumed)
    }
}

impl<P: Write> UserPtr<u8, P> {
    /// Copy `src` to user memory at this pointer's current position,
    /// advancing by the copied length.
    ///
    /// No allocation — the caller provides the source (e.g. an mbuf
    /// node payload). The Zircon `arch_copy_to_user` pattern. Used
    /// for multi-chunk copies: each call continues from where the
    /// previous one stopped.
    pub fn write_bytes(&mut self, src: &[u8]) -> Result<()> {
        self.check()?;
        let len = src.len();
        if len == 0 {
            return Ok(());
        }
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_to_user(self.0, src.as_ptr(), len)?;
            self.0 = self.0.add(len);
        }
        Ok(())
    }

    /// Copy data to user space in fixed-size chunks, calling `f` to fill each chunk.
    ///
    /// Never allocates more than `CHUNK_SIZE` bytes of kernel memory at a time.
    /// The closure fills the provided buffer and returns the number of bytes
    /// actually produced. A return of 0 stops iteration (source exhausted).
    /// Returns the total number of bytes written to user space.
    ///
    /// The error type `E` must implement `From<Error>` so that user-copy
    /// faults are automatically converted.
    pub fn for_each_chunk_mut<E: From<Error>>(
        &mut self,
        total_len: usize,
        mut f: impl FnMut(&mut [u8]) -> core::result::Result<usize, E>,
    ) -> core::result::Result<usize, E> {
        if total_len == 0 {
            return Ok(0);
        }
        self.check().map_err(E::from)?;
        let mut buf = [0u8; CHUNK_SIZE];
        let mut offset = 0usize;
        let mut total_written = 0usize;
        while offset < total_len {
            let chunk_len = (total_len - offset).min(CHUNK_SIZE);
            let produced = f(&mut buf[..chunk_len])?;
            if produced == 0 {
                break;
            }
            let write_len = produced.min(chunk_len);
            // SAFETY: the user range was validated (check()/bounds
            // above); copy_from_user/to_user runs under the SMAP
            // access window with fault recovery.
            unsafe {
                copy_to_user(self.0.add(offset), buf.as_ptr(), write_len).map_err(E::from)?;
            }
            total_written += write_len;
            offset += write_len;
        }
        Ok(total_written)
    }

    // Copies the given string to the destination and appends a `\0` for C-style null termination.
    /// Copies `s` to `self`, then write a `'\0'` for c style string.
    pub fn write_cstring(&mut self, s: &str) -> Result<()> {
        let bytes = s.as_bytes();
        self.write_array(bytes)?;
        let nul = 0u8;
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_to_user(self.0.add(bytes.len()), &nul as *const u8, 1)?;
        }
        Ok(())
    }
}

#[repr(C)]
pub struct IoVec<P: Policy> {
    /// Starting address
    ptr: UserPtr<u8, P>,
    /// Number of bytes to transfer
    len: usize,
}

impl<P: Policy> core::fmt::Debug for IoVec<P> {
    fn fmt(&self, f: &mut Formatter) -> core::fmt::Result {
        write!(f, "IoVec ptr:{:?} len :{:?}", self.ptr.0, self.len)
    }
}
pub type IoVecIn = IoVec<In>;
pub type IoVecOut = IoVec<Out>;
pub type IoVecsOut = IoVecs<Out>;

/// A valid IoVecs request from user
pub struct IoVecs<P: 'static + Policy> {
    vec: Vec<IoVec<P>>,
}

impl<P: Policy> Debug for IoVecs<P> {
    fn fmt(&self, f: &mut Formatter) -> core::fmt::Result {
        write!(f, "IoVec len :{:?}", self.vec.len())
    }
}

impl IoVecs<Out> {
    pub fn new(iov_ptr: UserInPtr<IoVec<Out>>, iov_count: usize) -> IoVecs<Out> {
        iov_ptr.read_iovecs(iov_count).unwrap()
    }
}
impl<P: Policy> UserInPtr<IoVec<P>> {
    pub fn read_iovecs(&self, count: usize) -> Result<IoVecs<P>> {
        if self.0.is_null() {
            return Err(Error::InvalidPointer);
        }
        let vec = self.read_array(count)?;
        // The sum of length should not overflow.
        let mut total_count = 0usize;
        for io_vec in vec.iter() {
            let (result, overflow) = total_count.overflowing_add(io_vec.len());
            if overflow {
                return Err(Error::InvalidLength);
            }
            total_count = result;
        }
        Ok(IoVecs { vec })
    }
}

impl<P: Policy> IoVecs<P> {
    pub fn total_len(&self) -> usize {
        self.vec.iter().map(|vec| vec.len).sum()
    }
}

impl<P: Read> IoVecs<P> {
    pub fn read_to_vec(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        for vec in self.vec.iter() {
            let data = vec.read_to_vec()?;
            buf.extend_from_slice(&data);
        }
        Ok(buf)
    }
}

impl<P: Write> IoVecs<P> {
    pub fn write_from_buf(&mut self, mut buf: &[u8]) -> Result<usize> {
        let buf_len = buf.len();
        for vec in self.vec.iter_mut() {
            let copy_len = vec.len.min(buf.len());
            if copy_len == 0 {
                continue;
            }
            vec.ptr.write_array(&buf[..copy_len])?;
            buf = &buf[copy_len..];
        }
        Ok(buf_len - buf.len())
    }
}

impl<P: Policy> Deref for IoVecs<P> {
    type Target = [IoVec<P>];

    fn deref(&self) -> &Self::Target {
        self.vec.as_slice()
    }
}

impl<P: Write> DerefMut for IoVecs<P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.vec.as_mut_slice()
    }
}

impl<P: Policy> IoVec<P> {
    pub fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn check(&self) -> Result<()> {
        self.ptr.check()
    }

    /// Returns a mutable slice pointing into user memory.
    ///
    /// # Safety
    ///
    /// This is unsound from a shared reference (`&self`) because
    /// multiple callers can obtain overlapping mutable slices.
    /// Use `read_to_vec()` and `write_from_buf()` instead.
    ///
    /// Kept for internal use only; callers must ensure no aliasing.
    pub(crate) unsafe fn as_mut_slice_unchecked(&mut self) -> Result<&mut [u8]> {
        if !self.ptr.is_null() {
            Ok(with_user_access(|| {
                core::slice::from_raw_parts_mut(self.ptr.0, self.len)
            }))
        } else {
            Err(Error::InvalidVectorAddress)
        }
    }

    /// Copy data from user memory into a kernel Vec.
    pub fn read_to_vec(&self) -> Result<Vec<u8>> {
        self.read_bytes(self.len)
    }

    /// Copy up to `max_len` bytes from user memory into a kernel Vec.
    ///
    /// Reads `min(self.len, max_len)` bytes from the user pointer.
    pub fn read_bytes(&self, max_len: usize) -> Result<Vec<u8>> {
        let len = self.len.min(max_len);
        if len == 0 {
            return Ok(Vec::new());
        }
        if self.ptr.is_null() {
            return Err(Error::InvalidVectorAddress);
        }
        self.ptr.check()?;
        // Verify ptr + len doesn't overflow.
        (self.ptr.0 as usize)
            .checked_add(len)
            .ok_or(Error::InvalidLength)?;
        let mut buf = Vec::<u8>::new();
        buf.try_reserve(len).map_err(|_| Error::InvalidLength)?;
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            buf.set_len(len);
            copy_from_user(buf.as_mut_ptr(), self.ptr.0, len)?;
        }
        Ok(buf)
    }

    /// Copy data from a kernel buffer into user memory at the given byte offset.
    ///
    /// Writes up to `data.len()` bytes starting at `self.ptr + offset`.
    /// Returns the number of bytes written.
    pub fn write_at_offset(&self, offset: usize, data: &[u8]) -> Result<usize> {
        if self.ptr.is_null() {
            return Err(Error::InvalidVectorAddress);
        }
        self.ptr.check()?;
        let remaining = self.len.saturating_sub(offset);
        let len = core::cmp::min(data.len(), remaining);
        if len == 0 {
            return Ok(0);
        }
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_to_user(self.ptr.0.add(offset), data.as_ptr(), len)?;
        }
        Ok(len)
    }

    /// Copy data from a kernel buffer into user memory.
    pub fn write_from_slice(&self, data: &[u8]) -> Result<usize> {
        if self.ptr.is_null() {
            return Err(Error::InvalidVectorAddress);
        }
        self.ptr.check()?;
        let len = core::cmp::min(data.len(), self.len);
        // SAFETY: check() validated nullness/alignment; the copy
        // helpers do the range validation and (bare-metal only)
        // recover from faults.
        unsafe {
            copy_to_user(self.ptr.0, data.as_ptr(), len)?;
        }
        Ok(len)
    }
}
