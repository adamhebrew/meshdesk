//! Windows Media Foundation COM 生命周期、硬件 MFT 枚举与异步/同步帧泵通用封装。

use std::mem::ManuallyDrop;

use anyhow::{Result, anyhow, bail};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFSampleExtension_CleanPoint, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, Interface};

/// RAII 封装线程级 COM + Media Foundation 初始化与清理。
pub(crate) struct MfRuntimeGuard {
    com_owned: bool,
}

impl MfRuntimeGuard {
    pub(crate) fn init() -> Result<Self> {
        // SAFETY: 线程级初始化 COM（多线程套间），RPC_E_CHANGED_MODE 表示调用线程已初始化其他模式，仍可安全继续。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_owned = if hr == S_OK || hr == S_FALSE {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            bail!("CoInitializeEx failed: {hr:?}");
        };

        // SAFETY: 启动 Media Foundation 运行时（配对 Drop 中 MFShutdown）。
        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
            if com_owned {
                unsafe { CoUninitialize() };
            }
            return Err(anyhow!("MFStartup failed: {err}"));
        }
        Ok(Self { com_owned })
    }
}

impl Drop for MfRuntimeGuard {
    fn drop(&mut self) {
        // SAFETY: 与 MfRuntimeGuard::init 严格配对释放 Media Foundation 与 COM。
        unsafe {
            let _ = MFShutdown();
            if self.com_owned {
                CoUninitialize();
            }
        }
    }
}

#[inline]
pub(crate) fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
pub(crate) fn unpack_u64(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}

/// 枚举并激活指定类别与输入/输出子类型的 H.264 MFT。
///
/// 返回 `(mft, is_async)`；`hardware_only = true` 仅枚举真实 GPU 硬件加速 MFT（NVENC / QSV / AMF），
/// 在无 GPU 虚拟化环境自动返回 `Err` 以便上层回退 `OpenH264Software`。
pub(crate) fn activate_mft(
    category: GUID,
    input_subtype: GUID,
    output_subtype: GUID,
    hardware_only: bool,
) -> Result<(IMFTransform, bool)> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input_subtype,
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    let flags: MFT_ENUM_FLAG = if hardware_only {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER
    };

    let mut raw_activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: MFTEnumEx 分配 IMFActivate* 数组，下方逐项接管所有权后调用 CoTaskMemFree 释放数组本身。
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(&raw const in_info),
            Some(&raw const out_info),
            &raw mut raw_activates,
            &raw mut count,
        )
    }
    .map_err(|e| anyhow!("MFTEnumEx failed: {e}"))?;

    let mut activates = Vec::with_capacity(count as usize);
    if !raw_activates.is_null() {
        for i in 0..count as usize {
            // SAFETY: 读取 MFTEnumEx 返回的第 i 个 COM 激活对象所有权。
            if let Some(act) = unsafe { std::ptr::read(raw_activates.add(i)) } {
                activates.push(act);
            }
        }
        // SAFETY: 释放 MFTEnumEx 分配的指针数组内存。
        unsafe { CoTaskMemFree(Some(raw_activates.cast())) };
    }

    if activates.is_empty() {
        bail!(
            "no matching Media Foundation {} MFT found",
            if hardware_only { "hardware" } else { "software" }
        );
    }

    let mut last_err = anyhow!("failed to activate any MFT");
    for act in activates {
        // SAFETY: 激活 MFT COM 对象。
        match unsafe { act.ActivateObject::<IMFTransform>() } {
            Ok(mft) => {
                let is_async = unlock_if_async(&mft)?;
                return Ok((mft, is_async));
            }
            Err(err) => {
                last_err = anyhow!("IMFActivate::ActivateObject failed: {err}");
            }
        }
    }
    Err(last_err)
}

fn unlock_if_async(mft: &IMFTransform) -> Result<bool> {
    // SAFETY: 查询 MFT 属性，如为异步硬编/硬解则设置 MF_TRANSFORM_ASYNC_UNLOCK=1 解锁使用。
    let Ok(attrs) = (unsafe { mft.GetAttributes() }) else {
        return Ok(false);
    };
    let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
    if is_async {
        unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
            .map_err(|e| anyhow!("unlock async MFT failed: {e}"))?;
    }
    Ok(is_async)
}

