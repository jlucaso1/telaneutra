//! Circuit breaker: a dead or hostile addon stops costing a timeout on
//! every screen.
//!
//! State machine, driven by an explicit `now` so it is testable without
//! sleeping:
//!
//! ```text
//! Closed ──threshold consecutive failures──▶ Open
//!   ▲                                          │ cooldown elapses
//!   │ probe succeeds                           ▼
//!   └────────────── HalfOpen (one probe) ◀─────┘
//!                      │ probe fails: back to Open, cooldown doubles
//! ```
//!
//! Neutral outcomes (4xx, client-side mistakes) neither trip nor reset the
//! breaker; a probe ending neutrally frees the probe slot and stays
//! half-open.

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakerConfig {
    /// Consecutive failures that open the breaker. `0` disables it.
    pub failure_threshold: u32,
    /// First open duration; doubles on each failed probe.
    pub cooldown: Duration,
    /// Cap for the doubled cooldown.
    pub max_cooldown: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        BreakerConfig {
            failure_threshold: 5,
            cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(300),
        }
    }
}

/// Observable breaker state, for UI/status reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    Closed { consecutive_failures: u32 },
    Open { retry_after: Duration },
    HalfOpen,
}

/// Permission to make one request. Must be reported back via
/// [`CircuitBreaker::record`]; the half-open probe slot is held until then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permit {
    Normal,
    Probe,
}

/// How a permitted request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failure,
    /// Neither proves nor disproves addon health (see
    /// `Error::counts_toward_breaker`).
    Neutral,
}

#[derive(Debug)]
enum Inner {
    Closed {
        consecutive_failures: u32,
    },
    Open {
        until: Instant,
        cooldown: Duration,
    },
    HalfOpen {
        probe_in_flight: bool,
        cooldown: Duration,
    },
}

#[derive(Debug)]
pub struct CircuitBreaker {
    config: BreakerConfig,
    inner: Mutex<Inner>,
}

impl CircuitBreaker {
    pub fn new(config: BreakerConfig) -> Self {
        CircuitBreaker {
            config,
            inner: Mutex::new(Inner::Closed {
                consecutive_failures: 0,
            }),
        }
    }

    /// Ask permission for one request. `Err(retry_after)` when open, or when
    /// a half-open probe is already in flight.
    pub fn try_acquire(&self, now: Instant) -> Result<Permit, Duration> {
        if self.config.failure_threshold == 0 {
            return Ok(Permit::Normal);
        }
        let mut inner = self.lock();
        match &mut *inner {
            Inner::Closed { .. } => Ok(Permit::Normal),
            Inner::Open { until, cooldown } => {
                if now >= *until {
                    let cooldown = *cooldown;
                    *inner = Inner::HalfOpen {
                        probe_in_flight: true,
                        cooldown,
                    };
                    Ok(Permit::Probe)
                } else {
                    Err(until.duration_since(now))
                }
            }
            Inner::HalfOpen {
                probe_in_flight, ..
            } => {
                if *probe_in_flight {
                    // A probe is already deciding; callers wait one cooldown
                    // at most before the state resolves.
                    Err(self.config.cooldown)
                } else {
                    *probe_in_flight = true;
                    Ok(Permit::Probe)
                }
            }
        }
    }

    /// Report how a permitted request ended.
    pub fn record(&self, permit: Permit, outcome: Outcome, now: Instant) {
        if self.config.failure_threshold == 0 {
            return;
        }
        let mut inner = self.lock();
        match (permit, outcome) {
            (_, Outcome::Success) => {
                *inner = Inner::Closed {
                    consecutive_failures: 0,
                };
            }
            (Permit::Probe, Outcome::Failure) => {
                let cooldown = match &*inner {
                    Inner::HalfOpen { cooldown, .. } | Inner::Open { cooldown, .. } => {
                        (*cooldown * 2).min(self.config.max_cooldown)
                    }
                    Inner::Closed { .. } => self.config.cooldown,
                };
                *inner = Inner::Open {
                    until: now + cooldown,
                    cooldown,
                };
            }
            (Permit::Probe, Outcome::Neutral) => {
                if let Inner::HalfOpen {
                    probe_in_flight, ..
                } = &mut *inner
                {
                    *probe_in_flight = false;
                }
            }
            (Permit::Normal, Outcome::Failure) => {
                if let Inner::Closed {
                    consecutive_failures,
                } = &mut *inner
                {
                    *consecutive_failures += 1;
                    if *consecutive_failures >= self.config.failure_threshold {
                        *inner = Inner::Open {
                            until: now + self.config.cooldown,
                            cooldown: self.config.cooldown,
                        };
                    }
                }
                // A normal request finishing after the breaker already
                // opened (concurrent failures) does not extend the cooldown.
            }
            (Permit::Normal, Outcome::Neutral) => {}
        }
    }

