//! Process-wide counters used to fill `mi_stats_t`.
//!
//! Updated with relaxed atomics on malloc/free/mmap. [`Stats`] is
//! layout-compatible with C `MI_STAT_VERSION` 6 so `mi_stats_get` can
//! be copied into a C `mi_stats_t`.

use core::sync::atomic::{AtomicI64, Ordering};

static PAGES_CURRENT: AtomicI64 = AtomicI64::new(0);
static PAGES_TOTAL: AtomicI64 = AtomicI64::new(0);
static PAGES_PEAK: AtomicI64 = AtomicI64::new(0);
static HEAPS_CURRENT: AtomicI64 = AtomicI64::new(0);
static THREADS_CURRENT: AtomicI64 = AtomicI64::new(0);
static THREADS_TOTAL: AtomicI64 = AtomicI64::new(0);
static THREADS_PEAK: AtomicI64 = AtomicI64::new(0);
static MALLOC_CURRENT: AtomicI64 = AtomicI64::new(0);
static MALLOC_TOTAL: AtomicI64 = AtomicI64::new(0);
static MALLOC_PEAK: AtomicI64 = AtomicI64::new(0);
static MALLOC_COUNT: AtomicI64 = AtomicI64::new(0);
static FREE_COUNT: AtomicI64 = AtomicI64::new(0);
static FREED_BYTES: AtomicI64 = AtomicI64::new(0);
static RESERVED_CURRENT: AtomicI64 = AtomicI64::new(0);
static RESERVED_TOTAL: AtomicI64 = AtomicI64::new(0);
static RESERVED_PEAK: AtomicI64 = AtomicI64::new(0);
static COMMITTED_CURRENT: AtomicI64 = AtomicI64::new(0);
static COMMITTED_TOTAL: AtomicI64 = AtomicI64::new(0);
static COMMITTED_PEAK: AtomicI64 = AtomicI64::new(0);
static MMAP_CALLS: AtomicI64 = AtomicI64::new(0);
static PURGED: AtomicI64 = AtomicI64::new(0);
static PURGE_CALLS: AtomicI64 = AtomicI64::new(0);
static RESET: AtomicI64 = AtomicI64::new(0);
static RESET_CALLS: AtomicI64 = AtomicI64::new(0);
static ARENA_COUNT: AtomicI64 = AtomicI64::new(0);
static ARENA_PURGES: AtomicI64 = AtomicI64::new(0);

#[inline]
fn peak_add(current: &AtomicI64, peak: &AtomicI64, total: Option<&AtomicI64>, n: i64) {
    if let Some(total) = total {
        total.fetch_add(n, Ordering::Relaxed);
    }
    let cur = current.fetch_add(n, Ordering::Relaxed) + n;
    if cur > peak.load(Ordering::Relaxed) {
        peak.fetch_max(cur, Ordering::Relaxed);
    }
}

pub fn page_add() {
    peak_add(&PAGES_CURRENT, &PAGES_PEAK, Some(&PAGES_TOTAL), 1);
}

pub fn page_sub() {
    PAGES_CURRENT.fetch_sub(1, Ordering::Relaxed);
}

pub fn heap_add() {
    HEAPS_CURRENT.fetch_add(1, Ordering::Relaxed);
}

pub fn heap_sub() {
    HEAPS_CURRENT.fetch_sub(1, Ordering::Relaxed);
}

pub fn thread_add() {
    peak_add(&THREADS_CURRENT, &THREADS_PEAK, Some(&THREADS_TOTAL), 1);
}

pub fn thread_sub() {
    THREADS_CURRENT.fetch_sub(1, Ordering::Relaxed);
}

pub fn pages_current() -> i64 {
    PAGES_CURRENT.load(Ordering::Relaxed)
}

/// Layout-compatible with C `mi_stat_count_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StatCount {
    pub total: i64,
    pub peak: i64,
    pub current: i64,
}

