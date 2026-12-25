pub mod fs;
pub mod proc;
pub mod memory;

use core::sync::atomic::Ordering;

use alloc::{string::String, vec::Vec};

use crate::{TrapFrame, lock::crit_sec::CriticalGuard, mm::{ VirtAddr, paging, virtual_area}, smp::CpuInfo, syscall::{fs::{sys_close, sys_openat, sys_pipe, sys_read, sys_write, sys_writev}, memory::sys_mmap, proc::{sys_arch_prctl, sys_execve, sys_fork, sys_set_tid_address, sys_wait4}}, task::{self, SigStack, TaskError}, vfs::VfsError};

#[repr(i32)]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Errno {
    EPERM = 1,           // Operation not permitted
    ENOENT = 2,          // No such file or directory
    ESRCH = 3,           // No such process
    EINTR = 4,           // Interrupted system call
    EIO = 5,             // I/O error
    ENXIO = 6,           // No such device or address
    E2BIG = 7,           // Argument list too long
    ENOEXEC = 8,         // Exec format error
    EBADF = 9,           // Bad file descriptor
    ECHILD = 10,         // No child processes
    EAGAIN = 11,         // Try again (also EWOULDBLOCK)
    ENOMEM = 12,         // Out of memory
    EACCES = 13,         // Permission denied
    EFAULT = 14,         // Bad address
    ENOTBLK = 15,        // Block device required
    EBUSY = 16,          // Device or resource busy
    EEXIST = 17,         // File exists
    EXDEV = 18,          // Cross-device link
    ENODEV = 19,         // No such device
    ENOTDIR = 20,        // Not a directory
    EISDIR = 21,         // Is a directory
    EINVAL = 22,         // Invalid argument
    ENFILE = 23,         // File table overflow (system wide)
    EMFILE = 24,         // Too many open files (per process)
    ENOTTY = 25,         // Not a typewriter
    ETXTBSY = 26,        // Text file busy
    EFBIG = 27,          // File too large
    ENOSPC = 28,         // No space left on device
    ESPIPE = 29,         // Illegal seek
    EROFS = 30,          // Read-only file system
    EMLINK = 31,         // Too many links
    EPIPE = 32,          // Broken pipe
    EDOM = 33,           // Math argument out of domain
    ERANGE = 34,         // Result too large
    EDEADLK = 35,        // Resource deadlock would occur
    ENAMETOOLONG = 36,   // File name too long
    ENOLCK = 37,         // No record locks available
    ENOSYS = 38,         // Function not implemented
    ENOTEMPTY = 39,      // Directory not empty
    ELOOP = 40,          // Too many symbolic links encountered
    ENODATA = 61,        // No data available
    ETIME = 62,          // Timer expired
    EOVERFLOW = 75,      // Value too large for defined data type
    EILSEQ = 84,         // Illegal byte sequence
    ENOTSOCK = 88,       // Socket operation on non-socket
    EMSGSIZE = 90,       // Message too long
    EPROTONOSUPPORT = 93, // Protocol not supported
    EOPNOTSUPP = 95,    // Operation not supported (also ENOTSUP)
    EAFNOSUPPORT = 97,   // Address family not supported
    EADDRINUSE = 98,     // Address already in use
    EADDRNOTAVAIL = 99,  // Cannot assign requested address
    ENETUNREACH = 101,   // Network is unreachable
    ECONNABORTED = 103,  // Software caused connection abort
    ECONNRESET = 104,    // Connection reset by peer
    ENOBUFS = 105,       // No buffer space available
    EISCONN = 106,       // Transport endpoint is already connected
    ENOTCONN = 107,      // Transport endpoint is not connected
    ETIMEDOUT = 110,     // Connection timed out
    ECONNREFUSED = 111,  // Connection refused
    EHOSTUNREACH = 113,  // No route to host
    EALREADY = 114,      // Operation already in progress
    EINPROGRESS = 115,   // Operation now in progress
    ESTALE = 116,        // Stale file handle
    EDQUOT = 122,        // Quota exceeded
    ECANCELED = 125,     // Operation Canceled
}

