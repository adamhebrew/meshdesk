//! 动态视口同步（防抖 `SetViewport` 编码宽度计算）与解码器热路径原子遥测聚合。

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use meshdesk_media::codec_backend::CodecBackendKind;

use crate::state::session::{QualityPreset, ViewportScaleMode};

/// 视口尺寸防抖窗口：拖拽窗口边缘时避免高频触发被控端编码器重建。
pub const VIEWPORT_DEBOUNCE: Duration = Duration::from_millis(300);

/// 发送给被控端 `ControlMessage::SetViewport` 的归一化视口签名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportSignature {
    pub logical_w: u16,
    pub logical_h: u16,
    pub scale_x100: u16,
    pub encode_max_width: u16,
    pub match_host_display: bool,
}

/// 视口同步状态机的单次轮询结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportPoll {
    Noop,
    Send(ViewportSignature),
    Wait(Duration),
}

/// 根据客户端视口物理像素宽度、画质预设与缩放模式计算目标编码最大宽度（64px 对齐，`640..=3840`）。
///
/// - `Original`（1:1 原始像素）：不按缩小窗口降采样，仅受画质预设上限约束（`Crisp=3840`, `Balanced=1920`, `Smooth=1280`）；
/// - `Adaptive`（自适应缩放）：按视口物理宽度向下取整对齐并受画质上限封顶，显著降低小窗口场景的编码 CPU 与码率。
pub fn compute_target_encode_max_width(
    logical_w: u16,
    scale_x100: u16,
    quality: QualityPreset,
    scale_mode: ViewportScaleMode,
) -> u16 {
    let preset_cap: u32 = match quality {
        QualityPreset::Crisp => 3840,
        QualityPreset::Balanced => 1920,
        QualityPreset::Smooth => 1280,
    };
    if scale_mode == ViewportScaleMode::Original || logical_w == 0 {
        return preset_cap as u16;
    }
    let phys_w = (logical_w as u32)
        .saturating_mul(scale_x100.clamp(50, 500) as u32)
        .div_ceil(100);
    // 向上对齐至 64px 阶梯，避免 1~2px 窗口微调反复重建编码器
    let aligned = phys_w.div_ceil(64).saturating_mul(64);
    aligned.min(preset_cap).clamp(640, 3840) as u16
}

/// 单会话视口防抖跟踪器：窗口缩放合并为一次 `SetViewport`，画质/模式切换立即下发。
#[derive(Debug)]
pub struct ViewportSyncTracker {
    debounce: Duration,
    last_sent: Option<ViewportSignature>,
    pending: Option<(ViewportSignature, Instant)>,
    last_quality: Option<QualityPreset>,
    last_scale_mode: Option<ViewportScaleMode>,
}

impl Default for ViewportSyncTracker {
    fn default() -> Self {
        Self::new(VIEWPORT_DEBOUNCE)
    }
}

impl ViewportSyncTracker {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            last_sent: None,
            pending: None,
            last_quality: None,
            last_scale_mode: None,
        }
    }

    /// 评估当前视口参数，决定立即下发、等待防抖到期还是无需动作。
    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        logical_w: u16,
        logical_h: u16,
        scale_x100: u16,
        quality: QualityPreset,
        scale_mode: ViewportScaleMode,
        match_host_display: bool,
        now: Instant,
    ) -> ViewportPoll {
        if logical_w < 64 || logical_h < 64 {
            return ViewportPoll::Noop;
        }
        let scale_clamped = scale_x100.clamp(50, 500);
        let encode_max_width =
            compute_target_encode_max_width(logical_w, scale_clamped, quality, scale_mode);
        let sig = ViewportSignature {
            logical_w,
            logical_h,
            scale_x100: scale_clamped,
            encode_max_width,
            match_host_display,
        };

        let mode_changed = self.last_quality.is_some_and(|q| q != quality)
            || self.last_scale_mode.is_some_and(|m| m != scale_mode)
            || self
                .last_sent
                .is_some_and(|s| s.match_host_display != match_host_display);
        self.last_quality = Some(quality);
        self.last_scale_mode = Some(scale_mode);

        if self.last_sent == Some(sig) {
            self.pending = None;
            return ViewportPoll::Noop;
        }
        if mode_changed {
            self.last_sent = Some(sig);
            self.pending = None;
            return ViewportPoll::Send(sig);
        }

        match self.pending {
            Some((prev_sig, since)) if prev_sig == sig => {
                let elapsed = now.saturating_duration_since(since);
                if elapsed >= self.debounce {
                    self.last_sent = Some(sig);
                    self.pending = None;
                    ViewportPoll::Send(sig)
                } else {
                    ViewportPoll::Wait(self.debounce - elapsed)
                }
            }
            _ => {
                self.pending = Some((sig, now));
                ViewportPoll::Wait(self.debounce)
            }
        }
    }

    /// 手动重置已同步状态（例如执行 `RestoreHostDisplay` 后）。
    pub fn reset(&mut self) {
        self.last_sent = None;
        self.pending = None;
    }
}

