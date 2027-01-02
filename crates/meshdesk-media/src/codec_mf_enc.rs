//! Windows Media Foundation 硬件加速 H.264 / HEVC 编码器（`IMFTransform` + `ICodecAPI`）。
//!
//! 优先启用 GPU 硬件 MFT（NVENC / Intel QSV / AMD AMF），通过 `CODECAPI_AVLowLatencyMode` 关闭重排缓冲，
//! 输入复用 `NV12` 缓冲（零每帧堆分配），输出标准 Annex-B 码流，与 macOS VideoToolbox 及 OpenH264 互通。

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use meshdesk_proto::VideoCodecKind;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFTransform, MF_MT_AVG_BITRATE, MF_MT_MPEG2_PROFILE, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_Main,
};
use windows::core::{Interface, VARIANT};

use crate::codec::H264EncodedPacket;
use crate::codec_backend::{CodecBackendKind, VideoEncoderBackend};
use crate::codec_mf_util::{
    MfRuntimeGuard, OutputPoll, activate_mft, async_wait_event, build_video_media_type,
    create_sample_from_bytes, mft_try_process_output, query_output_stream_alloc,
};
use crate::convert::{
    ColorSpace, ScaleLutCache, compute_target_dims, frame_fingerprint_rgba,
    rgba_to_i420_scaled_with_color_cached_into,
};
use crate::h264_nal::{NAL_TYPE_IDR, is_hevc_keyframe_annex_b, nal_unit_type, split_annex_b_nals};
use crate::nv12::i420_to_nv12_into;

const PERIODIC_IDR_INTERVAL_FRAMES: u64 = 180;
const STILL_REFINE_DELAY: Duration = Duration::from_millis(600);
const STILL_REFINE_COOLDOWN: Duration = Duration::from_secs(3);

/// Windows Media Foundation H.264 / HEVC 编码器。
pub struct MfH264Encoder {
    _runtime: MfRuntimeGuard,
    codec: VideoCodecKind,
    mft: Option<IMFTransform>,
    is_async: bool,
    hardware_only: bool,
    provides_samples: bool,
    min_out_bytes: u32,
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    color_space: ColorSpace,
    encoded_dims: Option<(usize, usize)>,
    encoded_frames: u64,
    last_fingerprint: Option<u64>,
    pending_force_idr: bool,
    last_change_at: Instant,
    last_refine_at: Option<Instant>,
    still_refined: bool,
    lut_cache: ScaleLutCache,
    i420_scratch: Vec<u8>,
    nv12_scratch: Vec<u8>,
    annex_b_scratch: Vec<u8>,
}

