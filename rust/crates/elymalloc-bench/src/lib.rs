//! Pure-safe differential benchmark and profiling harness for `ElyMalloc`.
//!
//! Compares `ExecDomain::Kernel` against userspace `relibc`
//! (`ExecDomain::Userspace`) profiles across arena, slab-burst,
//! quarantine-pressure, and cross-CCD `GF(2)` cut-rank workloads, verifying
//! every `elymalloc_atg_bounds` invariant with zero `unsafe` code and zero
//! external JSON dependencies.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use core::fmt::Write as _;
use elymalloc_atg_bounds::{
    cross_ccd_cut_rank, gf2_rank, run_differential_suite, AtgArenaBudget, BudgetError,
    DifferentialProfile, ExecDomain, MAX_SLOW_PATH_OPS,
};

/// Schema identifier emitted by [`render_report_json`].
pub const REPORT_SCHEMA: &str = "elymalloc-diff-bench/v1";

/// Maximum permitted internal fragmentation ratio in basis points (25.00%).
pub const MAX_FRAGMENTATION_BPS: u32 = 2_500;

/// Small-object slab-burst request pattern (bytes).
pub const SLAB_BURST_WORKLOAD: [usize; 16] = [
    8, 16, 24, 32, 48, 64, 80, 96, 128, 16, 32, 64, 24, 48, 96, 128,
];

/// Result of one differential workload run for a single execution domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkloadResult {
    /// Workload identifier.
    pub workload: &'static str,
    /// Execution domain (`Kernel` vs `Userspace` `relibc`).
    pub domain: ExecDomain,
    /// Number of allocation requests executed.
    pub allocs: usize,
    /// Cumulative rounded block bytes allocated.
    pub total_bytes: usize,
    /// Peak active bytes (`live + remote_pending`).
    pub peak_bytes: usize,
    /// Internal fragmentation ratio in basis points.
    pub frag_bps: u32,
    /// Remote-free queue high-water mark.
    pub remote_hwm: usize,
    /// Configured remote-free queue capacity.
    pub remote_cap: usize,
    /// Whether an intentional overflow probe failed closed with `RemoteQueueFull`.
    pub overflow_rejected: bool,
    /// Maximum step count of any single operation.
    pub max_op_steps: u32,
    /// Total modeled operation steps.
    pub ops: u64,
    /// Balanced cross-CCD `GF(2)` cut-rank (`n=4, k=2`).
    pub ccd_cut_rank: usize,
    /// Exact byte-conservation check at end of workload.
    pub conserved: bool,
    /// Whether all ATG-bounds invariants passed for this workload.
    pub ok: bool,
}

/// Complete differential benchmark report covering all workloads and domains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DifferentialReport {
    /// Schema string (`REPORT_SCHEMA`).
    pub schema: &'static str,
    /// Baseline `elymalloc_atg_bounds` suite profiles (`[kernel, userspace]`).
    pub baseline: [DifferentialProfile; 2],
    /// Detailed per-workload results (`Kernel` and `Userspace` pairs).
    pub workloads: Vec<WorkloadResult>,
    /// Verified cross-CCD topology cut-rank checks (`n = 2, 4, 8`).
    pub ccd_checks_ok: bool,
    /// Verified `GF(2)` linear-rank matrix check.
    pub gf2_rank_ok: bool,
    /// True iff every workload, conservation, and bound invariant passed.
    pub all_ok: bool,
}

fn frag_bps(slack: usize, total: usize) -> u32 {
    if total == 0 {
        0
    } else {
        ((slack as u128 * 10_000) / total as u128) as u32
    }
}

fn check_ok(r: &WorkloadResult) -> bool {
    r.conserved
        && r.remote_hwm <= r.remote_cap
        && r.max_op_steps <= MAX_SLOW_PATH_OPS
        && r.frag_bps <= MAX_FRAGMENTATION_BPS
        && r.ccd_cut_rank == 2
}