/// 打包实际解码分辨率 `(width, height)` 到单个 `u32`，供跨线程无锁原子传递。
#[inline]
pub fn pack_dims(width: usize, height: usize) -> u32 {
    let w = width.min(u16::MAX as usize) as u32;
    let h = height.min(u16::MAX as usize) as u32;
    (w << 16) | h
}

/// 解包原子存储的分辨率 `(width, height)`。
#[inline]
pub fn unpack_dims(packed: u32) -> (u16, u16) {
    ((packed >> 16) as u16, (packed & 0xFFFF) as u16)
}

/// 指数移动平均（α = 1/4），首样本直接收敛，用于解码耗时 `decode_us` 平滑展示。
#[inline]
pub fn update_ema_u32(prev: u32, sample: u32) -> u32 {
    if prev == 0 {
        sample
    } else {
        ((prev as u64 * 3 + sample as u64 + 2) / 4).min(u32::MAX as u64) as u32
    }
}

/// 解码线程与 QUIC 遥测循环共享的无锁原子指标集合。
pub(super) struct DecoderMetrics {
    pub decoded_frames: AtomicU64,
    pub total_decoded_frames: AtomicU64,
    pub dropped_frames: AtomicU64,
    pub decode_ema_us: AtomicU32,
    pub decoded_dims: AtomicU32,
    pub active_backend: AtomicU8,
    pub awaiting_idr: std::sync::atomic::AtomicBool,
}

impl DecoderMetrics {
    pub(super) fn shared() -> Arc<Self> {
        Arc::new(Self {
            decoded_frames: AtomicU64::new(0),
            total_decoded_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            decode_ema_us: AtomicU32::new(0),
            decoded_dims: AtomicU32::new(0),
            active_backend: AtomicU8::new(CodecBackendKind::OpenH264Software.to_u8()),
            awaiting_idr: std::sync::atomic::AtomicBool::new(true),
        })
    }

    pub(super) fn record_decoded(&self, width: usize, height: usize, elapsed: Duration) {
        self.decoded_frames.fetch_add(1, Ordering::Relaxed);
        self.total_decoded_frames.fetch_add(1, Ordering::Relaxed);
        self.awaiting_idr.store(false, Ordering::Relaxed);
        self.decoded_dims
            .store(pack_dims(width, height), Ordering::Relaxed);
        let sample_us = elapsed.as_micros().min(u32::MAX as u128) as u32;
        let prev = self.decode_ema_us.load(Ordering::Relaxed);
        self.decode_ema_us
            .store(update_ema_u32(prev, sample_us), Ordering::Relaxed);
    }

    pub(super) fn set_awaiting_idr(&self, awaiting: bool) {
        self.awaiting_idr.store(awaiting, Ordering::Relaxed);
    }