impl StatCount {
    pub const ZERO: Self = Self {
        total: 0,
        peak: 0,
        current: 0,
    };
}

/// Layout-compatible with C `mi_stat_counter_t`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StatCounter {
    pub total: i64,
}

impl StatCounter {
    pub const ZERO: Self = Self { total: 0 };
}

pub const STAT_VERSION: usize = 6;
pub const BIN_HUGE: usize = 73;
pub const CBIN_COUNT: usize = 6;

/// Layout-compatible with C `mi_stats_t` (v3 / `MI_STAT_VERSION` 6).
#[repr(C)]
pub struct Stats {
    pub size: usize,
    pub version: usize,
    pub pages: StatCount,
    pub reserved: StatCount,
    pub committed: StatCount,
    pub reset: StatCounter,
    pub purged: StatCounter,
    pub page_committed: StatCount,
    pub pages_abandoned: StatCount,
    pub threads: StatCount,
    pub allocated: StatCount,
    pub malloc_count: StatCounter,
    pub free_count: StatCounter,
    pub freed: StatCounter,
    pub malloc_requested: StatCounter,
    pub mmap_calls: StatCounter,
    pub commit_calls: StatCounter,
    pub reset_calls: StatCounter,
    pub purge_calls: StatCounter,
    pub arena_count: StatCounter,
    pub malloc_guarded_count: StatCounter,
    pub arena_rollback_count: StatCounter,
    pub arena_purges: StatCounter,
    pub pages_extended: StatCounter,
    pub pages_retire: StatCounter,
    pub page_searches: StatCounter,
    pub page_searches_count: StatCounter,
    pub segments: StatCount,
    pub segments_abandoned: StatCount,
    pub segments_cache: StatCount,
    pub segments_reserved: StatCount,
    pub heaps: StatCount,
    pub theaps: StatCount,
    pub pages_os_abandoned: StatCount,
    pub pages_os_allocated: StatCount,
    pub pages_reclaim_on_alloc: StatCounter,
    pub pages_reclaim_on_free: StatCounter,
    pub pages_reabandon_full: StatCounter,
    pub pages_unabandon_busy_wait: StatCounter,
    pub pages_unown_cas_retry: StatCounter,
    pub heaps_delete_wait: StatCounter,
    pub pages_stat_updates: StatCounter,
    pub pages_stat_update_count: StatCounter,
    pub profile_samples: StatCounter,
    pub malloc_normal: StatCount,
    pub malloc_huge: StatCount,
    pub malloc_normal_count: StatCounter,
    pub malloc_huge_count: StatCounter,
    pub stat_reserved: [StatCount; 4],
    pub stat_counter_reserved: [StatCounter; 4],
    pub malloc_bins: [StatCount; BIN_HUGE + 1],
    pub page_bins: [StatCount; BIN_HUGE + 1],
    pub chunk_bins: [StatCount; CBIN_COUNT],
}

