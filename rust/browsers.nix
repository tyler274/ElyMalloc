# Firefox, Chromium, and Electron under this rewrite as the process allocator.
# Compiler-suite LD_PRELOAD is not a substitute: each app must start, spawn
# children that map libmimalloc, and finish a short headless page smoke.
#
# Prefers the NixOS mechanism (bind a preload file over /etc/ld-nix.so.preload
# and /etc/static/ld-nix.so.preload via bubblewrap) so content processes cannot
# drop the allocator. Falls back to LD_PRELOAD when bwrap is blocked (nested
# user namespaces in the sandbox).
#
# The preload lists both SONAMEs (libmimalloc.so, libmimalloc-secure.so.3) so a
# helper with DT_NEEDED libmimalloc-secure.so.3 binds the rewrite. There is no
# C oracle here: once the libc control passes, any rewrite failure (crash,
# non-zero exit, missing smoke output, unmapped child, foreign libmimalloc)
# fails the derivation. `elymalloc-harness browsers` runs the C comparison.
{
  mimalloc,
  firefox,
  chromium,
  electron,
  bubblewrap,
  python3,
  coreutils,
  fontconfig,
  dejavu_fonts,
  makeFontsConf,
  runCommand,
}:

let
  so = "${mimalloc}/lib/libmimalloc.so";
  secureSo = "${mimalloc}/lib/libmimalloc-secure.so.3";
  fonts = makeFontsConf { fontDirectories = [ dejavu_fonts ]; };
