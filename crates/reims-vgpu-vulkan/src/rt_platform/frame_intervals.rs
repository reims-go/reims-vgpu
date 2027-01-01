//! Per-display inter-frame intervals for new guest frames, for the host's ten-second summary
//! (reims-vgpu's `graphics::summary`) and an optional raw CSV output ([`ENV_VAR`]).
//!
//! # What the timestamp means
//!
//! Each sample is captured on the trace's monotonic clock ([`crate::core::trace::now`]; on
//! Windows, `QueryInterruptTimePrecise`, 100 ns units scaled to nanoseconds) immediately after the
//! window's present call returns `Ok` to our thread:
//! - **Vulkan swapchain** (`super::swapchain::RtSwapchain::present_marked`): immediately after
//!   `vkQueuePresentKHR` returns `Ok`.
//! - **Direct3D 11 / DXGI** (`super::direct_window::screen::Screen::presented`): immediately after
//!   `IDXGISwapChain3::Present(1, 0)` returns `Ok` (for frames drawn ahead of their turn, on the
//!   `reims-vgpu.window-ahead` thread after the frame actually submits and is not skipped by
//!   `screen::Line`).
//!
//! This is the **host submit-return time**, not the actual VBlank / photon scanout time:
//! - `VK_KHR_present_wait` only blocks until the compositor reports presentation and returns no
//!   timestamp; `VK_GOOGLE_display_timing` is not enabled here and is not universally available on
//!   Windows desktop Vulkan drivers.
//! - `IDXGISwapChain::GetFrameStatistics` reports lagged past-frame statistics in QPC ticks (a
//!   different clock domain from `QueryInterruptTimePrecise`), requiring ring-buffer correlation
//!   and DirectComposition behavior verification on live hardware.
//!
//! In blocking flip-model / FIFO pacing, submit-return intervals track VBlank cadence closely on
//! average, while single-frame phase differs from true scanout by compositor/scheduler latency (up
//! to ~1 refresh or queue depth). In non-blocking modes (for example MAILBOX), intervals reflect
//! submit pacing rather than compositor latch time.
//!
//! # New guest frames vs duplicate redraws
//!
//! Only intervals between consecutive **new guest frames** (distinct [`FrameKey`] per display)
//! are included in percentiles, max, `>50ms`, and `>100ms` counts. Duplicate redraws of the same
//! frame (cursor moves, resizes, exposures, overlays) are counted separately as `redraws` and do
//! not update the previous new frame's timestamp.
//!
//! # Idle segmentation
//!
//! Gaps strictly greater than [`IDLE_GAP_NS`] (1 s) end the current active segment: they are not
//! folded into percentiles, max, `>50ms`, or `>100ms`, so static screens do not skew active
//! frame-pacing percentiles. They are still counted and summed separately (`idle <n> gaps in
//! <total> ms`) and still written with their raw `interval_ms` in CSV, so real long freezes are
//! never hidden.
//!
//! # Cost when off and async CSV output
//!
//! Off, [`record`] performs a single relaxed atomic load ([`ON`]). When [`ENV_VAR`] names a file
//! path, rows are pushed into a bounded in-memory queue ([`CSV_BUFFER_CAPACITY`]) under a short
//! lock with no formatting, allocation, or I/O on the presenting thread. A dedicated background
//! thread (`reims-vgpu.frame-csv`) drains, formats, and writes rows every [`CSV_FLUSH_EVERY`].
//! If the queue overflows, excess rows are dropped immediately and counted; the dropped count is
//! reported in stderr/log warnings from the writer thread and in summary lines.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::core::sync::{Condvar, Mutex};

/// Environment variable naming the optional CSV output path (default: unset / off).
pub const ENV_VAR: &str = "REIMS_VGPU_FRAME_INTERVALS";

/// CSV header written once when a file is created.
pub const CSV_HEADER: &str = "mono_ms,display,is_new,interval_ms\n";

/// Threshold above which an inter-frame interval counts as `>50ms` (strictly greater).
pub const OVER_50MS_NS: u64 = 50_000_000;

/// Threshold above which an inter-frame interval counts as `>100ms` (strictly greater).
pub const OVER_100MS_NS: u64 = 100_000_000;

/// Threshold above which a gap ends the current active segment and counts as idle (strictly
/// greater than 1 s).
pub const IDLE_GAP_NS: u64 = 1_000_000_000;

