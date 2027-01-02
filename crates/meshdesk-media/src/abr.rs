/// 按编码分辨率与帧率推荐目标码率（kbps）：
/// - 直连（Direct）：720p ~3.5 Mbps，1080p ~6.4 Mbps，2K ~11.4 Mbps，4K@30 ~25.7 Mbps，4K@60/120 最高 50 Mbps；
/// - 中继（Relay）：平滑缩放并封顶在 5.5 Mbps，兼顾高清文字清晰度与中继带宽成本。
pub fn recommended_bitrate_kbps(width: usize, height: usize, fps: u8, direct: bool) -> u32 {
    let pixels = (width.max(320) as u64).saturating_mul(height.max(180) as u64);
    let base_30fps = (pixels as f64) * 0.0031;
    let fps_scale = ((fps.clamp(10, 120) as f64) / 30.0).clamp(0.75, 2.0);
    let raw = (base_30fps * fps_scale).round() as u32;
    if direct {
        raw.clamp(2000, 50_000)
    } else {
        raw.clamp(1500, 5500)
    }
}

/// 自适应码率与帧率控制器（ABR，流畅度优先策略）：
/// - 弱网拥塞时优先大幅下调码率以维持高帧率与键鼠交互流畅度，仅当码率已逼近下限时才降帧率；
/// - 区分直连（DIRECT）与中继（RELAY）RTT 基线，配合迟滞与冷却窗口消除编码器频繁重建震荡；
/// - 支持随编码分辨率动态联动目标码率上限（BPP 缩放），避免 2K/4K 画面被固定低码率压糊；
/// - 静止桌面跳帧导致 `decoded_fps` 偏低时不再阻断网络恢复后的码率回升；
/// - 正确处理客户端重连后的 `dropped_frames` 计数器归零。
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    min_bitrate_kbps: u32,
    user_initial_bitrate_kbps: u32,
    max_direct_bitrate_kbps: u32,
    max_relay_bitrate_kbps: u32,
    min_fps: u8,
    max_fps: u8,
    current_bitrate_kbps: u32,
    current_fps: u8,
    last_direct: bool,
    last_dropped: u64,
    clean_streak: u8,
    ticks_since_reconfigure: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrDecision {
    pub bitrate_kbps: u32,
    pub fps: u8,
    /// 若变化幅度达到重构编码器阈值（>= 15% 或帧率变动）且满足冷却窗口，返回 true
    pub should_reconfigure: bool,
}

impl AdaptiveController {
    pub fn new(initial_bitrate_kbps: u32, max_fps: u8) -> Self {
        let max_fps = max_fps.clamp(5, 120);
        let max_direct = initial_bitrate_kbps.clamp(800, 100_000);
        let max_relay = max_direct.clamp(800, 5500);
        Self {
            min_bitrate_kbps: 600,
            user_initial_bitrate_kbps: max_direct,
            max_direct_bitrate_kbps: max_direct,
            max_relay_bitrate_kbps: max_relay,
            min_fps: max_fps.min(15),
            max_fps,
            current_bitrate_kbps: max_direct,
            current_fps: max_fps,
            last_direct: true,
            last_dropped: 0,
            clean_streak: 0,
            ticks_since_reconfigure: 2,
        }
    }

    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    pub fn current_fps(&self) -> u8 {
        self.current_fps
    }