impl Errno {
    // aliases: two names, one value (an enum cannot hold duplicate discriminants)
    pub const EWOULDBLOCK: Errno = Errno::EAGAIN;
    pub const EDEADLOCK: Errno = Errno::EDEADLK;
    pub const ENOTSUP: Errno = Errno::EOPNOTSUPP;

    /// the value a failing syscall puts in rax: -errno
    pub const fn to_ret(self) -> i64 {
        -(self as i32 as i64)
    }
}

// exhaustive on purpose: adding a VfsError variant is a compile error here,
// so a new error can never silently become EINVAL
impl From<VfsError> for Errno {
    fn from(e: VfsError) -> Self {
        match e {
            VfsError::NoRoot | VfsError::NotFound => Errno::ENOENT,
            VfsError::NotDirectory => Errno::ENOTDIR,
            VfsError::IsDirectory => Errno::EISDIR,
            VfsError::NoSpace => Errno::ENOSPC,
            VfsError::EntryExist => Errno::EEXIST,
            VfsError::InvalidName => Errno::EINVAL,
            VfsError::Busy => Errno::EBUSY,
            VfsError::NotSupported => Errno::ENOSYS,
            VfsError::BrokenPipe => Errno::EPIPE,
            VfsError::OperationInterrupted => Errno::EINTR,
        }
    }
}

impl From<TaskError> for Errno {
    fn from(value: TaskError) -> Self {
        match value {
            TaskError::OutOfMemory => Self::ENOMEM
        }
    }
}

#[unsafe(no_mangle)]
extern "C" fn SYSCALL_dispatcher(frame: *mut TrapFrame) {
    unsafe { crate::enable_interrupts(); }

    let frame = unsafe {
        &mut *frame
    };

    frame.error = frame.rax; // this is where we save rax in case we need it

    if let Some(Some(sys)) = SYSCALL_TABLE.get(frame.rax as usize) {
        sys(frame);
    } else {
        // crate::warn!("unimplemented syscall {}", frame.rax);
        frame.rax = Errno::ENOSYS.to_ret() as u64;
    };

    unsafe { crate::disable_interrupts(); }
}

const NUM_SYSCALLS: usize = 512;
const MAX_STRING_LEN: usize = 0x1000;
const MAX_RW_COUNT: usize = 1024 * 1024; // 1 MiB

macro_rules! return_errno {
    ($frame:expr, $errno:expr) => {{
        $frame.rax = $errno.to_ret() as u64;
        return;
    }};
}

type SyscallFn = fn(frame: &mut TrapFrame);

static SYSCALL_TABLE: [Option<SyscallFn>; NUM_SYSCALLS] = {
    let mut table: [Option<SyscallFn>; NUM_SYSCALLS] = [None; NUM_SYSCALLS];

    table[257] = Some(openat);
    table[2] = Some(open);
    table[3] = Some(close);
    table[0] = Some(read);
    table[1] = Some(write);
    table[20] = Some(writev);
    table[61] = Some(wait4);
    table[57] = Some(fork);
    table[59] = Some(execve);
    table[16] = Some(ioctl);
    table[158] = Some(arch_prctl);
    table[218] = Some(set_tid_address);
    table[231] = Some(exit_group);
    table[39] = Some(getpid);
    table[110] = Some(getppid);
    table[186] = Some(gettid);
    table[22] = Some(pipe);
    table[293] = Some(pipe2);
    table[9] = Some(mmap);
    table[62] = Some(kill);
    table[14] = Some(rt_sigprocmask);
    table[13] = Some(rt_sigaction);
    table[15] = Some(rt_sigreturn);
    table[131] = Some(sigaltstack);

    table
};

pub fn access_ok(ptr: u64, len: u64) -> bool {

    if ptr < virtual_area::USER_SPACE_START {
        return false;
    }

    if ptr >= virtual_area::USER_SPACE_END {
        return false;
    }
 
    if ptr.checked_add(len).is_none() {
        return false;
    }

    if ptr + len > virtual_area::USER_SPACE_END {
        return false;
    }

    return true;
}

