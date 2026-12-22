//! C ABI / LD_PRELOAD checks against `libmimalloc.so`.
//!
//! Compiles `rust/tests` and upstream `test/` smokes, then runs them with
//! `SO` preloaded. `INCLUDE` is the C `include/` tree. A second pass uses
//! the secure SONAME copy.
//!
//! On Linux the dynamic export table must contain every libc alias and
//! Itanium `operator new`/`delete` that `elymalloc-c` defines
//! ([`required_exports`]) and none of `MI_OVERRIDE_LIBC_EXTRAS`
//! ([`DENIED_LIBC_EXTRAS`]). `ABI_PROFILE=libc` (stock jemalloc in the
//! oracle) only requires the malloc family and runs the libc-only preload
//! smokes.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::process::run_ok;
use crate::{env_is_one, repo_root, rust_root};

/// Which export table `run` expects (`ABI_PROFILE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiProfile {
    /// Rewrite cdylib or C mimalloc (`MI_OVERRIDE_LIBC_EXTRAS=OFF`):
    /// libc aliases + Itanium operators + `mi_*`, libc extras denied.
    Mimalloc,
    /// Foreign allocator (stock jemalloc): malloc family only, extras denied.
    Libc,
}

impl AbiProfile {
    pub fn parse(raw: Option<&str>) -> Result<Self> {
        match raw.map(str::trim) {
            None | Some("") | Some("mimalloc") => Ok(Self::Mimalloc),
            Some("libc") => Ok(Self::Libc),
            Some(other) => bail!("ABI_PROFILE={other} (expected mimalloc or libc)"),
        }
    }

    fn from_env() -> Result<Self> {
        Self::parse(std::env::var("ABI_PROFILE").ok().as_deref())
    }
}

/// malloc family every preloadable allocator must define.
pub const REQUIRED_MALLOC: &[&str] = &["malloc", "calloc", "realloc", "free", "posix_memalign"];

/// libc aliases exported by `elymalloc-c/src/lib.rs` (and C mimalloc).
pub const REQUIRED_LIBC_ALIASES: &[&str] = &[
    "aligned_alloc",
    "memalign",
    "valloc",
    "pvalloc",
    "cfree",
    "_aligned_malloc",
    "malloc_size",
    "malloc_usable_size",
    "malloc_good_size",
    "free_sized",
    "free_aligned_sized",
];

/// `mi_*` entry points that prove the DSO is mimalloc-ABI.
pub const REQUIRED_MI: &[&str] = &["mi_malloc", "mi_free", "mi_usable_size", "mi_new"];

/// `MI_OVERRIDE_LIBC_EXTRAS`. Chromium's PartitionAlloc owns `realloc` in the
/// executable; a DSO that binds one of these to the preloaded allocator hands
/// PA a foreign pointer. They must come from libc.
pub const DENIED_LIBC_EXTRAS: &[&str] = &[
    "strdup",
    "strndup",
    "reallocarray",
    "reallocf",
    "reallocarr",
    "__libc_malloc",
    "__libc_calloc",
    "__libc_realloc",
    "__libc_free",
    "__libc_cfree",
    "__libc_memalign",
    "__libc_valloc",
    "__libc_pvalloc",
    "__posix_memalign",
];

