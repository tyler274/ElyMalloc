//! UEFI Boot Services platform backend (`--features uefi`).
//!
//! Targets `x86_64-unknown-uefi` and `aarch64-unknown-uefi` with zero external
//! crate dependencies (`core`-only, UEFI 2.10 `extern "efiapi"` ABI).
//!
//! # Design
//! - **64 KiB-aligned slices**: allocates `EFI_LOADER_DATA` pages via
//!   `BootServices::AllocatePages` and immediately trims leading and trailing
//!   4 KiB pages via `BootServices::FreePages`, matching ElyMalloc's
//!   `SLICE_SIZE` alignment requirement without wasting RAM.
//! - **Single-threaded UEFI model**: uses [`SingleThreadTls`] (`HAS_THREADS = false`,
//!   `thread_id() = 1`).
//! - **Entropy seeding**: queries `EFI_RNG_PROTOCOL` when present and always
//!   mixes hardware entropy (`RDRAND` + `RDTSC` on `x86_64`, `CNTVCT_EL0` on
//!   `aarch64`) into the allocator PRNG for encoded free-lists and canaries.
//! - **Optional hardware guard pages**: locates `EFI_MEMORY_ATTRIBUTE_PROTOCOL`
//!   and applies `EFI_MEMORY_RP | EFI_MEMORY_XP` on guard pages (falling back
//!   to `EFI_MEMORY_RP` or graceful software-only degradation if unsupported).
//! - **`ExitBootServices` boundary**: calling [`exit_boot_services`] atomically
//!   severs all Boot Services and protocol pointers so no firmware call is ever
//!   issued after OS handoff; existing `LOADER_DATA` pages remain valid.

use super::mix_rng;
use super::platform::{BackingMemory, Platform, SingleThreadTls, PROT_NONE, PROT_READ, PROT_WRITE};
use crate::align_up;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};

/// UEFI architectural page size (4 KiB on both `x86_64` and `aarch64`).
pub const UEFI_PAGE_SIZE: usize = 4096;

/// `EFI_SUCCESS` status code.
pub const EFI_SUCCESS: usize = 0;

/// `EFI_ALLOCATE_TYPE::AllocateAnyPages`.
pub const ALLOCATE_ANY_PAGES: u32 = 0;
/// `EFI_ALLOCATE_TYPE::AllocateMaxAddress`.
pub const ALLOCATE_MAX_ADDRESS: u32 = 1;

/// `EFI_MEMORY_TYPE::EfiLoaderData` (persists across `ExitBootServices`).
pub const EFI_LOADER_DATA: u32 = 2;

/// `EFI_MEMORY_RP`: read-protected (faults on read/write).
pub const EFI_MEMORY_RP: u64 = 0x0000_0000_0000_2000;
/// `EFI_MEMORY_XP`: execute-protected (NX).
pub const EFI_MEMORY_XP: u64 = 0x0000_0000_0000_4000;
/// `EFI_MEMORY_RO`: read-only.
pub const EFI_MEMORY_RO: u64 = 0x0000_0000_0002_0000;

/// `"IBI SYST"` signature of `EFI_SYSTEM_TABLE`.
pub const EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
/// `"BOOTSERV"` signature of `EFI_BOOT_SERVICES`.
pub const EFI_BOOT_SERVICES_SIGNATURE: u64 = 0x5652_4553_544F_4F42;

/// `EFI_GUID` (UEFI 2.10 Appendix A).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EfiGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `EFI_RNG_PROTOCOL_GUID` (`3152BCA5-EADE-433D-862E-C01CDC291F44`).
pub const EFI_RNG_PROTOCOL_GUID: EfiGuid = EfiGuid {
    data1: 0x3152_bca5,
    data2: 0xeade,
    data3: 0x433d,
    data4: [0x86, 0x2e, 0xc0, 0x1c, 0xdc, 0x29, 0x1f, 0x44],
};

/// `EFI_MEMORY_ATTRIBUTE_PROTOCOL_GUID` (`F4560CF6-40EC-4B4A-A192-BF1D57D0B189`).
pub const EFI_MEMORY_ATTRIBUTE_PROTOCOL_GUID: EfiGuid = EfiGuid {
    data1: 0xf456_0cf6,
    data2: 0x40ec,
    data3: 0x4b4a,
    data4: [0xa1, 0x92, 0xbf, 0x1d, 0x57, 0xd0, 0xb1, 0x89],
};

/// `EFI_TABLE_HEADER` (UEFI 2.10 §4.2).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EfiTableHeader {
    pub signature: u64,
    pub revision: u32,
    pub header_size: u32,
    pub crc32: u32,
    pub reserved: u32,
}

/// `EFI_BOOT_SERVICES::AllocatePages` signature.
pub type AllocatePagesFn = unsafe extern "efiapi" fn(
    alloc_type: u32,
    memory_type: u32,
    pages: usize,
    memory: *mut u64,
) -> usize;
/// `EFI_BOOT_SERVICES::FreePages` signature.
pub type FreePagesFn = unsafe extern "efiapi" fn(memory: u64, pages: usize) -> usize;
/// `EFI_BOOT_SERVICES::LocateProtocol` signature.
pub type LocateProtocolFn = unsafe extern "efiapi" fn(
    protocol: *mut EfiGuid,
    registration: *mut c_void,
    interface: *mut *mut c_void,
) -> usize;