pub fn copy_from_user(dst: *mut u8, src_user: u64, len: usize) -> Result<(), Errno> {

    let current_process = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let addr_space = current_process.addr_space.lock();

    if !access_ok(src_user, len as u64) {
        return Err(Errno::EFAULT);
    }

    let mut validated_len = 0u64;
    while (validated_len as usize) <= len {
        let ptr = src_user + validated_len;
        let page = ptr & !(0xFFF);
        let offset = ptr & 0xFFF;

        addr_space
        .find(VirtAddr(page))
        .ok_or(Errno::EFAULT)?;

        let Some(_) = paging::get_physical(addr_space.pml4, VirtAddr(page)) else {
            panic!("something is wrong with address space but with demand paging we should map this page");
            // return Err(Errno::EFAULT);
        };

        validated_len += 0x1000 - offset;
    }

    unsafe {
        core::ptr::copy_nonoverlapping(src_user as *mut u8, dst, len);
    }

    return Ok(());
}

pub fn copy_to_user(dest_user: u64, src: *const u8, len: usize) -> Result<(), Errno> {
    let current_process = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let addr_space = current_process.addr_space.lock();

    if !access_ok(dest_user, len as u64) {
        return Err(Errno::EFAULT);
    }

    let mut validated_len = 0u64;
    while (validated_len as usize) <= len {
        let ptr = dest_user + validated_len;
        let page = ptr & !(0xFFF);
        let offset = ptr & 0xFFF;

        addr_space
        .find(VirtAddr(page))
        .ok_or(Errno::EFAULT)?
        .can_write()
        .ok_or(Errno::EFAULT)?;

        let Some(_) = paging::get_physical(addr_space.pml4, VirtAddr(page)) else {
            panic!("something is wrong with address space but with demand paging we should map this page");
            // return Err(Errno::EFAULT);
        };

        validated_len += 0x1000 - offset;
    }

    unsafe {
        core::ptr::copy_nonoverlapping(src, dest_user as *mut u8, len);
    }

    return Ok(());
}

fn copy_string_from_user(src_user: u64, max_len: u64) -> Result<String, Errno> {
    let current_process = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());
    let addr_space = current_process.addr_space.lock();

    let mut s = Vec::new();
    let mut bytes_read = 0u64;

    while bytes_read < max_len {
        let Some(ptr) = src_user.checked_add(bytes_read) else {
            return Err(Errno::EFAULT);
        };
        let page = ptr & !(0xFFF);
        let offset = ptr & 0xFFF;
        let to_read = (0x1000 - offset).min(max_len - bytes_read);

        if !access_ok(ptr, to_read) {
            return Err(Errno::EFAULT); // -EFAULT
        }

        addr_space
        .find(VirtAddr(page))
        .ok_or(Errno::EFAULT)?;

        let Some(_) = paging::get_physical(addr_space.pml4, VirtAddr(page)) else {
            panic!("something is wrong with address space but with demand paging we should map this page");
            // return Err(Errno::EFAULT);
        };

        for i in 0..to_read {
            let byte = unsafe { *((ptr + i) as *const u8) };

            if byte == 0 {  // end of string !

                let ret = String::from_utf8(s).map_err(|_| Errno::EILSEQ)?;
                return Ok(ret);
            }

            s.push(byte);
        }

        bytes_read += to_read;
    }


    Err(Errno::ENAMETOOLONG)
}

fn openat(frame: &mut TrapFrame) {

    let dirfd = frame.rdi as usize;
    let path = match copy_string_from_user(frame.rsi, MAX_STRING_LEN as u64) {
        Ok(path) => path,
        Err(e) => return_errno!(frame, e),
    };
    let flags = frame.rdx as u32;
    let mode = frame.r10 as u32;

    match sys_openat(dirfd, &path, flags, mode) {
        Ok(ret) => frame.rax = ret as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }
}

