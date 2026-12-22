//! Userspace `relibc` C-ABI drop-in conformance and multi-threaded stress tests.
//!
//! Exercises `elymalloc_core::alloc::{malloc, calloc, realloc, free,
//! posix_memalign, aligned_alloc}` directly so the test binary never collides
//! with host glibc's `malloc` symbols while testing the exact entry points
//! exported by `elymalloc-c` (`libmimalloc.so.3`).

use core::ptr;
use elymalloc_core::alloc as mi;
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(unix)]
const EINVAL: i32 = 22;

#[test]
fn relibc_cabi_malloc_calloc_realloc_free_conformance() {
    unsafe {
        // free(NULL) must be a safe no-op.
        mi::free(ptr::null_mut());

        // malloc sweep: 0-byte through 1 MiB, verifying non-null and alignment.
        for &size in &[
            0usize, 1, 7, 8, 15, 16, 24, 32, 63, 64, 128, 512, 4096, 65_536, 262_144,
        ] {
            let p = mi::malloc(size);
            assert!(!p.is_null(), "malloc({size}) returned null");
            assert_eq!(
                (p as usize) % 16,
                0,
                "malloc({size}) returned misaligned pointer {p:p}"
            );
            if size > 0 {
                ptr::write_bytes(p, 0xA5, size);
                assert_eq!(*p, 0xA5);
                assert_eq!(*p.add(size - 1), 0xA5);
            }
            mi::free(p);
        }

        // calloc must zero-initialize and reject count*size overflow with NULL.
        let z = mi::calloc(64, 16);
        assert!(!z.is_null());
        assert_eq!((z as usize) % 16, 0);
        for i in 0..(64 * 16) {
            assert_eq!(*z.add(i), 0, "calloc byte {i} was non-zero");
        }
        mi::free(z);

        let ov = mi::calloc(usize::MAX / 2 + 1, 4);
        assert!(ov.is_null(), "calloc overflow must return NULL");

        // realloc(NULL, n) acts like malloc(n); grow and shrink preserve prefix.
        let p = mi::realloc(ptr::null_mut(), 48);
        assert!(!p.is_null());
        for i in 0..48u8 {
            *p.add(i as usize) = i.wrapping_mul(3);
        }
        let grown = mi::realloc(p, 4096);
        assert!(!grown.is_null());
        for i in 0..48u8 {
            assert_eq!(*grown.add(i as usize), i.wrapping_mul(3));
        }
        let shrunk = mi::realloc(grown, 24);
        assert!(!shrunk.is_null());
        for i in 0..24u8 {
            assert_eq!(*shrunk.add(i as usize), i.wrapping_mul(3));
        }
        mi::free(shrunk);
    }
}

#[test]
fn relibc_cabi_posix_memalign_and_aligned_alloc() {
    unsafe {
        // Invalid alignments must return EINVAL without modifying *out.
        let sentinel = 0xDEAD_BEEFusize as *mut u8;
        for &bad_align in &[0usize, 1, 3, 4, 6, 12, 24, 48] {
            let mut out = sentinel;
            let rc = mi::posix_memalign(&mut out, bad_align, 64);
            #[cfg(unix)]
            assert_eq!(rc, EINVAL, "posix_memalign bad align {bad_align}");
            #[cfg(not(unix))]
            assert_ne!(rc, 0, "posix_memalign bad align {bad_align}");
            assert_eq!(
                out, sentinel,
                "posix_memalign mutated out on error for align={bad_align}"
            );
        }

        // Valid alignments 8..=4096 must succeed and honor exact alignment.
        for &align in &[8usize, 16, 32, 64, 128, 256, 512, 1024, 4096] {
            let mut out = ptr::null_mut();
            let rc = mi::posix_memalign(&mut out, align, align.saturating_mul(2) + 1);
            assert_eq!(rc, 0, "posix_memalign failed for align={align}");
            assert!(!out.is_null());
            assert_eq!((out as usize) % align, 0);
            ptr::write_bytes(out, 0x3C, align);
            mi::free(out);
        }

        // aligned_alloc valid calls (size is a multiple of align).
        for &align in &[16usize, 64, 256, 4096] {
            let p = mi::aligned_alloc(align, align * 2);
            assert!(!p.is_null(), "aligned_alloc failed for align={align}");
            assert_eq!((p as usize) % align, 0);
            ptr::write_bytes(p, 0x7E, align * 2);
            mi::free(p);
        }
    }
}

#[derive(Clone, Copy)]
struct SendPtr(*mut u8, usize, u8);
// SAFETY: Each allocated buffer is exclusively owned and transferred once
// from producer to consumer via Mutex<Vec<SendPtr>> before being freed.
unsafe impl Send for SendPtr {}

#[test]
fn relibc_cabi_multithreaded_remote_free_stress() {
    let threads = if cfg!(miri) { 2usize } else { 8usize };
    let iters = if cfg!(miri) { 32usize } else { 512usize };
    let shared: Arc<Mutex<Vec<SendPtr>>> = Arc::new(Mutex::new(Vec::new()));

    let mut producers = Vec::with_capacity(threads);
    for tid in 0..threads {
        let q = Arc::clone(&shared);
        producers.push(thread::spawn(move || {
            for i in 0..iters {
                let size = ((tid * 17 + i * 31) % 1024) + 1;
                let tag = (tid as u8).wrapping_mul(19).wrapping_add(i as u8);
                let p = if i % 4 == 0 {
                    unsafe { mi::calloc(1, size) }
                } else {
                    unsafe { mi::malloc(size) }
                };
                assert!(!p.is_null());
                assert_eq!((p as usize) % 16, 0);
                unsafe {
                    if i % 4 == 0 {
                        assert_eq!(*p, 0);
                    }
                    ptr::write(p, tag);
                    ptr::write(p.add(size - 1), tag);
                }
                q.lock().unwrap().push(SendPtr(p, size, tag));
            }
        }));
    }

    for h in producers {
        h.join().expect("producer panicked");
    }

    // Drain and free across a different set of consumer threads to force remote frees.
    let mut consumers = Vec::with_capacity(threads);
    for _ in 0..threads {
        let q = Arc::clone(&shared);
        consumers.push(thread::spawn(move || loop {
            let item = q.lock().unwrap().pop();
            let Some(SendPtr(p, size, tag)) = item else {
                break;
            };
            unsafe {
                assert_eq!(*p, tag);
                assert_eq!(*p.add(size - 1), tag);
                mi::free(p);
            }
        }));
    }

    for h in consumers {
        h.join().expect("consumer panicked");
    }
    assert!(shared.lock().unwrap().is_empty());
}
