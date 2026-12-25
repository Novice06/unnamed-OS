use core::sync::atomic::Ordering;

use alloc::{boxed::Box, sync::Arc, vec::Vec};

use crate::{lock::crit_sec::CriticalGuard, smp::CpuInfo, task::{Process, manager, scheduler}};

pub const SIGHUP: usize = 1;
pub const SIGINT: usize = 2;
pub const SIGQUIT: usize = 3;
pub const SIGILL: usize = 4;
pub const SIGTRAP: usize = 5;
pub const SIGABRT: usize = 6;
pub const SIGBUS: usize = 7;
pub const SIGFPE: usize = 8;
pub const SIGKILL: usize = 9;
pub const SIGUSR1: usize = 10;
pub const SIGSEGV: usize = 11;
pub const SIGUSR2: usize = 12;
pub const SIGPIPE: usize = 13;
pub const SIGALRM: usize = 14;
pub const SIGTERM: usize = 15;
pub const SIGSTKFLT: usize = 16;
pub const SIGCHLD: usize = 17;
pub const SIGCONT: usize = 18;
pub const SIGSTOP: usize = 19;
pub const SIGTSTP: usize = 20;
pub const SIGTTIN: usize = 21;
pub const SIGTTOU: usize = 22;
pub const SIGURG: usize = 23;
pub const SIGXCPU: usize = 24;
pub const SIGXFSZ: usize = 25;
pub const SIGVTALRM: usize = 26;
pub const SIGPROF: usize = 27;
pub const SIGWINCH: usize = 28;
pub const SIGIO: usize = 29;
pub const SIGPWR: usize = 30;
pub const SIGSYS: usize = 31;

#[repr(usize)]
#[derive(Clone, Copy, PartialEq)]
enum DefaultSignalAction {
    Term,
    Core,
    Ign,
    Stop,
    Cont,
}

const DEFAULT_SIGNAL_ACTION: [DefaultSignalAction; 32] = [
    DefaultSignalAction::Ign, // 0
    DefaultSignalAction::Term, // 1, SIGHUP, Term
    DefaultSignalAction::Term, // 2, SIGINT, Term
    DefaultSignalAction::Core, // 3, SIGQUIT, Core
    DefaultSignalAction::Core, // 4, SIGILL, Core
    DefaultSignalAction::Core, // 5, SIGTRAP, Core
    DefaultSignalAction::Core, // 6, SIGABRT, Core
    DefaultSignalAction::Core, // 7, SIGBUS, Core
    DefaultSignalAction::Core, // 8, SIGFPE, Core
    DefaultSignalAction::Term, // 9, SIGKILL, Term,
    DefaultSignalAction::Term, // 10, SIGUSR1, Term
    DefaultSignalAction::Core, // 11, SIGSEGV, Core
    DefaultSignalAction::Term, // 12, SIGUSR2, Term
    DefaultSignalAction::Term, // 13, SIGPIPE, Term
    DefaultSignalAction::Term, // 14, SIGALRM, Term
    DefaultSignalAction::Term, // 15, SIGTERM, Term
    DefaultSignalAction::Term, // 16, SIGSTKFLT, Term
    DefaultSignalAction::Ign,  // 17, SIGCHLD, Ign
    DefaultSignalAction::Cont, // 18, SIGCONT, Cont,
    DefaultSignalAction::Stop, // 19, SIGSTOP, Stop,
    DefaultSignalAction::Stop, // 20, SIGTSTP, Stop
    DefaultSignalAction::Stop, // 21, SIGTTIN, Stop
    DefaultSignalAction::Stop, // 22, SIGTTOU, Stop
    DefaultSignalAction::Ign,  // 23, SIGURG, Ign
    DefaultSignalAction::Core, // 24, SIGXCPU, Core
    DefaultSignalAction::Core, // 25, SIGXFSZ, Core
    DefaultSignalAction::Term, // 26, SIGVTALRM, Term
    DefaultSignalAction::Term, // 27, SIGPROF, Term
    DefaultSignalAction::Ign,  // 28, SIGWINCH, Ign
    DefaultSignalAction::Term, // 29, SIGIO, Term
    DefaultSignalAction::Term, // 30, SIGPWR, Term
    DefaultSignalAction::Core, // 31, SIGSYS, Core
];

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

