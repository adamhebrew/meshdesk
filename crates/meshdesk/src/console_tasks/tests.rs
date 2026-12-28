use super::*;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use iroh::{EndpointAddr, SecretKey};
use meshdesk_transport::path::{ActivePathKind, PathSnapshot};
use tokio::sync::Notify;

use crate::remote_client::{
    BoxFuture, ProbeSample, ProbeSession, ProgressCallback, PullDestination, RemoteDirListing,
    RemoteFileItem, TransferProgress, TransferReceipt,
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

#[tokio::test]
async fn relay_probe_rejects_empty_and_invalid_urls_synchronously() {
    let fake = Arc::new(FakeRemoteClient::new());
    let mut coord = ConsoleTaskCoordinator::new(
        Handle::current(),
        Arc::clone(&fake) as Arc<dyn RemoteClient>,
    );
    let (repaint, _) = counting_repaint();

    coord.start_relay_probe("   ".to_string(), None, Arc::clone(&repaint));
    assert!(matches!(coord.relay_probe(), RelayProbeState::Err { .. }));

    coord.start_relay_probe("not a valid url".to_string(), None, repaint);
    match coord.relay_probe() {
        RelayProbeState::Err { detail, .. } => {
            assert!(detail.contains("中继地址格式无效"));
        }
        other => panic!("expected invalid url error, got {other:?}"),
    }
}
