use alloc::{sync::Arc, vec::Vec};
use zerocopy::IntoBytes;

use futures::channel::oneshot;
use hal::TrapReason;
use hal_impl::context::UserContext;
use lock::IrqLock;

use super::{Job, Process, Task, Thread, ThreadState};
use crate::ipc::{Channel, MessagePacket};
use crate::kobject::{Handle, KObjectBase, KernelObject, KoID, Rights, Signal};
use crate::{impl_kobject, ZxError, ZxResult};

/// Kernel-owned exception channel endpoint.
pub struct Exceptionate {
    type_: ExceptionChannelType,
    inner: IrqLock<ExceptionateInner>,
}

enum ExceptionateInner {
    Init,
    Bind {
        channel: Arc<Channel>,
        rights: Rights,
    },
    Shutdown,
}

impl Exceptionate {
    /// Create an `Exceptionate`.
    pub(super) fn new(type_: ExceptionChannelType) -> Arc<Self> {
        Arc::new(Exceptionate {
            type_,
            inner: IrqLock::new(ExceptionateInner::Init),
        })
    }

    /// Shutdown the exceptionate.
    pub(super) fn shutdown(&self) {
        *self.inner.lock() = ExceptionateInner::Shutdown;
    }

    /// Create an exception channel endpoint for user.
    pub fn create_channel(&self, rights: Rights) -> ZxResult<Arc<Channel>> {
        let mut inner = self.inner.lock();
        match &*inner {
            ExceptionateInner::Shutdown => return Err(ZxError::BAD_STATE),
            ExceptionateInner::Bind { channel, .. } if channel.peer().is_ok() => {
                // already has a valid channel
                return Err(ZxError::ALREADY_BOUND);
            }
            _ => {}
        }
        let (channel, user_channel) = Channel::create();
        *inner = ExceptionateInner::Bind { channel, rights };
        Ok(user_channel)
    }

    /// Whether the user-owned channel endpoint is alive.
    pub(super) fn has_channel(&self) -> bool {
        let inner = self.inner.lock();
        matches!(&*inner, ExceptionateInner::Bind { channel, .. } if channel.peer().is_ok())
    }

    /// Send exception to the user-owned endpoint.
    pub fn send_exception(&self, exception: &Arc<Exception>) -> ZxResult<oneshot::Receiver<()>> {
        debug!(
            "Exception: {:?} ,try send to {:?}",
            exception.type_, self.type_
        );
        let mut inner = self.inner.lock();
        let (channel, rights) = match &*inner {
            ExceptionateInner::Bind { channel, rights } => (channel, *rights),
            _ => return Err(ZxError::NEXT),
        };
        let info = ExceptionInfo {
            pid: exception.thread.proc().id(),
            tid: exception.thread.id(),
            type_: exception.type_,
            padding: Default::default(),
        };
        let (object, closed) = ExceptionObject::create(exception.clone(), rights);
        let msg = MessagePacket {
            data: info.pack(),
            handles: alloc::vec![Handle::new(object, Rights::DEFAULT_EXCEPTION)],
            cancel_senders: alloc::vec::Vec::new(),
        };
        channel.write(msg).map_err(|err| {
            if err == ZxError::PEER_CLOSED {
                *inner = ExceptionateInner::Init;
                return ZxError::NEXT;
            }
            err
        })?;
        Ok(closed)
    }
}

#[repr(C)]
#[derive(Debug, zerocopy::IntoBytes, zerocopy::Immutable)]
struct ExceptionInfo {
    pid: KoID,
    tid: KoID,
    type_: ExceptionType,
    padding: u32,
}

impl ExceptionInfo {
    fn pack(&self) -> Vec<u8> {
        // #536: zerocopy replaces the transmute_copy.
        Vec::from(self.as_bytes())
    }
}

/// The common header of all exception reports.
#[repr(C)]
#[derive(Debug, Clone)]
struct ExceptionHeader {
    /// The actual size, in bytes, of the report (including this field).
    size: u32,
    /// The type of the exception.
    type_: ExceptionType,
}