pub const SIGFLAG_NOCLDSTOP: u64   = 1 << 0;
pub const SIGFLAG_NOCLDWAIT: u64   = 1 << 1;
pub const SIGFLAG_NODEFER: u64     = 1 << 2;
pub const SIGFLAG_RESETHAND: u64   = 1 << 3;
pub const SIGFLAG_ONSTACK: u64     = 1 << 4;
pub const SIGFLAG_FORCEDFL: u64    = 1 << 5;    // force default action no matter what
pub const SIGFLAG_RESTART: u64     = 1 << 6;   // if the task is waiting in an uninterruptible state dont interrupt it
pub const SIGFLAG_SIGINFO: u64     = 1 << 7;    // non relevant flag for the kernel because we always give the user all the infos
pub const SIGFLAG_RESTORER: u64         = 1 << 8;    // same as the above 

pub fn send_signal(proc: &Arc<Process>, signum: usize) {
    if signum > 31 { return; }

    if signum == 9 {    // kill
        let _ = super::manager::request_group_exit(proc, super::Reason::SIGNAL(9, false));
        return;
    }

    if signum == 19 {   // stop
        proc.signals.lock().stopped = true;
        return;
    }

    if signum == 18 { // cont
        let was_stopped = core::mem::replace(&mut proc.signals.lock().stopped, false);
        
        if was_stopped {
            let threads: Vec<_> = {
                proc.threads
                    .lock()
                    .iter()
                    .filter_map(|thread| thread.upgrade())
                    .collect()
            };

            for thread in threads {
                scheduler::wake_interruptible(thread);
            }
        }

        return;
    }

    // ignored signals dont need to be sent !
    if let Some(action) = proc.signals.lock().actions[signum]
        && action.handler == SIG_IGN
    {
        return;
    } else if DEFAULT_SIGNAL_ACTION[signum] == DefaultSignalAction::Ign {
        return;
    }

    let chosen_thread = {
        let threads: Vec<_> = {
            proc.threads
                .lock()
                .iter()
                .filter_map(|thread| thread.upgrade())
                .collect()
        };

        threads.into_iter().filter(|t| (t.blocked_signals.load(Ordering::Acquire) & (1 << signum)) == 0).next()
    };

    let Some(chosen_thread) = chosen_thread else {
        proc.signals.lock().shared_pending |= 1 << signum;
        return;
    };

    chosen_thread.pending_signals.fetch_or(1 << signum, Ordering::AcqRel);
    scheduler::wake_interruptible(chosen_thread);
}

pub fn raise_signal(signum: usize) {
    if signum > 31 { return; }

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    if signum == 9 {
        let _ = super::manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(9, false));
        return;
    }

    if signum == 19 {
        current_thread.process.signals.lock().stopped = true;
        return;
    }

    if signum == 18 {
        let was_stopped = core::mem::replace(&mut current_thread.process.signals.lock().stopped, false);
        
        if was_stopped {
            let threads: Vec<_> = {
                current_thread.process.threads
                    .lock()
                    .iter()
                    .filter_map(|thread| thread.upgrade())
                    .collect()
            };

            for thread in threads {
                scheduler::wake_interruptible(thread);
            }
        }

        return;
    }

    // ignored signals dont need to be sent !
    if let Some(action) = current_thread.process.signals.lock().actions[signum]
        && action.handler == SIG_IGN
    {
        return;
    } else if DEFAULT_SIGNAL_ACTION[signum] == DefaultSignalAction::Ign {
        return;
    }

    current_thread.pending_signals.fetch_or(1 << signum, Ordering::AcqRel);
}

#[repr(C)]
struct SigInfo {
    si_signo: i32,
    si_errno: i32,
    si_code: i32,
    _pad: i32,
    _fields: [u8; 112],
}