/// Itanium mangled `operator new`/`delete` (`cxx_new_delete.rs`). `size_t`
/// mangles as `m` on LP64 and `j` on ILP32.
pub fn itanium_new_delete(pointer_width: u32) -> Vec<String> {
    let z = if pointer_width == 64 { 'm' } else { 'j' };
    let mut v: Vec<String> = [
        "_ZdlPv",
        "_ZdaPv",
        "_ZdlPvRKSt9nothrow_t",
        "_ZdaPvRKSt9nothrow_t",
        "_ZdlPvSt11align_val_t",
        "_ZdaPvSt11align_val_t",
        "_ZdlPvSt11align_val_tRKSt9nothrow_t",
        "_ZdaPvSt11align_val_tRKSt9nothrow_t",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for base in ["_ZdlPv", "_ZdaPv"] {
        v.push(format!("{base}{z}"));
        v.push(format!("{base}{z}St11align_val_t"));
    }
    for base in ["_Znw", "_Zna"] {
        for suffix in [
            "",
            "RKSt9nothrow_t",
            "St11align_val_t",
            "St11align_val_tRKSt9nothrow_t",
        ] {
            v.push(format!("{base}{z}{suffix}"));
        }
    }
    v
}

pub fn required_exports(profile: AbiProfile, pointer_width: u32) -> Vec<String> {
    let mut v: Vec<String> = REQUIRED_MALLOC.iter().map(|s| s.to_string()).collect();
    if profile == AbiProfile::Mimalloc {
        v.extend(REQUIRED_LIBC_ALIASES.iter().map(|s| s.to_string()));
        v.extend(REQUIRED_MI.iter().map(|s| s.to_string()));
        v.extend(itanium_new_delete(pointer_width));
    }
    v
}

/// Symbol names from `nm -D --defined-only` (version suffix stripped).
pub fn parse_nm_defined(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (a, b, c) = (f.next(), f.next(), f.next());
            // `<addr> <type> <name>`; undefined lines (`U name`) have two fields.
            let (ty, name) = match (a, b, c) {
                (Some(_), Some(ty), Some(name)) => (ty, name),
                _ => return None,
            };
            if ty == "U" || ty == "w" || ty == "v" {
                return None;
            }
            let name = name.split('@').next().unwrap_or(name);
            Some(name.to_string())
        })
        .collect()
}

/// `Err` lists every missing required export and every exported denied extra.
pub fn check_exports(
    defined: &BTreeSet<String>,
    profile: AbiProfile,
    pointer_width: u32,
) -> Result<(), String> {
    let missing: Vec<String> = required_exports(profile, pointer_width)
        .into_iter()
        .filter(|s| !defined.contains(s))
        .collect();
    let denied: Vec<&str> = DENIED_LIBC_EXTRAS
        .iter()
        .copied()
        .filter(|s| defined.contains(*s))
        .collect();
    let mut msg = Vec::new();
    if !missing.is_empty() {
        msg.push(format!("missing exports: {}", missing.join(" ")));
    }
    if !denied.is_empty() {
        msg.push(format!(
            "libc extras must stay unexported (MI_OVERRIDE_LIBC_EXTRAS): {}",
            denied.join(" ")
        ));
    }
    if msg.is_empty() {
        Ok(())
    } else {
        Err(msg.join("; "))
    }
}