fn open(frame: &mut TrapFrame) {
    let path = match copy_string_from_user(frame.rdi, MAX_STRING_LEN as u64) {
        Ok(path) => path,
        Err(e) => return_errno!(frame, e),
    };
    let flags = frame.rsi as u32;
    let mode = frame.rdx as u32;

    match sys_openat(fs::AT_FDCWD as usize, &path, flags, mode) {
        Ok(ret) => frame.rax = ret as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }
}

fn close(frame: &mut TrapFrame) {
    if let Err(e) = sys_close(frame.rdi as usize) {
        frame.rax = e.to_ret() as u64;
    } else {
        frame.rax = 0;
    }
}

fn read(frame: &mut TrapFrame) {

    let fd = frame.rdi as usize;
    let user_buffer = frame.rsi;
    let count = (frame.rdx as usize).min(MAX_RW_COUNT);

    match sys_read(fd, user_buffer, count) {
        Ok(ret) => frame.rax = ret as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }
}

fn write(frame: &mut TrapFrame) {
    let fd = frame.rdi as usize;
    let count = (frame.rdx as usize).min(MAX_RW_COUNT);

    let buffer = {
        let mut buffer:Vec<u8> = Vec::new();
        if let Some(_) = buffer.try_reserve(count).err() {
            return_errno!(frame, Errno::ENOMEM)
        };
        buffer.resize(count, 0);

        if let Some(e) = copy_from_user(buffer.as_mut_ptr(), frame.rsi, buffer.len()).err() {
            return_errno!(frame, e)
        }

        buffer
    };
    
    match sys_write(fd, &buffer) {
        Ok(ret) => frame.rax = ret as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }
}

fn writev(frame: &mut TrapFrame) {

    #[repr(C)]
    #[derive(Default, Debug)]
    struct Iovec {
        iov_base: *mut u8,
        iov_len: usize,
    }

    let fd = frame.rdi as usize;
    let iovcnt = if frame.rdx > 1024 {
        return_errno!(frame, Errno::EINVAL)
    } else {
        frame.rdx
    };

    let iovs = {
        let mut iovs: Vec<Iovec> = Vec::with_capacity(iovcnt as usize);
        iovs.resize_with(iovcnt as usize, || unsafe {
            core::mem::zeroed()
        });

        let iov_slice = unsafe {
            core::slice::from_raw_parts_mut(
                iovs.as_mut_ptr() as *mut u8,
                iovs.len() * core::mem::size_of::<Iovec>(),
            )
        };

        if let Some(e) = copy_from_user(iov_slice.as_mut_ptr(), frame.rsi, iov_slice.len()).err() {
            return_errno!(frame, e)
        }

        iovs
    };

    let mut buffers: Vec<Vec<u8>> = Vec::new();
    let mut total_write = 0;
    for iov in iovs {

        if iov.iov_len <= 0 { continue; }
    
        let to_write = (MAX_RW_COUNT - total_write).min(iov.iov_len);

        let mut buffer: Vec<u8> = Vec::with_capacity(to_write);
        buffer.resize_with(to_write, || unsafe {
            core::mem::zeroed()
        });

        if let Some(e) = copy_from_user(buffer.as_mut_ptr(), iov.iov_base as u64, to_write).err() {
            return_errno!(frame, e)
        }

        buffers.push(buffer);

        total_write += to_write;
        if total_write >= MAX_RW_COUNT { break; }
    }

    match sys_writev(fd, buffers) {
        Ok(ret) => frame.rax = ret as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }

}

fn pipe(frame: &mut TrapFrame) {
    match sys_pipe(0) {
        Ok((read, write)) => {
            let fds = [read as i32, write as i32];
            if let Some(e) = copy_to_user(frame.rdi, fds.as_ptr() as *const u8, fds.len() * core::mem::size_of::<i32>()).err() {
                let _ = sys_close(read);
                let _ = sys_close(write);
                return_errno!(frame, e)
            }
        },

        Err(e) => return_errno!(frame, e)
    }

    frame.rax = 0;
}