impl SigInfo {
    fn simple(signum: i32) -> Self {
        Self {
            si_signo: signum,
            si_errno: 0,
            si_code: 0, // SI_USER
            _pad: 0,
            _fields: [0; 112],
        }
    }
}

#[derive(Default)]
#[repr(C)]
struct StackT {
    ss_sp: u64,
    ss_flags: i32,
    _pad: i32,
    ss_size: usize,
}

#[repr(C)]
struct MContext {
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    rdi: u64,
    rsi: u64,
    rbp: u64,
    rbx: u64,
    rdx: u64,
    rax: u64,
    rcx: u64,
    rsp: u64,
    rip: u64,
    eflags: u64,
    csgsfs: u64,    // (cs) | (gs << 16) | (fs << 32) | (ss << 48)
    err: u64,
    trapno: u64,
    oldmask: u64,
    cr2: u64,
    fpregs: u64,    // pointer to FXSAVE/XSAVE buffer
    _reserved: [u64; 8],
}

impl MContext {
    fn from_trap_frame(frame: &crate::TrapFrame, oldmask: u64, fpregs_user_ptr: u64) -> Self {
        let csgsfs = (frame.cs & 0xFFFF) | ((frame.ss & 0xFFFF) << 48);

        Self {
            r8: frame.r8,
            r9: frame.r9,
            r10: frame.r10,
            r11: frame.r11,
            r12: frame.r12,
            r13: frame.r13,
            r14: frame.r14,
            r15: frame.r15,
            rdi: frame.rdi,
            rsi: frame.rsi,
            rbp: frame.rbp,
            rbx: frame.rbx,
            rdx: frame.rdx,
            rax: frame.rax,
            rcx: frame.rcx,
            rsp: frame.rsp,
            rip: frame.rip,
            eflags: frame.rflags,
            csgsfs,
            err: frame.error,
            trapno: frame.interrupt,
            oldmask,
            cr2: 0,
            fpregs: fpregs_user_ptr,
            _reserved: [0; 8],
        }
    }

    fn restore_trap_frame(&self, frame: &mut crate::TrapFrame) {
        frame.r8 = self.r8;
        frame.r9 = self.r9;
        frame.r10 = self.r10;
        frame.r11 = self.r11;
        frame.r12 = self.r12;
        frame.r13 = self.r13;
        frame.r14 = self.r14;
        frame.r15 = self.r15;
        frame.rdi = self.rdi;
        frame.rsi = self.rsi;
        frame.rbp = self.rbp;
        frame.rbx = self.rbx;
        frame.rdx = self.rdx;
        frame.rax = self.rax;
        frame.rcx = self.rcx;
        frame.rsp = self.rsp;
        frame.rip = self.rip;
        frame.rflags = self.eflags;
        frame.cs = self.csgsfs & 0xFFFF;
        frame.ss = (self.csgsfs >> 48) & 0xFFFF;
    }
}

#[repr(C)]
struct UContext {
    uc_flags: u64,
    uc_link: u64,
    uc_stack: StackT,
    uc_mcontext: MContext,
    uc_sigmask: u64,
}

#[repr(C, align(16))]
struct SignalStack {
    restorer: u64,
    signum: u64,
    _pad: u64,
    siginfo: SigInfo,
    context: UContext,
    sse: [u8; 512],
}

impl SignalStack {
    fn new(
        frame: &crate::TrapFrame,
        signum: i32,
        blocked_signals: u64,
        restorer: u64,
        fpregs_user_ptr: u64,
        sse: [u8; 512]
    ) -> Self {
        let context = UContext {
            uc_flags: 0,
            uc_link: 0,
            uc_stack: StackT::default(),
            uc_mcontext: MContext::from_trap_frame(frame, blocked_signals, fpregs_user_ptr),
            uc_sigmask: blocked_signals,
        };

        Self {
            restorer,
            signum: signum as u64,
            _pad: 0,
            siginfo: SigInfo::simple(signum),
            context,
            sse,
        }
    }
}