/// `EFI_BOOT_SERVICES` table (UEFI 2.10 §4.4).
///
/// Uncalled slots are stored as opaque `*const c_void` pointers so every offset
/// matches the UEFI 2.10 specification verbatim.
#[repr(C)]
pub struct EfiBootServices {
    pub hdr: EfiTableHeader,
    pub raise_tpl: *const c_void,
    pub restore_tpl: *const c_void,
    pub allocate_pages: AllocatePagesFn,
    pub free_pages: FreePagesFn,
    pub get_memory_map: *const c_void,
    pub allocate_pool: *const c_void,
    pub free_pool: *const c_void,
    pub create_event: *const c_void,
    pub set_timer: *const c_void,
    pub wait_for_event: *const c_void,
    pub signal_event: *const c_void,
    pub close_event: *const c_void,
    pub check_event: *const c_void,
    pub install_protocol_interface: *const c_void,
    pub reinstall_protocol_interface: *const c_void,
    pub uninstall_protocol_interface: *const c_void,
    pub handle_protocol: *const c_void,
    pub reserved: *mut c_void,
    pub register_protocol_notify: *const c_void,
    pub locate_handle: *const c_void,
    pub locate_device_path: *const c_void,
    pub install_configuration_table: *const c_void,
    pub load_image: *const c_void,
    pub start_image: *const c_void,
    pub exit: *const c_void,
    pub unload_image: *const c_void,
    pub exit_boot_services: *const c_void,
    pub get_next_monotonic_count: *const c_void,
    pub stall: *const c_void,
    pub set_watchdog_timer: *const c_void,
    pub connect_controller: *const c_void,
    pub disconnect_controller: *const c_void,
    pub open_protocol: *const c_void,
    pub close_protocol: *const c_void,
    pub open_protocol_information: *const c_void,
    pub protocols_per_handle: *const c_void,
    pub locate_handle_buffer: *const c_void,
    pub locate_protocol: LocateProtocolFn,
}

/// `EFI_SYSTEM_TABLE` (UEFI 2.10 §4.3).
#[repr(C)]
pub struct EfiSystemTable {
    pub hdr: EfiTableHeader,
    pub firmware_vendor: *mut u16,
    pub firmware_revision: u32,
    pub console_in_handle: *mut c_void,
    pub con_in: *mut c_void,
    pub console_out_handle: *mut c_void,
    pub con_out: *mut c_void,
    pub standard_error_handle: *mut c_void,
    pub std_err: *mut c_void,
    pub runtime_services: *mut c_void,
    pub boot_services: *mut EfiBootServices,
    pub number_of_table_entries: usize,
    pub configuration_table: *mut c_void,
}

/// `EFI_RNG_PROTOCOL` (UEFI 2.10 §37.5).
#[repr(C)]
pub struct EfiRngProtocol {
    pub get_info: unsafe extern "efiapi" fn(
        this: *mut EfiRngProtocol,
        algorithm_list_size: *mut usize,
        algorithm_list: *mut EfiGuid,
    ) -> usize,
    pub get_rng: unsafe extern "efiapi" fn(
        this: *mut EfiRngProtocol,
        algorithm: *mut EfiGuid,
        value_len: usize,
        value: *mut u8,
    ) -> usize,
}

/// `EFI_MEMORY_ATTRIBUTE_PROTOCOL` (UEFI 2.10 §12.11).
#[repr(C)]
pub struct EfiMemoryAttributeProtocol {
    pub get_memory_attributes: unsafe extern "efiapi" fn(
        this: *mut EfiMemoryAttributeProtocol,
        base_address: u64,
        length: u64,
        attributes: *mut u64,
    ) -> usize,
    pub set_memory_attributes: unsafe extern "efiapi" fn(
        this: *mut EfiMemoryAttributeProtocol,
        base_address: u64,
        length: u64,
        attributes: u64,
    ) -> usize,
    pub clear_memory_attributes: unsafe extern "efiapi" fn(
        this: *mut EfiMemoryAttributeProtocol,
        base_address: u64,
        length: u64,
        attributes: u64,
    ) -> usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<EfiTableHeader>() == 24);
    assert!(core::mem::offset_of!(EfiSystemTable, boot_services) == 96);
    assert!(core::mem::offset_of!(EfiBootServices, allocate_pages) == 40);
    assert!(core::mem::offset_of!(EfiBootServices, free_pages) == 48);
    assert!(core::mem::offset_of!(EfiBootServices, locate_protocol) == 320);
};

static BOOT_SERVICES: AtomicPtr<EfiBootServices> = AtomicPtr::new(ptr::null_mut());
static MEM_ATTR_PROTO: AtomicPtr<EfiMemoryAttributeProtocol> = AtomicPtr::new(ptr::null_mut());
static BOOT_SERVICES_EXITED: AtomicBool = AtomicBool::new(false);
static GUARD_PAGES_AVAILABLE: AtomicBool = AtomicBool::new(false);
static ERRNO: AtomicI32 = AtomicI32::new(0);
static VA_LIMIT: AtomicUsize = AtomicUsize::new((1usize << 47) - 1);

/// Initialize the UEFI backend from a raw `EFI_SYSTEM_TABLE*` pointer.
///
/// Validates both table signatures, locates optional
/// `EFI_MEMORY_ATTRIBUTE_PROTOCOL`, seeds the allocator PRNG from
/// `EFI_RNG_PROTOCOL` + hardware entropy, and prepares `AllocatePages` /
/// `FreePages` backing.
///
/// # Safety
/// `system_table` must point to a valid, live `EFI_SYSTEM_TABLE` prior to
/// `ExitBootServices`.
pub unsafe fn init_from_system_table(system_table: *const c_void) -> bool {
    if system_table.is_null() {
        return false;
    }
    let st = system_table.cast::<EfiSystemTable>();
    let sig = ptr::read(&raw const (*st).hdr.signature);
    if sig != EFI_SYSTEM_TABLE_SIGNATURE {
        return false;
    }
    let bs = ptr::read(&raw const (*st).boot_services);
    init_from_boot_services(bs)
}

