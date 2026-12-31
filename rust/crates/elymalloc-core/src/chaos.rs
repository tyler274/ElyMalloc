//! Seeded property tests, a sequential heap fuzzer, and a threaded chaos
//! monkey. Default step counts fit `cargo test` (including qemu); set
//! `MIMALLOC_CHAOS_STEPS` / `MIMALLOC_CHAOS_SEED` for a longer run.
//! `MIMALLOC_QEMU=1` skips threads and fork.

extern crate std;

use crate::page::{
    decode_addr, encode_addr, encode_canary, padded_need, request_size, CANARY_FREED,
};
use crate::quarantine::{Insert, Ring};
use crate::{align_up, alloc, bin, BIN_HUGE, MAX_ALIGN_SIZE, PADDING_SIZE};
use std::collections::BTreeMap;
use std::vec::Vec;

#[cfg(not(target_arch = "wasm32"))]
fn qemu_user() -> bool {
    std::env::var("MIMALLOC_QEMU").ok().as_deref() == Some("1")
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn chaos_steps() -> u32 {
    env_u64("MIMALLOC_CHAOS_STEPS", 0).min(u32::MAX as u64) as u32
}

fn chaos_seed() -> u64 {
    let s = env_u64("MIMALLOC_CHAOS_SEED", 1);
    if s == 0 {
        1
    } else {
        s
    }
}

/// SplitMix64. Deterministic, no extra crates.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn u32(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        (self.next_u64() as u32) % n
    }

    fn usize(&mut self, lo: usize, hi_incl: usize) -> usize {
        if hi_incl <= lo {
            return lo;
        }
        lo + (self.next_u64() as usize) % (hi_incl - lo + 1)
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

fn size_class(rng: &mut Rng, aggressive: bool) -> usize {
    match rng.u32(32) {
        0 => 0,
        1 => 1,
        2 => 8,
        3 => 16,
        4 => 24,
        5 => 32,
        6 => 48,
        7 => 96,
        8 => 128,
        9 => 256,
        10 => 1000,
        11 => 4095,
        12 => 4096,
        13 => 4097,
        14 if aggressive => 64 * 1024,
        15 if aggressive && rng.u32(8) == 0 => 256 * 1024,
        _ => rng.usize(1, 512),
    }
}

fn pow2_align(rng: &mut Rng, aggressive: bool) -> usize {
    let hi = if aggressive { 12 } else { 4 }; // 8..4096 vs 8..16
    1usize << rng.usize(3, hi)
}

unsafe fn paint(p: *mut u8, n: usize, tag: u64) {
    if p.is_null() || n == 0 {
        return;
    }
    let t = tag.to_le_bytes();
    let k = n.min(8);
    core::ptr::copy_nonoverlapping(t.as_ptr(), p, k);
    for i in k..n {
        *p.add(i) = t[i & 7];
    }
}

unsafe fn check(p: *mut u8, n: usize, tag: u64, what: &str) {
    assert!(!p.is_null(), "{what}: null");
    if n == 0 {
        return;
    }
    let t = tag.to_le_bytes();
    for i in 0..n {
        assert_eq!(*p.add(i), t[i & 7], "{what}: byte {i}");
    }
}

unsafe fn zeros(p: *mut u8, n: usize) {
    for i in 0..n {
        assert_eq!(*p.add(i), 0, "calloc byte {i}");
    }
}

struct Live {
    p: *mut u8,
    req: usize,
    align: usize,
    tag: u64,
}

struct Heap {
    rng: Rng,
    live: Vec<Live>,
    spans: BTreeMap<usize, usize>,
    next_tag: u64,
    aggressive: bool,
}

impl Heap {
    fn new(seed: u64) -> Self {
        Self::with(seed, false)
    }

    fn aggressive(seed: u64) -> Self {
        Self::with(seed, true)
    }

    fn with(seed: u64, aggressive: bool) -> Self {
        crate::init();
        bin::init_bin_sizes();
        Self {
            rng: Rng(seed),
            live: Vec::new(),
            spans: BTreeMap::new(),
            next_tag: seed ^ 0xA5A5_A5A5_A5A5_A5A5,
            aggressive,
        }
    }

    fn tag(&mut self) -> u64 {
        self.next_tag = self.next_tag.wrapping_add(1);
        if self.next_tag == 0 {
            self.next_tag = 1;
        }
        self.next_tag
    }

    unsafe fn insert(&mut self, p: *mut u8, req: usize, align: usize, tag: u64) {
        assert!(!p.is_null(), "alloc returned null req={req} align={align}");
        assert_eq!(p as usize % align.max(1), 0, "align {align} ptr {p:?}");
        if align <= MAX_ALIGN_SIZE {
            assert_eq!(p as usize % MAX_ALIGN_SIZE, 0, "max_align {p:?}");
        }
        let usable = alloc::usable_size(p as *const u8);
        assert!(usable >= req, "usable {usable} < req {req}");
        let start = p as usize;
        let end = start.saturating_add(usable.max(1));
        if let Some((&os, &oe)) = self.spans.range(..=start).next_back() {
            assert!(oe <= start, "overlap with {os:#x}..{oe:#x} at {start:#x}");
        }
        if let Some((&os, &oe)) = self.spans.range(start..).next() {
            assert!(os >= end, "overlap with {os:#x}..{oe:#x} at {start:#x}");
        }
        self.spans.insert(start, end);
        self.live.push(Live { p, req, align, tag });
    }

    unsafe fn remove_at(&mut self, i: usize) -> Live {
        let live = self.live.swap_remove(i);
        self.spans.remove(&(live.p as usize));
        live
    }

    unsafe fn drop_all(&mut self) {
        while !self.live.is_empty() {
            let live = self.remove_at(self.live.len() - 1);
            check(live.p, live.req, live.tag, "drop");
            alloc::free(live.p);
        }
        assert!(self.spans.is_empty());
    }

    unsafe fn malloc_op(&mut self) {
        let n = size_class(&mut self.rng, self.aggressive);
        let tag = self.tag();
        let p = alloc::malloc(n);
        self.insert(p, n, MAX_ALIGN_SIZE, tag);
        paint(p, n, tag);
    }

    unsafe fn calloc_op(&mut self) {
        let n = size_class(&mut self.rng, self.aggressive).min(4096);
        let tag = self.tag();
        let p = alloc::calloc(1, n);
        self.insert(p, n, MAX_ALIGN_SIZE, tag);
        zeros(p, n);
        paint(p, n, tag);
    }

    unsafe fn aligned_op(&mut self) {
        let align = pow2_align(&mut self.rng, self.aggressive);
        let mut n = size_class(&mut self.rng, self.aggressive);
        if self.rng.bool() {
            n = crate::align_up(n.max(1), align);
        }
        let tag = self.tag();
        let p = if n.is_multiple_of(align) {
            let q = alloc::aligned_alloc(align, n);
            if q.is_null() && n.is_multiple_of(align) && align.is_power_of_two() {
                panic!("aligned_alloc({align}, {n}) null");
            }
            q
        } else {
            alloc::malloc_aligned(n, align)
        };
        self.insert(p, n, align, tag);
        paint(p, n, tag);
    }

    unsafe fn realloc_op(&mut self) {
        if self.live.is_empty() {
            self.malloc_op();
            return;
        }
        let i = self.rng.usize(0, self.live.len() - 1);
        let new_n = size_class(&mut self.rng, self.aggressive);
        let live = self.remove_at(i);
        check(live.p, live.req, live.tag, "realloc-src");
        let keep = live.req.min(new_n);
        let q = alloc::realloc(live.p, new_n);
        if q.is_null() && new_n != 0 {
            panic!("realloc to {new_n} failed");
        }
        if keep > 0 {
            check(q, keep, live.tag, "realloc-keep");
        }
        let tag = self.tag();
        self.insert(q, new_n, MAX_ALIGN_SIZE.min(live.align), tag);
        paint(q, new_n, tag);
    }

    unsafe fn expand_op(&mut self) {
        if self.live.is_empty() {
            return;
        }
        let i = self.rng.usize(0, self.live.len() - 1);
        let live = &self.live[i];
        check(live.p, live.req, live.tag, "expand");
        let grow = live.req.saturating_add(self.rng.usize(0, 128));
        let q = alloc::expand(live.p, grow);
        if q.is_null() {
            check(live.p, live.req, live.tag, "expand-fail");
        } else {
            assert_eq!(q, live.p);
            check(q, live.req, live.tag, "expand-ok");
            let usable = alloc::usable_size(q);
            let start = q as usize;
            self.spans
                .insert(start, start.saturating_add(usable.max(1)));
        }
    }

    unsafe fn free_op(&mut self) {
        if self.live.is_empty() {
            alloc::free(core::ptr::null_mut());
            return;
        }
        let i = self.rng.usize(0, self.live.len() - 1);
        let live = self.remove_at(i);
        check(live.p, live.req, live.tag, "free");
        alloc::free(live.p);
    }

    unsafe fn valloc_op(&mut self) {
        let n = self.rng.usize(1, 4096);
        let tag = self.tag();
        let p = alloc::valloc(n);
        let ps = crate::os::page_size();
        self.insert(p, n, ps, tag);
        paint(p, n, tag);
    }

    unsafe fn posix_op(&mut self) {
        let align = pow2_align(&mut self.rng, self.aggressive);
        let n = size_class(&mut self.rng, self.aggressive);
        let mut out: *mut u8 = core::ptr::without_provenance_mut(0x1111);
        let rc = alloc::posix_memalign(&mut out, align, n);
        assert_eq!(rc, 0);
        let tag = self.tag();
        self.insert(out, n, align, tag);
        paint(out, n, tag);
    }

    unsafe fn step(&mut self) {
        const LIVE_MAX: usize = 128;
        let mut op = self.rng.u32(if self.aggressive { 20 } else { 18 });
        if self.live.len() >= LIVE_MAX {
            op = 6;
        }
        if self.live.is_empty() && (6..=9).contains(&op) {
            op = 0;
        }
        match op {
            0..=5 => self.malloc_op(),
            6..=9 => self.free_op(),
            10..=12 => self.realloc_op(),
            13..=14 => self.calloc_op(),
            15..=16 => self.aligned_op(),
            17 => self.posix_op(),
            18 if self.aggressive => self.expand_op(),
            _ if self.aggressive => {
                if self.rng.bool() {
                    alloc::collect(false);
                } else {
                    self.valloc_op();
                }
            }
            _ => self.malloc_op(),
        }
    }

    unsafe fn run(&mut self, steps: u32) {
        for _ in 0..steps {
            self.step();
        }
        self.drop_all();
    }
}

#[test]
fn prop_align_up_random() {
    let mut rng = Rng(chaos_seed() ^ 0x11);
    for _ in 0..2_000 {
        let e = rng.usize(0, 12);
        let align = 1usize << e;
        let x = rng.next_u64() as usize & 0x00FF_FFFF;
        let y = align_up(x, align);
        assert_eq!(y % align, 0);
        assert!(y >= x);
        assert!(y - x < align);
    }
}

#[test]
fn prop_bin_for_size_random() {
    crate::init();
    bin::init_bin_sizes();
    let mut rng = Rng(chaos_seed() ^ 0x22);
    let mut prev_sz = 0usize;
    let mut prev_bin = 0usize;
    for _ in 0..4_000 {
        let sz = rng.usize(0, 64 * 1024);
        let b = bin::bin_for_size(sz);
        assert!((1..=BIN_HUGE).contains(&b), "size {sz} bin {b}");
        if sz >= prev_sz {
            assert!(b >= prev_bin, "mono {prev_sz}->{prev_bin} {sz}->{b}");
        }
        let gs = alloc::good_size(sz.max(1));
        assert!(gs >= sz.max(1), "good_size({sz})={gs}");
        prev_sz = sz;
        prev_bin = b;
    }
}

#[test]
fn prop_encode_decode_random() {
    let mut rng = Rng(chaos_seed() ^ 0x33);
    for _ in 0..2_000 {
        let k1 = rng.next_u64() as usize;
        let k2 = rng.next_u64() as usize;
        let a = rng.next_u64() as usize;
        assert_eq!(decode_addr(k1, k2, encode_addr(k1, k2, a)), a);
    }
}

#[test]
fn prop_canary_and_padding_random() {
    let mut rng = Rng(chaos_seed() ^ 0x44);
    for _ in 0..1_000 {
        let enc = rng.next_u64() as u32;
        let c = encode_canary(enc);
        assert_eq!(c & 0xFF, 0);
        assert_ne!(c, CANARY_FREED);
        let sz = rng.usize(0, 4096);
        if sz < usize::MAX - PADDING_SIZE {
            assert!(padded_need(sz) >= request_size(sz));
            assert_eq!(padded_need(sz), request_size(sz) + PADDING_SIZE);
        }
    }
}

#[test]
fn prop_quarantine_ring_random() {
    let mut rng = Rng(chaos_seed() ^ 0x55);
    let mut ring = Ring::<8>::new();
    let cap = 64usize;
    let mut held: Vec<(usize, usize)> = Vec::new();
    for _ in 0..500 {
        match rng.u32(5) {
            0 if !held.is_empty() => {
                let (p, _) = held[rng.usize(0, held.len() - 1)];
                assert!(
                    matches!(ring.insert(p, 4, cap), Insert::Duplicate),
                    "dup {p}"
                );
            }
            1 => {
                if let Some(s) = ring.pop_oldest() {
                    held.retain(|h| h.0 != s.ptr);
                }
            }
            _ => {
                let p = (rng.next_u64() as usize | 1) << 4;
                let sz = rng.usize(1, 16);
                match ring.insert(p, sz, cap) {
                    Insert::Held { n, evicted } => {
                        for e in evicted.iter().take(n) {
                            held.retain(|h| h.0 != e.ptr);
                        }
                        held.push((p, sz));
                    }
                    Insert::BypassWith { evicted, n } => {
                        for e in evicted.iter().take(n) {
                            held.retain(|h| h.0 != e.ptr);
                        }
                    }
                    Insert::Bypass | Insert::Duplicate => {}
                }
            }
        }
        for &(p, _) in &held {
            assert!(ring.contains(p) || p == 0);
        }
        assert!(!ring.contains(0));
    }
}

#[test]
fn prop_posix_memalign_rejects_bad_align() {
    crate::init();
    let mut rng = Rng(chaos_seed() ^ 0x66);
    unsafe {
        for _ in 0..200 {
            let sentinel: *mut u8 = core::ptr::without_provenance_mut(0x2222);
            let mut p = sentinel;
            let bad = rng.usize(1, 64) | 1; // odd, not power of two
            let rc = alloc::posix_memalign(&mut p, bad, 32);
            assert_eq!(rc, crate::os::EINVAL);
            assert_eq!(p, sentinel);
        }
        let mut p = core::ptr::null_mut();
        let rc = alloc::posix_memalign(&mut p, 3 * crate::PTR_SIZE, 16);
        assert_eq!(rc, crate::os::EINVAL);
    }
}

#[test]
fn prop_bin_for_size_exhaustive_small() {
    crate::init();
    bin::init_bin_sizes();
    let mut prev = 0usize;
    for sz in 0..=8_192 {
        let b = bin::bin_for_size(sz);
        assert!((1..=BIN_HUGE).contains(&b), "size {sz} bin {b}");
        assert!(b >= prev, "bin_for_size not monotone at {sz}");
        prev = b;
        let gs = alloc::good_size(sz.max(1));
        assert!(gs >= sz.max(1), "good_size({sz})={gs}");
    }
}

#[test]
fn prop_realloc_null_is_malloc() {
    crate::init();
    let mut rng = Rng(chaos_seed() ^ 0x77);
    unsafe {
        for _ in 0..64 {
            let n = size_class(&mut rng, false);
            let p = alloc::realloc(core::ptr::null_mut(), n);
            assert!(!p.is_null());
            assert_eq!(p as usize % MAX_ALIGN_SIZE, 0);
            assert!(alloc::usable_size(p) >= n);
            alloc::free(p);
        }
    }
}

#[test]
fn posix_memalign_256k_after_aligned_churn() {
    crate::init();
    unsafe {
        let mut bag: Vec<*mut u8> = Vec::new();
        for i in 0..64 {
            let p = alloc::malloc_aligned(4096, 4096);
            assert!(!p.is_null(), "aligned {i}");
            bag.push(p);
            if i % 3 == 0 && !bag.is_empty() {
                let q = bag.remove(0);
                alloc::free(q);
            }
        }
        let mut p = core::ptr::null_mut();
        let rc = alloc::posix_memalign(&mut p, 4096, 256 * 1024);
        assert_eq!(rc, 0);
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0xCD, 256 * 1024);
        alloc::free(p);
        for q in bag {
            alloc::free(q);
        }
    }
}

