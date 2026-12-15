#!/usr/bin/env bash
# Build elymalloc-uefi-smoke (.efi) and boot it headless in QEMU + OVMF.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUST_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

echo "=== Building elymalloc-uefi-smoke (x86_64-unknown-uefi) ==="
cargo build --release \
    --manifest-path "$RUST_DIR/crates/elymalloc-uefi-smoke/Cargo.toml" \
    --target x86_64-unknown-uefi

echo "=== Checking elymalloc-uefi-smoke (aarch64-unknown-uefi) ==="
cargo check --release \
    --manifest-path "$RUST_DIR/crates/elymalloc-uefi-smoke/Cargo.toml" \
    --target aarch64-unknown-uefi

EFI_BIN="$RUST_DIR/crates/elymalloc-uefi-smoke/target/x86_64-unknown-uefi/release/elymalloc-uefi-smoke.efi"
if [[ ! -f "$EFI_BIN" ]]; then
    echo "error: expected EFI binary at $EFI_BIN" >&2
    exit 1
fi

QEMU="${QEMU:-$(command -v qemu-system-x86_64 || ls -1 /nix/store/*qemu*/bin/qemu-system-x86_64 2>/dev/null | head -n 1 || true)}"
OVMF_CODE="${OVMF_CODE:-$(ls -1 /nix/store/*OVMF*-fd/FV/OVMF_CODE.fd /usr/share/OVMF/OVMF_CODE_4M.fd /usr/share/OVMF/OVMF_CODE.fd /usr/share/edk2/ovmf/OVMF_CODE.fd 2>/dev/null | head -n 1 || true)}"
OVMF_VARS="${OVMF_VARS:-$(ls -1 /nix/store/*OVMF*-fd/FV/OVMF_VARS.fd /usr/share/OVMF/OVMF_VARS_4M.fd /usr/share/OVMF/OVMF_VARS.fd /usr/share/edk2/ovmf/OVMF_VARS.fd 2>/dev/null | head -n 1 || true)}"

if [[ -z "$QEMU" || -z "$OVMF_CODE" || -z "$OVMF_VARS" ]]; then
    if [[ "${UEFI_SMOKE_REQUIRE_QEMU:-0}" == "1" ]]; then
        echo "error: qemu-system-x86_64 or OVMF firmware not found on host" >&2
        exit 1
    fi
    echo "SKIP: qemu-system-x86_64 or OVMF firmware not found on host" >&2
    exit 0
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$WORK/esp/EFI/BOOT"
cp "$EFI_BIN" "$WORK/esp/EFI/BOOT/BOOTX64.EFI"
cp "$OVMF_VARS" "$WORK/OVMF_VARS.fd"
chmod u+w "$WORK/OVMF_VARS.fd"

# Default to TCG (`-cpu max`) for deterministic OVMF `q35,smm=on` boots on all
# hosts (AMD SVM + KVM intermittently hangs in OVMF SMM init). Set
# `QEMU_ACCEL=kvm` to opt in to KVM acceleration.
QEMU_ACCEL="${QEMU_ACCEL:-tcg}"
if [[ "$QEMU_ACCEL" == "kvm" ]]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
else
    ACCEL_ARGS=(-accel tcg -cpu max)
fi

echo "=== Booting headless QEMU + OVMF (accel=$QEMU_ACCEL) ==="
LOG="$WORK/serial.log"
STDERR_LOG="$WORK/qemu.stderr.log"
set +e
timeout 20 "$QEMU" \
    -M q35,smm=on \
    "${ACCEL_ARGS[@]}" \
    -m 256M \
    -display none \
    -vga none \
    -serial "file:$LOG" \
    -no-reboot \
    -global driver=cfi.pflash01,property=secure,value=on \
    -drive "if=pflash,format=raw,readonly=on,file=$OVMF_CODE" \
    -drive "if=pflash,format=raw,file=$WORK/OVMF_VARS.fd" \
    -drive "format=raw,file=fat:rw:$WORK/esp" \
    -net none \
    2>"$STDERR_LOG"
RC=$?
set -e

cat "$LOG"
if grep -q "ELYMALLOC_UEFI_SMOKE_PASS" "$LOG"; then
    echo "=== UEFI OVMF SMOKE PASSED (qemu rc=$RC) ==="
    exit 0
else
    if [[ -s "$STDERR_LOG" ]]; then
        echo "=== QEMU stderr ===" >&2
        cat "$STDERR_LOG" >&2
    fi
    echo "=== UEFI OVMF SMOKE FAILED (qemu rc=$RC) ===" >&2
    exit 1
fi