pub fn handle_signal(frame: &mut crate::TrapFrame, signum: usize, from_syscall: bool) {
    if signum == 0 || signum > 31 {
        return;
    }
    let current_thread = CriticalGuard::with(|| {
        CpuInfo::get_current().current_thread.as_ref().unwrap().clone()
    });

    let action = current_thread.process.signals.lock().actions[signum];
    if let Some(handler) = action
        && handler.handler != SIG_DFL
        && (handler.flags & SIGFLAG_FORCEDFL) == 0
    {
        if handler.handler == SIG_IGN {
            return;
        }

        if from_syscall 
            && frame.rax == crate::syscall::Errno::EINTR.to_ret() as u64
            && (handler.flags & SIGFLAG_RESTART) != 0 
        {
            frame.rax = frame.error;   // restoring original rax
            frame.rip -= 2; // rewind bytes instruction back (both syscall and int 0x80 are 2bytes size in x86_64)
        }

        if (handler.flags & SIGFLAG_RESETHAND) != 0 {
            current_thread.process.signals.lock().actions[signum] = None;
        }

        let sig_self_mask = if (handler.flags & SIGFLAG_NODEFER) == 0 {
            1u64 << signum
        } else {
            0
        };
        let block_request = handler.mask | sig_self_mask;

        let default_sp = frame.rsp - 128; // we dont touch the red zone (which is 128bytes according to sysV abi)
        let stack_ptr = if let Some(alt_stack) = &mut *current_thread.alt_sigstack.lock() {
            if (handler.flags & SIGFLAG_ONSTACK) != 0 
                && (alt_stack.flags & super::SIGSTACK_DISABLE) == 0 // and not disabled
                && (alt_stack.flags & super::SIGSTACK_ONSTACK) == 0
            {
                alt_stack.flags |= super::SIGSTACK_ONSTACK;
                alt_stack.sig_depth += 1;

                alt_stack.stack.0 + alt_stack.size
            } else {
                if (alt_stack.flags & super::SIGSTACK_ONSTACK) != 0 {
                    alt_stack.sig_depth += 1; // we're already on this stack increasing depth
                }

                default_sp
            }
        } else {
            default_sp
        };

        let signal_stack_len = core::mem::size_of::<SignalStack>() as u64;

        // align to 16 bytes then move back by 8:
        // stack_base ≡ 8 (mod 16) -> System V ABI respected upon handler entry
        let stack_base = (stack_ptr.saturating_sub(signal_stack_len) & !0xF).saturating_sub(8);

        let siginfo_ptr = stack_base + core::mem::offset_of!(SignalStack, siginfo) as u64;
        let ucontext_ptr = stack_base + core::mem::offset_of!(SignalStack, context) as u64;
        let fpregs_ptr = stack_base + core::mem::offset_of!(SignalStack, sse) as u64;

        let sse_state = {
            let state = Box::new(super::SSEState::new());   // using box (heap) because rust cannot guarantee a 16bytes aligned stack (in bare metal the stack often comes from assembly which can set rsp to any garbage)
            let sse_state = state.data.as_ref().as_ptr();

            unsafe {
                core::arch::asm!(
                    "fxsave [{}]",
                    in(reg) sse_state,
                    options(nostack, preserves_flags),
                );
            };

            state
        };

        let signal_stack = SignalStack::new(
            frame,
            signum as i32,
            current_thread.blocked_signals.load(Ordering::Acquire) >> 1,    // this is due to the difference of represantation of signal mask between the user and kernel
            handler.restorer,
            fpregs_ptr,
            sse_state.data,
        );

        if crate::syscall::copy_to_user(
            stack_base,
            core::ptr::from_ref(&signal_stack) as *mut u8,
            signal_stack_len as usize,
        )
        .is_err()
        {
            let _ = manager::request_group_exit(
                &current_thread.process,
                super::Reason::SIGNAL(11, true),
            );
            return;
        }

        current_thread.blocked_signals.fetch_or(block_request, Ordering::AcqRel);

        frame.rsp = stack_base;
        frame.rip = handler.handler;
        frame.rdi = signum as u64;
        frame.rsi = siginfo_ptr;
        frame.rdx = ucontext_ptr;
        frame.rax = 0;
    } else {
        match DEFAULT_SIGNAL_ACTION[signum] {
            DefaultSignalAction::Term => {
                let _ = super::manager::request_group_exit(
                    &current_thread.process,
                    super::Reason::SIGNAL(signum, false),
                );
            }
            DefaultSignalAction::Core => {
                let _ = super::manager::request_group_exit(
                    &current_thread.process,
                    super::Reason::SIGNAL(signum, true),
                );
            }
            DefaultSignalAction::Stop => {
                current_thread.process.signals.lock().stopped = true;
            }
            _ => {}
        };
    }
}

