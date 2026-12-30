use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::{collections::BTreeMap, string::ToString, sync::Arc, vec::Vec};

use crate::{lock::{crit_sec::CriticalGuard, spinlock::SpinLockIrqSave}, mm::VirtAddr, smp::CpuInfo, task::{PID, Process, ProcessState, Reason, TID, Thread, ThreadState, scheduler}};

static NEXT_PID: AtomicUsize = AtomicUsize::new(0);
static NEXT_TID: AtomicUsize = AtomicUsize::new(0);

pub fn alloc_pid() -> PID {
    NEXT_PID.fetch_add(1, Ordering::Relaxed)
}

pub fn alloc_tid() -> TID {
    NEXT_TID.fetch_add(1, Ordering::Relaxed)
}

pub struct TaskManager {
    processes: SpinLockIrqSave<BTreeMap<PID, Arc<Process>>>,
    threads: SpinLockIrqSave<BTreeMap<TID, Arc<Thread>>>,
    reaper_thread_id: AtomicUsize,
    dead_threads: SpinLockIrqSave<Vec<Arc<Thread>>>,
}

impl TaskManager {
    const fn new() -> Self{
        Self { 
            processes: SpinLockIrqSave::new(BTreeMap::new()), 
            threads: SpinLockIrqSave::new(BTreeMap::new()),
            reaper_thread_id: AtomicUsize::new(0xDEADBEEF),
            dead_threads: SpinLockIrqSave::new(Vec::new())
        }
    }

    pub fn add_process(&self, process: Process, id: PID) -> Arc<Process> {
        
        let process_arc = Arc::new(process);
        
        self.processes.lock().insert(id, process_arc.clone());

        process_arc
    }

    pub fn add_thread(&self, thread: Thread, id: TID) -> Arc<Thread> {
        let thread_arc = Arc::new(thread);

        self.threads.lock().insert(id, thread_arc.clone());

        thread_arc
    }

    pub fn reap_thread(&self, thread: Arc<Thread>) {
        self.dead_threads.lock().push(thread);
        let thread_reaper = TASK_MANAGER.get_reaper_thread().expect("reaper thread not found");
        
        scheduler::wake_thread(thread_reaper);
    }

    fn remove_thread(&self, id: TID) -> Option<Arc<Thread>> {
        self.threads.lock().remove(&id)
    }

    fn remove_process(&self, id: PID) -> Option<Arc<Process>> {
        self.processes.lock().remove(&id)
    }

    pub fn get_process(&self, id: PID) -> Option<Arc<Process>> {
        self.processes.lock().get(&id).cloned()
    }

    fn get_thread(&self, id: TID) -> Option<Arc<Thread>> {
        self.threads.lock().get(&id).cloned()
    }

    fn get_reaper_thread(&self) -> Option<Arc<Thread>> {
        let id: TID = self.reaper_thread_id.load(Ordering::Relaxed);
        if id == 0xDEADBEEF {
            return None;
        }

        self.get_thread(id)
    }
}

pub static TASK_MANAGER: TaskManager = TaskManager::new();

fn reaper_thread() {
    loop {
        {
            let _dead_batch: Vec<Arc<Thread>> = TASK_MANAGER.dead_threads.lock().drain(..).collect();
        }   // die here

        let mut is_empty = false;
        {
            let dead_thread = TASK_MANAGER.dead_threads.lock();
            if dead_thread.is_empty() {
                CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().set_state(ThreadState::Sleeping));
                is_empty = true;
            }
        }

        if is_empty { scheduler::yield_task(); }
    }
}

pub enum WaitError {
    ProcessNotMySon,    // hee heee !
    ProcessIsChildless,
    ProcessStillRunning,
}

