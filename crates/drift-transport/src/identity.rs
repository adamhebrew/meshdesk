use std::path::Path;

use anyhow::{Context, Result, bail};
use iroh::SecretKey;

/// 从本地文件加载持久化私钥；若文件不存在则自动生成并保存。
/// 持久化私钥可保证节点 `EndpointId` 固定，便于写入 `iroh-relay` 白名单与客户端配置。
pub fn load_or_generate_secret_key(path: &Path) -> Result<SecretKey> {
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
        return Ok(SecretKey::from_bytes(&raw));
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create key directory {}", parent.display()))?;
    }

    let key = SecretKey::generate();
    std::fs::write(path, key.to_bytes())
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
