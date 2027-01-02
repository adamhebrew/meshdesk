//! macOS VideoToolbox 硬件加速 H.264 / HEVC 编码器（`VTCompressionSession`）。
use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use meshdesk_proto::VideoCodecKind;

use crate::codec::H264EncodedPacket;
use crate::codec_backend::{CodecBackendKind, VideoEncoderBackend};
use crate::codec_vt_ffi::*;
use crate::convert::{compute_target_dims, frame_fingerprint_rgba};
use crate::h264_nal::avcc_to_annex_b_into;

const PERIODIC_IDR_INTERVAL_FRAMES: u64 = 180;
const STILL_REFINE_DELAY: Duration = Duration::from_millis(600);
const STILL_REFINE_COOLDOWN: Duration = Duration::from_secs(3);

struct EncodeCallbackCtx<'a> {
    codec: VideoCodecKind,
    avcc: &'a mut Vec<u8>,
    annex_b: &'a mut Vec<u8>,
    keyframe: bool,
    status: i32,
    wrote: bool,
}

unsafe extern "C" fn vt_encode_callback(
    _output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: u32,
    sample_buffer: *const c_void,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: source_frame_ref_con 指向同步 EncodeFrame+CompleteFrames 期间存活的 EncodeCallbackCtx。
    let ctx = unsafe { &mut *source_frame_ref_con.cast::<EncodeCallbackCtx<'_>>() };
    ctx.status = status;
    if status != 0 || sample_buffer.is_null() {
        return;
    }

    // SAFETY: 读取帧附件判断是否为同步关键帧（NotSync 缺省或为 false 表示 IDR）。
    let is_keyframe = unsafe {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
        if attachments.is_null() || CFArrayGetCount(attachments) == 0 {
            true
        } else {
            let dict = CFArrayGetValueAtIndex(attachments, 0);
            if dict.is_null() {
                true
            } else {
                let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                not_sync.is_null() || CFBooleanGetValue(not_sync) == 0
            }
        }
    };
    ctx.keyframe = is_keyframe;

    let mut nal_len_size: i32 = 4;
    let mut params: [&[u8]; 3] = [&[], &[], &[]];
    let mut param_len = 0usize;
    // SAFETY: 提取 H.264 (SPS/PPS) 或 HEVC (VPS/SPS/PPS) 参数集与 AVCC/HVCC 码流字节。
    unsafe {
        let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
        if !fmt.is_null() && is_keyframe {
            let get_ps = match ctx.codec {
                VideoCodecKind::Hevc => CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
                _ => CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
            };
            let (mut ptr, mut sz, mut cnt) = (std::ptr::null(), 0usize, 0usize);
            if get_ps(fmt, 0, &raw mut ptr, &raw mut sz, &raw mut cnt, &raw mut nal_len_size) == 0 && !ptr.is_null() && sz > 0 {
                params[0] = std::slice::from_raw_parts(ptr, sz);
                param_len = 1;
                for (idx, slot) in params.iter_mut().enumerate().take(cnt.min(3)).skip(1) {
                    let (mut p_ptr, mut p_sz) = (std::ptr::null(), 0usize);
                    if get_ps(fmt, idx, &raw mut p_ptr, &raw mut p_sz, std::ptr::null_mut(), std::ptr::null_mut()) == 0 && !p_ptr.is_null() && p_sz > 0 {
                        *slot = std::slice::from_raw_parts(p_ptr, p_sz);
                        param_len = idx + 1;
                    }
                }
            }
        }
        let block = CMSampleBufferGetDataBuffer(sample_buffer);
        if block.is_null() { return; }
        let total_len = CMBlockBufferGetDataLength(block);
        if total_len == 0 { return; }
        ctx.avcc.resize(total_len, 0);
        if CMBlockBufferCopyDataBytes(block, 0, total_len, ctx.avcc.as_mut_ptr().cast::<c_void>()) != 0 { return; }
    }
    ctx.wrote = avcc_to_annex_b_into(ctx.avcc, nal_len_size.max(1) as usize, &params[..param_len], ctx.annex_b);
}

/// macOS VideoToolbox 硬件 H.264 / HEVC 编码器。
pub struct VtH264Encoder {
    codec: VideoCodecKind,
    session: *mut c_void,
    pixel_buf: *mut c_void,
    pixel_buf_dims: (usize, usize),
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    encoded_dims: Option<(usize, usize)>,
    encoded_frames: u64,
    last_fingerprint: Option<u64>,
    pending_force_idr: bool,
    last_change_at: Instant,
    last_refine_at: Option<Instant>,
    still_refined: bool,
    avcc_scratch: Vec<u8>,
    annex_b_scratch: Vec<u8>,
}

// SAFETY: VtH264Encoder 独占持有的 VTCompressionSession/CVPixelBuffer 仅在同一拥有线程内访问。
unsafe impl Send for VtH264Encoder {}

impl VtH264Encoder {
    pub fn with_settings(max_width: usize, bitrate_kbps: u32, fps: u8) -> Result<Self> {
        Self::with_codec(VideoCodecKind::H264, max_width, bitrate_kbps, fps)
    }

    pub fn with_codec(codec: VideoCodecKind, max_width: usize, bitrate_kbps: u32, fps: u8) -> Result<Self> {
        let mut enc = Self {
            codec, session: std::ptr::null_mut(), pixel_buf: std::ptr::null_mut(), pixel_buf_dims: (0, 0),
            max_width, bitrate_kbps, fps, encoded_dims: None, encoded_frames: 0, last_fingerprint: None,
            pending_force_idr: true, last_change_at: Instant::now(), last_refine_at: None, still_refined: false,
            avcc_scratch: Vec::new(), annex_b_scratch: Vec::new(),
        };
        enc.create_session(64, 64)?;
        enc.destroy_session();
        Ok(enc)
    }

    fn destroy_session(&mut self) {
        if !self.session.is_null() {
            // SAFETY: 销毁不再使用的 VTCompressionSession。
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast_const());
            }
            self.session = std::ptr::null_mut();
            self.encoded_dims = None;
        }
    }

    fn create_session(&mut self, width: usize, height: usize) -> Result<()> {
        self.destroy_session();
        // SAFETY: 启用硬件加速标志并创建低延迟实时 H.264 编码会话。
        let spec = unsafe {
            cf_dict(&[kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder], &[kCFBooleanTrue])
        };
        let codec_type = if self.codec == VideoCodecKind::Hevc { K_CM_VIDEO_CODEC_TYPE_HEVC } else { K_CM_VIDEO_CODEC_TYPE_H264 };
        let mut session: *mut c_void = std::ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                std::ptr::null(), width as i32, height as i32, codec_type,
                spec.as_ref().map_or(std::ptr::null(), CfGuard::as_ptr), std::ptr::null(), std::ptr::null(),
                Some(vt_encode_callback), std::ptr::null_mut(), &raw mut session,
            )
        };
        if status != 0 || session.is_null() {
            bail!("VTCompressionSessionCreate({:?}) failed (osstatus={status})", self.codec);
        }
        self.session = session;
        self.encoded_dims = Some((width, height));
        self.apply_session_properties()?;
        let prep = unsafe { VTCompressionSessionPrepareToEncodeFrames(self.session) };
        if prep != 0 {
            self.destroy_session();
            bail!("VTCompressionSessionPrepareToEncodeFrames failed (osstatus={prep})");
        }
        Ok(())
    }

    fn apply_session_properties(&self) -> Result<()> {
        if self.session.is_null() { return Ok(()); }
        let br_num = cf_number_i32((self.bitrate_kbps.clamp(400, 100_000) * 1000) as i32).ok_or_else(|| anyhow!("cf_number bitrate failed"))?;
        let fps_num = cf_number_i32(self.fps.clamp(5, 120) as i32).ok_or_else(|| anyhow!("cf_number fps failed"))?;
        let kf_num = cf_number_i32(PERIODIC_IDR_INTERVAL_FRAMES as i32).ok_or_else(|| anyhow!("cf_number kf failed"))?;
        let delay_num = cf_number_i32(1).ok_or_else(|| anyhow!("cf_number delay failed"))?;
        // SAFETY: 设置实时低延迟编码、关闭 B 帧重排、MaxFrameDelay=1 与 Main Profile。
        unsafe {
            let profile = if self.codec == VideoCodecKind::Hevc { kVTProfileLevel_HEVC_Main_AutoLevel } else { kVTProfileLevel_H264_Main_AutoLevel };
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_MaxFrameDelayCount, delay_num.as_ptr());
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_ProfileLevel, profile);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AverageBitRate, br_num.as_ptr());
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_ExpectedFrameRate, fps_num.as_ptr());
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_MaxKeyFrameInterval, kf_num.as_ptr());
        }
        Ok(())
    }

    fn ensure_pixel_buffer(&mut self, src_w: usize, src_h: usize) -> Result<()> {
        if !self.pixel_buf.is_null() && self.pixel_buf_dims == (src_w, src_h) {
            return Ok(());
        }
        if !self.pixel_buf.is_null() {
            // SAFETY: 释放旧尺寸的 CVPixelBuffer。
            unsafe { CVPixelBufferRelease(self.pixel_buf) };
            self.pixel_buf = std::ptr::null_mut();
            self.pixel_buf_dims = (0, 0);
        }
        let empty_io = cf_dict(&[], &[]);
        let attrs = empty_io.as_ref().and_then(|io| unsafe {
            cf_dict(&[kCVPixelBufferIOSurfacePropertiesKey], &[io.as_ptr()])
        });
        let mut pb: *mut c_void = std::ptr::null_mut();
        // SAFETY: 创建 IOSurface 支持的 32BGRA CVPixelBuffer 供硬编直接读取。
        let st = unsafe {
            CVPixelBufferCreate(
                std::ptr::null(), src_w, src_h, K_CV_PIXEL_FORMAT_32BGRA,
                attrs.as_ref().map_or(std::ptr::null(), CfGuard::as_ptr), &raw mut pb,
            )
        };
        if st != 0 || pb.is_null() {
            bail!("CVPixelBufferCreate failed (osstatus={st})");
        }
        self.pixel_buf = pb;
        self.pixel_buf_dims = (src_w, src_h);
        Ok(())
    }

    fn encode_inner(&mut self, rgba: &[u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize, want_idr: bool) -> Result<H264EncodedPacket> {
        if rgba.len() < src_w.saturating_mul(src_h).saturating_mul(4) {
            bail!("rgba buffer too small for {src_w}x{src_h}");
        }
        if self.session.is_null() || self.encoded_dims != Some((dst_w, dst_h)) {
            self.create_session(dst_w, dst_h)?;
        }
        self.ensure_pixel_buffer(src_w, src_h)?;

        // SAFETY: 锁定自持 CVPixelBuffer 写入 BGRA 像素数据后立即解锁。
        unsafe {
            let lock_st = CVPixelBufferLockBaseAddress(self.pixel_buf, 0);
            if lock_st != 0 {
                bail!("CVPixelBufferLockBaseAddress failed (osstatus={lock_st})");
            }
            let base = CVPixelBufferGetBaseAddress(self.pixel_buf);
            let stride = CVPixelBufferGetBytesPerRow(self.pixel_buf);
            if !base.is_null() && stride >= src_w * 4 {
                let dst = std::slice::from_raw_parts_mut(base, stride * src_h);
                copy_rgba_to_bgra_strided(rgba, src_w, src_h, dst, stride);
            }
            let _ = CVPixelBufferUnlockBaseAddress(self.pixel_buf, 0);
        }

        let frame_props = if want_idr {
            unsafe { cf_dict(&[kVTEncodeFrameOptionKey_ForceKeyFrame], &[kCFBooleanTrue]) }
        } else {
            None
        };
        let fps = self.fps.clamp(5, 120) as i32;
        let mut ctx = EncodeCallbackCtx {
            codec: self.codec, avcc: &mut self.avcc_scratch, annex_b: &mut self.annex_b_scratch,
            keyframe: false, status: 0, wrote: false,
        };
        let mut info_flags: u32 = 0;

        // SAFETY: 同步提交帧并调用 CompleteFrames 确保回调在 ctx 栈生命周期内完成。
        let enc_st = unsafe {
            VTCompressionSessionEncodeFrame(
                self.session, self.pixel_buf, CMTime::make(self.encoded_frames as i64, fps),
                CMTime::make(1, fps), frame_props.as_ref().map_or(std::ptr::null(), CfGuard::as_ptr),
                (&raw mut ctx).cast::<c_void>(), &raw mut info_flags,
            )
        };
        if enc_st != 0 {
            bail!("VTCompressionSessionEncodeFrame failed (osstatus={enc_st})");
        }
        let comp_st = unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID) };
        if comp_st != 0 {
            bail!("VTCompressionSessionCompleteFrames failed (osstatus={comp_st})");
        }
        let (cb_status, cb_wrote, cb_keyframe) = (ctx.status, ctx.wrote, ctx.keyframe);
        if cb_status != 0 {
            bail!("VTCompressionOutputCallback error (osstatus={cb_status})");
        }
        if !cb_wrote || self.annex_b_scratch.is_empty() {
            return Ok(H264EncodedPacket { width: dst_w as u16, height: dst_h as u16, keyframe: want_idr, data: Bytes::new() });
        }

        self.pending_force_idr = false;
        self.encoded_frames += 1;
        Ok(H264EncodedPacket {
            width: dst_w as u16, height: dst_h as u16,
            keyframe: cb_keyframe || want_idr, data: Bytes::copy_from_slice(&self.annex_b_scratch),
        })
    }
}

impl Drop for VtH264Encoder {
    fn drop(&mut self) {
        self.destroy_session();
        if !self.pixel_buf.is_null() {
            // SAFETY: 释放持有的 CVPixelBuffer。
            unsafe { CVPixelBufferRelease(self.pixel_buf) };
        }
    }
}

impl VideoEncoderBackend for VtH264Encoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::MacosVideoToolbox
    }
    fn codec_kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        if bitrate_kbps == self.bitrate_kbps && fps == self.fps {
            return Ok(());
        }
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        self.still_refined = false;
        self.pending_force_idr = true;
        self.apply_session_properties()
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

    fn encode_rgba_if_changed(&mut self, rgba: &[u8], src_w: usize, src_h: usize, force_idr: bool) -> Result<Option<H264EncodedPacket>> {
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

    fn encode_still_refinement_if_due(&mut self, rgba: &[u8], src_w: usize, src_h: usize, now: Instant) -> Result<Option<H264EncodedPacket>> {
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
