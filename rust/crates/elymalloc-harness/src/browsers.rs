//! Firefox, Chromium, and Electron as process-allocator smokes.
//!
//! Compiler-suite `LD_PRELOAD` is not a substitute. These apps must start,
//! spawn child processes that also map the allocator, and complete a short
//! headless page load. Injection matches NixOS `memoryAllocator`: bind a
//! preload file over `/etc/ld-nix.so.preload` (content processes can drop
//! `LD_PRELOAD`). Hide-system-malloc PATH wraps are unwrapped via `real=`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use wait_timeout::ChildExt;

use crate::nixpreload;
use crate::process::{build_mimalloc_cdylibs, status_code};
use crate::rust_root;

const MARKER: &str = "mimalloc-ok";
const MAPS_NEEDLE: &str = "libmimalloc";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppKind {
    Firefox,
    Chromium,
    Electron,
}

impl AppKind {
    fn label(self) -> &'static str {
        match self {
            AppKind::Firefox => "firefox",
            AppKind::Chromium => "chromium",
            AppKind::Electron => "electron",
        }
    }
}

#[derive(Clone, Debug)]
pub struct App {
    pub kind: AppKind,
    pub launcher: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct SmokeReport {
    pub alloc: String,
    pub rc: i32,
    /// Terminating signal of the launcher (bwrap re-raises as `128+sig`).
    pub signal: Option<i32>,
    pub smoke_ok: bool,
    pub parent_mi: bool,
    pub child_mi: bool,
    pub children_seen: usize,
    pub via_preload_file: bool,
    /// `libmimalloc*` mappings outside the preload set (e.g. C mimalloc
    /// pulled in by `DT_NEEDED` beside the rewrite).
    pub foreign_mi: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    /// Written on failure: maps, exit/signal, coredumps, backtraces.
    pub diag: Option<PathBuf>,
}

/// Why a smoke did not reach `alloc_ok`. A rewrite failure is only excused
/// when the C oracle ran and failed with the same class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailClass {
    Timeout,
    Signal(i32),
    Exit(i32),
    NoSmoke,
    NoChildren,
    NotMapped,
    ChildNotMapped,
    Foreign,
}

impl SmokeReport {
    fn recipe_ok(&self) -> bool {
        self.smoke_ok && self.rc == 0 && self.children_seen > 0
    }

    /// `None` means pass: for `libc` the recipe ran; for an allocator it also
    /// mapped in the parent and a child and nothing foreign rode along.
    pub fn fail_class(&self) -> Option<FailClass> {
        if self.rc == 124 {
            return Some(FailClass::Timeout);
        }
        if let Some(sig) = self.signal {
            return Some(FailClass::Signal(sig));
        }
        if self.rc > 128 && self.rc < 128 + 65 {
            return Some(FailClass::Signal(self.rc - 128));
        }
        if self.rc != 0 {
            return Some(FailClass::Exit(self.rc));
        }
        if !self.smoke_ok {
            return Some(FailClass::NoSmoke);
        }
        if self.children_seen == 0 {
            return Some(FailClass::NoChildren);
        }
        if self.alloc == "libc" {
            return None;
        }
        if !self.parent_mi {
            return Some(FailClass::NotMapped);
        }
        if !self.child_mi {
            return Some(FailClass::ChildNotMapped);
        }
        if !self.foreign_mi.is_empty() {
            return Some(FailClass::Foreign);
        }
        None
    }
}

/// `real="/nix/store/..."` from hide-system-malloc wrap scripts.
pub fn parse_real_eq(script: &str) -> Option<String> {
    for line in script.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("real=") else {
            continue;
        };
        let rest = rest.trim().trim_matches('"').trim();
        if !rest.is_empty() {
            return Some(rest.to_string());
        }
    }
    None
}

/// Target of a NixOS `programs.firejail.wrappedBinaries` script
/// (`exec .../firejail ... -- /nix/store/.../bin/app "$@"`). Firejail profiles
/// blacklist `/etc/ld-nix.so.preload`, which would silently drop the allocator.
pub fn parse_firejail_target(script: &str) -> Option<String> {
    for line in script.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("exec ") else {
            continue;
        };
        let prog = rest.split_whitespace().next()?;
        if !prog.trim_matches('\'').ends_with("/firejail") {
            continue;
        }
        let after = rest.split(" -- ").nth(1)?;
        let target = after.split_whitespace().next()?.trim_matches(['\'', '"']);
        if target.starts_with('/') {
            return Some(target.to_string());
        }
    }
    None
}

/// Follow hide-system-malloc `real=` and firejail wrappers; keep nixpkgs env
/// wrappers.
pub fn unwrap_launcher(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    for _ in 0..8 {
        let Ok(data) = fs::read(&cur) else {
            return cur;
        };
        if data.starts_with(b"\x7fELF") {
            return cur;
        }
        let text = String::from_utf8_lossy(&data);
        match parse_real_eq(&text).or_else(|| parse_firejail_target(&text)) {
            Some(next) => cur = PathBuf::from(next),
            None => return cur,
        }
    }
    cur
}

