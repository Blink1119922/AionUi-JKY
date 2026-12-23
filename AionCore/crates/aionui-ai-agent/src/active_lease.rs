use aionui_common::{TimestampMs, now_ms};
use dashmap::DashMap;

pub const ACTIVE_LEASE_TTL_MS: TimestampMs = 90_000;

#[derive(Debug)]
pub struct ActiveLeaseRegistry {
    leases: DashMap<String, TimestampMs>,
    ttl_ms: TimestampMs,
    /// Short leaf sync mutex (`B11`) serializing lease writes (`renew` / `renew_many`)
    /// against single-chat `kill_if_still_idle` and whole-team `try_stop_if_idle_with`
    /// atomic stop seals. Never acquired by `active_until` or across `.await`.
    admission_lock: std::sync::Mutex<()>,
}

impl ActiveLeaseRegistry {
    pub fn new() -> Self {
        Self::with_ttl_ms(ACTIVE_LEASE_TTL_MS)
    }

    pub fn with_ttl_ms(ttl_ms: TimestampMs) -> Self {
        Self {
            leases: DashMap::new(),
            ttl_ms,
            admission_lock: std::sync::Mutex::new(()),
        }
    }

    /// Acquire the short sync admission lock around an atomic idle-stop recheck +
    /// commit (`B11`), preventing a concurrent `renew` / `renew_many` from landing
    /// between reading `active_until(...) == None` and sealing the stopped/terminating
    /// state. Callers MUST NOT hold this guard across `.await`.
    pub fn lock_for_idle_recheck(&self) -> std::sync::MutexGuard<'_, ()> {
        self.admission_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn renew(&self, conversation_id: &str) -> TimestampMs {
        let _guard = self.admission_lock.lock().unwrap_or_else(|e| e.into_inner());
        let expires_at = now_ms().saturating_add(self.ttl_ms);
        self.leases.insert(conversation_id.to_owned(), expires_at);
        expires_at
    }

    pub fn renew_many<'a>(&self, conversation_ids: impl IntoIterator<Item = &'a str>) -> (usize, TimestampMs) {
        let _guard = self.admission_lock.lock().unwrap_or_else(|e| e.into_inner());
        let expires_at = now_ms().saturating_add(self.ttl_ms);
        let mut count = 0;
        for conversation_id in conversation_ids {
            self.leases.insert(conversation_id.to_owned(), expires_at);
            count += 1;
        }
        (count, expires_at)
    }

    /// Immediately remove any active foreground lease under the `B11` admission lock.
    pub fn invalidate(&self, conversation_id: &str) -> bool {
        self.invalidate_if(conversation_id, || true)
    }

    /// Recheck the target generation in `B11` lock order before removing its lease.
    pub(crate) fn invalidate_if(&self, conversation_id: &str, is_current: impl FnOnce() -> bool) -> bool {
        let _guard = self.lock_for_idle_recheck();
        is_current() && self.leases.remove(conversation_id).is_some()
    }

    pub fn active_until(&self, conversation_id: &str) -> Option<TimestampMs> {
        let now = now_ms();
        let expires_at = *self.leases.get(conversation_id)?;
        if expires_at > now {
            return Some(expires_at);
        }
        // `B11`: remove ONLY if the stored expiration is still `<= now`, then
        // re-check so a concurrent `renew` / `renew_many` is never deleted or missed!
        self.leases.remove_if(conversation_id, |_, stored| *stored <= now);
        self.leases.get(conversation_id).map(|e| *e).filter(|&exp| exp > now)
    }

    pub fn is_active(&self, conversation_id: &str) -> bool {
        self.active_until(conversation_id).is_some()
    }
}

impl Default for ActiveLeaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn renew_sets_active_lease() {
        let registry = ActiveLeaseRegistry::new();

        let expires_at = registry.renew("conv-1");

        assert_eq!(registry.active_until("conv-1"), Some(expires_at));
        assert!(registry.is_active("conv-1"));
    }

    #[test]
    fn invalidate_removes_active_lease_immediately() {
        let registry = ActiveLeaseRegistry::new();
        let expires_at = registry.renew("conv-1");

        assert_eq!(registry.active_until("conv-1"), Some(expires_at));
        assert!(registry.invalidate("conv-1"));
        assert_eq!(registry.active_until("conv-1"), None);
        assert!(!registry.is_active("conv-1"));
        assert!(!registry.invalidate("conv-1"));
    }

    #[test]
    fn renew_many_sets_all_leases_and_returns_count() {
        let registry = ActiveLeaseRegistry::new();

        let (count, expires_at) = registry.renew_many(["conv-1", "conv-2"]);

        assert_eq!(count, 2);
        assert_eq!(registry.active_until("conv-1"), Some(expires_at));
        assert_eq!(registry.active_until("conv-2"), Some(expires_at));
    }

    #[test]
    fn active_lookup_returns_none_for_missing_lease() {
        let registry = ActiveLeaseRegistry::new();

        assert_eq!(registry.active_until("missing"), None);
        assert!(!registry.is_active("missing"));
    }

    #[test]
    fn active_lookup_lazily_removes_expired_lease() {
        let registry = ActiveLeaseRegistry::with_ttl_ms(1);
        registry.renew("conv-1");

        std::thread::sleep(Duration::from_millis(5));

        assert_eq!(registry.active_until("conv-1"), None);
        assert!(!registry.leases.contains_key("conv-1"));
    }

    #[test]
    fn expired_cleanup_never_deletes_concurrently_renewed_lease() {
        let registry = ActiveLeaseRegistry::with_ttl_ms(90_000);
        let past = now_ms().saturating_sub(1_000);
        registry.leases.insert("conv-race".to_owned(), past);
        // Simulate a concurrent `renew` overwriting `past` right before conditional cleanup:
        let renewed = registry.renew("conv-race");
        registry.leases.remove_if("conv-race", |_, stored| *stored <= now_ms());
        assert_eq!(
            registry.active_until("conv-race"),
            Some(renewed),
            "conditional expiry cleanup must preserve a concurrently renewed lease (B11)"
        );
    }
}
