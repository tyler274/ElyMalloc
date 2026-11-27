//! NixOS `memoryAllocator` injection shared by `browsers`, `world`, and
//! `projects`: a preload file bound over `/etc/ld-nix.so.preload` (and the
//! `/etc/static` copy) with bubblewrap, else `LD_PRELOAD`.
//!
//! The rewrite ships two SONAMEs (`libmimalloc.so.3`, `libmimalloc-secure.so.3`).
//! Both are listed so a binary with `DT_NEEDED libmimalloc-secure.so.3` (nixpkgs
//! mold, Chromium helpers) binds the preloaded rewrite instead of pulling C
//! mimalloc in beside it.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Sibling file names that carry the other rewrite SONAME.
pub fn companion_so_names(file_name: &str) -> &'static [&'static str] {
    if file_name.contains("secure") {
        &["libmimalloc.so", "libmimalloc.so.3"]
    } else {
        &["libmimalloc-secure.so.3", "libmimalloc-secure.so"]
    }
}

/// `so` plus any companion SONAME next to it, canonicalized and deduplicated.
pub fn preload_sos(so: &Path) -> Result<Vec<PathBuf>> {
    let abs = so
        .canonicalize()
        .with_context(|| format!("canonicalize {}", so.display()))?;
    let mut out = vec![abs.clone()];
    let Some(dir) = so.parent() else {
        return Ok(out);
    };
    let name = so.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    for extra in companion_so_names(name) {
        let p = dir.join(extra);
        if !p.exists() {
            continue;
        }
        let c = p.canonicalize().unwrap_or(p);
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}

/// Contents of an `ld-nix.so.preload` (one path per line).
pub fn preload_file_text(sos: &[PathBuf]) -> String {
    sos.iter().map(|p| format!("{}\n", p.display())).collect()
}

/// Write `work/ld-nix.so.preload` (empty for the libc control).
pub fn write_preload_file(work: &Path, so: Option<&Path>) -> Result<PathBuf> {
    let path = work.join("ld-nix.so.preload");
    let text = match so {
        Some(so) => preload_file_text(&preload_sos(so)?),
        None => String::new(),
    };
    fs::write(&path, text)?;
    Ok(path)
}

/// `LD_PRELOAD` value for the bwrap-less fallback.
pub fn ld_preload_value(so: &Path) -> Result<OsString> {
    let mut joined = OsString::new();
    for (i, p) in preload_sos(so)?.into_iter().enumerate() {
        if i > 0 {
            joined.push(":");
        }
        joined.push(p);
    }
    Ok(joined)
}

/// Absolute `.../bin/bwrap` from hide-system-malloc wrap scripts.
pub fn parse_embedded_bwrap(script: &str) -> Option<String> {
    for line in script.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("exec ") else {
            continue;
        };
        let path = rest.split_whitespace().next()?;
        if path.ends_with("/bin/bwrap") {
            return Some(path.to_string());
        }
    }
    None
}