#[test]
fn posix_memalign_256k() {
    crate::init();
    unsafe {
        let mut p = core::ptr::null_mut();
        let rc = alloc::posix_memalign(&mut p, 4096, 256 * 1024);
        assert_eq!(rc, 0);
        assert!(!p.is_null());
        assert_eq!(p as usize % 4096, 0);
        assert!(alloc::usable_size(p) >= 256 * 1024);
        core::ptr::write_bytes(p, 0xAB, 256 * 1024);
        alloc::free(p);
    }
}

#[test]
fn fuzz_heap_ops() {
    let extra = chaos_steps();
    let seed0 = chaos_seed();
    let seeds = [seed0, seed0 ^ 0x9E37_79B9_7F4A_7C15, 99, 0xDEAD_BEEF];
    let base = if extra == 0 { 2_048 } else { extra };
    unsafe {
        for (i, &seed) in seeds.iter().enumerate() {
            let mut h = Heap::new(seed);
            h.run(base / 2 + i as u32 * 64);
        }
    }
}

/// Empty cached pages that were `MADV_DONTNEED`'d must rebuild `local_free`
/// on the next allocate (`collect` then malloc).
#[test]
fn collect_then_malloc_large_after_purge() {
    crate::init();
    unsafe {
        const N: usize = 256 * 1024;
        let mut bag: Vec<*mut u8> = Vec::new();
        for _ in 0..16 {
            let p = alloc::malloc(N);
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0xAB, N);
            bag.push(p);
        }
        for p in bag {
            alloc::free(p);
        }
        alloc::collect(false);
        let p = alloc::malloc(N);
        assert!(!p.is_null());
        core::ptr::write_bytes(p, 0xCD, N);
        alloc::free(p);
    }
}

