//! FFmpeg 7.1 (avcodec-61, avutil-59, swresample-5) audio decoding and encoding for the mic: AAC-ELD, mSBC and raw
//! PCM, resampled to or from mono 48 kHz float. Not thread-safe: one caller at a time.
use super::near_native::{self, bind};
use std::{
    ffi::{CString, c_char, c_void},
    ptr,
    sync::OnceLock,
};

const MAX_UNIT_LENGTH: usize = 1024;
const PADDING_SIZE: usize = 64; // AV_INPUT_BUFFER_PADDING_SIZE
const ERROR_AGAIN: i32 = -11; // AVERROR(EAGAIN)
const LOG_LEVEL_ERROR: i32 = 16;
const SAMPLE_FORMAT_S16: i32 = 1; // AV_SAMPLE_FMT_S16
const SAMPLE_FORMAT_FLOAT: i32 = 3; // AV_SAMPLE_FMT_FLT (packed; mono, so one plane)
pub const OUTPUT_RATE: i32 = 48_000;

// FFmpeg 7.1 x64 field offsets (avcodec-61 / avutil-59 ABI, checked with offsetof against the build headers).
const CONTEXT_EXTRADATA: usize = 72;
const CONTEXT_EXTRADATA_SIZE: usize = 80;
const CONTEXT_TIME_BASE: usize = 84;
const CONTEXT_SAMPLE_RATE: usize = 344;
const CONTEXT_SAMPLE_FORMAT: usize = 348;
const CONTEXT_CHANNEL_LAYOUT: usize = 352;
const CONTEXT_FRAME_SIZE: usize = 376;
const PACKET_DATA: usize = 24;
const PACKET_SIZE: usize = 32;
const FRAME_EXTENDED_DATA: usize = 96;
const FRAME_SAMPLES: usize = 112;
const FRAME_FORMAT: usize = 116;
const FRAME_CHANNEL_LAYOUT: usize = 408;
// AVChannelLayout is 24 bytes; u64 storage keeps it aligned.
type ChannelLayout = [u64; 3];

// ER AAC-ELD (AOT 39), 48 kHz index, mono, 480-sample frames.
const STEREO_MIC_CONFIG: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];

type Ctx = *mut u8;

