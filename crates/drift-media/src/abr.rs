/// 自适应码率与帧率控制器（ABR）：
/// - 直连（DIRECT）模式下根据 RTT 与丢帧率动态爬升至上限码率，保证文字/代码锐度；
/// - 中继（RELAY）模式下自动限制码率上限以保护自建 Linux VPS 带宽并保持低延迟。
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    min_bitrate_kbps: u32,
    max_direct_bitrate_kbps: u32,
    max_relay_bitrate_kbps: u32,
    min_fps: u8,
    max_fps: u8,
    current_bitrate_kbps: u32,
    current_fps: u8,
    last_dropped: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub bitrate_kbps: u32,
    pub fps: u8,
    /// 若变化幅度达到重构编码器阈值（>= 15% 或帧率变动），返回 true
    pub should_reconfigure: bool,
}

impl AdaptiveController {
    pub fn new(initial_bitrate_kbps: u32, max_fps: u8) -> Self {
        let max_fps = max_fps.clamp(5, 60);
        let max_direct = initial_bitrate_kbps.clamp(800, 16_000);
        let max_relay = max_direct.min(2500).max(800);
        Self {
            min_bitrate_kbps: 600,
            max_direct_bitrate_kbps: max_direct,
            max_relay_bitrate_kbps: max_relay,
            min_fps: max_fps.min(15),
            max_fps,
            current_bitrate_kbps: max_direct,
            current_fps: max_fps,
            last_dropped: 0,
        }
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    pub fn current_fps(&self) -> u8 {
        self.current_fps
    }

    /// 消费客户端发来的周期反馈，输出新的目标码率与帧率。
    pub fn on_feedback(
        &mut self,
        rtt_ms: f32,
        decoded_fps: u8,
        dropped_frames: u64,
        direct: bool,
    ) -> AbrDecision {
        let delta_drop = dropped_frames.saturating_sub(self.last_dropped);
        self.last_dropped = dropped_frames;

        let cap = if direct {
            self.max_direct_bitrate_kbps
        } else {
            self.max_relay_bitrate_kbps
        };

        let old_bitrate = self.current_bitrate_kbps;
        let old_fps = self.current_fps;

        let mut next_bitrate = self.current_bitrate_kbps.min(cap);
        let mut next_fps = self.current_fps;

        if delta_drop >= 3 || rtt_ms > 120.0 {
            // 明显拥塞或高延迟：快速降码率与帧率保流畅
            next_bitrate = ((next_bitrate as f32) * 0.72) as u32;
            next_fps = next_fps.saturating_sub(5).max(self.min_fps);
        } else if delta_drop > 0 || rtt_ms > 70.0 {
            // 轻微抖动：温和下调码率
            next_bitrate = ((next_bitrate as f32) * 0.88) as u32;
        } else if rtt_ms < 45.0 && decoded_fps >= next_fps.saturating_sub(3) {
            // 网络宽裕：平缓上探码率与帧率
            next_bitrate = ((next_bitrate as f32) * 1.15) as u32;
            if next_fps < self.max_fps {
                next_fps = (next_fps + 3).min(self.max_fps);
            }
        }

        next_bitrate = next_bitrate.clamp(self.min_bitrate_kbps, cap);
        self.current_bitrate_kbps = next_bitrate;
        self.current_fps = next_fps;

        let diff_ratio =
            (next_bitrate as i64 - old_bitrate as i64).unsigned_abs() as f32 / old_bitrate.max(1) as f32;
        let should_reconfigure = diff_ratio >= 0.15 || next_fps != old_fps;

        AbrDecision {
            bitrate_kbps: next_bitrate,
            fps: next_fps,
            should_reconfigure,
        }
    }
}