/// Maximum number of intervals retained per display inside a single summary period.
const MAX_PERIOD_INTERVALS: usize = 65_536;

/// Bounded capacity of the async CSV queue (in rows).
pub const CSV_BUFFER_CAPACITY: usize = 16_384;

/// How often the CSV writer thread wakes to flush queued rows.
const CSV_FLUSH_EVERY: Duration = Duration::from_millis(250);

/// Bits set in [`ON`].
const SUMMARY_ON: u8 = 1;
const CSV_ON: u8 = 2;

/// Active consumers: [`SUMMARY_ON`] and/or [`CSV_ON`].
static ON: AtomicU8 = AtomicU8::new(0);

/// Process-wide tracker, keeping continuity across summary periods and swapchain/route changes.
static TRACKER: Mutex<Tracker> = Mutex::new(Tracker::new());

/// Process-wide CSV sink, initialized at most once from [`ENV_VAR`].
static CSV: OnceLock<Option<CsvSink>> = OnceLock::new();

/// Last cumulative CSV dropped count already reported in a summary line.
static REPORTED_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Identifies the guest frame shown by a window submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKey {
    /// A guest `PRESENT_SURFACE` frame, identified by its monotonic present number.
    Surface(u64),
    /// A scanout or undriven frame (no `PRESENT_SURFACE`), identified by the display's
    /// `Presented::changes()` and `Shown::changes()` counts.
    Scanout {
        /// Count from `Presented::changes()`.
        presented: u64,
        /// Count from `Shown::changes()`.
        shown: u64,
    },
}

/// Identifies a window submission for frame-interval tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameMark {
    /// Display port ID (`0`, `1`, ...).
    pub display: u64,
    /// Guest frame identity.
    pub key: FrameKey,
}

/// A single raw CSV sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CsvRow {
    /// Monotonic clock timestamp in nanoseconds when the present call returned `Ok`.
    pub at_ns: u64,
    /// Display port ID.
    pub display: u64,
    /// Whether this submission presented a new guest frame (`true`) or a duplicate redraw.
    pub is_new: bool,
    /// Elapsed nanoseconds since the previous new guest frame on the same display (`None` for
    /// redraws and a display's first new frame). May exceed [`IDLE_GAP_NS`] so offline analysis
    /// sees long freezes directly.
    pub interval_ns: Option<u64>,
}

/// Per-display statistics collected during a single summary period.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayStats {
    /// New guest frames submitted in this period.
    pub new_frames: u64,
    /// Duplicate redraws of the same guest frame submitted in this period.
    pub redraws: u64,
    /// Active inter-frame intervals (`<= IDLE_GAP_NS`) retained for percentile calculation.
    pub intervals_ns: Vec<u64>,
    /// Number of active intervals not stored because [`MAX_PERIOD_INTERVALS`] was reached.
    pub intervals_capped: u64,
    /// Active intervals strictly greater than 50 ms.
    pub over_50ms: u64,
    /// Active intervals strictly greater than 100 ms.
    pub over_100ms: u64,
    /// Longest active interval (`<= IDLE_GAP_NS`).
    pub max_ns: u64,
    /// Number of idle gaps strictly greater than 1 s.
    pub idle_gaps: u64,
    /// Total duration of all idle gaps strictly greater than 1 s.
    pub idle_total_ns: u64,
}

impl DisplayStats {
    fn is_empty(&self) -> bool {
        self.new_frames == 0 && self.redraws == 0
    }
}

/// Statistics drained from a summary period, keyed by display port ID.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeriodReport {
    /// Per-display stats in ascending display-ID order.
    pub displays: BTreeMap<u64, DisplayStats>,
}

/// Persistent per-display state plus current-period counters.
struct DisplayState {
    last_key: Option<FrameKey>,
    last_new_ns: Option<u64>,
    stats: DisplayStats,
}

impl DisplayState {
    fn new() -> Self {
        Self {
            last_key: None,
            last_new_ns: None,
            stats: DisplayStats::default(),
        }
    }
}

/// Pure state machine tracking per-display frame intervals without globals, clocks, or I/O.
#[derive(Default)]
pub struct Tracker {
    displays: BTreeMap<u64, DisplayState>,
}

impl Tracker {
    /// Creates an empty tracker.
    pub const fn new() -> Self {
        Self {
            displays: BTreeMap::new(),
        }
    }