/// Initialize the UEFI backend directly from an `EFI_BOOT_SERVICES*` pointer.
///
/// # Safety
/// `boot_services` must point to a valid, live `EFI_BOOT_SERVICES` table prior
/// to `ExitBootServices`.
pub unsafe fn init_from_boot_services(boot_services: *mut EfiBootServices) -> bool {
    if boot_services.is_null() {
        return false;
    }
    let sig = ptr::read(&raw const (*boot_services).hdr.signature);
    if sig != EFI_BOOT_SERVICES_SIGNATURE {
        return false;
    }

    BOOT_SERVICES_EXITED.store(false, Ordering::SeqCst);
    BOOT_SERVICES.store(boot_services, Ordering::Release);
    set_va_bits(UefiMemory::DEFAULT_VA_BITS);

    // Optional EFI_MEMORY_ATTRIBUTE_PROTOCOL for hardware guard pages.
    let mut attr_guid = EFI_MEMORY_ATTRIBUTE_PROTOCOL_GUID;
    let mut attr_iface: *mut c_void = ptr::null_mut();
    let status = (ptr::read(&raw const (*boot_services).locate_protocol))(
        &raw mut attr_guid,
        ptr::null_mut(),
        &raw mut attr_iface,
    );
    if status == EFI_SUCCESS && !attr_iface.is_null() {
        MEM_ATTR_PROTO.store(
            attr_iface.cast::<EfiMemoryAttributeProtocol>(),
            Ordering::Release,
        );
        GUARD_PAGES_AVAILABLE.store(true, Ordering::Release);
    } else {
        MEM_ATTR_PROTO.store(ptr::null_mut(), Ordering::Release);
        GUARD_PAGES_AVAILABLE.store(false, Ordering::Release);
    }

    // Seed PRNG for encoded free-lists and trailing canaries.
    mix_rng(collect_entropy(Some(boot_services)));
    true
}

/// Seal the `ExitBootServices` boundary.
///
/// Must be called immediately before (or upon) `BootServices::ExitBootServices`.
/// Clears all Boot Services and protocol pointers atomically so the allocator
/// will never issue any firmware call after handoff. Previously allocated
/// `EFI_LOADER_DATA` pages remain valid and usable.
pub fn exit_boot_services() {
    BOOT_SERVICES_EXITED.store(true, Ordering::SeqCst);
    BOOT_SERVICES.store(ptr::null_mut(), Ordering::SeqCst);
    MEM_ATTR_PROTO.store(ptr::null_mut(), Ordering::SeqCst);
    GUARD_PAGES_AVAILABLE.store(false, Ordering::SeqCst);
}

/// True while UEFI Boot Services are registered and `exit_boot_services` has
/// not been called.
#[inline]
pub fn is_boot_services_active() -> bool {
    !BOOT_SERVICES_EXITED.load(Ordering::Acquire)
        && !BOOT_SERVICES.load(Ordering::Acquire).is_null()
}

/// True if `EFI_MEMORY_ATTRIBUTE_PROTOCOL` was located and is currently active.
#[inline]
pub fn has_memory_attribute_protocol() -> bool {
    is_boot_services_active()
        && GUARD_PAGES_AVAILABLE.load(Ordering::Acquire)
        && !MEM_ATTR_PROTO.load(Ordering::Acquire).is_null()
}

/// Read the UEFI errno cell.
#[inline]
pub fn last_errno() -> i32 {
    ERRNO.load(Ordering::Relaxed)
}

#[inline]
fn active_boot_services() -> Option<*mut EfiBootServices> {
    if BOOT_SERVICES_EXITED.load(Ordering::Acquire) {
        return None;
    }
    let bs = BOOT_SERVICES.load(Ordering::Acquire);
    if bs.is_null() {
        None
    } else {
        Some(bs)
    }
}

#[inline]
fn active_mem_attr() -> Option<*mut EfiMemoryAttributeProtocol> {
    if BOOT_SERVICES_EXITED.load(Ordering::Acquire)
        || !GUARD_PAGES_AVAILABLE.load(Ordering::Acquire)
    {
        return None;
    }
    let proto = MEM_ATTR_PROTO.load(Ordering::Acquire);
    if proto.is_null() {
        None
    } else {
        Some(proto)
    }
}

fn set_va_bits(bits: usize) {
    if bits == 0 || bits >= usize::BITS as usize {
        VA_LIMIT.store(usize::MAX, Ordering::Release);
    } else {
        VA_LIMIT.store((1usize << bits) - 1, Ordering::Release);
    }
}

#[inline]
fn align_up_u64(x: u64, align: u64) -> Option<u64> {
    debug_assert!(align.is_power_of_two());
    x.checked_add(align - 1).map(|v| v & !(align - 1))
}

#[inline]
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Query `EFI_RNG_PROTOCOL` (when Boot Services are active) and mix with
/// architecture-specific hardware entropy (`RDRAND`+`RDTSC` on `x86_64`,
/// `CNTVCT_EL0` on `aarch64`).
pub fn entropy_seed() -> u64 {
    unsafe { collect_entropy(active_boot_services()) }
}

