use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use meshdesk_proto::AUDIO_CODEC_ADPCM_IMA;
use tracing::{debug, info, warn};

/// 欠载淡出 / 恢复淡入采样数（48kHz 下约 1.3ms，消除非零幅值硬切 0 的爆音）。
const FADE_SAMPLES: u16 = 64;

/// 标准 IMA ADPCM 步长表（89 项）。
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408,
    449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066,
    2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630,
    9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794,
    32767,
];

/// 标准 IMA ADPCM 索引增量表。
const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

/// 独立自包含单声道 IMA ADPCM 编码（4:1 压缩，每包自带 4 字节预测器头，抗丢包零累积漂移）。
/// 格式：`predictor(i16 LE, 2B) | step_index(u8, 1B) | sample_count_parity(u8, 1B) | packed 4-bit nibbles`
pub fn encode_ima_adpcm_mono(samples: &[i16]) -> Vec<u8> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut predictor = samples[0] as i32;
    let mut step_index: i32 = 0;

    let rem = samples.len().saturating_sub(1);
    let mut out = Vec::with_capacity(4 + rem.div_ceil(2));
    out.extend_from_slice(&(predictor as i16).to_le_bytes());
    out.push(step_index as u8);
    // 标记剩余样本数是否为奇数，解码端可精确还原样本数量
    out.push((rem & 1) as u8);

    let mut pending_nibble: Option<u8> = None;

    for &sample in &samples[1..] {
        let step = IMA_STEP_TABLE[step_index as usize];
        let mut diff = (sample as i32) - predictor;
        let mut code = 0u8;
        if diff < 0 {
            code = 8;
            diff = -diff;
        }
        let mut vpdiff = step >> 3;
        if diff >= step {
            code |= 4;
            diff -= step;
            vpdiff += step;
        }
        if diff >= (step >> 1) {
            code |= 2;
            diff -= step >> 1;
            vpdiff += step >> 1;
        }
        if diff >= (step >> 2) {
            code |= 1;
            vpdiff += step >> 2;
        }
        if (code & 8) != 0 {
            predictor -= vpdiff;
        } else {
            predictor += vpdiff;
        }
        predictor = predictor.clamp(-32768, 32767);
        step_index = (step_index + IMA_INDEX_TABLE[code as usize]).clamp(0, 88);

        if let Some(lo) = pending_nibble.take() {
            out.push((lo & 0x0F) | ((code & 0x0F) << 4));
        } else {
            pending_nibble = Some(code & 0x0F);
        }
    }

    if let Some(lo) = pending_nibble {
        out.push(lo & 0x0F);
    }
    out
}

/// 解码由 `encode_ima_adpcm_mono` 生成的自包含单声道 IMA ADPCM 数据包。
pub fn decode_ima_adpcm_mono(data: &[u8]) -> Vec<i16> {
    if data.len() < 4 {
        return Vec::new();
    }
    let mut predictor = i16::from_le_bytes([data[0], data[1]]) as i32;
    let mut step_index = (data[2] as i32).clamp(0, 88);
    let odd_tail = (data[3] & 1) != 0;
    let payload = &data[4..];

    let total_nibbles = if payload.is_empty() {
        0
    } else if odd_tail {
        payload.len() * 2 - 1
    } else {
        payload.len() * 2
    };

    let mut out = Vec::with_capacity(1 + total_nibbles);
    out.push(predictor as i16);

    let mut decoded = 0usize;
    for &byte in payload {
        for shift in [0u8, 4u8] {
            if decoded >= total_nibbles {
                break;
            }
            let code = (byte >> shift) & 0x0F;
            let step = IMA_STEP_TABLE[step_index as usize];
            let mut vpdiff = step >> 3;
            if (code & 4) != 0 {
                vpdiff += step;
            }
            if (code & 2) != 0 {
                vpdiff += step >> 1;
            }
            if (code & 1) != 0 {
                vpdiff += step >> 2;
            }
            if (code & 8) != 0 {
                predictor -= vpdiff;
            } else {
                predictor += vpdiff;
            }
            predictor = predictor.clamp(-32768, 32767);
            step_index = (step_index + IMA_INDEX_TABLE[code as usize]).clamp(0, 88);
            out.push(predictor as i16);
            decoded += 1;
        }
    }
    out
}

