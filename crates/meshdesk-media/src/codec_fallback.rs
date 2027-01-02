//! 硬件编解码运行时零黑屏自动降级包装器（`AutoFallbackEncoder` / `AutoFallbackDecoder`）。
//!
//! - 编码端：校验首帧 Annex-B 必须包含 SPS + PPS + IDR；首帧报错、残缺或连续空包/运行期连续失败时原地切回 `OpenH264Software`；
//! - 解码端：硬解首帧报错、首帧连续 `Ok(None)` 或运行期连续报错时原地切回 `OpenH264Software` 并立即重解当前帧。

use std::time::Instant;

use anyhow::Result;
use meshdesk_proto::VideoCodecKind;
use tracing::warn;

use crate::codec::{H264Decoder, H264EncodedPacket, H264Encoder};
use crate::codec_backend::{CodecBackendKind, VideoDecoderBackend, VideoEncoderBackend};
use crate::convert::ColorSpace;
use crate::planar::PlanarFrameLayout;
use crate::h264_nal::{
    NAL_TYPE_IDR, extract_hevc_vps_sps_pps, extract_sps_pps, is_hevc_keyframe_annex_b,
    nal_unit_type, split_annex_b_nals,
};

/// 运行期硬编允许的最大连续错误与空包次数，超限即无缝降级为 OpenH264。
const MAX_ENCODER_RUNTIME_ERRORS: u32 = 2;
const MAX_ENCODER_CONSECUTIVE_EMPTY: u32 = 3;
/// 首帧硬解允许的最大连续 `Ok(None)` 次数与运行期连续报错次数，超限即切回 OpenH264。
const MAX_DECODER_INITIAL_NONE: u32 = 3;
const MAX_DECODER_RUNTIME_ERRORS: u32 = 3;

/// 校验 Annex-B H.264 首帧是否同时携带 SPS、PPS 与 IDR，避免残缺首帧导致远端永久黑屏。
pub fn has_valid_idr_with_param_sets(annex_b: &[u8]) -> bool {
    let (sps, pps) = extract_sps_pps(annex_b);
    if sps.is_none() || pps.is_none() {
        return false;
    }
    split_annex_b_nals(annex_b)
        .iter()
        .any(|nal| nal_unit_type(nal) == NAL_TYPE_IDR)
}

/// 校验 Annex-B HEVC 首帧是否同时携带 VPS、SPS、PPS 与 IDR/CRA 关键帧。
pub fn has_valid_hevc_idr_with_param_sets(annex_b: &[u8]) -> bool {
    let (vps, sps, pps) = extract_hevc_vps_sps_pps(annex_b);
    vps.is_some() && sps.is_some() && pps.is_some() && is_hevc_keyframe_annex_b(annex_b)
}

/// 具备运行时零黑屏自动降级能力的编码器包装器。
pub struct AutoFallbackEncoder {
    primary: Option<Box<dyn VideoEncoderBackend>>,
    fallback: Option<H264Encoder>,
    max_width: usize,
    bitrate_kbps: u32,
    fps: u8,
    color_space: ColorSpace,
    hw_succeeded_once: bool,
    consecutive_errors: u32,
    consecutive_empty: u32,
}

impl AutoFallbackEncoder {
    pub fn new(
        primary: Box<dyn VideoEncoderBackend>,
        max_width: usize,
        bitrate_kbps: u32,
        fps: u8,
        color_space: ColorSpace,
    ) -> Self {
        Self {
            primary: Some(primary),
            fallback: None,
            max_width,
            bitrate_kbps,
            fps,
            color_space,
            hw_succeeded_once: false,
            consecutive_errors: 0,
            consecutive_empty: 0,
        }
    }

    fn switch_to_software(&mut self, reason: &str) -> Result<&mut H264Encoder> {
        if let Some(prev) = self.primary.take() {
            warn!(
                backend = prev.backend_kind().as_str(),
                reason,
                "hardware encoder failed; switching to OpenH264 software encoder"
            );
        }
        if self.fallback.is_none() {
            self.fallback = Some(H264Encoder::with_settings_and_color(
                self.max_width,
                self.bitrate_kbps,
                self.fps,
                self.color_space,
            )?);
        }
        Ok(self.fallback.as_mut().expect("fallback initialized"))
    }
}

impl VideoEncoderBackend for AutoFallbackEncoder {
    fn backend_kind(&self) -> CodecBackendKind {
        if let Some(p) = &self.primary {
            p.backend_kind()
        } else {
            CodecBackendKind::OpenH264Software
        }
    }