    pub fn state(&self, now: Instant) -> BreakerState {
        match &*self.lock() {
            Inner::Closed {
                consecutive_failures,
            } => BreakerState::Closed {
                consecutive_failures: *consecutive_failures,
            },
            Inner::Open { until, .. } => {
                if now >= *until {
                    BreakerState::HalfOpen
                } else {
                    BreakerState::Open {
                        retry_after: until.duration_since(now),
                    }
                }
            }
            Inner::HalfOpen { .. } => BreakerState::HalfOpen,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A poisoned lock means another thread panicked while recording; the
        // state is a plain enum and remains usable.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(BreakerConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breaker() -> CircuitBreaker {
        CircuitBreaker::new(BreakerConfig {
            failure_threshold: 3,
            cooldown: Duration::from_secs(10),
            max_cooldown: Duration::from_secs(25),
        })
    }

    fn fail(b: &CircuitBreaker, now: Instant) {
        let permit = b.try_acquire(now).unwrap();
        b.record(permit, Outcome::Failure, now);
    }

    #[test]
    fn opens_after_threshold_and_recovers_via_probe() {
        let b = breaker();
        let t0 = Instant::now();
        fail(&b, t0);
        fail(&b, t0);
        assert_eq!(
            b.state(t0),
            BreakerState::Closed {
                consecutive_failures: 2
            }
        );
        // Success resets the streak.
        let permit = b.try_acquire(t0).unwrap();
        b.record(permit, Outcome::Success, t0);
        fail(&b, t0);
        fail(&b, t0);
        fail(&b, t0);
        assert_eq!(
            b.try_acquire(t0),
            Err(Duration::from_secs(10)),
            "open breaker refuses"
        );
        // Cooldown elapsed: exactly one probe.
        let t1 = t0 + Duration::from_secs(10);
        let probe = b.try_acquire(t1).unwrap();
        assert_eq!(probe, Permit::Probe);
        assert!(b.try_acquire(t1).is_err(), "second probe refused");
        b.record(probe, Outcome::Success, t1);
        assert_eq!(
            b.state(t1),
            BreakerState::Closed {
                consecutive_failures: 0
            }
        );
    }

    #[test]
    fn failed_probe_reopens_with_doubled_capped_cooldown() {
        let b = breaker();
        let t0 = Instant::now();
        for _ in 0..3 {
            fail(&b, t0);
        }
        let t1 = t0 + Duration::from_secs(10);
        let probe = b.try_acquire(t1).unwrap();
        b.record(probe, Outcome::Failure, t1);
        assert_eq!(b.try_acquire(t1), Err(Duration::from_secs(20)));
        let t2 = t1 + Duration::from_secs(20);
        let probe = b.try_acquire(t2).unwrap();
        b.record(probe, Outcome::Failure, t2);
        assert_eq!(
            b.try_acquire(t2),
            Err(Duration::from_secs(25)),
            "cooldown capped at max"
        );
    }

    #[test]
    fn neutral_probe_frees_slot_without_closing() {
        let b = breaker();
        let t0 = Instant::now();
        for _ in 0..3 {
            fail(&b, t0);
        }
        let t1 = t0 + Duration::from_secs(10);
        let probe = b.try_acquire(t1).unwrap();
        b.record(probe, Outcome::Neutral, t1);
        assert_eq!(b.state(t1), BreakerState::HalfOpen);
        assert_eq!(b.try_acquire(t1).unwrap(), Permit::Probe);
    }

    #[test]
    fn zero_threshold_disables() {
        let b = CircuitBreaker::new(BreakerConfig {
            failure_threshold: 0,
            ..BreakerConfig::default()
        });
        let t0 = Instant::now();
        for _ in 0..10 {
            fail(&b, t0);
        }
        assert!(b.try_acquire(t0).is_ok());
    }
}
