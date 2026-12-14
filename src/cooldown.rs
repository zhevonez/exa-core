use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{PoisonError, RwLock};
use std::time::{Duration, Instant};

/// Потокобезопасная таблица кулдаунов (для `ExaUuid`, `(ExaUuid, u32)` и др.).
#[derive(Debug)]
pub struct CooldownMap<K> {
    entries: RwLock<HashMap<K, Instant>>,
    auto_purge_threshold: usize,
}

impl<K> Default for CooldownMap<K>
where
    K: Eq + Hash,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K> CooldownMap<K>
where
    K: Eq + Hash,
{
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            auto_purge_threshold: 512,
        }
    }

    /// Проверяет кулдаун по ключу. Если кулдаун прошёл (или не задан),
    /// устанавливает новый на `duration` и возвращает `Ok(())`.
    /// Иначе возвращает `Err(оставшееся_время)`.
    pub fn check_and_set(&self, key: K, duration: Duration) -> core::result::Result<(), Duration> {
        if duration.is_zero() {
            return Ok(());
        }

        let now = Instant::now();
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(&expires_at) = map.get(&key)
            && expires_at > now
        {
            return Err(expires_at.saturating_duration_since(now));
        }

        if map.len() >= self.auto_purge_threshold {
            map.retain(|_, &mut exp| exp > now);
        }

        map.insert(key, now + duration);
        Ok(())
    }

    /// Возвращает оставшееся время кулдауна, если он ещё активен.
    #[must_use]
    pub fn remaining(&self, key: &K) -> Option<Duration> {
        let now = Instant::now();
        let map = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let &expires_at = map.get(key)?;
        if expires_at > now {
            Some(expires_at.saturating_duration_since(now))
        } else {
            None
        }
    }

    /// Принудительно устанавливает кулдаун.
    pub fn set(&self, key: K, duration: Duration) {
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        map.insert(key, Instant::now() + duration);
    }

    /// Снимает кулдаун с ключа.
    pub fn clear(&self, key: &K) -> bool {
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        map.remove(key).is_some()
    }

    /// Удаляет все истёкшие записи и возвращает количество удалённых.
    pub fn purge_expired(&self) -> usize {
        let now = Instant::now();
        let mut map = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let before = map.len();
        map.retain(|_, &mut exp| exp > now);
        before.saturating_sub(map.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_and_set_blocks_until_cleared() {
        let cd = CooldownMap::new();
        assert!(cd.check_and_set(1u64, Duration::from_secs(10)).is_ok());
        let err = cd.check_and_set(1u64, Duration::from_secs(10));
        assert!(err.is_err());
        assert!(cd.remaining(&1u64).is_some());

        assert!(cd.clear(&1u64));
        assert!(cd.remaining(&1u64).is_none());
        assert!(cd.check_and_set(1u64, Duration::from_secs(10)).is_ok());
    }
}