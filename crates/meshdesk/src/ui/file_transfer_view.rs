//! 同进程文件传输标签页纯视图组件（支持拖拽上传、路径上传、远端文件检索与一键下载）。

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};

use crate::state::session::{FileSessionState, LinkPathKind, RemoteFileRow};

use super::palette::UiTheme;

/// 文件传输视图触发的外部命令（由 `app/shell_files.rs` 执行异步网络 IO）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileViewCommand {
    Refresh,
    PushPath(String),
    PushPaths(Vec<String>),
    PullFile {
        remote_name: String,
        dest_dir: String,
    },
}

/// 渲染单个文件传输标签页主体界面，返回本帧触发的文件传输命令列表。
pub fn render_file_transfer_view(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    session: &mut FileSessionState,
    theme: UiTheme,
) -> Vec<FileViewCommand> {
    let mut cmds = Vec::new();

    // 捕获系统文件管理器拖放至窗口的全部本地文件/目录（支持多文件队列顺序上传）
    let dropped: Vec<String> = ctx.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .filter_map(|f| f.path.as_ref().map(|p| p.display().to_string()))
            .collect()
    });
    if !dropped.is_empty() {
        if let Some(first) = dropped.first() {
            session.upload_path_input = first.clone();
        }
        cmds.push(FileViewCommand::PushPaths(dropped));
    }

    // 1. 顶部标题、链路状态胶囊与刷新/搜索栏
    egui::Frame::new()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (dot_color, path_label) = match session.path {
                    LinkPathKind::DirectP2p => (theme.ok, "P2P 直连"),
                    LinkPathKind::Relay => (theme.warn, "中继"),
                    LinkPathKind::Connecting => (theme.text_muted, "待连接"),
                };
                ui.label(RichText::new("●").size(10.0).color(dot_color));
                ui.label(
                    RichText::new(format!("{} · 文件传输", session.display_name))
                        .strong()
                        .size(15.0)
                        .color(theme.text_primary),
                );
                ui.label(RichText::new(path_label).size(11.5).color(dot_color));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!session.busy, egui::Button::new("刷新目录"))
                        .clicked()
                    {
                        cmds.push(FileViewCommand::Refresh);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut session.filter_keyword)
                            .hint_text("搜索远端文件名...")
                            .desired_width(210.0),
                    );
                });
            });
            ui.add_space(4.0);
            let dir_text = if session.remote_dir.is_empty() {
                "远端共享目录：未加载".to_string()
            } else {
                format!(
                    "远端共享目录：{}（共 {} 个文件）",
                    session.remote_dir,
                    session.remote_files.len()
                )
            };
            ui.label(RichText::new(dir_text).size(12.0).color(theme.text_muted));
        });

    ui.add_space(8.0);

    // 2. 上传路径栏 & 本地下载目录栏
    egui::Frame::new()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("上传文件/目录：").size(12.5).color(theme.text_muted));
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut session.upload_path_input)
                        .hint_text("输入本地路径，或直接从访达/资源管理器拖拽文件到此处")
                        .desired_width((ui.available_width() - 120.0).max(200.0)),
                );
                let enter_submit =
                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let trimmed = session.upload_path_input.trim().to_string();
                let can_push = !session.busy && !trimmed.is_empty();
                if ui
                    .add_enabled(
                        can_push,
                        egui::Button::new(RichText::new("上传").color(Color32::WHITE))
                            .fill(theme.accent),
                    )
                    .clicked()
                    || (enter_submit && can_push)
                {
                    cmds.push(FileViewCommand::PushPath(trimmed));
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("本地下载目录：").size(12.5).color(theme.text_muted));
                ui.add(
                    egui::TextEdit::singleline(&mut session.local_download_dir)
                        .hint_text("默认使用已配置的共享目录")
                        .desired_width((ui.available_width() - 16.0).max(220.0)),
                );
            });
        });

    ui.add_space(8.0);

    // 3. 实时进度条或状态/错误横幅
    if let Some(prog) = &session.progress {
        let ratio = if prog.total_bytes > 0 {
            (prog.transferred_bytes as f32 / prog.total_bytes as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let text = format!(
            "{}  {} / {} ({:.0}%)",
            prog.label,
            format_bytes(prog.transferred_bytes),
            format_bytes(prog.total_bytes),
            ratio * 100.0
        );
        ui.add(egui::ProgressBar::new(ratio).text(text).animate(true));
        ui.add_space(6.0);
    } else if let Some(err) = &session.last_error {
        ui.label(RichText::new(err).size(12.5).color(theme.danger));
        ui.add_space(4.0);
    } else if !session.status_message.is_empty() {
        ui.label(
            RichText::new(&session.status_message)
                .size(12.0)
                .color(theme.text_muted),
        );
        ui.add_space(4.0);
    }

    // 4. 远端文件列表（滚动区 + 一键下载）
    let filtered = filter_remote_files(&session.remote_files, &session.filter_keyword);
    let dest_dir = session.local_download_dir.trim().to_string();
    let busy = session.busy;

    egui::Frame::new()
        .fill(theme.bg_panel)
        .stroke(Stroke::new(1.0_f32, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            if filtered.is_empty() {
                ui.centered_and_justified(|ui| {
                    let empty_hint = if session.busy {
                        "正在加载远端共享目录..."
                    } else if session.remote_files.is_empty() {
                        "远端共享目录为空，可拖入本地文件或点击上方「上传」"
                    } else {
                        "未找到匹配的远端文件"
                    };
                    ui.label(RichText::new(empty_hint).color(theme.text_muted));
                });
                return;
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for row in filtered {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&row.name)
                                    .size(13.0)
                                    .color(theme.text_primary),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(!busy, egui::Button::new("下载"))
                                        .clicked()
                                    {
                                        cmds.push(FileViewCommand::PullFile {
                                            remote_name: row.name.clone(),
                                            dest_dir: dest_dir.clone(),
                                        });
                                    }
                                    ui.add_space(8.0);
                                    ui.label(
                                        RichText::new(format_bytes(row.size))
                                            .monospace()
                                            .size(12.0)
                                            .color(theme.text_muted),
                                    );
                                },
                            );
                        });
                        ui.separator();
                    }
                });
        });

    cmds
}

/// 按关键字对远端文件列表进行大小写不敏感子串过滤。
pub fn filter_remote_files<'a>(
    files: &'a [RemoteFileRow],
    keyword: &str,
) -> Vec<&'a RemoteFileRow> {
    let kw = keyword.trim().to_ascii_lowercase();
    if kw.is_empty() {
        return files.iter().collect();
    }
    files
        .iter()
        .filter(|f| f.name.to_ascii_lowercase().contains(&kw))
        .collect()
}

/// 人类可读的字节容量格式化（`B / KiB / MiB / GiB`）。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.2} MiB", b / MIB)
    } else {
        format!("{:.2} GiB", b / GIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_covers_all_magnitude_tiers() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 + 512 * 1024), "2.50 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
    }

    #[test]
    fn filter_remote_files_matches_case_insensitively() {
        let rows = vec![
            RemoteFileRow {
                name: "Report_2027.PDF".to_string(),
                size: 120,
            },
            RemoteFileRow {
                name: "docs/notes.md".to_string(),
                size: 40,
            },
        ];
        assert_eq!(filter_remote_files(&rows, "").len(), 2);
        let hits = filter_remote_files(&rows, "pdf");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Report_2027.PDF");
    }
}
