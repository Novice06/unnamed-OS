use alloc::{string::String, sync::Arc, vec::Vec};

use crate::{lock::{Condom, crit_sec::CriticalGuard}, mm::{self, VirtAddr, virtual_area::{self, AddressSpace, VirtualArea}}, smp::CpuInfo, syscall::Errno, task::{self, manager::{WaitError, wait_anychildproc, wait_process}, scheduler::yield_task}, vfs};

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Timeval {
    pub tv_sec: isize,  
    pub tv_usec: isize, 
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Rusage {
    pub ru_utime: Timeval,  
    pub ru_stime: Timeval,  
    pub ru_maxrss: isize,     
    pub ru_ixrss: isize,      
    pub ru_idrss: isize,      
    pub ru_isrss: isize,      
    pub ru_minflt: isize,     
    pub ru_majflt: isize,     
    pub ru_nswap: isize,      
    pub ru_inblock: isize,    
    pub ru_oublock: isize,    
    pub ru_msgsnd: isize,     
    pub ru_msgrcv: isize,     
    pub ru_nsignals: isize,   
    pub ru_nvcsw: isize,      
    pub ru_nivcsw: isize,     
}

pub const WNOHANG: i32 = 1;
pub const WUNTRACED: i32 = 2;
// pub const WSTOPPED: i32 = 2;
// pub const WEXITED: i32 = 4;
pub const WCONTINUED: i32 = 8;
// pub const WNOWAIT: i32 = 0x01000000;
pub const __WNOTHREAD: i32 = 0x20000000;
pub const __WALL: i32 = 0x40000000;
pub const __WCLONE: i32 = 0x80000000u32 as i32;

pub fn sys_wait4(pid: isize, status: &mut u32, options: i32, _usage: &mut Rusage) -> Result<usize, Errno> {
    if pid < -1 {
        return Err(Errno::EINVAL);
    }

    if !((options & WUNTRACED) != 0 || (options & WCONTINUED) != 0 || (options & WNOHANG) != 0 || options == 0) {
        return Err(Errno::EINVAL);
    }

    loop {
        let result = if pid == -1 || pid == 0 {
            wait_anychildproc()
        } else {
            wait_process(pid as usize)
        };

        match result {
            Ok((id, s)) => {
                *status = s;
                return Ok(id);
            }
            Err(WaitError::ProcessStillRunning) => {
                if (options & WNOHANG) != 0 {
                    return Ok(0);
                }

                yield_task();
            }
            Err(WaitError::ProcessNotMySon) | Err(WaitError::ProcessIsChildless) => {
                return Err(Errno::ECHILD);
            }
        }
    }
}

pub fn sys_arch_prctl(code: i32, base: VirtAddr) -> Result<Option<u64>, Errno> {
    const ARCH_SET_FS: i32 = 0x1002;
    const ARCH_GET_FS: i32 = 0x1003;

    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

    match code {
        ARCH_SET_FS => {
            current_thread.set_fs(base.0);
            CriticalGuard::with(|| CpuInfo::get_current().set_fs_base(base.0));
            Ok(None)
        },

        ARCH_GET_FS => {
            Ok(Some(current_thread.get_fs()))
        }

        _ => Err(Errno::EINVAL)
    }
}

pub fn sys_set_tid_address(_addr: VirtAddr) -> Result<usize, Errno>{
    Ok(
        CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().tid)
    )
}

pub fn sys_fork(frame: &crate::TrapFrame) -> Result<usize, Errno> {
    let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());
    let child_pid = crate::task::manager::alloc_pid();

    let child_proc = crate::task::manager::TASK_MANAGER.add_process(
        current_thread.process.give_birth(child_pid)?, 
        child_pid
    );

    current_thread.process.add_child(child_proc.clone());

    let new_frame = crate::TrapFrame {
        rax: 0,
        ..*frame
    };
    
    let thread_of_child = {
        let tid = crate::task::manager::alloc_tid();

        crate::task::manager::TASK_MANAGER.add_thread(
            current_thread.forked(child_proc.clone(), VirtAddr(0), Some(new_frame), tid)?,
            tid
        )
    };
    child_proc.add_thread(Arc::downgrade(&thread_of_child));

    match crate::task::scheduler::schedule_thread(thread_of_child) {
        Ok(_) => (),
        Err(_) => panic!("failed to schedule a new thread"),
    };

    Ok(child_pid)
}

