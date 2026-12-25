use core::sync::atomic::Ordering;

use crate::{lock::crit_sec::CriticalGuard, smp::CpuInfo, task::signal};

fn exception_name(vector: usize) -> &'static str {
    match vector {
        0  => "\x1b[1;31mDivide Error (#DE)\x1b[0m",
        1  => "\x1b[1;33mDebug (#DB)\x1b[0m",
        2  => "\x1b[1;31mNon-Maskable Interrupt (NMI)\x1b[0m",
        3  => "\x1b[1;33mBreakpoint (#BP)\x1b[0m",
        4  => "\x1b[1;31mOverflow (#OF)\x1b[0m",
        5  => "\x1b[1;31mBound Range Exceeded (#BR)\x1b[0m",
        6  => "\x1b[1;31mInvalid Opcode (#UD)\x1b[0m",
        7  => "\x1b[1;31mDevice Not Available (#NM)\x1b[0m",
        8  => "\x1b[1;41mDOUBLE FAULT (#DF)\x1b[0m",
        9  => "\x1b[1;31mCoprocessor Segment Overrun\x1b[0m",
        10 => "\x1b[1;31mInvalid TSS (#TS)\x1b[0m",
        11 => "\x1b[1;31mSegment Not Present (#NP)\x1b[0m",
        12 => "\x1b[1;31mStack-Segment Fault (#SS)\x1b[0m",
        13 => "\x1b[1;31mGeneral Protection Fault (#GP)\x1b[0m",
        14 => "\x1b[1;31mPage Fault (#PF)\x1b[0m",
        15 => "\x1b[1;90mReserved\x1b[0m",
        16 => "\x1b[1;31mx87 FPU Error (#MF)\x1b[0m",
        17 => "\x1b[1;31mAlignment Check (#AC)\x1b[0m",
        18 => "\x1b[1;41mMACHINE CHECK (#MC)\x1b[0m",
        19 => "\x1b[1;31mSIMD Floating-Point (#XM)\x1b[0m",
        20 => "\x1b[1;31mVirtualization Exception (#VE)\x1b[0m",
        21 => "\x1b[1;31mControl Protection (#CP)\x1b[0m",
        22..=27 => "\x1b[1;90mReserved\x1b[0m",
        28 => "\x1b[1;31mHypervisor Injection (#HV)\x1b[0m",
        29 => "\x1b[1;31mVMM Communication (#VC)\x1b[0m",
        30 => "\x1b[1;31mSecurity Exception (#SX)\x1b[0m",
        31 => "\x1b[1;90mReserved\x1b[0m",
        _ => "\x1b[1;37mUnknown Exception\x1b[0m",
    }
}

enum ExceptionAction {
    Panic,
    Signal(usize),
}

const DEFAULT_EXCEPTION_ACTIONS: [ExceptionAction; 32] = [
    // 0: Divide Error (#DE)
    ExceptionAction::Signal(signal::SIGFPE),

    // 1: Debug (#DB)
    ExceptionAction::Signal(signal::SIGTRAP),

    // 2: Non-Maskable Interrupt (NMI)
    ExceptionAction::Panic,

    // 3: Breakpoint (#BP)
    ExceptionAction::Signal(signal::SIGTRAP),

    // 4: Overflow (#OF)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 5: Bound Range Exceeded (#BR)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 6: Invalid Opcode (#UD)
    ExceptionAction::Signal(signal::SIGILL),

    // 7: Device Not Available (#NM)
    ExceptionAction::Signal(signal::SIGFPE),

    // 8: Double Fault (#DF)
    ExceptionAction::Panic,

    // 9: Coprocessor Segment Overrun
    ExceptionAction::Panic,

    // 10: Invalid TSS (#TS)
    ExceptionAction::Panic,

    // 11: Segment Not Present (#NP)
    ExceptionAction::Signal(signal::SIGBUS),

    // 12: Stack-Segment Fault (#SS)
    ExceptionAction::Signal(signal::SIGBUS),

    // 13: General Protection Fault (#GP)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 14: Page Fault (#PF)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 15: Reserved
    ExceptionAction::Panic,

    // 16: x87 FPU Error (#MF)
    ExceptionAction::Signal(signal::SIGFPE),

    // 17: Alignment Check (#AC)
    ExceptionAction::Signal(signal::SIGBUS),

    // 18: Machine Check (#MC)
    ExceptionAction::Panic,

    // 19: SIMD Floating-Point (#XM)
    ExceptionAction::Signal(signal::SIGFPE),

    // 20: Virtualization Exception (#VE)
    ExceptionAction::Panic,

    // 21: Control Protection (#CP)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 22-27: Reserved
    ExceptionAction::Panic,
    ExceptionAction::Panic,
    ExceptionAction::Panic,
    ExceptionAction::Panic,
    ExceptionAction::Panic,
    ExceptionAction::Panic,

    // 28: Hypervisor Injection (#HV)
    ExceptionAction::Panic,

    // 29: VMM Communication (#VC)
    ExceptionAction::Panic,

    // 30: Security Exception (#SX)
    ExceptionAction::Signal(signal::SIGSEGV),

    // 31: Reserved
    ExceptionAction::Panic,
];

#[unsafe(no_mangle)]
extern "C" fn EXCEPTION_handler(frame: *mut crate::TrapFrame) {
    let frame = unsafe { &mut *frame };

    if (frame.cs & 3) != 3 {    // this means the exception came from the kernel
        panic!(
            "Kernel exception: {} !!\n\
            Frame: {:x?}\n\
            KERNEL PANIC !!",
            exception_name(frame.interrupt as usize),
            frame
        );
    }

    if let Some(action) = DEFAULT_EXCEPTION_ACTIONS.get(frame.interrupt as usize) {
        match action {
            ExceptionAction::Panic => panic!(
                "Kernel exception: {} !!\n\
                Frame: {:x?}\n\
                KERNEL PANIC !!",
                exception_name(frame.interrupt as usize),
                frame
            ),

            ExceptionAction::Signal(signum) => {
                let current_thread = CriticalGuard::with(|| {
                    CpuInfo::get_current().current_thread.as_ref().unwrap().clone()
                });
                current_thread.blocked_signals.fetch_and(!(1 << *signum), Ordering::AcqRel);    // making sure the signal is unblocked
                
                if let Some(Some(handler)) = current_thread.process.signals.lock().actions.get_mut(*signum)
                    && handler.handler == signal::SIG_IGN    
                {
                    handler.flags |= signal::SIGFLAG_FORCEDFL; // if the signal is being ignored force default action
                }

                signal::raise_signal(*signum);
            }
        }
    }
}