in
runCommand "mimalloc-browsers-preload"
  {
    nativeBuildInputs = [
      firefox
      chromium
      electron
      bubblewrap
      python3
      coreutils
      fontconfig
    ];
    FONTCONFIG_FILE = fonts;
  }
  ''
    set -euo pipefail
    test -f ${so}
    test -f ${secureSo}
    export HOME=$TMPDIR/home
    export XDG_CONFIG_HOME=$TMPDIR/config
    export XDG_CACHE_HOME=$TMPDIR/cache
    export XDG_DATA_HOME=$TMPDIR/data
    export XDG_RUNTIME_DIR=$TMPDIR/run
    mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$XDG_RUNTIME_DIR"
    export NO_AT_BRIDGE=1
    export MOZ_HEADLESS=1
    export MOZ_DISABLE_CONTENT_SANDBOX=1
    export MOZ_NO_REMOTE=1
    export MOZ_CRASHREPORTER_DISABLE=1
    unset DISPLAY WAYLAND_DISPLAY WAYLAND_SOCKET

    cat > "$TMPDIR/page.html" <<'EOF'
    <html><body>mimalloc-ok</body></html>
    EOF
    PAGE="file://$TMPDIR/page.html"

    cat > "$TMPDIR/main.js" <<EOF
    const { app, BrowserWindow } = require("electron");
    app.commandLine.appendSwitch("no-sandbox");
    app.commandLine.appendSwitch("disable-gpu");
    app.whenReady().then(() => {
      const w = new BrowserWindow({ show: false, width: 800, height: 600, webPreferences: { sandbox: false } });
      w.loadURL("$PAGE");
      w.webContents.on("did-finish-load", () => {
        w.webContents.executeJavaScript("document.body.innerText").then((t) => {
          process.stdout.write(String(t).trim() + "\\n");
          app.exit(String(t).trim() === "mimalloc-ok" ? 0 : 2);
        }).catch((e) => { console.error(e); app.exit(3); });
      });
    });
    setTimeout(() => app.exit(124), 25000);
    EOF

    cat > "$TMPDIR/sample.py" <<'PY'
    # argv: root-pid needle allowed-dir maps-log
    # Prints "parent_mi children child_mi foreign" and appends per-pid
    # libmimalloc mappings to maps-log (kept for failure reports).
    import os, sys
    root = int(sys.argv[1])
    needle = sys.argv[2]
    allowed = os.path.realpath(sys.argv[3]) if sys.argv[3] else ""
    log = sys.argv[4]

    def ppids():
        out = {}
        for name in os.listdir("/proc"):
            if not name.isdigit():
                continue
            pid = int(name)
            try:
                with open(f"/proc/{pid}/stat") as f:
                    s = f.read()
            except OSError:
                continue
            r = s.rfind(")")
            fields = s[r + 1 :].split()
            if len(fields) >= 2:
                out[pid] = int(fields[1])
        return out

    def descendants(root):
        kids = {}
        for pid, pp in ppids().items():
            kids.setdefault(pp, []).append(pid)
        seen = {root}
        q = [root]
        i = 0
        while i < len(q):
            p = q[i]
            i += 1
            for c in kids.get(p, []):
                if c not in seen:
                    seen.add(c)
                    q.append(c)
        return list(seen)

    def mi_maps(pid):
        out = []
        try:
            with open(f"/proc/{pid}/maps") as f:
                for line in f:
                    parts = line.split()
                    if len(parts) >= 6 and os.path.basename(parts[5]).startswith(needle):
                        if parts[5] not in out:
                            out.append(parts[5])
        except OSError:
            pass
        return out

    def comm(pid):
        try:
            with open(f"/proc/{pid}/comm") as f:
                return f.read().strip()
        except OSError:
            return "?"

    pids = descendants(root)
    children = [p for p in pids if p != root]
    mi = 0
    foreign = 0
    with open(log, "a") as lf:
        for p in pids:
            m = mi_maps(p)
            if m:
                mi += 1
                lf.write(f"pid {p} {comm(p)}: {', '.join(m)}\n")
            if allowed and any(not os.path.realpath(x).startswith(allowed + "/") for x in m):
                foreign = 1
    print(f"{int(mi >= 1)} {len(children)} {int(mi >= 2)} {foreign}")
    PY

    PRELOAD="$TMPDIR/ld-nix.so.preload"
    EMPTY="$TMPDIR/empty-ld-nix.so.preload"
    printf '%s\n%s\n' ${so} ${secureSo} > "$PRELOAD"
    : > "$EMPTY"

    # Same dests as the NixOS hide-system-malloc wrap: /etc/ld-nix.so.preload
    # always (bwrap creates it), plus /etc/static/ld-nix.so.preload and the
    # store files either resolves to when present.
    bind_args() {
      local preload=$1 f
      local -a seen=()
      local -a cands=(/etc/ld-nix.so.preload)
      for f in /etc/ld-nix.so.preload /etc/static/ld-nix.so.preload; do
        if [[ -e $f || -L $f ]]; then
          cands+=("$f" "$(readlink -f "$f" 2>/dev/null || true)")
        fi
      done
      for f in "''${cands[@]}"; do
        [[ -n $f ]] || continue
        [[ -L $f ]] && continue
        local dup=0 s
        for s in "''${seen[@]}"; do [[ $s == "$f" ]] && dup=1; done
        (( dup )) && continue
        seen+=("$f")
        printf '%s\0%s\0%s\0' --ro-bind "$preload" "$f"
      done
    }

    launch() {
      local preload=$1
      shift
      local -a binds=()
      mapfile -d "" binds < <(bind_args "$preload")
      if bwrap --bind / / --dev-bind /dev /dev --proc /proc --die-with-parent \
           "''${binds[@]}" -- true 2>/dev/null; then
        exec bwrap --bind / / --dev-bind /dev /dev --proc /proc --die-with-parent \
          "''${binds[@]}" "$@"
      else
        if [[ -s "$preload" ]]; then
          echo "bwrap preload bind unavailable; LD_PRELOAD fallback" >&2
          export LD_PRELOAD=${so}:${secureSo}
        else
          unset LD_PRELOAD
        fi
        exec "$@"
      fi
    }

    png_ok() {
      python3 -c 'import sys; b = open(sys.argv[1], "rb").read(); sys.exit(0 if len(b) > 64 and b[:4] == b"\x89PNG" else 1)' "$1" 2>/dev/null
    }

    report_failure() {
      local name=$1 rc=$2 why=$3
      local out=$TMPDIR/$name
      echo "FAIL $name: $why" >&2
      if (( rc > 128 && rc < 193 )); then
        echo "  exit: signal $((rc - 128)) (rc=$rc)" >&2
      else
        echo "  exit: rc=$rc" >&2
      fi
      echo "  preload file:" >&2
      sed 's/^/    /' "$PRELOAD" >&2
      echo "  libmimalloc maps (last samples):" >&2
      sort -u "$out/maps" 2>/dev/null | tail -n 40 | sed 's/^/    /' >&2 || true
      echo "  stderr tail:" >&2
      tail -c 4000 "$out/stderr" >&2 || true
      if command -v gdb >/dev/null 2>&1 && compgen -G "$out/core*" >/dev/null; then
        for core in "$out"/core*; do
          echo "  backtrace ($core):" >&2
          gdb -batch -ex 'thread apply 1 bt 30' -c "$core" 2>/dev/null | grep '^#' | head -n 30 >&2 || true
        done
      else
        echo "  (no core/gdb in the build sandbox; run elymalloc-harness browsers for a backtrace)" >&2
      fi
    }

    run_smoke() {
      local mode=$1
      local name=$2
      shift 2
      local preload=$EMPTY
      if [[ $mode == rewrite ]]; then
        preload=$PRELOAD
      fi
      local out=$TMPDIR/$name
      mkdir -p "$out"
      set +e
      launch "$preload" "$@" >"$out/stdout" 2>"$out/stderr" &
      local pid=$!
      local parent_mi=0 children=0 child_mi=0 foreign=0 timed_out=0
      local allowed=""
      if [[ $mode == rewrite ]]; then allowed=${mimalloc}/lib; fi
      : > "$out/maps"
      local i=0
      while kill -0 "$pid" 2>/dev/null; do
        local samp
        samp=$(python3 "$TMPDIR/sample.py" "$pid" libmimalloc "$allowed" "$out/maps" || echo "0 0 0 0")
        local p n c f
        read -r p n c f <<<"$samp"
        if [[ $p == 1 ]]; then parent_mi=1; fi
        if [[ ''${n:-0} -gt $children ]]; then children=$n; fi
        if [[ $c == 1 ]]; then child_mi=1; fi
        if [[ $f == 1 ]]; then foreign=1; fi
        i=$((i + 1))
        if [[ $i -gt 900 ]]; then
          timed_out=1
          kill -KILL -$pid 2>/dev/null || kill -KILL "$pid" 2>/dev/null || true
          break
        fi
        sleep 0.1
      done
      wait "$pid"
      local rc=$?
      set -e
      if (( timed_out )); then rc=124; fi
      echo "$name mode=$mode rc=$rc parent_mi=$parent_mi children=$children child_mi=$child_mi foreign=$foreign"
      if [[ $mode == control ]]; then
        if [[ $rc -ne 0 ]]; then
          report_failure "$name" "$rc" "libc control exited non-zero (recipe broken)"
          exit 1
        fi
        if [[ $children -lt 1 ]]; then
          report_failure "$name" "$rc" "libc control spawned no children (recipe broken)"
          exit 1
        fi
        return 0
      fi
      # The libc control already passed, so any rewrite failure is rewrite-only.
      # There is no C oracle in this derivation to excuse a matching crash.
      if [[ $rc -ne 0 ]]; then
        report_failure "$name" "$rc" "rewrite exited non-zero; libc control passed"
        exit 1
      fi
      if [[ $children -lt 1 ]]; then
        report_failure "$name" "$rc" "rewrite spawned no children; libc control did"
        exit 1
      fi
      if [[ $parent_mi -ne 1 ]]; then
        report_failure "$name" "$rc" "libmimalloc never mapped"
        exit 1
      fi
      if [[ $child_mi -ne 1 ]]; then
        report_failure "$name" "$rc" "no child process mapped libmimalloc"
        exit 1
      fi
      if [[ $foreign -ne 0 ]]; then
        report_failure "$name" "$rc" "a libmimalloc outside ${mimalloc}/lib was mapped beside the rewrite"
        exit 1
      fi
    }

    mkdir -p "$TMPDIR/ff-libc-profile" "$TMPDIR/ff-profile"
    run_smoke control firefox-libc firefox --headless --new-instance --profile "$TMPDIR/ff-libc-profile" \
      --screenshot="$TMPDIR/ff.png" --window-size=800,600 "$PAGE"
    png_ok "$TMPDIR/ff.png" || { report_failure firefox-libc 0 "firefox libc screenshot missing (recipe broken)"; exit 1; }

    run_smoke control chromium-libc chromium --headless=new --ozone-platform=headless --disable-gpu --no-sandbox \
      --disable-dev-shm-usage --no-first-run --disable-crash-reporter --dump-dom \
      --user-data-dir="$TMPDIR/ch-libc-profile" "$PAGE"
    grep -q mimalloc-ok "$TMPDIR/chromium-libc/stdout"

    run_smoke control electron-libc electron --no-sandbox --disable-gpu --disable-crash-reporter --ozone-platform=headless "$TMPDIR/main.js"
    grep -q mimalloc-ok "$TMPDIR/electron-libc/stdout"

    run_smoke rewrite firefox-rewrite firefox --headless --new-instance --profile "$TMPDIR/ff-profile" \
      --screenshot="$TMPDIR/ff-rewrite.png" --window-size=800,600 "$PAGE"
    png_ok "$TMPDIR/ff-rewrite.png" || {
      report_failure firefox-rewrite 0 "firefox rewrite screenshot missing (libc control produced one)"; exit 1; }
    run_smoke rewrite chromium-rewrite chromium --headless=new --ozone-platform=headless --disable-gpu --no-sandbox \
      --disable-dev-shm-usage --no-first-run --disable-crash-reporter --dump-dom \
      --user-data-dir="$TMPDIR/ch-profile" "$PAGE"
    grep -q mimalloc-ok "$TMPDIR/chromium-rewrite/stdout" || {
      report_failure chromium-rewrite 0 "chromium rewrite --dump-dom missing marker"; exit 1; }
    run_smoke rewrite electron-rewrite electron --no-sandbox --disable-gpu --disable-crash-reporter --ozone-platform=headless "$TMPDIR/main.js"
    grep -q mimalloc-ok "$TMPDIR/electron-rewrite/stdout" || {
      report_failure electron-rewrite 0 "electron rewrite missing marker"; exit 1; }

    echo "browsers-preload ok (${so} ${secureSo})"
    mkdir -p $out
    echo ok > $out/ok
  ''
