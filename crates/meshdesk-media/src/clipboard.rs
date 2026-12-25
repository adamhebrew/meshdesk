use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use arboard::Clipboard;
use meshdesk_proto::MAX_CLIPBOARD_BYTES;

/// 带回环抑制的跨平台剪贴板同步器（Windows / macOS）。
/// 写入远端文本时会记录最近同步值，避免本地轮询线程把同一段文本再反弹回对端。
#[derive(Debug, Default)]
pub struct ClipboardState {
    last_text: Mutex<Option<String>>,
}

impl ClipboardState {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 检查本地剪贴板是否发生变化；若有新文本且未超限，返回 `Some(text)`。
    pub fn poll_local_change(&self, clipboard: &mut Clipboard) -> Option<String> {
        let Ok(text) = clipboard.get_text() else {
            return None;
        };
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        let mut guard = self.last_text.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_deref() == Some(text.as_str()) {
            return None;
        }
        *guard = Some(text.clone());
        Some(text)
    }

    /// 将远端传来的文本写入本地系统剪贴板，并标记为最新值防止回弹。
    pub fn apply_remote_text(&self, text: String) -> Result<()> {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
            return Ok(());
        }
        {
            let mut guard = self.last_text.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_deref() == Some(text.as_str()) {
                return Ok(());
            }
            *guard = Some(text.clone());
        }
        let mut clipboard =
            Clipboard::new().map_err(|e| anyhow!("failed to access system clipboard: {e}"))?;
        clipboard
            .set_text(text)
            .map_err(|e| anyhow!("failed to set system clipboard text: {e}"))?;
        Ok(())
    }
}