/// Fill `out` from process-wide atomics (safe reference variant).
pub fn fill_ref(out: &mut Stats) {
    clear_ref(out);
    out.pages.current = PAGES_CURRENT.load(Ordering::Relaxed);
    out.pages.total = PAGES_TOTAL.load(Ordering::Relaxed);
    out.pages.peak = PAGES_PEAK.load(Ordering::Relaxed);
    out.threads.current = THREADS_CURRENT.load(Ordering::Relaxed);
    out.threads.total = THREADS_TOTAL.load(Ordering::Relaxed);
    out.threads.peak = THREADS_PEAK.load(Ordering::Relaxed);
    out.heaps.current = HEAPS_CURRENT.load(Ordering::Relaxed);
    let m_cur = MALLOC_CURRENT.load(Ordering::Relaxed);
    let m_tot = MALLOC_TOTAL.load(Ordering::Relaxed);
    let m_pk = MALLOC_PEAK.load(Ordering::Relaxed);
    let m_cnt = MALLOC_COUNT.load(Ordering::Relaxed);
    out.allocated.current = m_cur;
    out.allocated.total = m_tot;
    out.allocated.peak = m_pk;
    out.malloc_count.total = m_cnt;
    out.free_count.total = FREE_COUNT.load(Ordering::Relaxed);
    out.freed.total = FREED_BYTES.load(Ordering::Relaxed);
    out.malloc_requested.total = m_tot;
    out.malloc_normal.current = m_cur;
    out.malloc_normal.total = m_tot;
    out.malloc_normal.peak = m_pk;
    out.malloc_normal_count.total = m_cnt;
    out.reserved.current = RESERVED_CURRENT.load(Ordering::Relaxed);
    out.reserved.total = RESERVED_TOTAL.load(Ordering::Relaxed);
    out.reserved.peak = RESERVED_PEAK.load(Ordering::Relaxed);
    out.committed.current = COMMITTED_CURRENT.load(Ordering::Relaxed);
    out.committed.total = COMMITTED_TOTAL.load(Ordering::Relaxed);
    out.committed.peak = COMMITTED_PEAK.load(Ordering::Relaxed);
    out.mmap_calls.total = MMAP_CALLS.load(Ordering::Relaxed);
    out.purged.total = PURGED.load(Ordering::Relaxed);
    out.purge_calls.total = PURGE_CALLS.load(Ordering::Relaxed);
    out.reset.total = RESET.load(Ordering::Relaxed);
    out.reset_calls.total = RESET_CALLS.load(Ordering::Relaxed);
    out.arena_count.total = ARENA_COUNT.load(Ordering::Relaxed);
    out.arena_purges.total = ARENA_PURGES.load(Ordering::Relaxed);
    out.malloc_guarded_count.total = GUARDED_COUNT.load(Ordering::Relaxed);
    out.pages_os_allocated.current = PAGES_OS_ALLOCATED.load(Ordering::Relaxed);
    out.pages_os_allocated.total = PAGES_OS_ALLOCATED.load(Ordering::Relaxed);
    out.profile_samples.total = PROFILE_SAMPLES.load(Ordering::Relaxed);
}

/// Fill `out` from process-wide atomics (`mi_stats_get`).
pub unsafe fn fill(out: *mut Stats) {
    if let Some(r) = out.as_mut() {
        fill_ref(r);
    }
}

/// `mi_option_collect_merges_stats`: theap collection folds theap counters
/// into the parent heap (C `mi_theap_collect_ex` -> `_mi_theap_merge_stats`).
#[inline]
pub fn collect_merges_stats() -> bool {
    crate::options::is_enabled(crate::options::OPTION_COLLECT_MERGES_STATS)
}

