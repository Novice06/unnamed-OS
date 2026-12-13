use core::sync::atomic::Ordering;

use alloc::sync::Arc;

use crate::{lock::crit_sec::CriticalGuard, smp::CpuInfo, task::{Process, scheduler::wake_thread}};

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
        let _ = super::request_group_exit(proc, super::Reason::SIGNAL(9, false));
        return;
    }

    if signum == 19 {   // stop
        proc.signals.lock().stopped = true;
        return;
    }

    if signum == 18 { // cont
        let mut stopped_threads = {
            let mut  sig = proc.signals.lock();
            sig.stopped = false;
            core::mem::take(&mut sig.stop_queue)
        };

        while let Some(thread) = stopped_threads.pop() {
            wake_thread(thread);
        }

        return;
    }

    let chosen_thread = {
        let threads = proc.threads.lock();
        let chosen_thread = threads.iter().find(|weak_thread| {
            let Some(thread) = weak_thread.upgrade() else {
                return false;
            };

            if (thread.blocked_signals.load(Ordering::Acquire) & (1 << signum)) != 0  {
                return false;
            };

            return true;
        });

        if let Some(weak_thread) = chosen_thread {
            weak_thread.upgrade()
        } else {
            None
        }
    };

    let Some(chosen_thread) = chosen_thread else {
        proc.signals.lock().shared_pending |= 1 << signum;
        return;
    };

    chosen_thread.pending_signals.fetch_or(1 << signum, Ordering::AcqRel);
}

pub fn raise_signal(signum: usize) {
    if signum > 31 { return; }

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    if signum == 9 {
        let _ = super::request_group_exit(&current_thread.process, super::Reason::SIGNAL(9, false));
        return;
    }

    if signum == 19 {
        current_thread.process.signals.lock().stopped = true;
        return;
    }

    if signum == 18 {
        let mut stopped_threads = {
            let mut  sig = current_thread.process.signals.lock();
            sig.stopped = false;
            core::mem::take(&mut sig.stop_queue)
        };

        while let Some(thread) = stopped_threads.pop() {
            wake_thread(thread);
        }
        
        return;
    }

    current_thread.pending_signals.fetch_or(1 << signum, Ordering::AcqRel);
}

pub fn handle_signals(_frame: &crate::TrapFrame, signum: usize) {

    // in TASK_before_usermode...

    if signum > 31 { return; }

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    match DEFAULT_SIGNAL_ACTION[signum] {
        DefaultSignalAction::Term => {
            let _ = super::request_group_exit(&current_thread.process, super::Reason::SIGNAL(signum, false));
        },
        DefaultSignalAction::Core => {
            let _ = super::request_group_exit(&current_thread.process, super::Reason::SIGNAL(signum, true));
        },
        DefaultSignalAction::Stop => current_thread.process.signals.lock().stopped = true,

        _ => {},
    };
}