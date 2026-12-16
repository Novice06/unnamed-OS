pub mod scheduler;
pub mod signal;

use core::{cell::UnsafeCell, sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::{self, AcqRel, Acquire, Relaxed, Release}}};

use alloc::{collections::BTreeMap, string::ToString, sync::{Arc, Weak}, vec::Vec};

use crate::{CpuInfo, lock::{crit_sec::CriticalGuard, mutex::Mutex, spinlock::SpinLockIrqSave}, mm::{MEM_get_kernel_addresspace, PhyAddr, VirtAddr, get_hhdm, physical::PHYSICAL_MEMORY_ALLOCATOR, virtual_area::AddressSpace}, task::{ThreadState::SLEEPING, scheduler::{thread_start, wake_thread}}, vfs::Vnode};

unsafe extern "C" {
    fn context_switch(cr3: u64, old_rsp_ptr: *mut u64, new_rsp: u64);
    fn switch_to_usermode(frame: *const crate::TrapFrame);

    static KERNEL_STACK_PAGES: u32;
}

type PID = usize;
type TID = usize;

#[derive(Debug)]
pub enum TaskError {
    OutOfMemory,
}

pub struct OpenFile {
    pub node: Arc<dyn Vnode>,
    pub access_mode: u32,
    pub flags: u32,
    pub offset: Mutex<u64>,
}

impl OpenFile {
    pub fn new(node: Arc<dyn Vnode>, access_mode: u32, flags: u32) -> Self {
        Self { node, access_mode, flags, offset: Mutex::new(0) }
    }
}

#[derive(Clone)]
pub struct FileDescriptor {
    pub file: Arc<OpenFile>,
    pub is_cloexec: bool,
}

#[derive(PartialEq)]
enum Reason {
    SIGNAL(usize, bool),
    EXIT(u8),
    SIBLINGS,
}

struct Signal {
    // action:
    shared_pending: u64,
    group_exit: Option<Reason>,
    stopped: bool,
}