struct Api {
    avcodec_find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
    avcodec_find_encoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
    avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> Ctx,
    avcodec_open2: unsafe extern "C" fn(Ctx, *const c_void, *mut *mut c_void) -> i32,
    avcodec_free_context: unsafe extern "C" fn(*mut Ctx),
    avcodec_flush_buffers: unsafe extern "C" fn(Ctx),
    avcodec_send_packet: unsafe extern "C" fn(Ctx, *mut u8) -> i32,
    avcodec_receive_frame: unsafe extern "C" fn(Ctx, *mut u8) -> i32,
    avcodec_send_frame: unsafe extern "C" fn(Ctx, *mut u8) -> i32,
    avcodec_receive_packet: unsafe extern "C" fn(Ctx, *mut u8) -> i32,
    av_packet_alloc: unsafe extern "C" fn() -> *mut u8,
    av_packet_free: unsafe extern "C" fn(*mut *mut u8),
    av_packet_unref: unsafe extern "C" fn(*mut u8),
    av_mallocz: unsafe extern "C" fn(usize) -> *mut u8,
    av_log_set_level: unsafe extern "C" fn(i32),
    av_frame_alloc: unsafe extern "C" fn() -> *mut u8,
    av_frame_free: unsafe extern "C" fn(*mut *mut u8),
    av_frame_get_buffer: unsafe extern "C" fn(*mut u8, i32) -> i32,
    av_frame_make_writable: unsafe extern "C" fn(*mut u8) -> i32,
    av_channel_layout_default: unsafe extern "C" fn(*mut u8, i32),
    av_dict_set: unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char, i32) -> i32,
    av_dict_free: unsafe extern "C" fn(*mut *mut c_void),
    swr_alloc_set_opts2: unsafe extern "C" fn(*mut *mut c_void, *const u8, i32, i32, *const u8, i32, i32, i32, *mut c_void) -> i32,
    swr_init: unsafe extern "C" fn(*mut c_void) -> i32,
    swr_convert: unsafe extern "C" fn(*mut c_void, *const *mut u8, i32, *const *const u8, i32) -> i32,
    swr_free: unsafe extern "C" fn(*mut *mut c_void),
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Api> = OnceLock::new();
    bind(&API, || {
        let avutil = near_native::load("avutil-59.dll")?;
        let swresample = near_native::load("swresample-5.dll")?;
        let avcodec = near_native::load("avcodec-61.dll")?;
        // SAFETY: the types match the FFmpeg 7.1 headers.
        unsafe {
            Ok(Api {
                avcodec_find_decoder_by_name: avcodec.get("avcodec_find_decoder_by_name")?,
                avcodec_find_encoder_by_name: avcodec.get("avcodec_find_encoder_by_name")?,
                avcodec_alloc_context3: avcodec.get("avcodec_alloc_context3")?,
                avcodec_open2: avcodec.get("avcodec_open2")?,
                avcodec_free_context: avcodec.get("avcodec_free_context")?,
                avcodec_flush_buffers: avcodec.get("avcodec_flush_buffers")?,
                avcodec_send_packet: avcodec.get("avcodec_send_packet")?,
                avcodec_receive_frame: avcodec.get("avcodec_receive_frame")?,
                avcodec_send_frame: avcodec.get("avcodec_send_frame")?,
                avcodec_receive_packet: avcodec.get("avcodec_receive_packet")?,
                av_packet_alloc: avcodec.get("av_packet_alloc")?,
                av_packet_free: avcodec.get("av_packet_free")?,
                av_packet_unref: avcodec.get("av_packet_unref")?,
                av_mallocz: avutil.get("av_mallocz")?,
                av_log_set_level: avutil.get("av_log_set_level")?,
                av_frame_alloc: avutil.get("av_frame_alloc")?,
                av_frame_free: avutil.get("av_frame_free")?,
                av_frame_get_buffer: avutil.get("av_frame_get_buffer")?,
                av_frame_make_writable: avutil.get("av_frame_make_writable")?,
                av_channel_layout_default: avutil.get("av_channel_layout_default")?,
                av_dict_set: avutil.get("av_dict_set")?,
                av_dict_free: avutil.get("av_dict_free")?,
                swr_alloc_set_opts2: swresample.get("swr_alloc_set_opts2")?,
                swr_init: swresample.get("swr_init")?,
                swr_convert: swresample.get("swr_convert")?,
                swr_free: swresample.get("swr_free")?,
            })
        }
    })
}

/// # Safety
/// `base + offset` must be a valid, aligned `T` field.
unsafe fn field<T>(base: *mut u8, offset: usize) -> *mut T {
    unsafe { base.add(offset).cast() }
}

fn mono(api: &Api) -> ChannelLayout {
    let mut layout = ChannelLayout::default();
    // SAFETY: 24 bytes; the default native-order layout has nothing to uninit.
    unsafe { (api.av_channel_layout_default)(layout.as_mut_ptr().cast(), 1) };
    layout
}

/// A configured resampler (mono out), or None.
fn resampler(api: &Api, out_format: i32, out_rate: i32, in_layout: *const u8, in_format: i32, in_rate: i32) -> Option<*mut c_void> {
    let out_layout = mono(api);
    let mut resampler = ptr::null_mut();
    // SAFETY: the layouts are valid for the call; resampler receives a new context or stays NULL.
    unsafe {
        if (api.swr_alloc_set_opts2)(&mut resampler, out_layout.as_ptr().cast(), out_format, out_rate, in_layout, in_format, in_rate, 0, ptr::null_mut()) < 0 {
            return None;
        }
        if (api.swr_init)(resampler) < 0 {
            (api.swr_free)(&mut resampler);
            return None;
        }
    }
    Some(resampler)
}

