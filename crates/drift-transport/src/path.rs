use std::fmt;
use std::time::Duration;

use iroh::endpoint::Connection;

/// 当前生效的传输路径类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePathKind {
    /// 已通过 NAT 打洞或局域网建立点对点直连（流量不经过 VPS）
    Direct,
    /// 当前正在通过自建 `iroh-relay` 转发（通常为刚建连阶段或 UDP 受限回退）
    Relay,
    /// 尚未观测到选中路径
    Unknown,
}

impl fmt::Display for ActivePathKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => write!(f, "DIRECT"),
            Self::Relay => write!(f, "RELAY"),
            Self::Unknown => write!(f, "UNKNOWN"),
        }
    }
}

/// 连接当前路径的瞬时快照。
#[derive(Debug, Clone)]
pub struct PathSnapshot {
    pub kind: ActivePathKind,
    pub remote_addr: String,
    pub rtt: Option<Duration>,
    pub total_paths: usize,
}

impl fmt::Display for PathSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rtt {
            Some(rtt) => write!(
                f,
                "{} ({}, quic_rtt={:.2}ms, paths={})",
                self.kind,
                self.remote_addr,
                rtt.as_secs_f64() * 1000.0,
                self.total_paths
            ),
            None => write!(
                f,
                "{} ({}, paths={})",
                self.kind, self.remote_addr, self.total_paths
            ),
        }
    }
}

/// 读取当前 `Connection` 上正在承载应用数据的选中路径。
pub fn inspect_active_path(conn: &Connection) -> PathSnapshot {
    let paths = conn.paths();
    let total_paths = paths.len();

    for path in paths.iter() {
        if path.is_selected() {
            let kind = if path.is_ip() {
                ActivePathKind::Direct
            } else if path.is_relay() {
                ActivePathKind::Relay
            } else {
                ActivePathKind::Unknown
            };
            return PathSnapshot {
                kind,
                remote_addr: format!("{:?}", path.remote_addr()),
                rtt: Some(path.rtt()),
                total_paths,
            };
        }
    }

    PathSnapshot {
        kind: ActivePathKind::Unknown,
        remote_addr: "none".to_string(),
        rtt: None,
        total_paths,
    }
}