pub fn find_bwrap() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BWRAP")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| crate::which("bwrap"))
    {
        return Some(p);
    }
    for name in [
        "firefox",
        "microsoft-edge",
        "microsoft-edge-stable",
        "signal-desktop",
    ] {
        let Some(p) = crate::which(name) else {
            continue;
        };
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        if let Some(b) = parse_embedded_bwrap(&text) {
            let pb = PathBuf::from(&b);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    None
}

/// Paths to bind the preload file over: `/etc/ld-nix.so.preload`,
/// `/etc/static/ld-nix.so.preload`, and the store files they resolve to.
pub fn preload_bind_dests() -> Vec<PathBuf> {
    bind_dests_from(&[
        PathBuf::from("/etc/ld-nix.so.preload"),
        PathBuf::from("/etc/static/ld-nix.so.preload"),
    ])
}

fn bind_dests_from(candidates: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for c in candidates {
        if c.symlink_metadata().is_ok() {
            if let Ok(real) = fs::canonicalize(c) {
                if real.is_file() {
                    push(real);
                }
            }
            if c.is_file() && !c.is_symlink() {
                push(c.clone());
            }
        } else if c.parent().is_some_and(Path::is_dir) {
            push(c.clone());
        }
    }
    if out.is_empty() {
        out.push(PathBuf::from("/etc/ld-nix.so.preload"));
    }
    out
}

/// bwrap argv up to (not including) the program: share `/`, fresh `/proc`,
/// and bind `preload_file` over every [`preload_bind_dests`] entry.
pub fn bwrap_args(preload_file: &Path, chdir: Option<&Path>) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        "--bind".into(),
        "/".into(),
        "/".into(),
        "--dev-bind".into(),
        "/dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--die-with-parent".into(),
    ];
    if let Some(dir) = chdir {
        argv.push("--chdir".into());
        argv.push(dir.as_os_str().to_os_string());
    }
    for d in preload_bind_dests() {
        argv.push("--ro-bind".into());
        argv.push(preload_file.as_os_str().to_os_string());
        argv.push(d.into());
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companions_cover_both_sonames() {
        assert!(companion_so_names("libmimalloc.so").contains(&"libmimalloc-secure.so.3"));
        assert!(companion_so_names("libmimalloc.so.3").contains(&"libmimalloc-secure.so.3"));
        assert!(companion_so_names("libmimalloc-secure.so").contains(&"libmimalloc.so"));
        assert!(companion_so_names("libmimalloc-secure.so.3").contains(&"libmimalloc.so.3"));
    }

    #[test]
    fn preload_lists_primary_then_companion() {
        let dir = std::env::temp_dir().join(format!("nixpreload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("libmimalloc.so"), b"x").unwrap();
        fs::write(dir.join("libmimalloc-secure.so"), b"y").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("libmimalloc-secure.so", dir.join("libmimalloc-secure.so.3"))
            .unwrap();
        let sos = preload_sos(&dir.join("libmimalloc.so")).unwrap();
        assert_eq!(sos.len(), 2, "{sos:?}");
        assert!(sos[0].ends_with("libmimalloc.so"));
        assert!(sos[1].ends_with("libmimalloc-secure.so"));
        let text = preload_file_text(&sos);
        assert_eq!(text.lines().count(), 2);
        let work = dir.join("w");
        fs::create_dir_all(&work).unwrap();
        let f = write_preload_file(&work, Some(&dir.join("libmimalloc.so"))).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), text);
        let f = write_preload_file(&work, None).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), "");
        let lp = ld_preload_value(&dir.join("libmimalloc.so")).unwrap();
        assert_eq!(lp.to_string_lossy().matches(':').count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bind_dests_follow_static_symlink() {
        let dir = std::env::temp_dir().join(format!("nixpreload-dests-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("etc/static")).unwrap();
        fs::write(dir.join("store-preload"), b"/x/libmimalloc.so\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.join("store-preload"),
            dir.join("etc/static/ld-nix.so.preload"),
        )
        .unwrap();
        let top = dir.join("etc/ld-nix.so.preload");
        let stat = dir.join("etc/static/ld-nix.so.preload");
        let got = bind_dests_from(&[top.clone(), stat]);
        // Missing top-level file is still bound (bwrap creates it); the
        // /etc/static symlink is bound through its store target.
        assert!(got.contains(&top), "{got:?}");
        assert!(
            got.contains(&dir.join("store-preload").canonicalize().unwrap()),
            "{got:?}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parse_embedded_bwrap_path() {
        let s = r#"exec /nix/store/abc-bubblewrap-0.11.2/bin/bwrap "${args[@]}" "$real" "$@""#;
        assert_eq!(
            parse_embedded_bwrap(s).as_deref(),
            Some("/nix/store/abc-bubblewrap-0.11.2/bin/bwrap")
        );
    }

    #[test]
    fn bwrap_args_bind_preload_and_chdir() {
        let a = bwrap_args(Path::new("/tmp/p"), Some(Path::new("/w")));
        let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
        assert!(s.windows(2).any(|w| w == ["--chdir", "/w"]));
        assert!(s.iter().filter(|x| *x == "--ro-bind").count() >= 1);
        assert!(s.contains(&"/tmp/p".to_string()));
    }
}