/// Data associated with an exception (siginfo in linux parlance)
/// Things available from regsets (e.g., pc) are not included here.
/// For an example list of things one might add, see linux siginfo.
#[repr(transparent)]
#[derive(Debug, Default, Clone)]
struct ExceptionContext(ExceptionContextInner);

cfg_if::cfg_if! {
    if #[cfg(target_arch = "x86_64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone)]
        struct ExceptionContextInner {
            vector: u64,
            err_code: u64,
            cr2: u64,
        }
    } else if #[cfg(target_arch = "aarch64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone)]
        struct ExceptionContextInner {
            esr: u32,
            _padding1: u32,
            far: u64,
            _padding2: u64,
        }
    } else if #[cfg(target_arch = "riscv64")] {
        #[repr(C)]
        #[derive(Debug, Default, Clone)]
        struct ExceptionContextInner {
            scause: u64,
            stval: u64,
            _padding: u64,
        }
    }
}

impl ExceptionContext {
    fn from_user_context(ctx: &UserContext) -> Self {
        let fault_vaddr = if let TrapReason::PageFault(vaddr, _) = ctx.trap_reason() {
            vaddr as u64
        } else {
            0
        };
        cfg_if::cfg_if! {
            if #[cfg(target_arch = "x86_64")] {
                Self(ExceptionContextInner {
                    vector: ctx.raw_trap_reason() as _,
                    err_code: ctx.error_code() as _,
                    cr2: fault_vaddr,
                })
            } else if #[cfg(target_arch = "aarch64")] {
                Self(ExceptionContextInner {
                    esr: ctx.raw_trap_reason() as _,
                    far: fault_vaddr,
                    ..Default::default()
                })
            } else if #[cfg(target_arch = "riscv64")] {
                Self(ExceptionContextInner {
                    scause: ctx.raw_trap_reason() as _,
                    stval: fault_vaddr,
                    ..Default::default()
                })
            }
        }
    }
}

impl ExceptionContext {
    /// Build the arch-specific report context from the ESR/FAR captured
    /// at trap time. Used on aarch64, where the saved `UserContext` only
    /// carries the trap reason (source|kind), not the syndrome/fault
    /// address the debugger needs (`zx_exception_report_t.arch`).
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    fn from_arch(esr: u64, far: u64) -> Self {
        // SP alignment faults (EC 0x26) do not set FAR; Fuchsia reports
        // 0 and callers use the ESR/SP instead.
        let ec = (esr >> 26) & 0x3f;
        let far = match ec {
            // SP alignment does not set FAR.
            0x26 => 0,
            // Instruction aborts (lower EL 0x20, same EL 0x21): Zircon
            // strips the top-byte tag even for kernel addresses
            // (fxbug.dev/441337397; TopByteIgnoreTests.InstructionAbortNoTag).
            0x20 | 0x21 => far & !(0xffu64 << 56),
            _ => far,
        };
        Self(ExceptionContextInner {
            esr: esr as u32,
            far,
            ..Default::default()
        })
    }
}

/// Data reported to an exception handler for most exceptions.
#[repr(C)]
#[derive(Debug, Clone)]
pub struct ExceptionReport {
    /// The common header of all exception reports.
    header: ExceptionHeader,
    /// Exception-specific data.
    context: ExceptionContext,
    /// User-provided synthetic code (for ZX_EXCP_USER).
    pub synth_code: u32,
    /// User-provided synthetic data (for ZX_EXCP_USER).
    pub synth_data: u32,
}

impl ExceptionReport {
    /// aarch64: ESR_EL1 captured at trap time.
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub fn arch_esr(&self) -> u32 {
        self.context.0.esr
    }

    /// aarch64: FAR_EL1 captured at trap time.
    #[cfg(all(target_arch = "aarch64", target_os = "none"))]
    pub fn arch_far(&self) -> u64 {
        self.context.0.far
    }