unsafe fn collect_entropy(bs: Option<*mut EfiBootServices>) -> u64 {
    let mut seed: u64 = 0xA076_1D64_78BD_642F ^ (UEFI_PAGE_SIZE as u64);

    // 1. Try UEFI EFI_RNG_PROTOCOL first.
    if let Some(bs) = bs {
        let mut rng_guid = EFI_RNG_PROTOCOL_GUID;
        let mut rng_iface: *mut c_void = ptr::null_mut();
        let status = (ptr::read(&raw const (*bs).locate_protocol))(
            &raw mut rng_guid,
            ptr::null_mut(),
            &raw mut rng_iface,
        );
        if status == EFI_SUCCESS && !rng_iface.is_null() {
            let rng = rng_iface.cast::<EfiRngProtocol>();
            let mut buf = [0u8; 8];
            let rstatus = (ptr::read(&raw const (*rng).get_rng))(
                rng,
                ptr::null_mut(),
                buf.len(),
                buf.as_mut_ptr(),
            );
            if rstatus == EFI_SUCCESS {
                seed ^= u64::from_le_bytes(buf);
            }
        }
    }

    // 2. Hardware entropy fallback / whitening.
    seed ^= hw_entropy();
    // Mix stack address so even deterministic emulators get distinct non-zero state.
    seed ^= (&raw const seed).addr() as u64;
    let mixed = splitmix64(seed);
    if mixed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        mixed
    }
}

fn hw_entropy() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let mut acc: u64 = 0;
        // CPUID leaf 1 ECX bit 30 indicates RDRAND support (integer-only, no SSE).
        let leaf1 = core::arch::x86_64::__cpuid(1);
        if (leaf1.ecx & (1 << 30)) != 0 {
            let mut tries = 0u32;
            while tries < 10 {
                let val: u64;
                let ok: u8;
                unsafe {
                    core::arch::asm!(
                        "rdrand {val}",
                        "setc {ok}",
                        val = out(reg) val,
                        ok = out(reg_byte) ok,
                        options(nomem, nostack),
                    );
                }
                if ok != 0 {
                    acc ^= val;
                    break;
                }
                tries += 1;
            }
        }
        // Always mix RDTSC as fallback / whitening.
        let lo: u32;
        let hi: u32;
        unsafe {
            core::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nomem, nostack, preserves_flags),
            );
        }
        let tsc = ((hi as u64) << 32) | (lo as u64);
        acc ^ tsc
    }
    #[cfg(target_arch = "aarch64")]
    {
        let cntvct: u64;
        unsafe {
            core::arch::asm!(
                "mrs {cnt}, cntvct_el0",
                cnt = out(reg) cntvct,
                options(nomem, nostack, preserves_flags),
            );
        }
        cntvct
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        0
    }
}

unsafe fn uefi_alloc_raw(bs: *mut EfiBootServices, pages: usize) -> Option<u64> {
    let alloc_fn = ptr::read(&raw const (*bs).allocate_pages);
    let free_fn = ptr::read(&raw const (*bs).free_pages);
    let limit = VA_LIMIT.load(Ordering::Acquire) as u64;
    let byte_len = (pages as u64).checked_mul(UEFI_PAGE_SIZE as u64)?;

    let mut phys: u64 = 0;
    let status = alloc_fn(ALLOCATE_ANY_PAGES, EFI_LOADER_DATA, pages, &raw mut phys);
    if status == EFI_SUCCESS && phys != 0 {
        let last = phys.saturating_add(byte_len.saturating_sub(1));
        if phys <= limit && last <= limit {
            return Some(phys);
        }
        // Outside 47-bit page-map range: release and retry below VA_LIMIT.
        let _ = free_fn(phys, pages);
    }

    let mut max_addr = limit;
    let status = alloc_fn(
        ALLOCATE_MAX_ADDRESS,
        EFI_LOADER_DATA,
        pages,
        &raw mut max_addr,
    );
    if status == EFI_SUCCESS && max_addr != 0 {
        let last = max_addr.saturating_add(byte_len.saturating_sub(1));
        if max_addr <= limit && last <= limit {
            return Some(max_addr);
        }
        let _ = free_fn(max_addr, pages);
    }
    None
}

unsafe fn set_guard_attrs(p: *mut u8, size: usize, protect: bool) -> bool {
    let Some(proto) = active_mem_attr() else {
        return true;
    };
    let ps = UEFI_PAGE_SIZE;
    let start = p.addr();
    let end = start.saturating_add(size);
    let aligned_start = start & !(ps - 1);
    let aligned_end = align_up(end, ps);
    let len = aligned_end.saturating_sub(aligned_start) as u64;
    if len == 0 {
        return true;
    }
    let addr = aligned_start as u64;

    if protect {
        let set_fn = ptr::read(&raw const (*proto).set_memory_attributes);
        let st = set_fn(proto, addr, len, EFI_MEMORY_RP | EFI_MEMORY_XP);
        if st == EFI_SUCCESS {
            return true;
        }
        // Some firmware builds reject combined RP|XP; fall back to RP-only.
        let st_rp = set_fn(proto, addr, len, EFI_MEMORY_RP);
        if st_rp == EFI_SUCCESS {
            return true;
        }
        // Graceful fallback: degrade without aborting allocations.
        true
    } else {
        let clear_fn = ptr::read(&raw const (*proto).clear_memory_attributes);
        let st = clear_fn(proto, addr, len, EFI_MEMORY_RP | EFI_MEMORY_XP);
        if st == EFI_SUCCESS {
            return true;
        }
        let _ = clear_fn(proto, addr, len, EFI_MEMORY_RP);
        true
    }
}

/// Zero-sized UEFI Boot Services [`BackingMemory`] implementation.
pub struct UefiMemory;

unsafe impl BackingMemory for UefiMemory {
    const MIN_PAGE_SIZE: usize = UEFI_PAGE_SIZE;
    const DEFAULT_VA_BITS: usize = 47;
    const MAP_NORESERVE_FLAG: i32 = 0;
    const SUPPORTS_GUARD_PAGES: bool = true;
    const SUPPORTS_RESET: bool = false;
    const SUPPORTS_DECOMMIT: bool = false;