pub fn parse_ppid_stat(stat: &str) -> Option<u32> {
    let rparen = stat.rfind(')')?;
    let mut fields = stat[rparen + 1..].split_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

fn proc_ppids() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return map;
    };
    for e in rd.flatten() {
        let pid: u32 = match e.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let Ok(stat) = fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        if let Some(ppid) = parse_ppid_stat(&stat) {
            map.insert(pid, ppid);
        }
    }
    map
}

fn descendants_of(root: u32) -> Vec<u32> {
    let ppids = proc_ppids();
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &ppid) in &ppids {
        kids.entry(ppid).or_default().push(pid);
    }
    let mut out = Vec::new();
    let mut q = VecDeque::from([root]);
    let mut seen = HashSet::from([root]);
    while let Some(p) = q.pop_front() {
        out.push(p);
        if let Some(cs) = kids.get(&p) {
            for &c in cs {
                if seen.insert(c) {
                    q.push_back(c);
                }
            }
        }
    }
    out
}

/// Distinct `libmimalloc*` file paths in a `/proc/<pid>/maps` dump.
pub fn mimalloc_maps(maps: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in maps.lines() {
        let Some(path) = line.split_whitespace().nth(5) else {
            continue;
        };
        let name = path.rsplit('/').next().unwrap_or(path);
        if name.starts_with(MAPS_NEEDLE) && !out.iter().any(|p| p == path) {
            out.push(path.to_string());
        }
    }
    out
}

/// Maps paths not in `allowed` (rewrite SONAMEs) and not deleted-file noise.
pub fn foreign_mimalloc(mapped: &[String], allowed: &[PathBuf]) -> Vec<String> {
    mapped
        .iter()
        .filter(|m| !allowed.iter().any(|a| Path::new(m.as_str()) == a))
        .cloned()
        .collect()
}

/// Per-process view of the tree while the smoke runs; the last maps seen per
/// pid are kept so a crash can be reported after the process is gone.
/// True when `pid` is the host `bwrap` supervisor (or its pre-execve child)
/// rather than the sandboxed browser process. `bwrap` itself starts under the
/// host's `/etc/ld-nix.so.preload`, so sampling its `/proc/<pid>/maps` would
/// falsely flag the host allocator as a foreign mapping inside the browser.
pub fn is_bwrap_wrapper(via_bwrap: bool, pid: u32, root: u32, comm: &str) -> bool {
    via_bwrap && (pid == root || comm == "bwrap")
}

#[derive(Default)]
struct TreeSampler {
    allowed: Vec<PathBuf>,
    via_bwrap: bool,
    children: usize,
    parent_mi: bool,
    child_mi: bool,
    foreign: Vec<String>,
    last: HashMap<u32, (String, Vec<String>)>,
}

impl TreeSampler {
    fn new(so: Option<&Path>, via_bwrap: bool) -> Self {
        let allowed = so
            .and_then(|s| nixpreload::preload_sos(s).ok())
            .unwrap_or_default();
        TreeSampler {
            allowed,
            via_bwrap,
            ..Default::default()
        }
    }

    fn sample(&mut self, root: u32) {
        let pids = descendants_of(root);
        let mut mi = 0usize;
        let mut app_procs = 0usize;
        for pid in pids {
            let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if is_bwrap_wrapper(self.via_bwrap, pid, root, &comm) {
                continue;
            }
            app_procs += 1;
            let Ok(maps) = fs::read_to_string(format!("/proc/{pid}/maps")) else {
                continue;
            };
            let mapped = mimalloc_maps(&maps);
            if !mapped.is_empty() {
                mi += 1;
            }
            for f in foreign_mimalloc(&mapped, &self.allowed) {
                if !self.allowed.is_empty() && !self.foreign.contains(&f) {
                    self.foreign.push(f);
                }
            }
            self.last.insert(pid, (comm, mapped));
        }
        self.children = self.children.max(app_procs.saturating_sub(1));
        if !self.allowed.is_empty() {
            self.parent_mi |= mi >= 1;
            self.child_mi |= mi >= 2;
        }
    }

    fn maps_summary(&self) -> String {
        let mut pids: Vec<_> = self.last.keys().copied().collect();
        pids.sort_unstable();
        let mut s = String::new();
        for pid in pids {
            let (comm, mapped) = &self.last[&pid];
            s.push_str(&format!("  pid {pid} {comm}: "));
            if mapped.is_empty() {
                s.push_str("(no libmimalloc)\n");
            } else {
                s.push_str(&mapped.join(", "));
                s.push('\n');
            }
        }
        s
    }
}

