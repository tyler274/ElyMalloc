//! CLI entry point for the pure-safe `ElyMalloc` differential benchmark harness.

#![forbid(unsafe_code)]

use elymalloc_bench::{render_report_json, run_report, verify_against_baseline};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json_mode = args.iter().any(|a| a == "--json");
    let check_mode = args.iter().any(|a| a == "--check" || a == "--smoke");
    let mut baseline_path: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "--verify-baseline" {
            let Some(path) = args.get(i + 1) else {
                eprintln!("elymalloc-diff-bench: --verify-baseline requires a file path");
                return ExitCode::FAILURE;
            };
            baseline_path = Some(path.clone());
            i += 1;
        }
        i += 1;
    }

    let report = match run_report() {
        Ok(r) => r,
        Err(err) => {
            eprintln!("elymalloc-diff-bench: error: {err:?}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(path) = baseline_path {
        let expected = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("elymalloc-diff-bench: failed to read baseline {path}: {err}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(err) = verify_against_baseline(&report, &expected) {
            eprintln!("elymalloc-diff-bench: baseline check FAILED: {err:?}");
            return ExitCode::FAILURE;
        }
    }

    if json_mode {
        println!("{}", render_report_json(&report));
    } else {
        println!(
            "workload,domain,allocs,total_bytes,peak_bytes,frag_bps,remote_hwm,remote_cap,overflow_rejected,max_op_steps,ops,ccd_cut_rank,conserved,ok"
        );
        for w in &report.workloads {
            println!(
                "{},{:?},{},{},{},{},{},{},{},{},{},{},{},{}",
                w.workload,
                w.domain,
                w.allocs,
                w.total_bytes,
                w.peak_bytes,
                w.frag_bps,
                w.remote_hwm,
                w.remote_cap,
                w.overflow_rejected,
                w.max_op_steps,
                w.ops,
                w.ccd_cut_rank,
                w.conserved,
                w.ok
            );
        }
        println!(
            "summary schema={} all_ok={} ccd_checks_ok={} gf2_rank_ok={}",
            report.schema, report.all_ok, report.ccd_checks_ok, report.gf2_rank_ok
        );
    }

    if check_mode && !report.all_ok {
        eprintln!("elymalloc-diff-bench: invariant failure");
        return ExitCode::FAILURE;
    }
    if !report.all_ok {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