    #[inline]
    fn page_size() -> usize {
        UEFI_PAGE_SIZE
    }

    #[inline]
    fn va_bits() -> usize {
        Self::DEFAULT_VA_BITS
    }

    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        Self::alloc_aligned(size, UEFI_PAGE_SIZE, PROT_READ | PROT_WRITE, 0)
    }

    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, _extra_flags: i32) -> *mut u8 {
        if size == 0 || align == 0 || !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let Some(bs) = active_boot_services() else {
            return ptr::null_mut();
        };

        let size = align_up(size, UEFI_PAGE_SIZE);
        let align = align.max(UEFI_PAGE_SIZE);
        let need_pages = size / UEFI_PAGE_SIZE;
        if need_pages == 0 {
            return ptr::null_mut();
        }

        let aligned_phys = if align <= UEFI_PAGE_SIZE {
            match uefi_alloc_raw(bs, need_pages) {
                Some(p) => p,
                None => return ptr::null_mut(),
            }
        } else {
            let align_pages = align / UEFI_PAGE_SIZE;
            let extra_pages = align_pages - 1;
            let Some(total_pages) = need_pages.checked_add(extra_pages) else {
                return ptr::null_mut();
            };
            let Some(raw_phys) = uefi_alloc_raw(bs, total_pages) else {
                return ptr::null_mut();
            };
            let Some(aligned) = align_up_u64(raw_phys, align as u64) else {
                let free_fn = ptr::read(&raw const (*bs).free_pages);
                let _ = free_fn(raw_phys, total_pages);
                return ptr::null_mut();
            };
            let lead_pages = ((aligned - raw_phys) / (UEFI_PAGE_SIZE as u64)) as usize;
            let trail_pages = extra_pages.saturating_sub(lead_pages);
            let free_fn = ptr::read(&raw const (*bs).free_pages);
            if lead_pages > 0 {
                let _ = free_fn(raw_phys, lead_pages);
            }
            if trail_pages > 0 {
                let trail_addr = aligned.wrapping_add(size as u64);
                let _ = free_fn(trail_addr, trail_pages);
            }
            aligned
        };

        let ptr = ptr::with_exposed_provenance_mut::<u8>(aligned_phys as usize);
        let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;
        if committed {
            // UEFI AllocatePages returns uninitialized memory; ElyMalloc's
            // page map and metadata bumps require zeroed anonymous pages.
            ptr::write_bytes(ptr, 0, size);
        } else if prot == PROT_NONE {
            let _ = set_guard_attrs(ptr, size, true);
        }
        crate::stats::mmap_map(size, committed);
        ptr
    }

    unsafe fn free_pages(p: *mut u8, size: usize, committed: bool) {
        if p.is_null() || size == 0 {
            return;
        }
        crate::stats::mmap_unmap(size, committed);
        let Some(bs) = active_boot_services() else {
            // Post-ExitBootServices: never invoke firmware FreePages.
            return;
        };
        let aligned_size = align_up(size, UEFI_PAGE_SIZE);
        if !committed {
            // Clear RP/XP before handing uncommitted/guarded pages back to firmware.
            let _ = set_guard_attrs(p, aligned_size, false);
        }
        let pages = aligned_size / UEFI_PAGE_SIZE;
        let free_fn = ptr::read(&raw const (*bs).free_pages);
        let _ = free_fn(p.addr() as u64, pages);
    }

    unsafe fn protect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        set_guard_attrs(p, size, true)
    }

    unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        set_guard_attrs(p, size, false)
    }

    unsafe fn commit(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        let ok = Self::unprotect(p, size);
        if ok && is_boot_services_active() {
            ptr::write_bytes(p, 0, align_up(size, UEFI_PAGE_SIZE));
        }
        ok
    }
}

/// Zero-sized UEFI [`Platform`] implementation.
pub struct UefiPlatform;

unsafe impl Platform for UefiPlatform {
    type Memory = UefiMemory;
    type Tls = SingleThreadTls;

    const HAS_THREADS: bool = false;
    const HAS_FORK: bool = false;
    const HAS_ENV: bool = false;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        set_va_bits(UefiMemory::va_bits());
        mix_rng(entropy_seed());
    }

    #[inline]
    fn thread_id() -> u32 {
        1
    }

    fn abort() -> ! {
        hardware_trap()
    }

    #[inline]
    fn set_errno(err: i32) {
        ERRNO.store(err, Ordering::Relaxed);
    }
}

