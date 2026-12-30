use core::{panic, sync::atomic::{Ordering::{self, Relaxed}}};

use crate::{kernel_end, kernel_start, kernel_write_allowed_start, lock::spinlock::SpinLockIrqSave, mm::{HHDM_OFFSET, LimineExecutableAddr, PhyAddr, VirtAddr, physical}, smp};
use super::{LimineMemMapEntry};

pub mod vmalloc;

pub const PAGE_PRESENT: u8              = 1 << 0;
pub const PAGE_WRITABLE: u8             = 1 << 1;
pub const PAGE_USER: u8                 = 1 << 2;
pub const PAGE_WRITE_THROUGH_CACHE: u8  = 1 << 3;
pub const PAGE_DISABLE_CACHE: u8        = 1 << 4;
pub const PAGE_GLOBAL: u8               = 1 << 5;
pub const PAGE_NO_EXECUTE: u8           = 1 << 6;
pub const PAGE_COW: u8                  = 1 << 7;

pub const PAGE_DEFAULT: u8              = PAGE_PRESENT | PAGE_WRITABLE;

static PAGING_LOCK: SpinLockIrqSave<()> = SpinLockIrqSave::new(());

struct PageEntry {
    entries: *mut u64
}

impl PageEntry {
    fn from(VirtAddr(addr): VirtAddr) -> Self {

        Self { 
            entries: addr as *mut u64
        }
    }

    fn from_zeroed(addr: VirtAddr) -> Self {
        let entry = Self::from(addr);
        unsafe {entry.entries.write_bytes(0, 512)};

        entry
    }

    fn from_previous_level(&mut self, index: usize, force_map: bool) -> Option<Self> {

        let hhdm = crate::mm::HHDM_OFFSET.load(Ordering::Relaxed);
        let mut page_was_present = false;

        let addr = if self.is_present(index) {
            page_was_present = true;
            self.get(index) & 0x000FFFFFFFFFF000
        } else if force_map {
            let PhyAddr(addr) = super::physical::PHYSICAL_MEMORY_ALLOCATOR
            .lock()
            .alloc_page()?;

            self.set(index, addr, PAGE_PRESENT | PAGE_USER | PAGE_WRITABLE);

            addr
        } else {
            return None;
        };

        let addr = VirtAddr(addr + hhdm);
        Some(
            if page_was_present {
                Self::from(addr)
            }else {
                Self::from_zeroed(addr)
            }
        )
    }

    fn get(&self, index: usize) -> u64 {
        if index >= 512 {panic!("index out of bound !")}

        unsafe {*self.entries.add(index)}
    }

    fn set(&mut self, index: usize, phys_addr: u64, flags: u8) {
        if index >= 512 {panic!("index out of bound !")}

        unsafe {
            core::ptr::write_volatile(self.entries.add(index), Self::flags_to_attr(flags) | (phys_addr & 0x000FFFFFFFFFF000));
        }
    }

    fn flags_to_attr(flags: u8) -> u64 {
        let mut attribute: u64 = 0;
        if (flags & PAGE_PRESENT)               != 0 {attribute |= 1 << 0}
        if (flags & PAGE_WRITABLE)              != 0 {attribute |= 1 << 1}
        if (flags & PAGE_USER)                  != 0 {attribute |= 1 << 2}
        if (flags & PAGE_WRITE_THROUGH_CACHE)   != 0 {attribute |= 1 << 3}
        if (flags & PAGE_DISABLE_CACHE)         != 0 {attribute |= 1 << 4}
        if (flags & PAGE_GLOBAL)                != 0 {attribute |= 1 << 8}
        if (flags & PAGE_NO_EXECUTE)            != 0 {attribute |= 1 << 63}
        if (flags & PAGE_COW)                   != 0 {attribute |= 1 << 9}

        attribute
    }

    // // P (0), RW (1), US (2), PWT (3), PCD (4), G (8), COW (9), NX (63)
    // const MANAGED_FLAGS_MASK: u64 =
    //     (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 8) | (1 << 9) | (1 << 63);

    // fn alter_flags(&mut self, index: usize, new_flags: u8) {
    //     if index >= 512 {
    //         panic!("index out of bound !");
    //     }

