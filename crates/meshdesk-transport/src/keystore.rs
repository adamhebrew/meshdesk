//! 操作系统级安全密钥库封装（macOS Keychain / Windows DPAPI / Linux 0600 回退）。
//!
//! - **私钥 (`meshdesk.key`)**：
//!   - macOS：写入登录钥匙串（`com.meshdesk.remote.keystore`），迁移完成后覆写并移除旧明文文件；
//!   - Windows：通过 `crypt32.dll` DPAPI 加密落盘至 `.dpapi`（系统服务模式自动启用 `CRYPTPROTECT_LOCAL_MACHINE`）；
//!   - Linux 或无头 CI 钥匙串不可用时：透明回退至 `0600` 权限文件。
//! - **访问口令 (`access_token`)**：
//!   - 在 `meshdesk.toml` 中以 `__KEYSTORE__` 哨兵占位，真实口令存入系统密钥库，避免明文长期驻留磁盘。

use std::path::{Path, PathBuf};

/// `meshdesk.toml` 中表示访问口令已托管至系统密钥库的占位哨兵。
pub const KEYSTORE_TOKEN_SENTINEL: &str = "__KEYSTORE__";

#[cfg(target_os = "macos")]
const MACOS_KEYCHAIN_SERVICE: &str = "com.meshdesk.remote.keystore";

#[cfg(target_os = "windows")]
const DPAPI_MAGIC: &[u8; 8] = b"MDDPAPI1";

fn keystore_disabled() -> bool {
    std::env::var("MESHDESK_DISABLE_KEYSTORE")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// 计算路径的确定性短哈希，确保不同配置目录或测试临时目录在系统密钥库中互不冲突；
/// 当目标文件或父目录尚未创建时逐级向上规范化最近已存在祖先目录，避免 macOS `/var` 与 `/private/var` 前后哈希漂移。
#[cfg(any(target_os = "macos", test))]
fn path_scope_hash(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| {
        let mut tail = Vec::new();
        let mut cursor = path;
        while let Some(parent) = cursor.parent() {
            if let Some(name) = cursor.file_name() {
                tail.push(name.to_os_string());
            }
            if !parent.as_os_str().is_empty()
                && let Ok(mut canon) = parent.canonicalize()
            {
                for part in tail.into_iter().rev() {
                    canon.push(part);
                }
                return canon;
            }
            cursor = parent;
        }
        path.to_path_buf()
    });
    let normalized = resolved.to_string_lossy().to_ascii_lowercase();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in normalized.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(any(target_os = "macos", test))]
fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let s = hex.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let pair = std::str::from_utf8(chunk).ok()?;
        let val = u8::from_str_radix(pair, 16).ok()?;
        out.push(val);
    }
    Some(out)
}

/// 覆写清零并删除旧明文密钥文件（忽略符号链接）。
pub fn secure_remove_plaintext_file(path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let len = meta.len().min(65536) as usize;
    if len > 0 {
        let _ = std::fs::write(path, vec![0u8; len]);
    }
    let _ = std::fs::remove_file(path);
}

#[cfg(target_os = "windows")]
mod win_dpapi {
    use std::ffi::c_void;
    use std::path::{Path, PathBuf};

