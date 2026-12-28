use std::path::Path;

use anyhow::{Context, Result, bail};
use iroh::SecretKey;

use crate::config::SavedDevice;

/// 易读无歧义 Base32 字符表（去除 0/O/1/I，32 个字符 = 每字符 5 bit）。
const READABLE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// 从系统密钥库或本地文件加载持久化私钥；若不存在则自动生成并优先托管至系统密钥库。
/// 持久化私钥可保证节点 `EndpointId` 固定，便于写入 `iroh-relay` 白名单与客户端配置。
pub fn load_or_generate_secret_key(path: &Path) -> Result<SecretKey> {
    if let Some(raw) = crate::keystore::load_secret_key(path) {
        if path.exists() {
            crate::keystore::secure_remove_plaintext_file(path);
        }
        return Ok(SecretKey::from_bytes(&raw));
    }

    if path.exists() {
        let bytes = std::fs::read(path)
            .with_context(|| format!("failed to read secret key from {}", path.display()))?;
        let raw: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            anyhow::anyhow!(
                "invalid secret key length in {}: expected 32 bytes, got {}",
                path.display(),
                v.len()
            )
        })?;
        if crate::keystore::store_secret_key(path, &raw) {
            crate::keystore::secure_remove_plaintext_file(path);
            tracing::info!(path = %path.display(), "migrated plaintext secret key into system keystore");
        }
        return Ok(SecretKey::from_bytes(&raw));
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create key directory {}", parent.display()))?;
    }

    let key = SecretKey::generate();
    let raw = key.to_bytes();
    if crate::keystore::store_secret_key(path, &raw) {
        tracing::info!(path = %path.display(), "stored generated secret key in system keystore");
        return Ok(key);
    }

    std::fs::write(path, raw)
        .with_context(|| format!("failed to write secret key to {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        if let Err(err) = std::fs::set_permissions(path, perms) {
            tracing::warn!(path = %path.display(), %err, "failed to chmod 600 on secret key");
        }
    }

    Ok(key)
}

/// 校验并解析单个 `EndpointId`（公钥字符串）。
pub fn parse_endpoint_id(raw: &str) -> Result<iroh::EndpointId> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("endpoint id cannot be empty");
    }
    trimmed
        .parse()
        .with_context(|| format!("invalid endpoint id: {trimmed}"))
}

/// 将字节数组编码为无歧义 Base32 字符串（每 5 bit 映射 1 个字符）。
fn encode_readable_base32(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((acc >> bits) & 0x1F) as usize;
            out.push(READABLE_ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((acc << (5 - bits)) & 0x1F) as usize;
        out.push(READABLE_ALPHABET[idx] as char);
    }
    out
}

/// 从 Ed25519 `EndpointId` 生成纯端侧确定性人类可读短指纹（格式：`MD-XXXX-XXXX`）。
///
/// 安全边界：
/// - 仅用于 UI 展示、人工核对与本地设备簿快捷检索，绝不替代 256-bit Ed25519 公钥身份；
/// - 首次建立信任仍必须通过完整 `EndpointId` 或 `Ticket`。
pub fn short_node_code(raw_endpoint_id: &str) -> String {
    let trimmed = raw_endpoint_id.trim();
    let sample: [u8; 5] = if let Ok(id) = trimmed.parse::<iroh::EndpointId>() {
        let bytes = id.as_bytes();
        [bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]]
    } else {
        // 兼容非标准占位字符串（如测试或未就绪状态）：确定性折叠为 5 字节
        let mut fold = [0u8; 5];
        for (idx, b) in trimmed.bytes().enumerate() {
            fold[idx % 5] = fold[idx % 5].wrapping_mul(31).wrapping_add(b);
        }
        fold
    };
    let encoded = encode_readable_base32(&sample);
    format!("MD-{}-{}", &encoded[0..4], &encoded[4..8])
}

/// 生成 80-bit 操作系统 CSPRNG 高熵随机访问口令（格式：`XXXX-XXXX-XXXX-XXXX`，无 0/O/1/I 歧义）。
pub fn generate_access_token() -> String {
    // 复用 iroh::SecretKey::generate() 底层的操作系统 CSPRNG，零新增依赖
    let entropy = SecretKey::generate().to_bytes();
    let encoded = encode_readable_base32(&entropy[0..10]);
    format!(
        "{}-{}-{}-{}",
        &encoded[0..4],
        &encoded[4..8],
        &encoded[8..12],
        &encoded[12..16]
    )
}

fn normalize_short_code(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    let stripped = upper.strip_prefix("MD-").unwrap_or(&upper);
    stripped.chars().filter(|c| *c != '-' && !c.is_whitespace()).collect()
}

