//! Firecracker microVM loop: boot the Nix guest from `rust/firecracker.nix` on
//! `/dev/kvm` and run guest suites (`c-abi`, `musl-smoke`, `browsers`).
//!
//! The guest prints [`SENTINEL`]`<rc>` on its serial console and reboots
//! (`reboot=k`), which makes Firecracker exit. The guest rc is the result;
//! a boot that never prints the sentinel is a failure (124).
//!
//! Guest discovery: `--guest` / `FC_GUEST`, else `nix build .#firecracker-guest`
//! (`.#firecracker-guest-browsers` with `NIX_BROWSERS=1`). Firecracker binary:
//! `FIRECRACKER`, `PATH`, else `nix build nixpkgs#firecracker`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use wait_timeout::ChildExt;

/// Printed by the guest init as `ELYMALLOC_FC_EXIT=<rc>` before rebooting.
pub const SENTINEL: &str = "ELYMALLOC_FC_EXIT=";
/// Default guest suites (CI loop). `browsers` is opt-in (`NIX_BROWSERS=1`).
pub const DEFAULT_SUITES: &str = "c-abi,musl-smoke";
/// Suites the guest init understands.
pub const KNOWN_SUITES: &[&str] = &["c-abi", "musl-smoke", "browsers"];

#[derive(clap::Args, Debug, Clone)]
pub struct FcArgs {
    /// Comma-separated guest suites (default: c-abi,musl-smoke[,browsers with NIX_BROWSERS=1])
    #[arg(long)]
    pub suites: Option<String>,
    /// Guest directory with vmlinux, initrd, rootfs.squashfs (`FC_GUEST`)
    #[arg(long)]
    pub guest: Option<PathBuf>,
    #[arg(long, default_value_t = 4)]
    pub vcpus: u32,
    /// Guest RAM; the squashfs store is on disk, /tmp is tmpfs in RAM
    #[arg(long)]
    pub mem_mib: Option<u32>,
    /// Kill the VM after this many seconds
    #[arg(long, default_value_t = 1800)]
    pub timeout: u64,
    /// Write the config and print the command without booting
    #[arg(long)]
    pub dry_run: bool,
}

/// Firecracker `--config-file` contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub rootfs: PathBuf,
    pub boot_args: String,
    pub vcpus: u32,
    pub mem_mib: u32,
}

/// Kernel command line: serial console, reboot-on-exit, guest suites.
pub fn boot_args(suites: &str) -> String {
    format!(
        "console=ttyS0 reboot=k panic=1 pci=off i8042.noaux i8042.nomux i8042.dumbkbd elyrun={suites}"
    )
}

/// Reject suite lists the guest would not run (or that break the cmdline).
pub fn validate_suites(suites: &str) -> Result<()> {
    if suites.is_empty() {
        bail!("empty suite list");
    }
    for s in suites.split(',') {
        if !KNOWN_SUITES.contains(&s) {
            bail!(
                "unknown guest suite {s:?} (known: {})",
                KNOWN_SUITES.join(",")
            );
        }
    }
    Ok(())
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

impl VmConfig {
    pub fn to_json(&self) -> String {
        let p = |p: &Path| json_str(&p.to_string_lossy());
        format!(
            r#"{{
  "boot-source": {{
    "kernel_image_path": {},
    "initrd_path": {},
    "boot_args": {}
  }},
  "drives": [
    {{
      "drive_id": "store",
      "path_on_host": {},
      "is_root_device": false,
      "is_read_only": true
    }}
  ],
  "machine-config": {{
    "vcpu_count": {},
    "mem_size_mib": {},
    "smt": false
  }}
}}
"#,
            p(&self.kernel),
            p(&self.initrd),
            json_str(&self.boot_args),
            p(&self.rootfs),
            self.vcpus,
            self.mem_mib
        )
    }
}

