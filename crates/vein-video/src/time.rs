//! Media time: signed nanosecond timestamps, deltas and rationals.
//!
//! `Timestamp` (media timeline), `MonotonicInstant` (host clock) and
//! `TimeDelta` are distinct types so the two clocks cannot be mixed up.

use std::fmt;
use std::ops::{Add, Neg, Sub};

/// A point on the media timeline, in nanoseconds from stream start.
/// Negative values are legal (pre-roll / edit lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(i64);

impl Timestamp {
    /// The zero point of the media timeline.
    pub const ZERO: Self = Self(0);

    /// Build from nanoseconds.
    pub const fn from_nanos(ns: i64) -> Self {
        Self(ns)
    }

    /// Build from microseconds (saturating).
    pub const fn from_micros(us: i64) -> Self {
        Self(us.saturating_mul(1_000))
    }

    /// Build from milliseconds (saturating).
    pub const fn from_millis(ms: i64) -> Self {
        Self(ms.saturating_mul(1_000_000))
    }

    /// Build from seconds (saturating).
    pub const fn from_secs(s: i64) -> Self {
        Self(s.saturating_mul(1_000_000_000))
    }

    /// Nanoseconds since stream start.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    /// Whole milliseconds (truncating toward zero).
    pub const fn as_millis(self) -> i64 {
        self.0 / 1_000_000
    }

    /// Seconds as `f64`, for display only.
    pub fn as_secs_f64(self) -> f64 {
        self.0 as f64 / 1e9
    }

    /// Checked addition of a delta.
    pub const fn checked_add(self, delta: TimeDelta) -> Option<Self> {
        match self.0.checked_add(delta.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    /// Saturating addition of a delta.
    pub const fn saturating_add(self, delta: TimeDelta) -> Self {
        Self(self.0.saturating_add(delta.0))
    }
}

impl Add<TimeDelta> for Timestamp {
    type Output = Self;
    fn add(self, rhs: TimeDelta) -> Self {
        self.saturating_add(rhs)
    }
}

impl Sub<TimeDelta> for Timestamp {
    type Output = Self;
    fn sub(self, rhs: TimeDelta) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl Sub<Timestamp> for Timestamp {
    type Output = TimeDelta;
    fn sub(self, rhs: Timestamp) -> TimeDelta {
        TimeDelta(self.0.saturating_sub(rhs.0))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3}s", self.as_secs_f64())
    }
}

/// A signed duration on the media timeline, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TimeDelta(i64);

impl TimeDelta {
    /// Zero duration.
    pub const ZERO: Self = Self(0);

    /// Build from nanoseconds.
    pub const fn from_nanos(ns: i64) -> Self {
        Self(ns)
    }

    /// Build from microseconds (saturating).
    pub const fn from_micros(us: i64) -> Self {
        Self(us.saturating_mul(1_000))
    }

    /// Build from milliseconds (saturating).
    pub const fn from_millis(ms: i64) -> Self {
        Self(ms.saturating_mul(1_000_000))
    }

    /// Build from seconds (saturating).
    pub const fn from_secs(s: i64) -> Self {
        Self(s.saturating_mul(1_000_000_000))
    }

    /// Duration in nanoseconds.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    /// Absolute value (saturating at `i64::MIN`).
    pub const fn abs(self) -> Self {
        Self(self.0.saturating_abs())
    }

    /// True when negative.
    pub const fn is_negative(self) -> bool {
        self.0 < 0
    }

    /// Scale by a rational factor, e.g. a playback rate. Saturating.
    pub fn scale(self, factor: Rational) -> Self {
        let v = self.0 as i128 * factor.num as i128 / factor.den as i128;
        Self(v.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }
}

impl Add for TimeDelta {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

impl Sub for TimeDelta {
    type Output = Self;
    fn sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }
}

impl Neg for TimeDelta {
    type Output = Self;
    fn neg(self) -> Self {
        Self(self.0.saturating_neg())
    }
}

/// A point on the host monotonic clock, in nanoseconds. The epoch is the
/// caller's; only differences are meaningful.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct MonotonicInstant(i64);

impl MonotonicInstant {
    /// Build from nanoseconds on the caller's monotonic clock.
    pub const fn from_nanos(ns: i64) -> Self {
        Self(ns)
    }

    /// Nanoseconds on the caller's monotonic clock.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }
}

impl Sub<MonotonicInstant> for MonotonicInstant {
    type Output = TimeDelta;
    fn sub(self, rhs: MonotonicInstant) -> TimeDelta {
        TimeDelta(self.0.saturating_sub(rhs.0))
    }
}

impl Add<TimeDelta> for MonotonicInstant {
    type Output = Self;
    fn add(self, rhs: TimeDelta) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }
}

/// A positive rational, kept reduced. Used for frame rates and aspect
/// ratios where float drift would accumulate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rational {
    num: u32,
    den: u32,
}

impl Rational {
    /// Build and reduce. `None` when `den == 0`.
    pub const fn new(num: u32, den: u32) -> Option<Self> {
        if den == 0 {
            return None;
        }
        let g = gcd(num, den);
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    /// Numerator of the reduced fraction.
    pub const fn num(self) -> u32 {
        self.num
    }

    /// Denominator of the reduced fraction.
    pub const fn den(self) -> u32 {
        self.den
    }

    /// Value as `f64`, for display and scoring only.
    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// The reciprocal, or `None` for zero.
    pub const fn reciprocal(self) -> Option<Self> {
        Self::new(self.den, self.num)
    }
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    if a == 0 { 1 } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_arithmetic() {
        let a = Timestamp::from_millis(1500);
        let b = Timestamp::from_secs(1);
        assert_eq!(a - b, TimeDelta::from_millis(500));
        assert_eq!(b + TimeDelta::from_millis(500), a);
        assert_eq!(a.as_millis(), 1500);
        assert!(
            Timestamp::from_nanos(i64::MAX)
                .checked_add(TimeDelta::from_nanos(1))
                .is_none()
        );
    }

    #[test]
    fn rational_reduces() {
        let r = Rational::new(60000, 1001).expect("valid");
        assert_eq!((r.num(), r.den()), (60000, 1001));
        let r = Rational::new(48, 2).expect("valid");
        assert_eq!((r.num(), r.den()), (24, 1));
        assert!(Rational::new(1, 0).is_none());
        assert_eq!(
            TimeDelta::from_secs(1).scale(Rational::new(1, 2).expect("valid")),
            TimeDelta::from_millis(500)
        );
    }
}