const USER_CS: u64 = 0x20 | 3;
const USER_SS: u64 = 0x18 | 3;

// flags the user can modifie in RFLAGS : CF, PF, AF, ZF, SF, DF, OF
const RFLAGS_USER_MASK: u64 = 0x0CD5;
const RFLAGS_IF: u64 = 1 << 9;
const DEFAULT_MXCSR_MASK: u32 = 0x0000_FFBF;

fn sanitize_fxsave(sse: &mut [u8; 512]) {
    // inn the 64-bit FXSAVE structure, MXCSR is a u32 at offset 24..28
    // reserved bits set to 1 cause a #GP exception during `fxrstor`

    let mxcsr = u32::from_le_bytes([sse[24], sse[25], sse[26], sse[27]]);
    let safe_mxcsr = mxcsr & DEFAULT_MXCSR_MASK;
    sse[24..28].copy_from_slice(&safe_mxcsr.to_le_bytes());
}

pub fn finish_signal(frame: &mut crate::TrapFrame) {
    let current_thread = CriticalGuard::with(|| {
        CpuInfo::get_current().current_thread.as_ref().unwrap().clone()
    });

    let signal_stack_len = core::mem::size_of::<SignalStack>();
    let stack_base = frame.rsp.wrapping_sub(8); // because the handler's ret instruction has done `rsp+=8`

    // stack sanitization
    if (stack_base & 0xF) != 8 || !crate::syscall::access_ok(stack_base, signal_stack_len as u64) {
        let _ = manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(11, true));
        return;
    }

    if let Some(alt_stack) = current_thread.alt_sigstack.lock().as_mut() {
        alt_stack.sig_depth = alt_stack.sig_depth.saturating_sub(1);

        if alt_stack.sig_depth == 0 {
            alt_stack.flags &= !super::SIGSTACK_ONSTACK;
        }
    }

    let mut signal_stack = SignalStack::new(frame, 0, 0, 0, 0, [0u8; 512]);
    if crate::syscall::copy_from_user(
        core::ptr::from_mut(&mut signal_stack) as *mut u8,
        stack_base,
        signal_stack_len,
    )
    .is_err()
    {
        // you trynna get smart with me boy ??? NOW DIE !!! 
        let _ = manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(11, true));
        return;
    }

    // sanitization of sse state
    sanitize_fxsave(&mut signal_stack.sse);
    let sse_ptr = signal_stack.sse.as_ptr();
    unsafe {
        core::arch::asm!(
            "fxrstor [{}]",
            in(reg) sse_ptr,
            options(nostack, preserves_flags),
        );
    }

    signal_stack.context.uc_mcontext.restore_trap_frame(frame);

    // sanitization of TrapFrame (never trust userland)
    if !crate::syscall::access_ok(frame.rip, 8) || !crate::syscall::access_ok(frame.rsp, 8) {
        let _ = manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(11, true));
        return;
    }
    // force user selector no matter what !
    frame.cs = USER_CS;
    frame.ss = USER_SS;
    frame.rflags = (frame.rflags & RFLAGS_USER_MASK) | RFLAGS_IF;

    // this is due to the difference of represantation of signal mask between the user and kernel
    let restored_mask = signal_stack.context.uc_sigmask << 1;   // because the user uses n-1 bit mask
    current_thread.blocked_signals.store(restored_mask, Ordering::Release);
}