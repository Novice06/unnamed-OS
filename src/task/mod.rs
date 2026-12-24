pub mod scheduler;
pub mod signal;
pub mod manager;

use core::{cell::UnsafeCell, sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering::{self, AcqRel, Acquire, Release}}};

use alloc::{sync::{Arc, Weak}, vec::Vec};

use crate::{CpuInfo, lock::{crit_sec::CriticalGuard, mutex::Mutex, spinlock::SpinLockIrqSave}, mm::{MEM_get_kernel_addresspace, PhyAddr, VirtAddr, get_hhdm, physical::PHYSICAL_MEMORY_ALLOCATOR, virtual_area::AddressSpace}, task::{ scheduler::{thread_start}}, vfs::Vnode};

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
pub enum Reason {
    SIGNAL(usize, bool),
    EXIT(u8),
    SIBLINGS,
}

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

pub const SIGFLAG_NOCLDSTOP: u64   = 1 << 0;
pub const SIGFLAG_NOCLDWAIT: u64   = 1 << 1;
pub const SIGFLAG_NODEFER: u64     = 1 << 2;
pub const SIGFLAG_RESETHAND: u64   = 1 << 3;
pub const SIGFLAG_ONSTACK: u64     = 1 << 4;
pub const SIGFLAG_FORCEDFL: u64    = 1 << 5;    // force default action no matter what
pub const SIGFLAG_RESTART: u64     = 1 << 6;   // if the task is waiting in an uninterruptible state dont interrupt it
pub const SIGFLAG_SIGINFO: u64     = 1 << 7;    // non relevant flag for the kernel because we always give the user all the infos
pub const SIGFLAG_RESTORER: u64         = 1 << 8;    // same as the above 

#[derive(Clone, Copy)]
pub struct SigHandler { 
    pub handler: u64, 
    pub flags: u64, 
    pub mask: u64, 
    pub restorer: u64,
}

pub struct Signal {
    pub actions: [Option<SigHandler>; 64],
    shared_pending: u64,
    group_exit: Option<Reason>,
    stopped: bool,
}