fn pipe2(frame: &mut TrapFrame) {
    match sys_pipe(frame.rsi as u32) {
        Ok((read, write)) => {
            let fds = [read as i32, write as i32];
            if let Some(e) = copy_to_user(frame.rdi, fds.as_ptr() as *const u8, fds.len() * core::mem::size_of::<i32>()).err() {
                let _ = sys_close(read);
                let _ = sys_close(write);
                return_errno!(frame, e)
            }
        },

        Err(e) => return_errno!(frame, e)
    }

    frame.rax = 0;
}

fn mmap(frame: &mut TrapFrame) {
    let addr = if frame.rdi == 0 {None} else {Some(VirtAddr(frame.rdi))};
    let len = frame.rsi as usize;
    let prot = frame.rdx as i32;
    let flags = frame.r10 as i32;
    let fd = frame.r8 as usize;
    let offset = frame.r9 as i64;

    match sys_mmap(addr, len, prot, flags, fd, offset) {
        Ok(addr) => frame.rax = addr.0,
        Err(e) => return_errno!(frame, e)
    }
}

fn wait4(frame: &mut TrapFrame) {
    let pid = frame.rdi as isize;
    let mut status: u32 = 0;
    let options = frame.rdx as i32;
    let mut usage = proc::Rusage::default();

    match sys_wait4(pid, &mut status, options, &mut usage) {
        Ok(id) => {
            if frame.rsi != 0 {
                if let Some(e) = copy_to_user(frame.rsi, core::ptr::from_ref(&status) as *const u8, core::mem::size_of_val(&status)).err() {
                    return_errno!(frame, e)
                }
            }
            if frame.r10 != 0 {
                if let Some(e) = copy_to_user(frame.r10, core::ptr::from_ref(&usage) as *const u8, core::mem::size_of_val(&usage)).err() {
                    return_errno!(frame, e)
                }
            }
            
            frame.rax = id as u64;
        },

        Err(e) => frame.rax = e.to_ret() as u64
    }
}

fn getpid(frame: &mut TrapFrame) {
    frame.rax = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.pid) as u64;
}

fn getppid(frame: &mut TrapFrame) {
    frame.rax = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone())
    .process
    .ppid
    .load(Ordering::Relaxed) as u64;
}

fn gettid(frame: &mut TrapFrame) {
    frame.rax = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().tid) as u64;
}

fn kill(frame: &mut TrapFrame) {
    let pid = frame.rdi as usize;
    let signum = frame.rsi as usize;

    if pid < 2 || signum > 31 {
        return_errno!(frame, Errno::EINVAL)
    }

    let Some(proc) = task::manager::TASK_MANAGER.get_process(pid) else {
        return_errno!(frame, Errno::ESRCH)
    };

    frame.rax = 0;
    if signum == 0 { return; }

    task::signal::send_signal(&proc, signum);
}

fn rt_sigprocmask(frame: &mut TrapFrame) {
    if frame.r10 != 8 { return_errno!(frame, Errno::EINVAL) }

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap());
    frame.rax = 0;

    let mut old_set = if frame.rsi == 0 {
        current_thread.blocked_signals.load(Ordering::Acquire)
    } else {
        let how = frame.rdi;
        let set = {
        let set: u64 = 0;
            if let Some(e) = copy_from_user(core::ptr::from_ref(&set) as *mut u8, frame.rsi, core::mem::size_of_val(&set)).err() {
                return_errno!(frame, e)
            }

            set << 1    // because the user uses n-1 bit mask
        };

        match how {
            0 => current_thread.blocked_signals.fetch_or(set, Ordering::AcqRel),
            1 => current_thread.blocked_signals.fetch_and(!set, Ordering::AcqRel),
            2 => {
                let prev = current_thread.blocked_signals.load(Ordering::Acquire);
                current_thread.blocked_signals.store(set, Ordering::Release);

                prev
            },
            _ => return_errno!(frame, Errno::EINVAL)
        }
    };

    old_set &= !(1 << 9 | 1 << 19); // making sure the user sees that kill and stop arent blocked!
    old_set = old_set >> 1;

    if frame.rdx != 0 {
        if let Some(e) = copy_to_user(frame.rdx, core::ptr::from_ref(&old_set) as *const u8, core::mem::size_of_val(&old_set)).err() {
            return_errno!(frame, e)
        }
    }
}