/// Last `ELYMALLOC_FC_EXIT=<rc>` on the serial log. Tolerates `\r`, kernel
/// printk interleaving before the sentinel, and trailing reboot noise.
pub fn parse_sentinel(log: &str) -> Option<i32> {
    log.lines().rev().find_map(|l| {
        let i = l.rfind(SENTINEL)?;
        let rest = &l[i + SENTINEL.len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse().ok()
    })
}

/// Guest rc and Firecracker rc to the harness exit code. A missing sentinel
/// (guest hung, kernel panic before init, firecracker error) is 124.
pub fn result_code(sentinel: Option<i32>) -> i32 {
    sentinel.unwrap_or(124)
}

fn nix_build(attr: &str) -> Result<PathBuf> {
    let repo = crate::repo_root();
    let out = Command::new("nix")
        .args(["build", "--no-link", "--print-out-paths", "-L"])
        .arg(attr)
        .current_dir(&repo)
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("nix build {attr}"))?;
    if !out.status.success() {
        bail!("nix build {attr} failed");
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let line = s.lines().last().context("nix build printed no path")?;
    Ok(PathBuf::from(line.trim()))
}

fn guest_dir(args: &FcArgs, browsers: bool) -> Result<PathBuf> {
    if let Some(g) = args
        .guest
        .clone()
        .or_else(|| std::env::var_os("FC_GUEST").map(PathBuf::from))
    {
        return Ok(g);
    }
    let attr = if browsers {
        ".#firecracker-guest-browsers"
    } else {
        ".#firecracker-guest"
    };
    println!("==> nix build {attr}");
    nix_build(attr)
}

fn firecracker_bin() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("FIRECRACKER") {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = crate::which("firecracker") {
        return Ok(p);
    }
    println!("==> nix build nixpkgs#firecracker");
    let repo = crate::repo_root();
    let out = Command::new("nix")
        .args(["build", "--no-link", "--print-out-paths", "--inputs-from"])
        .arg(&repo)
        .arg("nixpkgs#firecracker")
        .stderr(Stdio::inherit())
        .output()
        .context("nix build nixpkgs#firecracker")?;
    if !out.status.success() {
        bail!("nix build nixpkgs#firecracker failed");
    }
    let s = String::from_utf8_lossy(&out.stdout);
    Ok(PathBuf::from(s.trim()).join("bin/firecracker"))
}

fn kvm_usable() -> Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map(|_| ())
        .context("/dev/kvm is not read/writable (enable KVM or add yourself to the kvm group)")
}

