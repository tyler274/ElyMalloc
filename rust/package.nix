# Nixpkgs package: `pkgs.elymalloc` (`pkgs/by-name/el/elymalloc`).
# This overlay uses the workspace tree as `src`. Installed libs keep the
# C mimalloc ABI (`libmimalloc.so.3`, `mi_*`) so `find_package(mimalloc)`
# and `DT_NEEDED libmimalloc.so.3` still work.
{
  lib,
  rustPlatform,
  stdenv,
  binutils,
  llvmPackages,
  # NixOS `mimalloc.override { secureBuild = true; }` (C package). Mitigations
  # are always on here; the flag is accepted so overlays that used C mimalloc's
  # flag keep evaluating when pointed at this package.
  secureBuild ? true,
  # When set (musl check/package), compile with this rustc target and musl cc
  # rather than rebuilding rustc against musl.
  cargoTarget ? null,
  targetCc ? stdenv.cc,
  # Instrumented build + train + profile-use. Off for musl/cross (no execute).
  enablePgo ? true,
}:

let
  isMusl = cargoTarget != null || stdenv.hostPlatform.isMusl;
  version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
  target = if cargoTarget != null then cargoTarget else stdenv.hostPlatform.rust.rustcTarget;
  targetFlag = lib.optionalString (cargoTarget != null) "--target ${cargoTarget}";
  cargoEnvTarget = lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] target);
  ccBin = "${targetCc}/bin/${targetCc.targetPrefix}cc";
  cxxBin = "${targetCc}/bin/${targetCc.targetPrefix}c++";
  nativePgo = enablePgo && !isMusl && stdenv.buildPlatform.canExecute stdenv.hostPlatform;
  baseRustflags = lib.optionalString isMusl "-C target-feature=-crt-static";
  pgoUseFlag = "-Cprofile-use=$NIX_BUILD_TOP/elymalloc.profdata";