const SA_RESTART: u32 =     0x10000000;
const SA_SIGINFO: u32 =     0x00000004;
const SA_RESTORER: u32 =    0x04000000;
const SA_NOCLDSTOP: u32 =   0x00000001;
const SA_NOCLDWAIT: u32 =   0x00000002;
const SA_NODEFER: u32 =     0x40000000;
const SA_RESETHAND: u32 =   0x80000000;
const SA_ONSTACK: u32 =     0x08000000;

#[repr(C)]
#[derive(Default)]
struct SigAction {
    sa_handler: u64,
    sa_flags: u32,
    sa_restorer: u64,
    sa_mask: u64,
}

impl From<SigAction> for task::SigHandler {
    fn from(value: SigAction) -> Self {
        let mut flags = 0;

        if value.sa_flags & SA_NOCLDSTOP != 0 { flags |= task::signal::SIGFLAG_NOCLDSTOP; }
        if value.sa_flags & SA_NOCLDWAIT != 0 { flags |= task::signal::SIGFLAG_NOCLDWAIT; }
        if value.sa_flags & SA_NODEFER != 0 { flags |= task::signal::SIGFLAG_NODEFER; }
        if value.sa_flags & SA_RESETHAND != 0 { flags |= task::signal::SIGFLAG_RESETHAND; }
        if value.sa_flags & SA_ONSTACK != 0 { flags |= task::signal::SIGFLAG_ONSTACK; }
        if value.sa_flags & SA_RESTART != 0 { flags |= task::signal::SIGFLAG_RESTART; }
        if value.sa_flags & SA_SIGINFO != 0 { flags |= task::signal::SIGFLAG_SIGINFO; }
        if value.sa_flags & SA_RESTORER != 0 { flags |= task::signal::SIGFLAG_RESTORER; }

        Self {
            handler: value.sa_handler,
            flags,
            mask: value.sa_mask << 1,
            restorer: value.sa_restorer,
        }
    }
}

impl From<task::SigHandler> for SigAction {
    fn from(value: task::SigHandler) -> Self {
        let mut flags = 0;

        if value.flags & task::signal::SIGFLAG_NOCLDSTOP != 0 { flags |= SA_NOCLDSTOP; }
        if value.flags & task::signal::SIGFLAG_NOCLDWAIT != 0 { flags |= SA_NOCLDWAIT; }
        if value.flags & task::signal::SIGFLAG_NODEFER != 0 { flags |= SA_NODEFER; }
        if value.flags & task::signal::SIGFLAG_RESETHAND != 0 { flags |= SA_RESETHAND; }
        if value.flags & task::signal::SIGFLAG_ONSTACK != 0 { flags |= SA_ONSTACK; }
        if value.flags & task::signal::SIGFLAG_RESTART != 0 { flags |= SA_RESTART; }
        if value.flags & task::signal::SIGFLAG_SIGINFO != 0 { flags |= SA_SIGINFO; }
        if value.flags & task::signal::SIGFLAG_RESTORER != 0 { flags |= SA_RESTORER; } 

        Self {
            sa_handler: value.handler,
            sa_flags: flags,
            sa_restorer: value.restorer,
            sa_mask: value.mask >> 1,
        }
    }
}

