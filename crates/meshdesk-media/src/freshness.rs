use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Starfire 式有界新鲜度槽位（容量 = 1）：
/// 新帧到来时直接覆盖未被消费的过期帧，绝不堆积延迟缓冲，并统计丢帧数。
#[derive(Debug)]
pub struct FreshnessSlot<T> {
    inner: Mutex<Option<T>>,
    notify: Condvar,
    dropped: AtomicU64,
}

impl<T> Default for FreshnessSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> FreshnessSlot<T> {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            notify: Condvar::new(),
            dropped: AtomicU64::new(0),
        }
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    /// 写入最新帧；若槽位里已有未消费旧帧，则覆盖并计入 dropped。
    pub fn push(&self, item: T) {
        let _ = self.push_and_report_drop(item);
    }

    /// 写入最新帧并返回是否覆盖了未消费的旧帧（供发送端检测编码帧被淘汰以触发 IDR 闭环）。
    pub fn push_and_report_drop(&self, item: T) -> bool {
        self.push_returning_evicted(item).is_some()
    }

    /// 写入最新帧并返回被覆盖淘汰的旧帧（供解码端将旧帧缓冲确定性归还到全局帧池，避免堆释放抖动）。
    pub fn push_returning_evicted(&self, item: T) -> Option<T> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let evicted = guard.replace(item);
        if evicted.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.notify.notify_one();
        evicted
    }

    /// 仅当槽位为空或 `should_replace(existing, &item)` 返回 `true` 时写入新帧，
    /// 防止并发 QUIC 单向流乱序到达时旧帧反覆盖已就绪的新帧；返回 `true` 表示写入成功。
    pub fn push_if_newer<F>(&self, item: T, should_replace: F) -> bool
    where
        F: FnOnce(&T, &T) -> bool,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(existing) if !should_replace(existing, &item) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Some(_) => {
                *guard = Some(item);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.notify.notify_one();
                true
            }
            None => {
                *guard = Some(item);
                self.notify.notify_one();
                true
            }
        }
    }

    /// 非阻塞取出最新帧（适合主线程 UI 渲染循环）。
    pub fn try_take(&self) -> Option<T> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    }

    /// 阻塞等待直到有新帧或超时。
    pub fn wait_take_timeout(&self, timeout: Duration) -> Option<T> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = self
            .notify
            .wait_timeout_while(guard, timeout, |slot| slot.is_none())
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    }

    /// 累计因过期被覆盖丢弃的帧数。
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_report_drop_tracks_evictions_accurately() {
        let slot = FreshnessSlot::<u32>::new();
        assert!(!slot.push_and_report_drop(1));
        assert!(slot.push_and_report_drop(2));
        assert!(slot.push_and_report_drop(3));
        assert_eq!(slot.dropped_count(), 2);
        assert_eq!(slot.try_take(), Some(3));
        assert_eq!(slot.try_take(), None);
        assert!(!slot.push_and_report_drop(4));
        assert_eq!(slot.dropped_count(), 2);
    }

    #[test]
    fn push_if_newer_prevents_stale_out_of_order_overwrite() {
        let slot = FreshnessSlot::<u64>::new();
        assert!(slot.push_if_newer(10, |old, new| new > old));
        // 乱序旧帧 8 不得覆盖已就绪的新帧 10
        assert!(!slot.push_if_newer(8, |old, new| new > old));
        assert_eq!(slot.try_take(), Some(10));
        // 新帧 12 可正常覆盖旧帧 11
        assert!(slot.push_if_newer(11, |old, new| new > old));
        assert!(slot.push_if_newer(12, |old, new| new > old));
        assert_eq!(slot.try_take(), Some(12));
    }
}
