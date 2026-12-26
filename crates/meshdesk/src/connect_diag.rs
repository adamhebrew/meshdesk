use serde::{Deserialize, Serialize};

/// 子进程在致命失败时输出到 `stderr` 的结构化诊断前缀，供桌面控制台捕获并展示具体原因。
pub const SESSION_ERROR_MARKER: &str = "MESHDESK_SESSION_ERROR:";

/// 远控会话建连阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectStage {
    EndpointInit,
    RelayOnline,
    QuicConnect,
    ControlStream,
    Authenticate,
}

impl ConnectStage {
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::EndpointInit => "节点初始化",
            Self::RelayOnline => "中继上线",
            Self::QuicConnect => "QUIC 握手",
            Self::ControlStream => "控制通道",
            Self::Authenticate => "会话鉴权",
        }
    }
}

/// 结构化连接失败分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectFailureKind {
    RelayUnreachable,
    PeerOfflineOrTimeout,
    NotInAllowlist,
    InvalidAccessToken,
    ConcurrencyLimit,
    HostCaptureFailed,
    InvalidTarget,
    StreamClosed,
    Unknown,
}

/// 结构化诊断错误（同时用于远控窗口标题栏、主控制台横幅与日志）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosedError {
    pub stage: ConnectStage,
    pub kind: ConnectFailureKind,
    pub summary: String,
    pub action_hint: String,
    pub raw_detail: String,
}

impl DiagnosedError {
    /// 供主控台错误横幅展示的完整文本。
    pub fn format_for_banner(&self) -> String {
        format!(
            "[{}] {} —— {}",
            self.stage.label_zh(),
            self.summary,
            self.action_hint
        )
    }

    /// 供远控窗口标题栏展示的紧凑文本。
    pub fn format_for_title(&self) -> String {
        format!("{}：{}", self.stage.label_zh(), self.summary)
    }

    /// 编码为单行 `stderr` 诊断标记，供父进程桌面控制台解析。
    pub fn to_stderr_line(&self) -> String {
        match serde_json::to_string(self) {
            Ok(json) => format!("{SESSION_ERROR_MARKER}{json}"),
            Err(_) => format!("{SESSION_ERROR_MARKER}{{\"summary\":\"{}\"}}", self.summary),
        }
    }
}

/// 将任意底层错误文本按建连阶段归类为可读中文诊断与可执行排查建议。
pub fn classify_error(stage: ConnectStage, raw: &str) -> DiagnosedError {
    let lower = raw.to_ascii_lowercase();
    let trimmed = raw.trim();

    let (kind, summary, action_hint) = if lower.contains("not in allowlist")
        || lower.contains("peer not allowed")
        || lower.contains("白名单")
    {
        (
            ConnectFailureKind::NotInAllowlist,
            "本机节点未在被控端白名单中",
            "请在被控端「设置中心 -> 本机被控」或中继 B/S 管理台添加本机 Endpoint ID",
        )
    } else if lower.contains("invalid or missing access token")
        || lower.contains("access token")
        || lower.contains("口令")
    {
        (
            ConnectFailureKind::InvalidAccessToken,
            "会话访问口令不匹配或未填写",
            "请核对两端「网络与安全」中的全局口令或主/被控独立口令是否一致",
        )
    } else if lower.contains("活跃远控会话")
        || lower.contains("concurrency")
        || lower.contains("最大并发")
    {
        (
            ConnectFailureKind::ConcurrencyLimit,
            "被控端已有其他活跃远控会话",
            "请先关闭已有远控窗口后再重新连接（被控端默认单路并发以保护 CPU）",
        )
    } else if lower.contains("no monitors")
        || lower.contains("capture")
        || lower.contains("画面采集初始化失败")
        || lower.contains("screen recording")
    {
        (
            ConnectFailureKind::HostCaptureFailed,
            "被控端屏幕采集初始化失败",
            "若被控端为 macOS，请在「系统设置 -> 隐私与安全性 -> 录屏与系统录音」勾选 MeshDesk 并重启",
        )
    } else if lower.contains("parse endpoint")
        || lower.contains("invalid target")
        || lower.contains("must specify either")
        || lower.contains("无效")
    {
        (
            ConnectFailureKind::InvalidTarget,
            "目标节点 ID 或连接凭证格式无效",
            "请重新从被控端复制完整 Endpoint ID 或连接凭证",
        )
    } else if stage == ConnectStage::RelayOnline
        || lower.contains("relay")
        || lower.contains("dns")
        || lower.contains("connection refused")
        || lower.contains("no route to host")
    {
        (
            ConnectFailureKind::RelayUnreachable,
            "自建中继不可达或响应超时",
            "请检查中继地址、云服务器防火墙端口（TLS 需 TCP 443 + UDP 7842；开发模式需 TCP 3340）及容器运行状态",
        )
    } else if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("超时")
        || lower.contains("no addresses")
        || lower.contains("unreachable")
    {
        (
            ConnectFailureKind::PeerOfflineOrTimeout,
            "远端节点离线或 NAT/中继握手超时",
            "请确认被控端 MeshDesk 已运行且两端使用同一中继地址；若跨公网打洞失败请确认中继放行 UDP 7842",
        )
    } else if lower.contains("closed")
        || lower.contains("reset")
        || lower.contains("eof")
        || lower.contains("alpn")
        || lower.contains("permissiondenied")
    {
        (
            ConnectFailureKind::StreamClosed,
            "远端拒绝连接或通道已关闭",
            "请检查被控端白名单、版本兼容性，以及被控端是否已开启被控服务",
        )
    } else {
        (
            ConnectFailureKind::Unknown,
            "连接异常中断",
            "请查看诊断详情或先点击「探测 NAT 与延迟」核验链路连通性",
        )
    };

    DiagnosedError {
        stage,
        kind,
        summary: summary.to_string(),
        action_hint: action_hint.to_string(),
        raw_detail: truncate_detail(trimmed, 240),
    }
}

