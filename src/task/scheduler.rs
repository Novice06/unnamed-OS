use core::sync::atomic::Ordering;

use alloc::{collections::VecDeque, sync::Arc};

use crate::{CpuInfo, ISR_registerNewHandler, enable_interrupts, lock::{crit_sec::CriticalGuard, spinlock::SpinLockIrqSave}, mm::{PhyAddr, VirtAddr}, task::{manager::TASK_MANAGER, Thread, ThreadState::self, context_switch}};


static RUNQUEUE: SpinLockIrqSave<VecDeque<Arc<Thread>>> = SpinLockIrqSave::new(VecDeque::new());

/// shedule a new thread only use this function to schedule a new thread
pub fn schedule_thread(thread: Arc<Thread>) -> Result<(), Arc<Thread>> {
    if thread.test_and_set_state(ThreadState::New, ThreadState::Ready) != ThreadState::New {
        return Err(thread);
    }

    RUNQUEUE.lock().push_back(thread);
    Ok(())
}
/// schedule a thread that wasnt already running or ready(meaning in the RUNQUEUE)
pub fn wake_thread(thread: Arc<Thread>) {
    loop {
        match thread.get_state() {
            ThreadState::Waiting => {
                if thread.test_and_set_state(ThreadState::Waiting, ThreadState::Ready) != ThreadState::Waiting {
                    continue;
                }

                RUNQUEUE.lock().push_back(thread);
                return;
            },
            ThreadState::Sleeping => {
                if thread.test_and_set_state(ThreadState::Sleeping, ThreadState::Running) != ThreadState::Sleeping {
                    continue;
                }

                return;
            },
            _ => return,
        }
    }
}

pub fn wake_interruptible(thread: Arc<Thread>) {
    loop {
        match thread.get_state() {
            ThreadState::WaitingInterruptible => {
                if thread.test_and_set_state(ThreadState::WaitingInterruptible, ThreadState::Ready) != ThreadState::WaitingInterruptible {
                    continue;
                }

                RUNQUEUE.lock().push_back(thread);
                return;
            },
            ThreadState::SleepingInterruptible => {
                if thread.test_and_set_state(ThreadState::SleepingInterruptible, ThreadState::Running) != ThreadState::SleepingInterruptible {
                    continue;
                }

                return;
            },
            _ => return,
        }
    }
}

pub struct InterruptibleQueue {
    waiters: SpinLockIrqSave<VecDeque<Arc<Thread>>>,
}

impl InterruptibleQueue {
    pub const fn new() -> Self {
        Self {
            waiters: SpinLockIrqSave::new(VecDeque::new()),
        }
    }

    pub fn wake_one(&self) {
        let thread = { self.waiters.lock().pop_front() };
        if let Some(t) = thread {
            wake_interruptible(t);
        }
    }

    pub fn wake_all(&self) {
        let mut waiters = self.waiters.lock();
        while let Some(t) = waiters.pop_front() {
            wake_interruptible(t);
        }
    }

    pub fn prepare_to_wait(&self) {
        CriticalGuard::with(|| {
            let thread = CpuInfo::get_current().current_thread.as_ref().unwrap().clone();
            thread.set_state(ThreadState::SleepingInterruptible);

            if Self::has_pending_interrupt(&thread) {
                thread.test_and_set_state(ThreadState::SleepingInterruptible, ThreadState::Running);
                return;
            }

            let mut waiters = self.waiters.lock();
            waiters.push_back(thread);
        });
    }

    pub fn wait(&self) -> Result<(), ()> {
        let thread = CriticalGuard::with(|| {
            CpuInfo::get_current().current_thread.as_ref().unwrap().clone()
        });

        yield_task();

        {   // whatever happened we need to remove ourselve from the queue if we're in it
            let mut waiters = self.waiters.lock();
            waiters.retain(|t| !Arc::ptr_eq(t, &thread));
        }

        if Self::has_pending_interrupt(&thread)  {
            return Err(());
        }

        Ok(())
    }

