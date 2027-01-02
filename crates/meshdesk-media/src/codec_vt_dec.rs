//! macOS VideoToolbox 硬件加速 H.264 / HEVC 解码器（`VTDecompressionSession`）。
//!
//! 同步零重排解码输出 `32BGRA` 并原地反交错写入 `out_rgba` 复用缓冲池，零每帧堆分配；
//! 自动解析 Annex-B H.264 (SPS/PPS) 与 HEVC (VPS/SPS/PPS) 参数集变化重建解码会话。

use std::ffi::c_void;

use anyhow::{Result, anyhow, bail};
use meshdesk_proto::VideoCodecKind;

use crate::codec_backend::{CodecBackendKind, VideoDecoderBackend};
use crate::codec_vt_ffi::*;
use crate::convert::ColorSpace;
use crate::h264_nal::{
    annex_b_to_avcc_into, extract_hevc_vps_sps_pps, extract_sps_pps, hevc_annex_b_to_hvcc_into,
};

/// 将 `CVPixelBuffer`（`32BGRA`，带行步长 `src_stride`）按行 B↔R 互换写入紧密排列的 RGBA8 缓冲。
fn copy_bgra_strided_to_rgba(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    out_rgba: &mut Vec<u8>,
) {
    let row_bytes = width * 4;
    out_rgba.resize(row_bytes * height, 0);
    for y in 0..height {
        let srow = &src[y * src_stride..y * src_stride + row_bytes];
        let drow = &mut out_rgba[y * row_bytes..(y + 1) * row_bytes];
        for (s, d) in srow
            .as_chunks::<4>()
            .0
            .iter()
            .zip(drow.as_chunks_mut::<4>().0.iter_mut())
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
}

struct DecodeCallbackCtx<'a> {
    out_rgba: &'a mut Vec<u8>,
    dims: Option<(usize, usize)>,
    status: i32,
}

unsafe extern "C" fn vt_decode_callback(
    _ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    _info_flags: u32,
    image_buffer: *mut c_void,
    _pts: CMTime,
    _dur: CMTime,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: source_frame_ref_con 指向同步 DecodeFrame 期间存活的 DecodeCallbackCtx。
    let ctx = unsafe { &mut *source_frame_ref_con.cast::<DecodeCallbackCtx<'_>>() };
    ctx.status = status;
    if status != 0 || image_buffer.is_null() {
        return;
    }

    // SAFETY: 只读锁定解码输出 CVPixelBuffer 并反交错写入复用 RGBA8 缓冲。
    unsafe {
        if CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return;
        }
        let w = CVPixelBufferGetWidth(image_buffer);
        let h = CVPixelBufferGetHeight(image_buffer);
        let stride = CVPixelBufferGetBytesPerRow(image_buffer);
        let base = CVPixelBufferGetBaseAddress(image_buffer);
        if !base.is_null() && w > 0 && h > 0 && stride >= w * 4 {
            let src = std::slice::from_raw_parts(base, stride * h);
            copy_bgra_strided_to_rgba(src, stride, w, h, ctx.out_rgba);
            ctx.dims = Some((w, h));
        }
        let _ = CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
}

/// macOS VideoToolbox 硬件 H.264 / HEVC 解码器。
pub struct VtH264Decoder {
    codec: VideoCodecKind,
    session: *mut c_void,
    format_desc: *const c_void,
    last_vps: Vec<u8>,
    last_sps: Vec<u8>,
    last_pps: Vec<u8>,
    avcc_scratch: Vec<u8>,
}

// SAFETY: VtH264Decoder 独占持有的 VTDecompressionSession 仅在单解码线程内访问。
unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    pub fn new() -> Result<Self> {
        Self::with_codec(VideoCodecKind::H264)
    }

    pub fn with_codec(codec: VideoCodecKind) -> Result<Self> {
        Ok(Self {
            codec,
            session: std::ptr::null_mut(),
            format_desc: std::ptr::null(),
            last_vps: Vec::new(),
            last_sps: Vec::new(),
            last_pps: Vec::new(),
            avcc_scratch: Vec::new(),
        })
    }

    fn destroy_session(&mut self) {
        if !self.session.is_null() {
            // SAFETY: 销毁旧的解码会话。
            unsafe {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast_const());
            }
            self.session = std::ptr::null_mut();
        }
        if !self.format_desc.is_null() {
            // SAFETY: 释放旧的格式描述。
            unsafe { CFRelease(self.format_desc) };
            self.format_desc = std::ptr::null();
        }
    }

    fn rebuild_session(&mut self, vps: Option<&[u8]>, sps: &[u8], pps: &[u8]) -> Result<()> {
        self.destroy_session();
        let mut fmt: *const c_void = std::ptr::null();
        let fmt_st = if self.codec == VideoCodecKind::Hevc {
            let vps_bytes = vps.ok_or_else(|| anyhow!("HEVC format description missing VPS"))?;
            let ptrs = [vps_bytes.as_ptr(), sps.as_ptr(), pps.as_ptr()];
            let sizes = [vps_bytes.len(), sps.len(), pps.len()];
            // SAFETY: 从 VPS/SPS/PPS 构建 HEVC CMVideoFormatDescription。
            unsafe {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    std::ptr::null(), 3, ptrs.as_ptr(), sizes.as_ptr(), 4, std::ptr::null(), &raw mut fmt,
                )
            }
        } else {
            let ptrs = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            // SAFETY: 从 SPS/PPS 构建 H.264 CMVideoFormatDescription。
            unsafe {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    std::ptr::null(), 2, ptrs.as_ptr(), sizes.as_ptr(), 4, &raw mut fmt,
                )
            }
        };
        if fmt_st != 0 || fmt.is_null() {
            bail!("CMVideoFormatDescriptionCreate({:?}) failed (osstatus={fmt_st})", self.codec);
        }

        let dec_spec = unsafe {
            cf_dict(&[kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder], &[kCFBooleanTrue])
        };
        let bgra_num = cf_number_i32(K_CV_PIXEL_FORMAT_32BGRA as i32)
            .ok_or_else(|| anyhow!("cf_number bgra failed"))?;
        let dst_attrs = unsafe { cf_dict(&[kCVPixelBufferPixelFormatTypeKey], &[bgra_num.as_ptr()]) };
        let cb_rec = VTDecompressionOutputCallbackRecord {
            decompression_output_callback: Some(vt_decode_callback),
            decompression_output_ref_con: std::ptr::null_mut(),
        };

        let mut session: *mut c_void = std::ptr::null_mut();
        let st = unsafe {
            VTDecompressionSessionCreate(
                std::ptr::null(), fmt,
                dec_spec.as_ref().map_or(std::ptr::null(), CfGuard::as_ptr),
                dst_attrs.as_ref().map_or(std::ptr::null(), CfGuard::as_ptr),
                &raw const cb_rec, &raw mut session,
            )
        };
        if st != 0 || session.is_null() {
            unsafe { CFRelease(fmt) };
            bail!("VTDecompressionSessionCreate({:?}) failed (osstatus={st})", self.codec);
        }
        self.format_desc = fmt;
        self.session = session;
        self.last_vps.clear();
        if let Some(v) = vps {
            self.last_vps.extend_from_slice(v);
        }
        self.last_sps.clear();
        self.last_sps.extend_from_slice(sps);
        self.last_pps.clear();
        self.last_pps.extend_from_slice(pps);
        Ok(())
    }
}