    //     let current = unsafe { *self.entries.add(index) };
    //     // preserve the physical frame + unmanaged bit (ex: Accessed, Dirty)
    //     let preserved = current & !Self::MANAGED_FLAGS_MASK;
    //     let updated = preserved | Self::flags_to_attr(new_flags);

    //     unsafe {
    //         core::ptr::write_volatile(self.entries.add(index), updated);
    //     }
    // }

    fn is_present(&self, index: usize) -> bool {
        (self.get(index) & 1) != 0
    }

    fn is_mapped(pml4_addr: VirtAddr, VirtAddr(addr): VirtAddr) -> bool {
        let mut pml4 = PageEntry::from(pml4_addr);

        let Some(mut pml3) = pml4.from_previous_level(((addr >> 39) & 0x1FF) as usize, false) else {
            return false;
        };
        let Some(mut pml2) = pml3.from_previous_level(((addr >> 30) & 0x1FF) as usize, false) else {
            return false;
        };
        let Some(pml1) = pml2.from_previous_level(((addr >> 21) & 0x1FF) as usize, false) else {
            return false;
        };

        pml1.is_present(((addr >> 12) & 0x1FF) as usize)
    }

    fn get_physical(&self, index: usize) -> Option<PhyAddr> {
        if !self.is_present(index) {
            return None;
        }
        let entry = self.get(index);
        Some(PhyAddr(entry & 0x000FFFFFFFFFF000))
    }

    fn clear_entry(&mut self, index: usize) {
        if index < 512 {
            unsafe {
                core::ptr::write_volatile(self.entries.add(index), 0);
            }
        }
    }

    fn is_empty(&self) -> bool {
        for i in 0..512 {
            if self.is_present(i) {
                return false;
            }
        }
        true
    }

    fn destroy(self, parent: &mut Self, idx: usize) -> Result<(), Self> {

        if !self.is_empty() {
            return Err(self);
        }

        let self_addr = parent.get_physical(idx).unwrap();
        physical::PHYSICAL_MEMORY_ALLOCATOR.lock().free_page(self_addr);
        parent.clear_entry(idx);

        Ok(())
    }
}

// uint64_t pml4 = (virt >> 39) & 0x1FF;
// uint64_t pml3 = (virt >> 30) & 0x1FF;
// uint64_t pml2 = (virt >> 21) & 0x1FF;
// uint64_t pml1 = (virt >> 12) & 0x1FF;
// uint64_t offset = virt & 0xFFF;


fn map_pages(pml4_addr: VirtAddr, VirtAddr(virt): VirtAddr, PhyAddr(phys): PhyAddr, num_pages: u64, flags: u8)
{
    // assume we posess the lock !

    let mut pml4 = PageEntry::from(pml4_addr);

    for i in 0..num_pages {
        let addr = virt + 0x1000 * i;
        let mut pml3 = pml4.from_previous_level(((addr >> 39) & 0x1FF) as usize, true).expect("cant allocate pml4");
        let mut pml2 = pml3.from_previous_level(((addr >> 30) & 0x1FF) as usize, true).expect("cant allocate pml2");
        let mut pml1 = pml2.from_previous_level(((addr >> 21) & 0x1FF) as usize, true).expect("cant allocate pml1");

        pml1.set(((addr >> 12) & 0x1FF) as usize, phys + 0x1000 * i, flags);
    }
}

fn unmap_pages(pml4_addr: VirtAddr, VirtAddr(virt): VirtAddr, frames: &mut [PhyAddr]) -> usize {
    // we suppose the caller has the lock

    let mut frames_count = 0;

    let mut pml4 = PageEntry::from(pml4_addr);

    for i in 0..frames.len() {
        let addr: u64 = virt + 0x1000 * i as u64;
        
        let pml4_idx = ((addr >> 39) & 0x1FF) as usize;
        let pml3_idx = ((addr >> 30) & 0x1FF) as usize;
        let pml2_idx = ((addr >> 21) & 0x1FF) as usize;
        let pml1_idx = ((addr >> 12) & 0x1FF) as usize;

        let Some(mut pml3) = pml4.from_previous_level(pml4_idx, false) else { continue; };
        let Some(mut pml2) = pml3.from_previous_level(pml3_idx, false) else { continue; };
        let Some(mut pml1) = pml2.from_previous_level(pml2_idx, false) else { continue; };

        if let Some(phys) = pml1.get_physical(pml1_idx) {
            frames[frames_count] = phys;
            frames_count += 1;
            pml1.clear_entry(pml1_idx);
        }

        // ohh mygod this gonna take forever !!
        // TODO: find a way to destroy levels in batches
        let _ = pml1.destroy(&mut pml2, pml2_idx);
        let _ = pml2.destroy(&mut pml3, pml3_idx);
    }

    frames_count
}