    fn new(type_: ExceptionType, cx: Option<&UserContext>) -> Self {
        ExceptionReport {
            header: ExceptionHeader {
                type_,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context: cx
                .map(ExceptionContext::from_user_context)
                .unwrap_or_default(),
            synth_code: 0,
            synth_data: 0,
        }
    }

    /// Create a report with explicit aarch64 arch data (ESR/FAR) and a
    /// synthetic code. On other architectures the context comes from the
    /// saved `UserContext` as before.
    fn new_with_arch(
        type_: ExceptionType,
        cx: Option<&UserContext>,
        synth_code: u32,
        esr: u64,
        far: u64,
    ) -> Self {
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        let context = ExceptionContext::from_arch(esr, far);
        #[cfg(not(all(target_arch = "aarch64", target_os = "none")))]
        let context = cx
            .map(ExceptionContext::from_user_context)
            .unwrap_or_default();
        let _ = (cx, esr, far);
        ExceptionReport {
            header: ExceptionHeader {
                type_,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context,
            synth_code,
            synth_data: 0,
        }
    }

    /// Create an exception report for a user-raised exception with
    /// synthetic code and data from the caller.
    pub fn new_user(synth_code: u32, synth_data: u32) -> Self {
        ExceptionReport {
            header: ExceptionHeader {
                type_: ExceptionType::User,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context: ExceptionContext::default(),
            synth_code,
            synth_data,
        }
    }

    /// Create a policy-error exception report.
    pub fn new_policy(synth_code: u32, synth_data: u32) -> Self {
        ExceptionReport {
            header: ExceptionHeader {
                type_: ExceptionType::PolicyError,
                size: core::mem::size_of::<ExceptionReport>() as u32,
            },
            context: ExceptionContext::default(),
            synth_code,
            synth_data,
        }
    }
}

/// Type of exception
#[allow(missing_docs)]
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, zerocopy::IntoBytes, zerocopy::Immutable)]
pub enum ExceptionType {
    General = 0x008,
    FatalPageFault = 0x108,
    UndefinedInstruction = 0x208,
    SoftwareBreakpoint = 0x308,
    HardwareBreakpoint = 0x408,
    UnalignedAccess = 0x508,
    /// User-generated exception raised via zx_thread_raise_exception.
    /// Value = 0x309 | ZX_EXCP_SYNTH (0x8000) = 0x8309 per upstream Fuchsia.
    User = 0x8309,
    // exceptions generated by kernel instead of the hardware
    Synth = 0x8000,
    ThreadStarting = 0x8008,
    ThreadExiting = 0x8108,
    PolicyError = 0x8208,
    ProcessStarting = 0x8308,
}

impl ExceptionType {
    /// Is the exception type generated by kernel instead of the hardware.
    pub fn is_synth(self) -> bool {
        (self as u32) & (ExceptionType::Synth as u32) != 0
    }
}

/// Policy exception synth_code constants, matching Fuchsia's
/// `zircon/syscalls/exception.h` ZX_EXCP_POLICY_CODE_* values.
#[allow(missing_docs)]
pub mod policy_code {
    pub const BAD_HANDLE: u32 = 0;
    pub const WRONG_OBJECT: u32 = 1;
    pub const VMAR_WX: u32 = 2;
    pub const NEW_ANY: u32 = 3;
    pub const NEW_VMO: u32 = 4;
    pub const NEW_CHANNEL: u32 = 5;
    pub const NEW_EVENT: u32 = 6;
    pub const NEW_EVENTPAIR: u32 = 7;
    pub const NEW_PORT: u32 = 8;
    pub const NEW_SOCKET: u32 = 9;
    pub const NEW_FIFO: u32 = 10;
    pub const NEW_TIMER: u32 = 11;
    pub const NEW_PROCESS: u32 = 12;
    pub const NEW_PROFILE: u32 = 13;
    pub const AMBIENT_MARK_VMO_EXEC: u32 = 14;
    pub const CHANNEL_FULL_WRITE: u32 = 16;
    pub const PORT_TOO_MANY_PACKETS: u32 = 17;
    pub const BAD_SYSCALL: u32 = 18;
    pub const PORT_TOO_MANY_OBSERVERS: u32 = 19;
    pub const HANDLE_LEAK: u32 = 20;
}

/// Type of the exception channel
#[repr(u32)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ExceptionChannelType {
    None = 0,
    Debugger = 1,
    Thread = 2,
    Process = 3,
    Job = 4,
    JobDebugger = 5,
}

