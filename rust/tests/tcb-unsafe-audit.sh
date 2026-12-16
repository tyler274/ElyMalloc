#!/usr/bin/env bash
# M9.1 Framekernel TCB `unsafe` inventory & `// SAFETY:` audit for `elymalloc-core`.
#
# Reports exact production safe vs `unsafe` LOC per module and enforces:
#   1. Zero `unsafe` in pure-safe modules (`layout.rs`, `ptrx.rs`, `sync.rs`,
#      `verify/rt_quota.rs`).
#   2. Zero undocumented production `unsafe { ... }` blocks (missing `// SAFETY:`
#      comment within 6 preceding lines) in hardened TCB modules.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC_ROOT="${1:-${SCRIPT_DIR}/../crates/elymalloc-core/src}"

if [[ ! -d "${SRC_ROOT}" ]]; then
  echo "ERROR: source root not found: ${SRC_ROOT}" >&2
  exit 1
fi

perl - "${SRC_ROOT}" <<'PERL'
use strict;
use warnings;
use File::Find;

my $root = $ARGV[0];
$root =~ s{/$}{};

my %pure_safe = map { $_ => 1 } qw(
    bin.rs
    layout.rs
    partition.rs
    ptrx.rs
    secure.rs
    sync.rs
    verify/rt_quota.rs
);

my %hardened = map { $_ => 1 } qw(
    allocator.rs
    arena.rs
    global.rs
    hw.rs
    os/freestanding.rs
    os/kernel.rs
    os/platform.rs
    os/uefi.rs
    spin.rs
);

my @files;
find(sub {
    return unless -f $_ && /\.rs$/;
    my $full = $File::Find::name;
    (my $rel = $full) =~ s{^\Q$root\E/}{};
    push @files, $rel;
}, $root);
@files = sort @files;

my ($tot_prod, $tot_safe, $tot_unsafe, $tot_ub, $tot_uf, $tot_undoc_hardened) = (0, 0, 0, 0, 0, 0);
my @violations;
my @rows;