pub fn get_physical(pml4_addr: VirtAddr, addr: VirtAddr) -> Option<PhyAddr> {
    let mut pml4 = PageEntry::from(pml4_addr);

    let mut pml3 = pml4.from_previous_level(((addr.0 >> 39) & 0x1FF) as usize, false)?;
    let mut pml2 = pml3.from_previous_level(((addr.0 >> 30) & 0x1FF) as usize, false)?;
    let pml1 = pml2.from_previous_level(((addr.0 >> 21) & 0x1FF) as usize, false)?;

    pml1.get_physical(((addr.0 >> 12) & 0x1FF) as usize)
}

pub fn map_mmio(PhyAddr(phys): PhyAddr, num_pages: u64) -> VirtAddr{
    let _guard = PAGING_LOCK.lock();

    let hhdm = HHDM_OFFSET.load(Relaxed);
    let pml4_addr = unsafe {
        crate::get_pdbr()
    };
    let pml4_virt = VirtAddr(pml4_addr + hhdm);

    map_pages(
        pml4_virt, 
        VirtAddr(phys + hhdm), 
        PhyAddr(phys), 
        num_pages,
        PAGE_PRESENT | PAGE_WRITABLE | PAGE_DISABLE_CACHE | PAGE_NO_EXECUTE
    );

    VirtAddr(phys + hhdm)
}

pub fn alloc_pages(pml4_addr: VirtAddr, VirtAddr(virt): VirtAddr, num_pages: u64, flags: u8)
{
    let _guard = PAGING_LOCK.lock();

    for i in 0..num_pages {
        let current_virt = VirtAddr(virt + 0x1000 * i);

        if PageEntry::is_mapped(pml4_addr, current_virt) {continue;}

        let frame = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().alloc_page().expect("out of memory");
        map_pages(
            pml4_addr,
            current_virt,
            frame,
            1,
            flags
        );
    }
}

pub fn dealloc_pages(pml4_addr: VirtAddr, virt: VirtAddr, num_pages: usize) {

    let mut frames = [PhyAddr(0); 256]; // can only dealloc up to 1Mb at a time
    let mut deallocated = 0;
    
    while num_pages > deallocated {
        let chunk_pages = frames.len().min(num_pages - deallocated);
        let current_virt = VirtAddr(virt.0 + deallocated as u64 * 0x1000);

        let frames_count = {
            let _guard = PAGING_LOCK.lock();
            unmap_pages(pml4_addr, current_virt, &mut frames[..chunk_pages])
        };

        // sending an ipi to invalidate tlb including my self to prevent a case where before sending the ipi
        // we get preempted and another cpu send the ipi and then again we get preempted (for some reason idk)
        // so the cpu that sent the ipi never gets to tlb flush !
        crate::smp::send_broadcast_ipi(smp::IpiAction::TlbFlush { start: current_virt, pages: chunk_pages }, true);

        let mut pmm = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock();
        for frame in &frames[..frames_count] {
            pmm.free_page(*frame);
        }

        deallocated += chunk_pages;
    }
}

/// The caller is responsible for synchronization, so this function does not acquire the internal paging lock and operates only on low addresses.
pub fn alloc_pages_low(pml4_addr: VirtAddr, VirtAddr(virt): VirtAddr, num_pages: u64, flags: u8, lock: &SpinLockIrqSave<()>) -> Result<(), ()>
{
    if (virt >> 47) == 0x1FFFF {
        return Err(());
    }

    let _guard = lock.lock();

    for i in 0..num_pages {
        let current_virt = VirtAddr(virt + 0x1000 * i);

        if PageEntry::is_mapped(pml4_addr, current_virt) {continue;}

        let frame = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().alloc_page().ok_or(())?;
        map_pages(
            pml4_addr,
            current_virt,
            frame,
            1,
            flags
        );

        unsafe {
            let frame_slice = core::slice::from_raw_parts_mut(
                (frame.0 + super::get_hhdm()) as *mut u8, 
                0x1000
            );

            frame_slice.fill(0);
        }
    }

    Ok(())
}