/// The exception object received from the exception channel.
///
/// This will be transmitted to registered exception handlers in userspace
/// and provides them with exception state and control functionality.
/// We do not send exception directly since it's hard to figure out
/// when will the handle close.
pub struct ExceptionObject {
    base: KObjectBase,
    exception: Arc<Exception>,
    /// Task rights copied from `Exceptionate`.
    rights: Rights,
    close_signal: Option<oneshot::Sender<()>>,
}

impl_kobject!(ExceptionObject);

impl ExceptionObject {
    /// Create an kernel object of `Exception`.
    ///
    /// Return the object and a `Receiver` of the object dropped event.
    fn create(exception: Arc<Exception>, rights: Rights) -> (Arc<Self>, oneshot::Receiver<()>) {
        let (sender, receiver) = oneshot::channel();
        let object = Arc::new(ExceptionObject {
            base: KObjectBase::new(),
            exception,
            rights,
            close_signal: Some(sender),
        });
        (object, receiver)
    }

    /// Create a handle for the exception's thread.
    pub fn get_thread_handle(&self) -> Handle {
        Handle {
            object: self.exception.thread.clone(),
            rights: self.rights & Rights::DEFAULT_THREAD,
        }
    }

    /// Create a handle for the exception's process.
    pub fn get_process_handle(&self) -> ZxResult<Handle> {
        if self.exception.current_channel_type() == ExceptionChannelType::Thread {
            return Err(ZxError::ACCESS_DENIED);
        }
        Ok(Handle {
            object: self.exception.thread.proc(),
            rights: self.rights & Rights::DEFAULT_PROCESS,
        })
    }

    /// Get whether closing the exception handle will
    /// finish exception processing and resume the underlying thread.
    pub fn state(&self) -> u32 {
        self.exception.inner.lock().handled as u32
    }