/// Zero `out` and stamp `size` + `version` (safe reference variant).
pub fn clear_ref(out: &mut Stats) {
    *out = Stats {
        size: core::mem::size_of::<Stats>(),
        version: STAT_VERSION,
        pages: StatCount::ZERO,
        reserved: StatCount::ZERO,
        committed: StatCount::ZERO,
        reset: StatCounter::ZERO,
        purged: StatCounter::ZERO,
        page_committed: StatCount::ZERO,
        pages_abandoned: StatCount::ZERO,
        threads: StatCount::ZERO,
        allocated: StatCount::ZERO,
        malloc_count: StatCounter::ZERO,
        free_count: StatCounter::ZERO,
        freed: StatCounter::ZERO,
        malloc_requested: StatCounter::ZERO,
        mmap_calls: StatCounter::ZERO,
        commit_calls: StatCounter::ZERO,
        reset_calls: StatCounter::ZERO,
        purge_calls: StatCounter::ZERO,
        arena_count: StatCounter::ZERO,
        malloc_guarded_count: StatCounter::ZERO,
        arena_rollback_count: StatCounter::ZERO,
        arena_purges: StatCounter::ZERO,
        pages_extended: StatCounter::ZERO,
        pages_retire: StatCounter::ZERO,
        page_searches: StatCounter::ZERO,
        page_searches_count: StatCounter::ZERO,
        segments: StatCount::ZERO,
        segments_abandoned: StatCount::ZERO,
        segments_cache: StatCount::ZERO,
        segments_reserved: StatCount::ZERO,
        heaps: StatCount::ZERO,
        theaps: StatCount::ZERO,
        pages_os_abandoned: StatCount::ZERO,
        pages_os_allocated: StatCount::ZERO,
        pages_reclaim_on_alloc: StatCounter::ZERO,
        pages_reclaim_on_free: StatCounter::ZERO,
        pages_reabandon_full: StatCounter::ZERO,
        pages_unabandon_busy_wait: StatCounter::ZERO,
        pages_unown_cas_retry: StatCounter::ZERO,
        heaps_delete_wait: StatCounter::ZERO,
        pages_stat_updates: StatCounter::ZERO,
        pages_stat_update_count: StatCounter::ZERO,
        profile_samples: StatCounter::ZERO,
        malloc_normal: StatCount::ZERO,
        malloc_huge: StatCount::ZERO,
        malloc_normal_count: StatCounter::ZERO,
        malloc_huge_count: StatCounter::ZERO,
        stat_reserved: [StatCount::ZERO; 4],
        stat_counter_reserved: [StatCounter::ZERO; 4],
        malloc_bins: [StatCount::ZERO; BIN_HUGE + 1],
        page_bins: [StatCount::ZERO; BIN_HUGE + 1],
        chunk_bins: [StatCount::ZERO; CBIN_COUNT],
    };
}

pub unsafe fn clear(out: *mut Stats) {
    if let Some(r) = out.as_mut() {
        clear_ref(r);
    }
}

/// Compact counters stored on each thread-heap / subprocess.
#[repr(C)]
pub struct AllocStats {
    pub malloc_current: AtomicI64,
    pub malloc_total: AtomicI64,
    pub malloc_peak: AtomicI64,
    pub malloc_count: AtomicI64,
    pub pages_current: AtomicI64,
    pub pages_total: AtomicI64,
    pub pages_peak: AtomicI64,
}

