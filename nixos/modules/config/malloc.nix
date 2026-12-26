# Drop-in replacement for nixpkgs `nixos/modules/config/malloc.nix`.
# Upstream PR delta vs nixos-unstable:
#   1. `elymalloc` provider (`pkgs.elymalloc`) — ElyMalloc, a pure-Rust
#      mimalloc v3 ABI drop-in. Option value is lowercase like `jemalloc`.
#   2. Providers may set `libPaths` (list) instead of `libPath` so more than
#      one SONAME can be written to `ld-nix.so.preload` (ElyMalloc ships both
#      `libmimalloc.so` and `libmimalloc-secure.so.3`; nixpkgs mold DT_NEEDs
#      the latter).
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.environment.memoryAllocator;

  # The set of alternative malloc(3) providers.
  providers = {
    graphene-hardened = {
      libPath = "${pkgs.graphene-hardened-malloc}/lib/libhardened_malloc.so";
      description = ''
        Hardened memory allocator coming from GrapheneOS project.
        The default configuration template has all normal optional security
        features enabled and is quite aggressive in terms of sacrificing
        performance and memory usage for security.
      '';
    };

    graphene-hardened-light = {
      libPath = "${pkgs.graphene-hardened-malloc}/lib/libhardened_malloc-light.so";
      description = ''
        Hardened memory allocator coming from GrapheneOS project.
        The light configuration template disables the slab quarantines,
        write after free check, slot randomization and raises the guard
        slab interval from 1 to 8 but leaves zero-on-free and slab canaries enabled.
        The light configuration has solid performance and memory usage while still
        being far more secure than mainstream allocators with much better security
        properties.
      '';
    };

    jemalloc = {
      libPath = "${pkgs.jemalloc}/lib/libjemalloc.so";
      description = ''
        A general purpose allocator that emphasizes fragmentation avoidance
        and scalable concurrency support.
      '';
    };

    scudo =
      let
        platformMap = {
          aarch64-linux = "aarch64";
          x86_64-linux = "x86_64";
        };

        systemPlatform =
          platformMap.${pkgs.stdenv.hostPlatform.system}
            or (throw "scudo not supported on ${pkgs.stdenv.hostPlatform.system}");
      in
      {
        libPath = "${pkgs.llvmPackages.compiler-rt}/lib/linux/libclang_rt.scudo_standalone-${systemPlatform}.so";
        description = ''
          A user-mode allocator based on LLVM Sanitizer’s CombinedAllocator,
          which aims at providing additional mitigations against heap based
          vulnerabilities, while maintaining good performance.
        '';
      };

    mimalloc = {
      libPath = "${pkgs.mimalloc}/lib/libmimalloc.so";
      description = ''
        A compact and fast general purpose allocator, which may
        optionally be built with mitigations against various heap
        vulnerabilities.
      '';
    };

    elymalloc = {
      libPaths = [
        "${pkgs.elymalloc}/lib/libmimalloc-preload.so"
      ];
      description = ''
        ElyMalloc, a pure-Rust rewrite of mimalloc with the C mimalloc v3
        ABI (`libmimalloc.so.3`, `mi_*`). Mitigations matching C
        `-DMI_SECURE=FULL` are always enabled. Preloads
        `libmimalloc-preload.so`, exporting only standard C/C++ allocator
        symbols so `mi_*` calls inside `DT_SYMBOLIC` binaries that embed
        their own copy of C mimalloc (for example Lean 4.28/4.30 lake) are
        never cross-freed (DAB-766).
      '';
    };
  };

  providerConf = providers.${cfg.provider};

  libPaths = providerConf.libPaths or [ providerConf.libPath ];

  # An output that contains only the shared library, to avoid
  # needlessly bloating the system closure
  mallocLib =
    pkgs.runCommand "malloc-provider-${cfg.provider}"
      {
        preferLocalBuild = true;
        allowSubstitutes = false;
        origLibPaths = libPaths;
      }
      ''
        mkdir -p $out/lib
        for p in $origLibPaths; do
          cp -L "$p" "$out/lib/$(basename "$p")"
        done
      '';

  providerPreloadText = lib.concatMapStringsSep "\n" (p: "${mallocLib}/lib/${baseNameOf p}") libPaths;
in

{
  meta = {
    maintainers = [ ];
  };

  options = {
    environment.memoryAllocator.provider = lib.mkOption {
      type = lib.types.enum ([ "libc" ] ++ lib.attrNames providers);
      default = "libc";
      description = ''
        The system-wide memory allocator.

        Briefly, the system-wide memory allocator providers are:

        - `libc`: the standard allocator provided by libc
        ${lib.concatStringsSep "\n" (
          lib.mapAttrsToList (
            name: value: "- `${name}`: ${lib.replaceStrings [ "\n" ] [ " " ] value.description}"
          ) providers
        )}

        ::: {.warning}
        Selecting an alternative allocator (i.e., anything other than
        `libc`) may result in instability, data loss,
        and/or service failure.
        :::
      '';
    };
  };

  config = lib.mkIf (cfg.provider != "libc") {
    # Legacy (LLVM < 13) Scudo uses CamelCase options.
    # Standalone (LLVM >= 13) Scudo uses snake_case options.
    # NixOS switched in 25.11: https://github.com/NixOS/nixpkgs/pull/444605
    warnings =
      let
        scudoOpts = config.environment.variables.SCUDO_OPTIONS;

        legacyOptionNames = [
          "QuarantineSizeKb"
          "QuarantineChunksUpToSize"
          "ThreadLocalQuarantineSizeKb"
          "DeallocationTypeMismatch"
          "DeleteSizeMismatch"
          "ZeroContents"
        ];

        # Check which legacy options are in SCUDO_OPTIONS,
        # so we can warn the user about the change.
        legacyOptionsUsed = lib.lists.filter (opt: lib.strings.hasInfix opt scudoOpts) legacyOptionNames;
      in
      lib.optional
        (
          config.environment.variables ? SCUDO_OPTIONS && cfg.provider == "scudo" && legacyOptionsUsed != [ ]
        )
        ''
          environment.variables.SCUDO_OPTIONS: ${lib.concatStringsSep ", " legacyOptionsUsed} is/are no longer valid Scudo options.
          Use snake_case instead of CamelCase: https://llvm.org/docs/ScudoHardenedAllocator.html#options
        '';

    environment.etc."ld-nix.so.preload".text = ''
      ${providerPreloadText}
    '';
    security.apparmor.includes = {
      "abstractions/base" = ''
        r /etc/ld-nix.so.preload,
        r ${config.environment.etc."ld-nix.so.preload".source},
        include "${
          pkgs.apparmorRulesFromClosure {
            name = "mallocLib";
            baseRules = [ "mr $path/lib/**.so*" ];
          } [ mallocLib ]
        }"
      '';
    };
  };
}
