use core::sync::atomic::Ordering;

use alloc::{sync::Arc, vec::Vec};

use crate::{lock::crit_sec::CriticalGuard, smp::CpuInfo, task::{Process, scheduler}};

#[repr(usize)]
#[derive(Clone, Copy)]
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
        proc.signals.lock().stopped = false;
        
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

        return;
    }

    current_thread.pending_signals.fetch_or(1 << signum, Ordering::AcqRel);
}

pub fn handle_signal(_frame: &crate::TrapFrame, signum: usize) {

    // in TASK_before_usermode...

    if signum > 31 { return; }

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    match DEFAULT_SIGNAL_ACTION[signum] {
        DefaultSignalAction::Term => {
            let _ = super::manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(signum, false));
        },
        DefaultSignalAction::Core => {
            let _ = super::manager::request_group_exit(&current_thread.process, super::Reason::SIGNAL(signum, true));
        },
        DefaultSignalAction::Stop => current_thread.process.signals.lock().stopped = true,

        _ => {},
    };
}