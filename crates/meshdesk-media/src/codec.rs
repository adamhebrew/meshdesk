use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::YUVSource;
use openh264::nal_units;

use crate::convert::{
    ColorSpace, ScaleLutCache, compute_target_dims, frame_fingerprint_rgba,
    i420_to_rgba8_with_color_into, i420_to_xrgb_u32_with_color_into,
    rgba_to_i420_scaled_with_color_cached_into,
};
use crate::planar::{PlanarFrameLayout, pack_i420_planes_into};

/// 定期 IDR 间隔（约 6 秒 @ 30fps）：在具备闭环 `RequestKeyframe` 与发送端丢帧补 IDR 后，
/// 适当拉长周期 IDR 可减少平稳链路上的带宽毛刺。
const PERIODIC_IDR_INTERVAL_FRAMES: u64 = 180;

/// 画面静止超过该时长后补发一帧高清 IDR（still-frame refinement），
/// 消除动态编码阶段遗留的文字振铃与块效应；配合冷却窗口防止频繁暂停造成软编重建抖动。
const STILL_REFINE_DELAY: Duration = Duration::from_millis(600);
const STILL_REFINE_COOLDOWN: Duration = Duration::from_secs(3);

/// H.264 编码后的一帧 Annex-B 数据包。
#[derive(Debug, Clone)]
pub struct H264EncodedPacket {
    pub width: u16,
    pub height: u16,
    pub keyframe: bool,
    pub data: Bytes,
}

/// 解码后可直接交给窗口渲染的像素帧（`0x00RRGGBB`）。
#[derive(Debug, Clone)]
pub struct DecodedDisplayFrame {
    pub frame_id: u64,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub xrgb: Vec<u32>,
}

/// 单遍直出 RGBA8 解码帧，直接交付 GPU 纹理上传（消除 `I420 → XRGB u32 → RGBA8` 二次拷贝）。
#[derive(Debug, Clone)]
pub struct DecodedRgbaFrame {
    pub frame_id: u64,
    pub pts_us: u64,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// 客户端 H.264 参考帧完整性追踪与 IDR 请求节流决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// 参考帧连续或当前为 IDR 关键帧，允许送入解码器。
    Decode,
    /// 乱序旧帧（`frame_id <= last_accepted`），直接静默丢弃。
    DropStale,
    /// 检测到丢帧或处于等待 IDR 同步状态，跳过残缺 P 帧避免参考链污染花屏；
    /// `request_idr == true` 表示已满足节流窗口，应向被控端发送一次 `RequestKeyframe`。
    DropAwaitIdr { request_idr: bool },
}

/// 客户端弱网恢复闭环状态机：
/// - 检测 `frame_id` 跳号（丢 P 帧 / 丢 IDR）后立即进入 `awaiting_keyframe` 门控，防止残缺 P 帧污染参考链；
/// - 内置节流窗口（默认 400ms），杜绝连续丢包时产生 IDR 请求风暴。
#[derive(Debug, Clone)]
pub struct VideoRecoveryTracker {
    last_accepted_frame_id: Option<u64>,
    awaiting_keyframe: bool,
    last_idr_request: Option<Instant>,
    idr_throttle: Duration,
    idr_requests_sent: u64,
    skipped_broken_p_frames: u64,
}

impl Default for VideoRecoveryTracker {
    fn default() -> Self {
        Self::new(Duration::from_millis(400))
    }
}

impl VideoRecoveryTracker {
    pub fn new(idr_throttle: Duration) -> Self {
        Self {
            last_accepted_frame_id: None,
            awaiting_keyframe: true,
            last_idr_request: None,
            idr_throttle,
            idr_requests_sent: 0,
            skipped_broken_p_frames: 0,
        }
    }

    pub fn is_awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframe
    }

    pub fn idr_requests_sent(&self) -> u64 {
        self.idr_requests_sent
    }

    pub fn skipped_broken_p_frames(&self) -> u64 {
        self.skipped_broken_p_frames
    }

    /// 会话重连时重置同步状态。
    pub fn reset(&mut self) {
        self.last_accepted_frame_id = None;
        self.awaiting_keyframe = true;
        self.last_idr_request = None;
    }

    fn should_emit_idr(&mut self, now: Instant) -> bool {
        let allowed = match self.last_idr_request {
            Some(prev) => now.saturating_duration_since(prev) >= self.idr_throttle,
            None => true,
        };
        if allowed {
            self.last_idr_request = Some(now);
            self.idr_requests_sent += 1;
        }
        allowed
    }

    /// 评估收到的编码视频帧是否允许进入 H.264 解码器。
    pub fn on_frame(&mut self, frame_id: u64, is_keyframe: bool, now: Instant) -> RecoveryDecision {
        if let Some(last) = self.last_accepted_frame_id {
            if frame_id <= last {
                return RecoveryDecision::DropStale;
            }
            if !is_keyframe && frame_id > last + 1 {
                self.awaiting_keyframe = true;
                self.skipped_broken_p_frames += 1;
                return RecoveryDecision::DropAwaitIdr {
                    request_idr: self.should_emit_idr(now),
                };
            }
        }

        if self.awaiting_keyframe {
            if is_keyframe {
                self.awaiting_keyframe = false;
                self.last_accepted_frame_id = Some(frame_id);
                return RecoveryDecision::Decode;
            }
            self.skipped_broken_p_frames += 1;
            return RecoveryDecision::DropAwaitIdr {
                request_idr: self.should_emit_idr(now),
            };
        }

        self.last_accepted_frame_id = Some(frame_id);
        RecoveryDecision::Decode
    }

    /// 解码器返回错误时调用：进入等待关键帧门控，并返回是否应在节流窗口内请求 IDR。
    pub fn on_decode_error(&mut self, now: Instant) -> bool {
        self.awaiting_keyframe = true;
        self.should_emit_idr(now)
    }
}