/// FFmpeg audio decoder ("aac" for AAC-ELD, "sbc" for mSBC), or raw s16 PCM, plus the resampler to mono 48 kHz float
/// (-1..1 full scale, not clipped). Construction fails when FFmpeg is missing or rejects the config.
pub struct FfmpegDecoder {
    api: &'static Api,
    unit: Box<[u8]>,
    // Rate the decoded frames are resampled from.
    stream_rate: i32,
    context: Ctx,
    packet: *mut u8,
    frame: *mut u8,
    resampler: *mut c_void,
}

// One caller at a time.
unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    fn empty(api: &'static Api, stream_rate: i32) -> Self {
        Self {
            api,
            unit: vec![0; MAX_UNIT_LENGTH + PADDING_SIZE].into_boxed_slice(),
            stream_rate,
            context: ptr::null_mut(),
            packet: ptr::null_mut(),
            frame: ptr::null_mut(),
            resampler: ptr::null_mut(),
        }
    }

    /// `config`: codec extradata (the AAC AudioSpecificConfig), empty for none. `context_rate`: sample rate set on the
    /// codec context before open, 0 for none. `stream_rate`: rate of the decoded frames, which may differ from what the
    /// config declares.
    pub fn new(codec: &str, config: &[u8], context_rate: i32, stream_rate: i32) -> Result<Self, String> {
        let api = api()?;
        // Dropped (freed) on any failure below.
        let mut decoder = Self::empty(api, stream_rate);
        let name = CString::new(codec).map_err(|_| "bad codec name".to_string())?;
        // SAFETY: FFmpeg calls with valid pointers; every field write is at the 7.1 ABI offset of a live context.
        unsafe {
            (api.av_log_set_level)(LOG_LEVEL_ERROR);
            let found = (api.avcodec_find_decoder_by_name)(name.as_ptr());
            if found.is_null() || {
                decoder.context = (api.avcodec_alloc_context3)(found);
                decoder.context.is_null()
            } {
                return Err(format!("The FFmpeg {codec} decoder is not available."));
            }
            if !config.is_empty() {
                // Freed by avcodec_free_context.
                let extradata = (api.av_mallocz)(config.len() + PADDING_SIZE);
                if extradata.is_null() {
                    return Err("FFmpeg could not allocate the decoder config.".into());
                }
                ptr::copy_nonoverlapping(config.as_ptr(), extradata, config.len());
                *field::<*mut u8>(decoder.context, CONTEXT_EXTRADATA) = extradata;
                *field::<i32>(decoder.context, CONTEXT_EXTRADATA_SIZE) = config.len() as i32;
            }
            // FFmpeg 7.1 needs the rate set before open for ELD, despite the ASC.
            if context_rate > 0 {
                *field::<i32>(decoder.context, CONTEXT_SAMPLE_RATE) = context_rate;
            }
            if (api.avcodec_open2)(decoder.context, found, ptr::null_mut()) < 0
                || {
                    decoder.packet = (api.av_packet_alloc)();
                    decoder.packet.is_null()
                }
                || {
                    decoder.frame = (api.av_frame_alloc)();
                    decoder.frame.is_null()
                }
            {
                return Err(format!("FFmpeg could not open the {codec} decoder."));
            }
        }
        Ok(decoder)
    }

    /// Raw mono s16le PCM at `pcm_rate`: only resampled.
    pub fn pcm(pcm_rate: i32) -> Result<Self, String> {
        let api = api()?;
        let mut decoder = Self::empty(api, pcm_rate);
        let input = mono(api);
        decoder.resampler = resampler(api, SAMPLE_FORMAT_FLOAT, OUTPUT_RATE, input.as_ptr().cast(), SAMPLE_FORMAT_S16, pcm_rate)
            .ok_or("FFmpeg could not create the PCM resampler.")?;
        Ok(decoder)
    }

    /// The AirPods' 0x58 stereo mic stream: the ASC declares 48 kHz, but 480-sample frames come at 64 kHz.
    pub fn stereo_mic() -> Result<Self, String> {
        Self::new("aac", &STEREO_MIC_CONFIG, OUTPUT_RATE, 64_000)
    }

    /// Decodes one unit (1..1024 bytes; raw PCM: even length) and writes the resampled samples to `output`. Returns
    /// the sample count, or -1 when FFmpeg rejected the unit (the decoder stays usable).
    pub fn decode(&mut self, unit: &[u8], output: &mut [f32]) -> i32 {
        if unit.len() > MAX_UNIT_LENGTH {
            return -1;
        }
        self.unit[..unit.len()].copy_from_slice(unit);
        self.unit[unit.len()..unit.len() + PADDING_SIZE].fill(0);
        let api = self.api;
        let start = output.as_mut_ptr();
        // SAFETY: output is valid for output.len() floats, the unit buffer for its length plus padding; the packet and
        // frame fields are at the 7.1 ABI offsets.
        unsafe {
            if self.context.is_null() {
                let destination = start.cast::<u8>();
                let source = self.unit.as_ptr();
                return (api.swr_convert)(self.resampler, &destination, output.len() as i32, &source, (unit.len() / 2) as i32);
            }
            *field::<*mut u8>(self.packet, PACKET_DATA) = self.unit.as_mut_ptr();
            *field::<i32>(self.packet, PACKET_SIZE) = unit.len() as i32;
            if (api.avcodec_send_packet)(self.context, self.packet) < 0 {
                return -1;
            }
            let mut total = 0usize;
            loop {
                // receive_frame unrefs the previous frame itself.
                let result = (api.avcodec_receive_frame)(self.context, self.frame);
                if result == ERROR_AGAIN {
                    return total as i32;
                }
                if result < 0 {
                    return -1;
                }
                if self.resampler.is_null() {
                    // Configured once, from the first decoded frame's layout and format.
                    let format = *field::<i32>(self.frame, FRAME_FORMAT);
                    match resampler(api, SAMPLE_FORMAT_FLOAT, OUTPUT_RATE, field::<u8>(self.frame, FRAME_CHANNEL_LAYOUT), format, self.stream_rate) {
                        Some(r) => self.resampler = r,
                        None => return -1,
                    }
                }
                let destination = start.add(total).cast::<u8>();
                let converted = (api.swr_convert)(
                    self.resampler,
                    &destination,
                    (output.len() - total) as i32,
                    *field::<*const *const u8>(self.frame, FRAME_EXTENDED_DATA),
                    *field::<i32>(self.frame, FRAME_SAMPLES),
                );
                if converted < 0 {
                    return -1;
                }
                total += converted as usize;
            }
        }
    }

    /// Drops decoder state (call after a gap in the stream).
    pub fn flush(&mut self) {
        if !self.context.is_null() {
            // SAFETY: an open context.
            unsafe { (self.api.avcodec_flush_buffers)(self.context) }
        }
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        // SAFETY: each free takes a pointer to a pointer that is NULL or owned here, and NULLs it.
        unsafe {
            (self.api.swr_free)(&mut self.resampler);
            (self.api.av_frame_free)(&mut self.frame);
            (self.api.av_packet_free)(&mut self.packet);
            (self.api.avcodec_free_context)(&mut self.context);
        }
    }
}

