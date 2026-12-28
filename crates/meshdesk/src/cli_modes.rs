//! 独立无界面 CLI 模式（独立 QUIC 文件传输与网络连通性诊断），零 GUI 依赖。

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use meshdesk_transport::{
    TransportConfig, bind_endpoint, path::ActivePathKind, resolve_target_addr,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::info;

use crate::console_state::format_bytes;
use crate::remote_client::{
    IrohRemoteClient, PeerTarget, PullDestination, RemoteClient, TransferProgress,
};
use crate::runtime_config::{
    DiagnosticJob, DiagnosticMode, FileTransferAction, FileTransferJob,
};

/// 独立 QUIC 文件传输模式（`--send-file` / `--pull-file` / `--list-remote-files`）。
pub async fn run_file_transfer_mode(job: FileTransferJob) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(job.key_path.clone()),
        relay_url: job.relay_url.clone(),
        relay_ca_cert: job.relay_ca_cert.clone(),
        enable_n0_discovery: job.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let addr = resolve_target_addr(
        job.ticket.as_deref(),
        job.peer_id.as_deref(),
        job.relay_url.as_ref(),
    )?;
    let target = PeerTarget {
        addr,
        access_token: job.access_token.clone(),
        timeout: None,
    };
    let client = IrohRemoteClient::new(endpoint.clone());

    let outcome: Result<()> = async {
        match job.action {
            FileTransferAction::List => {
                let listing = client.list_files(&target).await?;
                println!("Connected file channel | path={}", listing.path);
                println!("Remote shared directory: {}", listing.dir);
                if listing.files.is_empty() {
                    println!("  (empty)");
                } else {
                    for f in listing.files {
                        println!("  {:>12}  {}", format_bytes(f.size), f.name);
                    }
                }
            }
            FileTransferAction::Push {
                local_path,
                remote_name,
            } => {
                let label = remote_name
                    .clone()
                    .or_else(|| {
                        local_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(String::from)
                    })
                    .unwrap_or_else(|| local_path.display().to_string());
                let progress_cb = Arc::new(move |p: TransferProgress| {
                    let pct = if p.total_bytes > 0 {
                        (p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0
                    } else {
                        100.0
                    };
                    let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                        / p.elapsed.as_secs_f64().max(0.001);
                    eprint!(
                        "\rUploading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                        label,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        pct,
                        mbps
                    );
                    let _ = std::io::stderr().flush();
                });

                if local_path.is_dir() {
                    let batch = client
                        .push_path(
                            &target,
                            &local_path,
                            remote_name.as_deref(),
                            Some(progress_cb),
                        )
                        .await?;
                    let elapsed = batch.elapsed.as_secs_f64().max(0.001);
                    let mbps = (batch.total_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    eprintln!();
                    println!(
                        "Directory upload complete: {} file(s), {} in {:.2}s ({:.2} MiB/s)",
                        batch.files_transferred,
                        format_bytes(batch.total_bytes),
                        elapsed,
                        mbps
                    );
                } else {
                    let receipt = client
                        .push_file(
                            &target,
                            &local_path,
                            remote_name.as_deref(),
                            Some(progress_cb),
                        )
                        .await?;
                    let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                    let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                    eprintln!();
                    println!("Connected file channel | path={}", receipt.path);
                    let resume_note = if receipt.resumed_bytes > 0 {
                        format!(", resumed={}", format_bytes(receipt.resumed_bytes))
                    } else {
                        String::new()
                    };
                    println!(
                        "Upload complete: {} ({}{}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                        receipt.filename,
                        format_bytes(receipt.bytes),
                        resume_note,
                        elapsed,
                        mbps,
                        receipt.crc32
                    );
                }
            }
            FileTransferAction::Pull { remote_name, out } => {
                let dest = match out {
                    Some(path) => PullDestination::ExactPath(path),
                    None => PullDestination::IntoDir(PathBuf::from(".")),
                };
                let label = remote_name.clone();
                let progress_cb = Arc::new(move |p: TransferProgress| {
                    let pct = if p.total_bytes > 0 {
                        (p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0
                    } else {
                        100.0
                    };
                    let mbps = (p.transferred_bytes as f64 / (1024.0 * 1024.0))
                        / p.elapsed.as_secs_f64().max(0.001);
                    eprint!(
                        "\rDownloading {} : {}/{} ({:.1}%) @ {:.2} MiB/s",
                        label,
                        format_bytes(p.transferred_bytes),
                        format_bytes(p.total_bytes),
                        pct,
                        mbps
                    );
                    let _ = std::io::stderr().flush();
                });

                let receipt = client
                    .pull_file(&target, &remote_name, dest, Some(progress_cb))
                    .await?;
                let elapsed = receipt.elapsed.as_secs_f64().max(0.001);
                let mbps = (receipt.bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                let saved_display = receipt
                    .saved_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or(receipt.filename);
                eprintln!();
                println!("Connected file channel | path={}", receipt.path);
                println!(
                    "Download complete: {} ({}) in {:.2}s ({:.2} MiB/s, crc32={:08x})",
                    saved_display,
                    format_bytes(receipt.bytes),
                    elapsed,
                    mbps,
                    receipt.crc32
                );
            }
        }
        Ok(())
    }
    .await;

    endpoint.close().await;
    outcome
}

/// 网络连通性与打洞诊断模式（`--ping-only` / `--interactive`）。
pub async fn run_diagnostic_mode(job: DiagnosticJob) -> Result<()> {
    let transport_cfg = TransportConfig {
        key_path: Some(job.key_path.clone()),
        relay_url: job.relay_url.clone(),
        relay_ca_cert: job.relay_ca_cert.clone(),
        enable_n0_discovery: job.enable_n0_discovery,
        alpns: vec![],
    };

    let endpoint = bind_endpoint(&transport_cfg).await?;
    endpoint.online().await;

    let my_id = endpoint.id();
    info!(%my_id, "meshdesk online (diagnostic mode)");

    let addr = resolve_target_addr(
        job.ticket.as_deref(),
        job.peer_id.as_deref(),
        job.relay_url.as_ref(),
    )?;
    let target = PeerTarget {
        addr,
        access_token: job.access_token.clone(),
        timeout: None,
    };
    let client = IrohRemoteClient::new(endpoint.clone());

    let connect_start = Instant::now();
    let mut session = client.open_probe(&target).await?;
    let initial_path = session.initial_path();
    println!(
        "Connected in {:.1}ms | local={}/{} | local_id={my_id} | path={initial_path}",
        connect_start.elapsed().as_secs_f64() * 1000.0,
        std::env::consts::OS,
        std::env::consts::ARCH,
    );

    let mut last_kind = initial_path.kind;

    let outcome: Result<()> = async {
        match job.mode {
            DiagnosticMode::Interactive => {
                println!("Interactive echo mode. Type a line and press Enter (Ctrl+D to quit):");
                let stdin = BufReader::new(tokio::io::stdin());
                let mut lines = stdin.lines();

                while let Some(line) = lines.next_line().await? {
                    let sample = session.ping(&line).await?;
                    let rtt_ms = sample.rtt.as_secs_f64() * 1000.0;
                    if sample.path.kind != last_kind {
                        println!(
                            ">>> PATH SWITCHED: {last_kind} -> {} ({})",
                            sample.path.kind, sample.path
                        );
                        last_kind = sample.path.kind;
                    }
                    println!(
                        "[#{}] echo={:?} | app_rtt={rtt_ms:.2}ms | client_path={} | {}",
                        sample.seq, sample.payload, sample.path, sample.host_note
                    );
                }
            }
            DiagnosticMode::Ping { count, interval_ms } => {
                let interval = Duration::from_millis(interval_ms);
                let mut seq = 1u64;

                loop {
                    let sample = session.ping(&format!("ping-{seq}")).await?;
                    let rtt_ms = sample.rtt.as_secs_f64() * 1000.0;
                    if sample.path.kind != last_kind {
                        if sample.path.kind == ActivePathKind::Direct {
                            println!(
                                ">>> HOLE PUNCH UPGRADE: {last_kind} -> DIRECT ({})",
                                sample.path
                            );
                        } else {
                            println!(
                                ">>> PATH SWITCHED: {last_kind} -> {} ({})",
                                sample.path.kind, sample.path
                            );
                        }
                        last_kind = sample.path.kind;
                    }
                    println!(
                        "[#{}] app_rtt={rtt_ms:.2}ms | client_path={} | {}",
                        sample.seq, sample.path, sample.host_note
                    );

                    if count > 0 && seq >= count {
                        break;
                    }
                    seq += 1;
                    tokio::time::sleep(interval).await;
                }
            }
        }
        Ok(())
    }
    .await;

    session.close().await;
    endpoint.close().await;
    outcome
}

/// 客户端中继连通性自检模式（`--check-relay`）：
/// 直接执行真实 iroh WebSocket `/relay` 握手校验，不依赖任何公网 `/ping` 或 `/generate_204` 探活路径。
pub async fn run_check_relay_from_config(
    cli_relay: Option<iroh::RelayUrl>,
    cli_ca: Option<PathBuf>,
    file_cfg: &meshdesk_transport::config::AppConfig,
) -> Result<()> {
    let relay_url = match cli_relay {
        Some(url) => Some(url),
        None => match file_cfg
            .relay_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(raw.parse::<iroh::RelayUrl>()?),
            None => None,
        },
    };
    let relay_ca_cert = cli_ca
        .as_deref()
        .or(file_cfg.relay_ca_cert.as_deref())
        .filter(|p| !p.as_os_str().is_empty())
        .map(meshdesk_transport::config::resolve_data_path);
    run_check_relay_mode(relay_url, relay_ca_cert).await
}

pub async fn run_check_relay_mode(
    relay_url: Option<iroh::RelayUrl>,
    relay_ca_cert: Option<PathBuf>,
) -> Result<()> {
    let Some(url) = relay_url else {
        anyhow::bail!(
            "请通过 --relay-url <URL> 或在 meshdesk.toml 的 relay_url 中指定要检测的自建中继地址"
        );
    };
    if let Some(ca) = &relay_ca_cert {
        println!("Checking relay connectivity via WebSocket /relay: {url} (CA: {}) ...", ca.display());
    } else {
        println!("Checking relay connectivity via WebSocket /relay: {url} ...");
    }
    let res = meshdesk_transport::relay_probe::probe_relay_connectivity_with_ca(
        &url,
        relay_ca_cert.as_deref(),
        Duration::from_secs(10),
    )
    .await;
    if res.reachable {
        println!(
            "Relay OK | relay={} | latency={}ms | {}",
            res.relay_url, res.latency_ms, res.detail
        );
        Ok(())
    } else {
        anyhow::bail!(
            "Relay UNREACHABLE | relay={} | elapsed={}ms | {}",
            res.relay_url,
            res.latency_ms,
            res.detail
        );
    }
}