    fn codec_kind(&self) -> VideoCodecKind {
        if let Some(p) = &self.primary {
            p.codec_kind()
        } else {
            VideoCodecKind::H264
        }
    }

    fn reconfigure(&mut self, bitrate_kbps: u32, fps: u8) -> Result<()> {
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
        if let Some(p) = &mut self.primary {
            if let Err(err) = p.reconfigure(bitrate_kbps, fps) {
                let sw = self.switch_to_software(&format!("reconfigure failed: {err}"))?;
                return sw.reconfigure(bitrate_kbps, fps);
            }
            return Ok(());
        }
        if let Some(sw) = &mut self.fallback {
            return sw.reconfigure(bitrate_kbps, fps);
        }
        Ok(())
    }

    fn set_max_width(&mut self, max_width: usize) -> bool {
        self.max_width = max_width;
        if let Some(p) = &mut self.primary {
            p.set_max_width(max_width)
        } else if let Some(sw) = &mut self.fallback {
            sw.set_max_width(max_width)
        } else {
            false
        }
    }

    fn force_keyframe(&mut self) {
        if let Some(p) = &mut self.primary {
            p.force_keyframe();
        } else if let Some(sw) = &mut self.fallback {
            sw.force_keyframe();
        }
    }

    fn encode_rgba_if_changed(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        force_idr: bool,
    ) -> Result<Option<H264EncodedPacket>> {
        if let Some(p) = &mut self.primary {
            let primary_codec = p.codec_kind();
            match p.encode_rgba_if_changed(rgba, src_w, src_h, force_idr) {
                Ok(Some(pkt)) if !pkt.data.is_empty() => {
                    let valid_first = if primary_codec == VideoCodecKind::Hevc {
                        has_valid_hevc_idr_with_param_sets(&pkt.data)
                    } else {
                        has_valid_idr_with_param_sets(&pkt.data)
                    };
                    if !self.hw_succeeded_once && !valid_first {
                        let sw = self.switch_to_software("first hardware packet missing parameter sets or IDR")?;
                        return sw.encode_rgba_if_changed(rgba, src_w, src_h, true);
                    }
                    self.hw_succeeded_once = true;
                    self.consecutive_errors = 0;
                    self.consecutive_empty = 0;
                    return Ok(Some(pkt));
                }
                Ok(Some(empty_pkt)) => {
                    self.consecutive_empty = self.consecutive_empty.saturating_add(1);
                    if self.consecutive_empty >= MAX_ENCODER_CONSECUTIVE_EMPTY {
                        let sw =
                            self.switch_to_software("hardware encoder emitted repeated empty packets")?;
                        return sw.encode_rgba_if_changed(rgba, src_w, src_h, true);
                    }
                    return Ok(Some(empty_pkt));
                }
                Ok(None) => return Ok(None),
                Err(err) => {
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    if !self.hw_succeeded_once || self.consecutive_errors >= MAX_ENCODER_RUNTIME_ERRORS {
                        let sw = self.switch_to_software(&format!("encode error: {err}"))?;
                        return sw.encode_rgba_if_changed(rgba, src_w, src_h, true);
                    }
                    return Err(err);
                }
            }
        }
        let sw = self.switch_to_software("software fallback active")?;
        sw.encode_rgba_if_changed(rgba, src_w, src_h, force_idr)
    }

    fn encode_still_refinement_if_due(
        &mut self,
        rgba: &[u8],
        src_w: usize,
        src_h: usize,
        now: Instant,
    ) -> Result<Option<H264EncodedPacket>> {
        if let Some(p) = &mut self.primary {
            return p.encode_still_refinement_if_due(rgba, src_w, src_h, now);
        }
        if let Some(sw) = &mut self.fallback {
            return sw.encode_still_refinement_if_due(rgba, src_w, src_h, now);
        }
        Ok(None)
    }
}

/// 具备运行时零断流回退能力的解码器包装器。
pub struct AutoFallbackDecoder {
    primary: Option<Box<dyn VideoDecoderBackend>>,
    fallback: Option<H264Decoder>,
    hw_succeeded_once: bool,
    consecutive_initial_none: u32,
    consecutive_errors: u32,
}

impl AutoFallbackDecoder {
    pub fn new(primary: Box<dyn VideoDecoderBackend>) -> Self {
        Self {
            primary: Some(primary),
            fallback: None,
            hw_succeeded_once: false,
            consecutive_initial_none: 0,
            consecutive_errors: 0,
        }
    }
}