fn from_profile(workload: &'static str, p: DifferentialProfile) -> WorkloadResult {
    let mut r = WorkloadResult {
        workload,
        domain: p.domain,
        allocs: p.alloc_count,
        total_bytes: p.total_allocated_bytes,
        peak_bytes: p.peak_live_bytes,
        frag_bps: p.fragmentation_bps,
        remote_hwm: p.remote_high_water,
        remote_cap: p.remote_cap,
        overflow_rejected: false,
        max_op_steps: p.max_single_op_steps,
        ops: p.ops_executed,
        ccd_cut_rank: p.ccd_cut_rank_balanced,
        conserved: p.conserved,
        ok: false,
    };
    r.ok = check_ok(&r);
    r
}

fn run_slab_burst(domain: ExecDomain) -> Result<WorkloadResult, BudgetError> {
    let mut budget = AtgArenaBudget::new(domain);
    let mut blocks = [0usize; SLAB_BURST_WORKLOAD.len()];
    for (i, &req) in SLAB_BURST_WORKLOAD.iter().enumerate() {
        blocks[i] = budget.alloc(req)?.block_bytes;
    }
    // Alternate local frees and cross-thread remote frees, draining at end.
    for (i, &blk) in blocks.iter().enumerate() {
        if i % 2 == 0 {
            budget.free_local(blk)?;
        } else {
            budget.free_remote(blk)?;
        }
    }
    budget.drain_remote()?;

    let mut r = WorkloadResult {
        workload: "slab_burst",
        domain,
        allocs: SLAB_BURST_WORKLOAD.len(),
        total_bytes: budget.total_allocated_bytes(),
        peak_bytes: budget.peak_live_bytes(),
        frag_bps: frag_bps(budget.total_slack_bytes(), budget.total_allocated_bytes()),
        remote_hwm: budget.remote_high_water(),
        remote_cap: budget.remote_cap(),
        overflow_rejected: false,
        max_op_steps: budget.max_single_op_steps(),
        ops: budget.ops_executed(),
        ccd_cut_rank: cross_ccd_cut_rank(2, 4, 2).unwrap_or(0),
        conserved: budget.is_conserved() && budget.live_bytes() == 0,
        ok: false,
    };
    r.ok = check_ok(&r);
    Ok(r)
}

fn run_quarantine_pressure(domain: ExecDomain) -> Result<WorkloadResult, BudgetError> {
    let mut budget = AtgArenaBudget::new(domain);
    let cap = budget.remote_cap();
    let total_allocs = cap + 1;
    let mut blocks = Vec::with_capacity(total_allocs);
    for i in 0..total_allocs {
        // Cycle through representative small/medium sizes.
        let req = match i % 4 {
            0 => 32,
            1 => 64,
            2 => 192,
            _ => 512,
        };
        blocks.push(budget.alloc(req)?.block_bytes);
    }
    for &blk in &blocks[..cap] {
        budget.free_remote(blk)?;
    }
    let overflow_rejected = matches!(
        budget.free_remote(blocks[cap]),
        Err(BudgetError::RemoteQueueFull)
    );
    budget.drain_remote()?;
    // Free the one block rejected above via local path to verify full conservation.
    budget.free_local(blocks[cap])?;

    let mut r = WorkloadResult {
        workload: "quarantine_pressure",
        domain,
        allocs: total_allocs,
        total_bytes: budget.total_allocated_bytes(),
        peak_bytes: budget.peak_live_bytes(),
        frag_bps: frag_bps(budget.total_slack_bytes(), budget.total_allocated_bytes()),
        remote_hwm: budget.remote_high_water(),
        remote_cap: cap,
        overflow_rejected,
        max_op_steps: budget.max_single_op_steps(),
        ops: budget.ops_executed(),
        ccd_cut_rank: cross_ccd_cut_rank(2, 4, 2).unwrap_or(0),
        conserved: budget.is_conserved() && budget.live_bytes() == 0,
        ok: false,
    };
    r.ok = check_ok(&r) && overflow_rejected && r.remote_hwm == cap;
    Ok(r)
}