    /// Set whether closing the exception handle will
    /// finish exception processing and resume the underlying thread.
    /// Set the exception handling state.
    ///
    /// - 0 = `ZX_EXCEPTION_STATE_TRY_NEXT` — pass to next handler
    /// - 1 = `ZX_EXCEPTION_STATE_HANDLED` — exception was handled, resume
    /// - 2 = `ZX_EXCEPTION_STATE_THREAD_EXIT` — kill the faulting thread
    pub fn set_state(&self, state: u32) -> ZxResult {
        if state > 2 {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.exception.inner.lock();
        // Both HANDLED (1) and THREAD_EXIT (2) count as "handled" from the
        // exception delivery perspective — the exception won't propagate
        // to the next handler. THREAD_EXIT additionally kills the thread.
        inner.handled = state >= 1;
        if state == 2 {
            // THREAD_EXIT: kill the faulting thread
            use super::Task;
            self.exception.thread.kill();
        }
        Ok(())
    }

    /// Get whether the debugger gets a 'second chance' at handling the exception
    /// if the process-level handler fails to do so.
    pub fn strategy(&self) -> u32 {
        self.exception.inner.lock().second_chance as u32
    }

    /// Set whether the debugger gets a 'second chance' at handling the exception
    /// if the process-level handler fails to do so.
    pub fn set_strategy(&self, strategy: u32) -> ZxResult {
        if strategy > 1 {
            return Err(ZxError::INVALID_ARGS);
        }
        let mut inner = self.exception.inner.lock();
        match inner.current_channel_type {
            ExceptionChannelType::Debugger | ExceptionChannelType::JobDebugger => {
                inner.second_chance = strategy == 1;
                Ok(())
            }
            _ => Err(ZxError::BAD_STATE),
        }
    }
}

impl Drop for ExceptionObject {
    fn drop(&mut self) {
        self.close_signal.take().unwrap().send(()).ok();
    }
}

/// An Exception represents a single currently-active exception.
pub struct Exception {
    thread: Arc<Thread>,
    type_: ExceptionType,
    report: ExceptionReport,
    inner: IrqLock<ExceptionInner>,
}

struct ExceptionInner {
    current_channel_type: ExceptionChannelType,
    handled: bool,
    second_chance: bool,
}

impl Exception {
    /// Create an `Exception`.
    /// Create an exception with explicit aarch64 arch data (ESR/FAR).
    pub fn new_with_arch(
        thread: &Arc<Thread>,
        type_: ExceptionType,
        cx: Option<&UserContext>,
        synth_code: u32,
        esr: u64,
        far: u64,
    ) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_,
            report: ExceptionReport::new_with_arch(type_, cx, synth_code, esr, far),
            inner: IrqLock::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                handled: false,
                second_chance: false,
            }),
        })
    }

    pub fn new(thread: &Arc<Thread>, type_: ExceptionType, cx: Option<&UserContext>) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_,
            report: ExceptionReport::new(type_, cx),
            inner: IrqLock::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                handled: false,
                second_chance: false,
            }),
        })
    }

    /// Create an `Exception` for an architectural exception with a synth_code.
    /// Used for page faults where the VMM error code is reported.
    pub fn new_with_synth(
        thread: &Arc<Thread>,
        type_: ExceptionType,
        cx: Option<&UserContext>,
        synth_code: u32,
    ) -> Arc<Self> {
        let mut report = ExceptionReport::new(type_, cx);
        report.synth_code = synth_code;
        Arc::new(Exception {
            thread: thread.clone(),
            type_,
            report,
            inner: IrqLock::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                handled: false,
                second_chance: false,
            }),
        })
    }

    /// Create an `Exception` for a user-raised exception with synthetic fields.
    pub fn new_user(thread: &Arc<Thread>, synth_code: u32, synth_data: u32) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_: ExceptionType::User,
            report: ExceptionReport::new_user(synth_code, synth_data),
            inner: IrqLock::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                handled: false,
                second_chance: false,
            }),
        })
    }

    /// Create an `Exception` for a policy error (e.g. handle leak).
    pub fn new_policy(thread: &Arc<Thread>, synth_code: u32, synth_data: u32) -> Arc<Self> {
        Arc::new(Exception {
            thread: thread.clone(),
            type_: ExceptionType::PolicyError,
            report: ExceptionReport::new_policy(synth_code, synth_data),
            inner: IrqLock::new(ExceptionInner {
                current_channel_type: ExceptionChannelType::None,
                handled: false,
                second_chance: false,
            }),
        })
    }

    /// Handle the exception.
    ///
    /// Note that it's possible that this may returns before exception was send to any exception channel.
    /// This happens only when the thread is killed before we send the exception.
    pub async fn handle(self: &Arc<Self>) {
        // An exception raised on a thread that is already dying or dead
        // is dropped without dispatch. The thread is on its way out: it
        // cannot run a handler, and dispatching would either block its
        // teardown in exception delivery or kill its process through
        // the unhandled-exception path below. This routinely happens
        // when a thread is killed while executing user mode — the kill
        // cannot interrupt the vCPU, so the thread keeps executing
        // until its next trap, and that "death rattle" trap raises an
        // exception on an already-dying thread. Lifecycle exceptions
        // (ThreadStarting/ThreadExiting/ProcessStarting) are exempt:
        // ThreadExiting is delivered during teardown by design.
        let is_lifecycle = matches!(
            self.type_,
            ExceptionType::ThreadStarting
                | ExceptionType::ThreadExiting
                | ExceptionType::ProcessStarting
        );
        if !is_lifecycle && matches!(self.thread.state(), ThreadState::Dying | ThreadState::Dead) {
            return;
        }
        let result = match self.type_ {
            ExceptionType::ProcessStarting => {
                self.handle_with(JobDebuggerIterator::new(self.thread.proc().job()), true)
                    .await
            }
            ExceptionType::ThreadStarting | ExceptionType::ThreadExiting => {
                self.handle_with(Some(self.thread.proc().debug_exceptionate()), false)
                    .await
            }
            _ => {
                self.handle_with(ExceptionateIterator::new(self), false)
                    .await
            }
        };
        if result.is_err() {
            // Lifecycle exceptions (thread starting/exiting, process starting)
            // are informational — if nobody handles them the thread just
            // continues.  All other exceptions (hardware, policy, user) kill
            // the process when unhandled, matching Fuchsia's
            // `dispatch_user_exception` behaviour.  This covers both the
            // `NEXT` case (no handler) and delivery failures such as
            // `SHOULD_WAIT` (exception channel full).
            let is_lifecycle = matches!(
                self.type_,
                ExceptionType::ThreadStarting
                    | ExceptionType::ThreadExiting
                    | ExceptionType::ProcessStarting
            );
            if !is_lifecycle {
                let proc = self.thread.proc();
                // Diagnosability (#829): an unhandled exception killing
                // a process was previously silent — the core-tests
                // root process dying with TASK_RETCODE_EXCEPTION_KILL
                // left no trace of WHICH exception fired. Use
                // console_write_fmt (not error!) — the log-macro path
                // lost this line in CI at native speed (it printed
                // locally under slow TCG but never appeared in the CI
                // log while the kill path demonstrably executed).
                hal_impl::console::console_write_fmt(format_args!(
                    "[excp] unhandled exception {:?} on thread {} ({}): delivery {:?} — killing process {} ({})\n",
                    self.type_,
                    self.thread.id(),
                    self.thread.name(),
                    result,
                    proc.id(),
                    proc.name()
                ));
                // Dump the userspace stack frame chain for #523 C3
                // debugging: walk the frame-pointer chain from the
                // saved context to reconstruct the call stack at the
                // fault. x86_64 only (uses rbp/rip); aarch64/riscv64
                // frames use different registers.
                #[cfg(target_arch = "x86_64")]
                if let Ok(cx) = self.thread.context_cloned() {
                    let regs = cx.general();
                    let mut rbp = regs.rbp;
                    let vmar = proc.vmar();
                    // #967/#943 mode-C: dump the faulting instruction's
                    // bytes through BOTH the page table (what the user
                    // actually executed) and the VMO (what the mapping
                    // should serve). A mismatch = the mapping serves a
                    // wrong frame (the freed-frame-under-live-PTE
                    // family); a match = genuine userspace state or
                    // page-cache corruption. read_memory (used by the
                    // backtrace below) only exercises the VMO path, so
                    // without this the PTE is never observed.
                    if let Some(map) = vmar.find_mapping(regs.rip) {
                        let (pte, vmo) = map.fault_page_bytes(regs.rip);
                        let fmt_buf = |b: &Option<crate::vm::vmar::FaultBytes>| {
                            b.map(|(len, x)| {
                                use core::fmt::Write;
                                let mut s = alloc::string::String::new();
                                for v in x.iter().take(len) {
                                    let _ = write!(s, "{:02x}", v);
                                }
                                s
                            })
                            .unwrap_or_else(|| "<unreadable>".into())
                        };
                        // Compare only the overlapping prefix (the two
                        // paths may report different lengths when the
                        // VMO ends early).
                        let verdict = match (&pte, &vmo) {
                            (Some((plen, p)), Some((vlen, v))) => {
                                let n = (*plen).min(*vlen);
                                if p[..n] == v[..n] {
                                    "PTE==VMO (both observations agree)"
                                } else {
                                    "PTE!=VMO (observations differ — wrong frame, or a concurrent \
                                     write through an alias between the two reads)"
                                }
                            }
                            _ => "one path unreadable",
                        };
                        hal_impl::console::console_write_fmt(format_args!(
                            "[excp] rip-bytes pte=[{}] vmo=[{}] {}\n",
                            fmt_buf(&pte),
                            fmt_buf(&vmo),
                            verdict
                        ));
                    }
                    hal_impl::console::console_write_fmt(format_args!(
                        "[excp] userspace backtrace (rip={:#x}, rbp={:#x}):\n",
                        regs.rip, rbp
                    ));
                    // Name the module that contains each PC. Without
                    // this a crash dump cannot be symbolized: the PCs
                    // are absolute, and a Fuchsia process maps several
                    // modules (executable + libc/ld/etc.). The file
                    // offset inside the module is
                    // `vmo_offset + (pc - base)`.
                    let describe = |pc: usize| match vmar.describe_mapping_at(pc) {
                        Some((base, _size, off, koid, name)) => {
                            let short = name.get(..name.len().min(40)).unwrap_or(&name);
                            hal_impl::console::console_write_fmt(format_args!(
                                "[excp]   pc={:#x} module={} +{:#x} (vmo {} base {:#x})\n",
                                pc,
                                if short.is_empty() { "<unnamed>" } else { short },
                                off + pc.saturating_sub(base),
                                koid,
                                base
                            ));
                        }
                        None => {
                            hal_impl::console::console_write_fmt(format_args!(
                                "[excp]   pc={:#x} module=<unmapped>\n",
                                pc
                            ));
                        }
                    };
                    describe(regs.rip);
                    for depth in 0..12 {
                        if rbp == 0 || rbp > 0x7fff_ffff_ffff {
                            break;
                        }
                        let mut frame = [0u8; 16];
                        if vmar.read_memory(rbp, &mut frame) == Ok(16) {
                            let next_rbp = usize::from_le_bytes(frame[0..8].try_into().unwrap());
                            let ret_addr = usize::from_le_bytes(frame[8..16].try_into().unwrap());
                            hal_impl::console::console_write_fmt(format_args!(
                                "[excp]   frame[{}]: rbp={:#x} ret={:#x}\n",
                                depth, next_rbp, ret_addr
                            ));
                            describe(ret_addr);
                            rbp = next_rbp;
                        } else {
                            break;
                        }
                    }
                }
                Process::exit(&proc, super::TASK_RETCODE_EXCEPTION_KILL);
            }
        }
    }

    /// Handle the exception with a customized iterator.
    ///
    /// If `first_only` is true, this will only send exception to the first one that received the exception
    /// even when the exception is not handled.
    async fn handle_with(
        self: &Arc<Self>,
        exceptionates: impl IntoIterator<Item = Arc<Exceptionate>>,
        first_only: bool,
    ) -> ZxResult {
        for exceptionate in exceptionates.into_iter() {
            let closed = match exceptionate.send_exception(self) {
                // This channel is not available now!
                Err(ZxError::NEXT) => continue,
                res => res?,
            };
            self.inner.lock().current_channel_type = exceptionate.type_;
            // If this error, the sender is dropped, and the handle should also be closed.
            closed.await.ok();
            let handled = {
                let mut inner = self.inner.lock();
                inner.current_channel_type = ExceptionChannelType::None;
                inner.handled
            };
            if handled | first_only {
                return Ok(());
            }
        }
        Err(ZxError::NEXT)
    }

    /// Get the exception's channel type.
    pub fn current_channel_type(&self) -> ExceptionChannelType {
        self.inner.lock().current_channel_type
    }

    /// Get a report of the exception.
    pub fn report(&self) -> ExceptionReport {
        self.report.clone()
    }
}

