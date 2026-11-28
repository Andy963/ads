use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_BASE_LOCKOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_MAX_ENTRIES: usize = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockState {
    pub locked: bool,
    pub retry_after: Duration,
}

#[derive(Debug)]
struct AttemptRecord {
    failures: u32,
    in_flight: u32,
    lock_level: u32,
    locked_until: Option<Instant>,
}

pub struct LoginRateLimiter {
    max_attempts: u32,
    base_lockout: Duration,
    max_lockout: Duration,
    max_entries: usize,
    records: HashMap<String, AttemptRecord>,
}

impl LoginRateLimiter {
    pub fn new(max_attempts: u32, base_lockout: Duration) -> Self {
        let base_lockout = base_lockout.max(Duration::from_secs(1));
        Self {
            max_attempts: max_attempts.max(1),
            base_lockout,
            max_lockout: base_lockout.saturating_mul(12),
            max_entries: DEFAULT_MAX_ENTRIES,
            records: HashMap::new(),
        }
    }

    fn lockout_duration_for_level(
        base_lockout: Duration,
        max_lockout: Duration,
        lock_level: u32,
    ) -> Duration {
        let multiplier = 1_u32 << lock_level.min(20);
        base_lockout.saturating_mul(multiplier).min(max_lockout)
    }

    pub fn check(&self, keys: &[String]) -> LockState {
        let now = Instant::now();
        let retry_after = keys
            .iter()
            .filter(|key| !key.trim().is_empty())
            .filter_map(|key| self.records.get(key))
            .filter_map(|record| record.locked_until)
            .map(|locked_until| locked_until.saturating_duration_since(now))
            .max()
            .unwrap_or_default();

        LockState {
            locked: !retry_after.is_zero(),
            retry_after,
        }
    }

    /// Atomically checks lockout state and reserves an in-flight attempt slot
    /// before entering expensive password verification so concurrent bursts
    /// cannot bypass `max_attempts`.
    pub fn try_reserve(&mut self, keys: &[String]) -> LockState {
        let now = Instant::now();
        let existing_lock = self.check(keys);
        if existing_lock.locked {
            return existing_lock;
        }

        let mut saturated_retry: Option<Duration> = None;
        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            if let Some(record) = self.records.get_mut(key) {
                if record
                    .locked_until
                    .is_some_and(|locked_until| locked_until <= now)
                {
                    record.locked_until = None;
                }
                if record.failures.saturating_add(record.in_flight) >= self.max_attempts {
                    let retry = Self::lockout_duration_for_level(
                        self.base_lockout,
                        self.max_lockout,
                        record.lock_level,
                    );
                    saturated_retry = Some(
                        saturated_retry
                            .map_or(retry, |current| current.max(retry)),
                    );
                }
            }
        }
        if let Some(retry_after) = saturated_retry {
            return LockState {
                locked: true,
                retry_after,
            };
        }

        self.prune_if_needed(now);
        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let record = self
                .records
                .entry(key.to_string())
                .or_insert(AttemptRecord {
                    failures: 0,
                    in_flight: 0,
                    lock_level: 0,
                    locked_until: None,
                });
            record.in_flight = record.in_flight.saturating_add(1);
        }

        LockState {
            locked: false,
            retry_after: Duration::ZERO,
        }
    }

    pub fn complete_failure(&mut self, keys: &[String]) {
        self.decrement_in_flight(keys);
        self.record_failure(keys);
    }

    pub fn complete_success(&mut self, keys: &[String]) {
        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let remove = if let Some(record) = self.records.get_mut(key) {
                record.in_flight = record.in_flight.saturating_sub(1);
                record.failures = 0;
                record.lock_level = 0;
                record.locked_until = None;
                record.in_flight == 0
            } else {
                false
            };
            if remove {
                self.records.remove(key);
            }
        }
    }

    pub fn release_reservation(&mut self, keys: &[String]) {
        let now = Instant::now();
        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let remove = if let Some(record) = self.records.get_mut(key) {
                record.in_flight = record.in_flight.saturating_sub(1);
                record.in_flight == 0
                    && record.failures == 0
                    && record.lock_level == 0
                    && !record
                        .locked_until
                        .is_some_and(|locked_until| locked_until > now)
            } else {
                false
            };
            if remove {
                self.records.remove(key);
            }
        }
    }

    fn decrement_in_flight(&mut self, keys: &[String]) {
        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            if let Some(record) = self.records.get_mut(key) {
                record.in_flight = record.in_flight.saturating_sub(1);
            }
        }
    }

    pub fn record_failure(&mut self, keys: &[String]) {
        let now = Instant::now();
        self.prune_if_needed(now);

        for key in keys {
            let key = key.trim();
            if key.is_empty() {
                continue;
            }

            let record = self
                .records
                .entry(key.to_string())
                .or_insert(AttemptRecord {
                    failures: 0,
                    in_flight: 0,
                    lock_level: 0,
                    locked_until: None,
                });
            if record
                .locked_until
                .is_some_and(|locked_until| locked_until > now)
            {
                continue;
            }

            record.failures += 1;
            if record.failures >= self.max_attempts {
                let duration = Self::lockout_duration_for_level(
                    self.base_lockout,
                    self.max_lockout,
                    record.lock_level,
                );
                record.locked_until = now.checked_add(duration);
                record.lock_level += 1;
                record.failures = 0;
            }
        }
    }

    pub fn record_success(&mut self, keys: &[String]) {
        for key in keys {
            self.records.remove(key.trim());
        }
    }

    fn prune_if_needed(&mut self, now: Instant) {
        if self.records.len() < self.max_entries {
            return;
        }
        self.records.retain(|_, record| {
            record.in_flight > 0
                || record
                    .locked_until
                    .is_some_and(|locked_until| locked_until > now)
        });
    }
}

pub fn build_login_rate_limit_keys(username: &str, ip: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    let normalized_username = username.trim().to_lowercase();
    if !normalized_username.is_empty() {
        keys.push(format!("u:{normalized_username}"));
    }
    if let Some(ip) = ip.map(str::trim).filter(|value| !value.is_empty()) {
        keys.push(format!("ip:{ip}"));
    }
    keys
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{LoginRateLimiter, build_login_rate_limit_keys};

    #[test]
    fn locks_after_configured_failures() {
        let mut limiter = LoginRateLimiter::new(2, Duration::from_secs(1));
        let keys = build_login_rate_limit_keys("ADMIN", Some("127.0.0.1"));
        assert!(!limiter.check(&keys).locked);
        limiter.record_failure(&keys);
        assert!(!limiter.check(&keys).locked);
        limiter.record_failure(&keys);
        assert!(limiter.check(&keys).locked);
    }
}