    /// 当编码分辨率发生切换（初始建流、SetViewport、切屏）时，按像素量联动更新码率上限。
    /// 若用户明确选择了低带宽档（< 4000 kbps），则尊重用户上限不自动拉高。
    pub fn update_resolution(&mut self, width: usize, height: usize) -> Option<AbrDecision> {
        let old_cap = if self.last_direct {
            self.max_direct_bitrate_kbps
        } else {
            self.max_relay_bitrate_kbps
        };
        let (new_direct, new_relay) = if self.user_initial_bitrate_kbps < 4000 {
            let cap = self.user_initial_bitrate_kbps.clamp(800, 5500);
            (cap, cap)
        } else {
            (
                recommended_bitrate_kbps(width, height, self.max_fps, true),
                recommended_bitrate_kbps(width, height, self.max_fps, false),
            )
        };
        self.max_direct_bitrate_kbps = new_direct;
        self.max_relay_bitrate_kbps = new_relay;

        let new_cap = if self.last_direct {
            new_direct
        } else {
            new_relay
        };
        let old_bitrate = self.current_bitrate_kbps;
        let congested = old_bitrate.saturating_mul(4) < old_cap.saturating_mul(3);
        let next_bitrate = if congested {
            old_bitrate.clamp(self.min_bitrate_kbps, new_cap)
        } else {
            new_cap.max(self.min_bitrate_kbps)
        };
        self.current_bitrate_kbps = next_bitrate;

        let diff_ratio = (next_bitrate as i64 - old_bitrate as i64).unsigned_abs() as f32
            / old_bitrate.max(1) as f32;
        if diff_ratio >= 0.12 {
            self.ticks_since_reconfigure = 0;
            Some(AbrDecision {
                bitrate_kbps: next_bitrate,
                fps: self.current_fps,
                should_reconfigure: true,
            })
        } else {
            None
        }
    }

    /// 消费客户端发来的周期反馈，输出新的目标码率与帧率。
    pub fn on_feedback(
        &mut self,
        rtt_ms: f32,
        _decoded_fps: u8,
        dropped_frames: u64,
        direct: bool,
    ) -> AbrDecision {
        // 若客户端重连导致累计丢帧计数回退，重置基线避免漏算
        let delta_drop = dropped_frames.saturating_sub(self.last_dropped);
        self.last_dropped = dropped_frames;
        self.last_direct = direct;
        self.ticks_since_reconfigure = self.ticks_since_reconfigure.saturating_add(1);

        let (cap, severe_rtt, mild_rtt, clean_rtt) = if direct {
            (self.max_direct_bitrate_kbps, 150.0, 90.0, 55.0)
        } else {
            // 中继链路固有 RTT 偏高，设置更合理的迟滞阈值避免 120ms 常态下被打到最低码率
            (self.max_relay_bitrate_kbps, 220.0, 160.0, 130.0)
        };

        let old_bitrate = self.current_bitrate_kbps;
        let old_fps = self.current_fps;

        let mut next_bitrate = self.current_bitrate_kbps.min(cap);
        let mut next_fps = self.current_fps;
        let severe_congestion = delta_drop >= 3 || rtt_ms > severe_rtt;

        if severe_congestion {
            self.clean_streak = 0;
            // 流畅度优先：先大幅降码率保帧率，仅在码率已贴近下限时再降帧率
            next_bitrate = ((next_bitrate as f32) * 0.72) as u32;
            if old_bitrate <= self.min_bitrate_kbps + 200 {
                next_fps = next_fps.saturating_sub(5).max(self.min_fps);
            }
        } else if delta_drop > 0 || rtt_ms > mild_rtt {
            self.clean_streak = 0;
            // 轻微抖动：温和下调码率，保持帧率不变
            next_bitrate = ((next_bitrate as f32) * 0.88) as u32;
        } else if rtt_ms < clean_rtt {
            // 连续 2 个反馈周期健康再上探，防止抖动边缘震荡（静止屏跳帧时同样允许恢复）
            self.clean_streak = self.clean_streak.saturating_add(1);
            if self.clean_streak >= 2 {
                if next_fps < self.max_fps {
                    next_fps = (next_fps + 3).min(self.max_fps);
                }
                next_bitrate = ((next_bitrate as f32) * 1.15) as u32;
            }
        } else {
            self.clean_streak = 0;
        }

        next_bitrate = next_bitrate.clamp(self.min_bitrate_kbps, cap);
        self.current_bitrate_kbps = next_bitrate;
        self.current_fps = next_fps;

        let diff_ratio = (next_bitrate as i64 - old_bitrate as i64).unsigned_abs() as f32
            / old_bitrate.max(1) as f32;
        let material_change = diff_ratio >= 0.15 || next_fps != old_fps;
        // 非严重丢包时遵守 2 周期冷却窗口，防止频繁重建 OpenH264 编码器
        let cooldown_ok = self.ticks_since_reconfigure >= 2 || delta_drop >= 3;
        let should_reconfigure = material_change && cooldown_ok;
        if should_reconfigure {
            self.ticks_since_reconfigure = 0;
        }

        AbrDecision {
            bitrate_kbps: next_bitrate,
            fps: next_fps,
            should_reconfigure,
        }
    }
}

