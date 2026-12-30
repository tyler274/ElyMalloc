#!/usr/bin/env bash
# Monotonic formal-proof ratchet for ElyMalloc (formal/proof-ratchet.json).
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
MANIFEST="${REPO_ROOT}/formal/proof-ratchet.json"

python3 - "${REPO_ROOT}" "${MANIFEST}" <<'PY'
import json
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
manifest = json.loads(pathlib.Path(sys.argv[2]).read_text(encoding="utf-8"))

def strip_comments(text: str) -> str:
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"//[^\n]*", "", text)
    return text

verus_proof_fns = 0
verus_escapes = 0
verus_files = set()
verus_dir = root / "formal" / "verus"
if verus_dir.is_dir():
    verus_files.update(verus_dir.glob("*.rs"))
for crates_dir in (root / "rust" / "crates", root / "crates"):
    if crates_dir.is_dir():
        for path in crates_dir.rglob("proofs/verus/*.rs"):
            if "target" not in path.parts:
                verus_files.add(path)
for path in sorted(verus_files):
    clean = strip_comments(path.read_text(encoding="utf-8"))
    verus_proof_fns += len(re.findall(r"\bproof\s+fn\b", clean))
    verus_escapes += len(
        re.findall(
            r"\b(?:assume|admit)\s*\(|#\[\s*verifier::(?:external_body|external)\s*\]|\bunsafe\b",
            clean,
        )
    )

kani_harnesses = 0
kani_assumes = 0
loom_tests = 0
rust_dir = root / "rust"
if rust_dir.is_dir():
    for path in sorted(rust_dir.rglob("*.rs")):
        if "target" in path.parts or path in verus_files:
            continue
        if path.is_relative_to(rust_dir / "crates" / "xtask"):
            continue
        clean = strip_comments(path.read_text(encoding="utf-8"))
        kani_harnesses += len(re.findall(r"#\[\s*kani::proof", clean))
        kani_assumes += len(re.findall(r"\bkani::assume\s*\(", clean))
        loom_tests += len(re.findall(r"\bloom::model\s*\(", clean))

print("=== ElyMalloc Proof Ratchet ===")
print(f"  verus_proof_fns: {verus_proof_fns} (recorded {manifest['verus_proof_fns']})")
print(f"  kani_harnesses:  {kani_harnesses} (recorded {manifest['kani_harnesses']})")
print(f"  loom_tests:      {loom_tests} (recorded {manifest['loom_tests']})")
print(f"  verus_escapes:   {verus_escapes} (max {manifest['max_verus_escapes']})")
print(f"  kani_assumes:    {kani_assumes} (max {manifest['max_kani_assumes']})")

failures = []
if verus_proof_fns < manifest["verus_proof_fns"]:
    failures.append(f"verus_proof_fns dropped: {verus_proof_fns} < {manifest['verus_proof_fns']}")
if kani_harnesses < manifest["kani_harnesses"]:
    failures.append(f"kani_harnesses dropped: {kani_harnesses} < {manifest['kani_harnesses']}")
if loom_tests < manifest["loom_tests"]:
    failures.append(f"loom_tests dropped: {loom_tests} < {manifest['loom_tests']}")
if verus_escapes > manifest["max_verus_escapes"]:
    failures.append(f"verus_escapes rose: {verus_escapes} > {manifest['max_verus_escapes']}")
if kani_assumes > manifest["max_kani_assumes"]:
    failures.append(f"kani_assumes rose: {kani_assumes} > {manifest['max_kani_assumes']}")

if failures:
    for msg in failures:
        print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)

print("Proof ratchet PASSED.")
PY
