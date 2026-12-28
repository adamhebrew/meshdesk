use super::file_transfer::resolve_pull_destination;
use super::iroh_client::{now_us, with_optional_timeout};
use super::*;
use std::collections::HashSet;
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use iroh::{Endpoint, RelayMode, endpoint::presets, protocol::Router};
use meshdesk_proto::{ALPN, ALPN_FILE, FILE_CHUNK_SIZE};

use crate::host_service::{HostRuntimeConfig, spawn_host_router};

struct LoopbackHarness {
    host_addr: EndpointAddr,
    router: Router,
    client_ep: Endpoint,
    client: IrohRemoteClient,
    temp_root: PathBuf,
    host_dir: PathBuf,
}

impl LoopbackHarness {
    async fn start(access_token: Option<&str>) -> Result<Self> {
        let unique = format!("meshdesk-test-{}-{}", std::process::id(), now_us());
        let temp_root = std::env::temp_dir().join(unique);
        let host_dir = temp_root.join("host-shared");
        tokio::fs::create_dir_all(&host_dir).await?;

        let host_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![ALPN.to_vec(), ALPN_FILE.to_vec()])
            .bind()
            .await?;
        let host_addr = host_ep.addr();

        let host_cfg = HostRuntimeConfig {
            allow_peers: Arc::new(HashSet::new()),
            access_token: access_token.map(|s| Arc::new(s.to_string())),
            transfer_dir: Arc::new(host_dir.clone()),
            enable_file_transfer: true,
            max_upload_file_mb: 64,
            max_transfer_dir_mb: 128,
            allow_input: false,
            enable_clipboard: false,
            enable_audio: false,
            default_monitor: 0,
            default_bitrate_kbps: 2000,
        };

        let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

        let client_ep = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await?;
        let client = IrohRemoteClient::new(client_ep.clone());

        Ok(Self {
            host_addr,
            router,
            client_ep,
            client,
            temp_root,
            host_dir,
        })
    }

    async fn shutdown(self) {
        self.client_ep.close().await;
        let _ = self.router.shutdown().await;
        let _ = tokio::fs::remove_dir_all(&self.temp_root).await;
    }
}

#[test]
fn sanitize_remote_filename_blocks_path_traversal() {
    let dir = PathBuf::from("/tmp/meshdesk-safe");
    let resolved =
        resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "../../etc/passwd")
            .expect("should strip traversal prefix");
    assert_eq!(resolved, dir.join("passwd"));

    let win_resolved = resolve_pull_destination(
        &PullDestination::IntoDir(dir.clone()),
        r"..\..\Windows\System32\calc.exe",
    )
    .expect("should strip windows traversal prefix");
    assert_eq!(win_resolved, dir.join("calc.exe"));

    assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "..").is_err());
    assert!(resolve_pull_destination(&PullDestination::IntoDir(dir.clone()), "   ").is_err());

    let exact = PathBuf::from("/custom/out/file.bin");
    assert_eq!(
        resolve_pull_destination(&PullDestination::ExactPath(exact.clone()), "../../ignored")
            .unwrap(),
        exact
    );
}

