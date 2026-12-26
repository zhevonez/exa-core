use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use std::sync::{PoisonError, RwLock};

use crate::money::Money;

#[derive(Debug)]
struct RankedState<K> {
    scores: HashMap<K, i64>,
    ordered: BTreeSet<(Reverse<i64>, K)>,
    total_supply: i128,
}

impl<K> Default for RankedState<K> {
    fn default() -> Self {
        Self {
            scores: HashMap::new(),
            ordered: BTreeSet::new(),
            total_supply: 0,
        }
    }
}

/// Потокобезопасный in-memory рейтинг (`RankedIndex<K>`) для мгновенных топов (`/baltop`)
/// без чтения шардированных файлов с диска.
///
/// - `upsert` / `remove`: O(log N) (или O(1) no-op, если значение не изменилось).
/// - `top_n` / `top_page`: O(offset + limit) под `read()`-локом, строго отсортировано по убыванию.
/// - `score_of` / `total_supply` / `len`: O(1) под `read()`-локом.
#[derive(Debug)]
pub struct RankedIndex<K> {
    state: RwLock<RankedState<K>>,
}

impl<K> Default for RankedIndex<K>
where
    K: Copy + Eq + Hash + Ord,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K> RankedIndex<K>
where
    K: Copy + Eq + Hash + Ord,
{
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: RwLock::new(RankedState::default()),
        }
    }

    /// Создаёт индекс с предзагруженными парами `(key, score)` (удобно при старте плагина).
    #[must_use]
    pub fn from_iter_scores(iter: impl IntoIterator<Item = (K, i64)>) -> Self {
        let index = Self::new();
        index.bulk_load(iter);
        index
    }

    /// Массово загружает или обновляет записи за одну блокировку.
    pub fn bulk_load(&self, iter: impl IntoIterator<Item = (K, i64)>) {
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        for (key, score) in iter {
            upsert_inner(&mut st, key, score);
        }
    }

    /// Вставляет или обновляет счёт ключа `key`.
    /// Возвращает предыдущее значение (если ключ уже был в индексе).
    pub fn upsert(&self, key: K, score: i64) -> Option<i64> {
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        upsert_inner(&mut st, key, score)
    }

    /// Удобная обёртка для [`Money`].
    pub fn upsert_money(&self, key: K, amount: Money) -> Option<Money> {
        self.upsert(key, amount.minor()).map(Money)
    }

    /// Удаляет ключ из рейтинга.
    pub fn remove(&self, key: K) -> Option<i64> {
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let old = st.scores.remove(&key)?;
        st.ordered.remove(&(Reverse(old), key));
        st.total_supply -= i128::from(old);
        Some(old)
    }

    /// Очищает весь индекс.
    pub fn clear(&self) {
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        st.scores.clear();
        st.ordered.clear();
        st.total_supply = 0;
    }

    /// Возвращает текущий счёт ключа за O(1).
    #[must_use]
    pub fn score_of(&self, key: K) -> Option<i64> {
        let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
        st.scores.get(&key).copied()
    }

    /// Возвращает текущий баланс ключа в виде [`Money`] за O(1).
    #[must_use]
    pub fn money_of(&self, key: K) -> Option<Money> {
        self.score_of(key).map(Money)
    }

    /// Возвращает суммарный объём всех счетов в индексе за O(1) (денежная масса сервера).
    #[must_use]
    pub fn total_supply(&self) -> i128 {
        let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
        st.total_supply
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.state.read().unwrap_or_else(PoisonError::into_inner).scores.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Возвращает первые `limit` записей рейтинга по убыванию счёта.
    #[must_use]
    pub fn top_n(&self, limit: usize) -> Vec<(K, i64)> {
        if limit == 0 {
            return Vec::new();
        }
        let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
        st.ordered
            .iter()
            .take(limit)
            .map(|&(Reverse(score), key)| (key, score))
            .collect()
    }

    /// Возвращает страницу `page` (0-based) размером `per_page` и общее число записей в индексе.
    #[must_use]
    pub fn top_page(&self, page: usize, per_page: usize) -> (Vec<(K, i64)>, usize) {
        let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let total = st.scores.len();
        if per_page == 0 {
            return (Vec::new(), total);
        }
        let offset = page.saturating_mul(per_page);
        if offset >= total {
            return (Vec::new(), total);
        }
        let items = st
            .ordered
            .iter()
            .skip(offset)
            .take(per_page)
            .map(|&(Reverse(score), key)| (key, score))
            .collect();
        (items, total)
    }

    /// Возвращает 1-based позицию (`1` = лидер) и счёт ключа `key`.
    #[must_use]
    pub fn rank_of(&self, key: K) -> Option<(usize, i64)> {
        let st = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let &score = st.scores.get(&key)?;
        let before = st.ordered.range(..(Reverse(score), key)).count();
        Some((before + 1, score))
    }
}

fn upsert_inner<K: Copy + Eq + Hash + Ord>(
    st: &mut RankedState<K>,
    key: K,
    score: i64,
) -> Option<i64> {
    if let Some(&old) = st.scores.get(&key) {
        if old == score {
            return Some(old);
        }
        st.ordered.remove(&(Reverse(old), key));
        st.total_supply -= i128::from(old);
        st.scores.insert(key, score);
        st.ordered.insert((Reverse(score), key));
        st.total_supply += i128::from(score);
        Some(old)
    } else {
        st.scores.insert(key, score);
        st.ordered.insert((Reverse(score), key));
        st.total_supply += i128::from(score);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uuid::ExaUuid;

    #[test]
    fn ranked_index_orders_pages_and_tracks_supply() {
        let idx = RankedIndex::<ExaUuid>::new();
        let a = ExaUuid(1);
        let b = ExaUuid(2);
        let c = ExaUuid(3);

        idx.upsert_money(a, Money(500));
        idx.upsert_money(b, Money(1_500));
        idx.upsert_money(c, Money(1_000));

        assert_eq!(idx.len(), 3);
        assert_eq!(idx.total_supply(), 3_000);
        assert_eq!(idx.top_n(2), vec![(b, 1_500), (c, 1_000)]);
        assert_eq!(idx.rank_of(b), Some((1, 1_500)));
        assert_eq!(idx.rank_of(c), Some((2, 1_000)));
        assert_eq!(idx.rank_of(a), Some((3, 500)));

        // Обновление баланса A -> выходит на 1 место
        idx.upsert_money(a, Money(2_000));
        assert_eq!(idx.total_supply(), 4_500);
        assert_eq!(idx.rank_of(a), Some((1, 2_000)));

        let (page0, total) = idx.top_page(0, 2);
        assert_eq!(total, 3);
        assert_eq!(page0, vec![(a, 2_000), (b, 1_500)]);

        let (page1, _) = idx.top_page(1, 2);
        assert_eq!(page1, vec![(c, 1_000)]);

        assert_eq!(idx.remove(b), Some(1_500));
        assert_eq!(idx.len(), 2);
        assert_eq!(idx.total_supply(), 3_000);
        assert_eq!(idx.rank_of(c), Some((2, 1_000)));
    }
}
