/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Pure helpers for opt-in run-loop and compositor pacing.
use std::time::{Duration, Instant};

/// A finite CFRunLoopRunInMode deadline is in guest-clock seconds. A missing
/// deadline here means a zero-duration poll, not an unrestricted NSRunLoop.
pub(crate) fn bounded_cf_wait(
    ordinary: Duration,
    remaining_guest_seconds: Option<f64>,
    guest_speed: f64,
) -> Duration {
    let Some(remaining) = remaining_guest_seconds else {
        return Duration::ZERO;
    };
    if remaining <= 0.0 {
        return Duration::ZERO;
    }
    if !guest_speed.is_finite() || guest_speed <= 0.0 || remaining.is_nan() {
        return ordinary;
    }
    let seconds = (remaining / guest_speed).min(ordinary.as_secs_f64());
    ordinary.min(Duration::from_secs_f64(seconds))
}

/// Prevent a periodic refresh just after a completed forced composition.
/// This never affects the deadline of a new forced frame.
pub(crate) fn coalesced_deadline(
    next: Instant,
    completed: Instant,
    interval: Duration,
) -> Instant {
    next.max(completed.checked_add(interval).unwrap_or(next))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cf_poll_and_expired_deadline_do_not_sleep() {
        let normal = Duration::from_millis(16);
        assert_eq!(bounded_cf_wait(normal, None, 1.0), Duration::ZERO);
        assert_eq!(bounded_cf_wait(normal, Some(-0.001), 1.0), Duration::ZERO);
        assert_eq!(bounded_cf_wait(normal, Some(0.0), 1.0), Duration::ZERO);
    }
    #[test]
    fn short_cf_wait_is_limited_and_accounts_for_guest_speed() {
        let normal = Duration::from_millis(16);
        assert_eq!(bounded_cf_wait(normal, Some(0.004), 1.0), Duration::from_millis(4));
        assert_eq!(bounded_cf_wait(normal, Some(0.004), 2.0), Duration::from_millis(2));
        assert_eq!(bounded_cf_wait(normal, Some(0.5), 1.0), normal);
        assert_eq!(bounded_cf_wait(Duration::from_millis(1), Some(0.004), 1.0), Duration::from_millis(1));
    }
    #[test]
    fn invalid_or_unbounded_values_keep_the_normal_wait() {
        let normal = Duration::from_millis(16);
        assert_eq!(bounded_cf_wait(normal, Some(f64::NAN), 1.0), normal);
        assert_eq!(bounded_cf_wait(normal, Some(f64::INFINITY), 1.0), normal);
        assert_eq!(bounded_cf_wait(normal, Some(0.001), 0.0), normal);
    }
    #[test]
    fn periodic_composition_waits_one_interval_after_a_forced_frame() {
        let now = Instant::now();
        let short = now + Duration::from_millis(1);
        let interval = Duration::from_millis(16);
        assert_eq!(coalesced_deadline(short, now, interval), now + interval);
        let later = now + Duration::from_millis(20);
        assert_eq!(coalesced_deadline(later, now, interval), later);
    }
}