impl Drop for VtH264Decoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}

impl VideoDecoderBackend for VtH264Decoder {
    fn backend_kind(&self) -> CodecBackendKind {
        CodecBackendKind::MacosVideoToolbox
    }

    fn codec_kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        _color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        if self.codec == VideoCodecKind::Hevc {
            if let (Some(vps), Some(sps), Some(pps)) = extract_hevc_vps_sps_pps(annex_b)
                && (self.session.is_null()
                    || self.last_vps.as_slice() != vps
                    || self.last_sps.as_slice() != sps
                    || self.last_pps.as_slice() != pps)
            {
                self.rebuild_session(Some(vps), sps, pps)?;
            }
        } else if let (Some(sps), Some(pps)) = extract_sps_pps(annex_b)
            && (self.session.is_null()
                || self.last_sps.as_slice() != sps
                || self.last_pps.as_slice() != pps)
        {
            self.rebuild_session(None, sps, pps)?;
        }
        if self.session.is_null() || self.format_desc.is_null() {
            return Ok(None);
        }
        let converted = if self.codec == VideoCodecKind::Hevc {
            hevc_annex_b_to_hvcc_into(annex_b, &mut self.avcc_scratch)
        } else {
            annex_b_to_avcc_into(annex_b, &mut self.avcc_scratch)
        };
        if converted == 0 {
            return Ok(None);
        }

        let len = self.avcc_scratch.len();
        let mut block: *mut c_void = std::ptr::null_mut();
        // SAFETY: 分配 CMBlockBuffer 并拷贝 AVCC 载荷，随后封装为 CMSampleBuffer 同步解码。
        let blk_st = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(),
                std::ptr::null_mut(),
                len,
                std::ptr::null(),
                std::ptr::null(),
                0,
                len,
                K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW,
                &raw mut block,
            )
        };
        if blk_st != 0 || block.is_null() {
            bail!("CMBlockBufferCreateWithMemoryBlock failed (osstatus={blk_st})");
        }
        let _block_guard = CfGuard::new(block.cast_const());
        let rep_st = unsafe {
            CMBlockBufferReplaceDataBytes(
                self.avcc_scratch.as_ptr().cast::<c_void>(),
                block,
                0,
                len,
            )
        };
        if rep_st != 0 {
            bail!("CMBlockBufferReplaceDataBytes failed (osstatus={rep_st})");
        }

        let timing = CMSampleTimingInfo {
            duration: CMTime::INVALID,
            presentation_time_stamp: CMTime::make(frame_id as i64, 1000),
            decode_time_stamp: CMTime::INVALID,
        };
        let mut sbuf: *mut c_void = std::ptr::null_mut();
        let sb_st = unsafe {
            CMSampleBufferCreateReady(
                std::ptr::null(),
                block,
                self.format_desc,
                1,
                1,
                &raw const timing,
                1,
                &raw const len,
                &raw mut sbuf,
            )
        };
        if sb_st != 0 || sbuf.is_null() {
            bail!("CMSampleBufferCreateReady failed (osstatus={sb_st})");
        }
        let _sbuf_guard = CfGuard::new(sbuf.cast_const());

        let mut ctx = DecodeCallbackCtx {
            out_rgba,
            dims: None,
            status: 0,
        };
        let mut info_flags: u32 = 0;
        let dec_st = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session,
                sbuf,
                0,
                (&raw mut ctx).cast::<c_void>(),
                &raw mut info_flags,
            )
        };
        if dec_st != 0 {
            bail!(
                "VTDecompressionSessionDecodeFrame failed on frame {frame_id} (osstatus={dec_st})"
            );
        }
        if ctx.status != 0 {
            bail!(
                "VTDecompressionOutputCallback error on frame {frame_id} (osstatus={})",
                ctx.status
            );
        }
        Ok(ctx.dims)
    }
}