/// 在本地设备簿中按以下优先级解析简化输入（严守寻址名与密码学身份分离）：
/// 1. 精确设备别名（忽略大小写）；
/// 2. 精确短指纹码（如 `MD-7K9P-3X2Q` 或 `7K9P3X2Q`）；
/// 3. 完整 `EndpointId` 唯一前缀（至少 6 个字符）。
///
/// 若匹配到多台设备返回明确错误，绝不静默误连。
pub fn resolve_peer_alias<'a>(
    input: &str,
    devices: &'a [SavedDevice],
) -> Result<Option<&'a SavedDevice>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || devices.is_empty() {
        return Ok(None);
    }

    // 1. 精确别名匹配（忽略大小写）
    let by_name: Vec<&SavedDevice> = devices
        .iter()
        .filter(|d| !d.name.trim().is_empty() && d.name.trim().eq_ignore_ascii_case(trimmed))
        .collect();
    if by_name.len() == 1 {
        return Ok(Some(by_name[0]));
    }
    if by_name.len() > 1 {
        bail!("设备别名「{trimmed}」匹配到 {} 台设备，请区分别名或使用完整节点 ID", by_name.len());
    }

    // 2. 短指纹码精确匹配（支持 MD-XXXX-XXXX / XXXX-XXXX / XXXXXXXX）
    let norm_query = normalize_short_code(trimmed);
    if norm_query.len() == 8 {
        let by_code: Vec<&SavedDevice> = devices
            .iter()
            .filter(|d| normalize_short_code(&short_node_code(&d.peer_id)) == norm_query)
            .collect();
        if by_code.len() == 1 {
            return Ok(Some(by_code[0]));
        }
        if by_code.len() > 1 {
            bail!("短指纹「{trimmed}」匹配到 {} 台设备，请使用完整节点 ID", by_code.len());
        }
    }

    // 3. 完整 EndpointId 前缀匹配（至少 6 字符）
    if trimmed.len() >= 6 {
        let lower = trimmed.to_ascii_lowercase();
        let by_prefix: Vec<&SavedDevice> = devices
            .iter()
            .filter(|d| d.peer_id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if by_prefix.len() == 1 {
            return Ok(Some(by_prefix[0]));
        }
        if by_prefix.len() > 1 {
            bail!("节点 ID 前缀「{trimmed}」匹配到 {} 台设备，请提供更长前缀或完整 ID", by_prefix.len());
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_id(seed: u8) -> String {
        SecretKey::from_bytes(&[seed; 32]).public().to_string()
    }

    #[test]
    fn short_node_code_is_deterministic_and_readable() {
        let id = sample_id(42);
        let c1 = short_node_code(&id);
        let c2 = short_node_code(&id);
        assert_eq!(c1, c2);
        assert!(c1.starts_with("MD-"));
        assert_eq!(c1.len(), 12); // MD-XXXX-XXXX
        assert!(!c1.contains('0') && !c1.contains('O') && !c1.contains('1') && !c1.contains('I'));
    }

    #[test]
    fn generate_access_token_has_expected_format_and_uniqueness() {
        let t1 = generate_access_token();
        let t2 = generate_access_token();
        assert_ne!(t1, t2);
        assert_eq!(t1.len(), 19); // XXXX-XXXX-XXXX-XXXX
        assert_eq!(t1.split('-').count(), 4);
    }

    #[test]
    fn resolve_peer_alias_matches_name_short_code_prefix_and_rejects_ambiguous() {
        let id_a = sample_id(1);
        let id_b = sample_id(2);
        let code_a = short_node_code(&id_a);
        let devices = vec![
            SavedDevice {
                name: "Office-Mac".to_string(),
                peer_id: id_a.clone(),
                ..Default::default()
            },
            SavedDevice {
                name: "Home-Win".to_string(),
                peer_id: id_b.clone(),
                ..Default::default()
            },
        ];

        assert_eq!(
            resolve_peer_alias("office-mac", &devices).unwrap().unwrap().peer_id,
            id_a
        );
        assert_eq!(
            resolve_peer_alias(&code_a, &devices).unwrap().unwrap().peer_id,
            id_a
        );
        let compact = code_a.strip_prefix("MD-").unwrap().replace('-', "");
        assert_eq!(
            resolve_peer_alias(&compact.to_ascii_lowercase(), &devices)
                .unwrap()
                .unwrap()
                .peer_id,
            id_a
        );
        assert_eq!(
            resolve_peer_alias(&id_b[..8], &devices).unwrap().unwrap().peer_id,
            id_b
        );
        assert!(resolve_peer_alias("unknown-box", &devices).unwrap().is_none());

        // 同名设备必须拒绝，防止静默误连
        let dup = vec![
            SavedDevice {
                name: "Dup".to_string(),
                peer_id: id_a,
                ..Default::default()
            },
            SavedDevice {
                name: "dup".to_string(),
                peer_id: id_b,
                ..Default::default()
            },
        ];
        assert!(resolve_peer_alias("Dup", &dup).is_err());
    }
}