/// same as `alloc_pages_low`
pub fn dealloc_pages_low(pml4_addr: VirtAddr, virt: VirtAddr, num_pages: usize, lock: &SpinLockIrqSave<()>) -> Result<(), ()> {

    if (virt.0 >> 47) == 0x1FFFF {
        return Err(());
    }

    let mut frames = [PhyAddr(0); 256]; // can only dealloc up to 1Mb at a time
    let mut deallocated = 0;
    
    while num_pages > deallocated {
        let chunk_pages = frames.len().min(num_pages - deallocated);
        let current_virt = VirtAddr(virt.0 + deallocated as u64 * 0x1000);

        let frames_count = {
            let _guard = lock.lock();
            unmap_pages(pml4_addr, current_virt, &mut frames[..chunk_pages])
        };

        // still dont know about sending an ipi here ...
        crate::smp::send_broadcast_ipi(smp::IpiAction::TlbFlush { start: current_virt, pages: chunk_pages }, true);

        let mut pmm = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock();
        for frame in &frames[..frames_count] {
            pmm.free_page(*frame);
        }

        deallocated += chunk_pages;
    }

    Ok(())
}

// pub(super) fn alter_page_flag_low(pml4_addr: VirtAddr, VirtAddr(virt): VirtAddr, num_pages: u64, flags: u8) -> Result<(), ()> {
//     if (virt >> 47) == 0x1FFFF {
//         return Err(());
//     }

//     let mut pml4 = PageEntry::from(pml4_addr);

//     for i in 0..num_pages {
//         let addr = virt + 0x1000 * i;

//         let Some(mut pml3) = pml4.from_previous_level(((addr >> 39) & 0x1FF) as usize, false) else { continue; };
//         let Some(mut pml2) = pml3.from_previous_level(((addr >> 30) & 0x1FF) as usize, false) else { continue; };
//         let Some(mut pml1) = pml2.from_previous_level(((addr >> 21) & 0x1FF) as usize, false) else { continue; };

//         let pml1_idx = ((addr >> 12) & 0x1FF) as usize;
//         if pml1.is_present(pml1_idx) {
//             pml1.alter_flags(pml1_idx, flags);
//         }
//     }

//     crate::smp::send_broadcast_ipi(
//         smp::IpiAction::TlbFlush {
//             start: VirtAddr(virt),
//             pages: num_pages as usize,
//         },
//         true,
//     );

//     Ok(())
// }

#[derive(Clone, Copy, Debug)]
pub struct PageInfo {
    pub phys: PhyAddr,
    pub writable: bool,
    pub user: bool,
    pub no_execute: bool,
    pub cow: bool,
}

impl PageInfo {
    fn from_entry(entry: u64) -> Option<Self> {
        // Bit 0 : Present
        if (entry & (1 << 0)) == 0 {
            return None;
        }

        Some(Self {
            phys: PhyAddr(entry & 0x000F_FFFF_FFFF_F000),
            writable: (entry & (1 << 1)) != 0,
            user: (entry & (1 << 2)) != 0,
            cow: (entry & (1 << 9)) != 0,
            no_execute: (entry & (1 << 63)) != 0,
        })
    }
}

pub fn query_page(pml4_addr: VirtAddr, VirtAddr(addr): VirtAddr, lock: &SpinLockIrqSave<()>) -> Option<PageInfo> {
    if (addr >> 47) == 0x1FFFF {
        return None;
    }

    let _guard = lock.lock();

    let mut pml4 = PageEntry::from(pml4_addr);

    let mut pml3 = pml4.from_previous_level(((addr >> 39) & 0x1FF) as usize, false)?;
    let mut pml2 = pml3.from_previous_level(((addr >> 30) & 0x1FF) as usize, false)?;
    let pml1 = pml2.from_previous_level(((addr >> 21) & 0x1FF) as usize, false)?;

    let entry = pml1.get(((addr >> 12) & 0x1FF) as usize);
    PageInfo::from_entry(entry)
}

pub enum CowResult {
    Resolved,
    NotCow,
    OutOfMemory,
}