impl Signal {
    fn new() -> Self {
        Self {
            actions: core::array::from_fn(|_| None),
            shared_pending: 0, 
            group_exit: None, 
            stopped: false 
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum ProcessState {
    Alive,
    Zombie,
    Dead,
}

impl ProcessState {
    fn from_u8(state: u8) -> Self {
        const ALIVE: u8 = ProcessState::Alive as u8;
        const ZOMBIE: u8 = ProcessState::Zombie as u8;
        const DEAD: u8 = ProcessState::Dead as u8;
        match state {
            ALIVE     => ProcessState::Alive,
            ZOMBIE       => ProcessState::Zombie,
            DEAD        => ProcessState::Dead,
            _ => unreachable!("unknown process state")
        }
    }
}

pub struct Process {
    pub pid: PID,
    pub ppid: AtomicUsize,
    state: AtomicU8,
    pub signals: SpinLockIrqSave<Signal>,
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
            state: AtomicU8::new(ProcessState::Alive as u8),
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
            state: AtomicU8::new(ProcessState::Alive as u8),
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
            state: AtomicU8::new(ProcessState::Alive as u8),
            signals: SpinLockIrqSave::new(Signal::new()),
            addr_space: Mutex::new(AddressSpace::new(VirtAddr(new_cr3.0 + get_hhdm()))),
            cr3: new_cr3,
            children: SpinLockIrqSave::new(Vec::new()),
            threads: SpinLockIrqSave::new(Vec::new()),
            status: AtomicU32::new(0),
            resources: Mutex::new(core::array::from_fn(|_| None)),
            current_dir: self.current_dir.clone()
        };

        // stuff inherited from the parent
        AddressSpace::clone(&*self.addr_space.lock(), &mut *child.addr_space.lock());
        child.signals.lock().actions = self.signals.lock().actions;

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

    pub fn reset_sighand_on_exec(&self) {
        for action in self.signals.lock().actions.iter_mut() {
            if let Some(handler) = action 
                && handler.handler == SIG_IGN
            {
                continue;
            }

            action.take();
        }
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
    New,
    Running,
    Ready,
    Sleeping,
    Waiting,
    SleepingInterruptible,
    WaitingInterruptible,
    Dead,
}

impl ThreadState {
    fn from_u8(state: u8) -> Self {
        const NEW: u8 = ThreadState::New as u8;
        const RUNNING: u8 = ThreadState::Running as u8;
        const READY: u8 = ThreadState::Ready as u8;
        const SLEEPING: u8 = ThreadState::Sleeping as u8;
        const WAITING: u8 = ThreadState::Waiting as u8;
        const DEAD: u8 = ThreadState::Dead as u8;
        const SLEEPING_INTERRUPTIBLE: u8 = ThreadState::SleepingInterruptible as u8;
        const WAITING_INTERRUPTIBLE: u8 = ThreadState::WaitingInterruptible as u8;
        match state {
            NEW         => ThreadState::New,
            RUNNING     => ThreadState::Running,
            READY       => ThreadState::Ready,
            DEAD        => ThreadState::Dead,
            SLEEPING    => ThreadState::Sleeping,
            WAITING     => ThreadState::Waiting,
            SLEEPING_INTERRUPTIBLE => ThreadState::SleepingInterruptible,
            WAITING_INTERRUPTIBLE => ThreadState::WaitingInterruptible,
            _ => unreachable!("unknown thread state")
        }
    }
}

pub const SIGSTACK_ONSTACK: u64 = 1 << 0;
pub const SIGSTACK_DISABLE: u64 = 1 << 1;

#[derive(Clone, Copy)]
pub struct SigStack {
    pub stack: VirtAddr,
    pub flags: u64,
    pub size: u64,
    pub sig_depth: usize,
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
    pub pending_signals: AtomicU64,
    pub blocked_signals: AtomicU64,
    pub alt_sigstack: SpinLockIrqSave<Option<SigStack>>,
    // dont forget when adding new entries to check the forked, execed method
}

impl Thread {

    const KERNEL_STACK_PAGES: usize = 32;

    pub fn create_idle(stack: VirtAddr, idle_proc: Arc<Process>, id: TID) -> Self {

        Self { 
            tid: id, 
            state: AtomicU8::new(ThreadState::Running as u8), 
            process: idle_proc, 
            rsp: UnsafeCell::new(0), 
            user_frame: None, 
            kernel_stack: stack, 
            fs_base: AtomicU64::new(0),
            sse_state: SSEState::new(),
            entry_point: VirtAddr(0),
            pending_signals: AtomicU64::new(0),
            blocked_signals: AtomicU64::new(0),
            alt_sigstack: SpinLockIrqSave::new(None),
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
            state: AtomicU8::new(ThreadState::New as u8), 
            process, 
            rsp: UnsafeCell::new(stack_context_ptr as u64),
            user_frame,
            kernel_stack, 
            fs_base: AtomicU64::new(0),
            sse_state: SSEState::new(),
            entry_point,
            pending_signals: AtomicU64::new(0),
            blocked_signals: AtomicU64::new(0),
            alt_sigstack: SpinLockIrqSave::new(None),
        })
    }

    pub fn forked(&self, new_process: Arc<Process>, entry_point: VirtAddr, user_frame: Option<crate::TrapFrame>, id: TID) -> Result<Self, TaskError> {
        let mut new = Self::new(entry_point, user_frame, new_process, id)?;

        new.set_fs(self.get_fs());
        new.sse_state.data.copy_from_slice(&self.sse_state.data[..]);
        new.blocked_signals.store(self.blocked_signals.load(Ordering::Acquire), Ordering::Release);
        *new.alt_sigstack.lock() = *self.alt_sigstack.lock();

        Ok(new)
    }

    pub fn execed(&self, new_process: Arc<Process>, entry_point: VirtAddr, user_frame: Option<crate::TrapFrame>, id: TID) -> Result<Self, TaskError> {
        let mut new = Self::new(entry_point, user_frame, new_process, id)?;

        new.set_fs(self.get_fs());
        new.sse_state.data.copy_from_slice(&self.sse_state.data[..]);
        new.blocked_signals.store(self.blocked_signals.load(Ordering::Acquire), Ordering::Release);
        new.pending_signals.store(self.pending_signals.load(Ordering::Acquire), Ordering::Release);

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

#[unsafe(no_mangle)]
pub extern "C" fn TASK_before_usermode(frame: *mut crate::TrapFrame, from_syscall: bool) {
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
            PendingAction::Exit => manager::exit_thread(0),
            PendingAction::Stop => scheduler::yield_task(),
            PendingAction::Signal(signum) => {
                let frame = unsafe { &mut *frame };
                signal::handle_signal(frame, signum, from_syscall);
            }
        }
    }

    unsafe { crate::disable_interrupts(); }
}