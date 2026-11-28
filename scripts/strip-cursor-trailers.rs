//! Strip Cursor agent commit trailers from git history.
//!
//! Default window is the last **two months**. Only the current branch from the
//! oldest matching commit through `HEAD` is rewritten (not `--all`, not every
//! upstream commit that happens to be dated in that window).
//!
//! ```text
//! rustc --edition 2021 -C opt-level=2 scripts/strip-cursor-trailers.rs -o /tmp/strip-cursor-trailers
//! /tmp/strip-cursor-trailers
//! /tmp/strip-cursor-trailers --rewrite --force
//! ```
//!
//! `git filter-branch --msg-filter` invokes this binary with `--msg-filter`
//! (stdin = commit message, stdout = stripped message).

use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

const DEFAULT_SINCE: &str = "2 months ago";

struct Args {
    rewrite: bool,
    force: bool,
    msg_filter: bool,
    since: String,
}

fn usage() {
    eprint!(
        "\
strip-cursor-trailers — remove Cursor Co-authored-by trailers from git history

Usage:
  strip-cursor-trailers [--since <when>]
  strip-cursor-trailers --rewrite --force [--since <when>]
  strip-cursor-trailers --msg-filter

Default --since is \"{DEFAULT_SINCE}\". Listing is the default. Rewrite
starts at the parent of the oldest matching commit on HEAD (not every
upstream commit dated in the window).
"
    );
}