fn verify_cross_ccd_topologies() -> bool {
    for &(n, k) in &[(2usize, 1usize), (4, 2), (8, 4)] {
        for a in 0..=n {
            let (Some(r), Some(rc)) =
                (cross_ccd_cut_rank(a, n, k), cross_ccd_cut_rank(n - a, n, k))
            else {
                return false;
            };
            if r != rc || r > k || r > n - k {
                return false;
            }
        }
        if cross_ccd_cut_rank(0, n, k) != Some(0) || cross_ccd_cut_rank(n, n, k) != Some(0) {
            return false;
        }
    }
    // Reject invalid code parameters fail-closed.
    cross_ccd_cut_rank(1, 4, 5).is_none() && cross_ccd_cut_rank(5, 4, 2).is_none()
}

fn verify_gf2_rank() -> bool {
    gf2_rank(&[0b0001, 0b0010, 0b0100], 4) == 3
        && gf2_rank(&[0b1010, 0b0110, 0b1100], 4) == 2
        && gf2_rank(&[0b0000], 4) == 0
}

/// Runs the complete differential kernel-vs-userspace `relibc` suite.
pub fn run_report() -> Result<DifferentialReport, BudgetError> {
    let baseline = run_differential_suite()?;
    let workloads = vec![
        from_profile("arena_baseline", baseline[0]),
        from_profile("arena_baseline", baseline[1]),
        run_slab_burst(ExecDomain::Kernel)?,
        run_slab_burst(ExecDomain::Userspace)?,
        run_quarantine_pressure(ExecDomain::Kernel)?,
        run_quarantine_pressure(ExecDomain::Userspace)?,
    ];

    let ccd_checks_ok = verify_cross_ccd_topologies();
    let gf2_rank_ok = verify_gf2_rank();
    let all_ok = ccd_checks_ok
        && gf2_rank_ok
        && baseline[0].remote_cap < baseline[1].remote_cap
        && baseline[0].total_allocated_bytes == baseline[1].total_allocated_bytes
        && workloads.iter().all(|w| w.ok);

    Ok(DifferentialReport {
        schema: REPORT_SCHEMA,
        baseline,
        workloads,
        ccd_checks_ok,
        gf2_rank_ok,
        all_ok,
    })
}

fn domain_label(domain: ExecDomain) -> &'static str {
    match domain {
        ExecDomain::Kernel => "kernel",
        ExecDomain::Userspace => "userspace-relibc",
    }
}

/// Renders `report` as canonical deterministic JSON (fixed key ordering).
#[must_use]
pub fn render_report_json(report: &DifferentialReport) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("{\n");
    let _ = writeln!(out, "  \"schema\": \"{}\",", report.schema);
    let _ = writeln!(out, "  \"all_ok\": {},", report.all_ok);
    let _ = writeln!(out, "  \"ccd_checks_ok\": {},", report.ccd_checks_ok);
    let _ = writeln!(out, "  \"gf2_rank_ok\": {},", report.gf2_rank_ok);
    out.push_str("  \"workloads\": [\n");
    for (i, w) in report.workloads.iter().enumerate() {
        let comma = if i + 1 < report.workloads.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    {{\"workload\": \"{}\", \"domain\": \"{}\", \"allocs\": {}, \"total_bytes\": {}, \"peak_bytes\": {}, \"frag_bps\": {}, \"remote_hwm\": {}, \"remote_cap\": {}, \"overflow_rejected\": {}, \"max_op_steps\": {}, \"ops\": {}, \"ccd_cut_rank\": {}, \"conserved\": {}, \"ok\": {}}}{}",
            w.workload,
            domain_label(w.domain),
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
            w.ok,
            comma,
        );
    }
    out.push_str("  ]\n");
    out.push('}');
    out
}

/// Error returned by [`verify_against_baseline`] on invariant failure or metric drift.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaselineError {
    /// Current report failed internal ATG-bounds invariants (`!all_ok`).
    InvariantFailure,
    /// Baseline JSON schema did not match [`REPORT_SCHEMA`].
    SchemaMismatch,
    /// Canonical JSON output drifted from the committed baseline at 1-based `line`.
    ContentMismatch {
        /// 1-based line number of the first divergence.
        line: usize,
    },
}