/// 轻量线性重采样（用于适配被控端与主控端音频设备采样率不一致的场景，如 48kHz <-> 44.1kHz）。
pub fn resample_mono_i16(input: &[i16], in_rate: u32, out_rate: u32) -> Vec<i16> {
    if input.is_empty() || in_rate == 0 || out_rate == 0 || in_rate == out_rate {
        return input.to_vec();
    }
    let out_len = ((input.len() as u64) * (out_rate as u64) / (in_rate as u64)).max(1) as usize;
    let ratio = (in_rate as f64) / (out_rate as f64);
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) * ratio;
        let idx = (src_pos as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = src_pos - (idx as f64);
        let s = (input[idx] as f64) * (1.0 - frac) + (input[next] as f64) * frac;
        out.push(s.round().clamp(-32768.0, 32767.0) as i16);
    }
    out
}

/// 采集编码后的一包音频数据（约 20ms）。
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub sample_rate: u32,
    pub channels: u8,
    pub codec: u8,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioBufferStats {
    pub buffered_samples: usize,
    pub underrun_count: u64,
    pub overflow_dropped_samples: u64,
    pub primed: bool,
}

struct RingState {
    buf: VecDeque<i16>,
    max_samples: usize,
    target_samples: usize,
    prebuffer_samples: usize,
    primed: bool,
    last_sample: i16,
    fade_out_remaining: u16,
    fade_in_remaining: u16,
    underrun_count: u64,
    overflow_dropped_samples: u64,
}

/// 有界低延迟音频播放抖动缓冲：
/// - 批量 `pop_into` 每次音频回调仅加锁 1 次（相比逐样本加锁减少 ~480× 锁竞争）；
/// - 启动/欠载恢复设置 40ms 预缓冲水位，避免临界点高频断续；
/// - 欠载时线性淡出至静音、恢复时线性淡入，消除爆音；
/// - 积压超过 120ms 上限时直接丢弃最旧样本回落至 60ms 目标水位，杜绝延迟累积且不变调。
pub struct AudioRingBuffer {
    state: Mutex<RingState>,
    out_sample_rate: u32,
}

impl AudioRingBuffer {
    pub fn shared(out_sample_rate: u32) -> Arc<Self> {
        let max_samples = ((out_sample_rate as usize) * 120 / 1000).max(2048);
        let target_samples = ((out_sample_rate as usize) * 60 / 1000).max(1024);
        let prebuffer_samples = ((out_sample_rate as usize) * 40 / 1000).max(512);
        Arc::new(Self {
            state: Mutex::new(RingState {
                buf: VecDeque::with_capacity(max_samples),
                max_samples,
                target_samples,
                prebuffer_samples,
                primed: false,
                last_sample: 0,
                fade_out_remaining: 0,
                fade_in_remaining: 0,
                underrun_count: 0,
                overflow_dropped_samples: 0,
            }),
            out_sample_rate,
        })
    }

    pub fn out_sample_rate(&self) -> u32 {
        self.out_sample_rate
    }

    pub fn push_mono(&self, samples: &[i16], in_sample_rate: u32) {
        if samples.is_empty() {
            return;
        }
        // 重采样放在锁外完成，避免阻塞音频实时回调线程
        let resampled = resample_mono_i16(samples, in_sample_rate, self.out_sample_rate);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.buf.extend(resampled);

        if st.buf.len() > st.max_samples {
            let drop_n = st.buf.len().saturating_sub(st.target_samples);
            st.buf.drain(..drop_n);
            st.overflow_dropped_samples += drop_n as u64;
        }

        if !st.primed && st.buf.len() >= st.prebuffer_samples {
            st.primed = true;
            st.fade_in_remaining = FADE_SAMPLES;
        }
    }