    /// Records a submitted frame for `display` with guest key `key` at monotonic time `at_ns`.
    /// When `keep_stats` is `false` (CSV-only mode), interval vectors and summary counters are
    /// not accumulated, preventing unbounded memory growth.
    pub fn record(&mut self, display: u64, key: FrameKey, at_ns: u64, keep_stats: bool) -> CsvRow {
        let state = self
            .displays
            .entry(display)
            .or_insert_with(DisplayState::new);
        let is_new = state.last_key != Some(key);
        if !is_new {
            if keep_stats {
                state.stats.redraws = state.stats.redraws.saturating_add(1);
            }
            return CsvRow {
                at_ns,
                display,
                is_new: false,
                interval_ns: None,
            };
        }

        state.last_key = Some(key);
        let interval_ns = state.last_new_ns.map(|prev| at_ns.saturating_sub(prev));
        state.last_new_ns = Some(at_ns);

        if keep_stats {
            state.stats.new_frames = state.stats.new_frames.saturating_add(1);
            if let Some(dt) = interval_ns {
                if dt > IDLE_GAP_NS {
                    state.stats.idle_gaps = state.stats.idle_gaps.saturating_add(1);
                    state.stats.idle_total_ns = state.stats.idle_total_ns.saturating_add(dt);
                } else {
                    if state.stats.intervals_ns.len() < MAX_PERIOD_INTERVALS {
                        state.stats.intervals_ns.push(dt);
                    } else {
                        state.stats.intervals_capped =
                            state.stats.intervals_capped.saturating_add(1);
                    }
                    if dt > state.stats.max_ns {
                        state.stats.max_ns = dt;
                    }
                    if dt > OVER_50MS_NS {
                        state.stats.over_50ms = state.stats.over_50ms.saturating_add(1);
                    }
                    if dt > OVER_100MS_NS {
                        state.stats.over_100ms = state.stats.over_100ms.saturating_add(1);
                    }
                }
            }
        }

        CsvRow {
            at_ns,
            display,
            is_new: true,
            interval_ns,
        }
    }

    /// Drains per-period statistics for every display while keeping `last_key` and `last_new_ns`
    /// intact so intervals across period boundaries remain accurate.
    pub fn take(&mut self) -> PeriodReport {
        let mut displays = BTreeMap::new();
        for (&display, state) in &mut self.displays {
            if !state.stats.is_empty() {
                displays.insert(display, std::mem::take(&mut state.stats));
            }
        }
        PeriodReport { displays }
    }
}

/// Shared state between producers pushing rows and the background CSV writer thread.
struct SharedQueue {
    rows: Mutex<Vec<CsvRow>>,
    dropped: AtomicU64,
    stop: AtomicBool,
    wake: Condvar,
    wake_lock: Mutex<()>,
    capacity: usize,
}

/// Callback invoked from the writer thread when dropped rows are observed.
type DropReporter = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Bounded async CSV writer backed by a dedicated thread.
pub struct CsvSink {
    shared: Arc<SharedQueue>,
    thread: Option<JoinHandle<()>>,
}

impl CsvSink {
    /// Starts a writer thread draining up to `capacity` buffered rows into `out` every
    /// `flush_every`. Writes [`CSV_HEADER`] on the writer thread before the first batch.
    pub fn new(
        capacity: usize,
        flush_every: Duration,
        out: Box<dyn Write + Send>,
    ) -> std::io::Result<Self> {
        Self::with_reporter(capacity, flush_every, out, None)
    }