/// 创建标准逐行视频 `IMFMediaType`（填充主类型、子类型、尺寸、帧率与像素纵横比）。
pub(crate) fn build_video_media_type(
    subtype: GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType> {
    // SAFETY: 创建并配置 Media Foundation 视频媒体类型属性。
    unsafe {
        let mt = MFCreateMediaType().map_err(|e| anyhow!("MFCreateMediaType: {e}"))?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        if width > 0 && height > 0 {
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))?;
        }
        if fps > 0 {
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))?;
        }
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        Ok(mt)
    }
}

/// 将字节切片封装为带时间戳的 `IMFSample`。
pub(crate) fn create_sample_from_bytes(
    bytes: &[u8],
    pts_100ns: i64,
    dur_100ns: i64,
) -> Result<IMFSample> {
    let len = u32::try_from(bytes.len()).map_err(|_| anyhow!("sample exceeds u32 length"))?;
    // SAFETY: 分配 MF 内存缓冲、拷贝字节并绑定到新建 IMFSample。
    unsafe {
        let buf = MFCreateMemoryBuffer(len).map_err(|e| anyhow!("MFCreateMemoryBuffer: {e}"))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        buf.Lock(&raw mut ptr, None, None)
            .map_err(|e| anyhow!("IMFMediaBuffer::Lock: {e}"))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        buf.Unlock()
            .map_err(|e| anyhow!("IMFMediaBuffer::Unlock: {e}"))?;
        buf.SetCurrentLength(len)
            .map_err(|e| anyhow!("IMFMediaBuffer::SetCurrentLength: {e}"))?;

        let sample = MFCreateSample().map_err(|e| anyhow!("MFCreateSample: {e}"))?;
        sample.AddBuffer(&buf)?;
        sample.SetSampleTime(pts_100ns)?;
        sample.SetSampleDuration(dur_100ns)?;
        Ok(sample)
    }
}

/// 将 `IMFSample` 内容拷贝至复用缓冲 `out`，返回该帧是否为 `MFSampleExtension_CleanPoint`（关键帧）。
pub(crate) fn read_sample_bytes_into(sample: &IMFSample, out: &mut Vec<u8>) -> Result<bool> {
    // SAFETY: 转为连续缓冲并锁定只读拷贝至复用 Vec，随后立即解锁。
    unsafe {
        let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buf = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| anyhow!("ConvertToContiguousBuffer: {e}"))?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len: u32 = 0;
        buf.Lock(&raw mut ptr, None, Some(&raw mut cur_len))
            .map_err(|e| anyhow!("IMFMediaBuffer::Lock(read): {e}"))?;
        out.clear();
        if !ptr.is_null() && cur_len > 0 {
            let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
            out.extend_from_slice(slice);
        }
        let _ = buf.Unlock();
        Ok(clean)
    }
}

/// `ProcessOutput` 单次拉取状态。
pub(crate) enum OutputPoll {
    GotFrame { clean_point: bool },
    NeedMoreInput,
    StreamChange,
}

/// 检查 MFT 输出流是否由 MFT 自行分配样本，以及客户端分配时的最小缓冲字节数。
pub(crate) fn query_output_stream_alloc(mft: &IMFTransform) -> Result<(bool, u32)> {
    // SAFETY: 查询输出流 0 的样本分配模型。
    let info = unsafe { mft.GetOutputStreamInfo(0) }
        .map_err(|e| anyhow!("GetOutputStreamInfo: {e}"))?;
    let provides = (info.dwFlags
        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32)
        != 0;
    Ok((provides, info.cbSize.max(64 * 1024)))
}