/// musl cdylib must not be a glibc object (`DT_NEEDED libc.so.6` or
/// `GLIBC_*` version references would fail to load under musl's ldso).
pub fn musl_cdylib_ok(readelf_d: &str, nm_undefined: &str) -> Result<(), String> {
    if readelf_d.contains("Shared library: [libc.so.6]") {
        return Err("musl cdylib DT_NEEDs glibc libc.so.6".into());
    }
    if let Some(l) = nm_undefined.lines().find(|l| l.contains("@GLIBC_")) {
        return Err(format!("musl cdylib references glibc: {}", l.trim()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn check_libc_flavour(so: &Path) -> Result<()> {
    if cfg!(target_env = "musl") {
        let (Ok(readelf), Ok(nm)) = (which::which("readelf"), which::which("nm")) else {
            return Ok(());
        };
        let d = Command::new(readelf).arg("-d").arg(so).output()?;
        let u = Command::new(nm).arg("-D").arg(so).output()?;
        musl_cdylib_ok(
            &String::from_utf8_lossy(&d.stdout),
            &String::from_utf8_lossy(&u.stdout),
        )
        .map_err(|e| anyhow::anyhow!("{}: {e}", so.display()))
    } else {
        crate::process::check_glibc_cdylib_preload(so)
    }
}

fn cc() -> PathBuf {
    std::env::var_os("CC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cc"))
}

fn cxx() -> PathBuf {
    std::env::var_os("CXX")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("c++"))
}

fn default_cdylib() -> PathBuf {
    let rust = rust_root();
    #[cfg(windows)]
    {
        rust.join("target/release/mimalloc.dll")
    }
    #[cfg(target_os = "macos")]
    {
        rust.join("target/release/libmimalloc.dylib")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        rust.join("target/release/libmimalloc.so")
    }
}

fn insert_env(so: &Path) -> (&'static str, OsString) {
    #[cfg(target_os = "macos")]
    {
        ("DYLD_INSERT_LIBRARIES", OsString::from(so.as_os_str()))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        ("LD_PRELOAD", OsString::from(so.as_os_str()))
    }
    #[cfg(windows)]
    {
        (
            "PATH",
            OsString::from(so.parent().unwrap_or(so).as_os_str()),
        )
    }
}

/// Preload `so` and, on Linux, ask `tests/interpose.h` to require that the
/// global binding of each probed symbol is `so`'s own definition.
fn interpose_env(so: &Path) -> Vec<(&'static str, OsString)> {
    let mut v = vec![insert_env(so)];
    if cfg!(target_os = "linux") {
        v.push(("MI_INTERPOSE_SO", OsString::from(so.as_os_str())));
    }
    v
}

fn lib_path_env(dir: &Path) -> (&'static str, OsString) {
    #[cfg(target_os = "macos")]
    {
        let mut lpath = dir.as_os_str().to_os_string();
        if let Some(prev) = std::env::var_os("DYLD_LIBRARY_PATH") {
            lpath.push(":");
            lpath.push(prev);
        }
        ("DYLD_LIBRARY_PATH", lpath)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut lpath = dir.as_os_str().to_os_string();
        if let Some(prev) = std::env::var_os("LD_LIBRARY_PATH") {
            lpath.push(":");
            lpath.push(prev);
        }
        ("LD_LIBRARY_PATH", lpath)
    }
    #[cfg(windows)]
    {
        let mut lpath = dir.as_os_str().to_os_string();
        if let Some(prev) = std::env::var_os("PATH") {
            lpath.push(";");
            lpath.push(prev);
        }
        ("PATH", lpath)
    }
}

fn compile(cc: &Path, args: &[&str], srcs: &[&Path], out: &Path) -> Result<()> {
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut cmd = Command::new(cc);
    cmd.args(args);
    for s in srcs {
        cmd.arg(s);
    }
    cmd.arg("-o").arg(out);
    let st = cmd.status().context("cc")?;
    if !st.success() {
        bail!("compile failed: {}", out.display());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn versioned_lib_name(so: &Path) -> String {
    let secure = crate::process::expected_soname(so) == crate::process::SECURE_SONAME;
    if cfg!(target_os = "macos") {
        if secure {
            "libmimalloc-secure.3.dylib".into()
        } else {
            "libmimalloc.3.dylib".into()
        }
    } else {
        crate::process::expected_soname(so).to_string()
    }
}

fn soname_link(so: &Path) -> Result<PathBuf> {
    let dir = so.parent().context("so parent")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let versioned = {
            #[cfg(target_os = "linux")]
            {
                crate::process::readelf_soname(so)
                    .unwrap_or_else(|_| crate::process::expected_soname(so).to_string())
            }
            #[cfg(not(target_os = "linux"))]
            {
                versioned_lib_name(so)
            }
        };
        let link = dir.join(&versioned);
        if link != so {
            let _ = std::fs::remove_file(&link);
            symlink(so.file_name().context("so name")?, &link).ok();
        }
    }
    Ok(dir.to_path_buf())
}

/// True if any host NixOS preload file is present and non-empty.
pub fn host_preload_active_in(paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| {
        std::fs::read_to_string(p).is_ok_and(|text| {
            text.lines()
                .map(str::trim)
                .any(|l| !l.is_empty() && !l.starts_with('#'))
        })
    })
}

/// Build `bwrap` argv that hides `/etc/ld-nix.so.preload` and passes `extra_env`
/// to the child via `--setenv` so `bwrap` itself does not load `LD_PRELOAD`.
pub fn bwrap_exec_args(
    empty_preload: &Path,
    program: &Path,
    args: &[&str],
    extra_env: &[(&str, OsString)],
) -> Vec<OsString> {
    let mut argv = crate::nixpreload::bwrap_args(empty_preload, None);
    for (k, v) in extra_env {
        argv.push("--setenv".into());
        argv.push(OsString::from(*k));
        argv.push(v.clone());
    }
    argv.push("--".into());
    argv.push(program.as_os_str().to_os_string());
    for a in args {
        argv.push(OsString::from(*a));
    }
    argv
}

/// Executes compiled C/C++ probes, isolating host `/etc/ld-nix.so.preload` via
/// bubblewrap when active so `LD_LIBRARY_PATH` / `LD_PRELOAD` tests never bind
/// a stale host system allocator.
struct ProbeRunner {
    bwrap: Option<(PathBuf, PathBuf)>,
}

impl ProbeRunner {
    fn detect(out: &Path) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = out;
            return Ok(Self { bwrap: None });
        }
        #[cfg(target_os = "linux")]
        {
            let dests = crate::nixpreload::preload_bind_dests();
            if !host_preload_active_in(&dests) {
                return Ok(Self { bwrap: None });
            }
            let empty = crate::nixpreload::write_preload_file(out, None)?;
            let bwrap = crate::nixpreload::find_bwrap().ok_or_else(|| {
                anyhow::anyhow!(
                    "c-abi: host /etc/ld-nix.so.preload is non-empty and bubblewrap is unavailable; \
                     install bubblewrap or set BWRAP so probes are not contaminated by the host allocator"
                )
            })?;
            let probe_bin = which::which("true").unwrap_or_else(|_| PathBuf::from("/bin/true"));
            let probe_args = bwrap_exec_args(&empty, &probe_bin, &[], &[]);
            let st = Command::new(&bwrap)
                .args(&probe_args)
                .status()
                .with_context(|| format!("c-abi: spawn bwrap {}", bwrap.display()))?;
            if !st.success() {
                bail!(
                    "c-abi: host /etc/ld-nix.so.preload is non-empty and bwrap probe failed ({}); \
                     cannot isolate probes from host allocator",
                    crate::process::status_code(st)
                );
            }
            println!(
                "  isolating host /etc/ld-nix.so.preload via {}",
                bwrap.display()
            );
            Ok(Self {
                bwrap: Some((bwrap, empty)),
            })
        }
    }

    fn run_ok(&self, program: &Path, args: &[&str], extra_env: &[(&str, OsString)]) -> Result<()> {
        let Some((bwrap, empty)) = &self.bwrap else {
            return run_ok(program, args, extra_env);
        };
        let argv = bwrap_exec_args(empty, program, args, extra_env);
        let st = Command::new(bwrap).args(&argv).status()?;
        if !st.success() {
            bail!(
                "{:?} failed with {}",
                program,
                crate::process::status_code(st)
            );
        }
        Ok(())
    }
}