/// An iterator used to find Exceptionates used while handling the exception
/// This is only used to handle normal exceptions (Architectural & Policy)
/// We can use rust generator instead here but that is somehow not stable
/// Exception handlers are tried in the following order:
/// - process debugger
/// - thread
/// - process
/// - process debugger (in dealing with a second-chance exception)
/// - job (first owning job, then its parent job, and so on up to root job)
struct ExceptionateIterator<'a> {
    exception: &'a Exception,
    state: ExceptionateIteratorState,
}

/// The state used in ExceptionateIterator.
/// Name of options is what to consider next
enum ExceptionateIteratorState {
    Debug(bool),
    Thread,
    Process,
    JobDebug(Arc<Job>),
    Job(Arc<Job>),
    Finished,
}

impl<'a> ExceptionateIterator<'a> {
    fn new(exception: &'a Exception) -> Self {
        ExceptionateIterator {
            exception,
            state: ExceptionateIteratorState::Debug(false),
        }
    }
}

impl<'a> Iterator for ExceptionateIterator<'a> {
    type Item = Arc<Exceptionate>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &self.state {
                ExceptionateIteratorState::Debug(second_chance) => {
                    if *second_chance && !self.exception.inner.lock().second_chance {
                        self.state =
                            ExceptionateIteratorState::JobDebug(self.exception.thread.proc().job());
                        continue;
                    }
                    let proc = self.exception.thread.proc();
                    self.state = if *second_chance {
                        ExceptionateIteratorState::JobDebug(self.exception.thread.proc().job())
                    } else {
                        ExceptionateIteratorState::Thread
                    };
                    return Some(proc.debug_exceptionate());
                }
                ExceptionateIteratorState::Thread => {
                    self.state = ExceptionateIteratorState::Process;
                    return Some(self.exception.thread.exceptionate());
                }
                ExceptionateIteratorState::Process => {
                    let proc = self.exception.thread.proc();
                    self.state = ExceptionateIteratorState::Debug(true);
                    return Some(proc.exceptionate());
                }
                ExceptionateIteratorState::JobDebug(ref job) => {
                    let job = job.clone();
                    self.state = ExceptionateIteratorState::Job(job.clone());
                    return Some(job.debug_exceptionate());
                }
                ExceptionateIteratorState::Job(ref job) => {
                    let job = job.clone();
                    let parent = job.parent();
                    let result = job.exceptionate();
                    self.state = parent.map_or(
                        ExceptionateIteratorState::Finished,
                        ExceptionateIteratorState::JobDebug,
                    );
                    return Some(result);
                }
                ExceptionateIteratorState::Finished => return None,
            }
        }
    }
}

