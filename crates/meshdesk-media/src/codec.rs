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
    compute_target_dims, frame_fingerprint_rgba, rgba8_to_xrgb_u32, rgba_to_i420_scaled_into,
};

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
/// - 内置静止画面指纹检测，桌面无变化时跳过转换与编码。
pub struct H264Encoder {
    encoder: Encoder,
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    encoded_frames: u64,
    yuv_scratch: Vec<u8>,
    last_fingerprint: Option<u64>,
}

impl H264Encoder {
    pub fn new(max_width: usize) -> Result<Self> {
        Self::with_settings(max_width, 4000, 30)
    }

    pub fn with_settings(max_width: usize, bitrate_kbps: u32, fps: u8) -> Result<Self> {
        let encoder = Self::build_encoder(bitrate_kbps, fps)?;
        Ok(Self {
            encoder,
            max_width,
            bitrate_kbps,
            fps,
            encoded_frames: 0,
            yuv_scratch: Vec::new(),
            last_fingerprint: None,
        })
    }

    fn build_encoder(bitrate_kbps: u32, fps: u8) -> Result<Encoder> {
        let bps = bitrate_kbps.clamp(400, 20_000) * 1000;
        let hz = fps.clamp(5, 60) as f32;
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bps))
            .max_frame_rate(FrameRate::from_hz(hz))
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(true)
            // 严格限制最多 2 个编码线程，避免软件编码打满宿主全部核心
            .num_threads(2);

        Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|e| anyhow!("failed to init openh264 encoder: {e}"))
    }

    /// 运行时动态调整码率与帧率（ABR 触发时调用），并立即强制输出 IDR 关键帧。
    pub fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        if bitrate_kbps == self.bitrate_kbps && fps == self.fps {
            return Ok(());
        }
        self.encoder = Self::build_encoder(bitrate_kbps, fps)?;
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        self.last_fingerprint = None;
        self.encoder.force_intra_frame();
        Ok(())
    }

    /// 强制下一帧编码为 IDR 关键帧（同时清除静止帧缓存）。
    pub fn force_keyframe(&mut self) {
        self.last_fingerprint = None;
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
        let fp = frame_fingerprint_rgba(rgba, src_w, src_h);
        if !force_idr && self.last_fingerprint == Some(fp) {
            return Ok(None);
        }
        let pkt = self.encode_rgba_inner(rgba, src_w, src_h, force_idr)?;
        self.last_fingerprint = Some(fp);
        Ok(Some(pkt))
    }

    /// 无条件编码一帧 RGBA 画面为 H.264 Annex-B 码流。
    pub fn encode_rgba(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<H264EncodedPacket> {
        let pkt = self.encode_rgba_inner(rgba, src_w, src_h, force_idr)?;
        self.last_fingerprint = Some(frame_fingerprint_rgba(rgba, src_w, src_h));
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
        rgba_to_i420_scaled_into(rgba, src_w, src_h, dst_w, dst_h, &mut self.yuv_scratch);

        let y_size = dst_w * dst_h;
        let uv_size = (dst_w / 2) * (dst_h / 2);
        let yuv = ReusableI420 {
            width: dst_w,
            height: dst_h,
            y: &self.yuv_scratch[..y_size],
            u: &self.yuv_scratch[y_size..y_size + uv_size],
            v: &self.yuv_scratch[y_size + uv_size..y_size + uv_size * 2],
        };

        // 首帧、显式请求或每 60 帧定期插入关键帧，确保丢包后能快速恢复画面
        let is_periodic_idr = self.encoded_frames % 60 == 0;
        if force_idr || is_periodic_idr {
            self.encoder.force_intra_frame();
        }

        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| anyhow!("openh264 encode failed: {e}"))?;
        let data = bitstream.to_vec();
        let keyframe = force_idr || is_periodic_idr;
        self.encoded_frames += 1;

        Ok(H264EncodedPacket {
            width: dst_w as u16,
            height: dst_h as u16,
            keyframe,
            data: Bytes::from(data),
        })
    }
}

/// 跨平台 H.264 Annex-B 解码器（自动回收分辨率缩小后的冗余缓冲区内存）。
pub struct H264Decoder {
    decoder: Decoder,
    rgba_scratch: Vec<u8>,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let decoder =
            Decoder::new().map_err(|e| anyhow!("failed to init openh264 decoder: {e}"))?;
        Ok(Self {
            decoder,
            rgba_scratch: Vec::new(),
        })
    }

    /// 解码一帧 H.264 Annex-B 码流为 `0x00RRGGBB` 缓冲。
    pub fn decode_to_display(
        &mut self,
        frame_id: u64,
        pts_us: u64,
        annex_b: &[u8],
    ) -> Result<Option<DecodedDisplayFrame>> {
        let mut last_dims = None;

        for nal in nal_units(annex_b) {
            if let Ok(Some(yuv)) = self.decoder.decode(nal) {
                let (w, h) = yuv.dimensions();
                let needed = w * h * 4;
                if self.rgba_scratch.len() != needed {
                    self.rgba_scratch.resize(needed, 0);
                    if self.rgba_scratch.capacity() > needed.saturating_mul(2) {
                        self.rgba_scratch.shrink_to(needed);
                    }
                }
                yuv.write_rgba8(&mut self.rgba_scratch);
                last_dims = Some((w, h));
            }
        }

        let Some((width, height)) = last_dims else {
            return Ok(None);
        };

        let mut xrgb = Vec::with_capacity(width * height);
        rgba8_to_xrgb_u32(&self.rgba_scratch, &mut xrgb);

        Ok(Some(DecodedDisplayFrame {
            frame_id,
            pts_us,
            width,
            height,
            xrgb,
        }))
    }
}