fn kill_tree(root: u32) {
    let mut pids = descendants_of(root);
    pids.reverse();
    for pid in pids {
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
    }
}

fn which_first(names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|n| crate::which(n))
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

pub fn discover_apps() -> Result<Vec<App>> {
    let mut apps = Vec::new();
    let firefox = env_path("FIREFOX").or_else(|| which_first(&["firefox"]));
    let chromium = env_path("CHROMIUM").or_else(|| {
        which_first(&[
            "chromium",
            "google-chrome-stable",
            "google-chrome",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
        ])
    });
    let electron = env_path("ELECTRON").or_else(|| which_first(&["electron"]));

    if let Some(p) = firefox {
        apps.push(App {
            kind: AppKind::Firefox,
            launcher: unwrap_launcher(&p),
        });
    }
    if let Some(p) = chromium {
        apps.push(App {
            kind: AppKind::Chromium,
            launcher: unwrap_launcher(&p),
        });
    }
    if let Some(p) = electron {
        apps.push(App {
            kind: AppKind::Electron,
            launcher: unwrap_launcher(&p),
        });
    }
    if apps.is_empty() {
        bail!(
            "no Firefox/Chromium/Electron on PATH (set FIREFOX, CHROMIUM, ELECTRON to unwrapped launchers)"
        );
    }
    Ok(apps)
}

