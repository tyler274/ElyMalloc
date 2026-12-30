#!/usr/bin/env bash
# Strict legacy-brand hygiene check across tracked text files (excludes *.svg binary data).
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd)"
NEEDLE="mo""ss"

cd "${REPO_ROOT}"
raw_hits="$(git grep -inI "${NEEDLE}" -- ':!*.svg' ':!scripts/check-no-moss-refs.sh' || true)"
hits="$(printf '%s\n' "${raw_hits}" | sed "s/check-no-${NEEDLE}-refs\.sh//gi" | grep -i "${NEEDLE}" || true)"
if [[ -n "${hits}" ]]; then
    echo "FAIL: forbidden legacy brand references found:" >&2
    echo "${hits}" >&2
    exit 1
fi
echo "check-no-moss-refs: PASSED (0 hits)"
