/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Opt-in exclusive host wall-time accounting and frame cadence.
//! Tracks a separate scope stack for every guest coroutine: a suspended HLE
//! call must not be charged for work executed on another guest thread.
//! GPU calls include driver waits, not GPU execution time measured on-device.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(3);
const MIN_FINAL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_FRAME_SAMPLES: usize = 4096;

#[derive(Default)]
struct Counter {
    calls: u64,
    elapsed: Duration,
}

#[derive(Default)]
struct FrameWindow {
    frames: u64,
    samples: Vec<Duration>,
    max: Duration,
    over_33: u64,
    over_50: u64,
}

impl FrameWindow {
    fn record_interval(&mut self, elapsed: Duration) {
        self.max = self.max.max(elapsed);
        self.over_33 += (elapsed > Duration::from_micros(33_333)) as u64;
        self.over_50 += (elapsed > Duration::from_millis(50)) as u64;
        if self.samples.len() < MAX_FRAME_SAMPLES {
            self.samples.push(elapsed);
        }
    }

    fn percentile(&self, percent: usize) -> Duration {
        // Nearest rank. The caller sorts samples first.
        if self.samples.is_empty() {
            return Duration::ZERO;
        }
        let rank = (self.samples.len() * percent).div_ceil(100);
        self.samples[rank.saturating_sub(1)]
    }

    fn log(&mut self, label: &str, interval: Duration) {
        self.samples.sort_unstable();
        log!(
            "RUNTIME-PROFILE cadence={} frames={} fps={:.2} samples={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3} over_33ms={} over_50ms={}",
            label, self.frames, self.frames as f64 / interval.as_secs_f64(),
            self.samples.len(), ms(self.percentile(50)), ms(self.percentile(95)),
            ms(self.percentile(99)), ms(self.max), self.over_33, self.over_50
        );
    }
}

#[derive(Default)]
struct FrameTracker {
    last: Option<Instant>,
    window: FrameWindow,
}

impl FrameTracker {
    fn record(&mut self, now: Instant) {
        self.window.frames += 1;
        if let Some(previous) = self.last.replace(now) {
            self.window.record_interval(now.saturating_duration_since(previous));
        }
    }
}

#[derive(Default)]
struct TimingWindow {
    cf_calls: u64,
    cf_zero: u64,
    cf_short: u64,
    cf_waits: u64,
    cf_capped_waits: u64,
    cf_requested_wait: Duration,
    cf_actual_requested_wait: Duration,
    fast_timer_fires: u64,
    fast_timer_late: u64,
    fast_timer_missed: u64,
    fast_timer_max_late: Duration,
    coalesced_frames: u64,
}

impl TimingWindow {
    fn record_cf_call(&mut self, seconds: f64) {
        self.cf_calls += 1;
        if seconds <= 0.0 {
            self.cf_zero += 1;
        } else if seconds <= 0.016667 {
            self.cf_short += 1;
        }
    }

    fn record_cf_wait(&mut self, ordinary: Duration, actual: Duration) {
        self.cf_waits += 1;
        self.cf_capped_waits += (actual < ordinary) as u64;
        self.cf_requested_wait += ordinary;
        self.cf_actual_requested_wait += actual;
    }

    fn record_repeating_timer(&mut self, interval: Duration, overdue: Duration) {
        // Count only short periodic main-thread timers. Longer housekeeping
        // timers do not explain display cadence.
        if interval.is_zero() || interval > Duration::from_millis(50) {
            return;
        }
        self.fast_timer_fires += 1;
        self.fast_timer_late += (overdue > Duration::from_millis(2)) as u64;
        self.fast_timer_missed += (overdue >= interval) as u64;
        self.fast_timer_max_late = self.fast_timer_max_late.max(overdue);
    }