/// 调用 `IMFTransform::ProcessOutput` 拉取一帧输出，严格释放 `ManuallyDrop` 中的 COM 引用。
pub(crate) fn mft_try_process_output(
    mft: &IMFTransform,
    provides_samples: bool,
    min_buf_bytes: u32,
    out_bytes: &mut Vec<u8>,
) -> Result<OutputPoll> {
    let client_sample = if provides_samples {
        None
    } else {
        // SAFETY: 按 MFT 要求预分配输出 IMFSample 与内存缓冲。
        let s = unsafe { MFCreateSample()? };
        let b = unsafe { MFCreateMemoryBuffer(min_buf_bytes)? };
        unsafe { s.AddBuffer(&b)? };
        Some(s)
    };

    let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(client_sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status: u32 = 0;

    // SAFETY: 调用 MFT ProcessOutput 并通过数组解构接管 ManuallyDrop 内 COM 对象防止泄漏。
    let res = unsafe { mft.ProcessOutput(0, &mut out_buf, &raw mut status) };
    let [out_item] = out_buf;
    let got_sample = ManuallyDrop::into_inner(out_item.pSample);
    let _events = ManuallyDrop::into_inner(out_item.pEvents);

    match res {
        Ok(()) => {
            let Some(sample) = got_sample else {
                return Ok(OutputPoll::NeedMoreInput);
            };
            let clean_point = read_sample_bytes_into(&sample, out_bytes)?;
            Ok(OutputPoll::GotFrame { clean_point })
        }
        Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(OutputPoll::NeedMoreInput),
        Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => Ok(OutputPoll::StreamChange),
        Err(err) => Err(anyhow!("IMFTransform::ProcessOutput failed: {err}")),
    }
}

/// 异步硬编/硬解事件泵：等待目标事件（`METransformNeedInput` 或 `METransformHaveOutput`）。
pub(crate) fn async_wait_event(mft: &IMFTransform, want_output: bool) -> Result<()> {
    let ev_gen: IMFMediaEventGenerator = mft
        .cast()
        .map_err(|e| anyhow!("QI IMFMediaEventGenerator failed: {e}"))?;
    let target = if want_output {
        METransformHaveOutput.0 as u32
    } else {
        METransformNeedInput.0 as u32
    };
    for _ in 0..16 {
        // SAFETY: 阻塞读取异步 MFT 的下一条管线事件。
        let ev = unsafe { ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
            .map_err(|e| anyhow!("IMFMediaEventGenerator::GetEvent failed: {e}"))?;
        let ev_type = unsafe { ev.GetType() }.map_err(|e| anyhow!("IMFMediaEvent::GetType: {e}"))?;
        if ev_type == target {
            return Ok(());
        }
    }
    bail!("async MFT did not emit expected event ({target}) within 16 events")
}

/// 从输出媒体类型读取 `(width, height, stride)`（若未显式提供 stride 则回退到 `width`）。
pub(crate) fn read_output_video_layout(mft: &IMFTransform) -> Result<(usize, usize, usize)> {
    // SAFETY: 读取解码器当前输出流 0 的媒体类型尺寸与行步长。
    let mt = unsafe { mft.GetOutputCurrentType(0) }
        .map_err(|e| anyhow!("GetOutputCurrentType: {e}"))?;
    let size = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| anyhow!("GetUINT64(MF_MT_FRAME_SIZE): {e}"))?;
    let (w, h) = unpack_u64(size);
    let raw_stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.unwrap_or(w) as i32;
    let stride = raw_stride.unsigned_abs().max(w) as usize;
    Ok((w as usize, h as usize, stride))
}

/// 在 MFT 可用输出类型中选择首个匹配 `target_subtype` 的类型并设为输出类型。
pub(crate) fn select_output_subtype(mft: &IMFTransform, target_subtype: GUID) -> Result<()> {
    for idx in 0..32u32 {
        // SAFETY: 枚举解码器/编码器输出可用媒体类型并选中匹配子类型。
        match unsafe { mft.GetOutputAvailableType(0, idx) } {
            Ok(mt) => {
                if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }
                    && sub == target_subtype
                {
                    unsafe { mft.SetOutputType(0, &mt, 0) }
                        .map_err(|e| anyhow!("SetOutputType(available): {e}"))?;
                    return Ok(());
                }
            }
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(err) => return Err(anyhow!("GetOutputAvailableType({idx}): {err}")),
        }
    }
    bail!("MFT does not expose requested output subtype {target_subtype:?}")
}