fn timeout_secs() -> u64 {
    std::env::var("BROWSER_TIMEOUT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(90)
}

fn png_ok(path: &Path) -> bool {
    let Ok(b) = fs::read(path) else {
        return false;
    };
    b.len() > 64 && b.starts_with(b"\x89PNG")
}

fn write_page(dir: &Path) -> Result<PathBuf> {
    let page = dir.join("page.html");
    fs::write(&page, format!("<html><body>{MARKER}</body></html>\n"))?;
    Ok(page)
}

fn electron_main(dir: &Path) -> Result<PathBuf> {
    let page = write_page(dir)?;
    let url = format!("file://{}", page.display());
    let main = dir.join("main.js");
    fs::write(
        &main,
        format!(
            r#"const {{ app, BrowserWindow }} = require("electron");
app.commandLine.appendSwitch("no-sandbox");
app.commandLine.appendSwitch("disable-gpu");
app.whenReady().then(() => {{
  const w = new BrowserWindow({{
    show: false,
    width: 800,
    height: 600,
    webPreferences: {{ sandbox: false }},
  }});
  w.loadURL({url:?});
  w.webContents.on("did-finish-load", () => {{
    w.webContents.executeJavaScript("document.body.innerText").then((t) => {{
      process.stdout.write(String(t).trim() + "\n");
      app.exit(String(t).trim() === {MARKER:?} ? 0 : 2);
    }}).catch((e) => {{
      console.error(e);
      app.exit(3);
    }});
  }});
}});
setTimeout(() => app.exit(124), 25000);
"#
        ),
    )?;
    Ok(main)
}

struct SpawnSpec {
    program: PathBuf,
    args: Vec<OsString>,
    extra_env: Vec<(OsString, OsString)>,
    via_bwrap: bool,
}

fn spawn_spec(
    so: Option<&Path>,
    launcher: &Path,
    args: &[&str],
    work: &Path,
    env: &[(&str, OsString)],
) -> Result<SpawnSpec> {
    let mut extra_env: Vec<(OsString, OsString)> = env
        .iter()
        .map(|(k, v)| (OsString::from(*k), v.clone()))
        .collect();
    extra_env.push((OsString::from("HOME"), work.join("home").into_os_string()));
    extra_env.push((
        OsString::from("XDG_CONFIG_HOME"),
        work.join("config").into_os_string(),
    ));
    extra_env.push((
        OsString::from("XDG_CACHE_HOME"),
        work.join("cache").into_os_string(),
    ));
    extra_env.push((
        OsString::from("XDG_DATA_HOME"),
        work.join("data").into_os_string(),
    ));
    extra_env.push((OsString::from("NO_AT_BRIDGE"), OsString::from("1")));
    extra_env.push((OsString::from("MOZ_NO_REMOTE"), OsString::from("1")));
    extra_env.push((
        OsString::from("MOZ_CRASHREPORTER_DISABLE"),
        OsString::from("1"),
    ));
    extra_env.push((
        OsString::from("MOZ_DISABLE_CRASH_REPORTER"),
        OsString::from("1"),
    ));
    fs::create_dir_all(work.join("home"))?;
    fs::create_dir_all(work.join("config"))?;
    fs::create_dir_all(work.join("cache"))?;
    fs::create_dir_all(work.join("data"))?;

    // Both SONAMEs: a helper with DT_NEEDED libmimalloc-secure.so.3 must bind
    // the preloaded rewrite, not load C mimalloc beside it.
    let preload_file = nixpreload::write_preload_file(work, so)?;

    if let Some(bwrap) = nixpreload::find_bwrap() {
        let mut args_os = nixpreload::bwrap_args(&preload_file, None);
        args_os.push(launcher.as_os_str().to_os_string());
        for a in args {
            args_os.push((*a).into());
        }
        return Ok(SpawnSpec {
            program: bwrap,
            args: args_os,
            extra_env,
            via_bwrap: true,
        });
    }

    if let Some(so) = so {
        extra_env.push((
            OsString::from("LD_PRELOAD"),
            nixpreload::ld_preload_value(so)?,
        ));
    }
    Ok(SpawnSpec {
        program: launcher.to_path_buf(),
        args: args.iter().map(|a| OsString::from(*a)).collect(),
        extra_env,
        via_bwrap: false,
    })
}

fn run_smoke(app: &App, so: Option<&Path>, alloc: &str, work: &Path) -> Result<SmokeReport> {
    let timeout = Duration::from_secs(timeout_secs());
    let page = write_page(work)?;
    let page_url = format!("file://{}", page.display());
    let shot = work.join("screenshot.png");
    let dump = work.join("dump.html");
    let profile = work.join("profile");
    fs::create_dir_all(&profile)?;

    let mut extra: Vec<(&str, OsString)> = Vec::new();
    let arg_store: Vec<String>;
    let args: Vec<&str> = match app.kind {
        AppKind::Firefox => {
            extra.push(("MOZ_HEADLESS", OsString::from("1")));
            extra.push(("MOZ_DISABLE_CONTENT_SANDBOX", OsString::from("1")));
            arg_store = vec![
                "--headless".into(),
                "--new-instance".into(),
                "--profile".into(),
                profile.to_string_lossy().into_owned(),
                format!("--screenshot={}", shot.display()),
                "--window-size=800,600".into(),
                page_url.clone(),
            ];
            arg_store.iter().map(String::as_str).collect()
        }
        AppKind::Chromium => {
            arg_store = vec![
                "--headless=new".into(),
                "--ozone-platform=headless".into(),
                "--disable-gpu".into(),
                "--no-sandbox".into(),
                "--disable-dev-shm-usage".into(),
                "--no-first-run".into(),
                "--no-default-browser-check".into(),
                "--disable-extensions".into(),
                "--disable-crash-reporter".into(),
                format!("--user-data-dir={}", profile.display()),
                format!("--crash-dumps-dir={}", work.join("crashes").display()),
                "--dump-dom".into(),
                page_url.clone(),
            ];
            arg_store.iter().map(String::as_str).collect()
        }
        AppKind::Electron => {
            let main = electron_main(work)?;
            arg_store = vec![
                "--no-sandbox".into(),
                "--disable-gpu".into(),
                "--disable-crash-reporter".into(),
                "--ozone-platform=headless".into(),
                main.to_string_lossy().into_owned(),
            ];
            arg_store.iter().map(String::as_str).collect()
        }
    };

    let spec = spawn_spec(so, &app.launcher, &args, work, &extra)?;
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(work);
    for (k, v) in &spec.extra_env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn {} via {}", app.kind.label(), spec.program.display()))?;
    let root = child.id();
    let mut stdout_p = child.stdout.take().expect("stdout");
    let mut stderr_p = child.stderr.take().expect("stderr");
    let t_out = thread::spawn(move || {
        use std::io::Read;
        let mut b = Vec::new();
        stdout_p.read_to_end(&mut b).ok();
        b
    });
    let t_err = thread::spawn(move || {
        use std::io::Read;
        let mut b = Vec::new();
        stderr_p.read_to_end(&mut b).ok();
        b
    });

    let start = Instant::now();
    let started_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_sub(1))
        .unwrap_or(0);
    let mut tree = TreeSampler::new(so, spec.via_bwrap);
    let mut timed_out = false;
    let status = loop {
        tree.sample(root);
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() > timeout {
                    timed_out = true;
                    kill_tree(root);
                    let _ = child.kill();
                    let _ = child.wait_timeout(Duration::from_secs(2));
                    let _ = child.kill();
                    break None;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                kill_tree(root);
                break None;
            }
        }
    };

    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    let stdout_s = String::from_utf8_lossy(&stdout).into_owned();
    let stderr_s = String::from_utf8_lossy(&stderr).into_owned();
    if app.kind == AppKind::Chromium {
        let _ = fs::write(&dump, &stdout);
    }

    let (rc, signal) = match status {
        Some(st) => (status_code(st), exit_signal(st)),
        None if timed_out => (124, None),
        None => (255, None),
    };
    let smoke_ok = !timed_out
        && match app.kind {
            AppKind::Firefox => png_ok(&shot) || png_ok(&work.join("screenshot.png")),
            AppKind::Chromium => stdout_s.contains(MARKER),
            AppKind::Electron => stdout_s.contains(MARKER) && rc == 0,
        };

    let mut report = SmokeReport {
        alloc: alloc.to_string(),
        rc,
        signal,
        smoke_ok,
        parent_mi: tree.parent_mi,
        child_mi: tree.child_mi,
        children_seen: tree.children,
        via_preload_file: spec.via_bwrap,
        foreign_mi: tree.foreign.clone(),
        stdout: stdout_s,
        stderr: stderr_s,
        diag: None,
    };
    if report.fail_class().is_some() {
        let path = work.join("diag.txt");
        let text = failure_diag(&report, &tree, started_epoch);
        if fs::write(&path, text).is_ok() {
            report.diag = Some(path);
        }
    }
    Ok(report)
}

