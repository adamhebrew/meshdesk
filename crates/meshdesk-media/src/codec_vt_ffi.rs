//! macOS `VideoToolbox` / `CoreMedia` / `CoreVideo` / `CoreFoundation` 最小原生 FFI 声明。
//!
//! 仅声明硬件 H.264 / HEVC 实时编解码所需符号，零第三方 crate 依赖，原生兼容 Intel (`x86_64`) 与
//! Apple Silicon (`aarch64-apple-darwin`) 交叉校验。

#![allow(non_upper_case_globals, dead_code)]

use std::ffi::c_void;

pub const K_CF_NUMBER_SINT32_TYPE: isize = 3;
pub const K_CV_PIXEL_FORMAT_32BGRA: u32 = 0x4247_5241; // 'BGRA'
pub const K_CV_PIXEL_FORMAT_420F: u32 = 0x3432_3066; // '420f' (Full-Range NV12)
pub const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 0x0000_0001;
pub const K_CM_VIDEO_CODEC_TYPE_H264: u32 = 0x6176_6331; // 'avc1'
pub const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = 0x6876_6331; // 'hvc1'
pub const K_CM_BLOCK_BUFFER_ASSURE_MEMORY_NOW: u32 = 1;
pub const K_CM_TIME_FLAGS_VALID: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CMTime {
    pub value: i64,
    pub timescale: i32,
    pub flags: u32,
    pub epoch: i64,
}

impl CMTime {
    pub const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    pub const fn make(value: i64, timescale: i32) -> Self {
        Self {
            value,
            timescale,
            flags: K_CM_TIME_FLAGS_VALID,
            epoch: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CMSampleTimingInfo {
    pub duration: CMTime,
    pub presentation_time_stamp: CMTime,
    pub decode_time_stamp: CMTime,
}

pub type VTCompressionOutputCallback = unsafe extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    info_flags: u32,
    sample_buffer: *const c_void,
);

pub type VTDecompressionOutputCallback = unsafe extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    info_flags: u32,
    image_buffer: *mut c_void,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
pub struct VTDecompressionOutputCallbackRecord {
    pub decompression_output_callback: Option<VTDecompressionOutputCallback>,
    pub decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFBooleanTrue: *const c_void;
    pub static kCFBooleanFalse: *const c_void;
    pub static kCFTypeDictionaryKeyCallBacks: u8;
    pub static kCFTypeDictionaryValueCallBacks: u8;

    pub fn CFRelease(cf: *const c_void);
    pub fn CFNumberCreate(
        allocator: *const c_void,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> *const c_void;
    pub fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
    pub fn CFDictionaryGetValue(the_dict: *const c_void, key: *const c_void) -> *const c_void;
    pub fn CFArrayGetCount(the_array: *const c_void) -> isize;
    pub fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
    pub fn CFBooleanGetValue(boolean: *const c_void) -> u8;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    pub static kCVPixelBufferPixelFormatTypeKey: *const c_void;
    pub static kCVPixelBufferIOSurfacePropertiesKey: *const c_void;

    pub fn CVPixelBufferCreate(
        allocator: *const c_void,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: *const c_void,
        pixel_buffer_out: *mut *mut c_void,
    ) -> i32;
    pub fn CVPixelBufferRelease(texture: *mut c_void);
    pub fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
    pub fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, unlock_flags: u64) -> i32;
    pub fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *mut u8;
    pub fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
    pub fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
    pub fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
    pub fn CVPixelBufferIsPlanar(pixel_buffer: *mut c_void) -> u8;
    pub fn CVPixelBufferGetBaseAddressOfPlane(
        pixel_buffer: *mut c_void,
        plane_index: usize,
    ) -> *mut u8;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(
        pixel_buffer: *mut c_void,
        plane_index: usize,
    ) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    pub static kCMSampleAttachmentKey_NotSync: *const c_void;

    pub fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: *const c_void,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut *const c_void,
    ) -> i32;
    pub fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: *const c_void,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    pub fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: *const c_void,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: *const c_void,
        format_description_out: *mut *const c_void,
    ) -> i32;
    pub fn CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
        video_desc: *const c_void,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    pub fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: *const c_void,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: *const c_void,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut *mut c_void,
    ) -> i32;
    pub fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: *mut c_void,
        offset_into_destination: usize,
        data_length: usize,
    ) -> i32;
    pub fn CMBlockBufferGetDataLength(the_buffer: *const c_void) -> usize;
    pub fn CMBlockBufferCopyDataBytes(
        the_source_buffer: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> i32;
    pub fn CMSampleBufferCreateReady(
        allocator: *const c_void,
        data_buffer: *mut c_void,
        format_description: *const c_void,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const CMSampleTimingInfo,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut *mut c_void,
    ) -> i32;
    pub fn CMSampleBufferGetFormatDescription(sbuf: *const c_void) -> *const c_void;
    pub fn CMSampleBufferGetDataBuffer(sbuf: *const c_void) -> *const c_void;
    pub fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: *const c_void,
        create_if_necessary: u8,
    ) -> *const c_void;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    pub static kVTCompressionPropertyKey_RealTime: *const c_void;
    pub static kVTCompressionPropertyKey_AllowFrameReordering: *const c_void;
    pub static kVTCompressionPropertyKey_ProfileLevel: *const c_void;
    pub static kVTProfileLevel_H264_Main_AutoLevel: *const c_void;
    pub static kVTProfileLevel_HEVC_Main_AutoLevel: *const c_void;
    pub static kVTCompressionPropertyKey_AverageBitRate: *const c_void;
    pub static kVTCompressionPropertyKey_ExpectedFrameRate: *const c_void;
    pub static kVTCompressionPropertyKey_MaxKeyFrameInterval: *const c_void;
    pub static kVTCompressionPropertyKey_MaxFrameDelayCount: *const c_void;
    pub static kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality: *const c_void;
    pub static kVTEncodeFrameOptionKey_ForceKeyFrame: *const c_void;
    pub static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: *const c_void;
    pub static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: *const c_void;

    pub fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: *const c_void,
        source_image_buffer_attributes: *const c_void,
        compressed_data_allocator: *const c_void,
        output_callback: Option<VTCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut *mut c_void,
    ) -> i32;
    pub fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> i32;
    pub fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image_buffer: *mut c_void,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: *const c_void,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    pub fn VTCompressionSessionCompleteFrames(
        session: *mut c_void,
        complete_until_presentation_time_stamp: CMTime,
    ) -> i32;
    pub fn VTCompressionSessionInvalidate(session: *mut c_void);
    pub fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: *const c_void,
        property_value: *const c_void,
    ) -> i32;
    pub fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        video_format_description: *const c_void,
        video_decoder_specification: *const c_void,
        destination_image_buffer_attributes: *const c_void,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut *mut c_void,
    ) -> i32;
    pub fn VTDecompressionSessionDecodeFrame(
        session: *mut c_void,
        sample_buffer: *mut c_void,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    pub fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void) -> i32;
    pub fn VTDecompressionSessionInvalidate(session: *mut c_void);
}