fn parse_args() -> Args {
    let mut rewrite = false;
    let mut force = false;
    let mut msg_filter = false;
    let mut since = DEFAULT_SINCE.to_string();
    let mut argv = env::args().skip(1);
    while let Some(a) = argv.next() {
        match a.as_str() {
            "-h" | "--help" => {
                usage();
                process::exit(0);
            }
            "--rewrite" => rewrite = true,
            "--force" => force = true,
            "--msg-filter" => msg_filter = true,
            "--since" => {
                since = argv.next().unwrap_or_else(|| {
                    eprintln!("--since requires a value");
                    process::exit(2);
                });
            }
            s if s.starts_with("--since=") => {
                since = s["--since=".len()..].to_string();
                if since.is_empty() {
                    eprintln!("--since requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("unknown argument: {other}");
                usage();
                process::exit(2);
            }
        }
    }
    if msg_filter && (rewrite || force) {
        eprintln!("--msg-filter cannot be combined with --rewrite/--force");
        process::exit(2);
    }
    Args {
        rewrite,
        force,
        msg_filter,
        since,
    }
}

fn fail(msg: impl AsRef<str>) -> ! {
    eprintln!("{}", msg.as_ref());
    process::exit(1);
}

/// True if `line` is a Cursor / cursoragent git trailer.
fn is_cursor_trailer(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.contains("cursoragent@cursor.com") {
        return true;
    }
    if lower.starts_with("co-authored-by:") {
        let rest = lower["co-authored-by:".len()..].trim();
        if rest.starts_with("cursor ") || rest.starts_with("cursor<") || rest == "cursor" {
            return true;
        }
        if rest.starts_with("cursor agent") {
            return true;
        }
    }
    if (lower.starts_with("made-with:") || lower.starts_with("generated-by:"))
        && lower.contains("cursor")
    {
        return true;
    }
    false
}

/// Remove Cursor trailers and trailing blank lines; keep a final newline.
fn strip_cursor_trailers(msg: &str) -> String {
    let mut lines: Vec<&str> = msg.lines().filter(|l| !is_cursor_trailer(l)).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn git_in(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(repo);
    c
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    git_stdout_status(repo, args).unwrap_or_else(|e| fail(e))
}

fn git_stdout_status(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = git_in(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn repo_root() -> PathBuf {
    let mut p = env::current_dir().unwrap_or_else(|e| fail(format!("cwd: {e}")));
    loop {
        if p.join(".git").exists() {
            return p;
        }
        if !p.pop() {
            fail("not inside a git repository");
        }
    }
}

/// `(hash, message)` for commits on `HEAD` in the `--since` window.
fn commits_since(repo: &Path, since: &str) -> Vec<(String, String)> {
    let raw = git_stdout(
        repo,
        &["log", "--since", since, "--format=%H%x00%B%x1e", "HEAD"],
    );
    let mut v = Vec::new();
    for rec in raw.split('\u{1e}') {
        let rec = rec.trim_start_matches(['\0', '\n']).trim_end_matches('\0');
        if rec.is_empty() {
            continue;
        }
        let Some((hash, msg)) = rec.split_once('\0') else {
            continue;
        };
        v.push((hash.trim().to_string(), msg.to_string()));
    }
    v
}

fn has_cursor_trailer(msg: &str) -> bool {
    msg.lines().any(is_cursor_trailer)
}

fn matching(repo: &Path, since: &str) -> Vec<(String, String)> {
    commits_since(repo, since)
        .into_iter()
        .filter(|(_, msg)| has_cursor_trailer(msg))
        .collect()
}

fn list(repo: &Path, since: &str) {
    let hits = matching(repo, since);
    if hits.is_empty() {
        eprintln!("no Cursor trailers in commits since {since}");
        return;
    }
    eprintln!(
        "{} commit(s) since {since} with Cursor trailers:",
        hits.len()
    );
    for (hash, msg) in &hits {
        let subj = msg.lines().next().unwrap_or("");
        println!("{hash} {subj}");
    }
}

fn has_origin_remote(repo: &Path) -> bool {
    git_in(repo)
        .args(["remote", "get-url", "origin"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn rewrite(repo: &Path, since: &str) {
    let hits = matching(repo, since);
    if hits.is_empty() {
        eprintln!("no Cursor trailers in commits since {since}; nothing to rewrite");
        return;
    }
    let exe = env::current_exe().unwrap_or_else(|e| fail(format!("current_exe: {e}")));
    let filter = format!("'{}' --msg-filter", exe.display());
    let exclude_origin = has_origin_remote(repo);
    let oldest = hits.last().map(|(h, _)| h.as_str()).unwrap();
    let range = match git_stdout_status(repo, &["rev-parse", "--verify", &format!("{oldest}^")]) {
        Ok(parent) => format!("{}..HEAD", parent.trim()),
        Err(_) => "HEAD".to_string(),
    };
    let mut cmd = git_in(repo);
    cmd.args(["filter-branch", "-f", "--msg-filter", &filter, "--", &range]);
    if exclude_origin {
        // Keep origin commit IDs so merge second-parents stay in sync with upstream.
        cmd.args(["--not", "--remotes=origin"]);
        eprintln!(
            "rewriting {range} excluding origin/* ({} Cursor trailer commit(s) since {since})",
            hits.len()
        );
    } else {
        eprintln!(
            "rewriting {range} ({} Cursor trailer commit(s) since {since})",
            hits.len()
        );
    }
    let st = cmd
        .env("FILTER_BRANCH_SQUELCH_WARNING", "1")
        .stdin(Stdio::null())
        .status()
        .unwrap_or_else(|e| fail(format!("git filter-branch: {e}")));
    if !st.success() {
        fail("git filter-branch failed");
    }
    eprintln!("done. force-push the branch if it was published (`git push --force-with-lease`).");
}

fn filter_stdin() {
    let mut buf = String::new();
    io::stdin()
        .read_to_string(&mut buf)
        .unwrap_or_else(|e| fail(format!("read commit message: {e}")));
    let stripped = strip_cursor_trailers(&buf);
    io::stdout()
        .write_all(stripped.as_bytes())
        .unwrap_or_else(|e| fail(format!("write commit message: {e}")));
}

fn run(args: Args) {
    if args.msg_filter {
        filter_stdin();
        return;
    }
    let repo = repo_root();
    if args.rewrite {
        if !args.force {
            fail("refusing to rewrite history without --force (then force-push if published)");
        }
        rewrite(&repo, &args.since);
        return;
    }
    list(&repo, &args.since);
}

fn main() {
    run(parse_args());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_cursoragent_coauthor() {
        let msg = "Fix the thing.\n\nCo-authored-by: Cursor <cursoragent@cursor.com>\n";
        assert_eq!(strip_cursor_trailers(msg), "Fix the thing.\n");
    }

    #[test]
    fn keeps_human_coauthor() {
        let msg = "Fix.\n\nCo-authored-by: Ada <ada@example.com>\n";
        assert_eq!(strip_cursor_trailers(msg), msg);
    }

    #[test]
    fn strips_made_with_and_agent_name() {
        let msg =
            "Subject\n\nMade-with: Cursor\nCo-authored-by: Cursor Agent <cursoragent@cursor.com>\n";
        assert_eq!(strip_cursor_trailers(msg), "Subject\n");
    }

    #[test]
    fn keeps_body_blank_line() {
        let msg = "Subject\n\nA paragraph.\n\nCo-authored-by: Cursor <cursoragent@cursor.com>\n";
        assert_eq!(strip_cursor_trailers(msg), "Subject\n\nA paragraph.\n");
    }

    #[test]
    fn trailer_detect_is_strict() {
        assert!(is_cursor_trailer(
            "Co-authored-by: Cursor <cursoragent@cursor.com>"
        ));
        assert!(!is_cursor_trailer(
            "Co-authored-by: Alice <alice@example.com>"
        ));
        assert!(!is_cursor_trailer("Discussed with Cursor in review."));
    }
}
