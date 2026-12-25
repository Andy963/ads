use std::collections::HashMap;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

pub(crate) trait ProbeCacheValue: Clone {
    fn is_ready(&self) -> bool;
    fn is_transient_error(&self) -> bool;
    fn account_email(&self) -> Option<&str>;
}

pub(crate) fn probe_emails_differ(prev: Option<&str>, next: Option<&str>) -> bool {
    match (prev, next) {
        (Some(a), Some(b)) => !a.trim().eq_ignore_ascii_case(b.trim()),
        _ => false,
    }
}

#[derive(Debug, Clone)]
struct CachedProbeEntry<T> {
    result: T,
    cached_at: Instant,
    fallback_since: Option<Instant>,
    last_error_at: Option<Instant>,
    error_backoff_window: Duration,
}

struct ProbeCacheState<T> {
    invalidation_epochs: HashMap<String, u64>,
    entries: HashMap<String, CachedProbeEntry<T>>,
}

impl<T> Default for ProbeCacheState<T> {
    fn default() -> Self {
        Self {
            invalidation_epochs: HashMap::new(),
            entries: HashMap::new(),
        }
    }
}

pub(crate) struct ProbeCache<T> {
    state: Mutex<ProbeCacheState<T>>,
    stale_ttl: Duration,
    default_error_backoff: Duration,
    explicit_error_backoff: Option<Duration>,
}

impl<T: ProbeCacheValue> ProbeCache<T> {
    pub(crate) fn new(default_stale_ttl: Duration, default_error_backoff: Duration) -> Self {
        Self {
            state: Mutex::new(ProbeCacheState::default()),
            stale_ttl: default_stale_ttl,
            default_error_backoff,
            explicit_error_backoff: None,
        }
    }

    pub(crate) fn with_policy(stale_ttl: Duration, error_backoff: Duration) -> Self {
        Self {
            state: Mutex::new(ProbeCacheState::default()),
            stale_ttl,
            default_error_backoff: error_backoff,
            explicit_error_backoff: Some(error_backoff),
        }
    }

    fn effective_error_backoff(&self, ttl: Duration) -> Duration {
        match self.explicit_error_backoff {
            Some(explicit) => explicit.min(ttl),
            None => self.default_error_backoff.min(ttl / 4),
        }
    }

    pub(crate) async fn cached_at(&self, cache_key: &str, now: Instant) -> Option<T> {
        let state = self.state.lock().await;
        let entry = state.entries.get(cache_key)?;
        if let Some(fallback_since) = entry.fallback_since
            && (self.stale_ttl.is_zero()
                || now.saturating_duration_since(fallback_since) >= self.stale_ttl)
        {
            return None;
        }
        if entry.result.is_transient_error()
            && entry.last_error_at.is_some_and(|at| {
                entry.error_backoff_window.is_zero()
                    || now.saturating_duration_since(at) >= entry.error_backoff_window
            })
        {
            return None;
        }
        Some(entry.result.clone())
    }

    pub(crate) async fn invalidate(&self, cache_key: &str) {
        let mut state = self.state.lock().await;
        let epoch = state
            .invalidation_epochs
            .entry(cache_key.to_string())
            .or_insert(0);
        *epoch = epoch.wrapping_add(1);
        state.entries.remove(cache_key);
    }

    pub(crate) async fn has_ready_account_email(&self, cache_key: &str) -> bool {
        let state = self.state.lock().await;
        state
            .entries
            .get(cache_key)
            .is_some_and(|entry| entry.result.is_ready() && entry.result.account_email().is_some())
    }

    pub(crate) async fn lookup_cached_or_epoch(
        &self,
        cache_key: &str,
        ttl: Duration,
        now: Instant,
        disk_account_email: Option<&str>,
    ) -> Result<T, u64> {
        let caller_backoff = self.effective_error_backoff(ttl);
        let state = self.state.lock().await;
        if let Some(entry) = state.entries.get(cache_key) {
            if let Some(fallback_since) = entry.fallback_since {
                let within_fallback = !self.stale_ttl.is_zero()
                    && now.saturating_duration_since(fallback_since) < self.stale_ttl;
                let account_switched =
                    probe_emails_differ(entry.result.account_email(), disk_account_email);
                let effective_backoff = entry.error_backoff_window.min(caller_backoff);
                if within_fallback
                    && !account_switched
                    && !effective_backoff.is_zero()
                    && entry
                        .last_error_at
                        .is_some_and(|at| now.saturating_duration_since(at) < effective_backoff)
                {
                    return Ok(entry.result.clone());
                }
            } else if entry.result.is_transient_error() {
                let effective_backoff = entry.error_backoff_window.min(caller_backoff);
                if !effective_backoff.is_zero()
                    && entry
                        .last_error_at
                        .is_some_and(|at| now.saturating_duration_since(at) < effective_backoff)
                {
                    return Ok(entry.result.clone());
                }
            } else {
                let account_switched = entry.result.is_ready()
                    && probe_emails_differ(entry.result.account_email(), disk_account_email);
                if !account_switched
                    && !ttl.is_zero()
                    && now.saturating_duration_since(entry.cached_at) < ttl
                {
                    return Ok(entry.result.clone());
                }
            }
        }
        Err(state
            .invalidation_epochs
            .get(cache_key)
            .copied()
            .unwrap_or(0))
    }

    pub(crate) async fn commit_probe_result(
        &self,
        cache_key: &str,
        ttl: Duration,
        finished_at: Instant,
        captured_epoch: u64,
        fresh: T,
        disk_account_email: Option<&str>,
    ) -> T {
        let backoff = self.effective_error_backoff(ttl);
        let mut state = self.state.lock().await;
        let current_epoch = state
            .invalidation_epochs
            .get(cache_key)
            .copied()
            .unwrap_or(0);
        if current_epoch != captured_epoch {
            return fresh;
        }

        if fresh.is_ready() {
            state.entries.insert(
                cache_key.to_string(),
                CachedProbeEntry {
                    result: fresh.clone(),
                    cached_at: finished_at,
                    fallback_since: None,
                    last_error_at: None,
                    error_backoff_window: Duration::ZERO,
                },
            );
            return fresh;
        }

        if fresh.is_transient_error() {
            let account_switched = state.entries.get(cache_key).is_some_and(|existing| {
                probe_emails_differ(existing.result.account_email(), disk_account_email)
            });
            if !account_switched
                && !self.stale_ttl.is_zero()
                && let Some(existing) = state.entries.get_mut(cache_key)
                && existing.result.is_ready()
            {
                let fallback_start = existing.fallback_since.unwrap_or(finished_at);
                if finished_at.saturating_duration_since(fallback_start) < self.stale_ttl {
                    existing.fallback_since = Some(fallback_start);
                    existing.last_error_at = Some(finished_at);
                    existing.error_backoff_window = backoff;
                    return existing.result.clone();
                }
            }
            if backoff.is_zero() {
                state.entries.remove(cache_key);
            } else {
                state.entries.insert(
                    cache_key.to_string(),
                    CachedProbeEntry {
                        result: fresh.clone(),
                        cached_at: finished_at,
                        fallback_since: None,
                        last_error_at: Some(finished_at),
                        error_backoff_window: backoff,
                    },
                );
            }
            return fresh;
        }

        // Deterministic failures immediately replace any retained Ready snapshot.
        state.entries.insert(
            cache_key.to_string(),
            CachedProbeEntry {
                result: fresh.clone(),
                cached_at: finished_at,
                fallback_since: None,
                last_error_at: None,
                error_backoff_window: Duration::ZERO,
            },
        );
        fresh
    }
}