/// Boot the guest; returns the guest exit code (0 = all suites passed).
pub fn run(args: FcArgs) -> Result<i32> {
    let browsers = crate::env_is_one("NIX_BROWSERS");
    let suites = args.suites.clone().unwrap_or_else(|| {
        if browsers {
            format!("{DEFAULT_SUITES},browsers")
        } else {
            DEFAULT_SUITES.to_string()
        }
    });
    validate_suites(&suites)?;
    let guest = guest_dir(
        &args,
        browsers || suites.split(',').any(|s| s == "browsers"),
    )?;
    let resolve = |name: &str| -> Result<PathBuf> {
        let p = guest.join(name);
        p.canonicalize()
            .with_context(|| format!("guest is missing {}", p.display()))
    };
    let cfg = VmConfig {
        kernel: resolve("vmlinux")?,
        initrd: resolve("initrd")?,
        rootfs: resolve("rootfs.squashfs")?,
        boot_args: boot_args(&suites),
        vcpus: args.vcpus,
        mem_mib: args.mem_mib.unwrap_or(if browsers { 4096 } else { 2048 }),
    };
    let work = crate::rust_root().join("target/firecracker");
    std::fs::create_dir_all(&work)?;
    let cfg_path = work.join("config.json");
    std::fs::write(&cfg_path, cfg.to_json())?;
    let fc = firecracker_bin()?;
    println!(
        "==> {} --no-api --config-file {} (suites {suites})",
        fc.display(),
        cfg_path.display()
    );
    if args.dry_run {
        print!("{}", cfg.to_json());
        return Ok(0);
    }
    kvm_usable()?;

    let log_path = work.join("serial.log");
    let mut log = std::fs::File::create(&log_path)?;
    let mut child = Command::new(&fc)
        .args(["--no-api", "--level", "Warning", "--config-file"])
        .arg(&cfg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("spawn {}", fc.display()))?;
    let out = child.stdout.take().expect("stdout pipe");
    let reader = std::thread::spawn(move || {
        let mut all = String::new();
        let mut r = BufReader::new(out);
        let mut buf = Vec::new();
        while r
            .read_until(b'\n', &mut buf)
            .map(|n| n > 0)
            .unwrap_or(false)
        {
            let line = String::from_utf8_lossy(&buf).into_owned();
            print!("{line}");
            let _ = std::io::stdout().flush();
            all.push_str(&line);
            buf.clear();
        }
        all
    });
    let status = match child.wait_timeout(Duration::from_secs(args.timeout))? {
        Some(st) => Some(st),
        None => {
            eprintln!("firecracker: timeout after {}s; killing VM", args.timeout);
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    };
    let text = reader.join().unwrap_or_default();
    log.write_all(text.as_bytes())?;
    let sentinel = parse_sentinel(&text);
    let rc = result_code(sentinel);
    match sentinel {
        Some(g) => println!(
            "==> guest exit {g} (firecracker {}; log {})",
            status.map(crate::process::status_code).unwrap_or(124),
            log_path.display()
        ),
        None => eprintln!(
            "firecracker: no {SENTINEL} sentinel on serial (log {})",
            log_path.display()
        ),
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> VmConfig {
        VmConfig {
            kernel: "/nix/store/k/vmlinux".into(),
            initrd: "/nix/store/i/initrd".into(),
            rootfs: "/nix/store/r/rootfs.squashfs".into(),
            boot_args: boot_args("c-abi,musl-smoke"),
            vcpus: 4,
            mem_mib: 2048,
        }
    }

    #[test]
    fn boot_args_reboot_and_suites() {
        let a = boot_args("c-abi");
        assert!(a.contains("console=ttyS0"));
        assert!(a.contains("reboot=k"));
        assert!(a.contains("panic=1"));
        assert!(a.ends_with("elyrun=c-abi"));
    }

    #[test]
    fn config_json_has_required_sections() {
        let j = cfg().to_json();
        for k in [
            "\"boot-source\"",
            "\"kernel_image_path\": \"/nix/store/k/vmlinux\"",
            "\"initrd_path\": \"/nix/store/i/initrd\"",
            "\"path_on_host\": \"/nix/store/r/rootfs.squashfs\"",
            "\"is_read_only\": true",
            "\"is_root_device\": false",
            "\"vcpu_count\": 4",
            "\"mem_size_mib\": 2048",
            "elyrun=c-abi,musl-smoke",
        ] {
            assert!(j.contains(k), "missing {k} in {j}");
        }
    }

    #[test]
    fn config_json_escapes() {
        let mut c = cfg();
        c.kernel = "/tmp/a \"b\"\\c".into();
        let j = c.to_json();
        assert!(j.contains(r#""/tmp/a \"b\"\\c""#), "{j}");
    }

    #[test]
    fn config_json_balanced() {
        let j = cfg().to_json();
        assert_eq!(j.matches('{').count(), j.matches('}').count());
        assert_eq!(j.matches('[').count(), j.matches(']').count());
    }

    #[test]
    fn sentinel_zero_and_nonzero() {
        assert_eq!(parse_sentinel("boot\nELYMALLOC_FC_EXIT=0\n"), Some(0));
        assert_eq!(
            parse_sentinel("x\r\nELYMALLOC_FC_EXIT=17\r\n[  1.0] reboot: Restarting system\r\n"),
            Some(17)
        );
    }

    #[test]
    fn sentinel_last_wins_and_interleaved() {
        let log = "ELYMALLOC_FC_EXIT=0\n[ 2.1] random: crng ELYMALLOC_FC_EXIT=3\n";
        assert_eq!(parse_sentinel(log), Some(3));
    }

    #[test]
    fn sentinel_missing_or_garbage() {
        assert_eq!(parse_sentinel(""), None);
        assert_eq!(parse_sentinel("Kernel panic - not syncing\n"), None);
        assert_eq!(parse_sentinel("ELYMALLOC_FC_EXIT=\n"), None);
        assert_eq!(result_code(None), 124);
        assert_eq!(result_code(Some(0)), 0);
        assert_eq!(result_code(Some(1)), 1);
    }

    #[test]
    fn suites_validated() {
        assert!(validate_suites(DEFAULT_SUITES).is_ok());
        assert!(validate_suites("c-abi,musl-smoke,browsers").is_ok());
        assert!(validate_suites("").is_err());
        assert!(validate_suites("c-abi init=/bin/sh").is_err());
        assert!(validate_suites("world").is_err());
    }

    #[test]
    fn sentinel_matches_nix_guest() {
        let nix = std::fs::read_to_string(crate::rust_root().join("firecracker.nix")).unwrap();
        assert!(nix.contains(&format!("sentinel = \"{SENTINEL}\"")));
        assert!(nix.contains(&format!("defaultSuites ? \"{DEFAULT_SUITES}\"")));
    }
}