// Resampled samples not yet encoded or taken: a few frames.
const QUEUE_SAMPLES: usize = 4096;

/// Mono 48 kHz float (-1..1) resampled to an FFmpeg audio encoder's rate and encoded ("sbc" with msbc=1 for mSBC), or
/// only resampled to raw s16le PCM. Construction fails when FFmpeg is missing or rejects the config.
pub struct FfmpegEncoder {
    api: &'static Api,
    // Samples per encoder frame; 0 for raw PCM.
    frame_samples: usize,
    queue: Box<[i16]>,
    queued: usize,
    context: Ctx,
    packet: *mut u8,
    frame: *mut u8,
    resampler: *mut c_void,
}

// One caller at a time (created on the mic thread, then used by the downlink thread only).
unsafe impl Send for FfmpegEncoder {}

impl FfmpegEncoder {
    fn empty(api: &'static Api, frame_samples: usize) -> Self {
        Self {
            api,
            frame_samples,
            queue: vec![0; QUEUE_SAMPLES].into_boxed_slice(),
            queued: 0,
            context: ptr::null_mut(),
            packet: ptr::null_mut(),
            frame: ptr::null_mut(),
            resampler: ptr::null_mut(),
        }
    }

    /// `options`: encoder options for avcodec_open2. `frame_samples`: samples per frame the opened encoder must take.
    pub fn new(codec: &str, options: &[(&str, &str)], rate: i32, frame_samples: usize) -> Result<Self, String> {
        let api = api()?;
        let mut encoder = Self::empty(api, frame_samples);
        let mut dictionary: *mut c_void = ptr::null_mut();
        let result = encoder.open(codec, options, rate, &mut dictionary);
        // SAFETY: NULL or the dictionary av_dict_set built.
        unsafe { (api.av_dict_free)(&mut dictionary) };
        result.map(|()| encoder)
    }