/// 高延迟/高丢包音频自动静音动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAutoMuteAction {
    Unchanged,
    AutoMuted,
    AutoResumed,
}

/// 高延迟/高丢包桌面音频自动暂停守卫（带迟滞防抖）：
/// - 连续 3 个周期 `rtt_ms > 250ms` 或 `delta_drop >= 5` 时自动暂停音频；
/// - 连续 3 个周期 `rtt_ms < 200ms` 且 `delta_drop <= 1` 时自动恢复音频。
#[derive(Debug, Clone)]
pub struct AudioAutoMuteGuard {
    auto_muted: bool,
    bad_streak: u8,
    good_streak: u8,
    last_dropped: u64,
}

impl Default for AudioAutoMuteGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioAutoMuteGuard {
    pub fn new() -> Self {
        Self {
            auto_muted: false,
            bad_streak: 0,
            good_streak: 0,
            last_dropped: 0,
        }
    }

    pub fn is_auto_muted(&self) -> bool {
        self.auto_muted
    }

    pub fn reset(&mut self) {
        self.auto_muted = false;
        self.bad_streak = 0;
        self.good_streak = 0;
        self.last_dropped = 0;
    }

    pub fn on_tick(&mut self, rtt_ms: f32, total_dropped: u64) -> AudioAutoMuteAction {
        let delta_drop = total_dropped.saturating_sub(self.last_dropped);
        self.last_dropped = total_dropped;

        if !self.auto_muted {
            if rtt_ms > 250.0 || delta_drop >= 5 {
                self.bad_streak = self.bad_streak.saturating_add(1);
                self.good_streak = 0;
                if self.bad_streak >= 3 {
                    self.auto_muted = true;
                    self.bad_streak = 0;
                    return AudioAutoMuteAction::AutoMuted;
                }
            } else {
                self.bad_streak = 0;
            }
        } else if rtt_ms < 200.0 && delta_drop <= 1 {
            self.good_streak = self.good_streak.saturating_add(1);
            self.bad_streak = 0;
            if self.good_streak >= 3 {
                self.auto_muted = false;
                self.good_streak = 0;
                return AudioAutoMuteAction::AutoResumed;
            }
        } else {
            self.good_streak = 0;
        }

        AudioAutoMuteAction::Unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoothness_first_cuts_bitrate_before_dropping_fps() {
        let mut abr = AdaptiveController::new(4000, 30);

        // 带宽骤降导致连续严重丢包：前几轮应大幅降码率而保持 30 FPS
        let mut drops = 0u64;
        for step in 1..=5 {
            drops += 5;
            let d = abr.on_feedback(180.0, 28, drops, true);
            if step <= 4 {
                assert_eq!(d.fps, 30, "step {step} should preserve 30fps while cutting bitrate");
            }
        }
        assert!(abr.current_bitrate_kbps() <= 900);

        // 码率已经贴近 600kbps 下限且仍持续拥塞时，才开始降帧率
        drops += 5;
        let d_floor = abr.on_feedback(190.0, 25, drops, true);
        assert!(d_floor.fps < 30, "fps should step down once bitrate hits floor");
        assert!(d_floor.fps >= 15);
    }

    #[test]
    fn relay_120ms_steady_rtt_does_not_collapse_or_oscillate() {
        let mut abr = AdaptiveController::new(8000, 30);
        let mut reconf_count = 0u32;

        // 中继常态 120ms、零丢包：应稳定在 relay 上限 5500kbps / 30fps，不发生反复重建
        for _ in 0..10 {
            let d = abr.on_feedback(120.0, 25, 0, false);
            if d.should_reconfigure {
                reconf_count += 1;
            }
        }
        assert_eq!(abr.current_bitrate_kbps(), 5500);
        assert_eq!(abr.current_fps(), 30);
        assert!(reconf_count <= 1, "reconf_count={reconf_count}");
    }

    #[test]
    fn recommended_bitrate_and_update_resolution_scale_with_pixels() {
        let br_1080 = recommended_bitrate_kbps(1920, 1080, 30, true);
        let br_2k = recommended_bitrate_kbps(2560, 1440, 30, true);
        let br_4k30 = recommended_bitrate_kbps(3840, 2160, 30, true);
        let br_4k60 = recommended_bitrate_kbps(3840, 2160, 60, true);
        let br_4k120 = recommended_bitrate_kbps(3840, 2160, 120, true);
        assert!((5500..=7500).contains(&br_1080), "1080p={br_1080}");
        assert!((10_000..=13_000).contains(&br_2k), "2k={br_2k}");
        assert!((24_000..=27_000).contains(&br_4k30), "4k30={br_4k30}");
        assert_eq!(br_4k60, 50_000);
        assert_eq!(br_4k120, 50_000);
        assert_eq!(recommended_bitrate_kbps(3840, 2160, 120, false), 5500);

        let mut abr = AdaptiveController::new(8000, 30);
        let dec = abr
            .update_resolution(2560, 1440)
            .expect("2k should raise bitrate");
        assert!(dec.should_reconfigure);
        assert_eq!(dec.bitrate_kbps, br_2k);

        // 低带宽模式不自动抬高码率
        let mut low = AdaptiveController::new(2000, 24);
        assert!(low.update_resolution(3840, 2160).is_none());
        assert_eq!(low.current_bitrate_kbps(), 2000);
    }

    #[test]
    fn idle_static_screen_still_recovers_bitrate_on_clean_link() {
        let mut abr = AdaptiveController::new(4000, 30);
        // 先降一次码率
        let _ = abr.on_feedback(200.0, 30, 5, true);
        let reduced = abr.current_bitrate_kbps();
        assert!(reduced < 4000);

        // 桌面静止（decoded_fps = 0）但链路健康（RTT 20ms，零新增丢帧）：应正常回升
        for _ in 0..4 {
            let _ = abr.on_feedback(20.0, 0, 5, true);
        }
        assert!(
            abr.current_bitrate_kbps() > reduced,
            "bitrate should recover even when static screen yields decoded_fps=0"
        );
    }

    #[test]
    fn audio_auto_mute_guard_hysteresis_mutes_and_resumes_cleanly() {
        let mut guard = AudioAutoMuteGuard::new();

        // 2 次高延迟不误触发（防抖）
        assert_eq!(guard.on_tick(280.0, 0), AudioAutoMuteAction::Unchanged);
        assert_eq!(guard.on_tick(290.0, 0), AudioAutoMuteAction::Unchanged);
        // 第 3 次触发自动静音
        assert_eq!(guard.on_tick(300.0, 0), AudioAutoMuteAction::AutoMuted);
        assert!(guard.is_auto_muted());

        // 抖动回落到 210ms（处于 200~250ms 迟滞带）不立即恢复
        assert_eq!(guard.on_tick(210.0, 0), AudioAutoMuteAction::Unchanged);
        assert!(guard.is_auto_muted());

        // 连续 3 次低于 200ms 且低丢包才自动恢复
        assert_eq!(guard.on_tick(150.0, 0), AudioAutoMuteAction::Unchanged);
        assert_eq!(guard.on_tick(140.0, 0), AudioAutoMuteAction::Unchanged);
        assert_eq!(guard.on_tick(120.0, 0), AudioAutoMuteAction::AutoResumed);
        assert!(!guard.is_auto_muted());
    }
}