fn build_new_stack(path: String, VirtAddr(stack_top): VirtAddr, elf: vfs::elf::LoadedElf, argv: Vec<String>, envp: Vec<String>) -> u64 {
    let mut rsp = stack_top;

    let mut argv_ptrs = Vec::new();
    let mut envp_ptrs = Vec::new();

    // copying envp string in reverse (kinda useless) and saving their pointers in envp_ptrs
    for s in envp.iter().rev() {
        rsp -= s.len() as u64 + 1; // +1 pour le \0
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), rsp as *mut u8, s.len());
            *((rsp + s.len() as u64) as *mut u8) = 0; // \0
        }

        envp_ptrs.push(rsp);
    }
    envp_ptrs.reverse();

    // same here for argv
    for s in argv.iter().rev() {
        rsp -= s.len() as u64 + 1;
        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), rsp as *mut u8, s.len());
            *((rsp + s.len() as u64) as *mut u8) = 0; // \0
        }
        argv_ptrs.push(rsp);
    }
    argv_ptrs.reverse();


    // now saving a bunch of other strings for auxv table
    let platform_ptr = {
        let s = b"x86_64\0";
        rsp -= s.len() as u64;

        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), rsp as *mut u8, s.len());
        }

        rsp
    };
    let random_ptr = {
        let s = b"\x7f\xa3\x2c\x91\xe5\x08\xb4\xd6\x3a\xf2\x6e\x81\xc7\x59\x0d\xab";
        rsp -= s.len() as u64;

        unsafe {
            core::ptr::copy_nonoverlapping(s.as_ptr(), rsp as *mut u8, s.len());
        }

        rsp
    };
    let execfn_ptr = {
        rsp -= path.len() as u64 + 1;
        unsafe {
            core::ptr::copy_nonoverlapping(path.as_ptr(), rsp as *mut u8, path.len());
            *((rsp + path.len() as u64) as *mut u8) = 0; // \0
        }
        
        rsp
    };

    // algn at 16
    rsp &= !0xF;
    // this is make sure that after building envp and argv, argc will be aligned at 16
    // if the total number of pointers written after the auxv is odd
    // we need to add 8 bytes of padding to preserve 16-byte stack alignment
    // the +3 is just the 2 nulls pointer written after the last envp and argv plus argc
    if (3 + envp_ptrs.len() + argv_ptrs.len()) % 2 != 0 {
        rsp -= 8;
    }


    // now copying the auxv table
    let auxv = [
        (3, elf.phdr_vaddr.0),              // AT_PHDR, 0
        (4, elf.phent),              // AT_PHENT, 0
        (5, elf.phnum),              // AT_PHNUM, 0
        (6, 4096),           // AT_PAGESZ, 4096
        (7, 0),              // AT_BASE, 0
        (9, elf.entry.0),          // AT_ENTRY
        (11, 0),             // AT_UID
        (12, 0),             // AT_EUID
        (13, 0),             // AT_GID
        (14, 0),             // AT_EGID
        (17, 100),           // AT_CLKTCK, 100
        (15, platform_ptr),  // AT_PLATFORM, ptr -> "x86_64\0"
        (16, 0),             // AT_HWCAP, 0
        (23, 0),             // AT_SECURE, 0
        (25, random_ptr),    // AT_RANDOM, ptr -> 16 random bytes
        (31, execfn_ptr),    // AT_EXECFN, ptr -> path of the executable
        (33, 0),             // AT_SYSINFO_EHDR, 0
        (0, 0),              // AT_NULL, fin
    ];
    for (typ, val) in auxv.iter().rev() {
        rsp -= 16;

        unsafe {
            *(rsp as *mut u64) = *typ;
            *((rsp + 8) as *mut u64) = *val;
        }
    }

    // building the envp pointer table
    rsp -= 8;
    unsafe {
        *(rsp as *mut u64) = 0; // NULL must be last
    }
    for ptr in envp_ptrs.iter().rev() {
        rsp -= 8;
        unsafe {
            *(rsp as *mut u64) = *ptr;
        }
    }

    // 5. same here
    rsp -= 8;
    unsafe {
        *(rsp as *mut u64) = 0;
    }
    for ptr in argv_ptrs.iter().rev() {
        rsp -= 8;
        unsafe {
            *(rsp as *mut u64) = *ptr;
        }
    }

    // now argc
    rsp -= 8;
    unsafe {
        *(rsp as *mut u64) = argv.len() as u64;
    }

    // if rsp != (rsp &!0xF) {
    //     crate::warn!("something went wrong here !!");
    // }

    return rsp; // new stack top
}

