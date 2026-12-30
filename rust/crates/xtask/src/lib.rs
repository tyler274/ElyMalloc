#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const VALID_BINDINGS: &[&str] = &["direct", "extracted", "model-bound"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofStats {
    pub proofs_on_disk: usize,
    pub manifest_entries: usize,
    pub manifests_loaded: usize,
    pub unbound_proofs: usize,
    pub orphan_crates: usize,
    pub symbols_checked: usize,
    pub constants_checked: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatchetReport {
    pub verus_proof_fns: usize,
    pub kani_harnesses: usize,
    pub loom_tests: usize,
    pub verus_escapes: usize,
    pub kani_assumes: usize,
}

#[derive(Debug, Default)]
struct ParsedManifest {
    max_unbound: Option<i64>,
    max_orphans: Option<i64>,
    entries: Vec<ManifestEntry>,
}

#[derive(Debug, Default)]
struct ManifestEntry {
    proof: Option<String>,
    binding: Option<String>,
    targets: Vec<String>,
    symbols: Vec<String>,
    constants: BTreeMap<String, i128>,
    constant_errors: Vec<String>,
}

pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.to_path_buf();
    loop {
        if cur.join("formal").is_dir() && cur.join("rust").join("Cargo.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

pub fn normalize_rel(repo_root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(repo_root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn strip_rust_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut block_depth = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let ch = bytes[i];
        let nxt = bytes.get(i + 1).copied().unwrap_or(0);
        if block_depth > 0 {
            if ch == b'/' && nxt == b'*' {
                block_depth += 1;
                i += 2;
            } else if ch == b'*' && nxt == b'/' {
                block_depth -= 1;
                i += 2;
            } else if ch == b'\n' {
                out.push('\n');
                i += 1;
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            let s = &text[i..];
            let c = s.chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
            if c == '\\' && i < bytes.len() {
                let esc = text[i..].chars().next().unwrap();
                out.push(esc);
                i += esc.len_utf8();
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if ch == b'/' && nxt == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && nxt == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if ch == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
            continue;
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

pub fn strip_lean_comments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        let ch = bytes[i];
        let nxt = bytes.get(i + 1).copied().unwrap_or(0);
        if block_depth > 0 {
            if ch == b'/' && nxt == b'-' {
                block_depth += 1;
                i += 2;
            } else if ch == b'-' && nxt == b'/' {
                block_depth -= 1;
                i += 2;
            } else if ch == b'\n' {
                out.push('\n');
                i += 1;
            } else {
                i += 1;
            }
            continue;
        }
        if ch == b'-' && nxt == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && nxt == b'-' {
            block_depth = 1;
            i += 2;
            continue;
        }
        let c = text[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_rust_int_suffix(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    let bytes = expr.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let tok = &expr[start..i];
            let mut stripped = tok;
            for suf in [
                "u128", "i128", "usize", "isize", "u64", "i64", "u32", "i32", "u16", "i16", "u8",
                "i8",
            ] {
                if let Some(prefix) = tok.strip_suffix(suf) {
                    stripped = prefix;
                    break;
                }
            }
            out.push_str(stripped);
        } else {
            let c = expr[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

pub fn parse_simple_int(expr: &str) -> Option<i128> {
    let cleaned = strip_rust_int_suffix(expr.trim());
    let bytes = cleaned.as_bytes();
    let mut tokens: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'<' && bytes.get(i + 1) == Some(&b'<') {
            tokens.push("<<".to_string());
            i += 2;
        } else if bytes[i] == b'>' && bytes.get(i + 1) == Some(&b'>') {
            tokens.push(">>".to_string());
            i += 2;
        } else if matches!(bytes[i], b'(' | b')' | b'+' | b'-' | b'*') {
            tokens.push((bytes[i] as char).to_string());
            i += 1;
        } else if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            tokens.push(cleaned[start..i].to_string());
        } else {
            return None;
        }
    }
    let mut idx = 0usize;
    let val = parse_shift(&tokens, &mut idx)?;
    (idx == tokens.len()).then_some(val)
}

fn parse_shift(tokens: &[String], idx: &mut usize) -> Option<i128> {
    let mut val = parse_add(tokens, idx)?;
    while *idx < tokens.len() && (tokens[*idx] == "<<" || tokens[*idx] == ">>") {
        let op = tokens[*idx].as_str();
        *idx += 1;
        let rhs = parse_add(tokens, idx)?;
        if !(0..=126).contains(&rhs) {
            return None;
        }
        val = if op == "<<" {
            val.checked_shl(rhs as u32)?
        } else {
            val.checked_shr(rhs as u32)?
        };
    }
    Some(val)
}

fn parse_add(tokens: &[String], idx: &mut usize) -> Option<i128> {
    let mut val = parse_mul(tokens, idx)?;
    while *idx < tokens.len() && (tokens[*idx] == "+" || tokens[*idx] == "-") {
        let op = tokens[*idx].as_str();
        *idx += 1;
        let rhs = parse_mul(tokens, idx)?;
        val = if op == "+" {
            val.checked_add(rhs)?
        } else {
            val.checked_sub(rhs)?
        };
    }
    Some(val)
}

fn parse_mul(tokens: &[String], idx: &mut usize) -> Option<i128> {
    let mut val = parse_atom(tokens, idx)?;
    while *idx < tokens.len() && tokens[*idx] == "*" {
        *idx += 1;
        let rhs = parse_atom(tokens, idx)?;
        val = val.checked_mul(rhs)?;
    }
    Some(val)
}

fn parse_atom(tokens: &[String], idx: &mut usize) -> Option<i128> {
    let tok = tokens.get(*idx)?;
    if tok == "(" {
        *idx += 1;
        let val = parse_shift(tokens, idx)?;
        if tokens.get(*idx).map(String::as_str) != Some(")") {
            return None;
        }
        *idx += 1;
        return Some(val);
    }
    if tok == "-" {
        *idx += 1;
        return parse_atom(tokens, idx)?.checked_neg();
    }
    if tok.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        *idx += 1;
        let no_us = tok.replace('_', "");
        return parse_radix_int(&no_us);
    }
    None
}

fn parse_radix_int(s: &str) -> Option<i128> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i128::from_str_radix(hex, 16).ok()
    } else if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        i128::from_str_radix(bin, 2).ok()
    } else if let Some(oct) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        i128::from_str_radix(oct, 8).ok()
    } else {
        s.parse::<i128>().ok()
    }
}

pub fn extract_consts(path: &Path) -> BTreeMap<String, Vec<i128>> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let mut out: BTreeMap<String, Vec<i128>> = BTreeMap::new();
    if path.extension().and_then(|e| e.to_str()) == Some("lean") {
        let cleaned = strip_lean_comments(&text);
        for line in cleaned.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("def ") {
                if let Some((name_part, rhs)) = rest.split_once(":=") {
                    let name = name_part
                        .split(|c: char| c.is_whitespace() || c == ':')
                        .next()
                        .unwrap_or("");
                    if !name.is_empty() {
                        if let Some(val) = parse_simple_int(rhs) {
                            out.entry(name.to_string()).or_default().push(val);
                        }
                    }
                }
            }
        }
        return out;
    }

    let cleaned = strip_rust_comments(&text);
    for stmt in cleaned.split(';') {
        if let Some((lhs, rhs)) = stmt.split_once('=') {
            let toks: Vec<&str> = lhs.split_whitespace().collect();
            if let Some(cpos) = toks.iter().position(|t| *t == "const") {
                if let Some(name_tok) = toks.get(cpos + 1) {
                    let name = name_tok.trim_end_matches(':');
                    if name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                        && !name.is_empty()
                    {
                        if let Some(val) = parse_simple_int(rhs) {
                            out.entry(name.to_string()).or_default().push(val);
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn has_rust_symbol(cleaned: &str, symbol: &str) -> bool {
    let item_keywords = [
        "fn",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "macro_rules!",
    ];
    let bytes = cleaned.as_bytes();
    let sym = symbol.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && (is_ident_char(bytes[i]) || bytes[i] == b'!') {
                i += 1;
            }
            let kw = &cleaned[start..i];
            if item_keywords.contains(&kw) {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j + sym.len() <= bytes.len() && &bytes[j..j + sym.len()] == sym {
                    let after = bytes.get(j + sym.len()).copied().unwrap_or(0);
                    if !is_ident_char(after) {
                        return true;
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
        } else if bytes[i] == b'"' {
            in_str = true;
        } else if bytes[i] == b'#' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn unquote_toml_str(s: &str) -> Option<String> {
    let t = s.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        Some(t[1..t.len() - 1].to_string())
    } else {
        None
    }
}

fn parse_toml_string_array(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    for part in inner.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(unquote_toml_str(trimmed)?);
    }
    Some(out)
}

fn parse_manifest_toml(text: &str) -> Result<ParsedManifest, String> {
    let mut out = ParsedManifest::default();
    let mut section = String::new();
    let mut pending_key: Option<String> = None;
    let mut pending_val = String::new();

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(key) = pending_key.clone() {
            pending_val.push(' ');
            pending_val.push_str(line);
            if line.contains(']') {
                assign_manifest_kv(&mut out, &section, &key, &pending_val)?;
                pending_key = None;
                pending_val.clear();
            }
            continue;
        }
        if line == "[[entry]]" {
            section = "entry".to_string();
            out.entries.push(ManifestEntry::default());
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = sec.trim().to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("invalid TOML line: {line}"));
        };
        let key = k.trim();
        let val = v.trim();
        if val.starts_with('[') && !val.contains(']') {
            pending_key = Some(key.to_string());
            pending_val = val.to_string();
            continue;
        }
        assign_manifest_kv(&mut out, &section, key, val)?;
    }
    if pending_key.is_some() {
        return Err("unterminated TOML array".to_string());
    }
    Ok(out)
}

fn assign_manifest_kv(
    out: &mut ParsedManifest,
    section: &str,
    key: &str,
    val: &str,
) -> Result<(), String> {
    if section == "ratchet" {
        let parsed = val
            .parse::<i64>()
            .map_err(|_| format!("invalid integer for ratchet.{key}: {val}"))?;
        match key {
            "max_unbound_proofs" => out.max_unbound = Some(parsed),
            "max_orphan_crates" => out.max_orphans = Some(parsed),
            _ => {}
        }
        return Ok(());
    }
    if section != "entry" {
        return Ok(());
    }
    let entry = out
        .entries
        .last_mut()
        .ok_or_else(|| "entry field before [[entry]]".to_string())?;
    match key {
        "proof" => {
            entry.proof =
                Some(unquote_toml_str(val).ok_or_else(|| format!("invalid proof string: {val}"))?);
        }
        "binding" => {
            entry.binding = Some(
                unquote_toml_str(val).ok_or_else(|| format!("invalid binding string: {val}"))?,
            );
        }
        "targets" => {
            entry.targets = parse_toml_string_array(val)
                .ok_or_else(|| format!("invalid targets array: {val}"))?;
        }
        "symbols" => {
            entry.symbols = parse_toml_string_array(val)
                .ok_or_else(|| format!("invalid symbols array: {val}"))?;
        }
        "constants" => {
            let inner = val
                .trim()
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .ok_or_else(|| format!("invalid constants inline table: {val}"))?;
            for pair in inner.split(',') {
                let p = pair.trim();
                if p.is_empty() {
                    continue;
                }
                let Some((ck, cv)) = p.split_once('=') else {
                    entry.constant_errors.push(format!("invalid constant: {p}"));
                    continue;
                };
                let cname = ck.trim().to_string();
                match parse_simple_int(cv) {
                    Some(v) => {
                        entry.constants.insert(cname, v);
                    }
                    None => entry
                        .constant_errors
                        .push(format!("constant '{cname}' must be an integer, got {cv}")),
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(Result::ok).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "target" || name == ".git" {
            continue;
        }
        if p.is_dir() {
            walk_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

pub fn discover_manifests(repo_root: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let legacy = repo_root.join("formal").join("proof-manifest.toml");
    if legacy.is_file() {
        found.insert(legacy);
    }
    for base in [
        repo_root.join("rust").join("crates"),
        repo_root.join("crates"),
    ] {
        let mut files = Vec::new();
        walk_files(&base, &mut files);
        for p in files {
            let is_proof_manifest = p.file_name().and_then(|n| n.to_str()) == Some("manifest.toml")
                && p.parent()
                    .and_then(|d| d.file_name())
                    .and_then(|n| n.to_str())
                    == Some("proofs");
            if is_proof_manifest {
                found.insert(p);
            }
        }
    }
    found.into_iter().collect()
}

pub fn discover_proof_files(repo_root: &Path) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    let mut files = Vec::new();
    walk_files(&repo_root.join("formal").join("verus"), &mut files);
    for p in files.drain(..) {
        if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            found.insert(p);
        }
    }
    walk_files(&repo_root.join("formal").join("lean"), &mut files);
    for p in files.drain(..) {
        if p.extension().and_then(|e| e.to_str()) == Some("lean") {
            found.insert(p);
        }
    }
    for base in [
        repo_root.join("rust").join("crates"),
        repo_root.join("crates"),
    ] {
        walk_files(&base, &mut files);
        for p in files.drain(..) {
            let ext = p.extension().and_then(|e| e.to_str());
            let rel = normalize_rel(repo_root, &p);
            if (ext == Some("rs") && (rel.contains("/proofs/verus/") || rel.contains("/verus/")))
                || (ext == Some("lean") && rel.contains("/proofs/lean/"))
            {
                found.insert(p);
            }
        }
    }
    found.into_iter().collect()
}

pub fn discover_orphan_crates(repo_root: &Path) -> Vec<String> {
    let mut orphans = BTreeSet::new();
    for ws_root in [repo_root.to_path_buf(), repo_root.join("rust")] {
        let cargo_toml = ws_root.join("Cargo.toml");
        let crates_dir = ws_root.join("crates");
        if !cargo_toml.is_file() || !crates_dir.is_dir() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&cargo_toml) else {
            continue;
        };
        let (members, excludes) = parse_workspace_members(&text);
        let mut files = Vec::new();
        walk_files(&crates_dir, &mut files);
        for p in files {
            if p.file_name().and_then(|n| n.to_str()) != Some("Cargo.toml") {
                continue;
            }
            let Some(crate_dir) = p.parent() else {
                continue;
            };
            let rel_ws = normalize_rel(&ws_root, crate_dir);
            if members.contains(&rel_ws) || excludes.contains(&rel_ws) {
                continue;
            }
            orphans.insert(normalize_rel(repo_root, crate_dir));
        }
    }
    orphans.into_iter().collect()
}

fn parse_workspace_members(text: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut members = BTreeSet::new();
    let mut excludes = BTreeSet::new();
    let mut in_ws = false;
    let mut pending: Option<&str> = None;
    let mut buf = String::new();

    for raw in text.lines() {
        let line = strip_toml_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(target) = pending {
            buf.push(' ');
            buf.push_str(line);
            if line.contains(']') {
                if let Some(items) = parse_toml_string_array(&buf) {
                    let set = if target == "members" {
                        &mut members
                    } else {
                        &mut excludes
                    };
                    set.extend(items);
                }
                pending = None;
                buf.clear();
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_ws = line == "[workspace]";
            continue;
        }
        if !in_ws {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key == "members" || key == "exclude" {
                if val.contains(']') {
                    if let Some(items) = parse_toml_string_array(val) {
                        let set = if key == "members" {
                            &mut members
                        } else {
                            &mut excludes
                        };
                        set.extend(items);
                    }
                } else {
                    pending = Some(key);
                    buf = val.to_string();
                }
            }
        }
    }
    (members, excludes)
}

fn resolve_manifest_ref(repo_root: &Path, manifest_path: &Path, raw: &str) -> PathBuf {
    let is_legacy = manifest_path
        .parent()
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        == Some("formal");
    if is_legacy {
        clean_path(&repo_root.join(raw))
    } else {
        let base = manifest_path.parent().unwrap_or(repo_root);
        clean_path(&base.join(raw))
    }
}

pub fn check_all_manifests(repo_root: &Path) -> Result<ProofStats, Vec<String>> {
    let mut errors = Vec::new();
    let manifests = discover_manifests(repo_root);
    let legacy_path = repo_root.join("formal").join("proof-manifest.toml");
    if manifests.is_empty() {
        return Err(vec![format!(
            "no proof manifests found under {}",
            repo_root.display()
        )]);
    }

    let on_disk = discover_proof_files(repo_root);
    let on_disk_rel: BTreeSet<String> = on_disk
        .iter()
        .map(|p| normalize_rel(repo_root, p))
        .collect();

    let mut max_unbound: Option<i64> = None;
    let mut max_orphans: Option<i64> = None;
    let mut seen_proofs = BTreeSet::new();
    let mut target_clean_cache: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut const_cache: BTreeMap<PathBuf, BTreeMap<String, Vec<i128>>> = BTreeMap::new();

    let mut stats = ProofStats {
        proofs_on_disk: on_disk.len(),
        manifest_entries: 0,
        manifests_loaded: manifests.len(),
        unbound_proofs: 0,
        orphan_crates: 0,
        symbols_checked: 0,
        constants_checked: 0,
    };

    for mpath in &manifests {
        let mrel = normalize_rel(repo_root, mpath);
        let text = match fs::read_to_string(mpath) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("failed to read {mrel}: {e}"));
                continue;
            }
        };
        let parsed = match parse_manifest_toml(&text) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("{mrel}: {e}"));
                continue;
            }
        };
        if *mpath == legacy_path {
            max_unbound = parsed.max_unbound;
            max_orphans = parsed.max_orphans;
        }
        stats.manifest_entries += parsed.entries.len();

        for entry in parsed.entries {
            let Some(raw_proof) = entry.proof else {
                errors.push(format!("{mrel}: entry missing proof path"));
                continue;
            };
            let proof_path = resolve_manifest_ref(repo_root, mpath, &raw_proof);
            let proof_rel = normalize_rel(repo_root, &proof_path);
            if !seen_proofs.insert(proof_rel.clone()) {
                errors.push(format!("duplicate manifest entry for proof: {proof_rel}"));
                continue;
            }
            if !proof_path.is_file() {
                errors.push(format!(
                    "stale manifest entry (proof file missing): {proof_rel}"
                ));
                continue;
            }
            match entry.binding.as_deref() {
                Some(b) if VALID_BINDINGS.contains(&b) => {}
                other => errors.push(format!("{proof_rel}: invalid binding {other:?}")),
            }
            for cerr in entry.constant_errors {
                errors.push(format!("{proof_rel}: {cerr}"));
            }
            let mut target_paths = Vec::new();
            for t in &entry.targets {
                let tp = resolve_manifest_ref(repo_root, mpath, t);
                if !tp.is_file() {
                    errors.push(format!("{proof_rel}: target file missing: {t}"));
                } else {
                    target_paths.push(tp);
                }
            }
            if entry.targets.is_empty() {
                stats.unbound_proofs += 1;
                if entry.binding.as_deref() != Some("model-bound") {
                    errors.push(format!(
                        "{proof_rel}: unbound entry with empty targets must be model-bound"
                    ));
                }
                continue;
            }
            for sym in &entry.symbols {
                stats.symbols_checked += 1;
                let mut found = false;
                for tp in &target_paths {
                    let cleaned = target_clean_cache.entry(tp.clone()).or_insert_with(|| {
                        let raw = fs::read_to_string(tp).unwrap_or_default();
                        strip_rust_comments(&raw)
                    });
                    if has_rust_symbol(cleaned, sym) {
                        found = true;
                        break;
                    }
                }
                if !found {
                    errors.push(format!(
                        "{proof_rel}: symbol '{sym}' not defined in declared targets"
                    ));
                }
            }
            if !entry.constants.is_empty() {
                let pconsts = const_cache
                    .entry(proof_path.clone())
                    .or_insert_with(|| extract_consts(&proof_path))
                    .clone();
                for (cname, expected) in &entry.constants {
                    stats.constants_checked += 1;
                    match pconsts.get(cname) {
                        None => errors.push(format!(
                            "{proof_rel}: mirrored constant '{cname}' not found in proof file"
                        )),
                        Some(vals) if !vals.contains(expected) => errors.push(format!(
                            "{proof_rel}: constant '{cname}' drift in proof file: expected {expected}, found {vals:?}"
                        )),
                        Some(_) => {}
                    }
                    let mut target_ok = false;
                    for tp in &target_paths {
                        let tconsts = const_cache
                            .entry(tp.clone())
                            .or_insert_with(|| extract_consts(tp));
                        if tconsts.get(cname).is_some_and(|v| v.contains(expected)) {
                            target_ok = true;
                            break;
                        }
                    }
                    if !target_ok {
                        errors.push(format!(
                            "{proof_rel}: constant '{cname}' ({expected}) missing or drifted in targets"
                        ));
                    }
                }
            }
        }
    }

    for rel in on_disk_rel.difference(&seen_proofs) {
        errors.push(format!(
            "uncovered proof file (missing from manifest): {rel}"
        ));
    }

    if let Some(cap) = max_unbound {
        if (stats.unbound_proofs as i64) > cap {
            errors.push(format!(
                "unbound proof count {} exceeds ratchet.max_unbound_proofs ({cap})",
                stats.unbound_proofs
            ));
        }
    }
    let orphans = discover_orphan_crates(repo_root);
    stats.orphan_crates = orphans.len();
    if let Some(cap) = max_orphans {
        if (stats.orphan_crates as i64) > cap {
            errors.push(format!(
                "orphan crate count {} exceeds ratchet.max_orphan_crates ({cap}): {orphans:?}",
                stats.orphan_crates
            ));
        }
    }

    if errors.is_empty() {
        Ok(stats)
    } else {
        Err(errors)
    }
}

fn count_word_seq(text: &str, first: &str, second: &str) -> usize {
    let toks: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    toks.windows(2)
        .filter(|w| w[0] == first && w[1] == second)
        .count()
}

pub fn count_verus_escapes(cleaned: &str) -> usize {
    let bytes = cleaned.as_bytes();
    let mut escapes = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_char(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &cleaned[start..i];
            if word == "unsafe" || word == "external_body" || word == "external" {
                escapes += 1;
            } else if word == "assume" || word == "admit" {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'(') {
                    escapes += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    escapes
}

fn count_substr(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

pub fn scan_proof_ratchet(repo_root: &Path) -> RatchetReport {
    let mut rep = RatchetReport {
        verus_proof_fns: 0,
        kani_harnesses: 0,
        loom_tests: 0,
        verus_escapes: 0,
        kani_assumes: 0,
    };
    for p in discover_proof_files(repo_root) {
        if p.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let clean = strip_rust_comments(&raw);
        rep.verus_proof_fns += count_word_seq(&clean, "proof", "fn");
        rep.verus_escapes += count_verus_escapes(&clean);
    }
    let mut files = Vec::new();
    walk_files(&repo_root.join("rust"), &mut files);
    for p in files {
        if p.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let rel = normalize_rel(repo_root, &p);
        if rel.contains("/proofs/verus/") || rel.starts_with("rust/crates/xtask/") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let clean = strip_rust_comments(&raw);
        rep.kani_harnesses += count_substr(&clean, "#[kani::proof");
        rep.kani_assumes += count_substr(&clean, "kani::assume(");
        rep.loom_tests += count_substr(&clean, "loom::model(");
    }
    rep
}

pub fn check_proof_ratchet(repo_root: &Path) -> Result<RatchetReport, Vec<String>> {
    let path = repo_root.join("formal").join("proof-ratchet.json");
    let raw = fs::read_to_string(&path)
        .map_err(|e| vec![format!("failed to read {}: {e}", path.display())])?;
    let get_num = |key: &str| -> Result<usize, String> {
        let needle = format!("\"{key}\"");
        let after = raw
            .split_once(&needle)
            .ok_or_else(|| format!("missing key {key} in proof-ratchet.json"))?
            .1;
        let val = after
            .split_once(':')
            .ok_or_else(|| format!("malformed value for {key}"))?
            .1
            .trim_start();
        let digits: String = val.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits
            .parse::<usize>()
            .map_err(|_| format!("invalid integer for {key}: {val}"))
    };
    let max_verus = get_num("verus_proof_fns").map_err(|e| vec![e])?;
    let max_kani = get_num("kani_harnesses").map_err(|e| vec![e])?;
    let max_loom = get_num("loom_tests").map_err(|e| vec![e])?;
    let max_escapes = get_num("max_verus_escapes").map_err(|e| vec![e])?;
    let max_assumes = get_num("max_kani_assumes").map_err(|e| vec![e])?;

    let rep = scan_proof_ratchet(repo_root);
    let mut errs = Vec::new();
    if rep.verus_proof_fns < max_verus {
        errs.push(format!(
            "verus_proof_fns dropped: {} < {max_verus}",
            rep.verus_proof_fns
        ));
    }
    if rep.kani_harnesses < max_kani {
        errs.push(format!(
            "kani_harnesses dropped: {} < {max_kani}",
            rep.kani_harnesses
        ));
    }
    if rep.loom_tests < max_loom {
        errs.push(format!(
            "loom_tests dropped: {} < {max_loom}",
            rep.loom_tests
        ));
    }
    if rep.verus_escapes > max_escapes {
        errs.push(format!(
            "verus_escapes rose: {} > {max_escapes}",
            rep.verus_escapes
        ));
    }
    if rep.kani_assumes > max_assumes {
        errs.push(format!(
            "kani_assumes rose: {} > {max_assumes}",
            rep.kani_assumes
        ));
    }
    if errs.is_empty() {
        Ok(rep)
    } else {
        Err(errs)
    }
}

pub fn render_pre_commit_hook() -> &'static str {
    "#!/usr/bin/env bash\nset -euo pipefail\ncargo fmt --manifest-path rust/Cargo.toml --all -- --check\ncargo run --manifest-path rust/Cargo.toml -p xtask -- check\n"
}

pub fn install_pre_commit_hook(
    repo_root: &Path,
    dry_run: bool,
    force: bool,
) -> Result<PathBuf, String> {
    let hook_path = repo_root.join(".git").join("hooks").join("pre-commit");
    let body = render_pre_commit_hook();
    if dry_run {
        return Ok(hook_path);
    }
    if hook_path.exists() && !force {
        let existing = fs::read_to_string(&hook_path).unwrap_or_default();
        if existing != body {
            return Err(format!(
                "refusing to overwrite existing hook {} (pass --force)",
                hook_path.display()
            ));
        }
        return Ok(hook_path);
    }
    if let Some(parent) = hook_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create hooks dir: {e}"))?;
    }
    fs::write(&hook_path, body).map_err(|e| format!("write hook: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&hook_path, perms).map_err(|e| format!("chmod hook: {e}"))?;
    }
    Ok(hook_path)
}

pub fn run_command(mut cmd: Command, label: &str) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("failed to execute {label}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{label} exited with {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_repo(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "elymalloc-xtask-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("formal")).unwrap();
        fs::create_dir_all(dir.join("rust/crates")).unwrap();
        dir
    }

    #[test]
    fn strip_comments_and_parse_ints() {
        let src =
            "// const A: usize = 1;\n/* nested /* block */ */ pub const B: usize = 1 << 10;\n";
        let clean = strip_rust_comments(src);
        assert!(!clean.contains("A:"));
        assert!(clean.contains("B:"));
        assert_eq!(parse_simple_int("1usize << 10"), Some(1024));
        assert_eq!(parse_simple_int("0x20 + 8"), Some(40));
        assert_eq!(parse_simple_int("bad"), None);
    }

    #[test]
    fn symbol_matching_ignores_comments_and_substrings() {
        let clean = strip_rust_comments("// fn Ghost()\npub fn real_fn() {}\npub struct MyType;\n");
        assert!(!has_rust_symbol(&clean, "Ghost"));
        assert!(has_rust_symbol(&clean, "real_fn"));
        assert!(has_rust_symbol(&clean, "MyType"));
        assert!(!has_rust_symbol(&clean, "My"));
    }

    #[test]
    fn dual_mode_manifest_discovers_legacy_and_colocated() {
        let root = make_temp_repo("dual");
        fs::write(
            root.join("rust/Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("formal/verus")).unwrap();
        fs::create_dir_all(root.join("rust/crates/a/src")).unwrap();
        fs::create_dir_all(root.join("rust/crates/b/src")).unwrap();
        fs::create_dir_all(root.join("rust/crates/b/proofs/verus")).unwrap();

        fs::write(
            root.join("rust/crates/a/src/lib.rs"),
            "pub const LEGACY_K: usize = 8;\npub fn legacy_fn() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("formal/verus/leg.rs"),
            "const LEGACY_K: usize = 8;\nproof fn p() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("formal/proof-manifest.toml"),
            "[ratchet]\nmax_unbound_proofs = 0\nmax_orphan_crates = 0\n\n[[entry]]\nproof = \"formal/verus/leg.rs\"\ntargets = [\"rust/crates/a/src/lib.rs\"]\nsymbols = [\"legacy_fn\"]\nconstants = { LEGACY_K = 8 }\nbinding = \"model-bound\"\n",
        )
        .unwrap();

        fs::write(
            root.join("rust/crates/b/src/lib.rs"),
            "pub const LOCAL_K: usize = 64;\npub struct LocalType;\n",
        )
        .unwrap();
        fs::write(
            root.join("rust/crates/b/proofs/verus/loc.rs"),
            "const LOCAL_K: usize = 64;\nproof fn q() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("rust/crates/b/proofs/manifest.toml"),
            "[[entry]]\nproof = \"verus/loc.rs\"\ntargets = [\"../src/lib.rs\"]\nsymbols = [\"LocalType\"]\nconstants = { LOCAL_K = 64 }\nbinding = \"model-bound\"\n",
        )
        .unwrap();

        let stats = check_all_manifests(&root).expect("dual-mode manifest check should pass");
        assert_eq!(stats.proofs_on_disk, 2);
        assert_eq!(stats.manifests_loaded, 2);
        assert_eq!(stats.manifest_entries, 2);
        assert_eq!(stats.symbols_checked, 2);
        assert_eq!(stats.constants_checked, 2);
        assert_eq!(stats.unbound_proofs, 0);
        assert_eq!(stats.orphan_crates, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_drift_and_orphans() {
        let root = make_temp_repo("drift");
        fs::write(
            root.join("rust/Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\"]\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("rust/crates/a/src")).unwrap();
        fs::create_dir_all(root.join("rust/crates/a/proofs/verus")).unwrap();
        fs::create_dir_all(root.join("rust/crates/orphan")).unwrap();
        fs::write(root.join("rust/crates/orphan/Cargo.toml"), "[package]\n").unwrap();
        fs::write(
            root.join("rust/crates/a/src/lib.rs"),
            "pub const K: usize = 9;\n",
        )
        .unwrap();
        fs::write(
            root.join("rust/crates/a/proofs/verus/p.rs"),
            "const K: usize = 8;\n",
        )
        .unwrap();
        fs::write(
            root.join("rust/crates/a/proofs/manifest.toml"),
            "[[entry]]\nproof = \"verus/p.rs\"\ntargets = [\"../src/lib.rs\"]\nsymbols = [\"Missing\"]\nconstants = { K = 8 }\nbinding = \"model-bound\"\n",
        )
        .unwrap();
        fs::write(
            root.join("formal/proof-manifest.toml"),
            "[ratchet]\nmax_unbound_proofs = 0\nmax_orphan_crates = 0\n",
        )
        .unwrap();

        let errs = check_all_manifests(&root).expect_err("expected drift and orphan errors");
        assert!(errs.iter().any(|e| e.contains("Missing")));
        assert!(errs.iter().any(|e| e.contains("constant 'K'")));
        assert!(errs.iter().any(|e| e.contains("orphan crate")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hooks_install_dry_run_and_refuse_overwrite() {
        let root = make_temp_repo("hooks");
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        let hook = install_pre_commit_hook(&root, true, false).unwrap();
        assert!(!hook.exists());

        install_pre_commit_hook(&root, false, false).unwrap();
        assert!(hook.exists());
        // Idempotent re-install succeeds.
        install_pre_commit_hook(&root, false, false).unwrap();

        fs::write(&hook, "#!/bin/sh\necho custom\n").unwrap();
        assert!(install_pre_commit_hook(&root, false, false).is_err());
        install_pre_commit_hook(&root, false, true).unwrap();
        assert_eq!(fs::read_to_string(&hook).unwrap(), render_pre_commit_hook());

        let _ = fs::remove_dir_all(&root);
    }
}