#[tokio::test]
async fn timeout_enforced_when_operation_exceeds_limit() {
    let err = with_optional_timeout(Some(Duration::from_millis(20)), "测试超时", async {
        tokio::time::sleep(Duration::from_millis(120)).await;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .expect_err("should time out");
    assert!(err.to_string().contains("测试超时"));
}

#[tokio::test]
async fn loopback_push_list_pull_roundtrip_with_crc32_and_progress() -> Result<()> {
    let h = LoopbackHarness::start(Some("secret-pass-42")).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: Some("secret-pass-42".to_string()),
        timeout: Some(Duration::from_secs(10)),
    };

    let payload: Vec<u8> = (0..(FILE_CHUNK_SIZE * 3 + 123))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let src_file = h.temp_root.join("sample.bin");
    tokio::fs::write(&src_file, &payload).await?;

    let push_ticks = Arc::new(AtomicUsize::new(0));
    let push_ticks_cb = Arc::clone(&push_ticks);
    let push_receipt = h
        .client
        .push_file(
            &target,
            &src_file,
            Some("uploaded.bin"),
            Some(Arc::new(move |_| {
                push_ticks_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .await?;

    assert_eq!(push_receipt.filename, "uploaded.bin");
    assert_eq!(push_receipt.bytes, payload.len() as u64);
    assert!(push_ticks.load(Ordering::Relaxed) >= 2);
    assert!(h.host_dir.join("uploaded.bin").exists());
    assert!(!h.host_dir.join("uploaded.bin.meshdesk.part").exists());

    let listing = h.client.list_files(&target).await?;
    assert_eq!(listing.files.len(), 1);
    assert_eq!(listing.files[0].name, "uploaded.bin");
    assert_eq!(listing.files[0].size, payload.len() as u64);

    let dl_dir = h.temp_root.join("downloads");
    let pull_ticks = Arc::new(AtomicUsize::new(0));
    let pull_ticks_cb = Arc::clone(&pull_ticks);
    let pull_receipt = h
        .client
        .pull_file(
            &target,
            "uploaded.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            Some(Arc::new(move |_| {
                pull_ticks_cb.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .await?;

    assert_eq!(pull_receipt.bytes, payload.len() as u64);
    assert_eq!(pull_receipt.crc32, push_receipt.crc32);
    assert!(pull_ticks.load(Ordering::Relaxed) >= 2);
    let saved = pull_receipt.saved_path.expect("saved_path should be set");
    assert_eq!(saved, dl_dir.join("uploaded.bin"));
    assert!(!dl_dir.join("uploaded.bin.meshdesk.part").exists());
    assert_eq!(tokio::fs::read(&saved).await?, payload);

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_rejects_wrong_access_token() -> Result<()> {
    let h = LoopbackHarness::start(Some("right-token")).await?;
    let bad_target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: Some("wrong-token".to_string()),
        timeout: Some(Duration::from_secs(5)),
    };

    let err = h
        .client
        .list_files(&bad_target)
        .await
        .expect_err("wrong token must fail");
    assert!(err.to_string().contains("invalid or missing access token"));

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_probe_session_and_ping_once() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(5)),
    };

    let mut session = h.client.open_probe(&target).await?;
    let s1 = session.ping("hello-1").await?;
    let s2 = session.ping("hello-2").await?;
    assert_eq!(s1.seq, 1);
    assert_eq!(s1.payload, "hello-1");
    assert!(!s1.host_note.is_empty());
    assert_eq!(s2.seq, 2);
    assert_eq!(s2.payload, "hello-2");
    session.close().await;

    let single = h.client.ping_once(&target, "oneshot").await?;
    assert_eq!(single.seq, 1);
    assert_eq!(single.payload, "oneshot");

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_allowlist_denial_surfaces_structured_reason() -> Result<()> {
    let unique = format!("meshdesk-allowlist-{}-{}", std::process::id(), now_us());
    let temp_root = std::env::temp_dir().join(unique);
    let host_dir = temp_root.join("host-shared");
    tokio::fs::create_dir_all(&host_dir).await?;

    let host_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    let host_addr = host_ep.addr();
    let only_allowed = iroh::SecretKey::from_bytes(&[9u8; 32]).public();
    let host_cfg = HostRuntimeConfig {
        allow_peers: Arc::new(HashSet::from([only_allowed])),
        access_token: None,
        transfer_dir: Arc::new(host_dir),
        enable_file_transfer: false,
        max_upload_file_mb: 64,
        max_transfer_dir_mb: 128,
        allow_input: false,
        enable_clipboard: false,
        enable_audio: false,
        default_monitor: 0,
        default_bitrate_kbps: 2000,
    };
    let router = spawn_host_router(host_ep, Arc::new(RwLock::new(host_cfg)));

    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await?;
    let client = IrohRemoteClient::new(client_ep.clone());
    let target = PeerTarget {
        addr: host_addr,
        access_token: None,
        timeout: Some(Duration::from_secs(5)),
    };

    let err = client
        .ping_once(&target, "allowlist-check")
        .await
        .expect_err("unlisted peer must be rejected");
    let msg = format!("{err:#}");
    // 入口前置白名单拦截会在 accept() 阶段直接断开 QUIC 连接，或返回显式 AuthFailed 拒绝原因
    assert!(
        msg.contains("peer not in allowlist")
            || msg.contains("read frame length")
            || msg.contains("read v2 control header")
            || msg.contains("打开控制流失败")
            || msg.contains("closed")
            || msg.contains("reset")
            || msg.contains("PermissionDenied"),
        "unexpected error: {msg}"
    );

    client_ep.close().await;
    let _ = router.shutdown().await;
    let _ = tokio::fs::remove_dir_all(&temp_root).await;
    Ok(())
}

#[test]
fn pacing_delay_scales_with_video_rtt() {
    assert_eq!(compute_pacing_delay(0), Duration::ZERO);
    assert_eq!(compute_pacing_delay(35), Duration::ZERO);
    assert_eq!(compute_pacing_delay(65), Duration::from_millis(2));
    assert_eq!(compute_pacing_delay(140), Duration::from_millis(8));
    assert_eq!(compute_pacing_delay(280), Duration::from_millis(20));
}

#[tokio::test]
async fn loopback_resumable_push_and_pull_from_existing_part_file() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(10)),
    };

    let payload: Vec<u8> = (0..(FILE_CHUNK_SIZE * 3 + 517))
        .map(|i| ((i * 19 + 3) % 251) as u8)
        .collect();
    let src_file = h.temp_root.join("big.bin");
    tokio::fs::write(&src_file, &payload).await?;

    let push_offset = FILE_CHUNK_SIZE + 77;
    tokio::fs::write(
        h.host_dir.join("resumed.bin.meshdesk.part"),
        &payload[..push_offset],
    )
    .await?;

    let push_receipt = h
        .client
        .push_file(&target, &src_file, Some("resumed.bin"), None)
        .await?;
    assert_eq!(push_receipt.bytes, payload.len() as u64);
    assert_eq!(push_receipt.resumed_bytes, push_offset as u64);
    assert!(!h.host_dir.join("resumed.bin.meshdesk.part").exists());
    assert_eq!(
        tokio::fs::read(h.host_dir.join("resumed.bin")).await?,
        payload
    );

    let dl_dir = h.temp_root.join("downloads");
    tokio::fs::create_dir_all(&dl_dir).await?;
    let pull_offset = FILE_CHUNK_SIZE * 2 + 11;
    tokio::fs::write(
        dl_dir.join("resumed.bin.meshdesk.part"),
        &payload[..pull_offset],
    )
    .await?;

    let pull_receipt = h
        .client
        .pull_file(
            &target,
            "resumed.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            None,
        )
        .await?;
    assert_eq!(pull_receipt.bytes, payload.len() as u64);
    assert_eq!(pull_receipt.resumed_bytes, pull_offset as u64);
    assert!(!dl_dir.join("resumed.bin.meshdesk.part").exists());
    assert_eq!(tokio::fs::read(dl_dir.join("resumed.bin")).await?, payload);

    h.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn loopback_recursive_directory_push_list_and_pull() -> Result<()> {
    let h = LoopbackHarness::start(None).await?;
    let target = PeerTarget {
        addr: h.host_addr.clone(),
        access_token: None,
        timeout: Some(Duration::from_secs(10)),
    };

    let proj_dir = h.temp_root.join("project");
    tokio::fs::create_dir_all(proj_dir.join("sub")).await?;
    let a_bytes = b"hello meshdesk directory transfer".to_vec();
    let b_bytes: Vec<u8> = (0..(FILE_CHUNK_SIZE + 99))
        .map(|i| ((i * 13 + 5) % 251) as u8)
        .collect();
    tokio::fs::write(proj_dir.join("a.txt"), &a_bytes).await?;
    tokio::fs::write(proj_dir.join("sub").join("b.bin"), &b_bytes).await?;

    let batch = h.client.push_path(&target, &proj_dir, None, None).await?;
    assert_eq!(batch.files_transferred, 2);
    assert_eq!(batch.total_bytes, (a_bytes.len() + b_bytes.len()) as u64);

    let listing = h.client.list_files(&target).await?;
    let names: Vec<&str> = listing.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["project/a.txt", "project/sub/b.bin"]);

    let dl_dir = h.temp_root.join("dl-nested");
    let pulled = h
        .client
        .pull_file(
            &target,
            "project/sub/b.bin",
            PullDestination::IntoDir(dl_dir.clone()),
            None,
        )
        .await?;
    let saved = pulled.saved_path.expect("saved_path");
    assert_eq!(saved, dl_dir.join("project").join("sub").join("b.bin"));
    assert_eq!(tokio::fs::read(&saved).await?, b_bytes);

    h.shutdown().await;
    Ok(())
}