    fn with_reporter(
        capacity: usize,
        flush_every: Duration,
        mut out: Box<dyn Write + Send>,
        reporter: Option<DropReporter>,
    ) -> std::io::Result<Self> {
        let capacity = capacity.max(1);
        let shared = Arc::new(SharedQueue {
            rows: Mutex::new(Vec::with_capacity(capacity.min(4096))),
            dropped: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            wake: Condvar::new(),
            wake_lock: Mutex::new(()),
            capacity,
        });
        let worker_shared = Arc::clone(&shared);
        #[expect(
            clippy::disallowed_types,
            reason = "no driver runs on it: it writes CSV diagnostics off the presenting thread"
        )]
        let thread = std::thread::Builder::new()
            .name("reims-vgpu.frame-csv".into())
            .spawn(move || {
                crate::core::work::thread::become_ours();
                let _ = out.write_all(CSV_HEADER.as_bytes());
                let _ = out.flush();
                let mut spare = Vec::with_capacity(capacity.min(4096));
                let mut buf = String::with_capacity(16 * 1024);
                let mut last_reported = 0u64;
                loop {
                    let stopping = worker_shared.stop.load(Ordering::Acquire);
                    if !stopping {
                        let mut guard = worker_shared.wake_lock.lock();
                        let _ = worker_shared.wake.wait_for(&mut guard, flush_every);
                    }
                    {
                        let mut rows = worker_shared.rows.lock();
                        std::mem::swap(&mut *rows, &mut spare);
                    }
                    if !spare.is_empty() {
                        buf.clear();
                        for row in spare.drain(..) {
                            format_csv_row(&mut buf, row);
                        }
                        let _ = out.write_all(buf.as_bytes());
                        let _ = out.flush();
                    }
                    let total_dropped = worker_shared.dropped.load(Ordering::Relaxed);
                    if total_dropped > last_reported {
                        let delta = total_dropped.saturating_sub(last_reported);
                        last_reported = total_dropped;
                        if let Some(report) = &reporter {
                            report(delta, total_dropped);
                        }
                    }
                    if worker_shared.stop.load(Ordering::Acquire) {
                        // Drain anything queued right before stop became visible.
                        let mut rows = worker_shared.rows.lock();
                        if rows.is_empty() {
                            break;
                        }
                        std::mem::swap(&mut *rows, &mut spare);
                        drop(rows);
                        buf.clear();
                        for row in spare.drain(..) {
                            format_csv_row(&mut buf, row);
                        }
                        let _ = out.write_all(buf.as_bytes());
                        let _ = out.flush();
                    }
                }
                let total_dropped = worker_shared.dropped.load(Ordering::Relaxed);
                if total_dropped > last_reported {
                    let delta = total_dropped.saturating_sub(last_reported);
                    if let Some(report) = &reporter {
                        report(delta, total_dropped);
                    }
                }
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Enqueues `row` without blocking, allocating beyond capacity, or performing I/O.
    /// Returns `true` if accepted, or `false` (and increments [`Self::dropped`]) if full.
    pub fn push(&self, row: CsvRow) -> bool {
        let mut rows = self.shared.rows.lock();
        if rows.len() >= self.shared.capacity {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        rows.push(row);
        true
    }

    /// Total number of rows dropped due to buffer overflow.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for CsvSink {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        {
            let _guard = self.shared.wake_lock.lock();
            self.shared.wake.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Formats `ns` as milliseconds with 3 fractional digits (1 us resolution) using integer math.
pub fn format_ms_micros(ns: u64) -> String {
    let ms = ns / const { std::num::NonZeroU64::new(1_000_000).unwrap() };
    let frac_us = (ns % const { std::num::NonZeroU64::new(1_000_000).unwrap() })
        / const { std::num::NonZeroU64::new(1_000).unwrap() };
    format!("{ms}.{frac_us:03}")
}

/// Appends one CSV row (terminated by `\n`) to `out`.
pub fn format_csv_row(out: &mut String, row: CsvRow) {
    let mono_ms = format_ms_micros(row.at_ns);
    let is_new = u8::from(row.is_new);
    match row.interval_ns {
        Some(dt) => {
            let interval_ms = format_ms_micros(dt);
            let _ = writeln!(out, "{mono_ms},{},{is_new},{interval_ms}", row.display);
        }
        None => {
            let _ = writeln!(out, "{mono_ms},{},{is_new},", row.display);
        }
    }
}

/// Turns summary-period collection on for the rest of the process.
pub fn count() {
    ON.fetch_or(SUMMARY_ON, Ordering::Relaxed);
}

/// Initializes the optional CSV output from [`ENV_VAR`], at most once per process.
/// Does nothing when [`ENV_VAR`] is unset or empty.
pub fn init_csv() {
    let _ = CSV.get_or_init(|| {
        let path = std::env::var_os(ENV_VAR)?;
        if path.is_empty() {
            return None;
        }
        let sink = open_csv(&path)?;
        ON.fetch_or(CSV_ON, Ordering::Relaxed);
        Some(sink)
    });
}

fn open_csv(path: &OsStr) -> Option<CsvSink> {
    let file = File::create(path)
        .inspect_err(|e| log::warn!("{ENV_VAR}: {}: {e}", path.to_string_lossy()))
        .ok()?;
    let writer = BufWriter::with_capacity(64 * 1024, file);
    let reporter: DropReporter = Arc::new(|delta, total| {
        let msg = format!(
            "{ENV_VAR}: dropped {delta} rows (total {total}) because bounded buffer ({CSV_BUFFER_CAPACITY}) overflowed"
        );
        log::warn!(target: "reims_vgpu_vulkan::frame_intervals", "{msg}");
        crate::core::logging::write_stderr(&format!("reims-vgpu WARN frame_intervals: {msg}\n"));
    });
    CsvSink::with_reporter(
        CSV_BUFFER_CAPACITY,
        CSV_FLUSH_EVERY,
        Box::new(writer),
        Some(reporter),
    )
    .inspect_err(|e| log::warn!("{ENV_VAR}: no thread to write CSV: {e}"))
    .ok()
}

/// Whether summary or CSV collection is active. Off, costs one relaxed load.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed) != 0
}

/// Records a submitted frame at monotonic timestamp `at_ns`.
/// Off, costs one relaxed load.
pub fn record(mark: FrameMark, at_ns: u64) {
    let active = ON.load(Ordering::Relaxed);
    if active == 0 {
        return;
    }
    let keep_stats = active & SUMMARY_ON != 0;
    let row = TRACKER
        .lock()
        .record(mark.display, mark.key, at_ns, keep_stats);
    if active & CSV_ON != 0
        && let Some(Some(csv)) = CSV.get()
    {
        csv.push(row);
    }
}

/// Drains the current summary period's statistics.
pub fn take() -> PeriodReport {
    TRACKER.lock().take()
}

/// Cumulative number of CSV rows dropped due to bounded-buffer overflow.
pub fn csv_dropped() -> u64 {
    CSV.get()
        .and_then(Option::as_ref)
        .map_or(0, CsvSink::dropped)
}

/// Drains the current summary period and formats its summary line(s).
pub fn take_and_lines() -> Vec<String> {
    let report = take();
    let total_dropped = csv_dropped();
    let prev = REPORTED_DROPPED.swap(total_dropped, Ordering::Relaxed);
    let delta_dropped = total_dropped.saturating_sub(prev);
    lines(&report, delta_dropped, total_dropped)
}

/// Nearest-rank percentile `p` (`0 < p <= 100`) of a sorted non-empty slice.
fn percentile(sorted: &[u64], p: usize) -> u64 {
    let n = sorted.len();
    let idx = (p * n).div_ceil(100).max(1) - 1;
    sorted.get(idx).copied().unwrap_or(0)
}

/// Formats `report` as one summary line per active display (or a single `none` line).
/// Appends CSV drop counts when any rows were dropped.
pub fn lines(report: &PeriodReport, delta_dropped: u64, total_dropped: u64) -> Vec<String> {
    let dropped_suffix = if delta_dropped > 0 {
        format!(", csv dropped {delta_dropped} (total {total_dropped})")
    } else if total_dropped > 0 {
        format!(", csv dropped total {total_dropped}")
    } else {
        String::new()
    };

    if report.displays.is_empty() {
        return vec![format!("frame intervals: none{dropped_suffix}")];
    }

    let ms = |ns: u64| {
        #[expect(clippy::as_conversions, reason = "diagnostic millisecond formatting")]
        let v = ns as f64 / 1e6;
        v
    };

    let mut out = Vec::with_capacity(report.displays.len());
    for (&display, stats) in &report.displays {
        let mut sorted = stats.intervals_ns.clone();
        sorted.sort_unstable();
        let mut line = if sorted.is_empty() {
            format!(
                "frame intervals: display {display}: new {}, redraws {}, p50 - p95 - p99 - max - ms, >50ms 0, >100ms 0, idle {} gaps in {:.1} ms",
                stats.new_frames,
                stats.redraws,
                stats.idle_gaps,
                ms(stats.idle_total_ns),
            )
        } else {
            let p50 = ms(percentile(&sorted, 50));
            let p95 = ms(percentile(&sorted, 95));
            let p99 = ms(percentile(&sorted, 99));
            let max = ms(stats.max_ns);
            format!(
                "frame intervals: display {display}: new {}, redraws {}, p50 {p50:.1} p95 {p95:.1} p99 {p99:.1} max {max:.1} ms, >50ms {}, >100ms {}, idle {} gaps in {:.1} ms",
                stats.new_frames,
                stats.redraws,
                stats.over_50ms,
                stats.over_100ms,
                stats.idle_gaps,
                ms(stats.idle_total_ns),
            )
        };
        if stats.intervals_capped > 0 {
            let _ = write!(line, ", capped {}", stats.intervals_capped);
        }
        line.push_str(&dropped_suffix);
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simple fake monotonic clock in nanoseconds for deterministic unit tests.
    struct FakeClock {
        now_ns: u64,
    }

    impl FakeClock {
        fn new(start_ms: u64) -> Self {
            Self {
                now_ns: start_ms * 1_000_000,
            }
        }

        fn advance_ms(&mut self, delta_ms: u64) -> u64 {
            self.now_ns += delta_ms * 1_000_000;
            self.now_ns
        }

        fn advance_us(&mut self, delta_us: u64) -> u64 {
            self.now_ns += delta_us * 1_000;
            self.now_ns
        }
    }

    /// Percentiles (P50/P95/P99/max) match nearest rank, and >50ms / >100ms are strictly greater.
    #[test]
    fn percentiles_and_thresholds_use_nearest_rank() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        // First new frame establishes baseline with no interval.
        let r0 = tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        assert!(r0.is_new);
        assert_eq!(r0.interval_ns, None);

        // 100 intervals: 1 ms, 2 ms, ..., 100 ms.
        for i in 1..=100u64 {
            let t = clock.advance_ms(i);
            let row = tracker.record(0, FrameKey::Surface(i + 1), t, true);
            assert!(row.is_new);
            assert_eq!(row.interval_ns, Some(i * 1_000_000));
        }

        let report = tracker.take();
        let d0 = report.displays.get(&0).expect("display 0 present");
        assert_eq!(d0.new_frames, 101);
        assert_eq!(d0.redraws, 0);
        // 51..=100 are strictly > 50 ms (50 count); 100 is not strictly > 100 ms (0 count).
        assert_eq!(d0.over_50ms, 50);
        assert_eq!(d0.over_100ms, 0);
        assert_eq!(d0.max_ns, 100_000_000);
        assert_eq!(d0.idle_gaps, 0);
        assert_eq!(d0.idle_total_ns, 0);

        let lines = lines(&report, 0, 0);
        assert_eq!(
            lines,
            vec![
                "frame intervals: display 0: new 101, redraws 0, p50 50.0 p95 95.0 p99 99.0 max 100.0 ms, >50ms 50, >100ms 0, idle 0 gaps in 0.0 ms"
            ]
        );
    }

    /// Gaps strictly > 1 s end the active segment: excluded from percentiles/max/>50ms/>100ms,
    /// reported separately in idle gaps and total duration; exact 1 s gap is still active.
    #[test]
    fn idle_gaps_segment_active_periods_without_skewing_percentiles() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        // Active frames at 16 ms cadence.
        tracker.record(0, FrameKey::Surface(2), clock.advance_ms(16), true);
        tracker.record(0, FrameKey::Surface(3), clock.advance_ms(16), true);

        // Idle gap of 2500 ms (> 1000 ms).
        let row_gap = tracker.record(0, FrameKey::Surface(4), clock.advance_ms(2500), true);
        assert!(row_gap.is_new);
        assert_eq!(row_gap.interval_ns, Some(2_500_000_000));

        // Second active segment: 16 ms, then exact 1000 ms (still active!).
        tracker.record(0, FrameKey::Surface(5), clock.advance_ms(16), true);
        tracker.record(0, FrameKey::Surface(6), clock.advance_ms(1000), true);

        // Another idle gap: 1000.001 ms (strictly > 1 s).
        tracker.record(0, FrameKey::Surface(7), clock.advance_us(1_000_001), true);

        let report = tracker.take();
        let d0 = &report.displays[&0];
        assert_eq!(d0.new_frames, 7);
        assert_eq!(d0.intervals_ns.len(), 4);
        assert_eq!(d0.max_ns, 1_000_000_000);
        assert_eq!(d0.over_50ms, 1);
        assert_eq!(d0.over_100ms, 1);
        assert_eq!(d0.idle_gaps, 2);
        assert_eq!(d0.idle_total_ns, 3_500_001_000);

        let formatted = lines(&report, 0, 0);
        assert!(
            formatted[0].contains("p50 16.0") && formatted[0].contains("idle 2 gaps in 3500.0 ms"),
            "{formatted:?}"
        );
    }

    /// Duplicate redraws (both Surface and Scanout) are counted separately and never enter
    /// interval stats or reset the idle timer.
    #[test]
    fn redraws_do_not_enter_intervals_or_reset_idle_gaps() {
        let mut clock = FakeClock::new(100);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(10), clock.now_ns, true);
        // Redraws every 400 ms across 1600 ms: still the same guest surface!
        for _ in 0..4 {
            let r = tracker.record(0, FrameKey::Surface(10), clock.advance_ms(400), true);
            assert!(!r.is_new);
            assert_eq!(r.interval_ns, None);
        }
        // New surface 1616 ms after surface 10 -> idle gap, NOT a 16 ms interval.
        let r_new = tracker.record(0, FrameKey::Surface(11), clock.advance_ms(16), true);
        assert!(r_new.is_new);
        assert_eq!(r_new.interval_ns, Some(1_616_000_000));

        // Same check for Scanout key (before WindowServer PRESENT_SURFACE).
        let scan_key = FrameKey::Scanout {
            presented: 1,
            shown: 2,
        };
        tracker.record(0, scan_key, clock.advance_ms(20), true);
        let scan_redraw = tracker.record(0, scan_key, clock.advance_ms(50), true);
        assert!(!scan_redraw.is_new);
        assert_eq!(scan_redraw.interval_ns, None);

        let report = tracker.take();
        let d0 = &report.displays[&0];
        assert_eq!(d0.new_frames, 3);
        assert_eq!(d0.redraws, 5);
        assert_eq!(d0.intervals_ns, vec![20_000_000]);
        assert_eq!(d0.idle_gaps, 1);
        assert_eq!(d0.idle_total_ns, 1_616_000_000);
    }

    /// Long active stalls (e.g. 80 ms, 250 ms, 950 ms) are counted in intervals, >50ms, >100ms,
    /// and max.
    #[test]
    fn long_stalls_under_one_second_are_counted_in_percentiles() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        tracker.record(0, FrameKey::Surface(2), clock.advance_ms(16), true);
        tracker.record(0, FrameKey::Surface(3), clock.advance_ms(80), true);
        tracker.record(0, FrameKey::Surface(4), clock.advance_ms(250), true);
        tracker.record(0, FrameKey::Surface(5), clock.advance_ms(950), true);

        let report = tracker.take();
        let d0 = &report.displays[&0];
        assert_eq!(d0.intervals_ns.len(), 4);
        assert_eq!(d0.over_50ms, 3);
        assert_eq!(d0.over_100ms, 2);
        assert_eq!(d0.max_ns, 950_000_000);
        assert_eq!(d0.idle_gaps, 0);
    }

    /// Multiple displays maintain completely separate frame keys, timestamps, and statistics.
    #[test]
    fn multiple_displays_are_tracked_separately() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        tracker.record(1, FrameKey::Surface(1), clock.now_ns, true);

        // Interleave 16 ms frames on display 0 and 33 ms frames on display 1.
        tracker.record(0, FrameKey::Surface(2), clock.advance_ms(16), true);
        tracker.record(0, FrameKey::Surface(2), clock.advance_ms(1), true); // redraw on 0
        tracker.record(1, FrameKey::Surface(2), clock.advance_ms(16), true); // 33 ms since d1's f1
        tracker.record(0, FrameKey::Surface(3), clock.advance_ms(1), true); // 18 ms since d0's f2

        let report = tracker.take();
        assert_eq!(report.displays.len(), 2);
        assert_eq!(report.displays[&0].new_frames, 3);
        assert_eq!(report.displays[&0].redraws, 1);
        assert_eq!(
            report.displays[&0].intervals_ns,
            vec![16_000_000, 18_000_000]
        );
        assert_eq!(report.displays[&1].new_frames, 2);
        assert_eq!(report.displays[&1].redraws, 0);
        assert_eq!(report.displays[&1].intervals_ns, vec![33_000_000]);

        let formatted = lines(&report, 0, 0);
        assert_eq!(formatted.len(), 2);
        assert!(formatted[0].starts_with("frame intervals: display 0:"));
        assert!(formatted[1].starts_with("frame intervals: display 1:"));
    }

    /// Taking a period resets counters and intervals while keeping last_key and last_new_ns.
    #[test]
    fn take_preserves_continuity_across_periods() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        let p1 = tracker.take();
        assert_eq!(p1.displays[&0].new_frames, 1);

        // Same key across boundary is still a redraw.
        let r_dup = tracker.record(0, FrameKey::Surface(1), clock.advance_ms(5), true);
        assert!(!r_dup.is_new);
        // New key measures from previous period's timestamp (5 + 12 = 17 ms).
        let r_new = tracker.record(0, FrameKey::Surface(2), clock.advance_ms(12), true);
        assert!(r_new.is_new);
        assert_eq!(r_new.interval_ns, Some(17_000_000));

        let p2 = tracker.take();
        assert_eq!(p2.displays[&0].new_frames, 1);
        assert_eq!(p2.displays[&0].redraws, 1);
        assert_eq!(p2.displays[&0].intervals_ns, vec![17_000_000]);
    }

    /// CSV-only mode (`keep_stats = false`) computes accurate rows without retaining intervals.
    #[test]
    fn csv_only_mode_does_not_accumulate_stats() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        let r1 = tracker.record(0, FrameKey::Surface(1), clock.now_ns, false);
        assert!(r1.is_new);
        assert_eq!(r1.interval_ns, None);

        let r2 = tracker.record(0, FrameKey::Surface(1), clock.advance_ms(5), false);
        assert!(!r2.is_new);
        assert_eq!(r2.interval_ns, None);

        let r3 = tracker.record(0, FrameKey::Surface(2), clock.advance_ms(11), false);
        assert!(r3.is_new);
        assert_eq!(r3.interval_ns, Some(16_000_000));

        assert!(tracker.take().displays.is_empty());
    }

    /// Bounded CSV queue drops overflow rows without blocking, counts them, writes accepted rows
    /// on the background thread, and includes drop counts in summary lines.
    #[test]
    fn bounded_csv_sink_counts_overflow_and_writes_async() {
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        // Hold the lock on the output buffer so the writer cannot drain while we flood the queue.
        let held = buf.lock();
        let sink = CsvSink::new(
            4,
            Duration::from_secs(60),
            Box::new(SharedBuf(Arc::clone(&buf))),
        )
        .expect("spawn csv writer");

        let mut accepted = 0u64;
        for i in 0..10u64 {
            let row = CsvRow {
                at_ns: i * 16_667_000,
                display: 0,
                is_new: i % 3 != 1,
                interval_ns: (i > 0 && i % 3 != 1).then_some(16_667_000),
            };
            if sink.push(row) {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 4);
        assert_eq!(sink.dropped(), 6);

        drop(held);
        drop(sink);

        let text = String::from_utf8(buf.lock().clone()).expect("utf8 csv");
        let lines_out: Vec<&str> = text.lines().collect();
        assert_eq!(lines_out.len(), 5, "{text}");
        assert_eq!(lines_out[0], "mono_ms,display,is_new,interval_ms");
        assert_eq!(lines_out[1], "0.000,0,1,");
        assert_eq!(lines_out[2], "16.667,0,0,");
        assert_eq!(lines_out[3], "33.334,0,1,16.667");
        assert_eq!(lines_out[4], "50.001,0,1,16.667");

        let summary = lines(&PeriodReport::default(), 6, 6);
        assert_eq!(
            summary,
            vec!["frame intervals: none, csv dropped 6 (total 6)"]
        );
    }

    /// Dropped intermediate frames (such as `direct_window` Ahead skipping one) still classify
    /// the next actually submitted frame accurately.
    #[test]
    fn skipped_frame_keeps_next_submitted_frame_as_new() {
        let mut clock = FakeClock::new(0);
        let mut tracker = Tracker::new();

        tracker.record(0, FrameKey::Surface(1), clock.now_ns, true);
        // Frame 2 was skipped before Present; frame 3 (key Surface(2)) is submitted next.
        let r = tracker.record(0, FrameKey::Surface(2), clock.advance_ms(33), true);
        assert!(r.is_new);
        assert_eq!(r.interval_ns, Some(33_000_000));
    }

    /// Off by default (env var unset): `on()` is false and `record` leaves tracker empty.
    #[test]
    fn off_by_default_records_nothing() {
        assert!(!on());
        record(
            FrameMark {
                display: 0,
                key: FrameKey::Surface(1),
            },
            1_000_000,
        );
        assert!(take().displays.is_empty());
    }
}
