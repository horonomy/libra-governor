//! Capped exponential backoff with jitter (ADR-0028 D6/D9).

use std::time::Duration;

/// First retry delay.
pub const BACKOFF_BASE: Duration = Duration::from_secs(5);
/// Ceiling, also applied to a server `Retry-After`.
pub const BACKOFF_CAP: Duration = Duration::from_secs(15 * 60);

/// Delay before the next attempt after `consecutive_failures` failures in a
/// row (1 = the first failure). `jitter` is uniform in `[0, 1)`; the delay is
/// scaled into `[0.5, 1.0]` of the computed value. A `Retry-After` is
/// honoured when longer, and the result never exceeds [`BACKOFF_CAP`].
pub fn backoff_delay(
    consecutive_failures: u32,
    jitter: f64,
    retry_after: Option<Duration>,
) -> Duration {
    let exponent = consecutive_failures.saturating_sub(1).min(20);
    let raw = BACKOFF_BASE
        .saturating_mul(1u32 << exponent)
        .min(BACKOFF_CAP);
    let jitter = if jitter.is_finite() {
        jitter.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let jittered = raw.mul_f64(0.5 + 0.5 * jitter);
    retry_after
        .map_or(jittered, |r| jittered.max(r))
        .min(BACKOFF_CAP)
}

/// A uniform value in `[0, 1)` from the OS-backed UUID generator, so the
/// crate needs no separate RNG dependency.
pub fn jitter_unit() -> f64 {
    let bits = (uuid::Uuid::new_v4().as_u128() >> 75) as u64; // 53 bits
    bits as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_doubles_from_the_base_and_stops_at_the_cap() {
        let at = |n| backoff_delay(n, 1.0, None);
        assert_eq!(at(1), Duration::from_secs(5));
        assert_eq!(at(2), Duration::from_secs(10));
        assert_eq!(at(3), Duration::from_secs(20));
        assert_eq!(at(8), Duration::from_secs(640));
        assert_eq!(at(9), BACKOFF_CAP);
        assert_eq!(at(10_000), BACKOFF_CAP);
        assert_eq!(at(0), Duration::from_secs(5));
    }

    #[test]
    fn jitter_scales_into_the_upper_half() {
        assert_eq!(backoff_delay(1, 0.0, None), Duration::from_millis(2500));
        assert_eq!(backoff_delay(1, 1.0, None), Duration::from_secs(5));
        assert_eq!(
            backoff_delay(1, f64::NAN, None),
            Duration::from_millis(2500)
        );
        assert_eq!(backoff_delay(1, 7.0, None), Duration::from_secs(5));
    }

    #[test]
    fn retry_after_is_honoured_but_clamped_to_the_ceiling() {
        let long = Duration::from_secs(60);
        assert_eq!(backoff_delay(1, 1.0, Some(long)), long);
        assert_eq!(
            backoff_delay(1, 1.0, Some(Duration::from_secs(86_400))),
            BACKOFF_CAP
        );
        assert_eq!(
            backoff_delay(3, 1.0, Some(Duration::from_secs(1))),
            Duration::from_secs(20)
        );
    }

    #[test]
    fn jitter_unit_is_in_range() {
        for _ in 0..1000 {
            let j = jitter_unit();
            assert!((0.0..1.0).contains(&j));
        }
    }
}
