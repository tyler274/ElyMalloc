//! Bounded Kani proofs and matching host tests for the `no_std` `Platform` /
//! `BackingMemory` layer, `StaticPagePool`, higher-half `page_map_key`, UEFI
//! slice alignment trimming, and SMP cross-CPU remote-free / `IrqGuard`
//! invariants (TYL-147).

use crate::layout::{self, PAGE_MAP_L1_BITS, PAGE_MAP_L2_BITS};
use crate::os::platform::{
    BackingMemory, MappedRegion, PlatformTlsSlot, SingleThreadTls, StaticPagePool, PROT_NONE,
    PROT_READ, PROT_WRITE,
};
use crate::SLICE_SHIFT;

/// Higher-half VA translation used by `KernelMemory::page_map_key`.
#[inline]
pub(crate) const fn higher_half_page_map_key(addr: usize, va_base: usize) -> usize {
    if va_base == 0 {
        addr
    } else {
        match addr.checked_sub(va_base) {
            Some(off) => off,
            None => usize::MAX,
        }
    }
}

/// Pure integer UEFI slice over-allocation and lead/trail trim calculation.
///
/// Given a 4 KiB-aligned `raw_phys` returned by `AllocatePages(total_pages)`
/// where `total_pages = need_pages + (align_pages - 1)`, returns
/// `Some((aligned_phys, lead_pages, trail_pages))`.
#[inline]
pub(crate) const fn uefi_slice_trim(
    raw_phys: u64,
    need_pages: usize,
    align_pages: usize,
) -> Option<(u64, usize, usize)> {
    const PAGE: u64 = 4096;
    if need_pages == 0 || align_pages == 0 || !align_pages.is_power_of_two() {
        return None;
    }
    if (raw_phys & (PAGE - 1)) != 0 {
        return None;
    }
    let align_bytes = match (align_pages as u64).checked_mul(PAGE) {
        Some(v) => v,
        None => return None,
    };
    let aligned = match raw_phys.checked_add(align_bytes - 1) {
        Some(v) => v & !(align_bytes - 1),
        None => return None,
    };
    let lead_pages = ((aligned - raw_phys) / PAGE) as usize;
    let extra_pages = align_pages - 1;
    if lead_pages > extra_pages {
        return None;
    }
    let trail_pages = extra_pages - lead_pages;
    Some((aligned, lead_pages, trail_pages))
}

/// Bounded model of nested `IrqGuard` save/restore discipline on a single CPU.
#[derive(Clone, Copy, Debug)]
struct IrqNestModel {
    irqs_enabled: bool,
    depth: u32,
}

impl IrqNestModel {
    const fn new(irqs_enabled: bool) -> Self {
        Self {
            irqs_enabled,
            depth: 0,
        }
    }

    fn save(&mut self) -> bool {
        let prev = self.irqs_enabled;
        self.irqs_enabled = false;
        self.depth += 1;
        prev
    }

    fn restore(&mut self, prev: bool) {
        assert!(self.depth > 0);
        self.depth -= 1;
        self.irqs_enabled = prev;
    }
}

/// Bounded cross-CPU page accounting model (`owner_cpu` vs `remote_cpu`).
#[derive(Clone, Copy, Debug)]
struct CrossCpuPageModel {
    owner_cpu: u8,
    capacity: u16,
    used: u16,
    local_free: u16,
    thread_free: u16,
}

impl CrossCpuPageModel {
    const fn new(owner_cpu: u8, capacity: u16) -> Self {
        Self {
            owner_cpu,
            capacity,
            used: 0,
            local_free: capacity,
            thread_free: 0,
        }
    }

    const fn inv(&self) -> bool {
        self.used >= self.thread_free
            && (self.used as u32) + (self.local_free as u32) == (self.capacity as u32)
    }

    fn alloc_on_owner(&mut self, cpu: u8) -> bool {
        assert_eq!(cpu, self.owner_cpu);
        if self.local_free == 0 {
            self.collect_remote();
        }
        if self.local_free == 0 {
            return false;
        }
        self.local_free -= 1;
        self.used += 1;
        true
    }