impl AllocStats {
    pub fn add_malloc(&self, bytes: usize) {
        peak_add(
            &self.malloc_current,
            &self.malloc_peak,
            Some(&self.malloc_total),
            bytes as i64,
        );
        self.malloc_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn sub_malloc(&self, bytes: usize) {
        self.malloc_current
            .fetch_sub(bytes as i64, Ordering::Relaxed);
    }

    pub fn add_page(&self) {
        peak_add(
            &self.pages_current,
            &self.pages_peak,
            Some(&self.pages_total),
            1,
        );
    }

    pub fn sub_page(&self) {
        self.pages_current.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn merge_from(&self, other: &AllocStats) {
        if core::ptr::eq(self, other) {
            return;
        }
        self.malloc_current.fetch_add(
            other.malloc_current.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.malloc_total.fetch_add(
            other.malloc_total.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.malloc_count.fetch_add(
            other.malloc_count.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        let malloc_peak = self
            .malloc_peak
            .load(Ordering::Relaxed)
            .max(other.malloc_peak.load(Ordering::Relaxed))
            .max(self.malloc_current.load(Ordering::Relaxed));
        self.malloc_peak.store(malloc_peak, Ordering::Relaxed);
        self.pages_current.fetch_add(
            other.pages_current.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.pages_total
            .fetch_add(other.pages_total.load(Ordering::Relaxed), Ordering::Relaxed);
        let pages_peak = self
            .pages_peak
            .load(Ordering::Relaxed)
            .max(other.pages_peak.load(Ordering::Relaxed))
            .max(self.pages_current.load(Ordering::Relaxed));
        self.pages_peak.store(pages_peak, Ordering::Relaxed);
    }

    pub fn reset(&self) {
        self.malloc_current.store(0, Ordering::Relaxed);
        self.malloc_total.store(0, Ordering::Relaxed);
        self.malloc_peak.store(0, Ordering::Relaxed);
        self.malloc_count.store(0, Ordering::Relaxed);
        self.pages_current.store(0, Ordering::Relaxed);
        self.pages_total.store(0, Ordering::Relaxed);
        self.pages_peak.store(0, Ordering::Relaxed);
    }

    pub fn take_from(&self, other: &AllocStats) {
        self.merge_from(other);
        other.reset();
    }

    pub fn copy_into_ref(&self, out: &mut Stats) {
        let cur = self.malloc_current.load(Ordering::Relaxed);
        let tot = self.malloc_total.load(Ordering::Relaxed);
        let pk = self.malloc_peak.load(Ordering::Relaxed);
        let cnt = self.malloc_count.load(Ordering::Relaxed);
        out.allocated.current = cur;
        out.allocated.total = tot;
        out.allocated.peak = pk;
        out.malloc_count.total = cnt;
        out.malloc_requested.total = tot;
        out.malloc_normal.current = cur;
        out.malloc_normal.total = tot;
        out.malloc_normal.peak = pk;
        out.malloc_normal_count.total = cnt;
        out.pages.current = self.pages_current.load(Ordering::Relaxed);
        out.pages.total = self.pages_total.load(Ordering::Relaxed);
        out.pages.peak = self.pages_peak.load(Ordering::Relaxed);
    }

    pub unsafe fn copy_into(&self, out: *mut Stats) {
        if let Some(r) = out.as_mut() {
            self.copy_into_ref(r);
        }
    }

    pub fn add_into_ref(&self, out: &mut Stats) {
        let cur = self.malloc_current.load(Ordering::Relaxed);
        let tot = self.malloc_total.load(Ordering::Relaxed);
        let pk = self.malloc_peak.load(Ordering::Relaxed);
        let cnt = self.malloc_count.load(Ordering::Relaxed);
        out.allocated.current += cur;
        out.allocated.total += tot;
        if pk > out.allocated.peak {
            out.allocated.peak = pk;
        }
        out.malloc_count.total += cnt;
        out.malloc_requested.total += tot;
        out.malloc_normal.current += cur;
        out.malloc_normal.total += tot;
        if pk > out.malloc_normal.peak {
            out.malloc_normal.peak = pk;
        }
        out.malloc_normal_count.total += cnt;
        out.pages.current += self.pages_current.load(Ordering::Relaxed);
        out.pages.total += self.pages_total.load(Ordering::Relaxed);
        if self.pages_peak.load(Ordering::Relaxed) > out.pages.peak {
            out.pages.peak = self.pages_peak.load(Ordering::Relaxed);
        }
    }

    pub unsafe fn add_into(&self, out: *mut Stats) {
        if let Some(r) = out.as_mut() {
            self.add_into_ref(r);
        }
    }
}

pub fn reset() {
    PAGES_CURRENT.store(0, Ordering::Relaxed);
    PAGES_TOTAL.store(0, Ordering::Relaxed);
    PAGES_PEAK.store(0, Ordering::Relaxed);
    MALLOC_CURRENT.store(0, Ordering::Relaxed);
    MALLOC_TOTAL.store(0, Ordering::Relaxed);
    MALLOC_PEAK.store(0, Ordering::Relaxed);
    MALLOC_COUNT.store(0, Ordering::Relaxed);
    FREE_COUNT.store(0, Ordering::Relaxed);
    FREED_BYTES.store(0, Ordering::Relaxed);
    RESERVED_CURRENT.store(0, Ordering::Relaxed);
    RESERVED_TOTAL.store(0, Ordering::Relaxed);
    RESERVED_PEAK.store(0, Ordering::Relaxed);
    COMMITTED_CURRENT.store(0, Ordering::Relaxed);
    COMMITTED_TOTAL.store(0, Ordering::Relaxed);
    COMMITTED_PEAK.store(0, Ordering::Relaxed);
    MMAP_CALLS.store(0, Ordering::Relaxed);
    PURGED.store(0, Ordering::Relaxed);
    PURGE_CALLS.store(0, Ordering::Relaxed);
    RESET.store(0, Ordering::Relaxed);
    RESET_CALLS.store(0, Ordering::Relaxed);
    ARENA_COUNT.store(0, Ordering::Relaxed);
    ARENA_PURGES.store(0, Ordering::Relaxed);
    GUARDED_COUNT.store(0, Ordering::Relaxed);
    PAGES_OS_ALLOCATED.store(0, Ordering::Relaxed);
    PROFILE_SAMPLES.store(0, Ordering::Relaxed);
}

pub fn get_bin_size(bin: usize) -> usize {
    crate::bin::bin_size(bin)
}

pub fn malloc_add(bytes: usize) {
    peak_add(
        &MALLOC_CURRENT,
        &MALLOC_PEAK,
        Some(&MALLOC_TOTAL),
        bytes as i64,
    );
    MALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
}

static GUARDED_COUNT: AtomicI64 = AtomicI64::new(0);
static PAGES_OS_ALLOCATED: AtomicI64 = AtomicI64::new(0);
static PROFILE_SAMPLES: AtomicI64 = AtomicI64::new(0);

pub fn malloc_guarded_add() {
    GUARDED_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn pages_os_allocated_add() {
    PAGES_OS_ALLOCATED.fetch_add(1, Ordering::Relaxed);
}

pub fn profile_sample_add() {
    PROFILE_SAMPLES.fetch_add(1, Ordering::Relaxed);
}

pub fn malloc_sub(bytes: usize) {
    MALLOC_CURRENT.fetch_sub(bytes as i64, Ordering::Relaxed);
    FREE_COUNT.fetch_add(1, Ordering::Relaxed);
    FREED_BYTES.fetch_add(bytes as i64, Ordering::Relaxed);
}

pub fn mmap_map(size: usize, committed: bool) {
    let n = size as i64;
    MMAP_CALLS.fetch_add(1, Ordering::Relaxed);
    peak_add(&RESERVED_CURRENT, &RESERVED_PEAK, Some(&RESERVED_TOTAL), n);
    if committed {
        peak_add(
            &COMMITTED_CURRENT,
            &COMMITTED_PEAK,
            Some(&COMMITTED_TOTAL),
            n,
        );
    }
}

pub fn mmap_unmap(size: usize, committed: bool) {
    let n = size as i64;
    RESERVED_CURRENT.fetch_sub(n, Ordering::Relaxed);
    if committed {
        COMMITTED_CURRENT.fetch_sub(n, Ordering::Relaxed);
    }
}

pub fn commit_add(size: usize) {
    peak_add(
        &COMMITTED_CURRENT,
        &COMMITTED_PEAK,
        Some(&COMMITTED_TOTAL),
        size as i64,
    );
}

pub fn purge(size: usize) {
    PURGE_CALLS.fetch_add(1, Ordering::Relaxed);
    PURGED.fetch_add(size as i64, Ordering::Relaxed);
    ARENA_PURGES.fetch_add(1, Ordering::Relaxed);
}

/// C `_mi_os_reset`: `reset` / `reset_calls` counters.
pub fn reset_add(size: usize) {
    RESET_CALLS.fetch_add(1, Ordering::Relaxed);
    RESET.fetch_add(size as i64, Ordering::Relaxed);
}

pub fn reset_calls() -> i64 {
    RESET_CALLS.load(Ordering::Relaxed)
}

pub fn purge_calls() -> i64 {
    PURGE_CALLS.load(Ordering::Relaxed)
}

pub fn arena_add() {
    ARENA_COUNT.fetch_add(1, Ordering::Relaxed);
}
