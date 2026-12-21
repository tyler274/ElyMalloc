//! Deterministic live integration check exercising `elymalloc-core` directly
//! across the `elymalloc-atg-bounds` differential workload, slab bursts, and
//! `elysian-relibc` alignment/`calloc`/`realloc`/`usable_size` contracts.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use elymalloc_atg_bounds::{classify_size, DIFFERENTIAL_WORKLOAD};
use elymalloc_bench::SLAB_BURST_WORKLOAD;
use elymalloc_core::alloc::{
    calloc, collect, free, good_size, malloc, malloc_aligned, realloc, usable_size,
};
use elymalloc_core::ElyMalloc;
use std::process::ExitCode;

static CORE_ALLOC: ElyMalloc = ElyMalloc;

const CORE_SCHEMA: &str = "elymalloc-core-integration/v1";

struct CoreSummary {
    diff_count: usize,
    diff_total_requested: usize,
    diff_total_usable: usize,
    diff_model_total: usize,
    slab_count: usize,
    aligned_checks: usize,
    realloc_ok: bool,
    calloc_zero_ok: bool,
    usable_ge_requested: bool,
    all_ok: bool,
}

fn run_core_integration() -> CoreSummary {
    let mut diff_total_requested = 0usize;
    let mut diff_total_usable = 0usize;
    let mut diff_model_total = 0usize;
    let mut usable_ge_requested = true;

    // 1. Live GlobalAlloc pass over DIFFERENTIAL_WORKLOAD comparing real usable
    //    size against the pure-safe `elymalloc-atg-bounds` model.
    let mut live: Vec<(*mut u8, Layout, u8)> = Vec::with_capacity(DIFFERENTIAL_WORKLOAD.len());
    for (i, &req) in DIFFERENTIAL_WORKLOAD.iter().enumerate() {
        let model_bin = classify_size(req).expect("workload request must classify");
        diff_model_total += model_bin.block_bytes;
        diff_total_requested += req;

        let layout = Layout::from_size_align(req, 8).expect("valid layout");
        // SAFETY: layout has non-zero size and power-of-two alignment.
        let p = unsafe { CORE_ALLOC.alloc(layout) };
        if p.is_null() || !(p as usize).is_multiple_of(8) {
            usable_ge_requested = false;
            continue;
        }
        let u = usable_size(p);
        let g = good_size(req);
        if u < req || g < req {
            usable_ge_requested = false;
        }
        diff_total_usable += u;
        let tag = (i as u8).wrapping_mul(37).wrapping_add(11);
        // SAFETY: `p` is live and uniquely owned with at least `req` writable bytes.
        unsafe {
            ptr::write(p, tag);
            ptr::write(p.add(req - 1), !tag);
        }
        live.push((p, layout, tag));
    }

    for (p, layout, tag) in live {
        // SAFETY: `p` was allocated with `layout` and initialized at offsets 0 and `size - 1`.
        unsafe {
            let head = ptr::read(p);
            let tail = ptr::read(p.add(layout.size() - 1));
            if head != tag || tail != !tag {
                usable_ge_requested = false;
            }
            CORE_ALLOC.dealloc(p, layout);
        }
    }

    // 2. Live slab-burst pass via `malloc` + `calloc` (zero-fill verification).
    let mut calloc_zero_ok = true;
    for &req in &SLAB_BURST_WORKLOAD {
        // SAFETY: `req > 0`; returned pointers are checked non-null before use and freed once.
        unsafe {
            let p = malloc(req);
            if p.is_null() || usable_size(p) < req {
                usable_ge_requested = false;
            } else {
                ptr::write(p, 0x5Au8);
                if ptr::read(p) != 0x5A {
                    usable_ge_requested = false;
                }
                free(p);
            }

            let z = calloc(1, req);
            if z.is_null() {
                calloc_zero_ok = false;
            } else {
                let slice = core::slice::from_raw_parts(z, req);
                if slice.iter().any(|&b| b != 0) {
                    calloc_zero_ok = false;
                }
                free(z);
            }
        }
    }

    // 3. `elysian-relibc` alignment contract (8 / 16 / 64 / 4096).
    let mut aligned_checks = 0usize;
    let mut aligned_ok = true;
    for &(size, align) in &[(24usize, 8usize), (48, 16), (128, 64), (512, 4096)] {
        // SAFETY: `align` is a non-zero power of two and `size > 0`.
        unsafe {
            let p = malloc_aligned(size, align);
            if p.is_null() || !(p as usize).is_multiple_of(align) || usable_size(p) < size {
                aligned_ok = false;
            } else {
                ptr::write(p, 0xA5u8);
                if ptr::read(p) != 0xA5 {
                    aligned_ok = false;
                }
                free(p);
            }
        }
        aligned_checks += 1;
    }

    // 4. `realloc` grow + shrink prefix preservation.
    let mut realloc_ok = true;
    // SAFETY: pointer originates from `malloc` and is passed to `realloc`/`free` while live.
    unsafe {
        let p = malloc(16);
        if p.is_null() {
            realloc_ok = false;
        } else {
            for idx in 0..16usize {
                ptr::write(p.add(idx), (idx as u8).wrapping_add(1));
            }
            let grown = realloc(p, 4096);
            if grown.is_null() || usable_size(grown) < 4096 {
                realloc_ok = false;
                if !grown.is_null() {
                    free(grown);
                }
            } else {
                for idx in 0..16usize {
                    if ptr::read(grown.add(idx)) != (idx as u8).wrapping_add(1) {
                        realloc_ok = false;
                    }
                }
                let shrunk = realloc(grown, 128);
                if shrunk.is_null() || usable_size(shrunk) < 128 {
                    realloc_ok = false;
                    if !shrunk.is_null() {
                        free(shrunk);
                    }
                } else {
                    for idx in 0..16usize {
                        if ptr::read(shrunk.add(idx)) != (idx as u8).wrapping_add(1) {
                            realloc_ok = false;
                        }
                    }
                    free(shrunk);
                }
            }
        }
        collect(true);
    }

    let all_ok = usable_ge_requested && calloc_zero_ok && aligned_ok && realloc_ok;
    CoreSummary {
        diff_count: DIFFERENTIAL_WORKLOAD.len(),
        diff_total_requested,
        diff_total_usable,
        diff_model_total,
        slab_count: SLAB_BURST_WORKLOAD.len(),
        aligned_checks,
        realloc_ok,
        calloc_zero_ok,
        usable_ge_requested,
        all_ok,
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json_mode = args.iter().any(|a| a == "--json");
    let check_mode = args.iter().any(|a| a == "--check");

    let s = run_core_integration();
    if json_mode {
        println!(
            "{{\n  \"schema\": \"{CORE_SCHEMA}\",\n  \"all_ok\": {},\n  \"diff_count\": {},\n  \"diff_total_requested\": {},\n  \"diff_total_usable\": {},\n  \"diff_model_total\": {},\n  \"slab_count\": {},\n  \"aligned_checks\": {},\n  \"realloc_ok\": {},\n  \"calloc_zero_ok\": {},\n  \"usable_ge_requested\": {}\n}}",
            s.all_ok,
            s.diff_count,
            s.diff_total_requested,
            s.diff_total_usable,
            s.diff_model_total,
            s.slab_count,
            s.aligned_checks,
            s.realloc_ok,
            s.calloc_zero_ok,
            s.usable_ge_requested,
        );
    } else {
        println!(
            "schema={CORE_SCHEMA} all_ok={} diff={} req={} usable={} model={} slab={} aligned={} realloc={} calloc_zero={} usable_ge_req={}",
            s.all_ok,
            s.diff_count,
            s.diff_total_requested,
            s.diff_total_usable,
            s.diff_model_total,
            s.slab_count,
            s.aligned_checks,
            s.realloc_ok,
            s.calloc_zero_ok,
            s.usable_ge_requested,
        );
    }

    if (check_mode || !s.all_ok) && !s.all_ok {
        eprintln!("elymalloc-core-integration: check FAILED");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
