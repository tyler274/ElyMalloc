//! Differential Linux glibc vs. `ElyMalloc` C-ABI benchmark harness.
//!
//! Measures real host `libc::{malloc, calloc, realloc, free, posix_memalign}`
//! against `elymalloc_core::alloc` in the same process with fixed warm-up and
//! iteration counts, reporting latency (`ns/op`), throughput (`ops/sec`),
//! `elymalloc/glibc` speedup ratio, kernel `uname` release, and `/proc/self/status`
//! `VmRSS` / `VmHWM` KiB as strict JSON (`elymalloc-glibc-diff/v1`).

use core::ptr;
use elymalloc_core::alloc as mi;
use std::time::Instant;

const SCHEMA: &str = "elymalloc-glibc-diff/v1";

#[derive(Clone, Copy)]
struct Metric {
    ns_total: u64,
    ops: u64,
    rss_kib_after: u64,
    hwm_kib_after: u64,
}

impl Metric {
    fn ns_per_op(self) -> f64 {
        if self.ops == 0 {
            0.0
        } else {
            self.ns_total as f64 / self.ops as f64
        }
    }

    fn ops_per_sec(self) -> f64 {
        if self.ns_total == 0 {
            0.0
        } else {
            (self.ops as f64 * 1_000_000_000.0) / self.ns_total as f64
        }
    }
}

fn read_proc_status_kib(key: &str) -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(txt) = std::fs::read_to_string("/proc/self/status") {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix(key) {
                    if let Some(tok) = rest.split_whitespace().next() {
                        if let Ok(val) = tok.parse::<u64>() {
                            return val;
                        }
                    }
                }
            }
        }
    }
    let _ = key;
    0
}

fn kernel_release() -> String {
    #[cfg(unix)]
    unsafe {
        let mut uts: libc::utsname = core::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let bytes = core::ffi::CStr::from_ptr(uts.release.as_ptr()).to_bytes();
            return String::from_utf8_lossy(bytes).into_owned();
        }
    }
    "unknown".to_string()
}

fn measure(ops: u64, mut warmup: impl FnMut(), mut body: impl FnMut()) -> Metric {
    warmup();
    let t0 = Instant::now();
    body();
    let ns_total = t0.elapsed().as_nanos() as u64;
    Metric {
        ns_total,
        ops,
        rss_kib_after: read_proc_status_kib("VmRSS:"),
        hwm_kib_after: read_proc_status_kib("VmHWM:"),
    }
}

fn host_preload_detected() -> bool {
    #[cfg(target_os = "linux")]
    {
        for p in ["/etc/ld.so.preload", "/etc/ld-nix.so.preload"] {
            if let Ok(txt) = std::fs::read_to_string(p) {
                if txt
                    .lines()
                    .any(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn main() {
    let scale = std::env::var("BENCH_SCALE")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1);

    let workloads: Vec<(&str, u64, Metric, Metric)> = vec![
        bench_malloc_free("malloc_free_16", 16, 200_000 / scale),
        bench_malloc_free("malloc_free_64", 64, 200_000 / scale),
        bench_malloc_free("malloc_free_1024", 1024, 100_000 / scale),
        bench_malloc_free("malloc_free_65536", 65_536, 10_000 / scale),
        bench_calloc("calloc_64", 64, 100_000 / scale),
        bench_realloc("realloc_16_4096", 16, 4096, 50_000 / scale),
        bench_posix_memalign("posix_memalign_64", 64, 256, 100_000 / scale),
    ];

    let rel = kernel_release();
    let preload = host_preload_detected();
    println!("{{");
    println!("  \"schema\": \"{SCHEMA}\",");
    println!("  \"kernel_release\": \"{}\",", json_escape(&rel));
    println!("  \"host_preload_detected\": {preload},");
    println!("  \"rss_kib_end\": {},", read_proc_status_kib("VmRSS:"));
    println!("  \"hwm_kib_end\": {},", read_proc_status_kib("VmHWM:"));
    println!("  \"workloads\": [");
    for (idx, (name, ops, ely, gl)) in workloads.iter().enumerate() {
        let ratio = if gl.ns_total == 0 {
            0.0
        } else {
            ely.ns_per_op() / gl.ns_per_op()
        };
        let comma = if idx + 1 < workloads.len() { "," } else { "" };
        println!(
            "    {{\"name\":\"{name}\",\"ops\":{ops},\"elymalloc\":{{\"ns_total\":{},\"ns_per_op\":{:.2},\"ops_per_sec\":{:.0},\"rss_kib\":{},\"hwm_kib\":{}}},\"glibc\":{{\"ns_total\":{},\"ns_per_op\":{:.2},\"ops_per_sec\":{:.0},\"rss_kib\":{},\"hwm_kib\":{}}},\"latency_ratio_ely_over_glibc\":{ratio:.3}}}{comma}",
            ely.ns_total,
            ely.ns_per_op(),
            ely.ops_per_sec(),
            ely.rss_kib_after,
            ely.hwm_kib_after,
            gl.ns_total,
            gl.ns_per_op(),
            gl.ops_per_sec(),
            gl.rss_kib_after,
            gl.hwm_kib_after
        );
    }
    println!("  ],");
    println!("  \"all_ok\": true");
    println!("}}");
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn bench_malloc_free(
    name: &'static str,
    size: usize,
    ops: u64,
) -> (&'static str, u64, Metric, Metric) {
    let ops = ops.max(1);
    let ely = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let p = mi::malloc(size);
                assert!(!p.is_null());
                ptr::write_volatile(p, 1);
                mi::free(p);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = mi::malloc(size);
                assert!(!p.is_null());
                ptr::write_volatile(p, 1);
                mi::free(p);
            }
        },
    );
    let gl = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let p = libc::malloc(size) as *mut u8;
                assert!(!p.is_null());
                ptr::write_volatile(p, 1);
                libc::free(p as *mut libc::c_void);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = libc::malloc(size) as *mut u8;
                assert!(!p.is_null());
                ptr::write_volatile(p, 1);
                libc::free(p as *mut libc::c_void);
            }
        },
    );
    (name, ops, ely, gl)
}