// SAFETY: MfH264Encoder 独占持有其 COM MFT 实例（COINIT_MULTITHREADED），仅在单编码线程内访问。
unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    /// 创建硬件加速优先的 Media Foundation H.264 编码器（无 GPU 硬编时返回错误供工厂回退 OpenH264）。
    pub fn with_settings(max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace) -> Result<Self> {
        Self::with_codec(VideoCodecKind::H264, max_width, bitrate_kbps, fps, color_space)
    }

    /// 创建指定编码格式（H.264 / HEVC）的 Media Foundation GPU 硬件编码器。
    pub fn with_codec(codec: VideoCodecKind, max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace) -> Result<Self> {
        Self::with_mode(codec, max_width, bitrate_kbps, fps, color_space, true)
    }

    #[cfg(test)]
    pub(crate) fn with_settings_sw_mft(max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace) -> Result<Self> {
        Self::with_mode(VideoCodecKind::H264, max_width, bitrate_kbps, fps, color_space, false)
    }

    fn with_mode(codec: VideoCodecKind, max_width: usize, bitrate_kbps: u32, fps: u8, color_space: ColorSpace, hardware_only: bool) -> Result<Self> {
        let runtime = MfRuntimeGuard::init()?;
        let mut enc = Self {
            _runtime: runtime, codec, mft: None, is_async: false, hardware_only, provides_samples: false,
            min_out_bytes: 256 * 1024, max_width, bitrate_kbps, fps, color_space, encoded_dims: None,
            encoded_frames: 0, last_fingerprint: None, pending_force_idr: true, last_change_at: Instant::now(),
            last_refine_at: None, still_refined: false, lut_cache: ScaleLutCache::default(),
            i420_scratch: Vec::new(), nv12_scratch: Vec::new(), annex_b_scratch: Vec::new(),
        };
        // 启动前做一次真实 MFT 激活探测，无硬编环境立刻暴露并回退至 OpenH264
        enc.rebuild_session(64, 64)?;
        enc.destroy_session();
        Ok(enc)
    }

    fn destroy_session(&mut self) {
        if let Some(mft) = self.mft.take() {
            // SAFETY: 优雅结束流并清空 MFT 内部状态后释放 COM 引用。
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
        self.encoded_dims = None;
    }

    fn rebuild_session(&mut self, width: usize, height: usize) -> Result<()> {
        self.destroy_session();
        let out_subtype = match self.codec {
            VideoCodecKind::Hevc => MFVideoFormat_HEVC,
            _ => MFVideoFormat_H264,
        };
        let (mft, is_async) = activate_mft(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFVideoFormat_NV12,
            out_subtype,
            self.hardware_only,
        )?;

        let fps = u32::from(self.fps.clamp(5, 120));
        let bitrate_bps = self.bitrate_kbps.clamp(400, 100_000) * 1000;

        let out_mt = build_video_media_type(out_subtype, width as u32, height as u32, fps)?;
        // SAFETY: 设置目标码率（H.264 显式指定 Main Profile；HEVC 省略 MPEG2_PROFILE 以兼容各厂商驱动）。
        unsafe {
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            if self.codec != VideoCodecKind::Hevc {
                out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            }
            mft.SetOutputType(0, &out_mt, 0)
                .map_err(|e| anyhow!("encoder SetOutputType({:?}): {e}", self.codec))?;
        }

        let in_mt = build_video_media_type(MFVideoFormat_NV12, width as u32, height as u32, fps)?;
        // SAFETY: 设置 NV12 输入媒体类型。
        unsafe {
            mft.SetInputType(0, &in_mt, 0)
                .map_err(|e| anyhow!("encoder SetInputType(NV12): {e}"))?;
        }

        self.apply_codec_api(&mft, bitrate_bps);
        let (provides, min_bytes) = query_output_stream_alloc(&mft)?;

        // SAFETY: 通知 MFT 开始流式编码。
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| anyhow!("BEGIN_STREAMING: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| anyhow!("START_OF_STREAM: {e}"))?;
        }

        self.mft = Some(mft);
        self.is_async = is_async;
        self.provides_samples = provides;
        self.min_out_bytes = min_bytes;
        self.encoded_dims = Some((width, height));
        Ok(())
    }

    fn apply_codec_api(&self, mft: &IMFTransform, bitrate_bps: u32) {
        let Ok(api) = mft.cast::<ICodecAPI>() else {
            return;
        };
        // SAFETY: 通过 ICodecAPI 开启低延迟模式、CBR 码控与周期 GOP（部分驱动不支持单个属性时静默忽略）。
        unsafe {
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonMeanBitRate,
                &VARIANT::from(bitrate_bps),
            );
            let _ = api.SetValue(
                &CODECAPI_AVEncMPVGOPSize,
                &VARIANT::from(PERIODIC_IDR_INTERVAL_FRAMES as u32),
            );
        }
    }

    fn encode_inner(&mut self, rgba: &[u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize, want_idr: bool) -> Result<H264EncodedPacket> {
        if rgba.len() < src_w.saturating_mul(src_h).saturating_mul(4) {
            bail!("rgba buffer too small for {src_w}x{src_h}");
        }
        if self.mft.is_none() || self.encoded_dims != Some((dst_w, dst_h)) {
            self.rebuild_session(dst_w, dst_h)?;
        }

        rgba_to_i420_scaled_with_color_cached_into(rgba, src_w, src_h, dst_w, dst_h, self.color_space, &mut self.lut_cache, &mut self.i420_scratch);
        i420_to_nv12_into(&self.i420_scratch, dst_w, dst_h, &mut self.nv12_scratch);

        let fps = i64::from(self.fps.clamp(5, 120));
        let dur_100ns = 10_000_000 / fps;
        let pts_100ns = (self.encoded_frames as i64) * dur_100ns;
        let sample = create_sample_from_bytes(&self.nv12_scratch, pts_100ns, dur_100ns)?;

        let mft = self.mft.as_ref().expect("mft initialized");
        if want_idr && let Ok(api) = mft.cast::<ICodecAPI>() {
            // SAFETY: 请求编码器将下一输入帧编为 IDR 关键帧。
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) };
        }

        if self.is_async {
            async_wait_event(mft, false)?;
        }
        // SAFETY: 投递 NV12 输入样本至 MFT。
        unsafe { mft.ProcessInput(0, &sample, 0) }
            .map_err(|e| anyhow!("encoder ProcessInput: {e}"))?;

        if self.is_async {
            async_wait_event(mft, true)?;
        }

        self.annex_b_scratch.clear();
        let mut clean_point = false;
        for _ in 0..4 {
            match mft_try_process_output(
                mft,
                self.provides_samples,
                self.min_out_bytes,
                &mut self.annex_b_scratch,
            )? {
                OutputPoll::GotFrame { clean_point: cp } => {
                    clean_point = cp;
                    break;
                }
                OutputPoll::StreamChange => {
                    let (provides, min_bytes) = query_output_stream_alloc(mft)?;
                    self.provides_samples = provides;
                    self.min_out_bytes = min_bytes;
                }
                OutputPoll::NeedMoreInput => break,
            }
        }

        if self.annex_b_scratch.is_empty() {
            return Ok(H264EncodedPacket {
                width: dst_w as u16,
                height: dst_h as u16,
                keyframe: want_idr,
                data: Bytes::new(),
            });
        }

        let has_idr_nal = if self.codec == VideoCodecKind::Hevc {
            is_hevc_keyframe_annex_b(&self.annex_b_scratch)
        } else {
            split_annex_b_nals(&self.annex_b_scratch)
                .iter()
                .any(|nal| nal_unit_type(nal) == NAL_TYPE_IDR)
        };
        self.pending_force_idr = false;
        self.encoded_frames += 1;
        Ok(H264EncodedPacket {
            width: dst_w as u16,
            height: dst_h as u16,
            keyframe: clean_point || has_idr_nal || want_idr,
            data: Bytes::copy_from_slice(&self.annex_b_scratch),
        })
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