    use super::DPAPI_MAGIC;
    use crate::config::is_system_service_mode;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const CRYPTPROTECT_LOCAL_MACHINE: u32 = 0x4;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub fn protect(plain: &[u8]) -> Option<Vec<u8>> {
        let mut input_copy = plain.to_vec();
        let in_blob = DataBlob {
            cb_data: u32::try_from(input_copy.len()).ok()?,
            pb_data: input_copy.as_mut_ptr(),
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let flags = if is_system_service_mode() {
            CRYPTPROTECT_UI_FORBIDDEN | CRYPTPROTECT_LOCAL_MACHINE
        } else {
            CRYPTPROTECT_UI_FORBIDDEN
        };
        // SAFETY: 输入缓冲在调用期间有效，输出由 Windows 分配并在拷贝后立即 LocalFree。
        let ok = unsafe {
            CryptProtectData(
                &raw const in_blob,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                flags,
                &raw mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return None;
        }
        let mut wrapped = Vec::with_capacity(DPAPI_MAGIC.len() + out_blob.cb_data as usize);
        wrapped.extend_from_slice(DPAPI_MAGIC);
        // SAFETY: Windows 保证 pb_data 指向 cb_data 字节有效内存。
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        wrapped.extend_from_slice(slice);
        unsafe {
            let _ = LocalFree(out_blob.pb_data.cast::<c_void>());
        }
        Some(wrapped)
    }

    pub fn unprotect(wrapped: &[u8]) -> Option<Vec<u8>> {
        let cipher = wrapped.strip_prefix(DPAPI_MAGIC)?;
        let mut cipher_copy = cipher.to_vec();
        let in_blob = DataBlob {
            cb_data: u32::try_from(cipher_copy.len()).ok()?,
            pb_data: cipher_copy.as_mut_ptr(),
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: 输入密文在调用期间有效，解密输出在拷贝后清零并 LocalFree。
        let ok = unsafe {
            CryptUnprotectData(
                &raw const in_blob,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return None;
        }
        // SAFETY: Windows 保证 pb_data 指向 cb_data 字节有效内存。
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let plain = slice.to_vec();
        unsafe {
            std::ptr::write_bytes(out_blob.pb_data, 0, out_blob.cb_data as usize);
            let _ = LocalFree(out_blob.pb_data.cast::<c_void>());
        }
        Some(plain)
    }

    pub fn key_dpapi_path(key_path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.dpapi", key_path.display()))
    }

    pub fn token_dpapi_path(config_path: &Path, scope: &str) -> PathBuf {
        let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        dir.join(format!(".meshdesk_token_{scope}.dpapi"))
    }
}

#[cfg(target_os = "macos")]
mod macos_keychain {
    use std::process::Command;

    use super::{MACOS_KEYCHAIN_SERVICE, bytes_to_hex, hex_to_bytes};

    pub fn write_secret(account: &str, bytes: &[u8]) -> bool {
        let hex = bytes_to_hex(bytes);
        Command::new("/usr/bin/security")
            .args([
                "add-generic-password",
                "-U",
                "-s",
                MACOS_KEYCHAIN_SERVICE,
                "-a",
                account,
                "-w",
                &hex,
            ])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    pub fn read_secret(account: &str) -> Option<Vec<u8>> {
        let out = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-w",
                "-s",
                MACOS_KEYCHAIN_SERVICE,
                "-a",
                account,
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let raw = String::from_utf8(out.stdout).ok()?;
        hex_to_bytes(&raw)
    }

    pub fn delete_secret(account: &str) -> bool {
        Command::new("/usr/bin/security")
            .args([
                "delete-generic-password",
                "-s",
                MACOS_KEYCHAIN_SERVICE,
                "-a",
                account,
            ])
            .output()
            .is_ok_and(|o| o.status.success())
    }
}

/// 将 32 字节节点私钥存入系统密钥库；返回 `true` 表示已安全托管，调用方可删除明文文件。
pub fn store_secret_key(key_path: &Path, key_bytes: &[u8; 32]) -> bool {
    if keystore_disabled() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let account = format!("identity:{}", path_scope_hash(key_path));
        return macos_keychain::write_secret(&account, key_bytes);
    }
    #[cfg(target_os = "windows")]
    {
        let Some(blob) = win_dpapi::protect(key_bytes) else {
            return false;
        };
        let dst = win_dpapi::key_dpapi_path(key_path);
        if let Some(parent) = dst.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        return std::fs::write(&dst, blob).is_ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (key_path, key_bytes);
        false
    }
}

/// 从系统密钥库读取 32 字节节点私钥。
pub fn load_secret_key(key_path: &Path) -> Option<[u8; 32]> {
    if keystore_disabled() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let account = format!("identity:{}", path_scope_hash(key_path));
        let bytes = macos_keychain::read_secret(&account)?;
        return bytes.try_into().ok();
    }
    #[cfg(target_os = "windows")]
    {
        let src = win_dpapi::key_dpapi_path(key_path);
        let wrapped = std::fs::read(&src).ok()?;
        let plain = win_dpapi::unprotect(&wrapped)?;
        return plain.try_into().ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = key_path;
        None
    }
}

/// 将指定作用域（`global` / `host` / `client`）的访问口令存入系统密钥库。
pub fn store_access_token(config_path: &Path, scope: &str, token: &str) -> bool {
    if keystore_disabled() || token.is_empty() || token == KEYSTORE_TOKEN_SENTINEL {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let account = format!("token:{scope}:{}", path_scope_hash(config_path));
        return macos_keychain::write_secret(&account, token.as_bytes());
    }
    #[cfg(target_os = "windows")]
    {
        let Some(blob) = win_dpapi::protect(token.as_bytes()) else {
            return false;
        };
        let dst = win_dpapi::token_dpapi_path(config_path, scope);
        if let Some(parent) = dst.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        return std::fs::write(&dst, blob).is_ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (config_path, scope, token);
        false
    }
}

/// 从系统密钥库读取指定作用域的访问口令。
pub fn load_access_token(config_path: &Path, scope: &str) -> Option<String> {
    if keystore_disabled() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let account = format!("token:{scope}:{}", path_scope_hash(config_path));
        let bytes = macos_keychain::read_secret(&account)?;
        return String::from_utf8(bytes).ok();
    }
    #[cfg(target_os = "windows")]
    {
        let src = win_dpapi::token_dpapi_path(config_path, scope);
        let wrapped = std::fs::read(&src).ok()?;
        let plain = win_dpapi::unprotect(&wrapped)?;
        return String::from_utf8(plain).ok();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (config_path, scope);
        None
    }
}

/// 删除系统密钥库中指定作用域的访问口令。
pub fn delete_access_token(config_path: &Path, scope: &str) {
    if keystore_disabled() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let account = format!("token:{scope}:{}", path_scope_hash(config_path));
        let _ = macos_keychain::delete_secret(&account);
    }
    #[cfg(target_os = "windows")]
    {
        let dst = win_dpapi::token_dpapi_path(config_path, scope);
        let _ = std::fs::remove_file(dst);
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (config_path, scope);
    }
}

/// 一键卸载清理：移除系统密钥库中与当前配置/数据目录关联的私钥与全部口令条目，返回清理数量。
pub fn purge_keystore_for_uninstall(config_path: &Path, data_dir: &Path) -> usize {
    #[allow(unused_mut)]
    let mut removed = 0usize;
    let key_candidates: Vec<PathBuf> = vec![data_dir.join("meshdesk.key")];
    #[cfg(target_os = "macos")]
    {
        for kp in &key_candidates {
            let acc = format!("identity:{}", path_scope_hash(kp));
            if macos_keychain::delete_secret(&acc) {
                removed += 1;
            }
        }
        for scope in ["global", "host", "client"] {
            let acc = format!("token:{scope}:{}", path_scope_hash(config_path));
            if macos_keychain::delete_secret(&acc) {
                removed += 1;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for kp in &key_candidates {
            if std::fs::remove_file(win_dpapi::key_dpapi_path(kp)).is_ok() {
                removed += 1;
            }
        }
        for scope in ["global", "host", "client"] {
            if std::fs::remove_file(win_dpapi::token_dpapi_path(config_path, scope)).is_ok() {
                removed += 1;
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (config_path, &key_candidates);
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_scope_hash_are_deterministic() {
        let sample = [0x12u8, 0xab, 0x00, 0xff, 0x42];
        let hex = bytes_to_hex(&sample);
        assert_eq!(hex, "12ab00ff42");
        assert_eq!(hex_to_bytes(&hex).unwrap(), sample);
        assert!(hex_to_bytes("abc").is_none());

        let h1 = path_scope_hash(Path::new("/tmp/meshdesk-a"));
        let h2 = path_scope_hash(Path::new("/tmp/meshdesk-a"));
        let h3 = path_scope_hash(Path::new("/tmp/meshdesk-b"));
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);

        let base = std::env::temp_dir().join(format!(
            "meshdesk-scope-hash-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let nested = base.join("sub").join("meshdesk.toml");
        let before = path_scope_hash(&nested);
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, "# test\n").unwrap();
        let after = path_scope_hash(&nested);
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_dpapi_roundtrip_protects_secret_key_and_token() {
        let dir = std::env::temp_dir().join(format!(
            "meshdesk-dpapi-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let key_path = dir.join("meshdesk.key");
        let cfg_path = dir.join("meshdesk.toml");

        let raw_key = [7u8; 32];
        assert!(store_secret_key(&key_path, &raw_key));
        assert_eq!(load_secret_key(&key_path), Some(raw_key));

        assert!(store_access_token(&cfg_path, "host", "ABCD-EFGH-2345-6789"));
        assert_eq!(
            load_access_token(&cfg_path, "host").as_deref(),
            Some("ABCD-EFGH-2345-6789")
        );

        let purged = purge_keystore_for_uninstall(&cfg_path, &dir);
        assert!(purged >= 2);
        assert!(load_secret_key(&key_path).is_none());
        assert!(load_access_token(&cfg_path, "host").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