#[cfg(unix)]
fn exit_signal(st: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    st.signal()
}

#[cfg(not(unix))]
fn exit_signal(_: std::process::ExitStatus) -> Option<i32> {
    None
}

fn run_text(program: &Path, args: &[&str], limit: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let t = thread::spawn(move || {
        use std::io::Read;
        let mut s = String::new();
        out.read_to_string(&mut s).ok();
        s
    });
    if child.wait_timeout(limit).ok().flatten().is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    t.join().ok()
}

/// PIDs in `coredumpctl list` output (column after the timestamp).
pub fn coredump_pids(list: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for line in list.lines() {
        // "Fri 2026-11-27 14:31:02 MST  12345  1000  100 SIGSEGV present  /nix/store/.../exe  1.2M"
        let toks: Vec<&str> = line.split_whitespace().collect();
        if let Some(i) = toks.iter().position(|t| t.starts_with("SIG")) {
            if i >= 3 {
                if let Ok(pid) = toks[i - 3].parse() {
                    out.push(pid);
                }
            }
        }
    }
    out
}

/// Maps, exit/signal, stderr tail, and coredump backtraces for a failed
/// smoke. Every tool is optional; missing ones are noted, not fatal.
fn failure_diag(r: &SmokeReport, tree: &TreeSampler, since_epoch: u64) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "alloc={} rc={} signal={:?} class={:?} smoke={} parent_mi={} child_mi={} children={}\n",
        r.alloc,
        r.rc,
        r.signal,
        r.fail_class(),
        r.smoke_ok,
        r.parent_mi,
        r.child_mi,
        r.children_seen
    ));
    if !r.foreign_mi.is_empty() {
        s.push_str(&format!(
            "foreign libmimalloc: {}\n",
            r.foreign_mi.join(", ")
        ));
    }
    s.push_str("--- last libmimalloc maps per pid\n");
    s.push_str(&tree.maps_summary());
    s.push_str("--- stderr tail\n");
    let tail: String = {
        let lines: Vec<&str> = r.stderr.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    };
    s.push_str(&tail);
    s.push('\n');

    let Some(cdc) = crate::which("coredumpctl") else {
        s.push_str("--- coredumpctl not available; no backtrace\n");
        return s;
    };
    // systemd-coredump finishes asynchronously after the kernel dump.
    thread::sleep(Duration::from_millis(1500));
    let since = format!("--since=@{since_epoch}");
    let list = run_text(
        &cdc,
        &["--no-pager", "--no-legend", "list", &since],
        Duration::from_secs(10),
    )
    .unwrap_or_default();
    let ours: Vec<u32> = coredump_pids(&list)
        .into_iter()
        .filter(|p| tree.last.contains_key(p))
        .collect();
    s.push_str("--- coredumps since start\n");
    s.push_str(if list.trim().is_empty() {
        "(none)\n"
    } else {
        &list
    });
    let gdb = std::env::var_os("GDB")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| crate::which("gdb"));
    for pid in ours.iter().take(3) {
        let p = pid.to_string();
        let info = run_text(&cdc, &["--no-pager", "info", &p], Duration::from_secs(20))
            .unwrap_or_default();
        s.push_str(&format!("--- coredumpctl info {pid}\n"));
        for line in info
            .lines()
            .filter(|l| !l.contains("without build-id") && !l.contains("with build-id"))
            .take(60)
        {
            s.push_str(line);
            s.push('\n');
        }
        if let Some(gdb) = &gdb {
            let dbg = format!("--debugger={}", gdb.display());
            let bt = run_text(
                &cdc,
                &[
                    "--no-pager",
                    &dbg,
                    "--debugger-arguments=-batch -ex 'thread apply 1 bt 30'",
                    "debug",
                    &p,
                ],
                Duration::from_secs(60),
            )
            .unwrap_or_default();
            s.push_str(&format!("--- gdb bt {pid}\n"));
            let mut prev = "";
            for line in bt.lines().filter(|l| l.starts_with('#')).take(40) {
                if line != prev {
                    s.push_str(line);
                    s.push('\n');
                }
                prev = line;
            }
        }
    }
    if ours.is_empty() && !list.trim().is_empty() {
        s.push_str("(no coredump matched a pid in this smoke tree)\n");
    }
    s
}