/// RAII 封装的 `CFTypeRef`。
pub struct CfGuard(*const c_void);

impl CfGuard {
    pub fn new(ptr: *const c_void) -> Option<Self> {
        if ptr.is_null() { None } else { Some(Self(ptr)) }
    }

    pub fn as_ptr(&self) -> *const c_void {
        self.0
    }
}

impl Drop for CfGuard {
    fn drop(&mut self) {
        // SAFETY: 仅释放非空的 CF 创建/拷贝对象。
        unsafe { CFRelease(self.0) };
    }
}

pub fn cf_number_i32(val: i32) -> Option<CfGuard> {
    // SAFETY: 传入栈上 i32 指针创建只读 CFNumber。
    let ptr = unsafe {
        CFNumberCreate(
            std::ptr::null(),
            K_CF_NUMBER_SINT32_TYPE,
            (&raw const val).cast::<c_void>(),
        )
    };
    CfGuard::new(ptr)
}

pub fn cf_dict(keys: &[*const c_void], vals: &[*const c_void]) -> Option<CfGuard> {
    debug_assert_eq!(keys.len(), vals.len());
    // SAFETY: 使用标准 CFType 回调创建 CFDictionary，自动持有键值引用。
    let ptr = unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            keys.len() as isize,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast::<c_void>(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast::<c_void>(),
        )
    };
    CfGuard::new(ptr)
}

/// 将紧密排列的 RGBA8 帧按行 R↔B 互换写入 `CVPixelBuffer`（`32BGRA`，带行步长 `dst_stride`）。
pub fn copy_rgba_to_bgra_strided(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let row_bytes = src_w * 4;
    for y in 0..src_h {
        let srow = &src[y * row_bytes..(y + 1) * row_bytes];
        let drow = &mut dst[y * dst_stride..y * dst_stride + row_bytes];
        for (s, d) in srow.as_chunks::<4>().0.iter().zip(drow.as_chunks_mut::<4>().0.iter_mut()) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
    }
}
