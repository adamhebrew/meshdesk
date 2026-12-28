#[cfg(test)]
mod tests;
mod transfers;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use iroh::RelayUrl;
use meshdesk_media::capture::ScreenCapturer;
use meshdesk_transport::config::resolve_data_path;
use meshdesk_transport::relay_probe::probe_relay_connectivity_with_ca;
use tokio::runtime::Handle;

use crate::autostart::{
    AutostartStatusInfo, install_autostart, query_autostart_status, uninstall_autostart,
};
use crate::console_state::FileRow;
use crate::remote_client::{PeerTarget, RemoteClient};

pub const MAX_TRANSFER_HISTORY: usize = 30;

/// UI 重绘触发钩子：生产环境绑定 `ctx.request_repaint()`，无头单测注入空操作或计数钩子。
pub type RepaintHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorItem {
    pub index: usize,
    pub name: String,
    pub width: u16,
    pub height: u16,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct TransferRecord {
    pub is_upload: bool,
    pub filename: String,
    pub bytes: u64,
    pub elapsed_secs: f64,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub enum ProbeOutcome {
    Idle,
    Loading(String),
    PingOk {
        path_kind: String,
        path_detail: String,
        rtt_ms: f64,
        host_note: String,
    },
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayProbeState {
    Idle,
    Probing { url: String },
    Ok { url: String, latency_ms: u64, detail: String },
    Err { url: String, detail: String },
}

#[derive(Debug, Clone)]
pub enum RemoteFilesState {
    Idle,
    Loading(String),
    Loaded { dir: String, files: Vec<FileRow> },
    Err(String),
}

#[derive(Debug, Default)]
pub struct DrainReport {
    pub notices: Vec<(String, bool)>,
    pub transfer_finished: bool,
}

pub(crate) enum AsyncEvent {
    Probe { gen_id: u64, outcome: ProbeOutcome },
    RelayProbe { gen_id: u64, state: RelayProbeState },
    RemoteFiles(RemoteFilesState),
    TransferProgress {
        transferred_bytes: u64,
        total_bytes: u64,
        status: String,
    },
    TransferDone {
        record: TransferRecord,
        notice: (String, bool),
    },
    Autostart {
        info: AutostartStatusInfo,
        notice: Option<(String, bool)>,
    },
    Monitors(Vec<MonitorItem>),
}

/// 桌面控制台异步任务协调器深模块（零 `egui`/`eframe` 依赖）：
/// 建立在 `Remote Client` seam 之上，统一托管 Probe、File Transfer、显示器枚举与开机自启查询/操作，
/// 封装 Tokio/线程调度、传输忙态互斥、进度格式化与历史记录上限裁剪。
pub struct ConsoleTaskCoordinator {
    pub(crate) rt_handle: Handle,
    pub(crate) remote_client: Arc<dyn RemoteClient>,
    pub(crate) ev_tx: mpsc::Sender<AsyncEvent>,
    ev_rx: mpsc::Receiver<AsyncEvent>,

    probe: ProbeOutcome,
    probe_gen: u64,
    relay_probe: RelayProbeState,
    relay_probe_gen: u64,
    remote_files: RemoteFilesState,
    pub(crate) transfer_busy: bool,
    pub(crate) transfer_status: String,
    pub(crate) transfer_progress: Option<(u64, u64)>,
    transfer_history: VecDeque<TransferRecord>,
    monitors: Vec<MonitorItem>,
    autostart: AutostartStatusInfo,
    autostart_busy: bool,
}

impl ConsoleTaskCoordinator {
    pub fn new(rt_handle: Handle, remote_client: Arc<dyn RemoteClient>) -> Self {
        let (ev_tx, ev_rx) = mpsc::channel();
        Self {
            rt_handle,
            remote_client,
            ev_tx,
            ev_rx,
            probe: ProbeOutcome::Idle,
            probe_gen: 0,
            relay_probe: RelayProbeState::Idle,
            relay_probe_gen: 0,
            remote_files: RemoteFilesState::Idle,
            transfer_busy: false,
            transfer_status: String::new(),
            transfer_progress: None,
            transfer_history: VecDeque::with_capacity(MAX_TRANSFER_HISTORY),
            monitors: Vec::new(),
            autostart: AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "检测中...".to_string(),
                detail: String::new(),
            },
            autostart_busy: false,
        }
    }

    pub fn probe(&self) -> &ProbeOutcome {
        &self.probe
    }

    pub fn relay_probe(&self) -> &RelayProbeState {
        &self.relay_probe
    }

    pub fn remote_files(&self) -> &RemoteFilesState {
        &self.remote_files
    }

    pub fn transfer_busy(&self) -> bool {
        self.transfer_busy
    }

    pub fn transfer_status(&self) -> &str {
        &self.transfer_status
    }

    pub fn transfer_progress(&self) -> Option<(u64, u64)> {
        self.transfer_progress
    }

    pub fn transfer_history(&self) -> &VecDeque<TransferRecord> {
        &self.transfer_history
    }

    pub fn clear_transfer_history(&mut self) {
        self.transfer_history.clear();
    }

    pub fn monitors(&self) -> &[MonitorItem] {
        &self.monitors
    }

    pub fn autostart(&self) -> &AutostartStatusInfo {
        &self.autostart
    }

    pub fn autostart_busy(&self) -> bool {
        self.autostart_busy
    }

    pub fn start_ping_probe(&mut self, target: PeerTarget, repaint: RepaintHook) {
        self.probe_gen = self.probe_gen.wrapping_add(1);
        let gen_id = self.probe_gen;
        self.probe = ProbeOutcome::Loading("正在探测远端节点连通性与 NAT 打洞状态...".to_string());
        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let outcome = match client.ping_once(&target, "desktop-probe").await {
                Ok(sample) => {
                    let rtt_ms = (sample.rtt.as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                    ProbeOutcome::PingOk {
                        path_kind: sample.path.kind.to_string(),
                        path_detail: sample.path.to_string(),
                        rtt_ms,
                        host_note: sample.host_note,
                    }
                }
                Err(err) => ProbeOutcome::Err(format!("探测失败：{err}")),
            };
            let _ = tx.send(AsyncEvent::Probe { gen_id, outcome });
            repaint();
        });
    }

    pub fn start_relay_probe(
        &mut self,
        raw_url: String,
        raw_ca_cert: Option<String>,
        repaint: RepaintHook,
    ) {
        self.relay_probe_gen = self.relay_probe_gen.wrapping_add(1);
        let gen_id = self.relay_probe_gen;
        let trimmed = raw_url.trim().to_string();
        if trimmed.is_empty() {
            self.relay_probe = RelayProbeState::Err {
                url: trimmed,
                detail: "请先填写私有中继地址（如 https://sync.example.com、https://IP:8443 或 http://IP:3340）".to_string(),
            };
            return;
        }
        let parsed: RelayUrl = match trimmed.parse() {
            Ok(u) => u,
            Err(err) => {
                self.relay_probe = RelayProbeState::Err {
                    url: trimmed,
                    detail: format!("中继地址格式无效：{err}"),
                };
                return;
            }
        };
        let ca_path = raw_ca_cert
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| resolve_data_path(Path::new(s)));
        self.relay_probe = RelayProbeState::Probing { url: trimmed };
        let tx = self.ev_tx.clone();
        self.rt_handle.spawn(async move {
            let res = probe_relay_connectivity_with_ca(
                &parsed,
                ca_path.as_deref(),
                Duration::from_secs(6),
            )
            .await;
            let state = if res.reachable {
                RelayProbeState::Ok {
                    url: res.relay_url,
                    latency_ms: res.latency_ms,
                    detail: res.detail,
                }
            } else {
                RelayProbeState::Err {
                    url: res.relay_url,
                    detail: res.detail,
                }
            };
            let _ = tx.send(AsyncEvent::RelayProbe { gen_id, state });
            repaint();
        });
    }

    pub fn start_list_files(&mut self, target: PeerTarget, repaint: RepaintHook) {
        self.remote_files = RemoteFilesState::Loading("正在读取远端共享目录...".to_string());
        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let state = match client.list_files(&target).await {
                Ok(listing) => RemoteFilesState::Loaded {
                    dir: listing.dir,
                    files: listing
                        .files
                        .into_iter()
                        .map(|f| FileRow {
                            name: f.name,
                            size: f.size,
                        })
                        .collect(),
                },
                Err(err) => RemoteFilesState::Err(format!("读取失败：{err}")),
            };
            let _ = tx.send(AsyncEvent::RemoteFiles(state));
            repaint();
        });
    }

    pub fn refresh_monitors_async(&self, repaint: Option<RepaintHook>) {
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let list = ScreenCapturer::list_monitors()
                .unwrap_or_default()
                .into_iter()
                .map(|m| MonitorItem {
                    index: m.index,
                    name: m.name,
                    width: m.width,
                    height: m.height,
                    is_primary: m.is_primary,
                })
                .collect();
            let _ = tx.send(AsyncEvent::Monitors(list));
            if let Some(cb) = repaint {
                cb();
            }
        });
    }

    pub fn refresh_autostart_async(&self, repaint: Option<RepaintHook>) {
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let _ = tx.send(AsyncEvent::Autostart { info, notice: None });
            if let Some(cb) = repaint {
                cb();
            }
        });
    }

    pub fn start_autostart_install(&mut self, explicit_config: Option<PathBuf>, repaint: RepaintHook) {
        self.autostart_busy = true;
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let res = install_autostart(explicit_config.as_ref());
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let notice = match res {
                Ok(()) => Some(("开机后台自启已安装并启动！".to_string(), false)),
                Err(err) => Some((format!("开启自启失败：{err}"), true)),
            };
            let _ = tx.send(AsyncEvent::Autostart { info, notice });
            repaint();
        });
    }

    pub fn start_autostart_uninstall(&mut self, repaint: RepaintHook) {
        self.autostart_busy = true;
        let tx = self.ev_tx.clone();
        std::thread::spawn(move || {
            let res = uninstall_autostart();
            let info = query_autostart_status().unwrap_or_else(|err| AutostartStatusInfo {
                supported: true,
                installed: false,
                running: false,
                state: "查询失败".to_string(),
                detail: err.to_string(),
            });
            let notice = match res {
                Ok(()) => Some(("已停止并卸载开机后台自启。".to_string(), false)),
                Err(err) => Some((format!("卸载自启失败：{err}"), true)),
            };
            let _ = tx.send(AsyncEvent::Autostart { info, notice });
            repaint();
        });
    }

    pub fn drain(&mut self) -> DrainReport {
        let mut report = DrainReport::default();
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                AsyncEvent::Probe { gen_id, outcome } if gen_id == self.probe_gen => {
                    self.probe = outcome;
                }
                AsyncEvent::Probe { .. } => {}
                AsyncEvent::RelayProbe { gen_id, state } if gen_id == self.relay_probe_gen => {
                    self.relay_probe = state;
                }
                AsyncEvent::RelayProbe { .. } => {}
                AsyncEvent::RemoteFiles(state) => self.remote_files = state,
                AsyncEvent::TransferProgress {
                    transferred_bytes,
                    total_bytes,
                    status,
                } => {
                    self.transfer_progress = Some((transferred_bytes, total_bytes));
                    self.transfer_status = status;
                }
                AsyncEvent::TransferDone { record, notice } => {
                    self.transfer_busy = false;
                    self.transfer_progress = None;
                    self.transfer_status.clear();
                    if self.transfer_history.len() >= MAX_TRANSFER_HISTORY {
                        self.transfer_history.pop_back();
                    }
                    self.transfer_history.push_front(record);
                    report.transfer_finished = true;
                    report.notices.push(notice);
                }
                AsyncEvent::Autostart { info, notice } => {
                    self.autostart = info;
                    self.autostart_busy = false;
                    if let Some(n) = notice {
                        report.notices.push(n);
                    }
                }
                AsyncEvent::Monitors(list) => {
                    self.monitors = list;
                }
            }
        }
        report
    }
}