/// C ABI / LD_PRELOAD checks. Env: `SO`, `INCLUDE`, `C_TESTS`, `UPSTREAM_TESTS`, optional `DEBUG_SO`, `OUT`.
pub fn run() -> Result<()> {
    let rust = rust_root();
    let repo = repo_root();
    let so =
        std::env::var("SO").unwrap_or_else(|_| default_cdylib().to_string_lossy().into_owned());
    let so = PathBuf::from(&so)
        .canonicalize()
        .with_context(|| format!("missing {so}"))?;
    let include = PathBuf::from(
        std::env::var("INCLUDE").unwrap_or_else(|_| repo.join("include").to_string_lossy().into()),
    );
    let c_tests = PathBuf::from(
        std::env::var("C_TESTS").unwrap_or_else(|_| rust.join("tests").to_string_lossy().into()),
    );
    let upstream = PathBuf::from(
        std::env::var("UPSTREAM_TESTS")
            .unwrap_or_else(|_| repo.join("test").to_string_lossy().into()),
    );
    let out = PathBuf::from(
        std::env::var("OUT").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into()),
    );
    std::fs::create_dir_all(&out)?;

    #[cfg(windows)]
    {
        // MinGW `cc` (present on GHA windows-latest) cannot link `mimalloc.dll`
        // as an input object (`ld: cannot find \\mimalloc.dll`). LoadLibrary
        // exercises malloc/free/realloc/calloc without a C toolchain.
        let _ = (&include, &c_tests, &upstream, &out);
        windows_dll_smoke(&so)?;
        println!("c-abi windows smoke passed");
        return Ok(());
    }

    let profile = AbiProfile::from_env()?;
    let sodir = soname_link(&so)?;
    #[cfg(target_os = "linux")]
    {
        if profile == AbiProfile::Mimalloc {
            if let Ok(readelf) = which::which("readelf") {
                let _ = Command::new(&readelf).arg("-d").arg(&so).status();
                if let Ok(name) = crate::process::readelf_soname(&so) {
                    let want = crate::process::expected_soname(&so);
                    if name != want {
                        bail!("{} SONAME {name}, expected {want}", so.display());
                    }
                }
            }
            check_libc_flavour(&so)?;
        }
        let nm = which::which("nm").context("c-abi: nm is required for the export check")?;
        let outp = Command::new(nm)
            .args(["-D", "--defined-only"])
            .arg(&so)
            .output()?;
        if !outp.status.success() {
            bail!("nm -D {} failed", so.display());
        }
        let defined = parse_nm_defined(&String::from_utf8_lossy(&outp.stdout));
        check_exports(&defined, profile, usize::BITS)
            .map_err(|e| anyhow::anyhow!("{}: {e}", so.display()))?;
        println!(
            "  exports ok ({profile:?}: {} required, {} libc extras denied)",
            required_exports(profile, usize::BITS).len(),
            DENIED_LIBC_EXTRAS.len()
        );
    }

    let cc = cc();
    let runner = ProbeRunner::detect(&out)?;
    let inc = include.to_string_lossy().into_owned();
    let inc_arg = format!("-I{inc}");
    let so_s = so.to_string_lossy().into_owned();
    let preload = [insert_env(&so)];
    let libpath = [lib_path_env(&sodir)];

    let smoke = out.join("mi-smoke");
    compile(
        &cc,
        &["-O2", "-pthread"],
        &[&c_tests.join("smoke.c")],
        &smoke,
    )?;
    runner.run_ok(&smoke, &[] as &[&str], &preload)?;

    let stress = out.join("mi-stress");
    compile(
        &cc,
        &["-O2", "-pthread", "-DUSE_STD_MALLOC", "-DNDEBUG", &inc_arg],
        &[&upstream.join("test-stress.c")],
        &stress,
    )?;
    runner.run_ok(&stress, &["4", "10", "3"], &preload)?;

    // Same probes as the linked `chaos` / `cxx` runs, but only via
    // LD_PRELOAD: a DSO that links yet does not interpose fails here.
    // macOS interposes via `__DATA,__interpose`; the alias set and the
    // dlsym identity check in `interpose.h` are Linux ELF-specific.
    let linux = cfg!(target_os = "linux");
    let interpose = interpose_env(&so);
    let tests_inc = format!("-I{}", c_tests.display());
    if linux {
        let chaos_pre = out.join("mi-chaos-preload");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", "-DCHAOS_LIBC", &tests_inc],
            &[&c_tests.join("chaos.c"), Path::new("-ldl")],
            &chaos_pre,
        )?;
        runner.run_ok(&chaos_pre, &[] as &[&str], &interpose)?;
    }

    if profile == AbiProfile::Libc {
        println!("c-abi checks passed (libc profile)");
        return Ok(());
    }

    if linux {
        let aliases = out.join("mi-aliases");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &tests_inc],
            &[&c_tests.join("aliases.c"), Path::new("-ldl")],
            &aliases,
        )?;
        runner.run_ok(&aliases, &[] as &[&str], &interpose)?;
    }

    let api = out.join("mi-api");
    compile(
        &cc,
        &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
        &[&upstream.join("test-api.c"), Path::new(&so_s)],
        &api,
    )?;
    runner.run_ok(&api, &[] as &[&str], &libpath)?;

    if !env_is_one("SKIP_RUST_ONLY") {
        let theap = out.join("mi-theap");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
            &[&c_tests.join("theap.c"), Path::new(&so_s)],
            &theap,
        )?;
        runner.run_ok(&theap, &[] as &[&str], &libpath)?;
    }

    let fill = out.join("mi-api-fill");
    compile(
        &cc,
        &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
        &[&upstream.join("test-api-fill.c"), Path::new(&so_s)],
        &fill,
    )?;
    runner.run_ok(&fill, &[] as &[&str], &libpath)?;

    if let Ok(debug) = std::env::var("DEBUG_SO") {
        let debug = PathBuf::from(debug);
        if debug.is_file() {
            let debug = debug.canonicalize()?;
            let ddir = soname_link(&debug)?;
            let (k, dpath) = lib_path_env(&ddir);
            let fill_dbg = out.join("mi-api-fill-debug");
            compile(
                &cc,
                &["-O0", "-g", "-pthread", "-DMI_GUARDED=0", &inc_arg],
                &[&upstream.join("test-api-fill.c"), &debug],
                &fill_dbg,
            )?;
            runner.run_ok(&fill_dbg, &[] as &[&str], &[(k, dpath)])?;
        }
    }

    let heaps = out.join("mi-stress-heaps");
    compile(
        &cc,
        &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
        &[&upstream.join("test-stress-heaps.c"), Path::new(&so_s)],
        &heaps,
    )?;
    runner.run_ok(&heaps, &["4", "10", "3"], &libpath)?;

    let sub = out.join("mi-stress-subprocs");
    compile(
        &cc,
        &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
        &[&upstream.join("test-stress-subprocs.c"), Path::new(&so_s)],
        &sub,
    )?;
    runner.run_ok(&sub, &["4", "10", "3"], &libpath)?;

    if !env_is_one("SKIP_CXX") {
        let cxxb = out.join("mi-cxx");
        compile(
            &cxx(),
            &[
                "-O2",
                "-pthread",
                "-std=c++17",
                "-DNDEBUG",
                &inc_arg,
                &tests_inc,
            ],
            &[
                &c_tests.join("cxx.cpp"),
                Path::new(&so_s),
                Path::new("-ldl"),
            ],
            &cxxb,
        )?;
        runner.run_ok(&cxxb, &[] as &[&str], &libpath)?;
        // Preloaded too: Itanium operators must bind to the DSO, not libstdc++.
        let mut env: Vec<(&str, OsString)> = libpath.to_vec();
        env.extend(interpose.iter().cloned());
        runner.run_ok(&cxxb, &[] as &[&str], &env)?;
    }

    if !env_is_one("SKIP_RUST_ONLY") && !cfg!(windows) {
        let proc = out.join("mi-process");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
            &[&c_tests.join("process.c"), Path::new(&so_s)],
            &proc,
        )?;
        runner.run_ok(&proc, &[] as &[&str], &libpath)?;
        let sec = out.join("mi-secure");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
            &[&c_tests.join("secure.c"), Path::new(&so_s)],
            &sec,
        )?;
        runner.run_ok(&sec, &[] as &[&str], &libpath)?;
        let chaos = out.join("mi-chaos");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
            &[&c_tests.join("chaos.c"), Path::new(&so_s)],
            &chaos,
        )?;
        runner.run_ok(&chaos, &[] as &[&str], &libpath)?;
        let profile = out.join("mi-profile");
        compile(
            &cc,
            &["-O2", "-pthread", "-DNDEBUG", &inc_arg],
            &[&c_tests.join("profile.c"), Path::new(&so_s)],
            &profile,
        )?;
        runner.run_ok(&profile, &[] as &[&str], &libpath)?;
    }

    println!("c-abi checks passed");
    Ok(())
}