/// 客户端视频接收看门狗动作：区分正常静止画面、关键帧自愈与彻底断流重连。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogAction {
    Healthy,
    RequestKeyframe { attempt: u8 },
    ForceReconnect { reason: &'static str },
}

/// 客户端防画面卡死看门狗状态机：
/// - 首帧超时：1.2s 触发关键帧重试，5.0s 仍无首帧则触发强制重连；
/// - 丢帧/解码异常滞留：处于 `awaiting_idr` 时每 800ms 请求一次 IDR，超过 3.5s 未恢复则触发强制重连；
/// - 静止桌面零误报：画面已同步且无用户交互时不触发误重连；
/// - 操作无响应分级升级：有键鼠交互后 1.5s 无新帧触发 IDR 探测，3.5s 二次探测，6.0s 仍无帧则升级为强制重连；
/// - 被控端主动上报锁屏/安全桌面（`host_paused == true`）时暂停误重连，等待解锁后自动恢复。
#[derive(Debug, Clone)]
pub struct VideoWatchdog {
    session_started_at: Instant,
    last_frame_at: Option<Instant>,
    last_input_at: Option<Instant>,
    input_stall_since: Option<Instant>,
    input_stall_retries: u8,
    awaiting_idr_since: Option<Instant>,
    last_idr_sent_at: Option<Instant>,
    idr_retries: u8,
}

impl VideoWatchdog {
    const FIRST_FRAME_IDR_DELAY: Duration = Duration::from_millis(1200);
    const FIRST_FRAME_RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    const AWAITING_IDR_RETRY_INTERVAL: Duration = Duration::from_millis(800);
    const AWAITING_IDR_RECONNECT_TIMEOUT: Duration = Duration::from_millis(3500);
    const INPUT_STALL_PROBE_DELAY: Duration = Duration::from_millis(1500);
    const INPUT_STALL_RETRY_INTERVAL: Duration = Duration::from_millis(2000);
    const INPUT_STALL_RECONNECT_TIMEOUT: Duration = Duration::from_secs(6);

    pub fn new(started_at: Instant) -> Self {
        Self {
            session_started_at: started_at,
            last_frame_at: None,
            last_input_at: None,
            input_stall_since: None,
            input_stall_retries: 0,
            awaiting_idr_since: None,
            last_idr_sent_at: None,
            idr_retries: 0,
        }
    }

    pub fn on_frame_received(&mut self, now: Instant) {
        self.last_frame_at = Some(now);
        self.input_stall_since = None;
        self.input_stall_retries = 0;
    }

    pub fn on_user_input(&mut self, now: Instant) {
        self.last_input_at = Some(now);
    }

    pub fn tick(&mut self, now: Instant, awaiting_idr: bool, host_paused: bool) -> WatchdogAction {
        if host_paused {
            self.input_stall_since = None;
            self.input_stall_retries = 0;
            self.awaiting_idr_since = None;
            return WatchdogAction::Healthy;
        }

        // 1) 尚未收到任何首帧
        if self.last_frame_at.is_none() {
            let elapsed = now.saturating_duration_since(self.session_started_at);
            if elapsed >= Self::FIRST_FRAME_RECONNECT_TIMEOUT {
                return WatchdogAction::ForceReconnect {
                    reason: "首帧画面超时未到达，自动重连恢复",
                };
            }
            if elapsed >= Self::FIRST_FRAME_IDR_DELAY {
                let due = self.last_idr_sent_at.is_none_or(|prev| {
                    now.saturating_duration_since(prev) >= Self::FIRST_FRAME_IDR_DELAY
                });
                if due {
                    self.last_idr_sent_at = Some(now);
                    self.idr_retries = self.idr_retries.saturating_add(1);
                    return WatchdogAction::RequestKeyframe {
                        attempt: self.idr_retries,
                    };
                }
            }
            return WatchdogAction::Healthy;
        }

        // 2) 解码器正等待关键帧恢复（发生丢帧或解码错误）
        if awaiting_idr {
            let since = *self.awaiting_idr_since.get_or_insert(now);
            let stuck_for = now.saturating_duration_since(since);
            if stuck_for >= Self::AWAITING_IDR_RECONNECT_TIMEOUT {
                return WatchdogAction::ForceReconnect {
                    reason: "关键帧恢复超时，自动重连恢复",
                };
            }
            let due = self.last_idr_sent_at.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= Self::AWAITING_IDR_RETRY_INTERVAL
            });
            if due && stuck_for >= Self::AWAITING_IDR_RETRY_INTERVAL {
                self.last_idr_sent_at = Some(now);
                self.idr_retries = self.idr_retries.saturating_add(1);
                return WatchdogAction::RequestKeyframe {
                    attempt: self.idr_retries,
                };
            }
            return WatchdogAction::Healthy;
        }

        // 3) 已同步正常画面：清零恢复计数；有新键鼠交互后持续无帧则从 IDR 探测升级为强制重连
        self.awaiting_idr_since = None;
        self.idr_retries = 0;

        if let (Some(frame_at), Some(input_at)) = (self.last_frame_at, self.last_input_at)
            && input_at > frame_at
        {
            let stall_since = *self.input_stall_since.get_or_insert(input_at);
            let stalled_for = now.saturating_duration_since(stall_since);
            if stalled_for >= Self::INPUT_STALL_RECONNECT_TIMEOUT {
                return WatchdogAction::ForceReconnect {
                    reason: "操作后画面持续无响应，自动重连恢复",
                };
            }
            if stalled_for >= Self::INPUT_STALL_PROBE_DELAY {
                let due = self.last_idr_sent_at.is_none_or(|prev| {
                    prev < stall_since
                        || now.saturating_duration_since(prev) >= Self::INPUT_STALL_RETRY_INTERVAL
                });
                if due {
                    self.last_idr_sent_at = Some(now);
                    self.input_stall_retries = self.input_stall_retries.saturating_add(1);
                    return WatchdogAction::RequestKeyframe {
                        attempt: self.input_stall_retries,
                    };
                }
            }
        } else {
            self.input_stall_since = None;
            self.input_stall_retries = 0;
        }

        WatchdogAction::Healthy
    }
}