impl VideoDecoderBackend for AutoFallbackDecoder {
    fn backend_kind(&self) -> CodecBackendKind {
        if let Some(p) = &self.primary {
            p.backend_kind()
        } else {
            CodecBackendKind::OpenH264Software
        }
    }

    fn codec_kind(&self) -> VideoCodecKind {
        if let Some(p) = &self.primary {
            p.codec_kind()
        } else {
            VideoCodecKind::H264
        }
    }

    fn decode_to_rgba_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_rgba: &mut Vec<u8>,
    ) -> Result<Option<(usize, usize)>> {
        if let Some(p) = &mut self.primary {
            let can_sw_fallback = p.codec_kind() == VideoCodecKind::H264;
            match p.decode_to_rgba_reuse(frame_id, annex_b, color_space, out_rgba) {
                Ok(Some(dims)) => {
                    self.hw_succeeded_once = true;
                    self.consecutive_initial_none = 0;
                    self.consecutive_errors = 0;
                    return Ok(Some(dims));
                }
                Ok(None) => {
                    if can_sw_fallback && !self.hw_succeeded_once && !annex_b.is_empty() {
                        self.consecutive_initial_none =
                            self.consecutive_initial_none.saturating_add(1);
                        if self.consecutive_initial_none >= MAX_DECODER_INITIAL_NONE {
                            warn!(
                                backend = p.backend_kind().as_str(),
                                frame_id,
                                streak = self.consecutive_initial_none,
                                "hardware decoder produced no initial frames; switching to OpenH264"
                            );
                            self.primary = None;
                        } else {
                            return Ok(None);
                        }
                    } else {
                        return Ok(None);
                    }
                }
                Err(err) => {
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    if can_sw_fallback
                        && (!self.hw_succeeded_once || self.consecutive_errors >= MAX_DECODER_RUNTIME_ERRORS)
                    {
                        warn!(
                            %err,
                            backend = p.backend_kind().as_str(),
                            frame_id,
                            "hardware decoder failed; switching to OpenH264"
                        );
                        self.primary = None;
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        if self.fallback.is_none() {
            self.fallback = Some(H264Decoder::new()?);
        }
        self.fallback
            .as_mut()
            .expect("fallback initialized")
            .decode_to_rgba_with_color_reuse(frame_id, annex_b, color_space, out_rgba)
    }

    fn decode_to_planar_reuse(
        &mut self,
        frame_id: u64,
        annex_b: &[u8],
        color_space: ColorSpace,
        out_planar: &mut Vec<u8>,
    ) -> Result<Option<PlanarFrameLayout>> {
        if let Some(p) = &mut self.primary {
            let can_sw_fallback = p.codec_kind() == VideoCodecKind::H264;
            match p.decode_to_planar_reuse(frame_id, annex_b, color_space, out_planar) {
                Ok(Some(layout)) => {
                    self.hw_succeeded_once = true;
                    self.consecutive_initial_none = 0;
                    self.consecutive_errors = 0;
                    return Ok(Some(layout));
                }
                Ok(None) => {
                    if can_sw_fallback && !self.hw_succeeded_once && !annex_b.is_empty() {
                        self.consecutive_initial_none =
                            self.consecutive_initial_none.saturating_add(1);
                        if self.consecutive_initial_none >= MAX_DECODER_INITIAL_NONE {
                            warn!(
                                backend = p.backend_kind().as_str(),
                                frame_id,
                                streak = self.consecutive_initial_none,
                                "hardware planar decoder produced no initial frames; switching to OpenH264"
                            );
                            self.primary = None;
                        } else {
                            return Ok(None);
                        }
                    } else {
                        return Ok(None);
                    }
                }
                Err(err) => {
                    self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                    if can_sw_fallback
                        && (!self.hw_succeeded_once || self.consecutive_errors >= MAX_DECODER_RUNTIME_ERRORS)
                    {
                        warn!(
                            %err,
                            backend = p.backend_kind().as_str(),
                            frame_id,
                            "hardware planar decoder failed; switching to OpenH264"
                        );
                        self.primary = None;
                    } else {
                        return Err(err);
                    }
                }
            }
        }
        if self.fallback.is_none() {
            self.fallback = Some(H264Decoder::new()?);
        }
        self.fallback
            .as_mut()
            .expect("fallback initialized")
            .decode_to_planar_with_color_reuse(frame_id, annex_b, color_space, out_planar)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use bytes::Bytes;

    use super::*;

    fn synthetic_rgba(w: usize, h: usize, seed: u8) -> Vec<u8> {
        let mut buf = vec![0u8; w * h * 4];
        for (i, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = ((i.wrapping_mul(3) + seed as usize) & 0xFF) as u8;
            px[1] = ((i.wrapping_mul(5) + seed as usize) & 0xFF) as u8;
            px[2] = ((i.wrapping_mul(7) + seed as usize) & 0xFF) as u8;
            px[3] = 255;
        }
        buf
    }

    enum FaultEncoderMode {
        AlwaysError,
        AlwaysEmpty,
        MissingSpsPps,
    }

    struct FaultyHwEncoder {
        mode: FaultEncoderMode,
    }

    impl VideoEncoderBackend for FaultyHwEncoder {
        fn backend_kind(&self) -> CodecBackendKind {
            CodecBackendKind::MacosVideoToolbox
        }
        fn reconfigure(&mut self, _bitrate_kbps: u32, _fps: u8) -> Result<()> {
            Ok(())
        }
        fn set_max_width(&mut self, _max_width: usize) -> bool {
            false
        }
        fn force_keyframe(&mut self) {}
        fn encode_rgba_if_changed(
            &mut self,
            _rgba: &[u8],
            src_w: usize,
            src_h: usize,
            _force_idr: bool,
        ) -> Result<Option<H264EncodedPacket>> {
            match self.mode {
                FaultEncoderMode::AlwaysError => Err(anyhow!("simulated hw encoder failure")),
                FaultEncoderMode::AlwaysEmpty => Ok(Some(H264EncodedPacket {
                    width: src_w as u16,
                    height: src_h as u16,
                    keyframe: true,
                    data: Bytes::new(),
                })),
                FaultEncoderMode::MissingSpsPps => Ok(Some(H264EncodedPacket {
                    width: src_w as u16,
                    height: src_h as u16,
                    keyframe: true,
                    // 仅有 IDR NAL，缺失 SPS(7)/PPS(8)
                    data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x84]),
                })),
            }
        }
        fn encode_still_refinement_if_due(
            &mut self,
            _rgba: &[u8],
            _src_w: usize,
            _src_h: usize,
            _now: Instant,
        ) -> Result<Option<H264EncodedPacket>> {
            Ok(None)
        }
    }

    struct StuckNoneHwDecoder;

    impl VideoDecoderBackend for StuckNoneHwDecoder {
        fn backend_kind(&self) -> CodecBackendKind {
            CodecBackendKind::WindowsMediaFoundation
        }
        fn decode_to_rgba_reuse(
            &mut self,
            _frame_id: u64,
            _annex_b: &[u8],
            _color_space: ColorSpace,
            _out_rgba: &mut Vec<u8>,
        ) -> Result<Option<(usize, usize)>> {
            Ok(None)
        }
    }

    #[test]
    fn auto_fallback_encoder_recovers_from_error_empty_and_missing_sps_pps() {
        let rgba = synthetic_rgba(320, 180, 17);
        let mut dec = H264Decoder::new().expect("sw dec");
        let mut out = Vec::new();

        // 1) 首帧报错立即降级软编并产出可解码 IDR
        let mut enc_err = AutoFallbackEncoder::new(
            Box::new(FaultyHwEncoder { mode: FaultEncoderMode::AlwaysError }),
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
        );
        let pkt1 = enc_err
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("fallback on err")
            .expect("packet");
        assert_eq!(enc_err.backend_kind(), CodecBackendKind::OpenH264Software);
        assert!(has_valid_idr_with_param_sets(&pkt1.data));
        assert_eq!(
            dec.decode_to_rgba_with_color_reuse(1, &pkt1.data, ColorSpace::Bt709Full, &mut out)
                .expect("decode"),
            Some((320, 180))
        );

        // 2) 首帧缺失 SPS/PPS 立即降级软编
        let mut enc_bad_nal = AutoFallbackEncoder::new(
            Box::new(FaultyHwEncoder { mode: FaultEncoderMode::MissingSpsPps }),
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
        );
        let pkt2 = enc_bad_nal
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("fallback on missing sps/pps")
            .expect("packet");
        assert_eq!(enc_bad_nal.backend_kind(), CodecBackendKind::OpenH264Software);
        assert!(has_valid_idr_with_param_sets(&pkt2.data));

        // 3) 连续空包达阈值（3 次）自动降级软编并立即出图
        let mut enc_empty = AutoFallbackEncoder::new(
            Box::new(FaultyHwEncoder { mode: FaultEncoderMode::AlwaysEmpty }),
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
        );
        assert!(enc_empty.encode_rgba_if_changed(&rgba, 320, 180, true).unwrap().unwrap().data.is_empty());
        assert!(enc_empty.encode_rgba_if_changed(&rgba, 320, 180, true).unwrap().unwrap().data.is_empty());
        let pkt3 = enc_empty
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("fallback on empty streak")
            .expect("packet");
        assert_eq!(enc_empty.backend_kind(), CodecBackendKind::OpenH264Software);
        assert!(has_valid_idr_with_param_sets(&pkt3.data));
        assert_eq!(
            dec.decode_to_rgba_with_color_reuse(2, &pkt3.data, ColorSpace::Bt709Full, &mut out)
                .expect("decode"),
            Some((320, 180))
        );
    }

    #[test]
    fn auto_fallback_decoder_recovers_from_persistent_none_on_initial_frames() {
        let rgba = synthetic_rgba(320, 180, 33);
        let mut enc =
            H264Encoder::with_settings_and_color(320, 1500, 30, ColorSpace::Bt709Full).expect("enc");
        let pkt = enc
            .encode_rgba_if_changed(&rgba, 320, 180, true)
            .expect("encode")
            .expect("idr");
        assert!(has_valid_idr_with_param_sets(&pkt.data));

        let mut dec = AutoFallbackDecoder::new(Box::new(StuckNoneHwDecoder));
        let mut out = Vec::new();
        assert_eq!(
            dec.decode_to_rgba_reuse(1, &pkt.data, ColorSpace::Bt709Full, &mut out).unwrap(),
            None
        );
        assert_eq!(
            dec.decode_to_rgba_reuse(2, &pkt.data, ColorSpace::Bt709Full, &mut out).unwrap(),
            None
        );
        // 第 3 帧硬解依然无输出：原地切 OpenH264 并当场解出非空尺寸
        let dims = dec
            .decode_to_rgba_reuse(3, &pkt.data, ColorSpace::Bt709Full, &mut out)
            .expect("fallback decode");
        assert_eq!(dec.backend_kind(), CodecBackendKind::OpenH264Software);
        assert_eq!(dims, Some((320, 180)));
        assert_eq!(out.len(), 320 * 180 * 4);
    }

    #[test]
    fn hevc_param_set_validation_and_fallback_switches_codec_to_h264() {
        let valid_hevc = [
            0, 0, 0, 1, 0x40, 0x01, 0xaa,
            0, 0, 0, 1, 0x42, 0x01, 0xbb,
            0, 0, 0, 1, 0x44, 0x01, 0xcc,
            0, 0, 0, 1, 0x26, 0x01, 0xdd,
        ];
        assert!(has_valid_hevc_idr_with_param_sets(&valid_hevc));
        assert!(!has_valid_hevc_idr_with_param_sets(&valid_hevc[7..]));

        struct FailingHevcEncoder;
        impl VideoEncoderBackend for FailingHevcEncoder {
            fn backend_kind(&self) -> CodecBackendKind { CodecBackendKind::MacosVideoToolbox }
            fn codec_kind(&self) -> VideoCodecKind { VideoCodecKind::Hevc }
            fn reconfigure(&mut self, _: u32, _: u8) -> Result<()> { Ok(()) }
            fn set_max_width(&mut self, _: usize) -> bool { false }
            fn force_keyframe(&mut self) {}
            fn encode_rgba_if_changed(&mut self, _: &[u8], _: usize, _: usize, _: bool) -> Result<Option<H264EncodedPacket>> {
                Err(anyhow!("simulated hevc hw failure"))
            }
            fn encode_still_refinement_if_due(&mut self, _: &[u8], _: usize, _: usize, _: Instant) -> Result<Option<H264EncodedPacket>> {
                Ok(None)
            }
        }

        let mut enc = AutoFallbackEncoder::new(
            Box::new(FailingHevcEncoder),
            320,
            1500,
            30,
            ColorSpace::Bt709Full,
        );
        assert_eq!(enc.codec_kind(), VideoCodecKind::Hevc);
        let rgba = synthetic_rgba(320, 180, 51);
        let pkt = enc.encode_rgba_if_changed(&rgba, 320, 180, true).expect("fallback").expect("pkt");
        assert_eq!(enc.backend_kind(), CodecBackendKind::OpenH264Software);
        assert_eq!(enc.codec_kind(), VideoCodecKind::H264);
        assert!(has_valid_idr_with_param_sets(&pkt.data));
    }
}