fn print_report(app: &App, r: &SmokeReport) {
    println!(
        "  {:<10} {alloc:<12} rc={rc} smoke={smoke} parent_mi={parent} children={n} child_mi={child} preload_file={via}",
        app.kind.label(),
        alloc = r.alloc,
        rc = r.rc,
        smoke = r.smoke_ok,
        parent = r.parent_mi,
        n = r.children_seen,
        child = r.child_mi,
        via = r.via_preload_file,
    );
    if let Some(class) = r.fail_class() {
        println!("    fail: {class:?}");
        if !r.foreign_mi.is_empty() {
            println!("    foreign libmimalloc: {}", r.foreign_mi.join(", "));
        }
        let err = r.stderr.chars().take(2000).collect::<String>();
        let out = r.stdout.chars().take(500).collect::<String>();
        if !out.is_empty() {
            println!("    stdout: {}", out.replace('\n', " "));
        }
        if !err.is_empty() {
            println!("    stderr: {}", err.replace('\n', " | "));
        }
        if let Some(d) = &r.diag {
            println!("    diag: {}", d.display());
        }
    }
}

/// Pass iff the rewrite reaches `alloc_ok`. A rewrite failure is excused only
/// when the C oracle actually ran and failed with the same [`FailClass`]; a
/// missing oracle never excuses a crash that the libc control did not have.
fn judge(
    app: &App,
    control: &SmokeReport,
    rust: &SmokeReport,
    c: Option<&SmokeReport>,
) -> Result<()> {
    if !control.recipe_ok() {
        bail!(
            "{} libc control failed (rc={} smoke={} children={}); smoke recipe is broken",
            app.kind.label(),
            control.rc,
            control.smoke_ok,
            control.children_seen
        );
    }
    let diag = rust
        .diag
        .as_ref()
        .map(|d| format!(" diag={}", d.display()))
        .unwrap_or_default();
    let Some(rclass) = rust.fail_class() else {
        match c.map(|c| (c, c.fail_class())) {
            Some((c, Some(cc))) => println!(
                "  note: C mimalloc failed {} ({cc:?}, rc={}) while rewrite passed",
                app.kind.label(),
                c.rc
            ),
            Some((_, None)) => println!("  note: C mimalloc also passed {}", app.kind.label()),
            None => {}
        }
        return Ok(());
    };
    let Some(c) = c else {
        bail!(
            "rewrite-only failure {}: {rclass:?} rc={} smoke={} parent_mi={} child_mi={} children={} (libc control passed, no C oracle){diag}",
            app.kind.label(),
            rust.rc,
            rust.smoke_ok,
            rust.parent_mi,
            rust.child_mi,
            rust.children_seen
        );
    };
    match c.fail_class() {
        Some(cc) if cc == rclass => {
            println!(
                "  note: {} fails the same way under C mimalloc ({rclass:?}); not rewrite-only",
                app.kind.label()
            );
            Ok(())
        }
        cc => bail!(
            "rewrite-only failure {}: {rclass:?} rc={} smoke={} parent_mi={} child_mi={} children={} (C mimalloc: {cc:?}){diag}",
            app.kind.label(),
            rust.rc,
            rust.smoke_ok,
            rust.parent_mi,
            rust.child_mi,
            rust.children_seen
        ),
    }
}