/// 零拷贝 I420 切片视图，直接引用 `H264Encoder` 的复用 scratch 缓冲，避免每帧分配数 MB 堆内存。
struct ReusableI420<'a> {
    width: usize,
    height: usize,
    y: &'a [u8],
    u: &'a [u8],
    v: &'a [u8],
}

impl<'a> YUVSource for ReusableI420<'a> {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        self.y
    }

    fn u(&self) -> &[u8] {
        self.u
    }

    fn v(&self) -> &[u8] {
        self.v
    }
}

/// 跨平台低延迟、低资源占用桌面 H.264 Annex-B 编码器：
/// - 严格限制 OpenH264 最多使用 2 个编码线程，防止打满全部 CPU 核心；
/// - 复用内部 I420 缓冲区，消除每帧数 MB 堆分配；
/// - 支持协商色彩矩阵（BT.601 Studio 兼容旧端 / BT.709 Full-Range 消除桌面文字偏色）；
/// - 内置静止画面指纹检测与 250ms 静止高清补帧（still-frame refinement）。
pub struct H264Encoder {
    encoder: Encoder,
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    color_space: ColorSpace,
    encoded_frames: u64,
    last_encoded_dims: Option<(usize, usize)>,
    yuv_scratch: Vec<u8>,
    lut_cache: ScaleLutCache,
    last_fingerprint: Option<u64>,
    pending_force_idr: bool,
    last_change_at: Instant,
    last_refine_at: Option<Instant>,
    still_refined: bool,
    boosted_for_still: bool,
}

impl H264Encoder {
    pub fn new(max_width: usize) -> Result<Self> {
        Self::with_settings(max_width, 4000, 30)
    }

    pub fn with_settings(max_width: usize, bitrate_kbps: u32, fps: u8) -> Result<Self> {
        Self::with_settings_and_color(max_width, bitrate_kbps, fps, ColorSpace::Bt601Studio)
    }

    pub fn with_settings_and_color(
        max_width: usize,
        bitrate_kbps: u32,
        fps: u8,
        color_space: ColorSpace,
    ) -> Result<Self> {
        let encoder = Self::build_encoder(bitrate_kbps, fps)?;
        Ok(Self {
            encoder,
            max_width,
            bitrate_kbps,
            fps,
            color_space,
            encoded_frames: 0,
            last_encoded_dims: None,
            yuv_scratch: Vec::new(),
            lut_cache: ScaleLutCache::default(),
            last_fingerprint: None,
            pending_force_idr: true,
            last_change_at: Instant::now(),
            last_refine_at: None,
            still_refined: false,
            boosted_for_still: false,
        })
    }