/// Strictly compares `report` against a committed canonical baseline JSON file.
///
/// Fails closed if any invariant failed, the schema mismatches, or any metric
/// line (including `frag_bps`, `ops`, `max_op_steps`, `remote_hwm`, or line
/// count) diverges from `expected_json`.
pub fn verify_against_baseline(
    report: &DifferentialReport,
    expected_json: &str,
) -> Result<(), BaselineError> {
    if !report.all_ok || !report.ccd_checks_ok || !report.gf2_rank_ok {
        return Err(BaselineError::InvariantFailure);
    }
    let expected = expected_json.trim();
    if !expected.contains(&format!("\"schema\": \"{REPORT_SCHEMA}\"")) {
        return Err(BaselineError::SchemaMismatch);
    }
    let actual = render_report_json(report);
    let mut exp_lines = expected.lines();
    let mut act_lines = actual.lines();
    let mut line_no = 1usize;
    loop {
        match (exp_lines.next(), act_lines.next()) {
            (None, None) => return Ok(()),
            (Some(e), Some(a)) if e.trim_end() == a.trim_end() => {
                line_no += 1;
            }
            _ => return Err(BaselineError::ContentMismatch { line: line_no }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_passes_all_invariants_and_matches_baseline() {
        let report = run_report().expect("differential report must succeed");
        assert!(report.all_ok);
        assert!(report.ccd_checks_ok);
        assert!(report.gf2_rank_ok);
        assert_eq!(report.schema, REPORT_SCHEMA);
        assert_eq!(report.workloads.len(), 6);
        assert_eq!(
            report.baseline[0].total_allocated_bytes,
            report.baseline[1].total_allocated_bytes
        );
        assert!(report.baseline[0].remote_cap < report.baseline[1].remote_cap);
    }

    #[test]
    fn quarantine_pressure_fails_closed_at_exact_cap() {
        for domain in [ExecDomain::Kernel, ExecDomain::Userspace] {
            let r = run_quarantine_pressure(domain).expect("quarantine run must succeed");
            assert!(r.overflow_rejected);
            assert!(r.conserved);
            assert!(r.ok);
            assert_eq!(r.remote_hwm, r.remote_cap);
        }
    }

    #[test]
    fn json_output_is_byte_for_byte_deterministic() {
        let r1 = run_report().unwrap();
        let r2 = run_report().unwrap();
        let j1 = render_report_json(&r1);
        let j2 = render_report_json(&r2);
        assert_eq!(j1, j2);
        assert!(j1.contains("\"schema\": \"elymalloc-diff-bench/v1\""));
        assert!(j1.contains("\"domain\": \"userspace-relibc\""));
        assert!(j1.contains("\"domain\": \"kernel\""));
        assert!(j1.contains("\"all_ok\": true"));
    }

    #[test]
    fn cross_ccd_and_gf2_helpers_pass() {
        assert!(verify_cross_ccd_topologies());
        assert!(verify_gf2_rank());
    }

    #[test]
    fn committed_baseline_matches_and_detects_drift() {
        let baseline = include_str!("../baselines/elymalloc-diff-bench-v1.json");
        let report = run_report().expect("differential report must succeed");
        assert_eq!(verify_against_baseline(&report, baseline), Ok(()));

        let bad_schema = baseline.replace(REPORT_SCHEMA, "elymalloc-diff-bench/v999");
        assert_eq!(
            verify_against_baseline(&report, &bad_schema),
            Err(BaselineError::SchemaMismatch)
        );

        let drifted = baseline.replace("\"frag_bps\": 1427", "\"frag_bps\": 1426");
        assert!(matches!(
            verify_against_baseline(&report, &drifted),
            Err(BaselineError::ContentMismatch { .. })
        ));

        let truncated = &baseline[..baseline.len() / 2];
        assert!(matches!(
            verify_against_baseline(&report, truncated),
            Err(BaselineError::ContentMismatch { .. })
        ));

        let mut bad_report = report;
        bad_report.all_ok = false;
        assert_eq!(
            verify_against_baseline(&bad_report, baseline),
            Err(BaselineError::InvariantFailure)
        );
    }
}