    pub(super) fn record_drop(&self) {
        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn set_backend(&self, kind: CodecBackendKind) {
        self.active_backend.store(kind.to_u8(), Ordering::Relaxed);
    }

    pub(super) fn backend_str(&self) -> &'static str {
        CodecBackendKind::from_u8(self.active_backend.load(Ordering::Relaxed)).as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_encode_max_width_respects_quality_scale_mode_and_alignment() {
        // Adaptive + Crisp on 1000px @ 1.0x -> ceil64(1000) = 1024
        assert_eq!(
            compute_target_encode_max_width(1000, 100, QualityPreset::Crisp, ViewportScaleMode::Adaptive),
            1024
        );
        // Adaptive + Crisp on 1440px @ 2.0x Retina -> 2880 (already 64-aligned)
        assert_eq!(
            compute_target_encode_max_width(1440, 200, QualityPreset::Crisp, ViewportScaleMode::Adaptive),
            2880
        );
        // Adaptive + Balanced caps at 1920 even on 4K Retina
        assert_eq!(
            compute_target_encode_max_width(1920, 200, QualityPreset::Balanced, ViewportScaleMode::Adaptive),
            1920
        );
        // Adaptive + Smooth on small 700px window -> ceil64(700) = 704 (< 1280)
        assert_eq!(
            compute_target_encode_max_width(700, 100, QualityPreset::Smooth, ViewportScaleMode::Adaptive),
            704
        );
        // Original 1:1 mode never downscales below preset cap
        assert_eq!(
            compute_target_encode_max_width(800, 100, QualityPreset::Crisp, ViewportScaleMode::Original),
            3840
        );
        assert_eq!(
            compute_target_encode_max_width(800, 100, QualityPreset::Balanced, ViewportScaleMode::Original),
            1920
        );
        // Lower clamp at 640
        assert_eq!(
            compute_target_encode_max_width(300, 100, QualityPreset::Smooth, ViewportScaleMode::Adaptive),
            640
        );
    }

    #[test]
    fn viewport_tracker_debounces_resize_and_flushes_immediately_on_quality_change() {
        let mut tracker = ViewportSyncTracker::new(Duration::from_millis(300));
        let t0 = Instant::now();

        assert_eq!(
            tracker.poll(1200, 800, 100, QualityPreset::Crisp, ViewportScaleMode::Adaptive, false, t0),
            ViewportPoll::Wait(Duration::from_millis(300))
        );
        // Mid-debounce returns remaining wait
        assert_eq!(
            tracker.poll(
                1200,
                800,
                100,
                QualityPreset::Crisp,
                ViewportScaleMode::Adaptive,
                false,
                t0 + Duration::from_millis(120),
            ),
            ViewportPoll::Wait(Duration::from_millis(180))
        );
        // After 300ms fires Send once, then Noop
        let sent = tracker.poll(
            1200,
            800,
            100,
            QualityPreset::Crisp,
            ViewportScaleMode::Adaptive,
            false,
            t0 + Duration::from_millis(310),
        );
        assert!(matches!(sent, ViewportPoll::Send(s) if s.encode_max_width == 1216));
        assert_eq!(
            tracker.poll(
                1200,
                800,
                100,
                QualityPreset::Crisp,
                ViewportScaleMode::Adaptive,
                false,
                t0 + Duration::from_millis(400),
            ),
            ViewportPoll::Noop
        );

        // Switching to Original fires immediately without waiting 300ms
        let imm = tracker.poll(
            1200,
            800,
            100,
            QualityPreset::Crisp,
            ViewportScaleMode::Original,
            false,
            t0 + Duration::from_millis(410),
        );
        assert!(matches!(imm, ViewportPoll::Send(s) if s.encode_max_width == 3840));
    }

    #[test]
    fn ema_and_dims_packing_roundtrip_accurately() {
        assert_eq!(update_ema_u32(0, 4000), 4000);
        assert_eq!(update_ema_u32(4000, 8000), 5000);
        assert_eq!(unpack_dims(pack_dims(2560, 1440)), (2560, 1440));
    }
}