    fn log(&self) {
        log!(
            "RUNTIME-PROFILE timing cf_calls={} cf_zero={} cf_short={} cf_waits={} cf_capped={} cf_requested_ms={:.3} cf_actual_request_ms={:.3} cf_saved_request_ms={:.3} fast_timer_fires={} fast_timer_late_2ms={} fast_timer_missed={} fast_timer_max_late_ms={:.3} coalesced_frames={}",
            self.cf_calls, self.cf_zero, self.cf_short, self.cf_waits,
            self.cf_capped_waits, ms(self.cf_requested_wait),
            ms(self.cf_actual_requested_wait),
            ms(self.cf_requested_wait.saturating_sub(self.cf_actual_requested_wait)),
            self.fast_timer_fires, self.fast_timer_late, self.fast_timer_missed,
            ms(self.fast_timer_max_late), self.coalesced_frames,
        );
    }
}

struct Profile {
    stacks: HashMap<usize, Vec<&'static str>>,
    current: usize,
    counters: HashMap<&'static str, Counter>,
    guest_frames: FrameTracker,
    host_frames: FrameTracker,
    timing: TimingWindow,
    last: Instant,
    reported: Instant,
}

impl Profile {
    fn new(now: Instant) -> Self {
        Self {
            stacks: HashMap::new(),
            current: 0,
            counters: HashMap::new(),
            guest_frames: FrameTracker::default(),
            host_frames: FrameTracker::default(),
            timing: TimingWindow::default(),
            last: now,
            reported: now,
        }
    }

    fn charge(&mut self, now: Instant) {
        let category = self
            .stacks
            .get(&self.current)
            .and_then(|stack| stack.last())
            .copied()
            .unwrap_or("scheduler");
        self.counters.entry(category).or_default().elapsed += now.duration_since(self.last);
        self.last = now;
    }

    fn push(&mut self, thread: usize, name: &'static str, now: Instant) {
        self.charge(now);
        self.current = thread;
        self.stacks.entry(thread).or_default().push(name);
        self.counters.entry(name).or_default().calls += 1;
    }

    fn pop(&mut self, thread: usize, now: Instant) {
        self.charge(now);
        self.stacks.get_mut(&thread).unwrap().pop();
    }

    fn take_report(&mut self, now: Instant, final_report: bool) -> Option<Snapshot> {
        let interval = now.duration_since(self.reported);
        let minimum = if final_report { MIN_FINAL_INTERVAL } else { REPORT_INTERVAL };
        if interval < minimum {
            return None;
        }
        self.charge(now);
        self.reported = now;
        Some(Snapshot {
            interval,
            counters: self.counters.drain().collect(),
            guest: std::mem::take(&mut self.guest_frames.window),
            host: std::mem::take(&mut self.host_frames.window),
            timing: std::mem::take(&mut self.timing),
        })
    }
}

// Group exclusive counters after collection, not on the hot guest-call path.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum Group {
    GuestCpu,
    GlHle,
    OtherHle,
    Input,
    Present,
    ReadbackOther,
    ReadbackFinish,
    ReadbackPixels,
    Composition,
    Swap,
    Pace,
    Idle,
    Scheduler,
    ProfileLog,
}

const GROUP_NAMES: [&str; 14] = [
    "guest_cpu", "gl_hle", "other_hle", "input", "present",
    "readback_other", "readback_finish", "readback_pixels",
    "composition", "swap", "pace_or_wait", "idle", "scheduler", "profile_log",
];

fn group(name: &str) -> Group {
    match name {
        "guest.cpu" => Group::GuestCpu,
        "eagl.input" | "gfx.input-poll" => Group::Input,
        "eagl.submit" | "eagl.presentation" => Group::Present,
        "gfx.readback" => Group::ReadbackOther,
        "gfx.readback-finish" => Group::ReadbackFinish,
        "gfx.readback-pixels" => Group::ReadbackPixels,
        "gfx.composition" => Group::Composition,
        "gfx.swap" | "eagl.swap" => Group::Swap,
        "eagl.frame-sync" | "host.sleep" => Group::Pace,
        "host.idle" => Group::Idle,
        "scheduler" | "scheduler.dispatch" => Group::Scheduler,
        "profile.log" => Group::ProfileLog,
        // Darwin's OpenGL entry points have names such as _glDrawArrays.
        other if other.trim_start_matches('_').strip_prefix("gl")
            .and_then(|tail| tail.chars().next())
            .is_some_and(|c| c.is_ascii_uppercase()) => Group::GlHle,
        _ => Group::OtherHle,
    }
}

