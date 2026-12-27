use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::{Result, bail};
use meshdesk_media::capture::ScreenCapturer;
use tokio::runtime::Handle;

use crate::autostart::{
    AutostartStatusInfo, install_autostart, query_autostart_status, uninstall_autostart,
};
use crate::console_state::{FileRow, format_bytes};
use crate::remote_client::{PeerTarget, PullDestination, RemoteClient, TransferProgress};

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

enum AsyncEvent {
    Probe(ProbeOutcome),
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
    rt_handle: Handle,
    remote_client: Arc<dyn RemoteClient>,
    ev_tx: mpsc::Sender<AsyncEvent>,
    ev_rx: mpsc::Receiver<AsyncEvent>,

    probe: ProbeOutcome,
    remote_files: RemoteFilesState,
    transfer_busy: bool,
    transfer_status: String,
    transfer_progress: Option<(u64, u64)>,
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
            let _ = tx.send(AsyncEvent::Probe(outcome));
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

    pub fn start_pull_file(
        &mut self,
        target: PeerTarget,
        remote_name: String,
        dest_dir: PathBuf,
        repaint: RepaintHook,
    ) -> Result<()> {
        if self.transfer_busy {
            bail!("当前已有文件传输任务正在进行，请稍候");
        }

        let _ = std::fs::create_dir_all(&dest_dir);

        self.transfer_busy = true;
        self.transfer_progress = Some((0, 0));
        self.transfer_status = format!("正在下载：{remote_name} ...");

        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let prog_tx = tx.clone();
            let prog_repaint = Arc::clone(&repaint);
            let prog_name = remote_name.clone();
            let on_progress = Arc::new(move |p: TransferProgress| {
                let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                    / p.elapsed.as_secs_f64().max(0.001);
                let _ = prog_tx.send(AsyncEvent::TransferProgress {
                    transferred_bytes: p.transferred_bytes,
                    total_bytes: p.total_bytes,
                    status: format!(
                        "正在下载：{}（{} / {} · {:.2} MiB/s）",
                        prog_name,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        mbps
                    ),
                });
                prog_repaint();
            });

            let res = client
                .pull_file(
                    &target,
                    &remote_name,
                    PullDestination::IntoDir(dest_dir),
                    Some(on_progress),
                )
                .await;

            let ev = match res {
                Ok(receipt) => {
                    let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                    let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    let saved = receipt
                        .saved_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| receipt.filename.clone());
                    let resume_tag = if receipt.resumed_bytes > 0 {
                        " · 断点续传"
                    } else {
                        ""
                    };
                    AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: false,
                            filename: remote_name.clone(),
                            bytes: receipt.bytes,
                            elapsed_secs: elapsed,
                            ok: true,
                            detail: format!(
                                "{mbps:.2} MiB/s · CRC32 {:08x}{resume_tag}",
                                receipt.crc32
                            ),
                        },
                        notice: (
                            format!("下载完成：{}（已保存至 {}{}）", remote_name, saved, resume_tag),
                            false,
                        ),
                    }
                }
                Err(err) => AsyncEvent::TransferDone {
                    record: TransferRecord {
                        is_upload: false,
                        filename: remote_name.clone(),
                        bytes: 0,
                        elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                        ok: false,
                        detail: err.to_string(),
                    },
                    notice: (format!("下载 {remote_name} 失败：{err}"), true),
                },
            };
            let _ = tx.send(ev);
            repaint();
        });
        Ok(())
    }

    pub fn start_push_file(
        &mut self,
        target: PeerTarget,
        local_path: PathBuf,
        repaint: RepaintHook,
    ) -> Result<()> {
        if self.transfer_busy {
            bail!("当前已有文件传输任务正在进行，请稍候");
        }

        let filename = match local_path.file_name().and_then(|n| n.to_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => bail!("无效的本地文件路径"),
        };

        self.transfer_busy = true;
        self.transfer_progress = Some((0, 0));
        self.transfer_status = format!("正在上传：{filename} ...");

        let client = Arc::clone(&self.remote_client);
        let tx = self.ev_tx.clone();

        self.rt_handle.spawn(async move {
            let start = Instant::now();
            let prog_tx = tx.clone();
            let prog_repaint = Arc::clone(&repaint);
            let prog_name = filename.clone();
            let on_progress = Arc::new(move |p: TransferProgress| {
                let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                    / p.elapsed.as_secs_f64().max(0.001);
                let _ = prog_tx.send(AsyncEvent::TransferProgress {
                    transferred_bytes: p.transferred_bytes,
                    total_bytes: p.total_bytes,
                    status: format!(
                        "正在上传：{}（{} / {} · {:.2} MiB/s）",
                        prog_name,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        mbps
                    ),
                });
                prog_repaint();
            });

            let is_dir = local_path.is_dir();
            let ev = if is_dir {
                match client
                    .push_path(&target, &local_path, None, Some(on_progress))
                    .await
                {
                    Ok(batch) => {
                        let elapsed = batch.elapsed.as_secs_f64().max(0.001);
                        let mbps = (batch.total_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                        AsyncEvent::TransferDone {
                            record: TransferRecord {
                                is_upload: true,
                                filename: format!("{filename}/ ({}个文件)", batch.files_transferred),
                                bytes: batch.total_bytes,
                                elapsed_secs: elapsed,
                                ok: true,
                                detail: format!("{mbps:.2} MiB/s · 目录递归上传"),
                            },
                            notice: (
                                format!(
                                    "目录上传完成：{}（{} 个文件，{}）",
                                    filename,
                                    batch.files_transferred,
                                    format_bytes(batch.total_bytes)
                                ),
                                false,
                            ),
                        }
                    }
                    Err(err) => AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: true,
                            filename: filename.clone(),
                            bytes: 0,
                            elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                            ok: false,
                            detail: err.to_string(),
                        },
                        notice: (format!("上传目录 {filename} 失败：{err}"), true),
                    },
                }
            } else {
                match client
                    .push_file(&target, &local_path, None, Some(on_progress))
                    .await
                {
                    Ok(receipt) => {
                        let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                        let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                        let resume_tag = if receipt.resumed_bytes > 0 {
                            " · 断点续传"
                        } else {
                            ""
                        };
                        AsyncEvent::TransferDone {
                            record: TransferRecord {
                                is_upload: true,
                                filename: filename.clone(),
                                bytes: receipt.bytes,
                                elapsed_secs: elapsed,
                                ok: true,
                                detail: format!(
                                    "{mbps:.2} MiB/s · CRC32 {:08x}{resume_tag}",
                                    receipt.crc32
                                ),
                            },
                            notice: (
                                format!(
                                    "上传完成：{}（{}{}）",
                                    filename,
                                    format_bytes(receipt.bytes),
                                    resume_tag
                                ),
                                false,
                            ),
                        }
                    }
                    Err(err) => AsyncEvent::TransferDone {
                        record: TransferRecord {
                            is_upload: true,
                            filename: filename.clone(),
                            bytes: 0,
                            elapsed_secs: start.elapsed().as_secs_f64().max(0.001),
                            ok: false,
                            detail: err.to_string(),
                        },
                        notice: (format!("上传 {filename} 失败：{err}"), true),
                    },
                }
            };
            let _ = tx.send(ev);
            repaint();
        });
        Ok(())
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
                AsyncEvent::Probe(outcome) => self.probe = outcome,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use iroh::{EndpointAddr, SecretKey};
    use meshdesk_transport::path::{ActivePathKind, PathSnapshot};
    use tokio::sync::Notify;

    use crate::remote_client::{
        BoxFuture, ProbeSample, ProbeSession, ProgressCallback, RemoteDirListing, RemoteFileItem,
        TransferReceipt,
    };

    struct FakeRemoteClient {
        fail_next: AtomicBool,
        gate: Option<Arc<Notify>>,
        files: Mutex<Vec<RemoteFileItem>>,
    }

    impl FakeRemoteClient {
        fn new() -> Self {
            Self {
                fail_next: AtomicBool::new(false),
                gate: None,
                files: Mutex::new(vec![RemoteFileItem {
                    name: "report.pdf".to_string(),
                    size: 4096,
                }]),
            }
        }

        fn with_gate(gate: Arc<Notify>) -> Self {
            Self {
                fail_next: AtomicBool::new(false),
                gate: Some(gate),
                files: Mutex::new(Vec::new()),
            }
        }

        fn sample_path() -> PathSnapshot {
            PathSnapshot {
                kind: ActivePathKind::Direct,
                remote_addr: "192.168.1.20:41234".to_string(),
                rtt: Some(Duration::from_millis(8)),
                total_paths: 2,
            }
        }
    }

    impl RemoteClient for FakeRemoteClient {
        fn list_files<'a>(
            &'a self,
            _target: &'a PeerTarget,
        ) -> BoxFuture<'a, Result<RemoteDirListing>> {
            Box::pin(async move {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    bail!("permission denied");
                }
                let files = self.files.lock().unwrap().clone();
                Ok(RemoteDirListing {
                    dir: "/shared".to_string(),
                    files,
                    path: Self::sample_path(),
                })
            })
        }

        fn push_file<'a>(
            &'a self,
            _target: &'a PeerTarget,
            local_path: &'a Path,
            _remote_name: Option<&'a str>,
            on_progress: Option<ProgressCallback>,
        ) -> BoxFuture<'a, Result<TransferReceipt>> {
            let filename = local_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin")
                .to_string();
            Box::pin(async move {
                if let Some(cb) = &on_progress {
                    cb(TransferProgress {
                        transferred_bytes: 512,
                        total_bytes: 1024,
                        elapsed: Duration::from_millis(50),
                    });
                }
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                }
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    bail!("disk quota exceeded");
                }
                Ok(TransferReceipt {
                    filename,
                    saved_path: None,
                    bytes: 1024,
                    resumed_bytes: 0,
                    crc32: 0xDEAD_BEEF,
                    elapsed: Duration::from_millis(100),
                    path: Self::sample_path(),
                })
            })
        }

        fn pull_file<'a>(
            &'a self,
            _target: &'a PeerTarget,
            remote_name: &'a str,
            dest: PullDestination,
            on_progress: Option<ProgressCallback>,
        ) -> BoxFuture<'a, Result<TransferReceipt>> {
            let remote_name = remote_name.to_string();
            Box::pin(async move {
                if let Some(cb) = &on_progress {
                    cb(TransferProgress {
                        transferred_bytes: 2048,
                        total_bytes: 4096,
                        elapsed: Duration::from_millis(40),
                    });
                }
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                }
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    bail!("remote file missing");
                }
                let saved_path = match dest {
                    PullDestination::IntoDir(d) => Some(d.join(&remote_name)),
                    PullDestination::ExactPath(p) => Some(p),
                };
                Ok(TransferReceipt {
                    filename: remote_name,
                    saved_path,
                    bytes: 4096,
                    resumed_bytes: 0,
                    crc32: 0x1234_5678,
                    elapsed: Duration::from_millis(80),
                    path: Self::sample_path(),
                })
            })
        }

        fn open_probe<'a>(
            &'a self,
            _target: &'a PeerTarget,
        ) -> BoxFuture<'a, Result<Box<dyn ProbeSession>>> {
            Box::pin(async move { bail!("not used in ping_once override") })
        }

        fn ping_once<'a>(
            &'a self,
            _target: &'a PeerTarget,
            payload: &'a str,
        ) -> BoxFuture<'a, Result<ProbeSample>> {
            let payload = payload.to_string();
            Box::pin(async move {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    bail!("timeout");
                }
                Ok(ProbeSample {
                    seq: 1,
                    payload,
                    rtt: Duration::from_micros(12_340),
                    path: Self::sample_path(),
                    host_note: "host-ok".to_string(),
                })
            })
        }
    }

    fn dummy_target() -> PeerTarget {
        let id = SecretKey::from_bytes(&[7u8; 32]).public();
        PeerTarget {
            addr: EndpointAddr::new(id),
            access_token: None,
            timeout: Some(Duration::from_secs(5)),
        }
    }

    fn counting_repaint() -> (RepaintHook, Arc<AtomicUsize>) {
        let counter = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&counter);
        let hook: RepaintHook = Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        });
        (hook, counter)
    }

    async fn drain_until<F>(coord: &mut ConsoleTaskCoordinator, mut done: F) -> DrainReport
    where
        F: FnMut(&ConsoleTaskCoordinator, &DrainReport) -> bool,
    {
        let mut combined = DrainReport::default();
        for _ in 0..100 {
            let step = coord.drain();
            combined.transfer_finished |= step.transfer_finished;
            combined.notices.extend(step.notices);
            if done(coord, &combined) {
                return combined;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for ConsoleTaskCoordinator condition");
    }

    #[tokio::test]
    async fn ping_probe_and_list_files_handle_success_and_error() {
        let fake = Arc::new(FakeRemoteClient::new());
        let mut coord = ConsoleTaskCoordinator::new(
            Handle::current(),
            Arc::clone(&fake) as Arc<dyn RemoteClient>,
        );
        let (repaint, repaints) = counting_repaint();

        coord.start_ping_probe(dummy_target(), Arc::clone(&repaint));
        assert!(matches!(coord.probe(), ProbeOutcome::Loading(_)));
        drain_until(&mut coord, |c, _| {
            matches!(c.probe(), ProbeOutcome::PingOk { .. })
        })
        .await;
        match coord.probe() {
            ProbeOutcome::PingOk {
                path_kind,
                rtt_ms,
                host_note,
                ..
            } => {
                assert_eq!(path_kind, "DIRECT");
                assert!((*rtt_ms - 12.34).abs() < 0.05);
                assert_eq!(host_note, "host-ok");
            }
            other => panic!("unexpected probe outcome: {other:?}"),
        }
        assert!(repaints.load(Ordering::SeqCst) >= 1);

        // Error path for list_files
        fake.fail_next.store(true, Ordering::SeqCst);
        coord.start_list_files(dummy_target(), Arc::clone(&repaint));
        drain_until(&mut coord, |c, _| {
            matches!(c.remote_files(), RemoteFilesState::Err(_))
        })
        .await;

        // Success path for list_files
        coord.start_list_files(dummy_target(), repaint);
        drain_until(&mut coord, |c, _| {
            matches!(c.remote_files(), RemoteFilesState::Loaded { .. })
        })
        .await;
        match coord.remote_files() {
            RemoteFilesState::Loaded { dir, files } => {
                assert_eq!(dir, "/shared");
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].name, "report.pdf");
            }
            other => panic!("unexpected files state: {other:?}"),
        }
    }

    #[tokio::test]
    async fn transfer_enforces_busy_guard_and_streams_progress() {
        let gate = Arc::new(Notify::new());
        let fake = Arc::new(FakeRemoteClient::with_gate(Arc::clone(&gate)));
        let mut coord = ConsoleTaskCoordinator::new(
            Handle::current(),
            Arc::clone(&fake) as Arc<dyn RemoteClient>,
        );
        let (repaint, _) = counting_repaint();
        let tmp_dir = std::env::temp_dir().join(format!(
            "meshdesk-coord-test-{}",
            std::process::id()
        ));

        coord
            .start_pull_file(
                dummy_target(),
                "report.pdf".to_string(),
                tmp_dir.clone(),
                Arc::clone(&repaint),
            )
            .expect("first transfer starts");
        assert!(coord.transfer_busy());

        // Second concurrent transfer must be rejected while busy
        let err = coord
            .start_push_file(
                dummy_target(),
                PathBuf::from("/tmp/other.bin"),
                Arc::clone(&repaint),
            )
            .expect_err("concurrent transfer must fail");
        assert!(err.to_string().contains("正在进行"));

        // Progress event arrives before gate releases
        drain_until(&mut coord, |c, _| c.transfer_progress() == Some((2048, 4096))).await;
        assert!(coord.transfer_status().contains("正在下载：report.pdf"));

        // Release gate and confirm completion
        gate.notify_one();
        let report = drain_until(&mut coord, |c, r| !c.transfer_busy() && r.transfer_finished).await;
        assert!(report.transfer_finished);
        assert_eq!(report.notices.len(), 1);
        assert!(!report.notices[0].1); // not an error
        assert_eq!(coord.transfer_history().len(), 1);
        assert!(coord.transfer_history()[0].ok);
        assert!(coord.transfer_history()[0].detail.contains("12345678"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn transfer_history_is_capped_at_max_limit() {
        let fake = Arc::new(FakeRemoteClient::new());
        let mut coord = ConsoleTaskCoordinator::new(
            Handle::current(),
            Arc::clone(&fake) as Arc<dyn RemoteClient>,
        );
        let (repaint, _) = counting_repaint();

        for i in 0..(MAX_TRANSFER_HISTORY + 5) {
            coord
                .start_push_file(
                    dummy_target(),
                    PathBuf::from(format!("/tmp/file_{i}.bin")),
                    Arc::clone(&repaint),
                )
                .unwrap();
            drain_until(&mut coord, |c, r| !c.transfer_busy() && r.transfer_finished).await;
        }

        assert_eq!(coord.transfer_history().len(), MAX_TRANSFER_HISTORY);
        assert_eq!(
            coord.transfer_history()[0].filename,
            format!("file_{}.bin", MAX_TRANSFER_HISTORY + 4)
        );
    }
}