/// This is only used by ProcessStarting exceptions
struct JobDebuggerIterator {
    job: Option<Arc<Job>>,
}

impl JobDebuggerIterator {
    /// Create a new JobDebuggerIterator
    fn new(job: Arc<Job>) -> Self {
        JobDebuggerIterator { job: Some(job) }
    }
}

impl Iterator for JobDebuggerIterator {
    type Item = Arc<Exceptionate>;
    fn next(&mut self) -> Option<Self::Item> {
        let result = self.job.as_ref().map(|job| job.debug_exceptionate());
        self.job = self.job.as_ref().and_then(|job| job.parent());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::*;

    #[test]
    fn exceptionate_iterator() {
        let parent_job = Job::new_parentless_job();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let exception = Exception::new(&thread, ExceptionType::Synth, None);
        let actual: Vec<_> = ExceptionateIterator::new(&exception).collect();
        let expected = [
            proc.debug_exceptionate(),
            thread.exceptionate(),
            proc.exceptionate(),
            job.debug_exceptionate(),
            job.exceptionate(),
            parent_job.debug_exceptionate(),
            parent_job.exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(actual, expected));
        }
        Process::exit(&proc, 0);
    }

    #[test]
    fn exceptionate_iterator_second_chance() {
        let parent_job = Job::new_parentless_job();
        let job = parent_job.create_child().unwrap();
        let proc = Process::create(&job, "proc").unwrap();
        let thread = Thread::create(&proc, "thread").unwrap();

        let exception = Exception::new(&thread, ExceptionType::Synth, None);
        exception.inner.lock().second_chance = true;
        let actual: Vec<_> = ExceptionateIterator::new(&exception).collect();
        let expected = [
            proc.debug_exceptionate(),
            thread.exceptionate(),
            proc.exceptionate(),
            proc.debug_exceptionate(),
            job.debug_exceptionate(),
            job.exceptionate(),
            parent_job.debug_exceptionate(),
            parent_job.exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(actual, expected));
        }
        Process::exit(&proc, 0);
    }

    #[test]
    fn job_debugger_iterator() {
        let parent_job = Job::new_parentless_job();
        let job = parent_job.create_child().unwrap();
        let child_job = job.create_child().unwrap();
        let _grandson_job = child_job.create_child().unwrap();

        let actual: Vec<_> = JobDebuggerIterator::new(child_job.clone()).collect();
        let expected = [
            child_job.debug_exceptionate(),
            job.debug_exceptionate(),
            parent_job.debug_exceptionate(),
        ];
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected.iter()) {
            assert!(Arc::ptr_eq(actual, expected));
        }
    }
}
