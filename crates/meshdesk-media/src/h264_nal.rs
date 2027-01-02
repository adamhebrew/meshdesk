//! 纯 Rust H.264 Annex-B ↔ AVCC（长度前缀）封包与 SPS/PPS 提取工具。
//!
//! 用于打通 `OpenH264`（Annex-B）与平台原生硬编硬解（macOS VideoToolbox 使用 AVCC 4 字节大端长度前缀）
//! 之间的零拷贝/复用缓冲互操作，所有平台均可直接参与单元测试。

/// H.264 NAL 单元类型常量（取首字节低 5 位 `byte & 0x1F`）。
pub const NAL_TYPE_SLICE: u8 = 1;
pub const NAL_TYPE_IDR: u8 = 5;
pub const NAL_TYPE_SEI: u8 = 6;
pub const NAL_TYPE_SPS: u8 = 7;
pub const NAL_TYPE_PPS: u8 = 8;
pub const NAL_TYPE_AUD: u8 = 9;

/// 从 Annex-B 字节流中切分出所有非空 NAL 单元切片（不含 `00 00 01` / `00 00 00 01` 起始码）。
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i < len {
        let start_code_len = if i + 3 < len
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if start_code_len > 0 {
            if let Some(start) = nal_start
                && i > start
            {
                nals.push(&data[start..i]);
            }
            i += start_code_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nal_start
        && len > start
    {
        nals.push(&data[start..len]);
    }
    nals
}

/// 返回 NAL 单元类型（低 5 位）。
#[inline]
pub fn nal_unit_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1F)
}

/// 从 Annex-B 帧中提取最新的 SPS（type 7）与 PPS（type 8）。
pub fn extract_sps_pps(annex_b: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let mut sps = None;
    let mut pps = None;
    for nal in split_annex_b_nals(annex_b) {
        match nal_unit_type(nal) {
            NAL_TYPE_SPS => sps = Some(nal),
            NAL_TYPE_PPS => pps = Some(nal),
            _ => {}
        }
    }
    (sps, pps)
}

/// 将 Annex-B 帧中的非参数集 NAL 写入复用缓冲 `out`（AVCC 4 字节大端长度前缀），
/// 返回写入的 VCL/非参数集 NAL 数量。
pub fn annex_b_to_avcc_into(annex_b: &[u8], out: &mut Vec<u8>) -> usize {
    out.clear();
    let mut count = 0usize;
    for nal in split_annex_b_nals(annex_b) {
        let ntype = nal_unit_type(nal);
        if ntype == NAL_TYPE_SPS || ntype == NAL_TYPE_PPS || ntype == NAL_TYPE_AUD {
            continue;
        }
        let Ok(nlen) = u32::try_from(nal.len()) else {
            continue;
        };
        out.extend_from_slice(&nlen.to_be_bytes());
        out.extend_from_slice(nal);
        count += 1;
    }
    count
}

/// 将 AVCC（长度前缀）码流转换为标准 4 字节起始码的 Annex-B 码流写入 `out`。
/// 若 `prepend_param_sets` 非空（通常在 IDR 关键帧时传入 `[sps, pps]`），则先写入参数集。
pub fn avcc_to_annex_b_into(
    avcc: &[u8],
    nal_length_size: usize,
    prepend_param_sets: &[&[u8]],
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    if !(1..=4).contains(&nal_length_size) {
        return false;
    }
    for ps in prepend_param_sets {
        if !ps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(ps);
        }
    }

    let mut offset = 0usize;
    let mut wrote_any = false;
    while offset + nal_length_size <= avcc.len() {
        let mut nal_len = 0usize;
        for &b in &avcc[offset..offset + nal_length_size] {
            nal_len = (nal_len << 8) | (b as usize);
        }
        offset += nal_length_size;
        if nal_len == 0 || offset + nal_len > avcc.len() {
            return false;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[offset..offset + nal_len]);
        offset += nal_len;
        wrote_any = true;
    }
    wrote_any
}

/// H.265 (HEVC) NAL 单元类型常量（取首字节 `(byte >> 1) & 0x3F`）。
pub const HEVC_NAL_IDR_W_RADL: u8 = 19;
pub const HEVC_NAL_IDR_N_LP: u8 = 20;
pub const HEVC_NAL_CRA_NUT: u8 = 21;
pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;
pub const HEVC_NAL_AUD: u8 = 35;

/// 返回 HEVC NAL 单元类型（`(first_byte >> 1) & 0x3F`）。
#[inline]
pub fn hevc_nal_unit_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| (b >> 1) & 0x3F)
}

/// HEVC 参数集切片三元组 `(VPS, SPS, PPS)`。
pub type HevcParamSets<'a> = (Option<&'a [u8]>, Option<&'a [u8]>, Option<&'a [u8]>);