    fn has_pending_interrupt(thread: &Arc<Thread>) -> bool {
        let sig = thread.process.signals.lock();
        let blocked = thread.blocked_signals.load(Ordering::Acquire);
        let thread_pending = thread.pending_signals.load(Ordering::Acquire) & !blocked;
        let shared_pending = sig.shared_pending & !blocked;

        sig.group_exit.is_some()
            || sig.stopped
            || thread_pending != 0
            || shared_pending != 0
    }
}

pub fn yield_task() {

    let _guard = CriticalGuard::enter_critical_section();   // very important

    let this_cpu = CpuInfo::get_current();

    let next_thread = if let Some(thread) = RUNQUEUE.lock().pop_front() {
        thread
    } else if this_cpu.current_thread.as_ref().unwrap().get_state() != ThreadState::Running {
        this_cpu.idle_thread.as_ref().cloned().expect("no idle thread found")
    }
    else {
        return;
    };

    let previous_thread = this_cpu.current_thread.take().unwrap();

    let PhyAddr(cr3) = next_thread.process.cr3;
    let new_rsp = unsafe {
        *next_thread.rsp.get()
    };
    let old_rsp_ptr = previous_thread.rsp.get();

    this_cpu.previous_thread = Some(previous_thread);

    next_thread.set_state(ThreadState::Running);
    this_cpu.current_thread = Some(next_thread);

    unsafe {
        context_switch(cr3, old_rsp_ptr, new_rsp);
    }

    finish_context_switch();
}

fn finish_context_switch() -> Arc<Thread> {
    let this_cpu = CpuInfo::get_current();

    let previous_thread = this_cpu.previous_thread.take().expect("impossible !! we're finishing a context switch without a previous task?");
    previous_thread.save_sse();

    // if its not the idle thread
    if !Arc::ptr_eq(&previous_thread, this_cpu.idle_thread.as_ref().unwrap()) {

        match previous_thread.get_state() {
            ThreadState::Running => {
                previous_thread.set_state(ThreadState::Ready);
                RUNQUEUE.lock().push_back(previous_thread);
            },

            ThreadState::Dead => TASK_MANAGER.reap_thread(previous_thread),

            ThreadState::Sleeping => {
                if previous_thread.test_and_set_state(ThreadState::Sleeping, ThreadState::Waiting) != ThreadState::Sleeping {
                    previous_thread.set_state(ThreadState::Ready);
                    RUNQUEUE.lock().push_back(previous_thread);
                }
            },

            ThreadState::SleepingInterruptible => {
                if previous_thread.test_and_set_state(ThreadState::SleepingInterruptible, ThreadState::WaitingInterruptible) != ThreadState::SleepingInterruptible {
                    previous_thread.set_state(ThreadState::Ready);
                    RUNQUEUE.lock().push_back(previous_thread);
                }
            }

            _ => (),
        }
    }

    let current_thread = this_cpu.current_thread.as_ref().unwrap().clone();
    current_thread.restore_sse();

    let kernel_stack_top = VirtAddr(current_thread.kernel_stack.0 + Thread::KERNEL_STACK_PAGES as u64 * 0x1000);
    this_cpu.set_kernel_stack(kernel_stack_top);
    this_cpu.set_fs_base(current_thread.get_fs());

    current_thread
}

pub fn thread_start() -> ! {

    let (entry_point, user_frame) = {
        let current_thread = CriticalGuard::with(finish_context_switch);
        (current_thread.entry_point, current_thread.user_frame)
    };

    unsafe { enable_interrupts(); }

    if let Some(user_frame) = user_frame {
        unsafe {
            super::switch_to_usermode(core::ptr::from_ref(&user_frame));
        }
    } else {
        let VirtAddr(entry_point_ptr) = entry_point;
        let entry_point: fn() = unsafe {
            core::mem::transmute(entry_point_ptr)
        };

        entry_point();
    }

    super::manager::exit_thread(-1);
}

extern "C" fn preempt(_regs: *mut crate::TrapFrame) {
    unsafe { crate::lapic_send_eoi() };
    yield_task();
}

#[unsafe(no_mangle)]
extern "C" fn TASK_init_scheduler() {
    unsafe { ISR_registerNewHandler(0x20, preempt) }
}