    fn open(&mut self, codec: &str, options: &[(&str, &str)], rate: i32, dictionary: &mut *mut c_void) -> Result<(), String> {
        let api = self.api;
        let name = CString::new(codec).map_err(|_| "bad codec name".to_string())?;
        // SAFETY: FFmpeg calls with valid pointers; every field write is at the 7.1 ABI offset of a live object.
        unsafe {
            (api.av_log_set_level)(LOG_LEVEL_ERROR);
            let found = (api.avcodec_find_encoder_by_name)(name.as_ptr());
            if found.is_null() || {
                self.context = (api.avcodec_alloc_context3)(found);
                self.context.is_null()
            } {
                return Err(format!("The FFmpeg {codec} encoder is not available."));
            }
            *field::<i32>(self.context, CONTEXT_TIME_BASE) = 1;
            *field::<i32>(self.context, CONTEXT_TIME_BASE + 4) = rate;
            *field::<i32>(self.context, CONTEXT_SAMPLE_RATE) = rate;
            *field::<i32>(self.context, CONTEXT_SAMPLE_FORMAT) = SAMPLE_FORMAT_S16;
            // The context's layout starts unspecified: nothing to uninit.
            (api.av_channel_layout_default)(field(self.context, CONTEXT_CHANNEL_LAYOUT), 1);
            for (key, value) in options {
                let key = CString::new(*key).map_err(|_| "bad option".to_string())?;
                let value = CString::new(*value).map_err(|_| "bad option".to_string())?;
                if (api.av_dict_set)(dictionary, key.as_ptr(), value.as_ptr(), 0) < 0 {
                    return Err("FFmpeg could not allocate the encoder options.".into());
                }
            }
            if (api.avcodec_open2)(self.context, found, dictionary) < 0
                || *field::<i32>(self.context, CONTEXT_FRAME_SIZE) != self.frame_samples as i32
                || {
                    self.packet = (api.av_packet_alloc)();
                    self.packet.is_null()
                }
                || {
                    self.frame = (api.av_frame_alloc)();
                    self.frame.is_null()
                }
            {
                return Err(format!("FFmpeg could not open the {codec} encoder."));
            }
            *field::<i32>(self.frame, FRAME_SAMPLES) = self.frame_samples as i32;
            *field::<i32>(self.frame, FRAME_FORMAT) = SAMPLE_FORMAT_S16;
            (api.av_channel_layout_default)(field(self.frame, FRAME_CHANNEL_LAYOUT), 1);
            if (api.av_frame_get_buffer)(self.frame, 0) < 0 || !self.create_resampler(rate) {
                return Err(format!("FFmpeg could not set up the {codec} encoder's buffers."));
            }
        }
        Ok(())
    }