/// 从 HEVC Annex-B 帧中提取最新的 VPS (32)、SPS (33) 与 PPS (34)。
pub fn extract_hevc_vps_sps_pps(annex_b: &[u8]) -> HevcParamSets<'_> {
    let (mut vps, mut sps, mut pps) = (None, None, None);
    for nal in split_annex_b_nals(annex_b) {
        match hevc_nal_unit_type(nal) {
            HEVC_NAL_VPS => vps = Some(nal),
            HEVC_NAL_SPS => sps = Some(nal),
            HEVC_NAL_PPS => pps = Some(nal),
            _ => {}
        }
    }
    (vps, sps, pps)
}

/// 判断 HEVC Annex-B 帧是否包含 IDR / CRA 随机访问关键帧。
pub fn is_hevc_keyframe_annex_b(annex_b: &[u8]) -> bool {
    split_annex_b_nals(annex_b).iter().any(|nal| {
        matches!(
            hevc_nal_unit_type(nal),
            HEVC_NAL_IDR_W_RADL | HEVC_NAL_IDR_N_LP | HEVC_NAL_CRA_NUT
        )
    })
}

/// 将 HEVC Annex-B 帧中的非参数集 NAL 写入复用缓冲 `out`（HVCC 4 字节大端长度前缀）。
pub fn hevc_annex_b_to_hvcc_into(annex_b: &[u8], out: &mut Vec<u8>) -> usize {
    out.clear();
    let mut count = 0usize;
    for nal in split_annex_b_nals(annex_b) {
        let ntype = hevc_nal_unit_type(nal);
        if matches!(
            ntype,
            HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD
        ) {
            continue;
        }
        let Ok(nlen) = u32::try_from(nal.len()) else {
            continue;
        };
        out.extend_from_slice(&nlen.to_be_bytes());
        out.extend_from_slice(nal);
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_extract_and_roundtrip_annex_b_avcc() {
        let sps = [0x67u8, 0x42, 0x00, 0x1F];
        let pps = [0x68u8, 0xCE, 0x3C, 0x80];
        let idr = [0x65u8, 0x88, 0x84, 0x21, 0x43];

        let mut annex_b = Vec::new();
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&sps);
        annex_b.extend_from_slice(&[0, 0, 1]); // 3-byte start code
        annex_b.extend_from_slice(&pps);
        annex_b.extend_from_slice(&[0, 0, 0, 1]);
        annex_b.extend_from_slice(&idr);

        let (got_sps, got_pps) = extract_sps_pps(&annex_b);
        assert_eq!(got_sps, Some(sps.as_slice()));
        assert_eq!(got_pps, Some(pps.as_slice()));

        let mut avcc = Vec::new();
        assert_eq!(annex_b_to_avcc_into(&annex_b, &mut avcc), 1);
        assert_eq!(&avcc[..4], &(idr.len() as u32).to_be_bytes());
        assert_eq!(&avcc[4..], &idr);

        let mut back = Vec::new();
        assert!(avcc_to_annex_b_into(&avcc, 4, &[&sps, &pps], &mut back));
        let nals = split_annex_b_nals(&back);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &sps);
        assert_eq!(nals[1], &pps);
        assert_eq!(nals[2], &idr);
    }

    #[test]
    fn avcc_to_annex_b_rejects_truncated_payload() {
        let bad = [0x00, 0x00, 0x00, 0x10, 0x65, 0x01];
        let mut out = Vec::new();
        assert!(!avcc_to_annex_b_into(&bad, 4, &[], &mut out));
    }

    #[test]
    fn hevc_parameter_set_extraction_and_hvcc_roundtrip() {
        let vps = [HEVC_NAL_VPS << 1, 0x01, 0xAA];
        let sps = [HEVC_NAL_SPS << 1, 0x01, 0xBB];
        let pps = [HEVC_NAL_PPS << 1, 0x01, 0xCC];
        let idr = [HEVC_NAL_IDR_W_RADL << 1, 0x01, 0x11, 0x22];

        let mut annex_b = Vec::new();
        for nal in [&vps[..], &sps[..], &pps[..], &idr[..]] {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        let (gv, gs, gp) = extract_hevc_vps_sps_pps(&annex_b);
        assert_eq!(gv, Some(vps.as_slice()));
        assert_eq!(gs, Some(sps.as_slice()));
        assert_eq!(gp, Some(pps.as_slice()));
        assert!(is_hevc_keyframe_annex_b(&annex_b));

        let mut hvcc = Vec::new();
        assert_eq!(hevc_annex_b_to_hvcc_into(&annex_b, &mut hvcc), 1);
        assert_eq!(&hvcc[..4], &(idr.len() as u32).to_be_bytes());
        assert_eq!(&hvcc[4..], &idr);
    }
}