pub fn wait_anychildproc() -> Result<(PID, u32), WaitError> {
    let current = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let mut children = current.children.lock();

    if children.is_empty() {
        return Err(WaitError::ProcessIsChildless);
    }

    let Some(zombie_idx) = children
    .iter()
    .position(|proc| proc.test_and_set_state(ProcessState::Zombie, ProcessState::Dead) == ProcessState::Zombie) else {
        return Err(WaitError::ProcessStillRunning);
    };
    

    let zombie = children.remove(zombie_idx);
    drop(children);

    TASK_MANAGER.remove_process(zombie.pid).expect("corruption");
    Ok((zombie.pid, zombie.status.load(Ordering::Acquire)))
}

pub fn wait_process(id: PID) -> Result<(PID, u32), WaitError> {
    let current = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let mut children = current.children.lock();

    let child_idx = children.iter().position(|proc| proc.pid == id).ok_or(WaitError::ProcessNotMySon)?.clone();

    if children[child_idx].test_and_set_state(ProcessState::Zombie, ProcessState::Dead) != ProcessState::Zombie {
        return Err(WaitError::ProcessStillRunning);
    }

    let child = children.remove(child_idx);
    drop(children); // to re-enable interrupt

    TASK_MANAGER.remove_process(child.pid).expect("corruption");
    Ok((child.pid, child.status.load(Ordering::Acquire)))
}

pub fn exit_thread(code: i32) -> ! {

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().cloned().unwrap());

    {
        let zero_thread_left = {
            let mut this_process_threads = current_thread.process.threads.lock();
            this_process_threads.retain(|weak_thread| {
                weak_thread.upgrade().map_or(false, |this_thread| !Arc::ptr_eq(&this_thread, &current_thread))
            });

            this_process_threads.is_empty()
        };

        if zero_thread_left {
            if current_thread.process.pid <= 1 {
                panic!("attempted to kill init");
            }

            let this_process = current_thread.process.clone();
            let init = TASK_MANAGER.get_process(1).expect("no init found");

            let children = core::mem::take(&mut *this_process.children.lock());
            
            // init adoption
            for child in &children {
                child.ppid.store(1, Ordering::Relaxed);
            }

            init.children.lock().extend(children);

            // should put this in dedicated function
            this_process.close_resource();
            this_process.addr_space.write().clean();

            let (code, signum, core) = if let Some(reason) = &this_process.signals.lock().group_exit {
                match reason {
                    Reason::EXIT(code) => (*code as u32, 0, 0),
                    Reason::SIGNAL(signum, core) => {
                        let c = if *core { 1 } else { 0 };
                        (0, *signum, c)
                    },
                    _ => unreachable!("we are the last thread killed any other way ??")
                }
            } else {
                (code as u32, 0, 0)
            };

            // crate::info!("process count: {}, id: {}", Arc::strong_count(&current_thread.process), current_thread.process.pid);

            let status = ((code & 0xff) << 8) | signum as u32 & 0x7f | core << 7;
            this_process.status.store(status, Ordering::Relaxed);
            this_process.set_state(ProcessState::Zombie);
        }

        TASK_MANAGER.remove_thread(current_thread.tid);
    }

    CriticalGuard::with(move || {
        current_thread.set_state(ThreadState::Dead);
        drop(current_thread);
    });

    scheduler::yield_task();

    unreachable!("shouldnt get here !!");
}

pub fn request_group_exit(proc: &Arc<Process>, reason: Reason) -> Result<(), ()> {
    {
        let mut sig = proc.signals.lock();
        match sig.group_exit {
            None => sig.group_exit = Some(reason),

            Some(Reason::SIBLINGS) if reason != Reason::SIBLINGS => {
                sig.group_exit = Some(reason);
            }

            _ => return Err(()),
        }
    };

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

    return Ok(());
}

pub fn kill_remaining_threads() -> Result<(), ()> {
    let current_proc = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    request_group_exit(&current_proc, Reason::SIBLINGS)?;

    loop {
        if current_proc.threads.lock().len() <= 1 { break; }
        scheduler::yield_task();
    }

    let mut sig = current_proc.signals.lock();
    if Some(Reason::SIBLINGS) != sig.group_exit {
        return Err(());
    }

    sig.group_exit.take();
    Ok(())
}