fn rt_sigaction(frame: &mut TrapFrame) {
    const SUPPORTED_FLAGS: u32 = SA_RESTART
    | SA_SIGINFO
    | SA_NOCLDSTOP
    | SA_NOCLDWAIT
    | SA_NODEFER
    | SA_RESETHAND
    | SA_ONSTACK
    | SA_RESTORER;
    let signum = frame.rdi as usize;

    if frame.r10 != 8 || signum == 0 || signum > 31 { 
        return_errno!(frame, Errno::EINVAL) 
    }

    frame.rax = 0;

    let act = {
        if frame.rsi != 0 {
            let mut act = SigAction::default();

            if let Some(e) = copy_from_user(
                core::ptr::from_mut(&mut act) as *mut u8, 
                frame.rsi, 
                core::mem::size_of::<SigAction>()
            )
            .err()
            {
                return_errno!(frame, e)
            }

            if (act.sa_flags & !SUPPORTED_FLAGS) != 0 {
                return_errno!(frame, Errno::EINVAL)
            }

            Some(act)
        } else {
            None
        }
    };

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    let old = if let Some(act) = act {
        if signum == 9 || signum == 19 {
            return_errno!(frame, Errno::EINVAL) // cannot register a new handler for these 2
        }

        core::mem::replace(
            &mut current_thread.process.signals.lock().actions[signum], 
            Some(task::SigHandler::from(act))
        )
    } else {
        current_thread.process.signals.lock().actions[signum]
    };

    if let Some(old_act) = old && frame.rdx != 0 {
        let old_act = SigAction::from(old_act);

        if let Some(e) = copy_to_user(
            frame.rdx, 
            core::ptr::from_ref(&old_act) as *mut u8, 
            core::mem::size_of::<SigAction>()
        )
        .err()
        {
            return_errno!(frame, e)
        }
    } else if frame.rdx != 0 {
        let old_act = SigAction::default();

        if let Some(e) = copy_to_user(
            frame.rdx, 
            core::ptr::from_ref(&old_act) as *mut u8, 
            core::mem::size_of::<SigAction>()
        )
        .err()
        {
            return_errno!(frame, e)
        }
    }
}

fn rt_sigreturn(frame: &mut TrapFrame) {
    task::signal::finish_signal(frame);
}

#[repr(C)]
#[derive(Default)]
struct AltStack{
    ss_sp: u64,
    ss_flags: u32,
    ss_size: usize,
}

impl From<task::SigStack> for AltStack {
    fn from(value: task::SigStack) -> Self {
        Self { ss_sp: value.stack.0, ss_flags: value.flags as u32, ss_size: value.size as usize }
    }
}

impl From<AltStack> for task::SigStack {
    fn from(value: AltStack) -> Self {
        let mut v = Self { 
            stack: VirtAddr(value.ss_sp), 
            flags: value.ss_flags as u64, 
            size: value.ss_size as u64, 
            sig_depth: 0 
        };

        if (v.flags & task::SIGSTACK_ONSTACK) != 0 { v.sig_depth = 1}

        v
    }
}

fn sigaltstack(frame: &mut TrapFrame) {
    let new = {
        if frame.rdi != 0 {
            let mut stack = AltStack::default();
            if let Some(e) = copy_from_user(core::ptr::from_mut(
                &mut stack) as *mut u8, 
                frame.rdi, 
                core::mem::size_of::<AltStack>()
            )
            .err()
            {
                return_errno!(frame, e)
            }

            if stack.ss_size < 8192 {
                return_errno!(frame, Errno::EINVAL)
            }

            Some(stack)
        } else {
            None
        }
    };

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    let old = if let Some(stack) = new {
        let alt_stack = SigStack::from(stack);

        core::mem::replace(
            &mut *current_thread.alt_sigstack.lock(), 
            Some(alt_stack)
        )
    } else {
        *current_thread.alt_sigstack.lock()
    };

    if let Some(stack) = old && frame.rsi != 0 {
        let alt_stack = AltStack::from(stack);

        if let Some(e) = copy_to_user(
            frame.rsi,
            core::ptr::from_ref(&alt_stack) as *mut u8, 
            core::mem::size_of::<AltStack>()
        )
        .err()
        {
            return_errno!(frame, e)
        }
    } else if frame.rsi != 0 {
        let old = AltStack::default();

        if let Some(e) = copy_to_user(
            frame.rsi, 
            core::ptr::from_ref(&old) as *mut u8, 
            core::mem::size_of::<AltStack>()
        )
        .err()
        {
            return_errno!(frame, e)
        }
    }

    frame.rax = 0;
}