fn bench_calloc(name: &'static str, size: usize, ops: u64) -> (&'static str, u64, Metric, Metric) {
    let ops = ops.max(1);
    let ely = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let p = mi::calloc(1, size);
                assert!(!p.is_null());
                ptr::read_volatile(p);
                mi::free(p);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = mi::calloc(1, size);
                assert!(!p.is_null());
                ptr::read_volatile(p);
                mi::free(p);
            }
        },
    );
    let gl = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let p = libc::calloc(1, size) as *mut u8;
                assert!(!p.is_null());
                ptr::read_volatile(p);
                libc::free(p as *mut libc::c_void);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = libc::calloc(1, size) as *mut u8;
                assert!(!p.is_null());
                ptr::read_volatile(p);
                libc::free(p as *mut libc::c_void);
            }
        },
    );
    (name, ops, ely, gl)
}

fn bench_realloc(
    name: &'static str,
    old: usize,
    new: usize,
    ops: u64,
) -> (&'static str, u64, Metric, Metric) {
    let ops = ops.max(1);
    let ely = measure(
        ops,
        || unsafe {
            for _ in 0..128 {
                let p = mi::malloc(old);
                assert!(!p.is_null());
                ptr::write_volatile(p, 7);
                let q = mi::realloc(p, new);
                assert!(!q.is_null());
                ptr::read_volatile(q);
                mi::free(q);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = mi::malloc(old);
                assert!(!p.is_null());
                ptr::write_volatile(p, 7);
                let q = mi::realloc(p, new);
                assert!(!q.is_null());
                ptr::read_volatile(q);
                mi::free(q);
            }
        },
    );
    let gl = measure(
        ops,
        || unsafe {
            for _ in 0..128 {
                let p = libc::malloc(old) as *mut u8;
                assert!(!p.is_null());
                ptr::write_volatile(p, 7);
                let q = libc::realloc(p as *mut libc::c_void, new) as *mut u8;
                assert!(!q.is_null());
                ptr::read_volatile(q);
                libc::free(q as *mut libc::c_void);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let p = libc::malloc(old) as *mut u8;
                assert!(!p.is_null());
                ptr::write_volatile(p, 7);
                let q = libc::realloc(p as *mut libc::c_void, new) as *mut u8;
                assert!(!q.is_null());
                ptr::read_volatile(q);
                libc::free(q as *mut libc::c_void);
            }
        },
    );
    (name, ops, ely, gl)
}

fn bench_posix_memalign(
    name: &'static str,
    align: usize,
    size: usize,
    ops: u64,
) -> (&'static str, u64, Metric, Metric) {
    let ops = ops.max(1);
    let ely = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let mut out = ptr::null_mut();
                assert_eq!(mi::posix_memalign(&mut out, align, size), 0);
                ptr::write_volatile(out, 3);
                mi::free(out);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let mut out = ptr::null_mut();
                assert_eq!(mi::posix_memalign(&mut out, align, size), 0);
                ptr::write_volatile(out, 3);
                mi::free(out);
            }
        },
    );
    let gl = measure(
        ops,
        || unsafe {
            for _ in 0..256 {
                let mut out: *mut libc::c_void = ptr::null_mut();
                assert_eq!(libc::posix_memalign(&mut out, align, size), 0);
                ptr::write_volatile(out as *mut u8, 3);
                libc::free(out);
            }
        },
        || unsafe {
            for _ in 0..ops {
                let mut out: *mut libc::c_void = ptr::null_mut();
                assert_eq!(libc::posix_memalign(&mut out, align, size), 0);
                ptr::write_volatile(out as *mut u8, 3);
                libc::free(out);
            }
        },
    );
    (name, ops, ely, gl)
}
