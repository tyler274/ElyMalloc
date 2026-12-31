# Firecracker microVM loop: boot nixpkgs `linux` with a busybox initramfs, mount
# a squashfs of the Nix closure at /nix/store, run one or more suites named on
# the kernel command line (`elyrun=c-abi,musl-smoke`), print a sentinel with the
# exit code on the serial console, and reboot (Firecracker exits on reboot).
#
# The stock kernel ships VIRTIO_MMIO / VIRTIO_BLK / SQUASHFS as modules and has
# no MODULE_DECOMPRESS, so the initramfs carries decompressed `.ko` files from
# `kernel.modules` and `insmod`s them (passing `virtio_mmio.device=` from
# /proc/cmdline, which busybox insmod does not read itself).
#
# Suites (guest side, see `suite` below):
#   c-abi       `elymalloc-harness c-abi` against glibc libmimalloc.so and
#               libmimalloc-secure.so.3 (compiles + runs every C ABI test).
#   musl-smoke  musl-built smoke/stress/chaos/aliases under LD_PRELOAD of both
#               musl SONAMEs; stdout/stderr/exit must match the libc run.
#   browsers    `elymalloc-harness browsers` (only with `withBrowsers = true`).
{
  lib,
  pkgs,
  # Rewrite cdylibs: glibc and musl builds of rust/package.nix.
  elymalloc,
  elymallocMusl,
  rustPlatform,
  firecracker,
  linuxPackages,
  pkgsStatic,
  pkgsMusl,
  writeShellScriptBin,
  writeScript,
  writeText,
  runCommand,
  buildEnv,
  cpio,
  gzip,
  xz,
  jq,
  coreutils,
  gnugrep,
  gnused,
  bash,
  gcc,
  binutils,
  diffutils,
  findutils,
  withBrowsers ? false,
  firefox ? null,
  chromium ? null,
  electron ? null,
  # Default guest command and VM shape for the runner.
  defaultSuites ? "c-abi,musl-smoke",
  vcpus ? 4,
  memMib ? 2048,
}:

