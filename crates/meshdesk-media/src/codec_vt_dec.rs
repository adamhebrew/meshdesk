//! macOS VideoToolbox 硬件加速 H.264 / HEVC 解码器（`VTDecompressionSession`）。
//!
//! 直接请求原生 `420f`（Full-Range Bi-Planar NV12）输出，经 `decode_to_planar_reuse`
//! 零转色直出紧凑 NV12 平面供客户端 GPU Shader 渲染；同时保留 `decode_to_rgba_reuse` 兼容回退。

use std::ffi::c_void;

use anyhow::{Result, anyhow, bail};
use meshdesk_proto::VideoCodecKind;

use crate::codec_backend::{CodecBackendKind, VideoDecoderBackend};
use crate::codec_vt_ffi::*;
use crate::convert::ColorSpace;
use crate::h264_nal::{
    annex_b_to_avcc_into, extract_hevc_vps_sps_pps, extract_sps_pps, hevc_annex_b_to_hvcc_into,
};
use crate::planar::{PlanarFrameLayout, pack_nv12_two_planes_into, planar_to_rgba8_into};

enum VtDecodeTarget<'a> {
    Planar { out_planar: &'a mut Vec<u8>, color_space: ColorSpace },
    Rgba { out_rgba: &'a mut Vec<u8>, nv12_scratch: &'a mut Vec<u8>, color_space: ColorSpace },
}

struct DecodeCallbackCtx<'a> {
    target: VtDecodeTarget<'a>,
    layout: Option<PlanarFrameLayout>,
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
    // SAFETY: 只读锁定解码输出 CVPixelBuffer 并直接读取 Y / UV 双平面。
    unsafe {
        if CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return;
        }
        let (w, h) = (CVPixelBufferGetWidth(image_buffer), CVPixelBufferGetHeight(image_buffer));
        if w >= 2 && h >= 2 && CVPixelBufferIsPlanar(image_buffer) != 0 {
            let y_base = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0);
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1);
            if !y_base.is_null() && !uv_base.is_null() && y_stride >= w && uv_stride >= (w / 2) * 2 {
                let y_s = std::slice::from_raw_parts(y_base, y_stride * h);
                let uv_s = std::slice::from_raw_parts(uv_base, uv_stride * (h / 2));
                match &mut ctx.target {
                    VtDecodeTarget::Planar { out_planar, color_space } => {
                        ctx.layout = pack_nv12_two_planes_into(
                            y_s, y_stride, uv_s, uv_stride, w, h, *color_space, out_planar,
                        );
                    }
                    VtDecodeTarget::Rgba { out_rgba, nv12_scratch, color_space } => {
                        if let Some(layout) = pack_nv12_two_planes_into(
                            y_s, y_stride, uv_s, uv_stride, w, h, *color_space, nv12_scratch,
                        ) && planar_to_rgba8_into(nv12_scratch, layout, out_rgba)
                        {
                            ctx.layout = Some(layout);
                        }
                    }
                }
            }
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
    nv12_scratch: Vec<u8>,
}

// SAFETY: VtH264Decoder 独占持有的 VTDecompressionSession 仅在单解码线程内访问。
unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    pub fn with_codec(codec: VideoCodecKind) -> Result<Self> {
        Ok(Self {
            codec,
            session: std::ptr::null_mut(),
            format_desc: std::ptr::null(),
            last_vps: Vec::new(),
            last_sps: Vec::new(),
            last_pps: Vec::new(),
            avcc_scratch: Vec::new(),
            nv12_scratch: Vec::new(),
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
            let vps_b = vps.ok_or_else(|| anyhow!("HEVC format description missing VPS"))?;
            let ptrs = [vps_b.as_ptr(), sps.as_ptr(), pps.as_ptr()];
            let sizes = [vps_b.len(), sps.len(), pps.len()];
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
        let nv12_num = cf_number_i32(K_CV_PIXEL_FORMAT_420F as i32)
            .ok_or_else(|| anyhow!("cf_number 420f failed"))?;
        let dst_attrs = unsafe { cf_dict(&[kCVPixelBufferPixelFormatTypeKey], &[nv12_num.as_ptr()]) };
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
        if let Some(v) = vps { self.last_vps.extend_from_slice(v); }
        self.last_sps.clear();
        self.last_sps.extend_from_slice(sps);
        self.last_pps.clear();
        self.last_pps.extend_from_slice(pps);
        Ok(())
    }

    fn decode_inner(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        target: VtDecodeTarget<'_>,
    ) -> Result<Option<PlanarFrameLayout>> {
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
        // SAFETY: 分配 CMBlockBuffer 并拷贝 AVCC/HVCC 载荷，随后封装为 CMSampleBuffer 同步解码。
        let blk_st = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                std::ptr::null(), std::ptr::null_mut(), len, std::ptr::null(), std::ptr::null(),
                0, len, K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW, &raw mut block,
            )
        };
        if blk_st != 0 || block.is_null() {
            bail!("CMBlockBufferCreateWithMemoryBlock failed (osstatus={blk_st})");
        }
        let _block_guard = CfGuard::new(block.cast_const());
        let rep_st = unsafe {
            CMBlockBufferReplaceDataBytes(self.avcc_scratch.as_ptr().cast::<c_void>(), block, 0, len)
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
                std::ptr::null(), block, self.format_desc, 1, 1,
                &raw const timing, 1, &raw const len, &raw mut sbuf,
            )
        };
        if sb_st != 0 || sbuf.is_null() {
            bail!("CMSampleBufferCreateReady failed (osstatus={sb_st})");
        }
        let _sbuf_guard = CfGuard::new(sbuf.cast_const());

        let mut ctx = DecodeCallbackCtx { target, layout: None, status: 0 };
        let mut info_flags: u32 = 0;
        let dec_st = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session, sbuf, 0, (&raw mut ctx).cast::<c_void>(), &raw mut info_flags,
            )
        };
        if dec_st != 0 {
            bail!("VTDecompressionSessionDecodeFrame failed on frame {frame_id} (osstatus={dec_st})");
        }
        if ctx.status != 0 {
            bail!("VTDecompressionOutputCallback error on frame {frame_id} (osstatus={})", ctx.status);
        }
        Ok(ctx.layout)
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
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        let mut nv12_scratch = std::mem::take(&mut self.nv12_scratch);
        let res = self.decode_inner(
            frame_id,
            annex_b,
            VtDecodeTarget::Rgba { out_rgba, nv12_scratch: &mut nv12_scratch, color_space },
        );
        self.nv12_scratch = nv12_scratch;
        Ok(res?.map(|l| (l.width, l.height)))
    }

    fn decode_to_planar_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        self.decode_inner(frame_id, annex_b, VtDecodeTarget::Planar { out_planar, color_space })
    }
}