impl VideoEncoderBackend for MfH264Encoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::WindowsMediaFoundation
    }

    fn codec_kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        if bitrate_kbps == self.bitrate_kbps && fps == self.fps {
            return Ok(());
        }
        let fps_changed = fps != self.fps;
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        self.still_refined = false;
        self.pending_force_idr = true;
        if fps_changed {
            if let Some((w, h)) = self.encoded_dims {
                self.rebuild_session(w, h)?;
            }
        } else if let Some(mft) = &self.mft {
            let bps = self.bitrate_kbps.clamp(400, 100_000) * 1000;
            self.apply_codec_api(mft, bps);
        }
        Ok(())
    }

    fn set_max_width(&mut self, max_width: usize) -> bool {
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

    fn force_keyframe(&mut self) {
        self.last_fingerprint = None;
        self.pending_force_idr = true;
        self.still_refined = false;
        self.last_change_at = Instant::now();
    }

    fn encode_rgba_if_changed(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<Option<H264EncodedPacket>> {
        let (dst_w, dst_h) = compute_target_dims(src_w, src_h, self.max_width);
        let dims_changed = self.encoded_dims.is_some_and(|prev| prev != (dst_w, dst_h));
        let periodic = self.encoded_frames.is_multiple_of(PERIODIC_IDR_INTERVAL_FRAMES);
        let need_idr = force_idr || self.pending_force_idr || dims_changed || periodic;
        let fp = frame_fingerprint_rgba(rgba, src_w, src_h);
        if !need_idr && self.last_fingerprint == Some(fp) {
            return Ok(None);
        }
        let pkt = self.encode_inner(rgba, src_w, src_h, dst_w, dst_h, need_idr)?;
        if !pkt.data.is_empty() {
            self.last_fingerprint = Some(fp);
            self.last_change_at = Instant::now();
            self.still_refined = false;
        }
        Ok(Some(pkt))
    }

    fn encode_still_refinement_if_due(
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
        if let Some(prev) = self.last_refine_at
            && now.saturating_duration_since(prev) < STILL_REFINE_COOLDOWN
        {
            return Ok(None);
        }
        let (dst_w, dst_h) = compute_target_dims(src_w, src_h, self.max_width);
        let pkt = self.encode_inner(rgba, src_w, src_h, dst_w, dst_h, true)?;
        self.still_refined = true;
        self.last_refine_at = Some(now);
        Ok((!pkt.data.is_empty()).then_some(pkt))
    }
}