let
  kernel = linuxPackages.kernel;
  kver = kernel.modDirVersion;
  vmlinux = "${kernel.dev}/vmlinux";
  busybox = pkgsStatic.busybox;
  sentinel = "ELYMALLOC_FC_EXIT=";

  # Load order matters: deps first (see modules.dep).
  modules = [
    "drivers/virtio/virtio_ring"
    "drivers/virtio/virtio"
    "drivers/virtio/virtio_mmio"
    "drivers/block/virtio_blk"
    "fs/squashfs/squashfs"
  ];

  harness = rustPlatform.buildRustPackage {
    pname = "elymalloc-harness";
    version = "3.7.2";
    src = lib.fileset.toSource {
      root = ./.;
      fileset = lib.fileset.unions [
        ./Cargo.toml
        ./Cargo.lock
        ./crates
        ./.cargo
        ./rust-toolchain.toml
      ];
    };
    cargoLock.lockFile = ./Cargo.lock;
    auditable = false;
    cargoBuildFlags = [
      "-p"
      "elymalloc-harness"
    ];
    doCheck = false;
  };

  musl = pkgsMusl.stdenv.cc;
  include = ../include;
  cTests = ./tests;
  upstreamTests = ../test;

  tools = buildEnv {
    name = "elymalloc-fc-tools";
    paths = [
      coreutils
      gnugrep
      gnused
      diffutils
      findutils
      bash
      gcc
      binutils
      harness
    ]
    ++ lib.optionals withBrowsers [
      firefox
      chromium
      electron
    ];
    ignoreCollisions = true;
  };

  suite = writeShellScriptBin "elymalloc-fc-suite" ''
    set -u
    export PATH=${tools}/bin
    export HOME=/tmp/home TMPDIR=/tmp
    mkdir -p "$HOME"
    G=${elymalloc}/lib
    M=${elymallocMusl}/lib
    MCC=${musl}/bin/cc

    c_abi() {
      local rc=0 so n=0
      for so in "$G/libmimalloc.so" "$G/libmimalloc-secure.so.3"; do
        n=$((n + 1))
        echo "==> c-abi $so"
        SO="$so" INCLUDE=${include} C_TESTS=${cTests} UPSTREAM_TESTS=${upstreamTests} \
          OUT="/tmp/c-abi-$n" CC=cc CXX=c++ MIMALLOC_RUST_ROOT=/tmp \
          elymalloc-harness c-abi || rc=1
      done
      return $rc
    }

    # Compare one binary: libc run vs LD_PRELOAD run must match stdout/stderr/rc.
    cmp_run() {
      local so="$1" name="$2"; shift 2
      local d=/tmp/musl-cmp
      mkdir -p "$d"
      "$@" >"$d/$name.libc.out" 2>"$d/$name.libc.err"; local a=$?
      LD_PRELOAD="$so" MI_INTERPOSE_SO="$so" "$@" >"$d/$name.pre.out" 2>"$d/$name.pre.err"; local b=$?
      if [ "$a" != "$b" ] || ! cmp -s "$d/$name.libc.out" "$d/$name.pre.out" \
         || ! cmp -s "$d/$name.libc.err" "$d/$name.pre.err"; then
        echo "FAIL musl $name ($so): libc rc=$a preload rc=$b"
        diff "$d/$name.libc.out" "$d/$name.pre.out" | head -20
        diff "$d/$name.libc.err" "$d/$name.pre.err" | head -20
        return 1
      fi
      echo "ok musl $name ($(basename "$so")) rc=$a"
    }

    musl_smoke() {
      local rc=0 b=/tmp/musl-bin so
      mkdir -p "$b"
      $MCC -O2 -pthread ${cTests}/smoke.c -o "$b/smoke" || return 1
      $MCC -O2 -pthread -DUSE_STD_MALLOC -DNDEBUG -I${include} \
        ${upstreamTests}/test-stress.c -o "$b/stress" || return 1
      $MCC -O2 -pthread -DNDEBUG -DCHAOS_LIBC -I${cTests} ${cTests}/chaos.c -ldl \
        -o "$b/chaos" || return 1
      $MCC -O2 -pthread -DNDEBUG -I${cTests} ${cTests}/aliases.c -ldl \
        -o "$b/aliases" || return 1
      for so in "$M/libmimalloc.so" "$M/libmimalloc-secure.so.3"; do
        if readelf -d "$so" | grep -q 'Shared library: \[libc.so.6\]'; then
          echo "FAIL musl cdylib $so DT_NEEDs glibc"; rc=1
        fi
        cmp_run "$so" smoke "$b/smoke" || rc=1
        cmp_run "$so" stress "$b/stress" 4 10 3 || rc=1
        cmp_run "$so" chaos "$b/chaos" || rc=1
        # aliases.c probes mi_* / libc aliases; only meaningful preloaded.
        if LD_PRELOAD="$so" MI_INTERPOSE_SO="$so" "$b/aliases"; then
          echo "ok musl aliases ($(basename "$so"))"
        else
          echo "FAIL musl aliases ($so)"; rc=1
        fi
      done
      return $rc
    }

    browsers() {
      ${
        if withBrowsers then
          ''
            BROWSER_REWRITE_SO="$G/libmimalloc.so" FIREFOX=${firefox}/bin/firefox \
              CHROMIUM=${chromium}/bin/chromium ELECTRON=${electron}/bin/electron \
              MIMALLOC_RUST_ROOT=/tmp elymalloc-harness browsers
          ''
        else
          ''
            echo "browsers: guest built without withBrowsers (NIX_BROWSERS=1)"; return 1
          ''
      }
    }

    rc=0
    IFS=, read -r -a suites <<<"''${1:-${defaultSuites}}"
    for s in "''${suites[@]}"; do
      echo "=== suite $s"
      case "$s" in
        c-abi) c_abi || rc=1 ;;
        musl-smoke) musl_smoke || rc=1 ;;
        browsers) browsers || rc=1 ;;
        *) echo "unknown suite $s"; rc=2 ;;
      esac
      echo "=== suite $s done (rc so far $rc)"
    done
    exit $rc
  '';

  rootfs = pkgs.callPackage "${pkgs.path}/nixos/lib/make-squashfs.nix" {
    fileName = "elymalloc-fc-rootfs";
    storeContents = [ suite ];
    comp = "zstd -Xcompression-level 3";
  };

  init = writeScript "init" ''
    #!/bin/busybox sh
    /bin/busybox --install -s /bin
    export PATH=/bin
    mkdir -p /proc /sys /dev /tmp /nix/store
    mount -t proc proc /proc
    mount -t sysfs sysfs /sys
    mount -t devtmpfs devtmpfs /dev
    mount -t tmpfs -o size=75% tmpfs /tmp
    ln -sf /proc/self/fd /dev/fd 2>/dev/null
    finish() {
      echo "${sentinel}$1"
      sync
      reboot -f
      sleep 5
      poweroff -f
    }
    devs=""
    for t in $(cat /proc/cmdline); do
      case "$t" in
        virtio_mmio.device=*) devs="$devs device=''${t#virtio_mmio.device=}" ;;
        elyrun=*) run="''${t#elyrun=}" ;;
      esac
    done
    for m in ${lib.concatMapStringsSep " " baseNameOf modules}; do
      case "$m" in
        virtio_mmio) insmod /lib/modules/$m.ko $devs || finish 120 ;;
        *) insmod /lib/modules/$m.ko || finish 120 ;;
      esac
    done
    i=0
    while [ ! -b /dev/vda ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
    mount -t squashfs -o ro /dev/vda /nix/store || finish 121
    ${suite}/bin/elymalloc-fc-suite "''${run:-${defaultSuites}}"
    finish $?
  '';

  initrd =
    runCommand "elymalloc-fc-initrd"
      {
        nativeBuildInputs = [
          cpio
          gzip
          xz
        ];
      }
      ''
        mkdir -p root/bin root/lib/modules
        cp ${busybox}/bin/busybox root/bin/busybox
        cp ${init} root/init
        chmod 755 root/init
        ${lib.concatMapStringsSep "\n" (m: ''
          xz -dc ${kernel.modules}/lib/modules/${kver}/kernel/${m}.ko.xz > root/lib/modules/${baseNameOf m}.ko
        '') modules}
        (cd root && find . | sort | cpio -o -H newc --quiet -R 0:0) | gzip -9 > $out
      '';

  guest = runCommand "elymalloc-firecracker-guest" { } ''
    mkdir -p $out
    ln -s ${vmlinux} $out/vmlinux
    ln -s ${initrd} $out/initrd
    ln -s ${rootfs} $out/rootfs.squashfs
    echo ${lib.escapeShellArg defaultSuites} > $out/default-suites
    echo ${lib.escapeShellArg sentinel} > $out/sentinel
  '';

  # Host runner. Usage: elymalloc-firecracker [suites]  (comma-separated)
  # Env: FC_GUEST (guest dir), FC_VCPUS, FC_MEM_MIB, FC_TIMEOUT, FC_LOG.
  runner = writeShellScriptBin "elymalloc-firecracker" ''
    set -euo pipefail
    export PATH=${
      lib.makeBinPath [
        coreutils
        gnugrep
        gnused
        jq
        firecracker
      ]
    }:$PATH
    guest="''${FC_GUEST:-${guest}}"
    suites="''${1:-$(cat "$guest/default-suites")}"
    if [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
      echo "elymalloc-firecracker: /dev/kvm is not read/writable" >&2
      exit 125
    fi
    work="$(mktemp -d "''${TMPDIR:-/tmp}/elymalloc-fc.XXXXXX")"
    trap 'rm -rf "$work"' EXIT
    log="''${FC_LOG:-$work/serial.log}"
    jq -n \
      --arg kernel "$(readlink -f "$guest/vmlinux")" \
      --arg initrd "$(readlink -f "$guest/initrd")" \
      --arg rootfs "$(readlink -f "$guest/rootfs.squashfs")" \
      --arg args "console=ttyS0 reboot=k panic=1 pci=off i8042.noaux i8042.nomux i8042.dumbkbd elyrun=$suites" \
      --argjson vcpus "''${FC_VCPUS:-${toString vcpus}}" \
      --argjson mem "''${FC_MEM_MIB:-${toString memMib}}" \
      '{
        "boot-source": {kernel_image_path: $kernel, initrd_path: $initrd, boot_args: $args},
        drives: [{drive_id: "store", path_on_host: $rootfs, is_root_device: false, is_read_only: true}],
        "machine-config": {vcpu_count: $vcpus, mem_size_mib: $mem, smt: false}
      }' > "$work/config.json"
    echo "==> firecracker suites=$suites (log $log)"
    set +e
    timeout "''${FC_TIMEOUT:-1800}" firecracker --no-api --config-file "$work/config.json" \
      --level Warning 2>&1 | tee "$log"
    fc=''${PIPESTATUS[0]}
    set -e
    rc="$(tr -d '\r' < "$log" | sed -n 's/^.*${sentinel}\([0-9][0-9]*\).*$/\1/p' | tail -n 1)"
    if [ -z "$rc" ]; then
      echo "elymalloc-firecracker: no ${sentinel} sentinel (firecracker rc=$fc)" >&2
      exit 124
    fi
    echo "==> guest exit $rc (firecracker rc=$fc)"
    exit "$rc"
  '';
in
{
  inherit
    guest
    runner
    harness
    initrd
    rootfs
    suite
    ;
  # Sandboxed check: needs the `kvm` system feature (same as nixos-malloc).
  check = runCommand "elymalloc-firecracker-check" { requiredSystemFeatures = [ "kvm" ]; } ''
    FC_LOG=$PWD/serial.log ${runner}/bin/elymalloc-firecracker ${lib.escapeShellArg defaultSuites}
    mkdir -p $out
    cp serial.log $out/
  '';
}
