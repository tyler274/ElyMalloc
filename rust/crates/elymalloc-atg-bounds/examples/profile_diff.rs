use elymalloc_atg_bounds::run_differential_suite;

fn main() {
    let profiles = run_differential_suite().expect("differential profile must succeed");
    println!("domain,allocs,total_bytes,peak_bytes,frag_bps,remote_hwm,remote_cap,max_op_steps,ops,ccd_cut_rank,conserved");
    for p in profiles {
        println!(
            "{:?},{},{},{},{},{},{},{},{},{},{}",
            p.domain,
            p.alloc_count,
            p.total_allocated_bytes,
            p.peak_live_bytes,
            p.fragmentation_bps,
            p.remote_high_water,
            p.remote_cap,
            p.max_single_op_steps,
            p.ops_executed,
            p.ccd_cut_rank_balanced,
            p.conserved
        );
    }
}
