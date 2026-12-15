//! Minimal zero-dependency UEFI smoke binary for `elymalloc-core` (`--features uefi`).
//!
//! Boots directly under OVMF as `EFI/BOOT/BOOTX64.EFI` (or `BOOTAA64.EFI`),
//! initializes ElyMalloc's UEFI Boot Services backend, exercises `GlobalAlloc`
//! (`alloc::vec::Vec`, `alloc::boxed::Box`), alignment, `calloc`/`realloc`,
//! `MI_SECURE` mitigations (byte-precise `usable_size`, double-free `EAGAIN`,
//! overflow canary `EFAULT`, foreign pointer free no-op), and verifies the
//! `ExitBootServices` boundary before powering off cleanly.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use elymalloc_core::platform::uefi::{
    self, EfiSystemTable, EfiTableHeader, EFI_SUCCESS, UEFI_PAGE_SIZE,
};
use elymalloc_core::{alloc as mi, hooks, ElyMalloc};

#[global_allocator]
static ALLOC: ElyMalloc = ElyMalloc;

#[repr(C)]
struct SimpleTextOutput {
    reset: unsafe extern "efiapi" fn(*mut SimpleTextOutput, u8) -> usize,
    output_string: unsafe extern "efiapi" fn(*mut SimpleTextOutput, *const u16) -> usize,
}

#[repr(C)]
struct RuntimeServices {
    hdr: EfiTableHeader,
    get_time: *const c_void,
    set_time: *const c_void,
    get_wakeup_time: *const c_void,
    set_wakeup_time: *const c_void,
    set_virtual_address_map: *const c_void,
    convert_pointer: *const c_void,
    get_variable: *const c_void,
    get_next_variable_name: *const c_void,
    set_variable: *const c_void,
    get_next_high_mono_count: *const c_void,
    reset_system: unsafe extern "efiapi" fn(u32, usize, usize, *const c_void),
}

const EFI_RESET_SHUTDOWN: u32 = 2;

static CON_OUT: AtomicPtr<SimpleTextOutput> = AtomicPtr::new(ptr::null_mut());
static RT_SERVICES: AtomicPtr<RuntimeServices> = AtomicPtr::new(ptr::null_mut());
static LAST_ERR: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" fn record_err(err: i32, _arg: *mut c_void) {
    LAST_ERR.store(err, Ordering::SeqCst);
}

fn puts(s: &str) {
    let con = CON_OUT.load(Ordering::Acquire);
    if con.is_null() {
        return;
    }
    let mut buf = [0u16; 128];
    let mut n = 0usize;
    for b in s.bytes() {
        if b == b'\n' {
            if n + 2 >= buf.len() {
                flush_u16(con, &buf[..n]);
                n = 0;
            }
            buf[n] = b'\r' as u16;
            buf[n + 1] = b'\n' as u16;
            n += 2;
        } else {
            if n + 1 >= buf.len() {
                flush_u16(con, &buf[..n]);
                n = 0;
            }
            buf[n] = b as u16;
            n += 1;
        }
    }
    if n > 0 {
        flush_u16(con, &buf[..n]);
    }
}

fn flush_u16(con: *mut SimpleTextOutput, slice: &[u16]) {
    let mut tmp = [0u16; 129];
    let len = slice.len().min(128);
    tmp[..len].copy_from_slice(&slice[..len]);
    tmp[len] = 0;
    unsafe {
        let f = ptr::read(&raw const (*con).output_string);
        let _ = f(con, tmp.as_ptr());
    }
}

fn shutdown(status: usize) -> ! {
    let rt = RT_SERVICES.load(Ordering::Acquire);
    if !rt.is_null() {
        unsafe {
            let f = ptr::read(&raw const (*rt).reset_system);
            f(EFI_RESET_SHUTDOWN, status, 0, ptr::null());
        }
    }
    elymalloc_core::abort()
}

fn fail(msg: &str) -> ! {
    puts("ELYMALLOC_UEFI_SMOKE_FAIL: ");
    puts(msg);
    puts("\n");
    shutdown(1)
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    fail("panic")
}

