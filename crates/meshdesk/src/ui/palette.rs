//! RustDesk 风格深浅双主题调色板与基础徽章/卡片绘制辅助。

use eframe::egui::{self, Color32, CornerRadius, Margin, Stroke};

#[derive(Debug, Clone, Copy)]
pub struct UiTheme {
    pub bg_canvas: Color32,
    pub bg_panel: Color32,
    pub bg_card: Color32,
    pub bg_elevated: Color32,
    pub border: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub danger: Color32,
}

impl UiTheme {
    pub fn for_dark(dark: bool) -> Self {
        if dark {
            Self {
                bg_canvas: Color32::from_rgb(15, 23, 42),
                bg_panel: Color32::from_rgb(11, 17, 29),
                bg_card: Color32::from_rgb(19, 28, 46),
                bg_elevated: Color32::from_rgb(30, 41, 59),
                border: Color32::from_rgb(51, 65, 85),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(148, 163, 184),
                accent: Color32::from_rgb(37, 99, 235),
                ok: Color32::from_rgb(16, 185, 129),
                warn: Color32::from_rgb(245, 158, 11),
                danger: Color32::from_rgb(225, 29, 72),
            }
        } else {
            Self {
                bg_canvas: Color32::from_rgb(248, 250, 252),
                bg_panel: Color32::from_rgb(255, 255, 255),
                bg_card: Color32::from_rgb(255, 255, 255),
                bg_elevated: Color32::from_rgb(241, 245, 249),
                border: Color32::from_rgb(226, 232, 240),
                text_primary: Color32::from_rgb(15, 23, 42),
                text_muted: Color32::from_rgb(100, 116, 139),
                accent: Color32::from_rgb(37, 99, 235),
                ok: Color32::from_rgb(5, 150, 105),
                warn: Color32::from_rgb(217, 119, 6),
                danger: Color32::from_rgb(225, 29, 72),
            }
        }
    }

    pub fn card_frame(&self) -> egui::Frame {
        egui::Frame::new()
            .fill(self.bg_card)
            .stroke(Stroke::new(1.0_f32, self.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
    }
}

pub fn status_pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).color(fg).size(11.0).strong());
        });
}

const READABLE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// 将 64 位十六进制 Ed25519 EndpointId 渲染为与 `meshdesk_transport::identity::short_node_code`
/// 完全一致的纯端侧确定性短指纹（`MD-XXXX-XXXX`），不引入任何网络层依赖。
pub fn short_peer_label(id: &str) -> String {
    let t = id.trim();
    if t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut sample = [0u8; 5];
        for (i, slot) in sample.iter_mut().enumerate() {
            if let Ok(byte) = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16) {
                *slot = byte;
            }
        }
        let mut out = String::with_capacity(8);
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        for b in sample {
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                let idx = ((acc >> bits) & 0x1F) as usize;
                out.push(READABLE_ALPHABET[idx] as char);
            }
        }
        return format!("MD-{}-{}", &out[0..4], &out[4..8]);
    }
    if t.len() <= 18 {
        return t.to_string();
    }
    format!("{}…{}", &t[..8], &t[t.len() - 6..])
}
