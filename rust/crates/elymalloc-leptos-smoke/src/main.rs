//! Host and WASI use std `main`. `wasm32-unknown-unknown` also has std
//! (`any_spawner` / `reactive_graph`); export `smoke` for wasmtime.

#![forbid(unsafe_code)]

#[no_mangle]
pub extern "C" fn smoke() -> i32 {
    elymalloc_leptos_smoke::run()
}

fn main() {
    let rc = elymalloc_leptos_smoke::run();
    if rc != 0 {
        #[cfg(not(target_arch = "wasm32"))]
        eprintln!("elymalloc-leptos-smoke failed: {rc}");
        std::process::exit(rc);
    }
    println!("elymalloc-leptos-smoke ok");
}