pub fn resolve_cow_page(pml4_addr: VirtAddr, virt: VirtAddr, lock: &SpinLockIrqSave<()>) -> CowResult {
    if (virt.0 >> 47) == 0x1FFFF {
        return CowResult::NotCow;
    }

    let page_virt = VirtAddr(virt.0 & !0xFFF);

    {
        let _guard = lock.lock();

        let mut pml4 = PageEntry::from(pml4_addr);
        let Some(mut pml3) = pml4.from_previous_level(((page_virt.0 >> 39) & 0x1FF) as usize, false) else {
            return CowResult::NotCow;
        };
        let Some(mut pml2) = pml3.from_previous_level(((page_virt.0 >> 30) & 0x1FF) as usize, false) else {
            return CowResult::NotCow;
        };
        let Some(pml1) = pml2.from_previous_level(((page_virt.0 >> 21) & 0x1FF) as usize, false) else {
            return CowResult::NotCow;
        };

        let pml1_idx = ((page_virt.0 >> 12) & 0x1FF) as usize;
        let entry = pml1.get(pml1_idx);
        let Some(info) = PageInfo::from_entry(entry) else {
            return CowResult::NotCow;
        };

        if !info.cow {
            return CowResult::NotCow;
        }

        let Some(new_phys) = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().make_page_unique(info.phys) else {
            return CowResult::OutOfMemory;
        };

        let preserved_flags = entry & !0x000F_FFFF_FFFF_F000;
        let updated = (preserved_flags | (1 << 1)) & !(1 << 9) | new_phys.0;
        unsafe {
            core::ptr::write_volatile(pml1.entries.add(pml1_idx), updated);
        }
    }

    crate::smp::send_broadcast_ipi(
        smp::IpiAction::TlbFlush {
            start: page_virt,
            pages: 1,
        },
        true,
    );

    CowResult::Resolved
}

pub fn clone_range_cow(
    src_pml4: VirtAddr,
    dst_pml4: VirtAddr,
    VirtAddr(start): VirtAddr,
    num_pages: usize,
    src_lock: &SpinLockIrqSave<()>,
    dst_lock: &SpinLockIrqSave<()>
) -> Result<(), ()> {
    if (start >> 47) == 0x1FFFF {
        return Err(());
    }

    let start_page = start & !0xFFF;
    let mut touched_cow = false;

    let mut src_p4 = PageEntry::from(src_pml4);
    let mut dst_p4 = PageEntry::from(dst_pml4);

    {
        // this is so uncomfortable, I really dont like this !!
        let _src_guard = src_lock.lock();
        let _dst_guard = dst_lock.lock();
        
        for i in 0..num_pages {
            let addr = start_page + (i as u64) * 0x1000;

            let p4_idx = ((addr >> 39) & 0x1FF) as usize;
            let p3_idx = ((addr >> 30) & 0x1FF) as usize;
            let p2_idx = ((addr >> 21) & 0x1FF) as usize;
            let p1_idx = ((addr >> 12) & 0x1FF) as usize;

            // if any level of the source doenst exist, there is nothing to do
            let Some(mut src_p3) = src_p4.from_previous_level(p4_idx, false) else { continue; };
            let Some(mut src_p2) = src_p3.from_previous_level(p3_idx, false) else { continue; };
            let Some(src_p1) = src_p2.from_previous_level(p2_idx, false) else { continue; };

            let entry = src_p1.get(p1_idx);
            let Some(info) = PageInfo::from_entry(entry) else { continue; };

            // all the level in the destination must exist here !
            let mut dst_p3 = dst_p4.from_previous_level(p4_idx, true).ok_or(())?;
            let mut dst_p2 = dst_p3.from_previous_level(p3_idx, true).ok_or(())?;
            let dst_p1 = dst_p2.from_previous_level(p2_idx, true).ok_or(())?;

            // if the page is writable or already marked as COW, we clear the RW bit and set the COW bit 
            let new_entry = if info.writable || info.cow {
                let cow_entry = (entry & !(1 << 1)) | (1 << 9);
                if info.writable {
                    unsafe {
                        core::ptr::write_volatile(src_p1.entries.add(p1_idx), cow_entry);
                    }
                    touched_cow = true;
                }
                cow_entry
            } else {
                // nothing to do, page already read only
                entry
            };

            // realloc the frame to increase the refcount
            super::physical::PHYSICAL_MEMORY_ALLOCATOR
            .lock()
            .realloc_page(info.phys);

            unsafe {
                core::ptr::write_volatile(dst_p1.entries.add(p1_idx), new_entry);
            }
        }
    }

    if touched_cow {
        crate::smp::send_broadcast_ipi(
            smp::IpiAction::TlbFlush {
                start: VirtAddr(start_page),
                pages: num_pages,
            },
            true,
        );
    }

    Ok(())
}