pub fn exit_process(code: i32) -> ! {
    {
        let current_proc = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
        let _ = request_group_exit(&current_proc, Reason::EXIT(code as u8));   // because either way we're gonna die
    }

    exit_thread(code);
}

pub fn spawn_kernel_thread(entry_point: VirtAddr, process: Arc<Process>) {
    let thread_arc = {
        let tid = alloc_tid();
        let thread = Thread::new(
            entry_point,
            None,
            process.clone(),tid
        ).unwrap();

        TASK_MANAGER.add_thread(thread, tid)
    };
    process.add_thread(Arc::downgrade(&thread_arc));

    match scheduler::schedule_thread(thread_arc) {
        Ok(_) => (),
        Err(_) => panic!("failed to schedule a new thread"),
    };
}

pub fn spawn_user_thread(frame: crate::TrapFrame, process: Arc<Process>) {
    let thread_arc = {
        let tid = alloc_tid();
        let thread = Thread::new(
            VirtAddr(0),
            Some(frame),
            process.clone(),tid
        ).unwrap();

        TASK_MANAGER.add_thread(thread, tid)
    };

    process.add_thread(Arc::downgrade(&thread_arc));

    match scheduler::schedule_thread(thread_arc) {
        Ok(_) => (),
        Err(_) => panic!("failed to schedule a new thread"),
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn TASK_init_idle_thread() {
    let cpu = CpuInfo::get_current();

    let idle_process = TASK_MANAGER.get_process(0).expect("idle process not found!");
    let idle_thread_arc = {
        let tid = alloc_tid();
        let stack_bottom = unsafe {
            cpu.kernel_stack_top.0 - (super::KERNEL_STACK_PAGES as u64 * 0x1000)
        };
        let idle_thread = Thread::create_idle(VirtAddr(stack_bottom), idle_process.clone(), tid);

        TASK_MANAGER.add_thread(idle_thread, tid)    // do we really need to put the idle thread in the task manager? idk!
    };

    idle_process.add_thread(Arc::downgrade(&idle_thread_arc));

    cpu.idle_thread = Some(idle_thread_arc.clone());
    cpu.current_thread = Some(idle_thread_arc);
}

#[unsafe(no_mangle)]
pub extern "C" fn TASK_create_idle_process() {    // this function will be called once at the start thus the pid will be 0
    let pid = alloc_pid();
    let idle_proc = TASK_MANAGER.add_process(Process::new_idle(pid), pid);

    let tid = alloc_tid();
    let thread_reaper = Thread::new(
        VirtAddr(reaper_thread as *const u8 as u64), 
        None, idle_proc, 
        tid
    ).unwrap();
    thread_reaper.set_state(ThreadState::Waiting);
    
    TASK_MANAGER.add_thread(thread_reaper, tid);
    TASK_MANAGER.reaper_thread_id.store(tid, Ordering::Relaxed);
}

fn init_launcher() {
    let path = "/bin/init".to_string();
    let argv = ["/bin/init".to_string(), "initial process with pid 1".to_string()].to_vec();
    let envp = ["OSNAME=unnamed".to_string()].to_vec();
    crate::syscall::proc::sys_execve(path, argv, envp).expect("failed to load init process");

    unreachable!("shouldnt get here");
}

#[unsafe(no_mangle)]
pub extern "C" fn TASK_create_init_process() {

    let pid = alloc_pid();
    if pid != 1 {
        panic!("another process already booked init's pid");
    }

    let root_dir = crate::vfs::resolve("/", None).expect("VFS not initialized");
    let init_proc = Process::new(pid, 0, root_dir).expect("failed to create init");
    let init_proc = TASK_MANAGER.add_process(init_proc, pid);

    spawn_kernel_thread(VirtAddr(init_launcher as *const u64 as u64), init_proc);
}