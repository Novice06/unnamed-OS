use crate::{lock::crit_sec::CriticalGuard, mm::{VirtAddr, virtual_area::{self, VirtualArea, VmFlags}}, smp::CpuInfo, syscall::Errno};

pub const PROT_NONE: i32  = 0x0;
pub const PROT_READ: i32  = 0x1;
pub const PROT_WRITE: i32 = 0x2;
pub const PROT_EXEC: i32  = 0x4;

const SUPPORTED_PROT: i32 = PROT_READ | PROT_WRITE | PROT_EXEC;

pub const MAP_SHARED: i32          = 0x01;
pub const MAP_PRIVATE: i32         = 0x02;
pub const MAP_FIXED: i32           = 0x10;
pub const MAP_ANONYMOUS: i32       = 0x20;
pub const MAP_FIXED_NOREPLACE: i32 = 0x100000;

const REQUIRED_FLAGS: i32  = MAP_PRIVATE | MAP_ANONYMOUS;
const SUPPORTED_FLAGS: i32 = REQUIRED_FLAGS | MAP_FIXED | MAP_FIXED_NOREPLACE;

fn to_area_flags(prot: i32) -> VmFlags {
    let mut flags = 0;
    if (prot & PROT_WRITE) != 0 { flags |= virtual_area::VM_WRITE; }
    if (prot & PROT_EXEC) != 0  { flags |= virtual_area::VM_EXEC; }
    flags
}

pub fn sys_mmap(
    addr: Option<VirtAddr>,
    len: usize,
    prot: i32,
    flags: i32,
    _fd: usize,
    _offset: i64,
) -> Result<VirtAddr, Errno> {
    if len == 0 {
        return Err(Errno::EINVAL);
    }

    if (prot & !SUPPORTED_PROT) != 0 || (prot & PROT_READ) == 0 {
        return Err(Errno::EINVAL);
    }

    let is_fixed = (flags & MAP_FIXED) != 0;
    let is_noreplace = (flags & MAP_FIXED_NOREPLACE) != 0;

    if (flags & !SUPPORTED_FLAGS) != 0
        || (flags & REQUIRED_FLAGS) != REQUIRED_FLAGS
        || (is_fixed && is_noreplace)
    {
        return Err(Errno::EINVAL);
    }

    let pages = len.div_ceil(0x1000) as u64;
    let area_flags = to_area_flags(prot);

    let current_process = CriticalGuard::with(|| {
        CpuInfo::get_current().current_thread.as_ref().unwrap().process.clone()
    });
    let mut addr_space = current_process.addr_space.write();

    if is_fixed || is_noreplace {
        let start = addr.ok_or(Errno::EINVAL)?;
        if (start.0 & 0xFFF) != 0 {
            return Err(Errno::EINVAL);
        }

        let area = VirtualArea::new(start, pages, area_flags).ok_or(Errno::EINVAL)?;

        if is_noreplace {
            return if addr_space.insert(area) {
                Ok(area.start)
            } else {
                Err(Errno::EEXIST)
            };
        }

        // for MAP_FIXED : we must create a new mapping
        addr_space.unmap_range(start, pages);
        assert!(addr_space.insert(area), "mmap MAP_FIXED: error inserting a new area after unmap_range");
        return Ok(area.start);
    }

    let target_start = if let Some(hint) = addr
        && (hint.0 & 0xFFF) == 0
        && let Some(hint_area) = VirtualArea::new(hint, pages, area_flags)
        && addr_space.insert(hint_area)
    {
        return Ok(hint);
    } else {
        addr_space.find_free(pages).ok_or(Errno::ENOMEM)?
    };

    let area = VirtualArea::new(target_start, pages, area_flags).ok_or(Errno::EINVAL)?;
    addr_space.insert(area).ok_or(Errno::ENOMEM)?;

    Ok(area.start)
}