#[cfg(windows)]
fn windows_dll_smoke(dll: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    type Malloc = unsafe extern "C" fn(usize) -> *mut u8;
    type Free = unsafe extern "C" fn(*mut u8);
    type Realloc = unsafe extern "C" fn(*mut u8, usize) -> *mut u8;
    type Calloc = unsafe extern "C" fn(usize, usize) -> *mut u8;

    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetProcAddress(h: *mut core::ffi::c_void, name: *const u8) -> *mut core::ffi::c_void;
        fn FreeLibrary(h: *mut core::ffi::c_void) -> i32;
    }

    unsafe fn proc<T>(h: *mut core::ffi::c_void, name: &[u8]) -> Result<T> {
        let p = GetProcAddress(h, name.as_ptr());
        if p.is_null() {
            bail!("missing export {}", String::from_utf8_lossy(name));
        }
        Ok(std::mem::transmute_copy(&p))
    }

    let mut w: Vec<u16> = dll.as_os_str().encode_wide().collect();
    w.push(0);
    let h = unsafe { LoadLibraryW(w.as_ptr()) };
    if h.is_null() {
        bail!("LoadLibrary {}", dll.display());
    }

    let result = (|| unsafe {
        let malloc: Malloc = proc(h, b"malloc\0")?;
        let free: Free = proc(h, b"free\0")?;
        let realloc: Realloc = proc(h, b"realloc\0")?;
        let calloc: Calloc = proc(h, b"calloc\0")?;
        let _mi: Malloc = proc(h, b"mi_malloc\0")?;

        let z = malloc(0);
        if z.is_null() {
            bail!("malloc(0)");
        }
        free(z);
        free(core::ptr::null_mut());

        let mut p = malloc(32);
        if p.is_null() {
            bail!("malloc");
        }
        core::ptr::write_bytes(p, 0xAB, 32);
        p = realloc(p, 4096);
        if p.is_null() {
            bail!("realloc grow");
        }
        if *p != 0xAB {
            bail!("realloc preserve");
        }
        let c = calloc(16, 4);
        if c.is_null() {
            bail!("calloc");
        }
        for i in 0..16 {
            if *c.add(i * 4) != 0 {
                bail!("calloc zero");
            }
        }
        free(p);
        free(c);
        Ok(())
    })();
    unsafe {
        FreeLibrary(h);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn full_mimalloc() -> BTreeSet<String> {
        required_exports(AbiProfile::Mimalloc, 64)
            .into_iter()
            .collect()
    }

    #[test]
    fn profile_parse() {
        assert_eq!(AbiProfile::parse(None).unwrap(), AbiProfile::Mimalloc);
        assert_eq!(AbiProfile::parse(Some("")).unwrap(), AbiProfile::Mimalloc);
        assert_eq!(AbiProfile::parse(Some("libc")).unwrap(), AbiProfile::Libc);
        assert!(AbiProfile::parse(Some("jemalloc")).is_err());
    }

    #[test]
    fn parse_nm_skips_undefined_and_strips_versions() {
        let nm = "\
0000000000007e10 T aligned_alloc
000000000000a338 T _ZdlPv
                 U __cxa_atexit@GLIBC_2.2.5
                 w __gmon_start__
00000000000bc440 V malloc_conf
0000000000029e40 T realloc@@JEMALLOC_5
";
        let s = parse_nm_defined(nm);
        assert!(s.contains("aligned_alloc"));
        assert!(s.contains("_ZdlPv"));
        assert!(s.contains("realloc"));
        assert!(s.contains("malloc_conf"));
        assert!(!s.contains("__cxa_atexit"));
        assert!(!s.iter().any(|n| n.contains('@')));
    }

    #[test]
    fn itanium_lp64_matches_cxx_new_delete_rs() {
        let v = itanium_new_delete(64);
        assert_eq!(v.len(), 20);
        for s in [
            "_Znwm",
            "_ZnamSt11align_val_tRKSt9nothrow_t",
            "_ZdlPvm",
            "_ZdaPvmSt11align_val_t",
            "_ZdlPvSt11align_val_tRKSt9nothrow_t",
        ] {
            assert!(v.iter().any(|x| x == s), "{s}");
        }
        let unique: BTreeSet<_> = v.iter().collect();
        assert_eq!(unique.len(), v.len());
    }

    #[test]
    fn itanium_ilp32_uses_j() {
        let v = itanium_new_delete(32);
        assert!(v.iter().any(|x| x == "_Znwj"));
        assert!(v.iter().any(|x| x == "_ZdaPvjSt11align_val_t"));
        assert!(!v.iter().any(|x| x == "_Znwm"));
    }

    #[test]
    fn mimalloc_profile_requires_every_alias_and_operator() {
        let all = full_mimalloc();
        assert!(check_exports(&all, AbiProfile::Mimalloc, 64).is_ok());
        for drop in [
            "cfree",
            "malloc_good_size",
            "_ZdlPvm",
            "_ZnwmSt11align_val_t",
            "mi_malloc",
        ] {
            let mut s = all.clone();
            assert!(s.remove(drop));
            let e = check_exports(&s, AbiProfile::Mimalloc, 64).unwrap_err();
            assert!(e.contains("missing exports") && e.contains(drop), "{e}");
        }
    }

    #[test]
    fn any_single_symbol_no_longer_passes() {
        // The old check accepted a DSO that defined just one of these.
        for one in ["malloc", "free", "mi_malloc"] {
            assert!(check_exports(&set(&[one]), AbiProfile::Mimalloc, 64).is_err());
            assert!(check_exports(&set(&[one]), AbiProfile::Libc, 64).is_err());
        }
    }

    #[test]
    fn every_libc_extra_is_denied() {
        for extra in DENIED_LIBC_EXTRAS {
            let mut s = full_mimalloc();
            s.insert(extra.to_string());
            let e = check_exports(&s, AbiProfile::Mimalloc, 64).unwrap_err();
            assert!(e.contains(extra), "{e}");
            let mut l = set(REQUIRED_MALLOC);
            l.insert(extra.to_string());
            assert!(check_exports(&l, AbiProfile::Libc, 64).is_err());
        }
        for s in [
            "strndup",
            "reallocf",
            "reallocarr",
            "__libc_calloc",
            "__libc_memalign",
            "__posix_memalign",
            "strdup",
            "reallocarray",
            "__libc_malloc",
            "__libc_free",
            "__libc_realloc",
        ] {
            assert!(DENIED_LIBC_EXTRAS.contains(&s), "{s}");
        }
    }

    #[test]
    fn denied_and_required_are_disjoint() {
        let req: BTreeSet<String> = full_mimalloc();
        for d in DENIED_LIBC_EXTRAS {
            assert!(!req.contains(*d), "{d}");
        }
    }

    #[test]
    fn libc_profile_matches_stock_jemalloc_exports() {
        // `nm -D --defined-only libjemalloc.so` (5.x): no mi_*, cfree, or
        // _aligned_malloc; must still pass.
        let je = set(&[
            "aligned_alloc",
            "calloc",
            "free",
            "malloc",
            "malloc_usable_size",
            "memalign",
            "posix_memalign",
            "pvalloc",
            "realloc",
            "valloc",
            "mallocx",
            "_Znwm",
            "_ZdlPv",
        ]);
        assert!(check_exports(&je, AbiProfile::Libc, 64).is_ok());
        assert!(check_exports(&je, AbiProfile::Mimalloc, 64).is_err());
    }

    #[test]
    fn musl_cdylib_rejects_glibc_objects() {
        assert!(musl_cdylib_ok(
            " (SONAME) Library soname: [libmimalloc.so.3]\n",
            " U atexit\n"
        )
        .is_ok());
        assert!(musl_cdylib_ok(" (NEEDED) Shared library: [libc.so.6]\n", "").is_err());
        assert!(musl_cdylib_ok("", " U __cxa_atexit@GLIBC_2.2.5\n").is_err());
    }

    #[test]
    fn host_preload_detection_ignores_empty_and_comments() {
        let dir = std::env::temp_dir().join(format!("cabi-preload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty");
        let comment = dir.join("comment");
        let active = dir.join("active");
        std::fs::write(&empty, "\n  \n").unwrap();
        std::fs::write(&comment, "# disabled\n").unwrap();
        std::fs::write(&active, "/nix/store/x/lib/libmimalloc.so\n").unwrap();
        assert!(!host_preload_active_in(&[
            dir.join("missing"),
            empty,
            comment
        ]));
        assert!(host_preload_active_in(&[active]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bwrap_exec_args_setenv_before_separator() {
        let argv = bwrap_exec_args(
            Path::new("/tmp/empty"),
            Path::new("/tmp/mi-cxx"),
            &["arg1"],
            &[("LD_PRELOAD", OsString::from("/tmp/libmimalloc.so"))],
        );
        let s: Vec<String> = argv
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        let sep = s.iter().position(|x| x == "--").unwrap();
        let env_pos = s.iter().position(|x| x == "--setenv").unwrap();
        assert!(env_pos < sep);
        assert_eq!(
            &s[env_pos..env_pos + 3],
            ["--setenv", "LD_PRELOAD", "/tmp/libmimalloc.so"]
        );
        assert_eq!(&s[sep + 1..], ["/tmp/mi-cxx", "arg1"]);
    }
}