    pub fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    fn build_encoder(bitrate_kbps: u32, fps: u8) -> Result<Encoder> {
        let bps = bitrate_kbps.clamp(400, 100_000) * 1000;
        let hz = fps.clamp(5, 120) as f32;
        // 自适应线程数：按可用核心一半限制在 2..=4 线程，提升 1080p/2K 软编吞吐同时不打满全部核心
        let threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(2, 4) as u16)
            .unwrap_or(2);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .max_frame_rate(FrameRate::from_hz(hz))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            // 由外层 FreshnessSlot + 静止帧指纹 + ABR 统一控流，禁止编码器静默丢弃首帧/IDR
            .skip_frames(false)
            .num_threads(threads);

        Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| anyhow!("failed to init openh264 encoder: {e}"))
    }

    /// 运行时动态调整码率与帧率（ABR 触发时调用），并立即强制输出 IDR 关键帧。
    pub fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        if bitrate_kbps == self.bitrate_kbps && fps == self.fps && !self.boosted_for_still {
            return Ok(());
        }
        self.encoder = Self::build_encoder(bitrate_kbps, fps)?;
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        self.boosted_for_still = false;
        self.still_refined = false;
        self.last_change_at = Instant::now();
        self.last_encoded_dims = None;
        self.last_fingerprint = None;
        self.pending_force_idr = true;
        self.encoder.force_intra_frame();
        Ok(())
    }

    /// 运行时动态更新最大编码宽度（主控视口缩放触发），返回 `true` 表示目标宽度发生变化。
    /// 实际 OpenH264 重建与 IDR 输出在下一帧 `encode_rgba_if_changed` 中按 `dims_changed` 无缝完成。
    pub fn set_max_width(&mut self, max_width: usize) -> bool {
        if self.max_width == max_width {
            return false;
        }
        self.max_width = max_width;
        self.last_fingerprint = None;
        self.pending_force_idr = true;
        self.still_refined = false;
        self.last_change_at = Instant::now();
        true
    }

    /// 强制下一帧编码为 IDR 关键帧（同时清除静止帧缓存）。
    pub fn force_keyframe(&mut self) {
        self.last_fingerprint = None;
        self.pending_force_idr = true;
        self.still_refined = false;
        self.last_change_at = Instant::now();
        self.encoder.force_intra_frame();
    }

    /// 仅当画面发生变化或要求强制关键帧时才执行色彩转换与 H.264 编码；
    /// 静止画面返回 `Ok(None)` 以将空闲 CPU 降至最低。
    pub fn encode_rgba_if_changed(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<Option<H264EncodedPacket>> {
        let (dst_w, dst_h) = compute_target_dims(src_w, src_h, self.max_width);
        let dims_changed = self
            .last_encoded_dims
            .is_some_and(|prev| prev != (dst_w, dst_h));
        let mut need_idr = force_idr || self.pending_force_idr || dims_changed;
        let fp = frame_fingerprint_rgba(rgba, src_w, src_h);
        if !need_idr && self.last_fingerprint == Some(fp) {
            return Ok(None);
        }
        if self.boosted_for_still {
            self.encoder = Self::build_encoder(self.bitrate_kbps, self.fps)?;
            self.boosted_for_still = false;
            need_idr = true;
        }
        let pkt = self.encode_rgba_inner(rgba, src_w, src_h, need_idr)?;
        if !pkt.data.is_empty() {
            self.last_fingerprint = Some(fp);
            self.last_change_at = Instant::now();
            self.still_refined = false;
        }
        Ok(Some(pkt))
    }

    /// 当画面静止满 `STILL_REFINE_DELAY`（600ms）且满足冷却窗口时补发 1 帧高清 IDR：
    /// - 若当前码率已 >= 6000 kbps，原地强制 IDR 而不销毁重建 OpenH264 编码器，消除软编 CPU 尖峰；
    /// - 仅在低码率（< 6000 kbps）时临时提码率输出 1 帧清晰 IDR，并在下次画面变化时恢复原码率。
    pub fn encode_still_refinement_if_due(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        now: Instant,
    ) -> Result<Option<H264EncodedPacket>> {
        if self.still_refined || self.last_fingerprint.is_none() || self.pending_force_idr {
            return Ok(None);
        }
        if now.saturating_duration_since(self.last_change_at) < STILL_REFINE_DELAY {
            return Ok(None);
        }
        if let Some(prev_refine) = self.last_refine_at
            && now.saturating_duration_since(prev_refine) < STILL_REFINE_COOLDOWN
        {
            return Ok(None);
        }
        if self.bitrate_kbps < 6000 {
            let refine_br = (self.bitrate_kbps.saturating_mul(3) / 2).clamp(6000, 12_000);
            self.encoder = Self::build_encoder(refine_br, self.fps)?;
            self.boosted_for_still = true;
        }
        let pkt = self.encode_rgba_inner(rgba, src_w, src_h, true)?;
        self.still_refined = true;
        self.last_refine_at = Some(now);
        if pkt.data.is_empty() {
            Ok(None)
        } else {
            Ok(Some(pkt))
        }
    }

    /// 无条件编码一帧 RGBA 画面为 H.264 Annex-B 码流。
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<H264EncodedPacket> {
        let mut need_idr = force_idr || self.pending_force_idr;
        if self.boosted_for_still {
            self.encoder = Self::build_encoder(self.bitrate_kbps, self.fps)?;
            self.boosted_for_still = false;
            need_idr = true;
        }
        let pkt = self.encode_rgba_inner(rgba, src_w, src_h, need_idr)?;
        if !pkt.data.is_empty() {
            self.last_fingerprint = Some(frame_fingerprint_rgba(rgba, src_w, src_h));
            self.last_change_at = Instant::now();
            self.still_refined = false;
        }
        Ok(pkt)
    }

    fn encode_rgba_inner(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<H264EncodedPacket> {
        let (dst_w, dst_h) = compute_target_dims(src_w, src_h, self.max_width);
        let dims_changed = self
            .last_encoded_dims
            .is_some_and(|prev| prev != (dst_w, dst_h));
        if dims_changed {
            self.encoder = Self::build_encoder(self.bitrate_kbps, self.fps)?;
            self.boosted_for_still = false;
            self.still_refined = false;
            self.last_fingerprint = None;
            self.pending_force_idr = true;
        }

        rgba_to_i420_scaled_with_color_cached_into(
            rgba,
            src_w,
            src_h,
            dst_w,
            dst_h,
            self.color_space,
            &mut self.lut_cache,
            &mut self.yuv_scratch,
        );

        let y_size = dst_w * dst_h;
        let uv_size = (dst_w / 2) * (dst_h / 2);
        let yuv = ReusableI420 {
            width: dst_w,
            height: dst_h,
            y: &self.yuv_scratch[..y_size],
            u: &self.yuv_scratch[y_size..y_size + uv_size],
            v: &self.yuv_scratch[y_size + uv_size..y_size + uv_size * 2],
        };

        let is_periodic_idr = self.encoded_frames.is_multiple_of(PERIODIC_IDR_INTERVAL_FRAMES);
        let want_idr = force_idr || dims_changed || is_periodic_idr;
        if want_idr {
            self.encoder.force_intra_frame();
        }

        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| anyhow!("openh264 encode failed: {e}"))?;
        let data = bitstream.to_vec();
        if !data.is_empty() {
            self.pending_force_idr = false;
            self.last_encoded_dims = Some((dst_w, dst_h));
            self.encoded_frames += 1;
        }

        Ok(H264EncodedPacket {
            width: dst_w as u16,
            height: dst_h as u16,
            keyframe: want_idr,
            data: Bytes::from(data),
        })
    }
}

