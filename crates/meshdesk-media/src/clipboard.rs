use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use arboard::{Clipboard, ImageData};
use meshdesk_proto::{MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_IMAGE_BYTES};

use crate::clipboard_image::{
    decode_png_to_rgba, encode_rgba_to_png_fast, hash_bytes, hash_rgba_image,
};

/// 跨平台剪贴板同步载荷（文本或无损 PNG 图片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

/// 带回环抑制的跨平台剪贴板同步器（Windows / macOS / Linux）。
/// 写入远端文本或图片时会记录最近同步摘要，避免本地轮询线程把同一份内容反弹回对端。
#[derive(Debug, Default)]
pub struct ClipboardState {
    last_text: Mutex<Option<String>>,
    last_image_png_hash: Mutex<Option<[u8; 32]>>,
    last_raw_image_hash: Mutex<Option<[u8; 32]>>,
}

impl ClipboardState {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 检查本地剪贴板文本是否发生变化；若有新文本且未超限，返回 `Some(text)`。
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

    /// 检查本地剪贴板文本或图片是否发生变化（`allow_image = false` 时仅同步文本）。
    pub fn poll_local_payload(
        &self,
        clipboard: &mut Clipboard,
        allow_image: bool,
    ) -> Option<ClipboardPayload> {
        if let Some(text) = self.poll_local_change(clipboard) {
            return Some(ClipboardPayload::Text(text));
        }
        if !allow_image {
            return None;
        }
        let Ok(img) = clipboard.get_image() else {
            return None;
        };
        if img.width == 0 || img.height == 0 || img.bytes.is_empty() {
            return None;
        }
        let raw_hash = hash_rgba_image(img.width, img.height, img.bytes.as_ref());
        {
            let mut raw_guard = self.last_raw_image_hash.lock().unwrap_or_else(|e| e.into_inner());
            if *raw_guard == Some(raw_hash) {
                return None;
            }
            *raw_guard = Some(raw_hash);
        }
        let png = encode_rgba_to_png_fast(img.width, img.height, img.bytes.as_ref()).ok()?;
        let png_hash = hash_bytes(&png);
        {
            let mut png_guard = self.last_image_png_hash.lock().unwrap_or_else(|e| e.into_inner());
            if *png_guard == Some(png_hash) {
                return None;
            }
            *png_guard = Some(png_hash);
        }
        Some(ClipboardPayload::ImagePng(png))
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

    /// 将远端传来的 PNG 图片解码后写入本地系统剪贴板，同时记录原始像素与 PNG 摘要防回环。
    pub fn apply_remote_image_png(&self, png_bytes: &[u8]) -> Result<()> {
        if png_bytes.is_empty() || png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return Ok(());
        }
        let png_hash = hash_bytes(png_bytes);
        {
            let mut png_guard = self.last_image_png_hash.lock().unwrap_or_else(|e| e.into_inner());
            if *png_guard == Some(png_hash) {
                return Ok(());
            }
            *png_guard = Some(png_hash);
        }
        let (width, height, rgba) = decode_png_to_rgba(png_bytes)?;
        let raw_hash = hash_rgba_image(width, height, &rgba);
        {
            let mut raw_guard = self.last_raw_image_hash.lock().unwrap_or_else(|e| e.into_inner());
            *raw_guard = Some(raw_hash);
        }
        let mut clipboard =
            Clipboard::new().map_err(|e| anyhow!("failed to access system clipboard: {e}"))?;
        clipboard
            .set_image(ImageData {
                width,
                height,
                bytes: Cow::Owned(rgba),
            })
            .map_err(|e| anyhow!("failed to set system clipboard image: {e}"))?;
        Ok(())
    }
}