/// UEFI application entry point.
///
/// # Safety
/// Must only be invoked by UEFI firmware with a valid `EFI_SYSTEM_TABLE` pointer.
#[no_mangle]
pub unsafe extern "efiapi" fn efi_main(
    _image_handle: *mut c_void,
    system_table: *mut EfiSystemTable,
) -> usize {
    if !system_table.is_null() {
        CON_OUT.store(
            ptr::read(&raw const (*system_table).con_out).cast::<SimpleTextOutput>(),
            Ordering::Release,
        );
        RT_SERVICES.store(
            ptr::read(&raw const (*system_table).runtime_services).cast::<RuntimeServices>(),
            Ordering::Release,
        );
    }

    puts("elymalloc-uefi-smoke: start\n");

    if !uefi::init_from_system_table(system_table.cast()) {
        fail("init_from_system_table failed");
    }
    elymalloc_core::init();

    if !uefi::is_boot_services_active() {
        fail("boot services not active");
    }
    if uefi::has_memory_attribute_protocol() {
        puts("elymalloc-uefi-smoke: mem_attr=yes\n");
    } else {
        puts("elymalloc-uefi-smoke: mem_attr=no\n");
    }
    if uefi::entropy_seed() == 0 {
        fail("entropy_seed was zero");
    }

    // 1. GlobalAlloc: Box + Vec growth and churn.
    let b = Box::new(0x1122_3344_5566_7788u64);
    if *b != 0x1122_3344_5566_7788 {
        fail("box value mismatch");
    }
    let mut v: Vec<u64> = Vec::new();
    for i in 0..512u64 {
        v.push(i.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    }
    for (i, &val) in v.iter().enumerate() {
        if val != (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) {
            fail("vec data corruption");
        }
    }
    drop(v);
    drop(b);

    // 2. Raw mi_* paths: calloc zeroing, aligned_alloc, realloc grow/shrink, usable_size.
    let z = mi::calloc(32, 16);
    if z.is_null() {
        fail("calloc returned null");
    }
    for i in 0..512 {
        if *z.add(i) != 0 {
            fail("calloc not zeroed");
        }
    }
    if mi::usable_size(z) != 512 {
        fail("usable_size not byte-precise");
    }
    *z = 0x5A;
    let grown = mi::realloc(z, 8192);
    if grown.is_null() || *grown != 0x5A {
        fail("realloc grow failed");
    }
    mi::free(grown);

    let aligned = mi::malloc_aligned(256, UEFI_PAGE_SIZE);
    if aligned.is_null() || (aligned.addr() & (UEFI_PAGE_SIZE - 1)) != 0 {
        fail("malloc_aligned 4K failed");
    }
    mi::free(aligned);

    // 3. MI_SECURE mitigations: double-free (EAGAIN), overflow canary (EFAULT), foreign free no-op.
    hooks::register_error(record_err as *mut c_void, ptr::null_mut());

    let mut stack_byte = 0xABu8;
    mi::free(&raw mut stack_byte);

    LAST_ERR.store(0, Ordering::SeqCst);
    let df = mi::malloc(64);
    if df.is_null() {
        fail("malloc(64) failed");
    }
    mi::free(df);
    mi::free(df);
    if LAST_ERR.load(Ordering::SeqCst) != 11 {
        fail("double-free did not report EAGAIN");
    }

    LAST_ERR.store(0, Ordering::SeqCst);
    let ov = mi::malloc(33);
    if ov.is_null() {
        fail("malloc(33) failed");
    }
    // Corrupt the 0xDE slack byte / canary immediately past the 33-byte user payload.
    *ov.add(33) ^= 0xFF;
    mi::free(ov);
    if LAST_ERR.load(Ordering::SeqCst) != 14 {
        fail("overflow did not report EFAULT");
    }

    // 4. ExitBootServices boundary: pre-allocated LOADER_DATA stays valid, new OS maps fail cleanly.
    let keep = mi::malloc(128);
    if keep.is_null() {
        fail("malloc(128) pre-EBS failed");
    }
    *keep = 0x77;

    uefi::exit_boot_services();
    if uefi::is_boot_services_active() || uefi::has_memory_attribute_protocol() {
        fail("exit_boot_services did not clear active state");
    }
    // Huge allocation requires a fresh AllocatePages call -> must fail cleanly without touching BS.
    let post_ebs_huge = mi::malloc(2 * 1024 * 1024);
    if !post_ebs_huge.is_null() {
        fail("post-EBS huge alloc unexpectedly succeeded");
    }
    // Existing LOADER_DATA block remains valid and can be freed safely.
    if *keep != 0x77 {
        fail("pre-EBS block corrupted");
    }
    mi::free(keep);

    puts("ELYMALLOC_UEFI_SMOKE_PASS\n");
    shutdown(EFI_SUCCESS)
}