    /// 批量取出一段单声道样本（整个音频回调仅加解锁 1 次），内建欠载平滑淡出与恢复淡入。
    pub fn pop_into(&self, out: &mut [i16]) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for slot in out.iter_mut() {
            if st.primed {
                if let Some(mut s) = st.buf.pop_front() {
                    if st.fade_in_remaining > 0 {
                        let step = (FADE_SAMPLES - st.fade_in_remaining + 1) as i32;
                        s = ((s as i32) * step / (FADE_SAMPLES as i32)) as i16;
                        st.fade_in_remaining -= 1;
                    }
                    st.last_sample = s;
                    *slot = s;
                } else {
                    st.primed = false;
                    st.underrun_count += 1;
                    st.fade_out_remaining = if st.last_sample != 0 {
                        FADE_SAMPLES
                    } else {
                        0
                    };
                    *slot = Self::next_fade_out_sample(&mut st);
                }
            } else {
                *slot = Self::next_fade_out_sample(&mut st);
            }
        }
    }

    #[inline(always)]
    fn next_fade_out_sample(st: &mut RingState) -> i16 {
        if st.fade_out_remaining > 0 {
            st.fade_out_remaining -= 1;
            let v = ((st.last_sample as i32) * (st.fade_out_remaining as i32)
                / (FADE_SAMPLES as i32)) as i16;
            if st.fade_out_remaining == 0 {
                st.last_sample = 0;
            }
            v
        } else {
            0
        }
    }

    /// 单样本弹出兼容接口。
    pub fn pop_sample(&self) -> i16 {
        let mut one = [0i16; 1];
        self.pop_into(&mut one);
        one[0]
    }

    pub fn stats(&self) -> AudioBufferStats {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        AudioBufferStats {
            buffered_samples: st.buf.len(),
            underrun_count: st.underrun_count,
            overflow_dropped_samples: st.overflow_dropped_samples,
            primed: st.primed,
        }
    }

    pub fn clear(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.buf.clear();
        st.primed = false;
        st.last_sample = 0;
        st.fade_out_remaining = 0;
        st.fade_in_remaining = 0;
    }
}

/// 选择被控端采集设备：
/// - Windows 优先打开默认输出设备的 WASAPI Loopback（零配置直接采集系统桌面声音），失败时回退默认输入设备；
/// - macOS 使用默认输入设备（若将 BlackHole 等虚拟音频设备设为默认输入，即可直接采集系统声音）。
fn select_capture_device_and_config() -> Result<(cpal::Device, SampleFormat, StreamConfig, &'static str)> {
    let host = cpal::default_host();

    #[cfg(target_os = "windows")]
    {
        if let Some(dev) = host.default_output_device() {
            if let Ok(supported) = dev.default_output_config() {
                let fmt = supported.sample_format();
                let cfg: StreamConfig = supported.into();
                return Ok((dev, fmt, cfg, "WASAPI loopback"));
            }
        }
    }

    let dev = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no audio capture device available"))?;
    let supported = dev
        .default_input_config()
        .context("failed to query default input audio config")?;
    let fmt = supported.sample_format();
    let cfg: StreamConfig = supported.into();
    Ok((dev, fmt, cfg, "default input"))
}

struct MonoChunker {
    channels: usize,
    sample_rate: u32,
    frame_samples: usize,
    max_accum_samples: usize,
    accum: Vec<i16>,
    tx: mpsc::SyncSender<EncodedAudioPacket>,
}

impl MonoChunker {
    fn new(channels: u16, sample_rate: u32, tx: mpsc::SyncSender<EncodedAudioPacket>) -> Self {
        let frame_samples = ((sample_rate as usize) / 50).max(160); // 20ms 一包
        let max_accum_samples = frame_samples * 4; // 最多缓冲 80ms，严控内存上限
        Self {
            channels: (channels as usize).max(1),
            sample_rate,
            frame_samples,
            max_accum_samples,
            accum: Vec::with_capacity(frame_samples * 2),
            tx,
        }
    }

    fn flush_ready_frames(&mut self) {
        if self.accum.len() > self.max_accum_samples {
            let drop_count = self.accum.len() - self.max_accum_samples;
            self.accum.drain(..drop_count);
        }
        while self.accum.len() >= self.frame_samples {
            let encoded = encode_ima_adpcm_mono(&self.accum[..self.frame_samples]);
            self.accum.drain(..self.frame_samples);
            let _ = self.tx.try_send(EncodedAudioPacket {
                sample_rate: self.sample_rate,
                channels: 1,
                codec: AUDIO_CODEC_ADPCM_IMA,
                payload: Bytes::from(encoded),
            });
        }
    }

