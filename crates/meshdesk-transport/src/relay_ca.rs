//! 私有中继自定义根证书（Private CA PEM）解析、持久化与 `iroh::tls::CaTlsConfig` 构造。
//!
//! 安全基线：
//! - 始终执行完整的 X.509 证书链、IP/DNS SAN 与有效期校验，严禁跳过 TLS 校验；
//! - 严格私有模式（`!enable_n0_discovery`）下使用 `CaTlsConfig::custom_roots`，仅信任用户显式指定的私有根 CA；
//! - 同时启用 n0 公共发现时使用 `CaTlsConfig::default().with_extra_roots`，兼顾公共根证书与私有中继 CA。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use iroh::tls::CaTlsConfig;
use rustls_pki_types::CertificateDer;

/// 通过桌面端「粘贴 PEM」导入私有 CA 时默认保存的文件名（位于应用数据目录）。
pub const DEFAULT_RELAY_CA_FILE: &str = "relay-ca.crt";

const PEM_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const PEM_END: &str = "-----END CERTIFICATE-----";

/// 从 PEM 文本中解析一个或多个 X.509 证书（DER 格式）。
pub fn parse_pem_certificates(pem_text: &str) -> Result<Vec<CertificateDer<'static>>> {
    let mut certs = Vec::new();
    let mut rest = pem_text;

    while let Some(begin_idx) = rest.find(PEM_BEGIN) {
        let after_begin = &rest[begin_idx + PEM_BEGIN.len()..];
        let Some(end_idx) = after_begin.find(PEM_END) else {
            bail!("PEM 证书格式不完整：缺少 `{PEM_END}` 结束标记");
        };
        let b64_body = &after_begin[..end_idx];
        let der = decode_base64_pem_body(b64_body)
            .with_context(|| format!("第 {} 张 PEM 证书 Base64 解码失败", certs.len() + 1))?;
        if der.len() < 4 || der[0] != 0x30 {
            bail!(
                "第 {} 张 PEM 证书不是有效的 X.509 DER 结构（缺少 ASN.1 SEQUENCE 头）",
                certs.len() + 1
            );
        }
        certs.push(CertificateDer::from(der));
        rest = &after_begin[end_idx + PEM_END.len()..];
    }

    if certs.is_empty() {
        bail!("未在输入内容中找到有效的 PEM 证书（需包含 `{PEM_BEGIN}` 块）");
    }
    Ok(certs)
}

/// 从本地 `.pem` / `.crt` 文件加载私有 CA 根证书列表。
pub fn load_pem_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("无法读取私有中继 CA 证书文件 {}", path.display()))?;
    parse_pem_certificates(&raw)
        .with_context(|| format!("解析私有中继 CA 证书失败：{}", path.display()))
}

/// 校验用户粘贴的 PEM 证书文本并保存到应用数据目录（`relay-ca.crt`），返回保存后的路径。
pub fn save_relay_ca_pem(data_dir: &Path, pem_text: &str) -> Result<PathBuf> {
    let _ = parse_pem_certificates(pem_text)?;
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("无法创建数据目录 {}", data_dir.display()))?;
    let target = data_dir.join(DEFAULT_RELAY_CA_FILE);
    let normalized = format!("{}\n", pem_text.trim());
    std::fs::write(&target, normalized)
        .with_context(|| format!("写入私有 CA 证书失败：{}", target.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
    }
    Ok(target)
}

/// 按配置构造 `iroh::tls::CaTlsConfig`；未配置私有 CA 路径时返回 `Ok(None)`。
pub fn build_relay_ca_tls_config(
    ca_cert_path: Option<&Path>,
    enable_n0_discovery: bool,
) -> Result<Option<CaTlsConfig>> {
    let Some(path) = ca_cert_path else {
        return Ok(None);
    };
    let certs = load_pem_certificates(path)?;
    let cfg = if enable_n0_discovery {
        CaTlsConfig::default().with_extra_roots(certs)
    } else {
        CaTlsConfig::custom_roots(certs)
    };
    Ok(Some(cfg))
}

fn decode_base64_pem_body(input: &str) -> Result<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            bail!("Base64 填充符 `=` 后出现非法字符");
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("Base64 包含非法字节 0x{b:02x}"),
        };
        vals.push(v);
    }

    if pad > 2 || !(vals.len() + pad).is_multiple_of(4) || vals.is_empty() {
        bail!("Base64 长度或填充无效");
    }

    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }

    let rem = vals.len() - i;
    if rem == 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
        out.push((n >> 16) as u8);
    } else if rem == 3 {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 最小合法 ASN.1 SEQUENCE 载荷（0x30 0x06 0x02 0x01 0x01 0x02 0x01 0x02）的 Base64 为 "MAYCAQECAQIA"（去掉尾字节为 "MAYCAQECAQ==" -> 8 字节）
    const SAMPLE_PEM: &str = "-----BEGIN CERTIFICATE-----\nMAYCAQECAQIA\n-----END CERTIFICATE-----\n";

    #[test]
    fn parse_pem_accepts_single_and_multi_cert_bundles() {
        let one = parse_pem_certificates(SAMPLE_PEM).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].as_ref()[0], 0x30);

        let bundle = format!("{SAMPLE_PEM}\n# comment\n{SAMPLE_PEM}");
        let two = parse_pem_certificates(&bundle).unwrap();
        assert_eq!(two.len(), 2);
    }

    #[test]
    fn parse_pem_rejects_empty_truncated_and_non_der_inputs() {
        assert!(parse_pem_certificates("no pem here").is_err());
        assert!(parse_pem_certificates("-----BEGIN CERTIFICATE-----\nMAYCAQECAQIA").is_err());
        // "AAAA" -> [0x00, 0x00, 0x00]，不是 ASN.1 SEQUENCE (0x30)
        let non_der = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        assert!(parse_pem_certificates(non_der).is_err());
    }

    #[test]
    fn save_and_build_tls_config_roundtrips_for_private_and_mixed_modes() {
        let dir = std::env::temp_dir().join(format!(
            "meshdesk-relay-ca-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let saved = save_relay_ca_pem(&dir, SAMPLE_PEM).unwrap();
        assert!(saved.exists());

        let private_cfg = build_relay_ca_tls_config(Some(&saved), false).unwrap();
        assert!(private_cfg.is_some());
        let mixed_cfg = build_relay_ca_tls_config(Some(&saved), true).unwrap();
        assert!(mixed_cfg.is_some());
        let none_cfg = build_relay_ca_tls_config(None, false).unwrap();
        assert!(none_cfg.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