impl Signal {
    const fn new() -> Self {
        Self { shared_pending: 0, group_exit: None, stopped: false }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum ProcessState {
    ALIVE,
    ZOMBIE,
    DEAD,
}

impl ProcessState {
    fn from_u8(state: u8) -> Self {
        const ALIVE: u8 = ProcessState::ALIVE as u8;
        const ZOMBIE: u8 = ProcessState::ZOMBIE as u8;
        const DEAD: u8 = ProcessState::DEAD as u8;
        match state {
            ALIVE     => ProcessState::ALIVE,
            ZOMBIE       => ProcessState::ZOMBIE,
            DEAD        => ProcessState::DEAD,
            _ => unreachable!("unknown process state")
        }
    }
}

pub struct Process {
    pub pid: PID,
    pub ppid: AtomicUsize,
    state: AtomicU8,
    signals: SpinLockIrqSave<Signal>,
    pub addr_space: Mutex<AddressSpace>,
    cr3: PhyAddr,
    children: SpinLockIrqSave<Vec<Arc<Process>>>,
    threads: SpinLockIrqSave<Vec<Weak<Thread>>>,
    status: AtomicU32,
    pub resources: Mutex<[Option<FileDescriptor>; Self::MAX_RESOURCES]>,
    pub current_dir: Arc<dyn Vnode>,
    // when adding new members dont forget to check if it cant be inherited by the children in the give_birth method
}

impl Process {
    pub const MAX_RESOURCES: usize = 128;
    
    fn new_idle(id: PID) -> Self {
        let kernel_cr3 = MEM_get_kernel_addresspace();
        let pml4 = MEM_get_kernel_addresspace() + get_hhdm();

        Self {
            pid: id,
            ppid: AtomicUsize::new(0),
            state: AtomicU8::new(ProcessState::ALIVE as u8),
            signals: SpinLockIrqSave::new(Signal::new()),
            addr_space: Mutex::new(AddressSpace::new(VirtAddr(pml4))),
            cr3: PhyAddr(kernel_cr3),
            children: SpinLockIrqSave::new(Vec::new()),
            threads: SpinLockIrqSave::new(Vec::new()),
            status: AtomicU32::new(0),
            resources: Mutex::new(core::array::from_fn(|_| None)),
            current_dir: crate::vfs::ROOT_FILESYSTEM.lock().as_ref().expect("VFS not initialized").root(),
        }
    }

    fn new (id: PID, pid: PID, current_dir: Arc<dyn Vnode>) -> Result<Self, TaskError>{
        let new_cr3 = PHYSICAL_MEMORY_ALLOCATOR
        .lock()
        .alloc_page()
        .ok_or(TaskError::OutOfMemory)?;

        unsafe {
            let PhyAddr(addr_space) = new_cr3;
            let addr_space = addr_space + get_hhdm();
            let kernel_addr_space = MEM_get_kernel_addresspace() + get_hhdm();

            core::slice::from_raw_parts_mut(addr_space as *mut u8, 0x1000).fill(0);
            // higher half
            core::ptr::copy_nonoverlapping((kernel_addr_space + 256 * 8) as *mut u8, (addr_space + 256 * 8) as *mut u8, 256 * 8);
        }

        Ok(Self { 
            pid: id,
            ppid: AtomicUsize::new(pid),
            state: AtomicU8::new(ProcessState::ALIVE as u8),
            signals: SpinLockIrqSave::new(Signal::new()),
            addr_space: Mutex::new(AddressSpace::new(VirtAddr(new_cr3.0 + get_hhdm()))),
            cr3: new_cr3,
            children: SpinLockIrqSave::new(Vec::new()),
            threads: SpinLockIrqSave::new(Vec::new()),
            status: AtomicU32::new(0),
            resources: Mutex::new(core::array::from_fn(|_| None)),
            current_dir
        })
    }

    pub fn give_birth(&self, child_id: PID) -> Result<Self, TaskError> {

        let new_cr3 = PHYSICAL_MEMORY_ALLOCATOR
        .lock()
        .alloc_page()
        .ok_or(TaskError::OutOfMemory)?;

        unsafe {
            let PhyAddr(addr_space) = new_cr3;
            let addr_space = addr_space + get_hhdm();
            let kernel_addr_space = MEM_get_kernel_addresspace() + get_hhdm();

            core::slice::from_raw_parts_mut(addr_space as *mut u8, 0x1000).fill(0);
            // higher half
            core::ptr::copy_nonoverlapping((kernel_addr_space + 256 * 8) as *mut u8, (addr_space + 256 * 8) as *mut u8, 256 * 8);
        }

        let child = Self { 
            pid: child_id,
            ppid: AtomicUsize::new(self.pid),
            state: AtomicU8::new(ProcessState::ALIVE as u8),
            signals: SpinLockIrqSave::new(Signal::new()),
            addr_space: Mutex::new(AddressSpace::new(VirtAddr(new_cr3.0 + get_hhdm()))),
            cr3: new_cr3,
            children: SpinLockIrqSave::new(Vec::new()),
            threads: SpinLockIrqSave::new(Vec::new()),
            status: AtomicU32::new(0),
            resources: Mutex::new(core::array::from_fn(|_| None)),
            current_dir: self.current_dir.clone()
        };

        // stuff inherited for the parent
        AddressSpace::clone(&*self.addr_space.lock(), &mut *child.addr_space.lock());


        for (idx, resource) in self.resources.lock().iter().enumerate() {
            if let Some(res) = resource {
                child.resources.lock()[idx] = Some(res.clone());
            }
        }

        Ok(child)
    }

    pub fn get_state(&self) -> ProcessState {
        ProcessState::from_u8(self.state.load(Acquire))
    }

    pub fn set_state(&self, state: ProcessState) {
        self.state.store(state as u8, Release);
    }

    fn test_and_set_state(&self, current: ProcessState, new: ProcessState) -> ProcessState {
        let state = match self.state.compare_exchange(current as u8, new as u8, AcqRel, Acquire) {
            Ok(success) => success,
            Err(failed) => failed 
        };

        ProcessState::from_u8(state)
    }

    pub fn add_thread(&self, thread: Weak<Thread>) {
        self.threads.lock().push(thread);
    }

    pub fn add_child(&self, process: Arc<Process>) {
        self.children.lock().push(process);
    }

    pub fn alloc_resource(&self, res: FileDescriptor) -> Option<usize> {
        let mut resources = self.resources.lock();
        let index = resources.iter().position(|r| r.is_none())?;

        resources[index] = Some(res);
        Some(index)
    }

    fn close_resource(&self) {
        let mut resources = self.resources.lock();
        for resource in resources.iter_mut() {
            resource.take();
        }
    }

    pub fn close_cloexec_res(&self) {
        let mut resources = self.resources.lock();
        for resource in resources.iter_mut() {
            if resource.as_ref().is_some_and(|res| res.is_cloexec) {
                resource.take();
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.addr_space.try_lock().expect("impossible !!").clean();
        PHYSICAL_MEMORY_ALLOCATOR.lock().free_page(self.cr3);
        // crate::info!("process id: {} is dying !!", self.pid);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TaskContext {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbx: u64,
    rbp: u64,
    rip: u64,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum ThreadState {
    NEW,
    RUNNING,
    READY,
    SLEEPING,
    WAITING,
    SleepingInterruptible,
    WaitingInterruptible,
    DEAD,
}

impl ThreadState {
    fn from_u8(state: u8) -> Self {
        const NEW: u8 = ThreadState::NEW as u8;
        const RUNNING: u8 = ThreadState::RUNNING as u8;
        const READY: u8 = ThreadState::READY as u8;
        const SLEEPING: u8 = ThreadState::SLEEPING as u8;
        const WAITING: u8 = ThreadState::WAITING as u8;
        const DEAD: u8 = ThreadState::DEAD as u8;
        const SLEEPING_INTERRUPTIBLE: u8 = ThreadState::SleepingInterruptible as u8;
        const WAITING_INTERRUPTIBLE: u8 = ThreadState::WaitingInterruptible as u8;
        match state {
            NEW         => ThreadState::NEW,
            RUNNING     => ThreadState::RUNNING,
            READY       => ThreadState::READY,
            DEAD        => ThreadState::DEAD,
            SLEEPING    => ThreadState::SLEEPING,
            WAITING     => ThreadState::WAITING,
            SLEEPING_INTERRUPTIBLE => ThreadState::SleepingInterruptible,
            WAITING_INTERRUPTIBLE => ThreadState::WaitingInterruptible,
            _ => unreachable!("unknown thread state")
        }
    }
}

#[repr(C, align(16))]
pub struct SSEState {
    pub data: [u8; 512],
}

impl SSEState {
    pub const fn new() -> Self {
        let mut data = [0u8; 512];

        // x87 Control Word
        data[0] = 0x7F;
        data[1] = 0x03;

        // MXCSR
        data[24] = 0x80;
        data[25] = 0x1F;

        Self { data }
    }
}


pub struct Thread {
    pub tid: TID,
    state: AtomicU8,
    pub process: Arc<Process>,
    rsp: UnsafeCell<u64>,
    user_frame: Option<crate::TrapFrame>,
    kernel_stack: VirtAddr,
    fs_base: AtomicU64,
    sse_state: SSEState,
    entry_point: VirtAddr,
    pending_signals: AtomicU64,
    pub blocked_signals: AtomicU64
    // dont forget when adding new entries to check the derive_in method
}

impl Thread {

    const KERNEL_STACK_PAGES: usize = 32;

    pub fn create_idle(stack: VirtAddr, idle_proc: Arc<Process>, id: TID) -> Self {

        Self { 
            tid: id, 
            state: AtomicU8::new(ThreadState::RUNNING as u8), 
            process: idle_proc, 
            rsp: UnsafeCell::new(0), 
            user_frame: None, 
            kernel_stack: stack, 
            fs_base: AtomicU64::new(0),
            sse_state: SSEState::new(),
            entry_point: VirtAddr(0),
            pending_signals: AtomicU64::new(0),
            blocked_signals: AtomicU64::new(0),
        }
    }

    pub fn new(entry_point: VirtAddr, user_frame: Option<crate::TrapFrame>, process: Arc<Process>, id: TID) -> Result<Self, TaskError> {

        let kernel_stack = crate::mm::paging::vmalloc::VMALLOC.alloc_blocks(Self::KERNEL_STACK_PAGES).ok_or(TaskError::OutOfMemory)?;

        let stack_context_ptr = {
            let kernel_stack_top = kernel_stack.0 + crate::mm::get_pagesize();
            (kernel_stack_top - core::mem::size_of::<TaskContext>() as u64) as *mut TaskContext
        };
        let stack_context = unsafe { &mut *stack_context_ptr };
        
        *stack_context = TaskContext::default();
        stack_context.rip = thread_start as *const u8 as u64;

        Ok(Self { 
            tid: id,
            state: AtomicU8::new(ThreadState::NEW as u8), 
            process, 
            rsp: UnsafeCell::new(stack_context_ptr as u64),
            user_frame,
            kernel_stack, 
            fs_base: AtomicU64::new(0),
            sse_state: SSEState::new(),
            entry_point,
            pending_signals: AtomicU64::new(0),
            blocked_signals: AtomicU64::new(0),
        })
    }

    pub fn derive_in(&self, new_process: Arc<Process>, entry_point: VirtAddr, user_frame: Option<crate::TrapFrame>, id: TID) -> Result<Self, TaskError> {
        let mut new = Self::new(entry_point, user_frame, new_process, id)?;

        new.set_fs(self.get_fs());
        new.sse_state.data.copy_from_slice(&self.sse_state.data[..]);
        new.blocked_signals.store(self.blocked_signals.load(Ordering::Acquire), Ordering::Release);

        Ok(new)
    }

    pub fn get_state(&self) -> ThreadState {
        ThreadState::from_u8(self.state.load(Acquire))
    }

    pub fn set_state(&self, state: ThreadState) {
        self.state.store(state as u8, Release);
    }

    fn test_and_set_state(&self, current: ThreadState, new: ThreadState) -> ThreadState {
        let state = match self.state.compare_exchange(current as u8, new as u8, AcqRel, Acquire) {
            Ok(success) => success,
            Err(failed) => failed 
        };

        ThreadState::from_u8(state)
    }

    pub fn get_fs(&self) -> u64 {
        self.fs_base.load(Ordering::Relaxed)
    }

    pub fn set_fs(&self, base: u64) {
        self.fs_base.store(base, Ordering::Relaxed);
    }

    fn save_sse(&self) {
        let sse_state = self.sse_state.data.as_ref().as_ptr();

        unsafe {
            core::arch::asm!(
                "fxsave [{}]",
                in(reg) sse_state,
                options(nostack, preserves_flags),
            );
        }
    }

    fn restore_sse(&self) {
        let sse_state = self.sse_state.data.as_ref().as_ptr();

        unsafe {
            core::arch::asm!(
                "fxrstor [{}]",
                in(reg) sse_state,
                options(nostack, preserves_flags),
            );
        }
    }
}

impl Drop for Thread {
    fn drop(&mut self) {
        crate::mm::paging::vmalloc::VMALLOC.free_blocks(self.kernel_stack, Self::KERNEL_STACK_PAGES);
        // crate::info!("thread id: {} is dying !!", self.tid);
    }
}

static NEXT_PID: AtomicUsize = AtomicUsize::new(0);
static NEXT_TID: AtomicUsize = AtomicUsize::new(0);

pub fn alloc_pid() -> PID {
    NEXT_PID.fetch_add(1, Relaxed)
}

pub fn alloc_tid() -> TID {
    NEXT_TID.fetch_add(1, Relaxed)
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

    fn reap_thread(&self, thread: Arc<Thread>) {
        self.dead_threads.lock().push(thread);
        let thread_reaper = TASK_MANAGER.get_reaper_thread().expect("reaper thread not found");
        
        wake_thread(thread_reaper);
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
        let id: TID = self.reaper_thread_id.load(Relaxed);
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
                CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().set_state(SLEEPING));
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
    .position(|proc| proc.test_and_set_state(ProcessState::ZOMBIE, ProcessState::DEAD) == ProcessState::ZOMBIE) else {
        return Err(WaitError::ProcessStillRunning);
    };
    

    let zombie = children.remove(zombie_idx);
    drop(children);

    TASK_MANAGER.remove_process(zombie.pid).expect("corruption");
    Ok((zombie.pid, zombie.status.load(Acquire)))
}

pub fn wait_process(id: PID) -> Result<(PID, u32), WaitError> {
    let current = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let mut children = current.children.lock();

    let child_idx = children.iter().position(|proc| proc.pid == id).ok_or(WaitError::ProcessNotMySon)?.clone();

    if children[child_idx].test_and_set_state(ProcessState::ZOMBIE, ProcessState::DEAD) != ProcessState::ZOMBIE {
        return Err(WaitError::ProcessStillRunning);
    }

    let child = children.remove(child_idx);
    drop(children); // to re-enable interrupt

    TASK_MANAGER.remove_process(child.pid).expect("corruption");
    Ok((child.pid, child.status.load(Acquire)))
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
                child.ppid.store(1, Relaxed);
            }

            init.children.lock().extend(children);

            // should put this in dedicated function
            this_process.close_resource();
            this_process.addr_space.lock().clean();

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
            this_process.set_state(ProcessState::ZOMBIE);
        }

        TASK_MANAGER.remove_thread(current_thread.tid);
    }

    CriticalGuard::with(move || {
        current_thread.set_state(ThreadState::DEAD);
        drop(current_thread);
    });

    scheduler::yield_task();

    unreachable!("shouldnt get here !!");
}

fn request_group_exit(proc: &Arc<Process>, reason: Reason) -> Result<(), ()> {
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
            cpu.kernel_stack_top.0 - (KERNEL_STACK_PAGES as u64 * 0x1000)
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
    thread_reaper.set_state(ThreadState::WAITING);
    
    TASK_MANAGER.add_thread(thread_reaper, tid);
    TASK_MANAGER.reaper_thread_id.store(tid, Relaxed);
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

#[unsafe(no_mangle)]
pub extern "C" fn TASK_before_usermode(frame: *mut crate::TrapFrame) {
    unsafe { crate::enable_interrupts(); }

    #[derive(Debug, PartialEq)]
    enum PendingAction {
        None,
        Exit,
        Stop,
        Signal(usize),
    }

    loop {
        let action = {
            let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());
            let mut sig = current_thread.process.signals.lock();

            if sig.group_exit.is_some() {
                PendingAction::Exit
            } else if sig.stopped {
                current_thread.set_state(ThreadState::SleepingInterruptible);
                PendingAction::Stop
            } else {
                let blocked = current_thread.blocked_signals.load(Ordering::Acquire);
                let thread_pending = current_thread.pending_signals.load(Ordering::Acquire) & !blocked;
                let shared_pending = sig.shared_pending & !blocked;

                if thread_pending != 0 {
                    let signum = (63 - thread_pending.leading_zeros()) as usize;
                    current_thread.pending_signals.fetch_and(!(1 << signum), Ordering::AcqRel);
                    PendingAction::Signal(signum)
                } else if shared_pending != 0 {
                    let signum = (63 - shared_pending.leading_zeros()) as usize;
                    sig.shared_pending &= !(1 << signum);
                    PendingAction::Signal(signum)
                } else {
                    PendingAction::None
                }
            }
        };

        match action {
            PendingAction::None => break,
            PendingAction::Exit => exit_thread(0),
            PendingAction::Stop => scheduler::yield_task(),
            PendingAction::Signal(signum) => {
                let frame = unsafe { &*frame };
                signal::handle_signal(frame, signum);
            }
        }
    }

    unsafe { crate::disable_interrupts(); }
}