pub fn alloc_pages_in_pdbr(addr: VirtAddr, num_pages: u64, flags: u8) {
    let pml4_addr = unsafe { VirtAddr(crate::get_pdbr() + HHDM_OFFSET.load(Relaxed)) };

    alloc_pages(pml4_addr, addr, num_pages, flags);
}

pub fn dealloc_pages_in_pdbr(virt: VirtAddr, num_pages: u64) {
    let pml4_addr = unsafe { VirtAddr(crate::get_pdbr() + HHDM_OFFSET.load(Relaxed)) };

    dealloc_pages(pml4_addr, virt, num_pages as usize);
}

pub fn init(mem_map_entries: &[LimineMemMapEntry], executable_addr: LimineExecutableAddr) {

    let hhdm = crate::mm::HHDM_OFFSET.load(Ordering::Relaxed);

    let pml4_addr_phys = super::physical::PHYSICAL_MEMORY_ALLOCATOR.lock().alloc_page().expect("out of memory");
    let pml4_addr_virt = VirtAddr(pml4_addr_phys.0 + hhdm);

    // map section to hhdm
    for entry in mem_map_entries {
        if 
        [
            super::LIMINE_MEMMAP_USABLE, 
            super::LIMINE_MEMMAP_BOOTLOADER_RECLAIMABLE, 
            super::LIMINE_MEMMAP_EXECUTABLE_AND_MODULES, 
            super::LIMINE_MEMMAP_FRAMEBUFFER,
            super::_LIMINE_MEMMAP_ACPI_RECLAIMABLE,
        ].contains(&entry.etype) {

            let flags = if entry.etype == super::LIMINE_MEMMAP_FRAMEBUFFER {
                PAGE_PRESENT | PAGE_WRITABLE | PAGE_DISABLE_CACHE
            } else {
                PAGE_PRESENT | PAGE_WRITABLE
            };

            map_pages(
                pml4_addr_virt,
                VirtAddr(entry.base + hhdm), 
                PhyAddr(entry.base), 
                entry.length / 0x1000, 
                flags
            );
        }
    }

    // map kernel
    let length_non_writable = unsafe {
        (core::ptr::from_ref(&kernel_write_allowed_start) as u64 - core::ptr::from_ref(&kernel_start) as u64 + 0xFFF) / 0x1000
    };

    map_pages(
        pml4_addr_virt,
        VirtAddr(executable_addr.virtual_base), 
        PhyAddr(executable_addr.physical_base), 
        length_non_writable,
        PAGE_PRESENT | PAGE_GLOBAL
    );

    let length_writable = unsafe {
        (core::ptr::from_ref(&kernel_end) as u64 - core::ptr::from_ref(&kernel_write_allowed_start) as u64 + 0xFFF) / 0x1000
    };
    map_pages(
        pml4_addr_virt,
        VirtAddr(executable_addr.virtual_base + (length_non_writable * 0x1000)), 
        PhyAddr(executable_addr.physical_base + (length_non_writable * 0x1000)), 
        length_writable,
        PAGE_PRESENT | PAGE_WRITABLE | PAGE_GLOBAL
    );

    // giving 512 Gio of virt memory to vmalloc
    const VMALLOC_START: u64 = 0xFFFF_C000_0000_0000;
    const VMALLOC_END: u64 = 0xFFFF_C080_0000_0000;

    //map 3rd level for now its just 1 level which will cover the entire 512Gio addr space
    PageEntry::from(pml4_addr_virt).from_previous_level(384, true).unwrap();

    vmalloc::init(VirtAddr(VMALLOC_START), VirtAddr(VMALLOC_END));

    super::KERNEL_ADDR_SPACE.store(pml4_addr_phys.0, Relaxed);
    unsafe { crate::switch_pdbr(pml4_addr_phys.0) };

}