    fn push_interleaved_i16(&mut self, interleaved: &[i16]) {
        if self.channels == 1 {
            self.accum.extend_from_slice(interleaved);
        } else {
            for frame in interleaved.chunks(self.channels) {
                let sum: i32 = frame.iter().map(|&s| s as i32).sum();
                self.accum.push((sum / (frame.len() as i32)) as i16);
            }
        }
        self.flush_ready_frames();
    }

    fn push_interleaved_f32(&mut self, interleaved: &[f32]) {
        if self.channels == 1 {
            for &s in interleaved {
                self.accum.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
        } else {
            for frame in interleaved.chunks(self.channels) {
                let sum: f32 = frame.iter().map(|&s| s.clamp(-1.0, 1.0)).sum();
                let avg = sum / (frame.len() as f32);
                self.accum.push((avg * 32767.0) as i16);
            }
        }
        self.flush_ready_frames();
    }

    fn push_interleaved_u16(&mut self, interleaved: &[u16]) {
        if self.channels == 1 {
            for &s in interleaved {
                self.accum.push((s as i32 - 32768) as i16);
            }
        } else {
            for frame in interleaved.chunks(self.channels) {
                let sum: i32 = frame.iter().map(|&s| s as i32 - 32768).sum();
                self.accum.push((sum / (frame.len() as i32)) as i16);
            }
        }
        self.flush_ready_frames();
    }

    fn push_interleaved_i32(&mut self, interleaved: &[i32]) {
        if self.channels == 1 {
            for &s in interleaved {
                self.accum.push((s >> 16) as i16);
            }
        } else {
            for frame in interleaved.chunks(self.channels) {
                let sum: i32 = frame.iter().map(|&s| s >> 16).sum();
                self.accum.push((sum / (frame.len() as i32)) as i16);
            }
        }
        self.flush_ready_frames();
    }
}

/// 在独立 OS 线程中启动音频采集（确保 `!Send` 的 `cpal::Stream` 永不跨线程），
/// 返回 `(采样率, 同步接收端)`。
pub fn spawn_audio_capture_thread(
    stop_flag: Arc<AtomicBool>,
) -> Result<(u32, mpsc::Receiver<EncodedAudioPacket>)> {
    let (init_tx, init_rx) = mpsc::channel::<Result<u32>>();
    let (pkt_tx, pkt_rx) = mpsc::sync_channel::<EncodedAudioPacket>(16);

    std::thread::Builder::new()
        .name("meshdesk-audio-capture".to_string())
        .spawn(move || {
            let (device, sample_format, config, source_kind) =
                match select_capture_device_and_config() {
                    Ok(v) => v,
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

            let sample_rate = config.sample_rate.0;
            let channels = config.channels;
            let chunker = Arc::new(Mutex::new(MonoChunker::new(channels, sample_rate, pkt_tx)));
            let err_fn = |err| debug!(%err, "audio capture stream error");

            let stream_res = match sample_format {
                SampleFormat::F32 => {
                    let ch = Arc::clone(&chunker);
                    device.build_input_stream(
                        &config,
                        move |data: &[f32], _: &cpal::InputCallbackInfo| {
                            if let Ok(mut guard) = ch.lock() {
                                guard.push_interleaved_f32(data);
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let ch = Arc::clone(&chunker);
                    device.build_input_stream(
                        &config,
                        move |data: &[i16], _: &cpal::InputCallbackInfo| {
                            if let Ok(mut guard) = ch.lock() {
                                guard.push_interleaved_i16(data);
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let ch = Arc::clone(&chunker);
                    device.build_input_stream(
                        &config,
                        move |data: &[u16], _: &cpal::InputCallbackInfo| {
                            if let Ok(mut guard) = ch.lock() {
                                guard.push_interleaved_u16(data);
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I32 => {
                    let ch = Arc::clone(&chunker);
                    device.build_input_stream(
                        &config,
                        move |data: &[i32], _: &cpal::InputCallbackInfo| {
                            if let Ok(mut guard) = ch.lock() {
                                guard.push_interleaved_i32(data);
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    let _ = init_tx.send(Err(anyhow!("unsupported capture format: {other:?}")));
                    return;
                }
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) => {
                    let _ = init_tx.send(Err(anyhow!("failed to build capture stream: {err}")));
                    return;
                }
            };

            if let Err(err) = stream.play() {
                let _ = init_tx.send(Err(anyhow!("failed to start capture stream: {err}")));
                return;
            }

            info!(
                source = source_kind,
                sample_rate,
                channels,
                "audio capture started"
            );
            let _ = init_tx.send(Ok(sample_rate));

            while !stop_flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(stream);
            info!("audio capture stopped");
        })
        .context("failed to spawn audio capture thread")?;

    let sample_rate = init_rx
        .recv()
        .context("audio capture thread exited unexpectedly")??;
    Ok((sample_rate, pkt_rx))
}

/// 在独立 OS 线程中启动本地音频播放（确保 `!Send` 的 `cpal::Stream` 永不跨线程），
/// 返回可用于写入远端音频样本的 `AudioRingBuffer`。
pub fn spawn_audio_playback_thread(
    stop_flag: Arc<AtomicBool>,
    muted_flag: Arc<AtomicBool>,
) -> Result<Arc<AudioRingBuffer>> {
    let (init_tx, init_rx) = mpsc::channel::<Result<Arc<AudioRingBuffer>>>();

    std::thread::Builder::new()
        .name("meshdesk-audio-playback".to_string())
        .spawn(move || {
            let host = cpal::default_host();
            let Some(device) = host.default_output_device() else {
                let _ = init_tx.send(Err(anyhow!("no audio output device available")));
                return;
            };
            let supported = match device.default_output_config() {
                Ok(c) => c,
                Err(err) => {
                    let _ = init_tx.send(Err(anyhow!("failed to query output audio config: {err}")));
                    return;
                }
            };

            let sample_format = supported.sample_format();
            let config: StreamConfig = supported.into();
            let out_rate = config.sample_rate.0;
            let channels = (config.channels as usize).max(1);
            let ring = AudioRingBuffer::shared(out_rate);
            let err_fn = |err| warn!(%err, "audio playback stream error");

            let stream_res = match sample_format {
                SampleFormat::F32 => {
                    let rb = Arc::clone(&ring);
                    let muted = Arc::clone(&muted_flag);
                    let mut mono_buf = Vec::<i16>::with_capacity(2048);
                    device.build_output_stream(
                        &config,
                        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                            let is_muted = muted.load(Ordering::Relaxed);
                            let frames = data.len() / channels;
                            if is_muted {
                                data.fill(0.0);
                                return;
                            }
                            if mono_buf.len() < frames {
                                mono_buf.resize(frames, 0);
                            }
                            rb.pop_into(&mut mono_buf[..frames]);
                            for (frame, &s) in data.chunks_mut(channels).zip(mono_buf[..frames].iter())
                            {
                                let v = (s as f32) / 32768.0;
                                for ch in frame.iter_mut() {
                                    *ch = v;
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let rb = Arc::clone(&ring);
                    let muted = Arc::clone(&muted_flag);
                    let mut mono_buf = Vec::<i16>::with_capacity(2048);
                    device.build_output_stream(
                        &config,
                        move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                            let is_muted = muted.load(Ordering::Relaxed);
                            let frames = data.len() / channels;
                            if is_muted {
                                data.fill(0);
                                return;
                            }
                            if mono_buf.len() < frames {
                                mono_buf.resize(frames, 0);
                            }
                            rb.pop_into(&mut mono_buf[..frames]);
                            for (frame, &s) in data.chunks_mut(channels).zip(mono_buf[..frames].iter())
                            {
                                for ch in frame.iter_mut() {
                                    *ch = s;
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let rb = Arc::clone(&ring);
                    let muted = Arc::clone(&muted_flag);
                    let mut mono_buf = Vec::<i16>::with_capacity(2048);
                    device.build_output_stream(
                        &config,
                        move |data: &mut [u16], _: &cpal::OutputCallbackInfo| {
                            let is_muted = muted.load(Ordering::Relaxed);
                            let frames = data.len() / channels;
                            if is_muted {
                                data.fill(32768u16);
                                return;
                            }
                            if mono_buf.len() < frames {
                                mono_buf.resize(frames, 0);
                            }
                            rb.pop_into(&mut mono_buf[..frames]);
                            for (frame, &s) in data.chunks_mut(channels).zip(mono_buf[..frames].iter())
                            {
                                let v = (s as i32 + 32768) as u16;
                                for ch in frame.iter_mut() {
                                    *ch = v;
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                SampleFormat::I32 => {
                    let rb = Arc::clone(&ring);
                    let muted = Arc::clone(&muted_flag);
                    let mut mono_buf = Vec::<i16>::with_capacity(2048);
                    device.build_output_stream(
                        &config,
                        move |data: &mut [i32], _: &cpal::OutputCallbackInfo| {
                            let is_muted = muted.load(Ordering::Relaxed);
                            let frames = data.len() / channels;
                            if is_muted {
                                data.fill(0);
                                return;
                            }
                            if mono_buf.len() < frames {
                                mono_buf.resize(frames, 0);
                            }
                            rb.pop_into(&mut mono_buf[..frames]);
                            for (frame, &s) in data.chunks_mut(channels).zip(mono_buf[..frames].iter())
                            {
                                let v = (s as i32) << 16;
                                for ch in frame.iter_mut() {
                                    *ch = v;
                                }
                            }
                        },
                        err_fn,
                        None,
                    )
                }
                other => {
                    let _ = init_tx.send(Err(anyhow!("unsupported playback format: {other:?}")));
                    return;
                }
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) => {
                    let _ = init_tx.send(Err(anyhow!("failed to build playback stream: {err}")));
                    return;
                }
            };

            if let Err(err) = stream.play() {
                let _ = init_tx.send(Err(anyhow!("failed to start playback stream: {err}")));
                return;
            }

            info!(sample_rate = out_rate, channels, "audio playback started");
            let _ = init_tx.send(Ok(ring));

            while !stop_flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            drop(stream);
            info!("audio playback stopped");
        })
        .context("failed to spawn audio playback thread")?;

    init_rx
        .recv()
        .context("audio playback thread exited unexpectedly")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_ring_prebuffers_fades_out_on_underrun_and_bounds_overflow() {
        let ring = AudioRingBuffer::shared(48_000);
        // 20ms (960 samples) 低于 40ms 预缓冲水位，保持静音等待
        let chunk_20ms = vec![16_000i16; 960];
        ring.push_mono(&chunk_20ms, 48_000);
        assert!(!ring.stats().primed);

        let mut out = vec![0i16; 480];
        ring.pop_into(&mut out);
        assert!(out.iter().all(|&s| s == 0));

        // 再写入 20ms 达到 40ms 预缓冲，开始平滑淡入播放
        ring.push_mono(&chunk_20ms, 48_000);
        assert!(ring.stats().primed);

        let mut play = vec![0i16; 2500];
        ring.pop_into(&mut play);

        // 开头应平滑淡入（第 0 样本远小于 16000，第 64 样本后到达稳态 16000）
        assert!(play[0] > 0 && play[0] < 1000, "fade-in start={}", play[0]);
        assert_eq!(play[100], 16_000);

        // 1920 样本之后发生欠载：应线性淡出到 0，而非从 16000 硬跳 0
        assert!(ring.stats().underrun_count >= 1);
        let transition_step = (play[1920] as i32 - play[1919] as i32).abs();
        assert!(
            transition_step <= 400,
            "underrun should fade smoothly without click, jump={transition_step}"
        );
        assert_eq!(play[1920 + FADE_SAMPLES as usize + 5], 0);

        // 突发涌入 300ms（14400 样本）：应触发超水位裁剪，严控在 120ms 上限以内
        let burst = vec![8000i16; 14_400];
        ring.push_mono(&burst, 48_000);
        let stats = ring.stats();
        assert!(stats.overflow_dropped_samples > 0);
        assert!(
            stats.buffered_samples <= 48_000 * 120 / 1000,
            "buffered={}",
            stats.buffered_samples
        );
    }

    #[test]
    fn ima_adpcm_roundtrip_preserves_sample_count_for_even_and_odd_lengths() {
        for len in [960usize, 961usize] {
            let src: Vec<i16> = (0..len)
                .map(|i| ((i as f32 * 0.1).sin() * 12_000.0) as i16)
                .collect();
            let encoded = encode_ima_adpcm_mono(&src);
            let decoded = decode_ima_adpcm_mono(&encoded);
            assert_eq!(decoded.len(), src.len());
        }
    }
}