for my $rel (@files) {
    # Exclude test-only & verification-only files from production TCB LOC totals,
    # except pure-safe verification files that we still enforce as 0-unsafe.
    my $is_test_only = ($rel eq 'chaos.rs' || $rel eq 'loom_tests.rs' || $rel eq 'os/kani.rs' || $rel =~ m{^verify/});

    open my $fh, '<', "$root/$rel" or die "open $root/$rel: $!";
    my @lines = <$fh>;
    close $fh;

    my $prod_lines = 0;
    my $unsafe_lines = 0;
    my $ub_count = 0;
    my $uf_count = 0;
    my $undoc_count = 0;

    my $in_unsafe_depth = 0;
    my $brace_depth = 0;
    my @unsafe_entry_depths;
    my $pending_unsafe_fn = 0;

    for (my $i = 0; $i < @lines; $i++) {
        my $line = $lines[$i];

        # Stop counting production TCB once `#[cfg(test)] mod tests` or `#[cfg(kani)] mod kani_proofs` starts.
        if (!$is_test_only && $line =~ /^\s*#\[cfg\(.*(?:test|kani).*\)\]/ && $i + 1 < @lines && $lines[$i + 1] =~ /^\s*mod\s+(?:tests|kani_proofs)\b/) {
            last;
        }

        # Strip line comments for token/brace counting (keep raw line for SAFETY check).
        (my $code = $line) =~ s{//.*$}{};
        $code =~ s/"(?:\\.|[^"\\])*"/""/g;

        my $is_nonblank = ($code =~ /\S/) ? 1 : 0;
        $prod_lines++ if $is_nonblank;

        my $opens_unsafe_block = ($code =~ /(^|[^a-zA-Z0-9_])unsafe\s*\{/) ? 1 : 0;
        my $starts_unsafe_fn   = ($code =~ /(^|[^a-zA-Z0-9_])unsafe\s+(?:extern\s+"[^"]+"\s+)?fn\b/) ? 1 : 0;

        if ($opens_unsafe_block) {
            $ub_count++;
            if ($hardened{$rel}) {
                my $found_safety = 0;
                my $lo = ($i >= 6) ? $i - 6 : 0;
                for my $j ($lo .. $i) {
                    if ($lines[$j] =~ /\/\/\s*SAFETY:/i) {
                        $found_safety = 1;
                        last;
                    }
                }
                if (!$found_safety) {
                    $undoc_count++;
                    $tot_undoc_hardened++;
                    push @violations, sprintf("UNDOCUMENTED unsafe block in hardened module %s:%d", $rel, $i + 1);
                }
            }
        }
        if ($starts_unsafe_fn) {
            $uf_count++;
            $pending_unsafe_fn = 1 if $code !~ /;/;
        }

        my $line_in_unsafe = ($in_unsafe_depth > 0 || $opens_unsafe_block || $starts_unsafe_fn) ? 1 : 0;
        $unsafe_lines++ if $is_nonblank && $line_in_unsafe;

        # Update brace nesting for unsafe LOC accounting.
        for my $ch (split //, $code) {
            if ($ch eq '{') {
                if ($opens_unsafe_block || $pending_unsafe_fn) {
                    push @unsafe_entry_depths, $brace_depth;
                    $in_unsafe_depth++;
                    $opens_unsafe_block = 0;
                    $pending_unsafe_fn = 0;
                }
                $brace_depth++;
            } elsif ($ch eq '}') {
                $brace_depth-- if $brace_depth > 0;
                if (@unsafe_entry_depths && $brace_depth == $unsafe_entry_depths[-1]) {
                    pop @unsafe_entry_depths;
                    $in_unsafe_depth-- if $in_unsafe_depth > 0;
                }
            }
        }
        $pending_unsafe_fn = 0 if $code =~ /;/;
    }

    if ($pure_safe{$rel} && ($ub_count > 0 || $uf_count > 0)) {
        push @violations, sprintf("PURE-SAFE VIOLATION in %s: unsafe_blocks=%d unsafe_fns=%d", $rel, $ub_count, $uf_count);
    }

    next if $is_test_only;

    my $safe_lines = $prod_lines - $unsafe_lines;
    $tot_prod   += $prod_lines;
    $tot_safe   += $safe_lines;
    $tot_unsafe += $unsafe_lines;
    $tot_ub     += $ub_count;
    $tot_uf     += $uf_count;

    my $tier = $pure_safe{$rel} ? 'pure-safe' : ($hardened{$rel} ? 'hardened' : 'core');
    push @rows, [$rel, $tier, $prod_lines, $safe_lines, $unsafe_lines, $ub_count, $uf_count, $undoc_count];
}

my $safe_pct = $tot_prod > 0 ? (100.0 * $tot_safe / $tot_prod) : 100.0;
my $unsafe_pct = 100.0 - $safe_pct;

my $report = "";
$report .= "### ElyMalloc M9.1 Framekernel TCB `unsafe` Inventory\n\n";
$report .= sprintf("- **Production LOC**: `%d` (`%d` safe = **%.1f%%**, `%d` unsafe = **%.1f%%**)\n", $tot_prod, $tot_safe, $safe_pct, $tot_unsafe, $unsafe_pct);
$report .= sprintf("- **Production `unsafe` blocks**: `%d` | **`unsafe fn`s**: `%d`\n", $tot_ub, $tot_uf);
$report .= sprintf("- **Hardened TCB modules (`%d`) undocumented `unsafe` blocks**: `%d`\n", scalar(keys %hardened), $tot_undoc_hardened);
$report .= sprintf("- **Pure-safe modules (`%d`) violations**: `%d`\n\n", scalar(keys %pure_safe), scalar(grep { /^PURE-SAFE/ } @violations));
$report .= "| Module | Tier | Prod LOC | Safe LOC | Unsafe LOC | `unsafe {}` | `unsafe fn` | Undoc |\n";
$report .= "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |\n";
for my $r (@rows) {
    $report .= sprintf("| `%s` | %s | %d | %d | %d | %d | %d | %d |\n", @$r);
}

print $report;

if ($ENV{GITHUB_STEP_SUMMARY}) {
    if (open my $sum, '>>', $ENV{GITHUB_STEP_SUMMARY}) {
        print $sum $report;
        close $sum;
    }
}

if (@violations) {
    print STDERR "\nTCB AUDIT FAILED:\n";
    for my $v (@violations) {
        print STDERR "  - $v\n";
    }
    exit 1;
}

print "\nTCB AUDIT PASS: 0 undocumented unsafe blocks in hardened TCB modules, 0 unsafe in pure-safe modules.\n";
PERL