    /// Raw mono s16le PCM at `pcm_rate`: only resampled.
    pub fn pcm(pcm_rate: i32) -> Result<Self, String> {
        let mut encoder = Self::empty(api()?, 0);
        if !encoder.create_resampler(pcm_rate) {
            return Err("FFmpeg could not create the PCM resampler.".into());
        }
        Ok(encoder)
    }

    fn create_resampler(&mut self, rate: i32) -> bool {
        let input = mono(self.api);
        match resampler(self.api, SAMPLE_FORMAT_S16, rate, input.as_ptr().cast(), SAMPLE_FORMAT_FLOAT, OUTPUT_RATE) {
            Some(r) => {
                self.resampler = r;
                true
            }
            None => false,
        }
    }

    /// Resamples and queues mono 48 kHz samples for `next`; false when the resampler failed.
    pub fn push(&mut self, pcm: &[f32]) -> bool {
        // SAFETY: the queue has room for QUEUE_SAMPLES - queued samples; pcm is valid for its length.
        let converted = unsafe {
            let destination = self.queue.as_mut_ptr().add(self.queued).cast::<u8>();
            let source = pcm.as_ptr().cast::<u8>();
            (self.api.swr_convert)(self.resampler, &destination, (QUEUE_SAMPLES - self.queued) as i32, &source, pcm.len() as i32)
        };
        if converted < 0 {
            return false;
        }
        self.queued += converted as usize;
        true
    }

    /// One encoded packet into `output` (raw PCM: the queued samples as s16le, as many as fit). Returns its length, 0
    /// when no whole frame is queued, or -1 on an encoder error.
    pub fn next(&mut self, output: &mut [u8]) -> i32 {
        if self.context.is_null() {
            let samples = self.queued.min(output.len() / 2);
            for (bytes, sample) in output.chunks_exact_mut(2).zip(&self.queue[..samples]) {
                bytes.copy_from_slice(&sample.to_le_bytes());
            }
            self.dequeue(samples);
            return (samples * 2) as i32;
        }
        let api = self.api;
        // SAFETY: an open encoder; the packet and frame fields are at the 7.1 ABI offsets; data[0] is the frame's
        // first field and holds frame_samples s16 samples.
        unsafe {
            loop {
                let result = (api.avcodec_receive_packet)(self.context, self.packet);
                if result == 0 {
                    let size = *field::<i32>(self.packet, PACKET_SIZE) as usize;
                    let fits = size <= output.len();
                    if fits {
                        ptr::copy_nonoverlapping(*field::<*const u8>(self.packet, PACKET_DATA), output.as_mut_ptr(), size);
                    }
                    (api.av_packet_unref)(self.packet);
                    return if fits { size as i32 } else { -1 };
                }
                if result != ERROR_AGAIN {
                    return -1;
                }
                if self.queued < self.frame_samples {
                    return 0;
                }
                if (api.av_frame_make_writable)(self.frame) < 0 {
                    return -1;
                }
                ptr::copy_nonoverlapping(self.queue.as_ptr(), *self.frame.cast::<*mut i16>(), self.frame_samples);
                self.dequeue(self.frame_samples);
                if (api.avcodec_send_frame)(self.context, self.frame) < 0 {
                    return -1;
                }
            }
        }
    }

    fn dequeue(&mut self, samples: usize) {
        self.queue.copy_within(samples..self.queued, 0);
        self.queued -= samples;
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        // SAFETY: each free takes a pointer to a pointer that is NULL or owned here, and NULLs it.
        unsafe {
            (self.api.swr_free)(&mut self.resampler);
            (self.api.av_frame_free)(&mut self.frame);
            (self.api.av_packet_free)(&mut self.packet);
            (self.api.avcodec_free_context)(&mut self.context);
        }
    }
}