pub fn run() -> Result<()> {
    println!("==> browsers: Firefox / Chromium / Electron vs C mimalloc");
    // BROWSER_REWRITE_SO: test an installed build (e.g. `$pkg/lib/libmimalloc.so`);
    // its sibling SONAME is preloaded too.
    let so = if let Some(p) = env_path("BROWSER_REWRITE_SO") {
        p
    } else {
        let (rust_so, rust_secure) = build_mimalloc_cdylibs()?;
        if crate::env_is_one("BROWSER_SECURE") {
            rust_secure
        } else {
            rust_so
        }
    };
    println!("rewrite so: {}", so.display());

    let c_so = match crate::oracle::c_mimalloc_secure_so() {
        Ok(p) => {
            println!("C so:      {}", p.display());
            Some(p)
        }
        Err(e) => {
            println!("skip C mimalloc oracle ({e:#})");
            None
        }
    };

    let apps = discover_apps()?;
    for a in &apps {
        println!("  found {} -> {}", a.kind.label(), a.launcher.display());
    }
    let kinds: HashSet<_> = apps.iter().map(|a| a.kind).collect();
    for need in [AppKind::Firefox, AppKind::Chromium, AppKind::Electron] {
        if !kinds.contains(&need) && !crate::env_is_one("BROWSER_ALLOW_PARTIAL") {
            bail!(
                "missing {} (set {} to an unwrapped launcher, or BROWSER_ALLOW_PARTIAL=1)",
                need.label(),
                need.label().to_uppercase()
            );
        }
    }

    let cache = rust_root().join("target/browsers");
    fs::create_dir_all(&cache)?;
    let mut failed = false;
    for app in &apps {
        let ctl_dir = cache.join(format!("{}-libc", app.kind.label()));
        let _ = fs::remove_dir_all(&ctl_dir);
        fs::create_dir_all(&ctl_dir)?;
        println!("==> {} libc (control)", app.kind.label());
        let control = run_smoke(app, None, "libc", &ctl_dir)?;
        print_report(app, &control);

        let rust_dir = cache.join(format!("{}-rewrite", app.kind.label()));
        let _ = fs::remove_dir_all(&rust_dir);
        fs::create_dir_all(&rust_dir)?;
        println!("==> {} rewrite", app.kind.label());
        let rust = run_smoke(app, Some(&so), "rewrite", &rust_dir)?;
        print_report(app, &rust);

        let c_rep = if let Some(ref c_so) = c_so {
            let c_dir = cache.join(format!("{}-c", app.kind.label()));
            let _ = fs::remove_dir_all(&c_dir);
            fs::create_dir_all(&c_dir)?;
            println!("==> {} C mimalloc", app.kind.label());
            let r = run_smoke(app, Some(c_so), "c-mimalloc", &c_dir)?;
            print_report(app, &r);
            Some(r)
        } else {
            None
        };

        if let Err(e) = judge(app, &control, &rust, c_rep.as_ref()) {
            eprintln!("{e:#}");
            failed = true;
        } else {
            println!("ok {}", app.kind.label());
        }
    }

    if failed {
        bail!("browser allocator smokes failed");
    }
    println!("browsers: {} app(s) ok under rewrite", apps.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hide_system_malloc_real() {
        let s = r#"#!/bin/bash
empty=/nix/store/empty-ld-nix.so.preload
real="/nix/store/abc-firefox-154.0/bin/firefox"

if [ ! -e /etc/ld-nix.so.preload ]; then
  exec "$real" "$@"
fi
"#;
        assert_eq!(
            parse_real_eq(s).as_deref(),
            Some("/nix/store/abc-firefox-154.0/bin/firefox")
        );
    }

    #[test]
    fn parse_ppid_from_stat() {
        let stat = "1234 (firefox) S 1000 1234 1000 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 0 0 0";
        assert_eq!(parse_ppid_stat(stat), Some(1000));
        let comm_paren = "99 (some)name) S 1 99 1 0";
        assert_eq!(parse_ppid_stat(comm_paren), Some(1));
    }

    #[test]
    fn kinds_cover_backlog() {
        assert_eq!(AppKind::Firefox.label(), "firefox");
        assert_eq!(AppKind::Chromium.label(), "chromium");
        assert_eq!(AppKind::Electron.label(), "electron");
    }

    #[test]
    fn parse_firejail_wrapper_target() {
        let s = "#! /nix/store/x-bash/bin/bash -e\nexec /run/wrappers/bin/firejail '--blacklist=/etc/ld-nix.so.preload' '--profile=/nix/store/p/firefox.profile' -- /nix/store/abc-firefox-libc-malloc-159.0.1/bin/firefox \"$@\"\n";
        assert_eq!(
            parse_firejail_target(s).as_deref(),
            Some("/nix/store/abc-firefox-libc-malloc-159.0.1/bin/firefox")
        );
        assert_eq!(parse_firejail_target("exec /bin/foo \"$@\""), None);
    }

    fn app(kind: AppKind) -> App {
        App {
            kind,
            launcher: PathBuf::from("/bin/x"),
        }
    }

    fn report(
        alloc: &str,
        rc: i32,
        smoke: bool,
        children: usize,
        parent_mi: bool,
        child_mi: bool,
    ) -> SmokeReport {
        SmokeReport {
            alloc: alloc.into(),
            rc,
            smoke_ok: smoke,
            parent_mi,
            child_mi,
            children_seen: children,
            via_preload_file: true,
            ..Default::default()
        }
    }

    #[test]
    fn matching_c_crash_is_ok_when_control_passed() {
        let control = report("libc", 0, true, 5, false, false);
        let rust = report("rewrite", 139, false, 3, true, true);
        let c = report("c-mimalloc", 139, false, 3, true, true);
        assert!(judge(&app(AppKind::Firefox), &control, &rust, Some(&c)).is_ok());
    }

    #[test]
    fn rewrite_crash_vs_c_pass_is_fail() {
        let control = report("libc", 0, true, 8, false, false);
        let rust = report("rewrite", 139, false, 3, true, true);
        let c = report("c-mimalloc", 0, true, 8, true, true);
        assert!(judge(&app(AppKind::Chromium), &control, &rust, Some(&c)).is_err());
    }

    #[test]
    fn rewrite_crash_without_oracle_is_fail() {
        let control = report("libc", 0, true, 8, false, false);
        let rust = report("rewrite", 139, false, 3, true, true);
        let err = judge(&app(AppKind::Electron), &control, &rust, None).unwrap_err();
        assert!(format!("{err}").contains("rewrite-only"), "{err}");
    }

    #[test]
    fn different_c_crash_class_is_fail() {
        let control = report("libc", 0, true, 8, false, false);
        let rust = report("rewrite", 139, false, 3, true, true); // SIGSEGV
        let c = report("c-mimalloc", 134, false, 3, true, true); // SIGABRT
        assert!(judge(&app(AppKind::Chromium), &control, &rust, Some(&c)).is_err());
        let c_timeout = report("c-mimalloc", 124, false, 3, true, true);
        assert!(judge(&app(AppKind::Chromium), &control, &rust, Some(&c_timeout)).is_err());
    }

    #[test]
    fn signal_field_wins_over_rc() {
        let mut r = report("rewrite", 255, false, 1, true, true);
        r.signal = Some(11);
        assert_eq!(r.fail_class(), Some(FailClass::Signal(11)));
        assert_eq!(
            report("rewrite", 139, false, 1, true, true).fail_class(),
            Some(FailClass::Signal(11))
        );
        assert_eq!(
            report("rewrite", 2, false, 1, true, true).fail_class(),
            Some(FailClass::Exit(2))
        );
        assert_eq!(report("rewrite", 0, true, 4, true, true).fail_class(), None);
        assert_eq!(report("libc", 0, true, 4, false, false).fail_class(), None);
    }

    #[test]
    fn foreign_mimalloc_mapping_fails_rewrite() {
        let control = report("libc", 0, true, 8, false, false);
        let mut rust = report("rewrite", 0, true, 8, true, true);
        rust.foreign_mi = vec!["/nix/store/c-mimalloc/lib/libmimalloc-secure.so.3.4".into()];
        assert_eq!(rust.fail_class(), Some(FailClass::Foreign));
        let c = report("c-mimalloc", 0, true, 8, true, true);
        assert!(judge(&app(AppKind::Chromium), &control, &rust, Some(&c)).is_err());
    }

    #[test]
    fn libc_control_failure_is_recipe_error() {
        let control = report("libc", 1, false, 0, false, false);
        let rust = report("rewrite", 0, true, 3, true, true);
        let err = judge(&app(AppKind::Firefox), &control, &rust, None).unwrap_err();
        assert!(format!("{err}").contains("control"), "{err}");
    }

    #[test]
    fn maps_parsing_and_foreign_detection() {
        let maps = "\
7f00-7f10 r--p 00000000 00:1f 123 /home/u/rust/target/release/libmimalloc.so
7f10-7f20 r-xp 00010000 00:1f 123 /home/u/rust/target/release/libmimalloc.so
7f20-7f30 r--p 00000000 00:1f 124 /home/u/rust/target/release/libmimalloc-secure.so
7f30-7f40 r--p 00000000 00:1f 999 /nix/store/c-mimalloc-3.4.5/lib/libmimalloc-secure.so.3.4
7f40-7f50 r--p 00000000 00:1f 77 /nix/store/glibc/lib/libc.so.6
7f50-7f60 rw-p 00000000 00:00 0 [heap]
";
        let got = mimalloc_maps(maps);
        assert_eq!(got.len(), 3, "{got:?}");
        let allowed = vec![
            PathBuf::from("/home/u/rust/target/release/libmimalloc.so"),
            PathBuf::from("/home/u/rust/target/release/libmimalloc-secure.so"),
        ];
        assert_eq!(
            foreign_mimalloc(&got, &allowed),
            vec!["/nix/store/c-mimalloc-3.4.5/lib/libmimalloc-secure.so.3.4".to_string()]
        );
    }

    #[test]
    fn coredumpctl_list_pids() {
        let list = "\
Fri 2026-11-27 14:31:02 MST  12345  1000  100 SIGSEGV present  /nix/store/x-chromium/libexec/chromium/chromium  1.2M
Fri 2026-11-27 14:31:09 MST  22222  1000  100 SIGABRT missing  /nix/store/x-firefox/lib/firefox/firefox  -
";
        assert_eq!(coredump_pids(list), vec![12345, 22222]);
        assert!(coredump_pids("No coredumps found.").is_empty());
    }

    #[test]
    fn bwrap_wrapper_skipped_in_foreign_check() {
        assert!(is_bwrap_wrapper(true, 100, 100, "bwrap"));
        assert!(is_bwrap_wrapper(true, 100, 100, "other"));
        assert!(is_bwrap_wrapper(true, 101, 100, "bwrap"));
        assert!(!is_bwrap_wrapper(true, 101, 100, "firefox"));
        assert!(!is_bwrap_wrapper(false, 100, 100, "firefox"));
        assert!(!is_bwrap_wrapper(false, 100, 100, "bwrap"));
    }
}