/// 跨平台 H.264 Annex-B 解码器：
/// - 直接将 OpenH264 输出的 I420 平面单遍转换为 `0x00RRGGBB`（省去中间 RGBA 3.7~8.3MB 缓冲与二次拷贝）；
/// - 支持按帧色彩空间标志（BT.601 Studio / BT.709 Full-Range）精准还原色彩；
/// - 支持外部回收复用 `Vec<u32>` 帧缓冲，消除每帧数 MB 堆分配；
/// - 不再静默吞掉解码错误，向上游返回 `Err` 以触发 IDR 恢复闭环。
pub struct H264Decoder {
    decoder: Decoder,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let decoder =
            Decoder::new().map_err(|e| anyhow!("failed to init openh264 decoder: {e}"))?;
        Ok(Self { decoder })
    }

    /// 按指定色彩矩阵解码一帧 H.264 Annex-B 码流到可复用的 `reuse_xrgb` 缓冲中（零每帧堆分配）。
    pub fn decode_to_display_with_color_into(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        mut reuse_xrgb: Vec<u32>,
    ) -> Result<Option<DecodedDisplayFrame>> {
        let mut decoded_dims = None;
        let mut last_err: Option<String> = None;
        for nal in nal_units(annex_b) {
            match self.decoder.decode(nal) {
                Ok(Some(yuv)) => {
                    let (w, h) = yuv.dimensions();
                    let (ys, us, vs) = yuv.strides();
                    i420_to_xrgb_u32_with_color_into(
                        yuv.y(), yuv.u(), yuv.v(), ys, us, vs, w, h, color_space, &mut reuse_xrgb,
                    );
                    decoded_dims = Some((w, h));
                }
                Ok(None) => {}
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        if let Some((width, height)) = decoded_dims {
            return Ok(Some(DecodedDisplayFrame { frame_id, pts_us, width, height, xrgb: reuse_xrgb }));
        }
        if let Some(err) = last_err {
            return Err(anyhow!("openh264 decode failed on frame {frame_id}: {err}"));
        }
        Ok(None)
    }

    /// 按指定色彩矩阵原地解码为紧凑 I420 平面（零 CPU 转色），供客户端 GPU Shader 直渲。
    pub fn decode_to_planar_with_color_reuse(
        &mut self, frame_id: u64, annex_b: &[u8], color_space: ColorSpace, out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        let (mut decoded, mut last_err) = (None, None);
        for nal in nal_units(annex_b) {
            match self.decoder.decode(nal) {
                Ok(Some(yuv)) => {
                    let ((w, h), (ys, us, vs)) = (yuv.dimensions(), yuv.strides());
                    decoded = pack_i420_planes_into(yuv.y(), yuv.u(), yuv.v(), ys, us, vs, w, h, color_space, out_planar);
                }
                Ok(None) => {}
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        if let Some(layout) = decoded { return Ok(Some(layout)); }
        if let Some(err) = last_err { return Err(anyhow!("openh264 planar decode failed on frame {frame_id}: {err}")); }
        Ok(None)
    }

    /// 按指定色彩矩阵原地解码到借用的 `out_rgba` 中，返回 `(width, height)`；失败或无输出时调用方仍保有缓冲以便归还池。
    pub fn decode_to_rgba_with_color_reuse(
        &mut self, frame_id: u64, annex_b: &[u8], color_space: ColorSpace, out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        let (mut decoded_dims, mut last_err) = (None, None);
        for nal in nal_units(annex_b) {
            match self.decoder.decode(nal) {
                Ok(Some(yuv)) => {
                    let ((w, h), (ys, us, vs)) = (yuv.dimensions(), yuv.strides());
                    i420_to_rgba8_with_color_into(yuv.y(), yuv.u(), yuv.v(), ys, us, vs, w, h, color_space, out_rgba);
                    decoded_dims = Some((w, h));
                }
                Ok(None) => {}
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        if let Some(dims) = decoded_dims { return Ok(Some(dims)); }
        if let Some(err) = last_err { return Err(anyhow!("openh264 decode failed on frame {frame_id}: {err}")); }
        Ok(None)
    }

    /// 按指定色彩矩阵单遍直出 RGBA8 解码帧到可复用的 `reuse_rgba` 缓冲中（零二次拷贝，供 GPU 纹理直传）。
    pub fn decode_to_rgba_with_color_into(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        mut reuse_rgba: Vec<u8>,
    ) -> Result<Option<DecodedRgbaFrame>> {
        let dims = self.decode_to_rgba_with_color_reuse(frame_id, annex_b, color_space, &mut reuse_rgba)?;
        Ok(dims.map(|(width, height)| DecodedRgbaFrame {
            frame_id, pts_us, width, height, rgba: reuse_rgba,
        }))
    }

    /// 解码一帧 H.264 Annex-B 码流到可复用的 `reuse_xrgb` 缓冲中（默认 BT.601 Studio 兼容接口）。
    pub fn decode_to_display_into(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
        reuse_xrgb: Vec<u32>,
    ) -> Result<Option<DecodedDisplayFrame>> {
        self.decode_to_display_with_color_into(
            frame_id,
            pts_us,
            annex_b,
            ColorSpace::Bt601Studio,
            reuse_xrgb,
        )
    }

    /// 解码一帧 H.264 Annex-B 码流为 `0x00RRGGBB` 缓冲（兼容接口）。
    pub fn decode_to_display(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
    ) -> Result<Option<DecodedDisplayFrame>> {
        self.decode_to_display_into(frame_id, pts_us, annex_b, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame_rgba(w: usize, h: usize, seed: u8) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                buf[off] = (x as u8).wrapping_add(seed);
                buf[off + 1] = (y as u8).wrapping_add(seed.wrapping_mul(2));
                buf[off + 2] = ((x ^ y) as u8).wrapping_add(seed.wrapping_mul(3));
                buf[off + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn watchdog_handles_first_frame_timeout_and_escalates_to_reconnect() {
        let t0 = Instant::now();
        let mut wd = VideoWatchdog::new(t0);

        assert_eq!(
            wd.tick(t0 + Duration::from_millis(500), true, false),
            WatchdogAction::Healthy
        );
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(1300), true, false),
            WatchdogAction::RequestKeyframe { attempt: 1 }
        );
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(2600), true, false),
            WatchdogAction::RequestKeyframe { attempt: 2 }
        );
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(5100), true, false),
            WatchdogAction::ForceReconnect { .. }
        ));
    }

    #[test]
    fn watchdog_recovers_or_reconnects_when_stuck_awaiting_idr() {
        let t0 = Instant::now();
        let mut wd = VideoWatchdog::new(t0);
        wd.on_frame_received(t0 + Duration::from_millis(100));
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(200), false, false),
            WatchdogAction::Healthy
        );

        // 进入 awaiting_idr 状态
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(1000), true, false),
            WatchdogAction::Healthy
        );
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(1900), true, false),
            WatchdogAction::RequestKeyframe { attempt: 1 }
        );
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(2800), true, false),
            WatchdogAction::RequestKeyframe { attempt: 2 }
        );
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(4600), true, false),
            WatchdogAction::ForceReconnect { .. }
        ));
    }

    #[test]
    fn watchdog_escalates_input_stall_to_reconnect_and_respects_host_paused() {
        let t0 = Instant::now();
        let mut wd = VideoWatchdog::new(t0);
        wd.on_frame_received(t0 + Duration::from_millis(50));

        // 静止桌面 30 秒无交互，不应误报卡死
        assert_eq!(
            wd.tick(t0 + Duration::from_secs(30), false, false),
            WatchdogAction::Healthy
        );

        // 用户产生输入但持续无新帧：1.6s 发 IDR(1)，3.8s 发 IDR(2)，6.2s 升级 ForceReconnect
        wd.on_user_input(t0 + Duration::from_secs(31));
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(32_600), false, false),
            WatchdogAction::RequestKeyframe { attempt: 1 }
        );
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(34_800), false, false),
            WatchdogAction::RequestKeyframe { attempt: 2 }
        );
        assert!(matches!(
            wd.tick(t0 + Duration::from_millis(37_200), false, false),
            WatchdogAction::ForceReconnect { .. }
        ));

        // 若被控端已上报锁屏/安全桌面（host_paused=true），不反复触发误重连
        assert_eq!(
            wd.tick(t0 + Duration::from_millis(40_000), false, true),
            WatchdogAction::Healthy
        );
    }

    #[test]
    fn h264_encoder_rebuilds_cleanly_on_runtime_resolution_change() {
        let mut enc = H264Encoder::with_settings(640, 1500, 30).expect("init encoder");
        let mut dec = H264Decoder::new().expect("init decoder");

        let f1 = make_frame_rgba(320, 180, 1);
        let p1 = enc.encode_rgba_if_changed(&f1, 320, 180, true).expect("enc 1").expect("pkt 1");
        assert!(p1.keyframe);
        let d1 = dec.decode_to_display(1, 1000, &p1.data).expect("dec 1").expect("disp 1");
        assert_eq!((d1.width, d1.height), (320, 180));

        // 运行期分辨率变化至 480x270（even 尺寸 480x270）：应自动重建编码器并输出 IDR
        let f2 = make_frame_rgba(480, 270, 2);
        let p2 = enc.encode_rgba_if_changed(&f2, 480, 270, false).expect("enc 2").expect("pkt 2");
        assert!(p2.keyframe, "resolution change must emit IDR");
        let d2 = dec.decode_to_display(2, 2000, &p2.data).expect("dec 2").expect("disp 2");
        assert_eq!((d2.width, d2.height), (480, 270));
    }

    #[test]
    fn h264_encoder_dynamic_set_max_width_emits_idr_and_decodes_cleanly() {
        let mut enc = H264Encoder::with_settings(640, 1800, 30).expect("init encoder");
        let mut dec = H264Decoder::new().expect("init decoder");

        let frame = make_frame_rgba(640, 360, 7);
        let p1 = enc
            .encode_rgba_if_changed(&frame, 640, 360, true)
            .expect("enc 640")
            .expect("pkt 640");
        let d1 = dec
            .decode_to_display(1, 1000, &p1.data)
            .expect("dec 640")
            .expect("disp 640");
        assert_eq!((d1.width, d1.height), (640, 360));

        // 幂等设置相同 max_width 不触发重建
        assert!(!enc.set_max_width(640));

        // 动态缩小至 320px：即使画面静止，也应立即刷新并输出新尺寸 IDR
        assert!(enc.set_max_width(320));
        let p2 = enc
            .encode_rgba_if_changed(&frame, 640, 360, false)
            .expect("enc 320")
            .expect("pkt 320");
        assert!(p2.keyframe, "set_max_width must emit IDR");
        assert_eq!((p2.width, p2.height), (320, 180));
        let d2 = dec
            .decode_to_display(2, 2000, &p2.data)
            .expect("dec 320")
            .expect("disp 320");
        assert_eq!((d2.width, d2.height), (320, 180));

        // 动态放大回 480px
        assert!(enc.set_max_width(480));
        let p3 = enc
            .encode_rgba_if_changed(&frame, 640, 360, false)
            .expect("enc 480")
            .expect("pkt 480");
        assert!(p3.keyframe);
        assert_eq!((p3.width, p3.height), (480, 270));
        let d3 = dec
            .decode_to_display(3, 3000, &p3.data)
            .expect("dec 480")
            .expect("disp 480");
        assert_eq!((d3.width, d3.height), (480, 270));
    }

    #[test]
    fn h264_bt709_full_roundtrip_and_still_refinement_fires_once_per_pause() {
        let mut enc = H264Encoder::with_settings_and_color(640, 2000, 30, ColorSpace::Bt709Full)
            .expect("init bt709 encoder");
        assert_eq!(enc.color_space(), ColorSpace::Bt709Full);
        let mut dec = H264Decoder::new().expect("init decoder");

        let f1 = make_frame_rgba(320, 180, 12);
        let p1 = enc
            .encode_rgba_if_changed(&f1, 320, 180, true)
            .expect("enc 1")
            .expect("pkt 1");
        assert!(p1.keyframe);
        let d1 = dec
            .decode_to_display_with_color_into(1, 1000, &p1.data, ColorSpace::Bt709Full, Vec::new())
            .expect("dec 1")
            .expect("disp 1");
        assert_eq!((d1.width, d1.height), (320, 180));

        // 静止不足 600ms 不触发补帧
        assert!(
            enc.encode_still_refinement_if_due(&f1, 320, 180, Instant::now())
                .expect("still early")
                .is_none()
        );

        // 静止超过 600ms 后触发 1 次高清 IDR，且同一静止期不重复触发
        let later = Instant::now() + Duration::from_millis(650);
        let refine = enc
            .encode_still_refinement_if_due(&f1, 320, 180, later)
            .expect("still refine")
            .expect("should emit refinement IDR");
        assert!(refine.keyframe);
        let d_ref_rgba = dec
            .decode_to_rgba_with_color_into(
                2,
                2000,
                &refine.data,
                ColorSpace::Bt709Full,
                Vec::new(),
            )
            .expect("dec refine rgba")
            .expect("disp refine rgba");
        assert_eq!((d_ref_rgba.width, d_ref_rgba.height), (320, 180));
        assert_eq!(d_ref_rgba.rgba.len(), 320 * 180 * 4);
        let d_ref = dec
            .decode_to_display_with_color_into(
                2,
                2000,
                &refine.data,
                ColorSpace::Bt709Full,
                d1.xrgb,
            )
            .expect("dec refine")
            .expect("disp refine");
        assert_eq!((d_ref.width, d_ref.height), (320, 180));
        assert!(
            enc.encode_still_refinement_if_due(&f1, 320, 180, later + Duration::from_secs(1))
                .expect("still second")
                .is_none(),
            "refinement must fire at most once per static pause"
        );

        // 下一次画面变化时自动恢复原码率并安全输出 IDR
        let f2 = make_frame_rgba(320, 180, 55);
        let p3 = enc
            .encode_rgba_if_changed(&f2, 320, 180, false)
            .expect("enc next change")
            .expect("pkt next change");
        assert!(p3.keyframe, "restoring bitrate after still refinement must emit IDR");
        let d3 = dec
            .decode_to_display_with_color_into(3, 3000, &p3.data, ColorSpace::Bt709Full, d_ref.xrgb)
            .expect("dec next change")
            .expect("disp next change");
        assert_eq!((d3.width, d3.height), (320, 180));
    }

    #[test]
    fn recovery_tracker_detects_p_frame_drop_throttles_idr_and_recovers() {
        let mut tracker = VideoRecoveryTracker::new(Duration::from_millis(400));
        let t0 = Instant::now();

        // 初始状态必须等待 IDR，P 帧被拦截并触发一次 IDR 请求
        assert_eq!(
            tracker.on_frame(1, false, t0),
            RecoveryDecision::DropAwaitIdr { request_idr: true }
        );
        // 节流窗口内（100ms）不再重复请求 IDR，防止风暴
        assert_eq!(
            tracker.on_frame(2, false, t0 + Duration::from_millis(100)),
            RecoveryDecision::DropAwaitIdr { request_idr: false }
        );
        assert_eq!(tracker.idr_requests_sent(), 1);

        // 收到 IDR（frame_id=3），恢复正常解码
        assert_eq!(
            tracker.on_frame(3, true, t0 + Duration::from_millis(150)),
            RecoveryDecision::Decode
        );
        assert!(!tracker.is_awaiting_keyframe());

        // 连续 P 帧（frame_id=4）正常解码
        assert_eq!(
            tracker.on_frame(4, false, t0 + Duration::from_millis(183)),
            RecoveryDecision::Decode
        );

        // 乱序旧帧（frame_id=3）静默丢弃
        assert_eq!(
            tracker.on_frame(3, false, t0 + Duration::from_millis(190)),
            RecoveryDecision::DropStale
        );

        // 丢失 frame_id=5，直接收到 frame_id=6（P 帧）：检测到跳号，丢弃并在节流窗口过后请求 IDR
        assert_eq!(
            tracker.on_frame(6, false, t0 + Duration::from_millis(500)),
            RecoveryDecision::DropAwaitIdr { request_idr: true }
        );
        assert!(tracker.is_awaiting_keyframe());
        assert_eq!(tracker.idr_requests_sent(), 2);

        // 后续残缺 P 帧（frame_id=7）继续跳过且不重复发 IDR
        assert_eq!(
            tracker.on_frame(7, false, t0 + Duration::from_millis(550)),
            RecoveryDecision::DropAwaitIdr { request_idr: false }
        );

        // 新 IDR（frame_id=8）到达，闭环恢复
        assert_eq!(
            tracker.on_frame(8, true, t0 + Duration::from_millis(600)),
            RecoveryDecision::Decode
        );
        assert!(!tracker.is_awaiting_keyframe());
        assert_eq!(tracker.skipped_broken_p_frames(), 4);
    }

    #[test]
    fn h264_roundtrip_with_dropped_p_frame_and_idr_recovery_closed_loop() {
        let w = 320;
        let h = 180;
        let mut enc = H264Encoder::with_settings(w, 1500, 30).expect("init encoder");
        let mut dec = H264Decoder::new().expect("init decoder");
        let mut tracker = VideoRecoveryTracker::new(Duration::from_millis(300));
        let mut reuse_buf = Vec::new();
        let t0 = Instant::now();

        // 1) 首帧 IDR 正常编解码
        let f1 = make_frame_rgba(w, h, 10);
        let p1 = enc.encode_rgba(&f1, w, h, true).expect("encode f1");
        assert!(p1.keyframe);
        assert_eq!(tracker.on_frame(1, p1.keyframe, t0), RecoveryDecision::Decode);
        let d1 = dec
            .decode_to_display_into(1, 1000, &p1.data, reuse_buf)
            .expect("decode f1")
            .expect("frame 1 output");
        assert_eq!((d1.width, d1.height), (w, h));
        reuse_buf = d1.xrgb;

        // 2) 编码第 2 帧（P 帧）但模拟网络丢包不发送
        let f2 = make_frame_rgba(w, h, 20);
        let _dropped_p2 = enc.encode_rgba(&f2, w, h, false).expect("encode f2");

        // 3) 第 3 帧（P 帧）到达：恢复追踪器检测到跳号并请求 IDR，不污染解码器
        let f3 = make_frame_rgba(w, h, 30);
        let p3 = enc.encode_rgba(&f3, w, h, false).expect("encode f3");
        assert_eq!(
            tracker.on_frame(3, p3.keyframe, t0 + Duration::from_millis(66)),
            RecoveryDecision::DropAwaitIdr { request_idr: true }
        );

        // 4) 主机收到 RequestKeyframe 后强制输出第 4 帧 IDR，解码器复原并复用缓冲
        let f4 = make_frame_rgba(w, h, 40);
        let p4 = enc.encode_rgba(&f4, w, h, true).expect("encode f4 idr");
        assert!(p4.keyframe);
        assert_eq!(
            tracker.on_frame(4, p4.keyframe, t0 + Duration::from_millis(100)),
            RecoveryDecision::Decode
        );
        let old_cap = reuse_buf.capacity();
        let d4 = dec
            .decode_to_display_into(4, 4000, &p4.data, reuse_buf)
            .expect("decode f4 idr")
            .expect("frame 4 output");
        assert_eq!((d4.width, d4.height), (w, h));
        assert_eq!(d4.xrgb.capacity(), old_cap, "should reuse framebuffer without realloc");
    }

    #[test]
    #[ignore = "run with --release -- --ignored --nocapture"]
    fn bench_h264_720p_encode_decode_roundtrip() {
        let w = 1280;
        let h = 720;
        let mut enc = H264Encoder::with_settings(w, 3000, 30).expect("init encoder");
        let mut dec = H264Decoder::new().expect("init decoder");
        let mut reuse_buf = Vec::new();
        let frames = 10u32;

        let mut total_enc_ms = 0.0;
        let mut total_dec_ms = 0.0;
        let mut total_bytes = 0usize;

        for i in 0..frames {
            let rgba = make_frame_rgba(w, h, (i * 17) as u8);
            let te = Instant::now();
            let pkt = enc.encode_rgba(&rgba, w, h, i == 0).expect("encode 720p");
            total_enc_ms += te.elapsed().as_secs_f64() * 1000.0;
            total_bytes += pkt.data.len();

            let td = Instant::now();
            if let Some(frame) = dec
                .decode_to_display_into((i + 1) as u64, (i as u64) * 33_333, &pkt.data, reuse_buf)
                .expect("decode 720p")
            {
                reuse_buf = frame.xrgb;
            } else {
                reuse_buf = Vec::new();
            }
            total_dec_ms += td.elapsed().as_secs_f64() * 1000.0;
        }

        println!(
            "[BENCH codec 720p] avg encode={:.2}ms | avg decode+xrgb={:.2}ms | avg frame={}B",
            total_enc_ms / frames as f64,
            total_dec_ms / frames as f64,
            total_bytes / frames as usize
        );
    }

    #[test]
    #[ignore = "run with --release -- --ignored --nocapture"]
    fn bench_1080p_h264_encode_decode_rgba_pipeline() {
        let (w, h) = (1920, 1080);
        let mut enc = H264Encoder::with_settings_and_color(w, 6000, 30, ColorSpace::Bt709Full)
            .expect("init 1080p encoder");
        let mut dec = H264Decoder::new().expect("init decoder");
        let mut reuse_rgba = vec![0u8; w * h * 4];
        let frames = 20u32;
        let mut enc_ms = 0.0;
        let mut dec_ms = 0.0;
        let mut total_bytes = 0usize;

        for i in 0..frames {
            let rgba = make_frame_rgba(w, h, (i * 11) as u8);
            let te = Instant::now();
            let pkt = enc.encode_rgba(&rgba, w, h, i == 0).expect("encode 1080p");
            enc_ms += te.elapsed().as_secs_f64() * 1000.0;
            total_bytes += pkt.data.len();

            let td = Instant::now();
            let dims = dec
                .decode_to_rgba_with_color_reuse(
                    (i + 1) as u64,
                    &pkt.data,
                    ColorSpace::Bt709Full,
                    &mut reuse_rgba,
                )
                .expect("decode 1080p");
            dec_ms += td.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(dims, Some((w, h)));
        }
        println!(
            "[BENCH codec 1080p BT.709] avg encode={:.2}ms | avg decode+rgba={:.2}ms | avg frame={}B",
            enc_ms / frames as f64,
            dec_ms / frames as f64,
            total_bytes / frames as usize
        );
    }
}