/// Large/over-aligned ops (64 KiB / 256 KiB classes, up to 4 KiB align).
#[test]
fn fuzz_heap_ops_aggressive() {
    let extra = chaos_steps();
    let seed0 = chaos_seed();
    let seeds = [seed0, seed0 ^ 0x9E37_79B9_7F4A_7C15, 99, 0xDEAD_BEEF];
    let base = if extra == 0 { 3_072 } else { extra };
    unsafe {
        for &seed in &seeds {
            let mut h = Heap::aggressive(seed);
            h.run(base);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn chaos_threads() {
    if qemu_user() {
        return;
    }
    use std::thread;
    let extra = chaos_steps();
    let steps = if extra == 0 { 512 } else { extra / 4 }.max(64);
    let seed = chaos_seed();
    let n = 4usize;
    let mut joins = Vec::new();
    for t in 0..n {
        joins.push(thread::spawn(move || unsafe {
            let mut h = Heap::new(seed.wrapping_mul(0x1000_0001).wrapping_add(t as u64 + 1));
            h.run(steps);
        }));
    }
    for j in joins {
        j.join().expect("chaos worker panicked");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn chaos_cross_thread_free() {
    if qemu_user() {
        return;
    }
    use std::sync::{Arc, Mutex};
    use std::thread;
    crate::init();
    let heap = unsafe { crate::heap_new() };
    assert!(!heap.is_null());
    use core::sync::atomic::AtomicPtr;
    let bag: Arc<Mutex<Vec<(AtomicPtr<u8>, usize, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let seed = chaos_seed() ^ 0xC0FFEE;
    {
        let bag = Arc::clone(&bag);
        let heap = AtomicPtr::new(heap);
        thread::spawn(move || unsafe {
            let heap = heap.into_inner();
            let mut rng = Rng(seed);
            let mut local = Vec::new();
            for _ in 0..256 {
                let n = rng.usize(8, 128);
                let tag = rng.next_u64();
                let p = crate::heap_malloc(heap, n);
                assert!(!p.is_null());
                paint(p, n, tag);
                local.push((AtomicPtr::new(p), n, tag));
            }
            bag.lock().unwrap().extend(local);
        })
        .join()
        .expect("producer");
    }
    let consumer = thread::spawn(move || unsafe {
        let items = core::mem::take(&mut *bag.lock().unwrap());
        for (p, n, tag) in items {
            let p = p.into_inner();
            check(p, n, tag, "xthread");
            alloc::free(p);
        }
    });
    consumer.join().expect("consumer");
    unsafe {
        crate::heap_destroy(heap);
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
#[test]
fn chaos_fork() {
    if qemu_user() {
        return;
    }
    crate::init();
    unsafe {
        let mut rng = Rng(chaos_seed() ^ 0xF0);
        for i in 0..16u32 {
            let n = rng.usize(16, 256);
            let tag = u64::from(i) ^ 0x1111;
            let p = alloc::malloc(n);
            assert!(!p.is_null());
            paint(p, n, tag);
            let pid = libc::fork();
            assert!(pid >= 0, "fork");
            if pid == 0 {
                let q = alloc::malloc(64);
                if !q.is_null() {
                    alloc::free(q);
                }
                check(p, n, tag, "child");
                alloc::free(p);
                libc::_exit(0);
            }
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
            assert!(
                libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0,
                "child {st}"
            );
            check(p, n, tag, "parent");
            alloc::free(p);
        }
    }
}

/// Multi-threaded `fork()`: worker threads hammer `SEG_LOCK` / `META_LOCK` /
/// `Heap.lock` / `malloc` / `free` concurrently while the main thread forks.
/// Verifies `atfork_prepare` / `atfork_parent` / `atfork_child` neither
/// deadlock nor leave torn metadata in the child.
#[cfg(all(unix, not(target_arch = "wasm32")))]
#[test]
fn chaos_multithreaded_fork() {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    if qemu_user() {
        return;
    }
    crate::init();
    let stop = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for tid in 0..4u64 {
        let stop = Arc::clone(&stop);
        workers.push(thread::spawn(move || {
            let mut rng = Rng(chaos_seed() ^ (0x5000 + tid));
            let mut it = 0u32;
            while !stop.load(Ordering::Relaxed) {
                unsafe {
                    let n = rng.usize(16, 4096);
                    let p = alloc::malloc(n);
                    if !p.is_null() {
                        *p = tid as u8;
                        let q = alloc::realloc(p, n + 128);
                        if !q.is_null() {
                            alloc::free(q);
                        } else {
                            alloc::free(p);
                        }
                    }
                    if it.is_multiple_of(16) {
                        let h = crate::heap_new();
                        if !h.is_null() {
                            let hp = crate::heap_malloc(h, 256);
                            if !hp.is_null() {
                                alloc::free(hp);
                            }
                            crate::heap_destroy(h);
                        }
                    }
                }
                it = it.wrapping_add(1);
            }
        }));
    }

    unsafe {
        let mut rng = Rng(chaos_seed() ^ 0xF1);
        for i in 0..16u32 {
            let n = rng.usize(32, 512);
            let tag = u64::from(i) ^ 0x2222;
            let p = alloc::malloc(n);
            assert!(!p.is_null());
            paint(p, n, tag);
            let pid = libc::fork();
            assert!(pid >= 0, "fork");
            if pid == 0 {
                // Exercise malloc/realloc/free, segment allocation, and explicit heaps in child.
                let mut ok = true;
                for sz in [16usize, 256, 4096, 65536] {
                    let q = alloc::malloc(sz);
                    if q.is_null() {
                        ok = false;
                        break;
                    }
                    core::ptr::write_bytes(q, 0x5A, sz);
                    let r = alloc::realloc(q, sz + 64);
                    if r.is_null() {
                        alloc::free(q);
                        ok = false;
                        break;
                    }
                    alloc::free(r);
                }
                let h = crate::heap_new();
                if h.is_null() {
                    ok = false;
                } else {
                    let hp = crate::heap_malloc(h, 128);
                    if hp.is_null() {
                        ok = false;
                    } else {
                        alloc::free(hp);
                    }
                    crate::heap_destroy(h);
                }
                check(p, n, tag, "mt-child");
                alloc::free(p);
                libc::_exit(if ok { 0 } else { 2 });
            }
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
            assert!(
                libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0,
                "mt-fork child {st}"
            );
            check(p, n, tag, "mt-parent");
            alloc::free(p);
        }
    }

    stop.store(true, Ordering::Release);
    for w in workers {
        w.join().expect("mt-fork worker");
    }
}

#[cfg(target_pointer_width = "64")]
#[test]
fn prop_higher_half_page_map_key_random() {
    use crate::layout::{page_map_split, PAGE_MAP_L1_BITS, PAGE_MAP_L2_BITS};
    use crate::SLICE_SHIFT;

    const BASE: usize = 0xFFFF_8000_0000_0000;
    const L1_LIMIT: usize = 1usize << PAGE_MAP_L1_BITS;
    let mut rng = Rng(chaos_seed() ^ 0xA147_0001);

    for _ in 0..4096 {
        let off = (rng.next_u64() as usize) & ((1usize << 47) - 1);
        let va = BASE.wrapping_add(off);
        let key = va.checked_sub(BASE).unwrap_or(usize::MAX);
        assert_eq!(key, off);
        let (l1, _) = page_map_split(key, SLICE_SHIFT, PAGE_MAP_L2_BITS);
        assert!(l1 < L1_LIMIT, "higher-half va={va:#x} l1={l1}");

        // Lower-half foreign address must always map past L1_LIMIT.
        let low = (rng.next_u64() as usize) & ((1usize << 47) - 1);
        let low_key = low.checked_sub(BASE).unwrap_or(usize::MAX);
        let (l1_low, _) = page_map_split(low_key, SLICE_SHIFT, PAGE_MAP_L2_BITS);
        assert!(l1_low >= L1_LIMIT, "lower-half va={low:#x} l1={l1_low}");
    }
}

#[test]
fn prop_uefi_slice_trim_random() {
    let mut rng = Rng(chaos_seed() ^ 0xA147_0002);
    for _ in 0..4096 {
        let raw_page = (rng.next_u64() & ((1u64 << 32) - 1)).max(1);
        let raw_phys = raw_page * 4096;
        let align_pages = [1usize, 16, 128][rng.usize(0, 2)];
        let need_pages = [1usize, 4, 16, 128][rng.usize(0, 3)];
        let align_bytes = (align_pages as u64) * 4096;
        let total_pages = need_pages + (align_pages - 1);

        let aligned = (raw_phys + align_bytes - 1) & !(align_bytes - 1);
        let lead_pages = ((aligned - raw_phys) / 4096) as usize;
        let trail_pages = (align_pages - 1) - lead_pages;
        assert_eq!(aligned % align_bytes, 0);
        assert_eq!(lead_pages + need_pages + trail_pages, total_pages);
        assert!(aligned + (need_pages as u64) * 4096 <= raw_phys + (total_pages as u64) * 4096);
    }
}

#[test]
fn prop_static_page_pool_churn_random() {
    use crate::os::platform::{StaticPagePool, PROT_NONE, PROT_READ, PROT_WRITE};

    let pool: StaticPagePool<32, 4096> = StaticPagePool::new();
    let mut live: Vec<(*mut u8, usize)> = Vec::new();
    let mut rng = Rng(chaos_seed() ^ 0xA147_0003);

    for _ in 0..1024 {
        let op = rng.usize(0, 99);
        if (op < 55 || live.is_empty()) && live.len() < 16 {
            let pages = rng.usize(1, 6);
            let align = if rng.usize(0, 3) == 0 { 8192 } else { 4096 };
            let size = pages * 4096;
            let p = pool.alloc_aligned(size, align, PROT_READ | PROT_WRITE);
            if !p.is_null() {
                assert_eq!(p.addr() & (align - 1), 0);
                assert!(pool.contains(p));
                // Check non-overlap with all live regions.
                let start = p.addr();
                let end = start + size;
                for &(lp, lsz) in &live {
                    let ls = lp.addr();
                    let le = ls + lsz;
                    assert!(end <= ls || start >= le, "StaticPagePool overlap");
                }
                live.push((p, size));
            }
        } else if op < 75 {
            let idx = rng.usize(0, live.len() - 1);
            let (p, _) = live[idx];
            unsafe {
                assert!(pool.set_prot(p, 4096, PROT_NONE));
                assert_eq!(pool.page_prot(p), Some(PROT_NONE));
                assert!(pool.set_prot(p, 4096, PROT_READ | PROT_WRITE));
                assert_eq!(pool.page_prot(p), Some(PROT_READ | PROT_WRITE));
            }
        } else {
            let idx = rng.usize(0, live.len() - 1);
            let (p, sz) = live.swap_remove(idx);
            unsafe {
                pool.free_pages(p, sz);
            }
            assert_eq!(pool.page_prot(p), None);
        }
    }

    for (p, sz) in live {
        unsafe {
            pool.free_pages(p, sz);
        }
    }
    // All 32 pages must be reclaimable after full drain.
    let full = pool.alloc_aligned(32 * 4096, 4096, PROT_READ | PROT_WRITE);
    assert!(!full.is_null());
    unsafe {
        pool.free_pages(full, 32 * 4096);
    }
}

#[cfg(feature = "kernel")]
#[test]
fn chaos_kernel_multicpu_remote_free_and_oom() {
    if qemu_user() {
        return;
    }
    use crate::os::kernel::{self, IrqGuard, KernelMemory};
    use crate::os::platform::{BackingMemory, PROT_READ, PROT_WRITE};

    struct SendPtr(*mut u8);
    // SAFETY: Ownership of the allocated block transfers from producer CPU
    // to consumer CPU for cross-CPU remote free testing.
    unsafe impl Send for SendPtr {}

    let steps = (chaos_steps() / 16).max(64) as usize;
    let mut handles = Vec::new();
    let mut txs = Vec::new();
    let mut rxs = Vec::new();
    const CPUS: usize = 4;
    for _ in 0..CPUS {
        let (tx, rx) = std::sync::mpsc::channel::<(SendPtr, usize, u64)>();
        txs.push(tx);
        rxs.push(rx);
    }

    for cpu in 0..CPUS {
        let tx = txs[(cpu + 1) % CPUS].clone();
        let rx = rxs.remove(0);
        handles.push(std::thread::spawn(move || {
            let mut rng = Rng(chaos_seed() ^ ((cpu as u64 + 1) * 0x517C_C1B7));
            for i in 0..steps {
                let _irq = IrqGuard::new();
                let n = rng.usize(1, 512);
                let tag = (cpu as u64) << 32 | (i as u64);
                unsafe {
                    let p = alloc::malloc(n);
                    assert!(!p.is_null());
                    assert_eq!(alloc::usable_size(p), n);
                    paint(p, n, tag);
                    tx.send((SendPtr(p), n, tag)).unwrap();
                }
                // Exercise early-boot pool OOM path (request > 256 KiB returns null without panic).
                if i % 32 == 0 && !kernel::is_vmm_ready() {
                    let oom = unsafe {
                        KernelMemory::alloc_aligned(512 * 1024, 4096, PROT_READ | PROT_WRITE, 0)
                    };
                    assert!(oom.is_null());
                }
            }
            drop(tx);
            let mut count = 0usize;
            for (SendPtr(p), n, tag) in rx {
                let _irq = IrqGuard::new();
                unsafe {
                    check(p, n, tag, "kernel-chaos-remote-free");
                    alloc::free(p);
                }
                count += 1;
            }
            assert_eq!(count, steps);
        }));
    }
    drop(txs);
    for h in handles {
        h.join().expect("kernel chaos worker");
    }
}