struct Snapshot {
    interval: Duration,
    counters: Vec<(&'static str, Counter)>,
    guest: FrameWindow,
    host: FrameWindow,
    timing: TimingWindow,
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

impl Snapshot {
    fn log(mut self, verbose: bool) {
        self.counters.sort_by_key(|(_, counter)| std::cmp::Reverse(counter.elapsed));
        let mut totals = [Duration::ZERO; GROUP_NAMES.len()];
        for (name, counter) in &self.counters {
            totals[group(name) as usize] += counter.elapsed;
        }
        let fields = GROUP_NAMES.iter().zip(totals.iter())
            .map(|(name, elapsed)| format!("{name}={:.3}", ms(*elapsed)))
            .collect::<Vec<_>>().join(" ");
        log!("RUNTIME-PROFILE interval_ms={:.3} times_ms {}", ms(self.interval), fields);
        self.guest.log("guest_submit", self.interval);
        self.host.log("host_swap", self.interval);
        self.timing.log();

        let top_hle = self.counters.iter()
            .filter(|(name, _)| matches!(group(name), Group::GlHle | Group::OtherHle))
            .take(6)
            .map(|(name, counter)| format!("{}:{:.3}ms/{}", name, ms(counter.elapsed), counter.calls))
            .collect::<Vec<_>>().join(" ");
        if !top_hle.is_empty() {
            log!("RUNTIME-PROFILE top_hle {}", top_hle);
        }

        // Preserve the original detailed per-symbol output for existing
        // environment-variable diagnostic runs. App options use the compact
        // report above so Android logging itself does not dominate timings.
        if verbose {
            for (name, counter) in self.counters {
                log!(
                    "RUNTIME-PROFILE category={} calls={} self_ms={:.3}",
                    name, counter.calls, ms(counter.elapsed)
                );
            }
        }
    }
}

thread_local! {
    static PROFILE: RefCell<Option<Profile>> = const { RefCell::new(None) };
    static OPTION_ENABLED: Cell<bool> = const { Cell::new(false) };
}

fn verbose_enabled() -> bool {
    crate::env_flag_cached!("TOUCHHLE_PROFILE_RUNTIME")
}

pub(crate) fn enabled() -> bool {
    OPTION_ENABLED.with(Cell::get) || verbose_enabled()
}

/// The picker can launch multiple apps in one process. Do not retain any
/// previous game's scope stack, frame intervals, or opt-in setting.
pub(crate) struct Session;

pub(crate) fn begin_session(option_enabled: bool) -> Session {
    OPTION_ENABLED.with(|flag| flag.set(option_enabled));
    PROFILE.with(|profile| {
        *profile.borrow_mut() = enabled().then(|| Profile::new(Instant::now()));
    });
    Session
}

impl Drop for Session {
    fn drop(&mut self) {
        OPTION_ENABLED.with(|flag| flag.set(false));
        PROFILE.with(|profile| *profile.borrow_mut() = None);
    }
}

fn with_profile<R>(f: impl FnOnce(&mut Profile, Instant) -> R) -> R {
    let now = Instant::now();
    PROFILE.with(|profile| {
        let mut profile = profile.borrow_mut();
        f(profile.get_or_insert_with(|| Profile::new(now)), now)
    })
}

pub(crate) struct Scope {
    thread: usize,
    enabled: bool,
}

impl Drop for Scope {
    fn drop(&mut self) {
        if self.enabled {
            with_profile(|profile, now| profile.pop(self.thread, now));
        }
    }
}

pub(crate) fn scope(thread: usize, name: &'static str) -> Scope {
    let enabled = enabled();
    if enabled {
        with_profile(|profile, now| profile.push(thread, name, now));
    }
    Scope { thread, enabled }
}

/// Instrument a host routine without an Environment (e.g. SDL swap) on the
/// current guest coroutine's scope stack.
pub(crate) fn scope_current(name: &'static str) -> Scope {
    if !enabled() {
        return Scope { thread: 0, enabled: false };
    }
    let thread = with_profile(|profile, now| {
        let thread = profile.current;
        profile.push(thread, name, now);
        thread
    });
    Scope { thread, enabled: true }
}

pub(crate) fn switch_thread(thread: usize) {
    if enabled() {
        with_profile(|profile, now| {
            profile.charge(now);
            profile.current = thread;
        });
    }
}

pub(crate) fn note_guest_submit() {
    if enabled() {
        with_profile(|profile, now| profile.guest_frames.record(now));
    }
}

pub(crate) fn note_host_swap() {
    if enabled() {
        with_profile(|profile, now| profile.host_frames.record(now));
    }
}

pub(crate) fn note_cf_runloop_call(seconds: f64) {
    if enabled() {
        with_profile(|profile, _| profile.timing.record_cf_call(seconds));
    }
}

pub(crate) fn note_cf_runloop_wait(ordinary: Duration, actual: Duration) {
    if enabled() {
        with_profile(|profile, _| profile.timing.record_cf_wait(ordinary, actual));
    }
}

pub(crate) fn note_repeating_timer(interval: Duration, overdue: Duration) {
    if enabled() {
        with_profile(|profile, _| profile.timing.record_repeating_timer(interval, overdue));
    }
}

pub(crate) fn note_composition_coalesced() {
    if enabled() {
        with_profile(|profile, _| profile.timing.coalesced_frames += 1);
    }
}

fn report_impl(final_report: bool) {
    if !enabled() {
        return;
    }
    let snapshot = with_profile(|profile, now| profile.take_report(now, final_report));
    if let Some(snapshot) = snapshot {
        snapshot.log(verbose_enabled());
        // Account for formatting and log I/O in their own category, not in
        // the guest/HLE/presentation scope that triggered this report.
        with_profile(|profile, now| {
            let counter = profile.counters.entry("profile.log").or_default();
            counter.calls += 1;
            counter.elapsed += now.duration_since(profile.last);
            profile.last = now;
        });
    }
}

pub(crate) fn report() {
    report_impl(false);
}

pub(crate) fn report_final() {
    report_impl(true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspended_coroutine_does_not_own_other_threads_work() {
        let now = Instant::now();
        let mut profile = Profile::new(now);
        profile.push(0, "waiter", now);
        profile.charge(now + Duration::from_millis(1));
        profile.current = 1;
        profile.push(1, "worker", now + Duration::from_millis(1));
        profile.pop(1, now + Duration::from_millis(11));
        profile.current = 0;
        profile.pop(0, now + Duration::from_millis(12));
        assert_eq!(
            profile.counters["worker"].elapsed,
            Duration::from_millis(10)
        );
        assert_eq!(profile.counters["waiter"].elapsed, Duration::from_millis(2));
    }

    #[test]
    fn nested_readback_and_swap_are_exclusive() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut profile = Profile::new(now);
        profile.push(0, "eagl.submit", at(0));
        profile.push(0, "gfx.readback", at(1));
        profile.push(0, "gfx.readback-finish", at(2));
        profile.pop(0, at(7));
        profile.pop(0, at(9));
        profile.push(0, "gfx.swap", at(10));
        profile.pop(0, at(16));
        profile.pop(0, at(17));
        assert_eq!(profile.counters["eagl.submit"].elapsed, Duration::from_millis(3));
        assert_eq!(profile.counters["gfx.readback"].elapsed, Duration::from_millis(3));
        assert_eq!(profile.counters["gfx.readback-finish"].elapsed, Duration::from_millis(5));
        assert_eq!(profile.counters["gfx.swap"].elapsed, Duration::from_millis(6));
        assert_eq!(profile.counters.values().map(|c| c.elapsed).sum::<Duration>(), Duration::from_millis(17));
    }

    #[test]
    fn cadence_survives_report_boundaries() {
        let now = Instant::now();
        let mut tracker = FrameTracker::default();
        for elapsed in [0, 10, 30, 70] {
            tracker.record(now + Duration::from_millis(elapsed));
        }
        let mut window = std::mem::take(&mut tracker.window);
        window.samples.sort_unstable();
        assert_eq!(window.frames, 4);
        assert_eq!(window.samples.len(), 3);
        assert_eq!(window.percentile(50), Duration::from_millis(20));
        assert_eq!(window.percentile(95), Duration::from_millis(40));
        assert_eq!(window.over_33, 1);
        assert_eq!(window.over_50, 0);
        tracker.record(now + Duration::from_millis(100));
        assert_eq!(tracker.window.frames, 1);
        assert_eq!(tracker.window.samples, vec![Duration::from_millis(30)]);
    }

    #[test]
    fn report_partitions_elapsed_time_without_double_charging() {
        let now = Instant::now();
        let mut profile = Profile::new(now);
        profile.push(0, "guest.cpu", now);
        profile.pop(0, now + Duration::from_millis(500));
        assert!(profile.take_report(now + Duration::from_secs(1), false).is_none());
        let snapshot = profile.take_report(now + REPORT_INTERVAL, false).unwrap();
        assert_eq!(snapshot.counters.iter().map(|(_, c)| c.elapsed).sum::<Duration>(), REPORT_INTERVAL);
        assert!(profile.counters.is_empty());
    }

    #[test]
    fn new_session_discards_previous_state() {
        let session = begin_session(true);
        assert!(enabled());
        note_guest_submit();
        assert_eq!(with_profile(|p, _| p.guest_frames.window.frames), 1);
        drop(session);
        assert!(PROFILE.with(|p| p.borrow().is_none()));
        let _session = begin_session(true);
        assert_eq!(with_profile(|p, _| p.guest_frames.window.frames), 0);
    }

    #[test]
    fn timing_counters_distinguish_polls_capped_waits_and_late_timers() {
        let now = Instant::now();
        let mut profile = Profile::new(now);
        let t = &mut profile.timing;
        t.record_cf_call(0.0);
        t.record_cf_call(0.001);
        t.record_cf_call(0.2);
        t.record_cf_wait(Duration::from_millis(16), Duration::ZERO);
        t.record_cf_wait(Duration::from_millis(3), Duration::from_millis(3));
        t.record_repeating_timer(Duration::from_millis(16), Duration::from_millis(1));
        t.record_repeating_timer(Duration::from_millis(16), Duration::from_millis(18));
        t.record_repeating_timer(Duration::from_secs(1), Duration::from_millis(100));
        assert_eq!((t.cf_calls, t.cf_zero, t.cf_short), (3, 1, 1));
        assert_eq!((t.cf_waits, t.cf_capped_waits), (2, 1));
        assert_eq!(t.cf_requested_wait - t.cf_actual_requested_wait, Duration::from_millis(16));
        assert_eq!((t.fast_timer_fires, t.fast_timer_late, t.fast_timer_missed), (2, 1, 1));
        assert_eq!(t.fast_timer_max_late, Duration::from_millis(18));
        let snapshot = profile.take_report(now + REPORT_INTERVAL, false).unwrap();
        assert_eq!(snapshot.timing.cf_calls, 3);
        assert_eq!(profile.timing.cf_calls, 0);
    }

    #[test]
    fn gl_symbol_classification() {
        assert!(group("_glDrawArrays") == Group::GlHle);
        assert!(group("glBindTexture") == Group::GlHle);
        assert!(group("_glob") == Group::OtherHle);
    }
}