fn fork(frame: &mut TrapFrame) {
    match sys_fork(frame) {
        Ok(id) => frame.rax = id as u64,
        Err(e) => frame.rax = e.to_ret() as u64,
    }
}

fn execve(frame: &mut TrapFrame) {
    let path=  match copy_string_from_user(frame.rdi, MAX_STRING_LEN as u64) {
        Ok(p) => p,
        Err(e) => return_errno!(frame, e)
    };

    let argv = {
        let mut ptrs: Vec<u64> = Vec::new();
        let mut early_break = false;
        for i in 0..1024 {
            let mut ptr = 0u64;
            let Some(src_ptr) = frame.rsi.checked_add(i * core::mem::size_of_val(&ptr) as u64) else {
                return_errno!(frame, Errno::EFAULT)
            };
            if let Some(e) = copy_from_user(core::ptr::from_mut(&mut ptr) as *mut u8, src_ptr, core::mem::size_of_val(&ptr)).err() {
                return_errno!(frame, e)
            }

            if (ptr as *const u8).is_null() {
                early_break = true;
                break;
            }

            ptrs.push(ptr);
        }

        if !early_break {
            return_errno!(frame, Errno::E2BIG)
        }

        let mut argv: Vec<String> = Vec::new();
        for s in ptrs {
            let arg = match copy_string_from_user(s, MAX_STRING_LEN as u64) {
                Ok(arg) => arg,
                Err(e) => return_errno!(frame, e),
            };

            argv.push(arg);
        }

        argv
    };

    let envp = {
        let mut ptrs: Vec<u64> = Vec::new();
        let mut early_break = false;
        for i in 0..1024 {
            let mut ptr = 0u64;
            let Some(src_ptr) = frame.rdx.checked_add(i * core::mem::size_of_val(&ptr) as u64) else {
                return_errno!(frame, Errno::EFAULT)
            };
            if let Some(e) = copy_from_user(core::ptr::from_mut(&mut ptr) as *mut u8, src_ptr, core::mem::size_of_val(&ptr)).err() {
                return_errno!(frame, e)
            }

            if (ptr as *const u8).is_null() {
                early_break = true;
                break;
            }

            ptrs.push(ptr);
        }

        if !early_break {
            return_errno!(frame, Errno::E2BIG)
        }

        let mut envp: Vec<String> = Vec::new();
        for s in ptrs {
            let arg = match copy_string_from_user(s, MAX_STRING_LEN as u64) {
                Ok(arg) => arg,
                Err(e) => return_errno!(frame, e),
            };

            envp.push(arg);
        }

        envp
    };

    match sys_execve(path, argv, envp) {
        Ok(_) => unreachable!("exceve returned on success"),
        Err(e) => return_errno!(frame, e),
    }
}

fn ioctl(frame: &mut TrapFrame) {
    return_errno!(frame, Errno::ENOTTY)
}

fn arch_prctl(frame: &mut TrapFrame) {
    let code = frame.rdi as i32;
    let addr = frame.rsi;

    match sys_arch_prctl(code, VirtAddr(addr)) {
        Ok(ret) if let Some(v) = ret => {
            if addr != 0 {
                if let Some(e) = copy_to_user(addr, core::ptr::from_ref(&v) as *const u8, core::mem::size_of_val(&v)).err() {
                    return_errno!(frame, e)
                }
            }
        }
        
        Ok(_) => (),

        Err(e) => return_errno!(frame, e)
    }

    frame.rax = 0;
}

fn set_tid_address(frame: &mut TrapFrame) {
    match sys_set_tid_address(VirtAddr(frame.rdi)) {
        Ok(tid) => frame.rax = tid as u64,
        Err(e) => return_errno!(frame, e)
    }
}

fn exit_group(frame: &mut TrapFrame) {
    crate::task::manager::exit_process(frame.rdi as i32);
}