pub fn sys_execve(path: String, argv: Vec<String>, envp: Vec<String>) -> Result<(), Errno> {
    {
        let current_process = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone());

        let (entry_point, stack_top) = {
            let file = vfs::resolve(&path, Some(current_process.current_dir.clone()))?;
            if file.vtype() != vfs::VnodeType::VREG { return Err(Errno::EACCES); }

            // temporary address space in case the elf loader fail
            let tmp_cr3 = {
                let frame = mm::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().alloc_page().ok_or(Errno::ENOMEM)?;
                Condom::put(frame, |frame| mm::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().free_page(frame))
            };
            let mut tmp_addr_space = {
                let virt = tmp_cr3.0 + mm::get_hhdm();
                unsafe {
                    core::slice::from_raw_parts_mut(virt as *mut u8, 0x1000).fill(0);
                }
                let addr_space = AddressSpace::new(VirtAddr(virt));
                Condom::put(addr_space, |mut space| space.clean())
            };

            let elf = match vfs::elf::load_in(&mut tmp_addr_space, file) {
                Ok(entry) => entry,
                Err(vfs::elf::ElfError::ReadError(v)) => return Err(Errno::from(v)),
                Err(_) => return Err(Errno::ENOEXEC),
            };

            let stack_area = {
                let start = VirtAddr(0x7FFFFFFF7000);
                VirtualArea::new(start, 8, virtual_area::VM_WRITE).ok_or(Errno::ENOEXEC)?
            };
            tmp_addr_space.insert(stack_area).ok_or(Errno::ENOEXEC)?;

            if let Err(_) = task::manager::kill_remaining_threads() {
                return Err(Errno::EINTR);   // this means we are already expected to die
            }

            current_process.reset_sighand_on_exec();
            current_process.close_cloexec_res();
            AddressSpace::clone(&tmp_addr_space, &mut *current_process.addr_space.write());

            let stack_top = build_new_stack(path, stack_area.end(), elf, argv, envp);
            (elf.entry, VirtAddr(stack_top))
        };

        let new_thread = {
            let tid = task::manager::alloc_tid();
            let frame = crate::TrapFrame::user_frame(stack_top, entry_point);
            let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

            let thread = current_thread.execed(current_process.clone(), entry_point, Some(frame), tid)?;
            thread.alt_sigstack.lock().take();

            task::manager::TASK_MANAGER.add_thread(thread, tid)
        };

        current_process.add_thread(Arc::downgrade(&new_thread));
        match task::scheduler::schedule_thread(new_thread) {
            Ok(_) => (),
            Err(_) => panic!("failed to schedule a new thread"),
        };
    }

    crate::task::manager::exit_thread(0);
}
