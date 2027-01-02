//! Windows Media Foundation 硬件加速 H.264 / HEVC 解码器（`IMFTransform`）。
//!
//! 接收标准 Annex-B H.264 / HEVC 码流，启用低延迟解码输出 `MFVideoFormat_NV12`，
//! 自动响应 `MF_E_TRANSFORM_STREAM_CHANGE` 更新协商分辨率与行步长；
//! 通过 `decode_to_planar_reuse` 零转色直出紧凑 NV12 平面供 GPU Shader 渲染。

use anyhow::{Result, anyhow};
use meshdesk_proto::VideoCodecKind;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFTransform, MFT_CATEGORY_VIDEO_DECODER,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12,
};
use windows::core::{Interface, VARIANT};

use crate::codec_backend::{CodecBackendKind, VideoDecoderBackend};
use crate::codec_mf_util::{
    MfRuntimeGuard, OutputPoll, activate_mft, async_wait_event, build_video_media_type,
    create_sample_from_bytes, mft_try_process_output, query_output_stream_alloc,
    read_output_video_layout, select_output_subtype,
};
use crate::convert::ColorSpace;
use crate::nv12::nv12_to_rgba8_with_color_into;
use crate::planar::{PlanarFrameLayout, pack_nv12_strided_into};

/// Windows Media Foundation H.264 / HEVC 解码器。
pub struct MfH264Decoder {
    _runtime: MfRuntimeGuard,
    codec: VideoCodecKind,
    mft: Option<IMFTransform>,
    is_async: bool,
    provides_samples: bool,
    min_out_bytes: u32,
    out_layout: (usize, usize, usize), // (width, height, stride)
    nv12_scratch: Vec<u8>,
}

// SAFETY: MfH264Decoder 独占持有其 COM MFT 实例（COINIT_MULTITHREADED），仅在单解码线程内访问。
unsafe impl Send for MfH264Decoder {}

impl MfH264Decoder {
    /// 创建指定编码格式（H.264 / HEVC）的 Media Foundation GPU 硬件解码器。
    pub fn with_codec(codec: VideoCodecKind) -> Result<Self> {
        Self::with_mode(codec, true)
    }

    #[cfg(test)]
    pub(crate) fn new_sw_mft() -> Result<Self> {
        Self::with_mode(VideoCodecKind::H264, false)
    }

    fn with_mode(codec: VideoCodecKind, hardware_only: bool) -> Result<Self> {
        let runtime = MfRuntimeGuard::init()?;
        let in_subtype = match codec {
            VideoCodecKind::Hevc => MFVideoFormat_HEVC,
            _ => MFVideoFormat_H264,
        };
        let (mft, is_async) = activate_mft(
            MFT_CATEGORY_VIDEO_DECODER,
            in_subtype,
            MFVideoFormat_NV12,
            hardware_only,
        )?;

        if let Ok(api) = mft.cast::<ICodecAPI>() {
            // SAFETY: 开启解码器低延迟模式，避免内部帧重排引入多帧缓冲延迟。
            let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)) };
        }

        let in_mt = build_video_media_type(in_subtype, 0, 0, 0)?;
        // SAFETY: 为解码器设置压缩输入媒体类型并选择 NV12 输出。
        unsafe {
            mft.SetInputType(0, &in_mt, 0)
                .map_err(|e| anyhow!("decoder SetInputType({codec:?}): {e}"))?;
        }
        select_output_subtype(&mft, MFVideoFormat_NV12)?;
        let (provides_samples, min_out_bytes) = query_output_stream_alloc(&mft)?;
        let out_layout = read_output_video_layout(&mft).unwrap_or((0, 0, 0));

        // SAFETY: 通知解码 MFT 开始流式解码。
        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| anyhow!("decoder BEGIN_STREAMING: {e}"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| anyhow!("decoder START_OF_STREAM: {e}"))?;
        }

        Ok(Self {
            _runtime: runtime,
            codec,
            mft: Some(mft),
            is_async,
            provides_samples,
            min_out_bytes,
            out_layout,
            nv12_scratch: Vec::new(),
        })
    }

    fn handle_stream_change(&mut self) -> Result<()> {
        let mft = self.mft.as_ref().expect("mft initialized");
        select_output_subtype(mft, MFVideoFormat_NV12)?;
        let (provides, min_bytes) = query_output_stream_alloc(mft)?;
        self.provides_samples = provides;
        self.min_out_bytes = min_bytes;
        self.out_layout = read_output_video_layout(mft)?;
        Ok(())
    }

    fn decode_to_nv12_scratch(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
    ) -> Result<Option<(usize, usize, usize)>> {
        if annex_b.is_empty() {
            return Ok(None);
        }
        let sample = create_sample_from_bytes(annex_b, (frame_id as i64) * 10_000, 10_000)?;
        let mft = self.mft.as_ref().expect("mft initialized");
        if self.is_async {
            async_wait_event(mft, false)?;
        }
        // SAFETY: 投递 Annex-B 压缩样本至解码 MFT。
        unsafe { mft.ProcessInput(0, &sample, 0) }
            .map_err(|e| anyhow!("decoder ProcessInput(frame {frame_id}): {e}"))?;

        if self.is_async {
            async_wait_event(mft, true)?;
        }

        let mut got_frame = false;
        for _ in 0..4 {
            let mft = self.mft.as_ref().expect("mft initialized");
            match mft_try_process_output(
                mft,
                self.provides_samples,
                self.min_out_bytes,
                &mut self.nv12_scratch,
            )? {
                OutputPoll::GotFrame { .. } => {
                    got_frame = true;
                    break;
                }
                OutputPoll::StreamChange => {
                    self.handle_stream_change()?;
                }
                OutputPoll::NeedMoreInput => break,
            }
        }

        if !got_frame || self.nv12_scratch.is_empty() {
            return Ok(None);
        }
        if self.out_layout.0 == 0 || self.out_layout.1 == 0 {
            let mft = self.mft.as_ref().expect("mft initialized");
            self.out_layout = read_output_video_layout(mft)?;
        }
        Ok(Some(self.out_layout))
    }
}

impl Drop for MfH264Decoder {
    fn drop(&mut self) {
        if let Some(mft) = self.mft.take() {
            // SAFETY: 优雅结束流并清空 MFT 状态后释放 COM 引用。
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
    }
}

impl VideoDecoderBackend for MfH264Decoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::WindowsMediaFoundation
    }

    fn codec_kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        let Some((w, h, stride)) = self.decode_to_nv12_scratch(frame_id, annex_b)? else {
            return Ok(None);
        };
        if !nv12_to_rgba8_with_color_into(
            &self.nv12_scratch,
            w,
            h,
            stride,
            color_space,
            out_rgba,
        ) {
            return Ok(None);
        }
        Ok(Some((w, h)))
    }

    fn decode_to_planar_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        let Some((w, h, stride)) = self.decode_to_nv12_scratch(frame_id, annex_b)? else {
            return Ok(None);
        };
        Ok(pack_nv12_strided_into(
            &self.nv12_scratch,
            w,
            h,
            stride,
            color_space,
            out_planar,
        ))
    }
}