in
# Nixpkgs package name: `pkgs.elymalloc` (by-name/el/elymalloc).
# Installed libs keep the C mimalloc ABI (`libmimalloc.so.3`, `mi_*`).
rustPlatform.buildRustPackage {
  pname = "elymalloc";
  inherit version;

  # Cargo workspace only. `src = ./.` would include gitignored `target/` when
  # a consumer uses `path:` (that input type copies the working tree, ~4GiB).
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./crates
      ./.cargo
      ./rust-toolchain.toml
      # firecracker::tests::sentinel_matches_nix_guest reads the guest config.
      ./firecracker.nix
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  # cargo-auditable would pull a second rustc (and LLVM) on musl.
  auditable = false;

  nativeBuildInputs = lib.optionals nativePgo [ llvmPackages.llvm ];

  # rustPlatform's cargoBuildHook is baked to the host gnu target; drive
  # musl ourselves so we do not rebuild rustc.
  preBuild = lib.optionalString (cargoTarget != null) ''
    export CARGO_BUILD_TARGET=${cargoTarget}
  '';
  buildPhase = ''
    runHook preBuild
    export CARGO_INCREMENTAL=0
    ${lib.optionalString nativePgo ''
      # Probe the toolchain's profiler runtime before instrumenting anything.
      # nixpkgs rustc 1.99 links a profiler_builtins built for a newer LLVM than
      # its codegen (raw profile v11 vs v10): every -Cprofile-generate binary,
      # including cargo build scripts, segfaults in
      # __llvm_profile_instrument_target. Fall back to a plain build rather than
      # failing the whole system.
      pgo_ok=1
      probe="$NIX_BUILD_TOP/pgo-probe"
      mkdir -p "$probe/raw"
      echo 'fn main() { println!("{}", std::hint::black_box(1u32) + 1); }' > "$probe/main.rs"
      if ! rustc -O -Cprofile-generate="$probe/raw" "$probe/main.rs" -o "$probe/probe" \
        || ! LLVM_PROFILE_FILE="$probe/raw/probe.profraw" "$probe/probe" >/dev/null \
        || [ ! -s "$probe/raw/probe.profraw" ] \
        || ! llvm-profdata merge -sparse -o "$probe/probe.profdata" "$probe/raw/probe.profraw"; then
        echo "elymalloc: rustc profiler runtime is broken; building without PGO" >&2
        pgo_ok=0
      fi
      if [ "$pgo_ok" = 1 ]; then
      echo "elymalloc: PGO generate"
      mkdir -p "$NIX_BUILD_TOP/pgo-raw"
      export RUSTFLAGS="${baseRustflags}${
        lib.optionalString (baseRustflags != "") " "
      }-Cprofile-generate=$NIX_BUILD_TOP/pgo-raw"
      cargo build --offline --release ${targetFlag} --target-dir "$NIX_BUILD_TOP/pgo-gen" -p elymalloc-c
      cargo build --offline --release ${targetFlag} --target-dir "$NIX_BUILD_TOP/pgo-gen-secure" -p elymalloc-c --features secure
      cargo build --offline --release ${targetFlag} --target-dir "$NIX_BUILD_TOP/pgo-gen" -p elymalloc-bench
      cargo build --offline --release ${targetFlag} --target-dir "$NIX_BUILD_TOP/pgo-gen" -p elymalloc-alloc-stress

      pgo_so="$NIX_BUILD_TOP/pgo-gen/${target}/release/libmimalloc.so"
      pgo_secure="$NIX_BUILD_TOP/pgo-gen-secure/${target}/release/libmimalloc.so"
      pgo_bench="$NIX_BUILD_TOP/pgo-gen/${target}/release/elymalloc-bench"
      pgo_stress="$NIX_BUILD_TOP/pgo-gen/${target}/release/elymalloc-alloc-stress"
      if [ ! -f "$pgo_so" ]; then
        pgo_so="$NIX_BUILD_TOP/pgo-gen/release/libmimalloc.so"
        pgo_secure="$NIX_BUILD_TOP/pgo-gen-secure/release/libmimalloc.so"
        pgo_bench="$NIX_BUILD_TOP/pgo-gen/release/elymalloc-bench"
        pgo_stress="$NIX_BUILD_TOP/pgo-gen/release/elymalloc-alloc-stress"
      fi
      export LLVM_PROFILE_FILE="$NIX_BUILD_TOP/pgo-raw/elymalloc-%p-%m.profraw"
      echo "elymalloc: PGO train"
      unset RUSTFLAGS
      cargo run --offline --release ${targetFlag} -p elymalloc-harness -- pgo-train \
        --so "$pgo_so" \
        --secure-so "$pgo_secure" \
        --bench "$pgo_bench" \
        --stress "$pgo_stress" \
        --cc ${lib.escapeShellArg ccBin} \
        --include ${../include} \
        --c-tests ${./tests} \
        --tmp "$NIX_BUILD_TOP/pgo-train"
      unset LLVM_PROFILE_FILE
      shopt -s nullglob
      pgo_raws=("$NIX_BUILD_TOP"/pgo-raw/*.profraw)
      if [ ''${#pgo_raws[@]} -eq 0 ]; then
        echo "elymalloc: PGO produced no .profraw" >&2
        exit 1
      fi
      echo "elymalloc: PGO merge ''${#pgo_raws[@]} profiles"
      llvm-profdata merge -sparse -o "$NIX_BUILD_TOP/elymalloc.profdata" "''${pgo_raws[@]}"
      export RUSTFLAGS="${baseRustflags}${lib.optionalString (baseRustflags != "") " "}${pgoUseFlag}"
      echo "elymalloc: PGO use"
      fi
    ''}
    cargo build --offline --release ${targetFlag} -p elymalloc-c
    cargo build --offline --release ${targetFlag} -p elymalloc-c --features secure --target-dir target/mimalloc-secure
    cargo build --offline --release ${targetFlag} -p elymalloc-c --features preload-only --target-dir target/mimalloc-preload
    cargo build --offline --release ${targetFlag} -p elymalloc-bench
    runHook postBuild
  '';

  # Musl defaults to fully static binaries, which drop `cdylib`. NixOS
  # `memoryAllocator` and LD_PRELOAD need the shared object, so keep it.
  env = {
    RUSTFLAGS = baseRustflags;
  }
  // lib.optionalAttrs isMusl {
    "CARGO_TARGET_${cargoEnvTarget}_LINKER" = ccBin;
    CARGO_BUILD_TARGET = target;
  };

  nativeCheckInputs = [
    targetCc
    binutils
  ];

  doCheck = true;
  preCheck = lib.optionalString nativePgo ''
    if [ -f "$NIX_BUILD_TOP/elymalloc.profdata" ]; then
      export RUSTFLAGS="${baseRustflags}${lib.optionalString (baseRustflags != "") " "}${pgoUseFlag}"
    fi
  '';
  checkPhase = ''
    runHook preCheck
    # option_names_match_c_enum reads mimalloc.h; src is only rust/.
    export INCLUDE=${../include}
    # Core tests share the process heap; parallel rustc threads flake
    # (chaos_cross_thread_free cookies, heap_visit live counts).
    cargo test --offline -p elymalloc --release ${targetFlag} -- --test-threads=1
    cargo test --offline -p elymalloc-wasm-smoke --release ${targetFlag}
    cargo test --offline -p elymalloc-leptos-smoke --release ${targetFlag}
    cargo test --offline -p elymalloc-harness --release ${targetFlag}
    cargo test --offline -p elymalloc-alloc-stress --release ${targetFlag}
    ${lib.optionalString (cargoTarget == null) ''
      cargo check --offline -p elymalloc --target wasm32-unknown-unknown
      cargo check --offline -p elymalloc-wasm-smoke --target wasm32-unknown-unknown
      cargo check --offline -p elymalloc-leptos-smoke --target wasm32-unknown-unknown
    ''}
    cargo build --release -p elymalloc-c ${targetFlag}
    cargo build --release -p elymalloc-c --features secure --target-dir target/mimalloc-secure ${targetFlag}

    so="target/${target}/release/libmimalloc.so"
    if [ ! -f "$so" ]; then
      so="target/release/libmimalloc.so"
    fi
    if [ ! -f "$so" ]; then
      echo "libmimalloc.so was not produced (musl needs -C target-feature=-crt-static)" >&2
      exit 1
    fi

    cargo build -p elymalloc-c ${targetFlag}
    debug_so="target/${target}/debug/libmimalloc.so"
    if [ ! -f "$debug_so" ]; then
      debug_so="target/debug/libmimalloc.so"
    fi
    export CC=${lib.escapeShellArg ccBin}
    export CXX=${lib.escapeShellArg cxxBin}
    export SO="$(pwd)/$so"
    export DEBUG_SO="$(pwd)/$debug_so"
    export INCLUDE=${../include}
    export C_TESTS=${./tests}
    export UPSTREAM_TESTS=${../test}
    export OUT="$TMPDIR/mi-c-abi"
    cargo run --offline --release ${targetFlag} -p elymalloc-harness -- c-abi
    secure_so="target/mimalloc-secure/${target}/release/libmimalloc.so"
    if [ ! -f "$secure_so" ]; then
      secure_so="target/mimalloc-secure/release/libmimalloc.so"
    fi
    if [ ! -f "$secure_so" ]; then
      echo "libmimalloc-secure.so was not produced" >&2
      exit 1
    fi
    mkdir -p "$TMPDIR/mi-secure-so"
    cp "$secure_so" "$TMPDIR/mi-secure-so/libmimalloc-secure.so"
    unset DEBUG_SO
    export SO="$TMPDIR/mi-secure-so/libmimalloc-secure.so"
    export OUT="$TMPDIR/mi-c-abi-secure"
    cargo run --offline --release ${targetFlag} -p elymalloc-harness -- c-abi

    preload_so="target/mimalloc-preload/${target}/release/libmimalloc.so"
    if [ ! -f "$preload_so" ]; then
      preload_so="target/mimalloc-preload/release/libmimalloc.so"
    fi
    if [ ! -f "$preload_so" ]; then
      echo "libmimalloc-preload.so was not produced" >&2
      exit 1
    fi
    nm -D --defined-only "$preload_so" | awk '{print $3}' > "$TMPDIR/preload-exports.txt"
    for sym in mi_version elymalloc_abi_version malloc calloc realloc free posix_memalign aligned_alloc; do
      if ! grep -qx "$sym" "$TMPDIR/preload-exports.txt"; then
        echo "missing required export '$sym' in libmimalloc-preload.so" >&2
        exit 1
      fi
    done
    runHook postCheck
  '';

  dontCargoInstall = true;

  postBuild = ''
    so="target/${target}/release/libmimalloc.so"
    archive="target/${target}/release/libmimalloc.a"
    if [ ! -f "$so" ]; then
      so="target/release/libmimalloc.so"
      archive="target/release/libmimalloc.a"
    fi
    if [ ! -f "$so" ]; then
      echo "libmimalloc.so was not produced (musl needs -C target-feature=-crt-static)" >&2
      exit 1
    fi
  '';

  installPhase = ''
        runHook preInstall
        mkdir -p $out/lib $out/include

        so="target/${target}/release/libmimalloc.so"
        archive="target/${target}/release/libmimalloc.a"
        if [ ! -f "$so" ]; then
          so="target/release/libmimalloc.so"
          archive="target/release/libmimalloc.a"
        fi

        if [ ! -f "$so" ]; then
          echo "libmimalloc.so was not produced" >&2
          exit 1
        fi
        cp "$so" $out/lib/libmimalloc.so.3
        ln -s libmimalloc.so.3 $out/lib/libmimalloc.so
        if [ -f "$archive" ]; then
          cp "$archive" $out/lib/libmimalloc.a
        fi

        secure_so="target/mimalloc-secure/${target}/release/libmimalloc.so"
        if [ ! -f "$secure_so" ]; then
          secure_so="target/mimalloc-secure/release/libmimalloc.so"
        fi
        if [ ! -f "$secure_so" ]; then
          echo "libmimalloc-secure.so was not produced" >&2
          exit 1
        fi
        cp "$secure_so" $out/lib/libmimalloc-secure.so.3
        ln -s libmimalloc-secure.so.3 $out/lib/libmimalloc-secure.so
        if [ -f "target/mimalloc-secure/release/libmimalloc.a" ]; then
          cp target/mimalloc-secure/release/libmimalloc.a $out/lib/libmimalloc-secure.a
        elif [ -f "target/mimalloc-secure/${target}/release/libmimalloc.a" ]; then
          cp "target/mimalloc-secure/${target}/release/libmimalloc.a" $out/lib/libmimalloc-secure.a
        fi

        preload_so="target/mimalloc-preload/${target}/release/libmimalloc.so"
        if [ ! -f "$preload_so" ]; then
          preload_so="target/mimalloc-preload/release/libmimalloc.so"
        fi
        if [ ! -f "$preload_so" ]; then
          echo "libmimalloc-preload.so was not produced" >&2
          exit 1
        fi
        cp "$preload_so" $out/lib/libmimalloc-preload.so

        cp ${../include}/mimalloc.h $out/include/
        cp ${../include}/mimalloc-stats.h $out/include/
        cp ${../include}/mimalloc-override.h $out/include/
        cp ${../include}/mimalloc-new-delete.h $out/include/
        cp -R ${../include}/mimalloc $out/include/

        mkdir -p $out/lib/cmake/mimalloc $out/lib/pkgconfig
        cp ${./cmake/mimalloc-config.cmake} $out/lib/cmake/mimalloc/mimalloc-config.cmake
        cat > $out/lib/cmake/mimalloc/mimalloc-config-version.cmake <<EOF
    set(PACKAGE_VERSION "${version}")
    if(PACKAGE_FIND_VERSION_MAJOR EQUAL ${lib.versions.major version})
      set(PACKAGE_VERSION_COMPATIBLE TRUE)
      if(PACKAGE_FIND_VERSION VERSION_EQUAL PACKAGE_VERSION)
        set(PACKAGE_VERSION_EXACT TRUE)
      endif()
    endif()
    EOF

        bench="target/${target}/release/elymalloc-bench"
        if [ ! -f "$bench" ]; then
          bench="target/release/elymalloc-bench"
        fi
        if [ -f "$bench" ]; then
          mkdir -p $out/bin
          cp "$bench" $out/bin/elymalloc-bench
        fi

        cat > $out/lib/pkgconfig/mimalloc.pc <<EOF
    prefix=$out
    libdir=''${prefix}/lib
    includedir=''${prefix}/include

    Name: mimalloc
    Description: ElyMalloc (pure-Rust drop-in for mimalloc)
    Version: ${version}
    Libs: -L''${libdir} -lmimalloc-secure
    Cflags: -I''${includedir}
    EOF
        runHook postInstall
  '';

  meta = with lib; {
    description = "ElyMalloc: pure-Rust rewrite of mimalloc with a C ABI drop-in";
    homepage = "https://github.com/tyler274/ElyMalloc";
    license = licenses.mit;
    platforms = platforms.linux;
  };
}
