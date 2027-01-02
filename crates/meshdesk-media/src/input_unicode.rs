//! 跨平台 Unicode / 中文 IME 与非 BMP（Emoji / CJK 扩展区）安全文本注入模块。
//!
//! - Windows：通过 Win32 `SendInput(KEYEVENTF_UNICODE)` 为每个 UTF-16 码元发送严格配对的
//!   Down + Up 事件（含高/低代理对完整抬起，彻底避免残留代理状态与丢字）；
//! - macOS：按 `<= 16` 个 UTF-16 码元分段调用 `enigo.text`，规避 CoreGraphics 单事件
//!   `CGEventKeyboardSetUnicodeString` 20 码元截断上限；
//! - Linux：过滤 NUL 字节后分段注入，确保长串中文与 Emoji 稳定送达。

use anyhow::Result;
#[cfg(not(target_os = "windows"))]
use anyhow::anyhow;
use enigo::Enigo;
#[cfg(not(target_os = "windows"))]
use enigo::Keyboard;

/// 单次分段注入允许的最大 UTF-16 码元数（低于 macOS CoreGraphics 20 码元安全阈值）。
pub const MAX_TEXT_CHUNK_UTF16_UNITS: usize = 16;

/// 将字符串规划为 Win32 `KEYEVENTF_UNICODE` 所需的 `(utf16_unit, is_key_up)` 序列：
/// - 过滤 `\0` 控制符；
/// - BMP 字符发送 `(u, false), (u, true)`；
/// - 非 BMP 字符（如 Emoji / CJK Ext-B）按高代理 Down → 低代理 Down → 高代理 Up → 低代理 Up 配对发送。
pub fn build_utf16_key_events(text: &str) -> Vec<(u16, bool)> {
    let mut events = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        if ch == '\0' {
            continue;
        }
        let encoded = ch.encode_utf16(&mut buf);
        for &unit in encoded.iter() {
            events.push((unit, false));
        }
        for &unit in encoded.iter() {
            events.push((unit, true));
        }
    }
    events
}

/// 将任意 UTF-8 文本按字符边界切分为每段不超过 `max_utf16_units` 的子串（过滤 `\0`）。
pub fn split_text_by_utf16_units(text: &str, max_utf16_units: usize) -> Vec<String> {
    let limit = max_utf16_units.max(2);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut cur_units = 0usize;

    for ch in text.chars() {
        if ch == '\0' {
            continue;
        }
        let u = ch.len_utf16();
        if cur_units + u > limit && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            cur_units = 0;
        }
        current.push(ch);
        cur_units += u;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(target_os = "windows")]
mod win_unicode {
    use super::build_utf16_key_events;
    use anyhow::{Result, anyhow};

    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const KEYEVENTF_UNICODE: u32 = 0x0004;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        w_vk: u16,
        w_scan: u16,
        dw_flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    union InputUnion {
        _mi: MouseInput,
        ki: KeybdInput,
    }

    #[repr(C)]
    struct Input {
        r#type: u32,
        u: InputUnion,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
    }

    pub fn send_unicode_text(text: &str) -> Result<()> {
        let planned = build_utf16_key_events(text);
        if planned.is_empty() {
            return Ok(());
        }
        let inputs: Vec<Input> = planned
            .into_iter()
            .map(|(unit, is_up)| Input {
                r#type: INPUT_KEYBOARD,
                u: InputUnion {
                    ki: KeybdInput {
                        w_vk: 0,
                        w_scan: unit,
                        dw_flags: if is_up {
                            KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                        } else {
                            KEYEVENTF_UNICODE
                        },
                        time: 0,
                        dw_extra_info: 0,
                    },
                },
            })
            .collect();

        // 分批提交，防止超长剪贴板/IME 文本单次 SendInput 触发系统队列限制
        for batch in inputs.chunks(64) {
            // SAFETY: `Input` 与 Win32 `INPUT` ABI 完全一致，指针与长度来自有效切片。
            let sent = unsafe {
                SendInput(
                    batch.len() as u32,
                    batch.as_ptr(),
                    std::mem::size_of::<Input>() as i32,
                )
            };
            if sent as usize != batch.len() {
                return Err(anyhow!(
                    "SendInput unicode text partially blocked ({sent}/{})",
                    batch.len()
                ));
            }
        }
        Ok(())
    }
}

/// 跨平台安全注入 Unicode 文本（Windows 走原生 UTF-16 配对 `SendInput`，macOS/Linux 分段走 `enigo`）。
pub fn inject_unicode_text(enigo: &mut Enigo, text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        let _ = enigo;
        win_unicode::send_unicode_text(text)
    }
    #[cfg(not(target_os = "windows"))]
    {
        for chunk in split_text_by_utf16_units(text, MAX_TEXT_CHUNK_UTF16_UNITS) {
            enigo
                .text(&chunk)
                .map_err(|e| anyhow!("text inject failed: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_key_events_pair_bmp_cjk_and_non_bmp_surrogates_cleanly() {
        // '你' (U+4F60, BMP) + '🚀' (U+1F680 -> 0xD83D, 0xDE80) + NUL (ignored) + '𠮷' (U+20BB7 -> 0xD842, 0xDFB7)
        let evs = build_utf16_key_events("你🚀\0𠮷");
        assert_eq!(
            evs,
            vec![
                (0x4F60, false),
                (0x4F60, true),
                (0xD83D, false),
                (0xDE80, false),
                (0xD83D, true),
                (0xDE80, true),
                (0xD842, false),
                (0xDFB7, false),
                (0xD842, true),
                (0xDFB7, true),
            ]
        );
    }

    #[test]
    fn split_text_respects_utf16_budget_and_never_splits_surrogates() {
        let s = "你好世界🚀🎉MeshDesk测试文本超长输入验证";
        let chunks = split_text_by_utf16_units(s, 8);
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(c.encode_utf16().count() <= 8, "chunk too long: {c}");
        }
        assert_eq!(chunks.concat(), s);
    }
}