/// 从远控子进程的 `stderr` 与退出码中提取结构化错误；若子进程正常退出（0）且无标记则返回 `None`。
pub fn parse_child_stderr_error(stderr: &str, exit_code: Option<i32>) -> Option<DiagnosedError> {
    for line in stderr.lines().rev() {
        let trimmed = line.trim();
        if let Some(json_part) = trimmed.strip_prefix(SESSION_ERROR_MARKER)
            && let Ok(parsed) = serde_json::from_str::<DiagnosedError>(json_part)
        {
            return Some(parsed);
        }
    }

    if exit_code == Some(0) {
        return None;
    }

    let last_non_empty = stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("远控窗口进程异常退出（无详细日志）");
    Some(classify_error(ConnectStage::QuicConnect, last_non_empty))
}

/// 记录单次远控建连各阶段耗时，便于日志和诊断定位瓶颈。
#[derive(Debug, Clone, Default)]
pub struct StageTimings {
    pub relay_online_ms: Option<u64>,
    pub quic_connect_ms: Option<u64>,
    pub auth_stream_info_ms: Option<u64>,
    pub first_frame_ms: Option<u64>,
}

impl StageTimings {
    pub fn format_summary(&self, path_label: &str) -> String {
        let fmt = |v: Option<u64>| {
            v.map(|ms| format!("{ms}ms"))
                .unwrap_or_else(|| "-".to_string())
        };
        format!(
            "路径={} | 中继上线={} · QUIC握手={} · 鉴权协商={} · 首帧到达={}",
            path_label,
            fmt(self.relay_online_ms),
            fmt(self.quic_connect_ms),
            fmt(self.auth_stream_info_ms),
            fmt(self.first_frame_ms),
        )
    }
}

fn truncate_detail(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_error_maps_all_core_failure_categories() {
        let allowlist = classify_error(ConnectStage::Authenticate, "peer not in allowlist");
        assert_eq!(allowlist.kind, ConnectFailureKind::NotInAllowlist);
        assert!(allowlist.format_for_banner().contains("白名单"));

        let token = classify_error(ConnectStage::Authenticate, "invalid or missing access token");
        assert_eq!(token.kind, ConnectFailureKind::InvalidAccessToken);
        assert!(token.format_for_banner().contains("口令"));

        let busy = classify_error(
            ConnectStage::Authenticate,
            "被控端已有活跃远控会话（已限制最大并发为 1）",
        );
        assert_eq!(busy.kind, ConnectFailureKind::ConcurrencyLimit);

        let cap = classify_error(
            ConnectStage::Authenticate,
            "被控端画面采集初始化失败：no monitors detected",
        );
        assert_eq!(cap.kind, ConnectFailureKind::HostCaptureFailed);
        assert!(cap.action_hint.contains("录屏"));

        let relay = classify_error(ConnectStage::RelayOnline, "relay connection timed out");
        assert_eq!(relay.kind, ConnectFailureKind::RelayUnreachable);
        assert!(relay.action_hint.contains("7842"));

        let timeout = classify_error(ConnectStage::QuicConnect, "operation timed out");
        assert_eq!(timeout.kind, ConnectFailureKind::PeerOfflineOrTimeout);

        let target = classify_error(ConnectStage::EndpointInit, "failed to parse endpoint ticket");
        assert_eq!(target.kind, ConnectFailureKind::InvalidTarget);

        let closed = classify_error(ConnectStage::ControlStream, "connection reset by peer");
        assert_eq!(closed.kind, ConnectFailureKind::StreamClosed);
    }

    #[test]
    fn child_stderr_roundtrip_and_fallback_exit_handling() {
        let orig = classify_error(ConnectStage::Authenticate, "invalid or missing access token");
        let stderr = format!("2026-12-26 WARN auth failed\n{}\n", orig.to_stderr_line());
        let parsed = parse_child_stderr_error(&stderr, Some(0)).expect("marker should parse");
        assert_eq!(parsed, orig);

        // Normal clean exit without marker yields None
        assert!(parse_child_stderr_error("INFO closed normally\n", Some(0)).is_none());

        // Non-zero exit without marker falls back to last stderr line
        let fallback = parse_child_stderr_error("ERROR relay dns lookup failed\n", Some(1))
            .expect("non-zero exit should diagnose");
        assert_eq!(fallback.kind, ConnectFailureKind::RelayUnreachable);
    }

    #[test]
    fn stage_timings_formats_concise_summary() {
        let t = StageTimings {
            relay_online_ms: Some(120),
            quic_connect_ms: Some(340),
            auth_stream_info_ms: Some(45),
            first_frame_ms: Some(88),
        };
        let s = t.format_summary("DIRECT");
        assert!(s.contains("路径=DIRECT"));
        assert!(s.contains("中继上线=120ms"));
        assert!(s.contains("首帧到达=88ms"));
    }
}
