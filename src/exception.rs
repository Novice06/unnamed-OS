use core::{sync::atomic::Ordering};

use crate::{lock::crit_sec::{CriticalGuard, NonCriticalGuard}, mm::{VirtAddr, paging, virtual_area::VirtualArea}, smp::CpuInfo, task::{self, manager::request_group_exit, signal}};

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

type ExceptionFn = fn(frame: &crate::TrapFrame);
static EXCEPTION_HANDLER: [Option<ExceptionFn>; 32] = {
    let mut table: [Option<ExceptionFn>; 32] = [None; 32];

    table[14] = Some(pagefault_handler);

    table
};

#[unsafe(no_mangle)]
extern "C" fn EXCEPTION_handler(frame: *mut crate::TrapFrame) {
    let frame = unsafe { &mut *frame };

    if let Some(Some(action)) = EXCEPTION_HANDLER.get(frame.interrupt as usize) {
        action(frame);
        return;
    }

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
                Frame: {:#x?}\n\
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

                NonCriticalGuard::with(|| signal::raise_signal(*signum));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PageFaultError(pub u64);

impl PageFaultError {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const RESERVED_WRITE: u64 = 1 << 3;
    pub const INSTRUCTION_FETCH: u64 = 1 << 4;
    pub const PROTECTION_KEY: u64 = 1 << 5;
    pub const SHADOW_STACK: u64 = 1 << 6;

    #[inline]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[inline]
    pub const fn bits(self) -> u64 {
        self.0
    }

    #[inline]
    pub const fn is_present(self) -> bool {
        (self.0 & Self::PRESENT) != 0
    }

    #[inline]
    pub const fn is_write(self) -> bool {
        (self.0 & Self::WRITE) != 0
    }

    #[inline]
    pub const fn is_user(self) -> bool {
        (self.0 & Self::USER) != 0
    }

    #[inline]
    pub const fn is_reserved(self) -> bool {
        (self.0 & Self::RESERVED_WRITE) != 0
    }

    #[inline]
    pub const fn is_exec(self) -> bool {
        (self.0 & Self::INSTRUCTION_FETCH) != 0
    }

    #[inline]
    pub const fn is_protection_key(self) -> bool {
        (self.0 & Self::PROTECTION_KEY) != 0
    }

    #[inline]
    pub const fn is_shadow_stack(self) -> bool {
        (self.0 & Self::SHADOW_STACK) != 0
    }
}

impl core::fmt::Debug for PageFaultError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "PageFaultError({:#x}: {} {} {} {}{}{}{})",
            self.0,
            if self.is_present() { "PROT" } else { "NOT_PRESENT" },
            if self.is_write() { "WRITE" } else { "READ" },
            if self.is_user() { "USER" } else { "KERNEL" },
            if self.is_exec() { "EXEC" } else { "DATA" },
            if self.is_reserved() { " RSVD" } else { "" },
            if self.is_protection_key() { " PK" } else { "" },
            if self.is_shadow_stack() { " SS" } else { "" },
        )
    }
}

fn pagefault_handler(frame: &crate::TrapFrame) {
    let faulty_addr: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, cr2",
            out(reg) faulty_addr,
            options(nomem, nostack, preserves_flags)
        );
    }

    let _guard = NonCriticalGuard::enter(); // making sure interrupt are enabled

    let current_thread = CriticalGuard::with(|| {
        CpuInfo::get_current().current_thread.as_ref().unwrap().clone()
    });
    let err = PageFaultError::new(frame.error);

    if err.is_reserved() {
        panic!(
            "Reserved bit set in page table!\nFrame: {:x?}\nError: {:?}\nCR2: {:#x}",
            frame, err, faulty_addr
        );
    }

    if err.is_user() && faulty_addr >= 0xFFFF_8000_0000_0000 {
        let _ = request_group_exit(     // any mere attempt to access kernelspace from user mode will be punished by DEATH !!
            &current_thread.process,
            task::Reason::SIGNAL(task::signal::SIGSEGV, true),
        );
        return;
    }

    if faulty_addr >= 0xFFFF_8000_0000_0000 {
        panic!(
            "Kernel exception: {} !!\nFrame: {:x?}\nError: {:?}\nCR2: {:#x}",
            exception_name(frame.interrupt as usize),
            frame,
            err,
            faulty_addr
        );
    }

    let resolved = {
        let addr_space = current_thread.process.addr_space.read_priority();

        if let Some(area) = addr_space.find(VirtAddr(faulty_addr)) {
            if err.is_present() 
                && err.is_write()
                && area.can_write()
            {
                match paging::resolve_cow_page(addr_space.pml4, VirtAddr(faulty_addr), &addr_space.page_table_lock) {
                    paging::CowResult::Resolved => true,
                    paging::CowResult::NotCow => true,  // maybe it was resolved on another cpu...
                    paging::CowResult::OutOfMemory => {
                        let _ = request_group_exit(
                            &current_thread.process,
                            task::Reason::SIGNAL(task::signal::SIGKILL, true), // SIGKILL (OOM)
                        );
                        return;
                    }
                }
            } else if !err.is_present() {
                // demand paging !!
                if paging::alloc_pages_low(
                    addr_space.pml4, 
                    area.start, 
                    area.pages,
                    VirtualArea::to_paging_flags(area.flags),
                    &addr_space.page_table_lock
                ).is_err() 
                {
                    if err.is_user() {
                        let _ = request_group_exit(
                            &current_thread.process,
                            task::Reason::SIGNAL(task::signal::SIGKILL, true), // SIGKILL (OOM)
                        );
                        return;
                    }

                    // this is not optimal !! at all
                    panic!(
                        "Kernel exception: {} !!\nFrame: {:#x?}\nError: {:?}\nCR2: {:#x}",
                        exception_name(frame.interrupt as usize),
                        frame,
                        err,
                        faulty_addr
                    );
                }

                true
            } else {
                // other error
                false
            }
        } else {
            false
        }
    };

    if resolved {
        return;
    }

    if err.is_user() {
        let signum = task::signal::SIGSEGV;
        current_thread
            .blocked_signals
            .fetch_and(!(1 << signum), Ordering::AcqRel);

        if let Some(Some(handler)) = current_thread.process.signals.lock().actions.get_mut(signum)
            && handler.handler == signal::SIG_IGN
        {
            handler.flags |= signal::SIGFLAG_FORCEDFL;
        }

        signal::raise_signal(signum);
    } else {
        panic!(
            "Kernel exception: {} !!\nFrame: {:#x?}\nError: {:?}\nCR2: {:#x}",
            exception_name(frame.interrupt as usize),
            frame,
            err,
            faulty_addr
        );
    }
}