    fn free_from_cpu(&mut self, cpu: u8) -> bool {
        if self.used <= self.thread_free {
            return false;
        }
        if cpu == self.owner_cpu {
            self.used -= 1;
            self.local_free += 1;
        } else {
            self.thread_free += 1;
        }
        true
    }

    fn collect_remote(&mut self) {
        let n = self.thread_free;
        self.used -= n;
        self.local_free += n;
        self.thread_free = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static VERIFY_POOL: StaticPagePool<4, 4096> = StaticPagePool::new();

    struct VerifyBacking;

    unsafe impl BackingMemory for VerifyBacking {
        const MIN_PAGE_SIZE: usize = 4096;
        const DEFAULT_VA_BITS: usize = 47;
        const SUPPORTS_GUARD_PAGES: bool = true;

        unsafe fn alloc_anon(size: usize) -> *mut u8 {
            VERIFY_POOL.alloc_aligned(size, 4096, PROT_READ | PROT_WRITE)
        }

        unsafe fn alloc_aligned(
            size: usize,
            align: usize,
            prot: i32,
            _extra_flags: i32,
        ) -> *mut u8 {
            VERIFY_POOL.alloc_aligned(size, align, prot)
        }

        unsafe fn free_pages(ptr: *mut u8, size: usize, _committed: bool) {
            VERIFY_POOL.free_pages(ptr, size);
        }

        unsafe fn protect(ptr: *mut u8, size: usize) -> bool {
            VERIFY_POOL.set_prot(ptr, size, PROT_NONE)
        }

        unsafe fn unprotect(ptr: *mut u8, size: usize) -> bool {
            VERIFY_POOL.set_prot(ptr, size, PROT_READ | PROT_WRITE)
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn higher_half_page_map_key_injective_fixed() {
        const BASE: usize = 0xFFFF_8000_0000_0000;
        const L1_LIMIT: usize = 1usize << PAGE_MAP_L1_BITS;

        let a = 0xFFFF_8000_0010_0000usize;
        let b = 0xFFFF_FFFF_8010_0000usize;
        let ka = higher_half_page_map_key(a, BASE);
        let kb = higher_half_page_map_key(b, BASE);
        assert_ne!(ka, kb);
        let (l1a, _) = layout::page_map_split(ka, SLICE_SHIFT, PAGE_MAP_L2_BITS);
        let (l1b, _) = layout::page_map_split(kb, SLICE_SHIFT, PAGE_MAP_L2_BITS);
        assert!(l1a < L1_LIMIT && l1b < L1_LIMIT);

        let foreign = higher_half_page_map_key(0x0000_7FFF_FFFF_F000usize, BASE);
        let (l1f, _) = layout::page_map_split(foreign, SLICE_SHIFT, PAGE_MAP_L2_BITS);
        assert!(l1f >= L1_LIMIT);
    }

    #[test]
    fn uefi_slice_trim_exact_accounting_fixed() {
        for raw_page in 1u64..64 {
            let raw = raw_page * 4096;
            for (need, align) in [(1usize, 1usize), (16, 16), (128, 16)] {
                let (aligned, lead, trail) = uefi_slice_trim(raw, need, align).unwrap();
                let align_bytes = (align as u64) * 4096;
                assert_eq!(aligned % align_bytes, 0);
                assert!(aligned >= raw);
                assert_eq!(lead + need + trail, need + (align - 1));
                assert_eq!(raw + (lead as u64) * 4096, aligned);
            }
        }
    }

    #[test]
    fn static_pool_and_mapped_region_contract_fixed() {
        assert_eq!(
            core::mem::size_of::<MappedRegion<VerifyBacking>>(),
            core::mem::size_of::<crate::os::Mapping>()
        );
        let p;
        {
            let m = MappedRegion::<VerifyBacking>::anon(4096).unwrap();
            p = m.as_ptr();
            assert!(VERIFY_POOL.contains(p));
            assert_eq!(p.addr() & 4095, 0);
            assert_eq!(VERIFY_POOL.page_prot(p), Some(PROT_READ | PROT_WRITE));
            unsafe {
                assert!(VerifyBacking::protect(p, 4096));
                assert_eq!(VERIFY_POOL.page_prot(p), Some(PROT_NONE));
                assert!(VerifyBacking::unprotect(p, 4096));
                assert_eq!(VERIFY_POOL.page_prot(p), Some(PROT_READ | PROT_WRITE));
            }
        }
        assert_eq!(VERIFY_POOL.page_prot(p), None);
        assert!(MappedRegion::<VerifyBacking>::anon(5 * 4096).is_none());

        let tls: PlatformTlsSlot<SingleThreadTls> = PlatformTlsSlot::new();
        assert!(tls.is_ready());
    }

    #[test]
    fn irq_nesting_and_cross_cpu_remote_free_fixed() {
        for initial in [false, true] {
            let mut irq = IrqNestModel::new(initial);
            let f1 = irq.save();
            assert!(!irq.irqs_enabled);
            let f2 = irq.save();
            assert!(!irq.irqs_enabled);
            irq.restore(f2);
            assert!(!irq.irqs_enabled);
            irq.restore(f1);
            assert_eq!(irq.irqs_enabled, initial);
            assert_eq!(irq.depth, 0);
        }

        let mut pg = CrossCpuPageModel::new(0, 8);
        assert!(pg.inv());
        for _ in 0..8 {
            assert!(pg.alloc_on_owner(0));
            assert!(pg.inv());
        }
        assert!(!pg.alloc_on_owner(0));
        for _ in 0..5 {
            assert!(pg.free_from_cpu(1));
            assert!(pg.inv());
        }
        assert!(pg.alloc_on_owner(0));
        assert_eq!(pg.thread_free, 0);
        assert_eq!(pg.used, 4);
        assert!(pg.inv());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[cfg(target_pointer_width = "64")]
    #[kani::proof]
    fn higher_half_page_map_key_injective_and_rejects_lower_half() {
        const BASE: usize = 0xFFFF_8000_0000_0000;
        const L1_LIMIT: usize = 1usize << PAGE_MAP_L1_BITS;

        let a: usize = kani::any();
        let b: usize = kani::any();
        let ka = higher_half_page_map_key(a, BASE);
        let kb = higher_half_page_map_key(b, BASE);

        if a >= BASE && b >= BASE {
            if a != b {
                assert_ne!(ka, kb);
            }
            let (l1a, _) = layout::page_map_split(ka, SLICE_SHIFT, PAGE_MAP_L2_BITS);
            let (l1b, _) = layout::page_map_split(kb, SLICE_SHIFT, PAGE_MAP_L2_BITS);
            assert!(l1a < L1_LIMIT);
            assert!(l1b < L1_LIMIT);
        } else if a < BASE {
            let (l1a, _) = layout::page_map_split(ka, SLICE_SHIFT, PAGE_MAP_L2_BITS);
            assert!(l1a >= L1_LIMIT);
        }
    }

    #[kani::proof]
    fn uefi_slice_trim_exact_accounting() {
        let raw_page: u64 = kani::any();
        kani::assume(raw_page >= 1 && raw_page < (1u64 << 35));
        let raw_phys = raw_page * 4096;

        let need_sel: u8 = kani::any();
        let need_pages = match need_sel & 3 {
            0 => 1usize,
            1 => 16usize,
            2 => 64usize,
            _ => 128usize,
        };
        let align_pages = if (need_sel & 4) == 0 { 1usize } else { 16usize };

        let (aligned, lead, trail) = uefi_slice_trim(raw_phys, need_pages, align_pages).unwrap();
        let align_bytes = (align_pages as u64) * 4096;
        assert_eq!(aligned % align_bytes, 0);
        assert!(aligned >= raw_phys);
        assert_eq!(raw_phys + (lead as u64) * 4096, aligned);
        assert_eq!(lead + need_pages + trail, need_pages + (align_pages - 1));
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn static_page_pool_align_bounds_and_protect() {
        let pool: StaticPagePool<2, 4096> = StaticPagePool::new();
        let pages: usize = kani::any();
        kani::assume(pages >= 1 && pages <= 3);
        let size = pages * 4096;

        // Allocate with PROT_NONE first so CBMC avoids unrolling symbolic write_bytes
        // while verifying alignment, bounds, OOM, protect/unprotect, and free reuse.
        let p = pool.alloc_aligned(size, 4096, PROT_NONE);
        if pages > 2 {
            assert!(p.is_null());
            return;
        }
        assert!(!p.is_null());
        assert!(pool.contains(p));
        assert_eq!(p.addr() & 4095, 0);
        assert_eq!(pool.page_prot(p), Some(PROT_NONE));

        unsafe {
            assert!(pool.set_prot(p, 4096, PROT_READ | PROT_WRITE));
            assert_eq!(pool.page_prot(p), Some(PROT_READ | PROT_WRITE));
            assert!(pool.set_prot(p, 4096, PROT_NONE));
            assert_eq!(pool.page_prot(p), Some(PROT_NONE));
            pool.free_pages(p, size);
            assert_eq!(pool.page_prot(p), None);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn platform_mapped_region_and_tls_contract() {
        use crate::os;
        let m = MappedRegion::<os::HostMemory>::anon(4096).unwrap();
        let p = m.as_ptr();
        assert_eq!(p.addr() % os::HostMemory::MIN_PAGE_SIZE, 0);
        assert_eq!(
            os::region_prot(p as *const u8),
            Some(PROT_READ | PROT_WRITE)
        );
        unsafe {
            assert!(os::HostMemory::protect(p, 4096));
            assert_eq!(os::region_prot(p as *const u8), Some(PROT_NONE));
            assert!(os::HostMemory::unprotect(p, 4096));
            assert_eq!(
                os::region_prot(p as *const u8),
                Some(PROT_READ | PROT_WRITE)
            );
        }
        drop(m);
        assert_eq!(os::region_prot(p as *const u8), None);

        let tls: PlatformTlsSlot<SingleThreadTls> = PlatformTlsSlot::new();
        assert!(tls.is_ready());
        let mut x: usize = 0x147;
        unsafe {
            tls.set((&raw mut x).cast());
            assert_eq!(tls.get(), (&raw mut x).cast());
            tls.set(core::ptr::null_mut());
            assert!(tls.get().is_null());
        }
    }

    #[kani::proof]
    fn irq_guard_nesting_preserves_initial_state() {
        let initial: bool = kani::any();
        let mut irq = IrqNestModel::new(initial);
        let f1 = irq.save();
        assert!(!irq.irqs_enabled);
        let f2 = irq.save();
        assert!(!irq.irqs_enabled);
        irq.restore(f2);
        assert!(!irq.irqs_enabled);
        irq.restore(f1);
        assert_eq!(irq.irqs_enabled, initial);
        assert_eq!(irq.depth, 0);
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn cross_cpu_remote_free_preserves_page_invariant() {
        let cap: u16 = kani::any();
        kani::assume(cap >= 1 && cap <= 8);
        let mut pg = CrossCpuPageModel::new(0, cap);
        assert!(pg.inv());

        let mut step = 0u8;
        while step < 6 {
            let op: u8 = kani::any();
            match op & 3 {
                0 => {
                    let _ = pg.alloc_on_owner(0);
                }
                1 => {
                    let _ = pg.free_from_cpu(0);
                }
                2 => {
                    let _ = pg.free_from_cpu(1);
                }
                _ => {
                    pg.collect_remote();
                }
            }
            assert!(pg.inv());
            step += 1;
        }
    }
}
