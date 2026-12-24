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
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.replace(item).is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.notify.notify_one();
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
