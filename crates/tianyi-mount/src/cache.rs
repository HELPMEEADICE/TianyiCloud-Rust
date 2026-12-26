//! 每个挂载独占的有界元数据快照。网络请求不持有表锁，同一键的请求共享一次成功结果。
//! 清空或淘汰时直接摘掉旧槽位，已在途的查询仍可返回给原调用者，但不能回填新槽位。

use crate::error::Result;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::OnceCell;

#[derive(Debug)]
struct Slot<T> {
    value: Option<Arc<T>>,
    loading: Arc<OnceCell<Arc<T>>>,
    used: Instant,
}

#[derive(Debug)]
pub(crate) struct Snapshots<T> {
    slots: Mutex<HashMap<String, Slot<T>>>,
    pub(crate) capacity: usize,
}

impl<T> Snapshots<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            capacity: capacity.max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot<T>>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn insert(
        &self,
        slots: &mut HashMap<String, Slot<T>>,
        key: &str,
        value: Option<Arc<T>>,
    ) -> Arc<OnceCell<Arc<T>>> {
        if slots.len() >= self.capacity && !slots.contains_key(key) {
            if let Some(victim) = slots
                .iter()
                .min_by_key(|(_, slot)| slot.used)
                .map(|(k, _)| k.clone())
            {
                slots.remove(&victim);
            }
        }
        let loading = Arc::new(OnceCell::new());
        slots.insert(
            key.to_owned(),
            Slot {
                value,
                loading: loading.clone(),
                used: Instant::now(),
            },
        );
        loading
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<T>> {
        let mut slots = self.lock();
        let slot = slots.get_mut(key)?;
        slot.used = Instant::now();
        slot.value.clone()
    }

    pub(crate) fn put(&self, key: &str, value: Arc<T>) {
        self.insert(&mut self.lock(), key, Some(value));
    }

    pub(crate) async fn load(
        &self,
        key: &str,
        accept: impl FnOnce(&Arc<T>) -> bool,
        fetch: impl Future<Output = Result<T>>,
    ) -> Result<Arc<T>> {
        let loading = {
            let mut slots = self.lock();
            if let Some(slot) = slots.get_mut(key) {
                slot.used = Instant::now();
                if let Some(current) = slot.value.as_ref().filter(|v| accept(v)) {
                    return Ok(current.clone());
                }
                slot.loading.clone()
            } else {
                self.insert(&mut slots, key, None)
            }
        };
        // 失败或取消会释放 OnceCell 的初始化权，下一次请求可继续尝试。
        loading
            .get_or_try_init(|| async {
                let value = Arc::new(fetch.await?);
                if let Some(slot) = self.lock().get_mut(key) {
                    if Arc::ptr_eq(&slot.loading, &loading) {
                        slot.value = Some(value.clone());
                        slot.loading = Arc::new(OnceCell::new());
                    }
                }
                Ok(value)
            })
            .await
            .cloned()
    }

    pub(crate) fn invalidate(&self, key: &str) {
        self.lock().remove(key);
    }

    pub(crate) fn invalidate_if_current(&self, key: &str, old: &Arc<T>) {
        let mut slots = self.lock();
        if let Some(slot) = slots.get_mut(key) {
            // 仅撤下旧值，保留同键已在途的刷新及其等待者。
            if slot.value.as_ref().is_some_and(|v| Arc::ptr_eq(v, old)) {
                slot.value = None;
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.lock().values().filter(|s| s.value.is_some()).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invalidated_request_cannot_overwrite_a_new_snapshot() {
        let cache = Snapshots::new(1);
        let old = cache
            .load("key", |_| true, async {
                cache.clear();
                cache.put("key", Arc::new(2));
                Ok(1)
            })
            .await
            .unwrap();
        assert_eq!(*old, 1);
        cache.invalidate_if_current("key", &old);
        assert_eq!(*cache.get("key").unwrap(), 2);
    }

    #[tokio::test]
    async fn rejecting_an_old_value_does_not_discard_an_in_flight_refresh() {
        let cache = Snapshots::new(1);
        let old = Arc::new(1);
        cache.put("key", old.clone());
        let next = cache
            .load("key", |_| false, async {
                cache.invalidate_if_current("key", &old);
                assert!(cache.get("key").is_none());
                Ok(2)
            })
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&next, &cache.get("key").unwrap()));
    }

    #[tokio::test]
    async fn cancelling_a_fetch_releases_the_slot_for_the_next_reader() {
        let cache = Snapshots::new(1);
        tokio::select! {
            biased;
            _ = cache.load("key", |_| true, std::future::pending()) => unreachable!(),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(cache.len(), 0);
        let next = cache.load("key", |_| true, async { Ok(3) }).await.unwrap();
        assert_eq!(*next, 3);
    }
}