fn hardware_trap() -> ! {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nomem, nostack));
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!("brk #1", options(noreturn, nomem, nostack));
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::platform::SyncCell;
    use crate::SLICE_SIZE;
    use core::sync::atomic::AtomicUsize;

    const MOCK_PAGES: usize = 96;
    const EFI_UNSUPPORTED: usize = (1usize << (usize::BITS - 1)) | 3;
    const EFI_OUT_OF_RESOURCES: usize = (1usize << (usize::BITS - 1)) | 9;
    const EFI_NOT_FOUND: usize = (1usize << (usize::BITS - 1)) | 14;

    #[repr(C, align(4096))]
    struct MockRam([[u8; UEFI_PAGE_SIZE]; MOCK_PAGES]);

    struct MockState {
        ram: MockRam,
        allocated: [bool; MOCK_PAGES],
        attrs: [u64; MOCK_PAGES],
        force_misalign_start: usize,
        allow_mem_attr: bool,
        allow_combined_rp_xp: bool,
        allow_rng: bool,
    }

    static MOCK: SyncCell<MockState> = SyncCell::new(MockState {
        ram: MockRam([[0xCCu8; UEFI_PAGE_SIZE]; MOCK_PAGES]),
        allocated: [false; MOCK_PAGES],
        attrs: [0; MOCK_PAGES],
        force_misalign_start: 1,
        allow_mem_attr: true,
        allow_combined_rp_xp: true,
        allow_rng: true,
    });

    static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static FREE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static SET_ATTR_CALLS: AtomicUsize = AtomicUsize::new(0);
    static CLEAR_ATTR_CALLS: AtomicUsize = AtomicUsize::new(0);
    static RNG_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe fn reset_mock(allow_mem_attr: bool, allow_combined_rp_xp: bool, allow_rng: bool) {
        let st = MOCK.get();
        let ram_ptr = (&raw mut (*st).ram.0).cast::<u8>();
        ptr::write_bytes(ram_ptr, 0xCC, MOCK_PAGES * UEFI_PAGE_SIZE);
        (*st).allocated = [false; MOCK_PAGES];
        (*st).attrs = [0; MOCK_PAGES];
        (*st).force_misalign_start = 1;
        (*st).allow_mem_attr = allow_mem_attr;
        (*st).allow_combined_rp_xp = allow_combined_rp_xp;
        (*st).allow_rng = allow_rng;
        ALLOC_CALLS.store(0, Ordering::SeqCst);
        FREE_CALLS.store(0, Ordering::SeqCst);
        SET_ATTR_CALLS.store(0, Ordering::SeqCst);
        CLEAR_ATTR_CALLS.store(0, Ordering::SeqCst);
        RNG_CALLS.store(0, Ordering::SeqCst);
        exit_boot_services();
        BOOT_SERVICES_EXITED.store(false, Ordering::SeqCst);
    }

    unsafe fn mock_base_addr() -> u64 {
        let st = MOCK.get();
        (&raw mut (*st).ram.0).cast::<u8>().addr() as u64
    }

    unsafe fn mock_page_idx(addr: u64) -> Option<usize> {
        let base = mock_base_addr();
        let off = addr.checked_sub(base)?;
        if off % (UEFI_PAGE_SIZE as u64) != 0 {
            return None;
        }
        let idx = (off / (UEFI_PAGE_SIZE as u64)) as usize;
        if idx < MOCK_PAGES {
            Some(idx)
        } else {
            None
        }
    }

    unsafe extern "efiapi" fn mock_allocate_pages(
        alloc_type: u32,
        memory_type: u32,
        pages: usize,
        memory: *mut u64,
    ) -> usize {
        ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
        assert_eq!(memory_type, EFI_LOADER_DATA);
        assert!(alloc_type == ALLOCATE_ANY_PAGES || alloc_type == ALLOCATE_MAX_ADDRESS);
        if pages == 0 || pages > MOCK_PAGES || memory.is_null() {
            return EFI_OUT_OF_RESOURCES;
        }
        let st = MOCK.get();
        let base = mock_base_addr();
        let start_search = (*st).force_misalign_start.min(MOCK_PAGES.saturating_sub(1));
        for pass in 0..2 {
            let lo = if pass == 0 { start_search } else { 0 };
            let mut i = lo;
            while i + pages <= MOCK_PAGES {
                let mut ok = true;
                for j in 0..pages {
                    if (*st).allocated[i + j] {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    for j in 0..pages {
                        (*st).allocated[i + j] = true;
                        // Fill with non-zero poison to verify UefiMemory zeroes it.
                        ptr::write_bytes(
                            (&raw mut (*st).ram.0[i + j]).cast::<u8>(),
                            0xA5,
                            UEFI_PAGE_SIZE,
                        );
                    }
                    let phys = base + (i * UEFI_PAGE_SIZE) as u64;
                    ptr::write(memory, phys);
                    return EFI_SUCCESS;
                }
                i += 1;
            }
        }
        EFI_OUT_OF_RESOURCES
    }

    unsafe extern "efiapi" fn mock_free_pages(memory: u64, pages: usize) -> usize {
        FREE_CALLS.fetch_add(1, Ordering::SeqCst);
        let Some(start) = mock_page_idx(memory) else {
            return EFI_UNSUPPORTED;
        };
        if start + pages > MOCK_PAGES {
            return EFI_UNSUPPORTED;
        }
        let st = MOCK.get();
        for j in 0..pages {
            assert!(
                (*st).allocated[start + j],
                "double-free of mock UEFI page {}",
                start + j
            );
            (*st).allocated[start + j] = false;
        }
        EFI_SUCCESS
    }

    unsafe extern "efiapi" fn mock_get_rng(
        _this: *mut EfiRngProtocol,
        _algorithm: *mut EfiGuid,
        value_len: usize,
        value: *mut u8,
    ) -> usize {
        RNG_CALLS.fetch_add(1, Ordering::SeqCst);
        let seed_bytes = 0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes();
        for i in 0..value_len {
            *value.add(i) = seed_bytes[i % seed_bytes.len()];
        }
        EFI_SUCCESS
    }

    unsafe extern "efiapi" fn mock_get_rng_info(
        _this: *mut EfiRngProtocol,
        _size: *mut usize,
        _list: *mut EfiGuid,
    ) -> usize {
        EFI_UNSUPPORTED
    }

    unsafe extern "efiapi" fn mock_get_attrs(
        _this: *mut EfiMemoryAttributeProtocol,
        base: u64,
        _len: u64,
        out: *mut u64,
    ) -> usize {
        let Some(idx) = mock_page_idx(base) else {
            return EFI_UNSUPPORTED;
        };
        *out = (*MOCK.get()).attrs[idx];
        EFI_SUCCESS
    }

    unsafe extern "efiapi" fn mock_set_attrs(
        _this: *mut EfiMemoryAttributeProtocol,
        base: u64,
        len: u64,
        attrs: u64,
    ) -> usize {
        SET_ATTR_CALLS.fetch_add(1, Ordering::SeqCst);
        let st = MOCK.get();
        if !(*st).allow_combined_rp_xp && attrs == (EFI_MEMORY_RP | EFI_MEMORY_XP) {
            return EFI_UNSUPPORTED;
        }
        let Some(start) = mock_page_idx(base) else {
            return EFI_UNSUPPORTED;
        };
        let pages = (len as usize) / UEFI_PAGE_SIZE;
        if start + pages > MOCK_PAGES {
            return EFI_UNSUPPORTED;
        }
        for j in 0..pages {
            (*st).attrs[start + j] |= attrs;
        }
        EFI_SUCCESS
    }

    unsafe extern "efiapi" fn mock_clear_attrs(
        _this: *mut EfiMemoryAttributeProtocol,
        base: u64,
        len: u64,
        attrs: u64,
    ) -> usize {
        CLEAR_ATTR_CALLS.fetch_add(1, Ordering::SeqCst);
        let st = MOCK.get();
        let Some(start) = mock_page_idx(base) else {
            return EFI_UNSUPPORTED;
        };
        let pages = (len as usize) / UEFI_PAGE_SIZE;
        if start + pages > MOCK_PAGES {
            return EFI_UNSUPPORTED;
        }
        for j in 0..pages {
            (*st).attrs[start + j] &= !attrs;
        }
        EFI_SUCCESS
    }

    static MOCK_RNG: SyncCell<EfiRngProtocol> = SyncCell::new(EfiRngProtocol {
        get_info: mock_get_rng_info,
        get_rng: mock_get_rng,
    });

    static MOCK_MEM_ATTR: SyncCell<EfiMemoryAttributeProtocol> =
        SyncCell::new(EfiMemoryAttributeProtocol {
            get_memory_attributes: mock_get_attrs,
            set_memory_attributes: mock_set_attrs,
            clear_memory_attributes: mock_clear_attrs,
        });

    unsafe extern "efiapi" fn mock_locate_protocol(
        protocol: *mut EfiGuid,
        _registration: *mut c_void,
        interface: *mut *mut c_void,
    ) -> usize {
        if protocol.is_null() || interface.is_null() {
            return EFI_NOT_FOUND;
        }
        let guid = *protocol;
        let st = MOCK.get();
        if guid == EFI_MEMORY_ATTRIBUTE_PROTOCOL_GUID && (*st).allow_mem_attr {
            *interface = MOCK_MEM_ATTR.get().cast();
            return EFI_SUCCESS;
        }
        if guid == EFI_RNG_PROTOCOL_GUID && (*st).allow_rng {
            *interface = MOCK_RNG.get().cast();
            return EFI_SUCCESS;
        }
        EFI_NOT_FOUND
    }

    fn make_mock_tables() -> (EfiBootServices, EfiSystemTable) {
        let bs = EfiBootServices {
            hdr: EfiTableHeader {
                signature: EFI_BOOT_SERVICES_SIGNATURE,
                revision: 0x0002_0064,
                header_size: core::mem::size_of::<EfiBootServices>() as u32,
                crc32: 0,
                reserved: 0,
            },
            raise_tpl: ptr::null(),
            restore_tpl: ptr::null(),
            allocate_pages: mock_allocate_pages,
            free_pages: mock_free_pages,
            get_memory_map: ptr::null(),
            allocate_pool: ptr::null(),
            free_pool: ptr::null(),
            create_event: ptr::null(),
            set_timer: ptr::null(),
            wait_for_event: ptr::null(),
            signal_event: ptr::null(),
            close_event: ptr::null(),
            check_event: ptr::null(),
            install_protocol_interface: ptr::null(),
            reinstall_protocol_interface: ptr::null(),
            uninstall_protocol_interface: ptr::null(),
            handle_protocol: ptr::null(),
            reserved: ptr::null_mut(),
            register_protocol_notify: ptr::null(),
            locate_handle: ptr::null(),
            locate_device_path: ptr::null(),
            install_configuration_table: ptr::null(),
            load_image: ptr::null(),
            start_image: ptr::null(),
            exit: ptr::null(),
            unload_image: ptr::null(),
            exit_boot_services: ptr::null(),
            get_next_monotonic_count: ptr::null(),
            stall: ptr::null(),
            set_watchdog_timer: ptr::null(),
            connect_controller: ptr::null(),
            disconnect_controller: ptr::null(),
            open_protocol: ptr::null(),
            close_protocol: ptr::null(),
            open_protocol_information: ptr::null(),
            protocols_per_handle: ptr::null(),
            locate_handle_buffer: ptr::null(),
            locate_protocol: mock_locate_protocol,
        };
        let st = EfiSystemTable {
            hdr: EfiTableHeader {
                signature: EFI_SYSTEM_TABLE_SIGNATURE,
                revision: 0x0002_0064,
                header_size: core::mem::size_of::<EfiSystemTable>() as u32,
                crc32: 0,
                reserved: 0,
            },
            firmware_vendor: ptr::null_mut(),
            firmware_revision: 0,
            console_in_handle: ptr::null_mut(),
            con_in: ptr::null_mut(),
            console_out_handle: ptr::null_mut(),
            con_out: ptr::null_mut(),
            standard_error_handle: ptr::null_mut(),
            std_err: ptr::null_mut(),
            runtime_services: ptr::null_mut(),
            boot_services: ptr::null_mut(),
            number_of_table_entries: 0,
            configuration_table: ptr::null_mut(),
        };
        (bs, st)
    }

    fn count_allocated_pages() -> usize {
        unsafe { (*MOCK.get()).allocated.iter().filter(|&&b| b).count() }
    }

    #[test]
    fn uefi_aligned_64k_slice_trims_lead_and_trail_and_zeroes() {
        unsafe {
            reset_mock(true, true, true);
            let (mut bs, mut st) = make_mock_tables();
            st.boot_services = &raw mut bs;

            assert!(init_from_system_table((&raw const st).cast()));
            assert!(is_boot_services_active());
            assert!(has_memory_attribute_protocol());
            assert_eq!(RNG_CALLS.load(Ordering::SeqCst), 1);

            // Allocate a 64 KiB slice aligned to 64 KiB (16 UEFI pages).
            let p = UefiMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0);
            assert!(!p.is_null());
            assert_eq!(p.addr() % SLICE_SIZE, 0);
            // Leading + trailing trim pages must have been returned to firmware.
            assert_eq!(count_allocated_pages(), SLICE_SIZE / UEFI_PAGE_SIZE);
            // Committed pages must be zeroed (poison 0xA5 overwritten).
            for i in 0..SLICE_SIZE {
                assert_eq!(*p.add(i), 0, "byte {i} not zeroed");
            }

            // Guard page protect + unprotect via EFI_MEMORY_ATTRIBUTE_PROTOCOL.
            assert!(UefiMemory::protect(p, UEFI_PAGE_SIZE));
            let idx = mock_page_idx(p.addr() as u64).unwrap();
            assert_eq!((*MOCK.get()).attrs[idx], EFI_MEMORY_RP | EFI_MEMORY_XP);
            assert!(UefiMemory::unprotect(p, UEFI_PAGE_SIZE));
            assert_eq!((*MOCK.get()).attrs[idx], 0);

            UefiMemory::free_pages(p, SLICE_SIZE, true);
            assert_eq!(count_allocated_pages(), 0);
            exit_boot_services();
        }
    }

    #[test]
    fn uefi_guard_page_graceful_fallbacks() {
        unsafe {
            // Case 1: Firmware supports RP only (rejects RP | XP).
            reset_mock(true, false, false);
            let (mut bs, mut st) = make_mock_tables();
            st.boot_services = &raw mut bs;
            assert!(init_from_system_table((&raw const st).cast()));
            assert!(has_memory_attribute_protocol());
            // Without EFI_RNG_PROTOCOL, hardware fallback still produces non-zero entropy.
            assert_ne!(entropy_seed(), 0);

            let p = UefiMemory::alloc_anon(UEFI_PAGE_SIZE);
            assert!(!p.is_null());
            assert!(UefiMemory::protect(p, UEFI_PAGE_SIZE));
            let idx = mock_page_idx(p.addr() as u64).unwrap();
            assert_eq!((*MOCK.get()).attrs[idx], EFI_MEMORY_RP);
            assert!(UefiMemory::unprotect(p, UEFI_PAGE_SIZE));
            assert_eq!((*MOCK.get()).attrs[idx], 0);
            UefiMemory::free_pages(p, UEFI_PAGE_SIZE, true);
            exit_boot_services();

            // Case 2: Firmware lacks EFI_MEMORY_ATTRIBUTE_PROTOCOL altogether.
            reset_mock(false, false, false);
            let (mut bs2, mut st2) = make_mock_tables();
            st2.boot_services = &raw mut bs2;
            assert!(init_from_system_table((&raw const st2).cast()));
            assert!(!has_memory_attribute_protocol());

            let q = UefiMemory::alloc_anon(UEFI_PAGE_SIZE);
            assert!(!q.is_null());
            assert!(UefiMemory::protect(q, UEFI_PAGE_SIZE));
            assert!(UefiMemory::unprotect(q, UEFI_PAGE_SIZE));
            assert_eq!(SET_ATTR_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(CLEAR_ATTR_CALLS.load(Ordering::SeqCst), 0);
            UefiMemory::free_pages(q, UEFI_PAGE_SIZE, true);
            exit_boot_services();
        }
    }

    #[test]
    fn uefi_exit_boot_services_blocks_all_firmware_calls() {
        unsafe {
            reset_mock(true, true, true);
            let (mut bs, mut st) = make_mock_tables();
            st.boot_services = &raw mut bs;
            assert!(init_from_system_table((&raw const st).cast()));

            let p = UefiMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0);
            assert!(!p.is_null());

            let allocs_before = ALLOC_CALLS.load(Ordering::SeqCst);
            let frees_before = FREE_CALLS.load(Ordering::SeqCst);
            let sets_before = SET_ATTR_CALLS.load(Ordering::SeqCst);
            let clears_before = CLEAR_ATTR_CALLS.load(Ordering::SeqCst);

            // Cross the ExitBootServices boundary.
            exit_boot_services();
            assert!(!is_boot_services_active());
            assert!(!has_memory_attribute_protocol());

            // No Boot Services or protocol calls may fire after ExitBootServices.
            assert!(UefiMemory::alloc_anon(UEFI_PAGE_SIZE).is_null());
            assert!(
                UefiMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0)
                    .is_null()
            );
            assert!(UefiMemory::protect(p, UEFI_PAGE_SIZE));
            assert!(UefiMemory::unprotect(p, UEFI_PAGE_SIZE));
            UefiMemory::free_pages(p, SLICE_SIZE, true);

            assert_eq!(ALLOC_CALLS.load(Ordering::SeqCst), allocs_before);
            assert_eq!(FREE_CALLS.load(Ordering::SeqCst), frees_before);
            assert_eq!(SET_ATTR_CALLS.load(Ordering::SeqCst), sets_before);
            assert_eq!(CLEAR_ATTR_CALLS.load(Ordering::SeqCst), clears_before);
        }
    }
}
