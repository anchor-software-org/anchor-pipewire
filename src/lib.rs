//! Runtime-loaded `libpipewire-0.3.so.0` video capture and unprivileged
//! `Video/Source` virtual camera sink.
//!
//! Uses ABI-frozen PipeWire 0.3 / SPA 0.2 constants and `dlopen` so binaries
//! build without `libpipewire-dev` / `bindgen` and still start cleanly on hosts
//! where PipeWire is absent.

use std::{
    collections::VecDeque,
    ffi::{CStr, CString, c_char, c_int, c_void},
    os::fd::{FromRawFd, OwnedFd, RawFd},
    ptr,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Raw pixel format negotiated on a PipeWire video stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Xrgb8888,
    Argb8888,
    Xbgr8888,
    Abgr8888,
}

impl PixelFormat {
    /// Return the DRM fourcc code corresponding to this pixel format.
    pub fn to_drm_fourcc(self) -> u32 {
        match self {
            PixelFormat::Xrgb8888 => 0x3432_5258, // XR24
            PixelFormat::Xbgr8888 => 0x3432_4258, // XB24
            PixelFormat::Argb8888 => 0x3432_5241, // AR24
            PixelFormat::Abgr8888 => 0x3432_4742, // AB24
        }
    }
}

/// Zero-copy DMA-BUF handle duplicated from a PipeWire `SPA_DATA_DmaBuf` buffer.
#[derive(Clone, Debug)]
pub struct PipeWireDmaBuf {
    pub fd: Arc<OwnedFd>,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
    pub fourcc: u32,
}

/// Frame payload delivered by [`PipeWireVideoStream`].
#[derive(Clone, Debug)]
pub enum PipeWireFrameData {
    DmaBuf(PipeWireDmaBuf),
    Pixels(Vec<u8>),
}

/// One captured raw video frame from a [`PipeWireVideoStream`].
#[derive(Clone, Debug)]
pub struct PipeWireFrame {
    pub data: PipeWireFrameData,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub seq: u64,
}

/// Raw PCM sample format negotiated on a PipeWire audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSampleFormat {
    S16Le,
    F32Le,
}

impl AudioSampleFormat {
    pub const fn bytes_per_sample(self) -> usize {
        match self {
            Self::S16Le => 2,
            Self::F32Le => 4,
        }
    }

    const fn to_spa(self) -> u32 {
        match self {
            Self::S16Le => SPA_AUDIO_FORMAT_S16_LE,
            Self::F32Le => SPA_AUDIO_FORMAT_F32_LE,
        }
    }

    const fn from_spa(spa_fmt: u32) -> Option<Self> {
        match spa_fmt {
            SPA_AUDIO_FORMAT_S16_LE => Some(Self::S16Le),
            SPA_AUDIO_FORMAT_F32_LE => Some(Self::F32Le),
            _ => None,
        }
    }
}

/// Configuration for a PipeWire PCM audio stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    pub format: AudioSampleFormat,
    pub sample_rate: u32,
    pub channels: u32,
}

impl AudioConfig {
    pub const fn bytes_per_frame(&self) -> usize {
        self.format.bytes_per_sample() * (self.channels as usize)
    }
}

/// One captured raw PCM audio chunk from [`PipeWireAudioCapture`].
#[derive(Clone, Debug)]
pub struct PipeWireAudioChunk {
    pub data: Vec<u8>,
    pub format: AudioSampleFormat,
    pub sample_rate: u32,
    pub channels: u32,
    pub seq: u64,
}

/// Returns `true` if `libpipewire-0.3.so.0` can be loaded at runtime.
pub fn is_available() -> bool {
    PipeWireLib::load().is_ok()
}

/// Ensure `libpipewire-0.3.so.0` is loadable and initialized, returning a
/// descriptive error otherwise.
pub fn ensure_loaded() -> Result<(), String> {
    PipeWireLib::load().map(|_| ())
}

// ── ABI-frozen SPA 0.2 / PipeWire 0.3 constants ─────────────────────────────

const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_LONG: u32 = 5;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_PARAM_BUFFERS: u32 = 5;

const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

const SPA_MEDIA_TYPE_AUDIO: u32 = 1;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_AUDIO_FORMAT: u32 = 0x10001;
const SPA_FORMAT_AUDIO_RATE: u32 = 0x10003;
const SPA_FORMAT_AUDIO_CHANNELS: u32 = 0x10004;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_MODIFIER: u32 = 0x20002;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;

const SPA_POD_PROP_FLAG_MANDATORY: u32 = 1 << 3;
const SPA_POD_PROP_FLAG_DONT_FIXATE: u32 = 1 << 4;

const SPA_AUDIO_FORMAT_S16_LE: u32 = 0x103;
const SPA_AUDIO_FORMAT_F32_LE: u32 = 0x11b;

const SPA_VIDEO_FORMAT_I420: u32 = 2;
const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;
const SPA_CHOICE_FLAGS: u32 = 4;

const SPA_DIRECTION_INPUT: u32 = 0;
const SPA_DIRECTION_OUTPUT: u32 = 1;
const PW_ID_ANY: u32 = u32::MAX;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_STREAM_FLAG_DRIVER: u32 = 1 << 3;
const PW_VERSION_STREAM_EVENTS: u32 = 2;
const PW_STREAM_STATE_ERROR: c_int = -1;

const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMA_BUF: u32 = 3;

const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

#[repr(C)]
struct SpaHook {
    _opaque: [*mut c_void; 6],
}

impl Default for SpaHook {
    fn default() -> Self {
        Self {
            _opaque: [ptr::null_mut(); 6],
        }
    }
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

type PwInitFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type PwThreadLoopNewFn = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type PwThreadLoopGetLoopFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type PwThreadLoopStartFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwThreadLoopStopFn = unsafe extern "C" fn(*mut c_void);
type PwThreadLoopLockFn = unsafe extern "C" fn(*mut c_void);
type PwThreadLoopUnlockFn = unsafe extern "C" fn(*mut c_void);
type PwThreadLoopDestroyFn = unsafe extern "C" fn(*mut c_void);
type PwContextNewFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type PwContextConnectFn = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type PwContextConnectFdFn =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void;
type PwContextDestroyFn = unsafe extern "C" fn(*mut c_void);
type PwCoreDisconnectFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwPropertiesNewStringFn = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type PwStreamNewFn = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type PwStreamAddListenerFn =
    unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwStreamEvents, *mut c_void);
type PwStreamConnectFn =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const *const c_void, u32) -> c_int;
type PwStreamUpdateParamsFn =
    unsafe extern "C" fn(*mut c_void, *const *const c_void, u32) -> c_int;
type PwStreamDequeueBufferFn = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type PwStreamQueueBufferFn = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;
type PwStreamDisconnectFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PwStreamDestroyFn = unsafe extern "C" fn(*mut c_void);

struct PipeWireLib {
    _handle: *mut c_void,
    pw_init: PwInitFn,
    pw_thread_loop_new: PwThreadLoopNewFn,
    pw_thread_loop_get_loop: PwThreadLoopGetLoopFn,
    pw_thread_loop_start: PwThreadLoopStartFn,
    pw_thread_loop_stop: PwThreadLoopStopFn,
    pw_thread_loop_lock: PwThreadLoopLockFn,
    pw_thread_loop_unlock: PwThreadLoopUnlockFn,
    pw_thread_loop_destroy: PwThreadLoopDestroyFn,
    pw_context_new: PwContextNewFn,
    pw_context_connect: PwContextConnectFn,
    pw_context_connect_fd: PwContextConnectFdFn,
    pw_context_destroy: PwContextDestroyFn,
    pw_core_disconnect: PwCoreDisconnectFn,
    pw_properties_new_string: PwPropertiesNewStringFn,
    pw_stream_new: PwStreamNewFn,
    pw_stream_add_listener: PwStreamAddListenerFn,
    pw_stream_connect: PwStreamConnectFn,
    pw_stream_update_params: PwStreamUpdateParamsFn,
    pw_stream_dequeue_buffer: PwStreamDequeueBufferFn,
    pw_stream_queue_buffer: PwStreamQueueBufferFn,
    pw_stream_disconnect: PwStreamDisconnectFn,
    pw_stream_destroy: PwStreamDestroyFn,
}

unsafe impl Send for PipeWireLib {}
unsafe impl Sync for PipeWireLib {}

static PIPEWIRE_LIB: OnceLock<Result<PipeWireLib, String>> = OnceLock::new();

impl PipeWireLib {
    fn load() -> Result<&'static Self, String> {
        PIPEWIRE_LIB
            .get_or_init(|| unsafe {
                let soname = CString::new("libpipewire-0.3.so.0").unwrap();
                let handle = libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
                if handle.is_null() {
                    let err = libc::dlerror();
                    let msg = if err.is_null() {
                        "unknown dlopen error".into()
                    } else {
                        CStr::from_ptr(err).to_string_lossy().into_owned()
                    };
                    return Err(format!("libpipewire-0.3.so.0 unavailable: {msg}"));
                }

                macro_rules! sym {
                    ($name:literal, $ty:ty) => {{
                        let cname = CString::new($name).unwrap();
                        let ptr = libc::dlsym(handle, cname.as_ptr());
                        if ptr.is_null() {
                            return Err(format!("libpipewire missing symbol {}", $name));
                        }
                        std::mem::transmute::<*mut c_void, $ty>(ptr)
                    }};
                }

                let lib = PipeWireLib {
                    _handle: handle,
                    pw_init: sym!("pw_init", PwInitFn),
                    pw_thread_loop_new: sym!("pw_thread_loop_new", PwThreadLoopNewFn),
                    pw_thread_loop_get_loop: sym!("pw_thread_loop_get_loop", PwThreadLoopGetLoopFn),
                    pw_thread_loop_start: sym!("pw_thread_loop_start", PwThreadLoopStartFn),
                    pw_thread_loop_stop: sym!("pw_thread_loop_stop", PwThreadLoopStopFn),
                    pw_thread_loop_lock: sym!("pw_thread_loop_lock", PwThreadLoopLockFn),
                    pw_thread_loop_unlock: sym!("pw_thread_loop_unlock", PwThreadLoopUnlockFn),
                    pw_thread_loop_destroy: sym!("pw_thread_loop_destroy", PwThreadLoopDestroyFn),
                    pw_context_new: sym!("pw_context_new", PwContextNewFn),
                    pw_context_connect: sym!("pw_context_connect", PwContextConnectFn),
                    pw_context_connect_fd: sym!("pw_context_connect_fd", PwContextConnectFdFn),
                    pw_context_destroy: sym!("pw_context_destroy", PwContextDestroyFn),
                    pw_core_disconnect: sym!("pw_core_disconnect", PwCoreDisconnectFn),
                    pw_properties_new_string: sym!(
                        "pw_properties_new_string",
                        PwPropertiesNewStringFn
                    ),
                    pw_stream_new: sym!("pw_stream_new", PwStreamNewFn),
                    pw_stream_add_listener: sym!("pw_stream_add_listener", PwStreamAddListenerFn),
                    pw_stream_connect: sym!("pw_stream_connect", PwStreamConnectFn),
                    pw_stream_update_params: sym!(
                        "pw_stream_update_params",
                        PwStreamUpdateParamsFn
                    ),
                    pw_stream_dequeue_buffer: sym!(
                        "pw_stream_dequeue_buffer",
                        PwStreamDequeueBufferFn
                    ),
                    pw_stream_queue_buffer: sym!("pw_stream_queue_buffer", PwStreamQueueBufferFn),
                    pw_stream_disconnect: sym!("pw_stream_disconnect", PwStreamDisconnectFn),
                    pw_stream_destroy: sym!("pw_stream_destroy", PwStreamDestroyFn),
                };

                (lib.pw_init)(ptr::null_mut(), ptr::null_mut());
                Ok(lib)
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

// ── SPA POD binary codec ────────────────────────────────────────────────────

#[repr(C, align(8))]
struct AlignedPod {
    bytes: Vec<u8>,
}

impl AlignedPod {
    fn as_ptr(&self) -> *const c_void {
        self.bytes.as_ptr().cast()
    }
}

fn pad8(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(8) {
        buf.push(0);
    }
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_ne_bytes());
}

fn push_i32(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&v.to_ne_bytes());
}

fn push_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_ne_bytes());
}

fn push_prop_id(buf: &mut Vec<u8>, key: u32, id_val: u32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_ID);
    push_u32(buf, id_val);
    pad8(buf);
}

fn push_prop_int(buf: &mut Vec<u8>, key: u32, val: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    push_i32(buf, val);
    pad8(buf);
}

fn push_prop_long(buf: &mut Vec<u8>, key: u32, flags: u32, val: u64) {
    push_u32(buf, key);
    push_u32(buf, flags);
    push_u32(buf, 8);
    push_u32(buf, SPA_TYPE_LONG);
    push_u64(buf, val);
    pad8(buf);
}

fn push_prop_choice_ids(buf: &mut Vec<u8>, key: u32, choice_type: u32, vals: &[u32]) {
    let body_size = 16 + (vals.len() as u32) * 4;
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, body_size);
    push_u32(buf, SPA_TYPE_CHOICE);
    push_u32(buf, choice_type);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_ID);
    for &v in vals {
        push_u32(buf, v);
    }
    pad8(buf);
}

fn push_prop_choice_int_range(buf: &mut Vec<u8>, key: u32, def: i32, min: i32, max: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 16 + 3 * 4);
    push_u32(buf, SPA_TYPE_CHOICE);
    push_u32(buf, SPA_CHOICE_RANGE);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    push_i32(buf, def);
    push_i32(buf, min);
    push_i32(buf, max);
    pad8(buf);
}

fn push_prop_choice_flags(buf: &mut Vec<u8>, key: u32, flags_mask: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 16 + 4);
    push_u32(buf, SPA_TYPE_CHOICE);
    push_u32(buf, SPA_CHOICE_FLAGS);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    push_i32(buf, flags_mask);
    pad8(buf);
}

fn push_prop_choice_longs(
    buf: &mut Vec<u8>,
    key: u32,
    prop_flags: u32,
    choice_type: u32,
    vals: &[u64],
) {
    let body_size = 16 + (vals.len() as u32) * 8;
    push_u32(buf, key);
    push_u32(buf, prop_flags);
    push_u32(buf, body_size);
    push_u32(buf, SPA_TYPE_CHOICE);
    push_u32(buf, choice_type);
    push_u32(buf, 0);
    push_u32(buf, 8);
    push_u32(buf, SPA_TYPE_LONG);
    for &v in vals {
        push_u64(buf, v);
    }
    pad8(buf);
}

fn push_prop_choice_pair_range(
    buf: &mut Vec<u8>,
    key: u32,
    child_type: u32,
    def: (u32, u32),
    min: (u32, u32),
    max: (u32, u32),
) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 16 + 3 * 8);
    push_u32(buf, SPA_TYPE_CHOICE);
    push_u32(buf, SPA_CHOICE_RANGE);
    push_u32(buf, 0);
    push_u32(buf, 8);
    push_u32(buf, child_type);
    for (a, b) in [def, min, max] {
        push_u32(buf, a);
        push_u32(buf, b);
    }
    pad8(buf);
}

fn wrap_object_pod(body: Vec<u8>) -> AlignedPod {
    let mut pod = Vec::with_capacity(8 + body.len());
    push_u32(&mut pod, body.len() as u32);
    push_u32(&mut pod, SPA_TYPE_OBJECT);
    pod.extend_from_slice(&body);
    pad8(&mut pod);
    AlignedPod { bytes: pod }
}

fn build_video_enum_format_pod() -> AlignedPod {
    let mut body = Vec::with_capacity(256);
    push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_choice_ids(
        &mut body,
        SPA_FORMAT_VIDEO_FORMAT,
        SPA_CHOICE_ENUM,
        &[
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBX,
            SPA_VIDEO_FORMAT_RGBA,
        ],
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_SIZE,
        SPA_TYPE_RECTANGLE,
        (1920, 1080),
        (1, 1),
        (8192, 8192),
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_FRAMERATE,
        SPA_TYPE_FRACTION,
        (60, 1),
        (0, 1),
        (120, 1),
    );
    wrap_object_pod(body)
}

/// First of the two-POD `SPA_PARAM_EnumFormat` advertisement: prefers DMA-BUF
/// with explicit `LINEAR` or implicit `INVALID` modifier, marked `MANDATORY |
/// DONT_FIXATE` so producers without modifier support fall through to the
/// modifier-less fallback POD and Mutter/KWin trigger our fixation handshake.
fn build_video_enum_format_dmabuf_pod() -> AlignedPod {
    let mut body = Vec::with_capacity(320);
    push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_choice_ids(
        &mut body,
        SPA_FORMAT_VIDEO_FORMAT,
        SPA_CHOICE_ENUM,
        &[
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBX,
            SPA_VIDEO_FORMAT_RGBA,
        ],
    );
    push_prop_choice_longs(
        &mut body,
        SPA_FORMAT_VIDEO_MODIFIER,
        SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE,
        SPA_CHOICE_ENUM,
        &[
            DRM_FORMAT_MOD_LINEAR,
            DRM_FORMAT_MOD_LINEAR,
            DRM_FORMAT_MOD_INVALID,
        ],
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_SIZE,
        SPA_TYPE_RECTANGLE,
        (1920, 1080),
        (1, 1),
        (8192, 8192),
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_FRAMERATE,
        SPA_TYPE_FRACTION,
        (60, 1),
        (0, 1),
        (120, 1),
    );
    wrap_object_pod(body)
}

/// Build a fixated `SPA_PARAM_EnumFormat` POD locking `SPA_FORMAT_VIDEO_MODIFIER`
/// to a single concrete `SPA_TYPE_LONG` (clearing `DONT_FIXATE`).
fn build_video_fixated_format_pod(fmt: &NegotiatedVideoFormat, modifier: u64) -> AlignedPod {
    let mut body = Vec::with_capacity(256);
    push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_id(
        &mut body,
        SPA_FORMAT_VIDEO_FORMAT,
        pixel_format_to_spa_video_format(fmt.format),
    );
    push_prop_long(
        &mut body,
        SPA_FORMAT_VIDEO_MODIFIER,
        SPA_POD_PROP_FLAG_MANDATORY,
        modifier,
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_SIZE,
        SPA_TYPE_RECTANGLE,
        (fmt.width, fmt.height),
        (1, 1),
        (8192, 8192),
    );
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_FRAMERATE,
        SPA_TYPE_FRACTION,
        (60, 1),
        (0, 1),
        (120, 1),
    );
    wrap_object_pod(body)
}

fn build_buffers_param_pod(allow_dmabuf: bool) -> AlignedPod {
    let mut body = Vec::with_capacity(128);
    push_u32(&mut body, SPA_TYPE_OBJECT_PARAM_BUFFERS);
    push_u32(&mut body, SPA_PARAM_BUFFERS);
    push_prop_choice_int_range(&mut body, SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 8);
    push_prop_int(&mut body, SPA_PARAM_BUFFERS_BLOCKS, 1);
    let mut data_types = (1i32 << SPA_DATA_MEM_FD) | (1i32 << SPA_DATA_MEM_PTR);
    if allow_dmabuf {
        data_types |= 1i32 << SPA_DATA_DMA_BUF;
    }
    push_prop_choice_flags(&mut body, SPA_PARAM_BUFFERS_DATA_TYPE, data_types);
    wrap_object_pod(body)
}

fn build_i420_camera_format_pod(width: u32, height: u32) -> AlignedPod {
    let mut body = Vec::with_capacity(192);
    push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_id(&mut body, SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_I420);
    push_u32(&mut body, SPA_FORMAT_VIDEO_SIZE);
    push_u32(&mut body, 0);
    push_u32(&mut body, 8);
    push_u32(&mut body, SPA_TYPE_RECTANGLE);
    push_u32(&mut body, width);
    push_u32(&mut body, height);
    pad8(&mut body);
    push_prop_choice_pair_range(
        &mut body,
        SPA_FORMAT_VIDEO_FRAMERATE,
        SPA_TYPE_FRACTION,
        (30, 1),
        (1, 1),
        (60, 1),
    );
    wrap_object_pod(body)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NegotiatedVideoFormat {
    format: PixelFormat,
    width: u32,
    height: u32,
    modifier: Option<u64>,
    modifier_dont_fixate: bool,
    modifier_choices: Vec<u64>,
}

fn spa_video_format_to_pixel_format(spa_fmt: u32) -> Option<PixelFormat> {
    match spa_fmt {
        SPA_VIDEO_FORMAT_BGRX => Some(PixelFormat::Xrgb8888),
        SPA_VIDEO_FORMAT_BGRA => Some(PixelFormat::Argb8888),
        SPA_VIDEO_FORMAT_RGBX => Some(PixelFormat::Xbgr8888),
        SPA_VIDEO_FORMAT_RGBA => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

fn pixel_format_to_spa_video_format(fmt: PixelFormat) -> u32 {
    match fmt {
        PixelFormat::Xrgb8888 => SPA_VIDEO_FORMAT_BGRX,
        PixelFormat::Argb8888 => SPA_VIDEO_FORMAT_BGRA,
        PixelFormat::Xbgr8888 => SPA_VIDEO_FORMAT_RGBX,
        PixelFormat::Abgr8888 => SPA_VIDEO_FORMAT_RGBA,
    }
}

fn read_u32_ne(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

#[cfg(test)]
fn read_i32_ne(bytes: &[u8], off: usize) -> Option<i32> {
    let s = bytes.get(off..off + 4)?;
    Some(i32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64_ne(bytes: &[u8], off: usize) -> Option<u64> {
    let s = bytes.get(off..off + 8)?;
    Some(u64::from_ne_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn parse_spa_video_format_pod(bytes: &[u8]) -> Option<NegotiatedVideoFormat> {
    let body_size = read_u32_ne(bytes, 0)? as usize;
    if read_u32_ne(bytes, 4)? != SPA_TYPE_OBJECT || read_u32_ne(bytes, 8)? != SPA_TYPE_OBJECT_FORMAT
    {
        return None;
    }
    let end = (8 + body_size).min(bytes.len());
    let mut pos = 16;
    let mut format = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut modifier = None;
    let mut modifier_dont_fixate = false;
    let mut modifier_choices = Vec::new();

    while pos + 16 <= end {
        let key = read_u32_ne(bytes, pos)?;
        let prop_flags = read_u32_ne(bytes, pos + 4)?;
        let val_size = read_u32_ne(bytes, pos + 8)? as usize;
        let val_type = read_u32_ne(bytes, pos + 12)?;
        let val_off = pos + 16;
        if val_off + val_size > end {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_size >= 4 => {
                format = read_u32_ne(bytes, val_off).and_then(spa_video_format_to_pixel_format);
            }
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_CHOICE) if val_size >= 20 => {
                format =
                    read_u32_ne(bytes, val_off + 16).and_then(spa_video_format_to_pixel_format);
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_LONG) if val_size >= 8 => {
                modifier_dont_fixate = (prop_flags & SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
                if let Some(m) = read_u64_ne(bytes, val_off) {
                    modifier = Some(m);
                    modifier_choices.clear();
                    modifier_choices.push(m);
                }
            }
            (SPA_FORMAT_VIDEO_MODIFIER, SPA_TYPE_CHOICE) if val_size >= 24 => {
                modifier_dont_fixate = (prop_flags & SPA_POD_PROP_FLAG_DONT_FIXATE) != 0;
                let choice_type = read_u32_ne(bytes, val_off).unwrap_or(0);
                let child_size = read_u32_ne(bytes, val_off + 8).unwrap_or(0) as usize;
                let child_type = read_u32_ne(bytes, val_off + 12).unwrap_or(0);
                if child_type == SPA_TYPE_LONG && child_size == 8 {
                    let count = (val_size - 16) / 8;
                    modifier_choices.clear();
                    // In SPA_CHOICE_ENUM, index 0 is the default and 1..count are the alternatives.
                    let start = if choice_type == SPA_CHOICE_ENUM && count > 1 {
                        1
                    } else {
                        0
                    };
                    for idx in start..count {
                        if let Some(m) = read_u64_ne(bytes, val_off + 16 + idx * 8) {
                            modifier_choices.push(m);
                        }
                    }
                    modifier = read_u64_ne(bytes, val_off + 16).or_else(|| modifier_choices.first().copied());
                }
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_size >= 8 => {
                width = read_u32_ne(bytes, val_off).unwrap_or(0);
                height = read_u32_ne(bytes, val_off + 4).unwrap_or(0);
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_CHOICE) if val_size >= 24 => {
                width = read_u32_ne(bytes, val_off + 16).unwrap_or(0);
                height = read_u32_ne(bytes, val_off + 20).unwrap_or(0);
            }
            _ => {}
        }
        pos = pos.saturating_add((16 + val_size + 7) & !7);
    }

    let format = format?;
    (width > 0 && height > 0).then_some(NegotiatedVideoFormat {
        format,
        width,
        height,
        modifier,
        modifier_dont_fixate,
        modifier_choices,
    })
}

fn select_fixated_modifier(fmt: &NegotiatedVideoFormat) -> u64 {
    if fmt.modifier_choices.contains(&DRM_FORMAT_MOD_LINEAR)
        || fmt.modifier == Some(DRM_FORMAT_MOD_LINEAR)
    {
        DRM_FORMAT_MOD_LINEAR
    } else {
        fmt.modifier_choices
            .first()
            .copied()
            .or(fmt.modifier)
            .unwrap_or(DRM_FORMAT_MOD_INVALID)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedBuffersParam {
    buffers: (i32, i32, i32),
    blocks: i32,
    data_type_flags: i32,
}

#[cfg(test)]
fn parse_spa_buffers_param_pod(bytes: &[u8]) -> Option<ParsedBuffersParam> {
    let body_size = read_u32_ne(bytes, 0)? as usize;
    if read_u32_ne(bytes, 4)? != SPA_TYPE_OBJECT
        || read_u32_ne(bytes, 8)? != SPA_TYPE_OBJECT_PARAM_BUFFERS
        || read_u32_ne(bytes, 12)? != SPA_PARAM_BUFFERS
    {
        return None;
    }
    let end = (8 + body_size).min(bytes.len());
    let mut pos = 16;
    let mut buffers = None;
    let mut blocks = None;
    let mut data_type_flags = None;

    while pos + 16 <= end {
        let key = read_u32_ne(bytes, pos)?;
        let val_size = read_u32_ne(bytes, pos + 8)? as usize;
        let val_type = read_u32_ne(bytes, pos + 12)?;
        let val_off = pos + 16;
        if val_off + val_size > end {
            break;
        }
        match (key, val_type) {
            (SPA_PARAM_BUFFERS_BUFFERS, SPA_TYPE_CHOICE) if val_size >= 28 => {
                let choice_type = read_u32_ne(bytes, val_off)?;
                let child_type = read_u32_ne(bytes, val_off + 12)?;
                if choice_type == SPA_CHOICE_RANGE && child_type == SPA_TYPE_INT {
                    let def = read_i32_ne(bytes, val_off + 16)?;
                    let min = read_i32_ne(bytes, val_off + 20)?;
                    let max = read_i32_ne(bytes, val_off + 24)?;
                    buffers = Some((def, min, max));
                }
            }
            (SPA_PARAM_BUFFERS_BLOCKS, SPA_TYPE_INT) if val_size >= 4 => {
                blocks = read_i32_ne(bytes, val_off);
            }
            (SPA_PARAM_BUFFERS_DATA_TYPE, SPA_TYPE_CHOICE) if val_size >= 20 => {
                let choice_type = read_u32_ne(bytes, val_off)?;
                let child_type = read_u32_ne(bytes, val_off + 12)?;
                if choice_type == SPA_CHOICE_FLAGS && child_type == SPA_TYPE_INT {
                    data_type_flags = read_i32_ne(bytes, val_off + 16);
                }
            }
            _ => {}
        }
        pos = pos.saturating_add((16 + val_size + 7) & !7);
    }

    Some(ParsedBuffersParam {
        buffers: buffers?,
        blocks: blocks?,
        data_type_flags: data_type_flags?,
    })
}

fn build_audio_format_pod(config: AudioConfig) -> AlignedPod {
    let mut body = Vec::with_capacity(160);
    push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut body, SPA_PARAM_ENUM_FORMAT);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_AUDIO);
    push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_id(&mut body, SPA_FORMAT_AUDIO_FORMAT, config.format.to_spa());
    push_prop_int(&mut body, SPA_FORMAT_AUDIO_RATE, config.sample_rate as i32);
    push_prop_int(&mut body, SPA_FORMAT_AUDIO_CHANNELS, config.channels as i32);
    wrap_object_pod(body)
}

fn parse_spa_audio_format_pod(bytes: &[u8]) -> Option<AudioConfig> {
    let body_size = read_u32_ne(bytes, 0)? as usize;
    if read_u32_ne(bytes, 4)? != SPA_TYPE_OBJECT || read_u32_ne(bytes, 8)? != SPA_TYPE_OBJECT_FORMAT
    {
        return None;
    }
    let end = (8 + body_size).min(bytes.len());
    let mut pos = 16;
    let mut format = None;
    let mut sample_rate = 0u32;
    let mut channels = 0u32;

    while pos + 16 <= end {
        let key = read_u32_ne(bytes, pos)?;
        let val_size = read_u32_ne(bytes, pos + 8)? as usize;
        let val_type = read_u32_ne(bytes, pos + 12)?;
        let val_off = pos + 16;
        if val_off + val_size > end {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_AUDIO_FORMAT, SPA_TYPE_ID) if val_size >= 4 => {
                format = read_u32_ne(bytes, val_off).and_then(AudioSampleFormat::from_spa);
            }
            (SPA_FORMAT_AUDIO_FORMAT, SPA_TYPE_CHOICE) if val_size >= 20 => {
                format = read_u32_ne(bytes, val_off + 16).and_then(AudioSampleFormat::from_spa);
            }
            (SPA_FORMAT_AUDIO_RATE, SPA_TYPE_INT) if val_size >= 4 => {
                sample_rate = read_u32_ne(bytes, val_off).unwrap_or(0);
            }
            (SPA_FORMAT_AUDIO_RATE, SPA_TYPE_CHOICE) if val_size >= 20 => {
                sample_rate = read_u32_ne(bytes, val_off + 16).unwrap_or(0);
            }
            (SPA_FORMAT_AUDIO_CHANNELS, SPA_TYPE_INT) if val_size >= 4 => {
                channels = read_u32_ne(bytes, val_off).unwrap_or(0);
            }
            (SPA_FORMAT_AUDIO_CHANNELS, SPA_TYPE_CHOICE) if val_size >= 20 => {
                channels = read_u32_ne(bytes, val_off + 16).unwrap_or(0);
            }
            _ => {}
        }
        pos = pos.saturating_add((16 + val_size + 7) & !7);
    }

    let format = format?;
    (sample_rate > 0 && channels > 0).then_some(AudioConfig {
        format,
        sample_rate,
        channels,
    })
}

// ── PipeWireVideoStream ─────────────────────────────────────────────────────

struct StreamShared {
    lib: &'static PipeWireLib,
    stream_ptr: AtomicU64,
    allow_dmabuf: AtomicBool,
    negotiated: Mutex<Option<NegotiatedVideoFormat>>,
    latest: Mutex<Option<PipeWireFrame>>,
    frame_ready: Condvar,
    error: Mutex<Option<String>>,
    stopped: AtomicBool,
    seq: AtomicU64,
}

unsafe extern "C" fn on_pw_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    err: *const c_char,
) {
    let shared = unsafe { &*(data as *const StreamShared) };
    if state == PW_STREAM_STATE_ERROR {
        let msg = if err.is_null() {
            "PipeWire stream entered error state".to_string()
        } else {
            unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned()
        };
        if let Ok(mut g) = shared.error.lock() {
            *g = Some(msg);
        }
        shared.frame_ready.notify_all();
    }
}

unsafe extern "C" fn on_pw_param_changed(data: *mut c_void, id: u32, param: *const c_void) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    let shared = unsafe { &*(data as *const StreamShared) };
    let header = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), 8) };
    let Some(body_size) = read_u32_ne(header, 0) else {
        return;
    };
    let total = 8usize.saturating_add(body_size as usize);
    if total > 64 * 1024 {
        return;
    }
    let full = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), total) };
    let Some(fmt) = parse_spa_video_format_pod(full) else {
        return;
    };

    let stream_raw = shared.stream_ptr.load(Ordering::Acquire) as *mut c_void;
    if fmt.modifier_dont_fixate && !stream_raw.is_null() {
        // Mutter/KWin DONT_FIXATE modifier fixation handshake: pick a concrete
        // modifier (preferring LINEAR) and re-advertise EnumFormat without
        // DONT_FIXATE, plus a modifier-less fallback POD.
        let chosen = select_fixated_modifier(&fmt);
        let fixated_pod = build_video_fixated_format_pod(&fmt, chosen);
        let fallback_pod = build_video_enum_format_pod();
        let params = [fixated_pod.as_ptr(), fallback_pod.as_ptr()];
        unsafe {
            (shared.lib.pw_stream_update_params)(stream_raw, params.as_ptr(), params.len() as u32);
        }
        return;
    }

    let allow_dmabuf = shared.allow_dmabuf.load(Ordering::Acquire) && fmt.modifier.is_some();
    if let Ok(mut g) = shared.negotiated.lock() {
        *g = Some(fmt);
    }

    if !stream_raw.is_null() {
        let buffers_pod = build_buffers_param_pod(allow_dmabuf);
        let params = [buffers_pod.as_ptr()];
        unsafe {
            (shared.lib.pw_stream_update_params)(stream_raw, params.as_ptr(), params.len() as u32);
        }
    }
}

unsafe extern "C" fn on_pw_process(data: *mut c_void) {
    let shared = unsafe { &*(data as *const StreamShared) };
    let stream_raw = shared.stream_ptr.load(Ordering::Acquire) as *mut c_void;
    if stream_raw.is_null() || shared.stopped.load(Ordering::Relaxed) {
        return;
    }

    let pw_buf = unsafe { (shared.lib.pw_stream_dequeue_buffer)(stream_raw) };
    if pw_buf.is_null() {
        return;
    }

    let negotiated = shared.negotiated.lock().ok().and_then(|g| g.clone());
    if let Some(fmt) = negotiated {
        let spa_buf = unsafe { (*pw_buf).buffer };
        if !spa_buf.is_null() && unsafe { (*spa_buf).n_datas } > 0 {
            let spa_data = unsafe { &*(*spa_buf).datas };
            let (chunk_off, chunk_size, chunk_stride, chunk_corrupted) =
                if !spa_data.chunk.is_null() {
                    let c = unsafe { &*spa_data.chunk };
                    (
                        c.offset as usize,
                        c.size as usize,
                        c.stride.max(0) as u32,
                        (c.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0,
                    )
                } else {
                    (0, spa_data.maxsize as usize, fmt.width * 4, false)
                };

            if !chunk_corrupted {
                let stride = if chunk_stride > 0 {
                    chunk_stride
                } else {
                    fmt.width * 4
                };
                let needed = (stride as usize).saturating_mul(fmt.height as usize);

                let maybe_frame_data = if spa_data.data_type == SPA_DATA_DMA_BUF
                    && spa_data.fd >= 0
                {
                    // Duplicate the DMA-BUF fd with CLOEXEC before re-queuing
                    // the PipeWire buffer so the fd stays valid independently
                    // of PipeWire's buffer pool lifecycle.
                    let dup_fd =
                        unsafe { libc::fcntl(spa_data.fd as c_int, libc::F_DUPFD_CLOEXEC, 0) };
                    if dup_fd >= 0 {
                        let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
                        let offset = spa_data.mapoffset.saturating_add(chunk_off as u32);
                        let modifier = fmt.modifier.unwrap_or(DRM_FORMAT_MOD_LINEAR);
                        Some(PipeWireFrameData::DmaBuf(PipeWireDmaBuf {
                            fd: Arc::new(owned),
                            offset,
                            stride,
                            modifier,
                            fourcc: fmt.format.to_drm_fourcc(),
                        }))
                    } else {
                        None
                    }
                } else {
                    let copy_len = chunk_size.max(needed).min(spa_data.maxsize as usize);
                    if !spa_data.data.is_null() && copy_len >= needed && needed > 0 {
                        let off = chunk_off.min(spa_data.maxsize as usize);
                        let avail = (spa_data.maxsize as usize).saturating_sub(off);
                        if avail >= needed {
                            Some(PipeWireFrameData::Pixels(
                                unsafe {
                                    std::slice::from_raw_parts(
                                        spa_data.data.cast::<u8>().add(off),
                                        needed,
                                    )
                                }
                                .to_vec(),
                            ))
                        } else {
                            None
                        }
                    } else if spa_data.data_type == SPA_DATA_MEM_FD
                        && spa_data.fd >= 0
                        && needed > 0
                    {
                        let map_len =
                            (spa_data.mapoffset as usize).saturating_add(spa_data.maxsize as usize);
                        let ptr = unsafe {
                            libc::mmap(
                                ptr::null_mut(),
                                map_len,
                                libc::PROT_READ,
                                libc::MAP_SHARED,
                                spa_data.fd as c_int,
                                0,
                            )
                        };
                        if !ptr.is_null() && ptr != libc::MAP_FAILED {
                            let off = (spa_data.mapoffset as usize).saturating_add(chunk_off);
                            let out = if off + needed <= map_len {
                                Some(PipeWireFrameData::Pixels(
                                    unsafe {
                                        std::slice::from_raw_parts(
                                            ptr.cast::<u8>().add(off),
                                            needed,
                                        )
                                    }
                                    .to_vec(),
                                ))
                            } else {
                                None
                            };
                            unsafe { libc::munmap(ptr, map_len) };
                            out
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };

                if let Some(frame_data) = maybe_frame_data {
                    let seq = shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Ok(mut guard) = shared.latest.lock() {
                        *guard = Some(PipeWireFrame {
                            data: frame_data,
                            width: fmt.width,
                            height: fmt.height,
                            stride,
                            format: fmt.format,
                            seq,
                        });
                    }
                    shared.frame_ready.notify_all();
                }
            }
        }
    }

    unsafe {
        (shared.lib.pw_stream_queue_buffer)(stream_raw, pw_buf);
    }
}

/// Live PipeWire video capture stream (e.g. from XDG Desktop Portal ScreenCast).
pub struct PipeWireVideoStream {
    lib: &'static PipeWireLib,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    shared: Arc<StreamShared>,
    last_seq: u64,
}

unsafe impl Send for PipeWireVideoStream {}

impl PipeWireVideoStream {
    /// Connect to a PipeWire remote `fd` (takes ownership of `pipewire_fd`) and
    /// stream video from `node_id`, preferring zero-copy DMA-BUF when supported.
    pub fn connect(pipewire_fd: RawFd, node_id: u32) -> Result<Self, String> {
        Self::connect_with_dmabuf(pipewire_fd, node_id, true)
    }

    /// Connect to a PipeWire remote `fd` (takes ownership of `pipewire_fd`) and
    /// stream video from `node_id`. When `allow_dmabuf` is `true`, advertises
    /// a DMA-BUF modifier format POD alongside a MemFd/MemPtr fallback POD.
    pub fn connect_with_dmabuf(
        pipewire_fd: RawFd,
        node_id: u32,
        allow_dmabuf: bool,
    ) -> Result<Self, String> {
        let lib = PipeWireLib::load()?;
        let shared = Arc::new(StreamShared {
            lib,
            stream_ptr: AtomicU64::new(0),
            allow_dmabuf: AtomicBool::new(allow_dmabuf),
            negotiated: Mutex::new(None),
            latest: Mutex::new(None),
            frame_ready: Condvar::new(),
            error: Mutex::new(None),
            stopped: AtomicBool::new(false),
            seq: AtomicU64::new(0),
        });

        let loop_name = CString::new("anchor-pw-capture").unwrap();
        let thread_loop = unsafe { (lib.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            unsafe { libc::close(pipewire_fd) };
            return Err("pw_thread_loop_new failed".into());
        }

        let pw_loop = unsafe { (lib.pw_thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (lib.pw_context_new)(pw_loop, ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe {
                libc::close(pipewire_fd);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_context_new failed".into());
        }

        let core = unsafe { (lib.pw_context_connect_fd)(context, pipewire_fd, ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_context_connect_fd failed".into());
        }

        // Pass node_id solely via pw_stream_connect's target_id (never target.object)
        // and set node.dont-reconnect=true so WirePlumber does not reroute to default Video/Source.
        let props_str = CString::new(
            "media.type=Video media.category=Capture media.role=Screen node.dont-reconnect=true",
        )
        .unwrap();
        let props = unsafe { (lib.pw_properties_new_string)(props_str.as_ptr()) };
        let stream_name = CString::new("anchor-screen-capture").unwrap();
        let stream = unsafe { (lib.pw_stream_new)(core, stream_name.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_stream_new failed".into());
        }
        shared.stream_ptr.store(stream as u64, Ordering::Release);

        let mut hook = Box::new(SpaHook::default());
        let events = Box::new(PwStreamEvents {
            version: PW_VERSION_STREAM_EVENTS,
            destroy: None,
            state_changed: Some(on_pw_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: Some(on_pw_param_changed),
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_pw_process),
            drained: None,
            command: None,
            trigger_done: None,
        });

        let user_data = Arc::as_ptr(&shared) as *mut c_void;
        unsafe {
            (lib.pw_stream_add_listener)(stream, hook.as_mut(), events.as_ref(), user_data);
        }

        let dmabuf_pod = allow_dmabuf.then(build_video_enum_format_dmabuf_pod);
        let fallback_pod = build_video_enum_format_pod();
        let mut params = Vec::with_capacity(2);
        if let Some(pod) = dmabuf_pod.as_ref() {
            params.push(pod.as_ptr());
        }
        params.push(fallback_pod.as_ptr());
        let target = if node_id > 0 { node_id } else { PW_ID_ANY };
        let connect_rc = unsafe {
            (lib.pw_stream_connect)(
                stream,
                SPA_DIRECTION_INPUT,
                target,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                params.as_ptr(),
                params.len() as u32,
            )
        };
        if connect_rc < 0 {
            unsafe {
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!("pw_stream_connect failed (rc={connect_rc})"));
        }

        let start_rc = unsafe { (lib.pw_thread_loop_start)(thread_loop) };
        if start_rc < 0 {
            unsafe {
                (lib.pw_stream_disconnect)(stream);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!("pw_thread_loop_start failed (rc={start_rc})"));
        }

        Ok(Self {
            lib,
            thread_loop,
            context,
            core,
            stream,
            _hook: hook,
            _events: events,
            shared,
            last_seq: 0,
        })
    }

    /// Renegotiate the active PipeWire stream to CPU-readable `MemFd`/`MemPtr`
    /// buffers at runtime (e.g. when VA-API DMA-BUF import is unavailable).
    pub fn prefer_cpu(&mut self) -> Result<(), String> {
        self.shared.allow_dmabuf.store(false, Ordering::Release);
        if let Ok(mut guard) = self.shared.latest.lock()
            && matches!(
                guard.as_ref().map(|f| &f.data),
                Some(PipeWireFrameData::DmaBuf(_))
            )
        {
            *guard = None;
        }
        let fallback_pod = build_video_enum_format_pod();
        let buffers_pod = build_buffers_param_pod(false);
        let params = [fallback_pod.as_ptr(), buffers_pod.as_ptr()];
        let rc = unsafe {
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            let rc = (self.lib.pw_stream_update_params)(
                self.stream,
                params.as_ptr(),
                params.len() as u32,
            );
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
            rc
        };
        if rc < 0 {
            Err(format!("pw_stream_update_params failed (rc={rc})"))
        } else {
            Ok(())
        }
    }

    /// Wait up to `timeout` for the next frame; on idle screens re-emits the
    /// last received frame so encoders do not stall.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<PipeWireFrame, String> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .shared
            .latest
            .lock()
            .map_err(|_| "PipeWire frame mutex poisoned")?;

        loop {
            if let Some(err) = self.shared.error.lock().ok().and_then(|g| g.clone()) {
                return Err(err);
            }
            if let Some(frame) = guard.as_ref()
                && frame.seq > self.last_seq
            {
                self.last_seq = frame.seq;
                return Ok(frame.clone());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Some(frame) = guard.as_ref() {
                    return Ok(frame.clone());
                }
                return Err("timed out waiting for first PipeWire video frame".into());
            }
            let (new_guard, _) = self
                .shared
                .frame_ready
                .wait_timeout(guard, remaining)
                .map_err(|_| "PipeWire condvar poisoned")?;
            guard = new_guard;
        }
    }
}

impl Drop for PipeWireVideoStream {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.frame_ready.notify_all();
        unsafe {
            (self.lib.pw_thread_loop_stop)(self.thread_loop);
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            (self.lib.pw_stream_disconnect)(self.stream);
            (self.lib.pw_stream_destroy)(self.stream);
            (self.lib.pw_core_disconnect)(self.core);
            (self.lib.pw_context_destroy)(self.context);
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
            (self.lib.pw_thread_loop_destroy)(self.thread_loop);
        }
    }
}

// ── PipeWireCameraSink ──────────────────────────────────────────────────────

/// Unprivileged PipeWire `Video/Source` virtual camera ("Anchor Camera").
pub struct PipeWireCameraSink {
    lib: &'static PipeWireLib,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    width: u32,
}

unsafe impl Send for PipeWireCameraSink {}

impl PipeWireCameraSink {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let lib = PipeWireLib::load()?;
        let loop_name = CString::new("anchor-pw-camera").unwrap();
        let thread_loop = unsafe { (lib.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            return Err("pw_thread_loop_new failed for virtual camera".into());
        }

        let pw_loop = unsafe { (lib.pw_thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (lib.pw_context_new)(pw_loop, ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe { (lib.pw_thread_loop_destroy)(thread_loop) };
            return Err("pw_context_new failed for virtual camera".into());
        }

        let core = unsafe { (lib.pw_context_connect)(context, ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("could not connect to PipeWire daemon for virtual camera".into());
        }

        let props_str = CString::new(
            "media.type=Video media.category=Source media.role=Camera media.class=Video/Source node.name=anchor_camera node.description=\"Anchor Camera\"",
        )
        .unwrap();
        let props = unsafe { (lib.pw_properties_new_string)(props_str.as_ptr()) };
        let stream_name = CString::new("Anchor Camera").unwrap();
        let stream = unsafe { (lib.pw_stream_new)(core, stream_name.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_stream_new failed for virtual camera".into());
        }

        let format_pod = build_i420_camera_format_pod(width, height);
        let params = [format_pod.as_ptr()];
        let connect_rc = unsafe {
            (lib.pw_stream_connect)(
                stream,
                SPA_DIRECTION_OUTPUT,
                PW_ID_ANY,
                PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_DRIVER,
                params.as_ptr(),
                params.len() as u32,
            )
        };
        if connect_rc < 0 {
            unsafe {
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_stream_connect failed for virtual camera (rc={connect_rc})"
            ));
        }

        let start_rc = unsafe { (lib.pw_thread_loop_start)(thread_loop) };
        if start_rc < 0 {
            unsafe {
                (lib.pw_stream_disconnect)(stream);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_thread_loop_start failed for virtual camera (rc={start_rc})"
            ));
        }

        Ok(Self {
            lib,
            thread_loop,
            context,
            core,
            stream,
            width,
        })
    }

    /// Push one planar I420 (YUV420P) frame into the PipeWire camera stream.
    pub fn push_i420_frame(&self, frame: &[u8]) {
        unsafe {
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            let pw_buf = (self.lib.pw_stream_dequeue_buffer)(self.stream);
            if !pw_buf.is_null() {
                let spa_buf = (*pw_buf).buffer;
                if !spa_buf.is_null() && (*spa_buf).n_datas > 0 {
                    let data = &mut *(*spa_buf).datas;
                    if !data.data.is_null() && (data.maxsize as usize) >= frame.len() {
                        ptr::copy_nonoverlapping(
                            frame.as_ptr(),
                            data.data.cast::<u8>(),
                            frame.len(),
                        );
                        if !data.chunk.is_null() {
                            let chunk = &mut *data.chunk;
                            chunk.offset = 0;
                            chunk.size = frame.len() as u32;
                            chunk.stride = self.width as i32;
                            chunk.flags = 0;
                        }
                    }
                }
                (self.lib.pw_stream_queue_buffer)(self.stream, pw_buf);
            }
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
        }
    }
}

impl Drop for PipeWireCameraSink {
    fn drop(&mut self) {
        unsafe {
            (self.lib.pw_thread_loop_stop)(self.thread_loop);
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            (self.lib.pw_stream_disconnect)(self.stream);
            (self.lib.pw_stream_destroy)(self.stream);
            (self.lib.pw_core_disconnect)(self.core);
            (self.lib.pw_context_destroy)(self.context);
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
            (self.lib.pw_thread_loop_destroy)(self.thread_loop);
        }
    }
}

// ── Audio jitter ring buffer ────────────────────────────────────────────────

struct AudioRingBuffer {
    buf: Vec<u8>,
    read_pos: usize,
    write_pos: usize,
    len: usize,
    frame_bytes: usize,
}

impl AudioRingBuffer {
    fn new(capacity: usize, frame_bytes: usize) -> Self {
        let frame_bytes = frame_bytes.max(1);
        let aligned_cap = (capacity / frame_bytes).max(1) * frame_bytes;
        Self {
            buf: vec![0u8; aligned_cap],
            read_pos: 0,
            write_pos: 0,
            len: 0,
            frame_bytes,
        }
    }

    #[cfg(test)]
    fn capacity(&self) -> usize {
        self.buf.len()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() || self.buf.is_empty() {
            return;
        }
        let cap = self.buf.len();
        let src = if data.len() >= cap {
            // Keep the most recent capacity bytes, aligned to a frame boundary.
            let tail = &data[data.len() - cap..];
            self.read_pos = 0;
            self.write_pos = 0;
            self.len = 0;
            tail
        } else {
            let overflow = (self.len + data.len()).saturating_sub(cap);
            if overflow > 0 {
                let aligned_drop = overflow
                    .div_ceil(self.frame_bytes)
                    .saturating_mul(self.frame_bytes)
                    .min(self.len);
                self.read_pos = (self.read_pos + aligned_drop) % cap;
                self.len -= aligned_drop;
            }
            data
        };

        let first = src.len().min(cap - self.write_pos);
        self.buf[self.write_pos..self.write_pos + first].copy_from_slice(&src[..first]);
        let rem = src.len() - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&src[first..]);
        }
        self.write_pos = (self.write_pos + src.len()) % cap;
        self.len += src.len();
    }

    /// Drain up to `out.len()` bytes into `out`, filling any underrun tail with
    /// silence (`0u8`). Returns the number of real PCM bytes drained.
    fn drain(&mut self, out: &mut [u8]) -> usize {
        let cap = self.buf.len();
        let to_read = out.len().min(self.len);
        if to_read > 0 {
            let first = to_read.min(cap - self.read_pos);
            out[..first].copy_from_slice(&self.buf[self.read_pos..self.read_pos + first]);
            let rem = to_read - first;
            if rem > 0 {
                out[first..to_read].copy_from_slice(&self.buf[..rem]);
            }
            self.read_pos = (self.read_pos + to_read) % cap;
            self.len -= to_read;
        }
        if to_read < out.len() {
            out[to_read..].fill(0);
        }
        to_read
    }
}

// ── PipeWireAudioSink (Virtual Microphone) ──────────────────────────────────

struct AudioSinkShared {
    lib: &'static PipeWireLib,
    stream_ptr: AtomicU64,
    config: AudioConfig,
    ring: Mutex<AudioRingBuffer>,
    stopped: AtomicBool,
}

unsafe extern "C" fn on_pw_audio_sink_process(data: *mut c_void) {
    let shared = unsafe { &*(data as *const AudioSinkShared) };
    let stream_raw = shared.stream_ptr.load(Ordering::Acquire) as *mut c_void;
    if stream_raw.is_null() || shared.stopped.load(Ordering::Relaxed) {
        return;
    }

    let pw_buf = unsafe { (shared.lib.pw_stream_dequeue_buffer)(stream_raw) };
    if pw_buf.is_null() {
        return;
    }

    let spa_buf = unsafe { (*pw_buf).buffer };
    if !spa_buf.is_null() && unsafe { (*spa_buf).n_datas } > 0 {
        let spa_data = unsafe { &mut *(*spa_buf).datas };
        let frame_bytes = shared.config.bytes_per_frame().max(1);
        let max_frames = (spa_data.maxsize as usize) / frame_bytes;
        let requested_frames = unsafe { (*pw_buf).requested } as usize;
        let default_frames = ((shared.config.sample_rate as usize) / 50).max(1); // 20ms quantum
        let frames = if requested_frames > 0 {
            requested_frames.min(max_frames)
        } else {
            default_frames.min(max_frames)
        };
        let byte_len = frames * frame_bytes;

        if !spa_data.data.is_null() && byte_len > 0 {
            let dst = unsafe { std::slice::from_raw_parts_mut(spa_data.data.cast::<u8>(), byte_len) };
            if let Ok(mut ring) = shared.ring.lock() {
                ring.drain(dst);
            } else {
                dst.fill(0);
            }
            if !spa_data.chunk.is_null() {
                let chunk = unsafe { &mut *spa_data.chunk };
                chunk.offset = 0;
                chunk.size = byte_len as u32;
                chunk.stride = frame_bytes as i32;
                chunk.flags = 0;
            }
            unsafe {
                (*pw_buf).size = frames as u64;
            }
        }
    }

    unsafe {
        (shared.lib.pw_stream_queue_buffer)(stream_raw, pw_buf);
    }
}

/// Unprivileged PipeWire `Audio/Source` virtual microphone ("Anchor Microphone").
pub struct PipeWireAudioSink {
    lib: &'static PipeWireLib,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    shared: Arc<AudioSinkShared>,
}

unsafe impl Send for PipeWireAudioSink {}
unsafe impl Sync for PipeWireAudioSink {}

impl PipeWireAudioSink {
    /// Create a new virtual microphone source with the given PCM `config`.
    pub fn new(config: AudioConfig) -> Result<Self, String> {
        if config.sample_rate == 0 || config.channels == 0 {
            return Err("invalid audio config: sample_rate and channels must be > 0".into());
        }
        let lib = PipeWireLib::load()?;
        // ~200ms bounded jitter buffer.
        let frame_bytes = config.bytes_per_frame().max(1);
        let ring_cap = ((config.sample_rate as usize) / 5).max(256) * frame_bytes;
        let shared = Arc::new(AudioSinkShared {
            lib,
            stream_ptr: AtomicU64::new(0),
            config,
            ring: Mutex::new(AudioRingBuffer::new(ring_cap, frame_bytes)),
            stopped: AtomicBool::new(false),
        });

        let loop_name = CString::new("anchor-pw-mic").unwrap();
        let thread_loop = unsafe { (lib.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            return Err("pw_thread_loop_new failed for virtual microphone".into());
        }

        let pw_loop = unsafe { (lib.pw_thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (lib.pw_context_new)(pw_loop, ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe { (lib.pw_thread_loop_destroy)(thread_loop) };
            return Err("pw_context_new failed for virtual microphone".into());
        }

        let core = unsafe { (lib.pw_context_connect)(context, ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("could not connect to PipeWire daemon for virtual microphone".into());
        }

        let props_str = CString::new(format!(
            "media.type=Audio media.category=Source media.role=Communication media.class=Audio/Source node.name=anchor_mic node.description=\"Anchor Microphone\" audio.rate={} audio.channels={}",
            config.sample_rate, config.channels
        ))
        .unwrap();
        let props = unsafe { (lib.pw_properties_new_string)(props_str.as_ptr()) };
        let stream_name = CString::new("Anchor Microphone").unwrap();
        let stream = unsafe { (lib.pw_stream_new)(core, stream_name.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_stream_new failed for virtual microphone".into());
        }
        shared.stream_ptr.store(stream as u64, Ordering::Release);

        let mut hook = Box::new(SpaHook::default());
        let events = Box::new(PwStreamEvents {
            version: PW_VERSION_STREAM_EVENTS,
            destroy: None,
            state_changed: None,
            control_info: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_pw_audio_sink_process),
            drained: None,
            command: None,
            trigger_done: None,
        });

        let user_data = Arc::as_ptr(&shared) as *mut c_void;
        unsafe {
            (lib.pw_stream_add_listener)(stream, hook.as_mut(), events.as_ref(), user_data);
        }

        let format_pod = build_audio_format_pod(config);
        let params = [format_pod.as_ptr()];
        let connect_rc = unsafe {
            (lib.pw_stream_connect)(
                stream,
                SPA_DIRECTION_OUTPUT,
                PW_ID_ANY,
                PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_DRIVER,
                params.as_ptr(),
                params.len() as u32,
            )
        };
        if connect_rc < 0 {
            unsafe {
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_stream_connect failed for virtual microphone (rc={connect_rc})"
            ));
        }

        let start_rc = unsafe { (lib.pw_thread_loop_start)(thread_loop) };
        if start_rc < 0 {
            unsafe {
                (lib.pw_stream_disconnect)(stream);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_thread_loop_start failed for virtual microphone (rc={start_rc})"
            ));
        }

        Ok(Self {
            lib,
            thread_loop,
            context,
            core,
            stream,
            _hook: hook,
            _events: events,
            shared,
        })
    }

    /// Push raw PCM samples matching this sink's [`AudioConfig`] into the jitter buffer.
    pub fn push_pcm(&self, pcm: &[u8]) {
        if let Ok(mut ring) = self.shared.ring.lock() {
            ring.push(pcm);
        }
    }

    /// Return the configured audio format.
    pub fn config(&self) -> AudioConfig {
        self.shared.config
    }
}

impl Drop for PipeWireAudioSink {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        unsafe {
            (self.lib.pw_thread_loop_stop)(self.thread_loop);
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            (self.lib.pw_stream_disconnect)(self.stream);
            (self.lib.pw_stream_destroy)(self.stream);
            (self.lib.pw_core_disconnect)(self.core);
            (self.lib.pw_context_destroy)(self.context);
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
            (self.lib.pw_thread_loop_destroy)(self.thread_loop);
        }
    }
}

// ── PipeWireAudioCapture (Desktop Audio Monitor Loopback) ───────────────────

const MAX_CAPTURE_CHUNKS: usize = 32;

struct AudioCaptureShared {
    lib: &'static PipeWireLib,
    stream_ptr: AtomicU64,
    negotiated: Mutex<AudioConfig>,
    queue: Mutex<VecDeque<PipeWireAudioChunk>>,
    chunk_ready: Condvar,
    error: Mutex<Option<String>>,
    stopped: AtomicBool,
    seq: AtomicU64,
}

unsafe extern "C" fn on_pw_audio_capture_state_changed(
    data: *mut c_void,
    _old: c_int,
    state: c_int,
    err: *const c_char,
) {
    let shared = unsafe { &*(data as *const AudioCaptureShared) };
    if state == PW_STREAM_STATE_ERROR {
        let msg = if err.is_null() {
            "PipeWire audio capture stream entered error state".to_string()
        } else {
            unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned()
        };
        if let Ok(mut g) = shared.error.lock() {
            *g = Some(msg);
        }
        shared.chunk_ready.notify_all();
    }
}

unsafe extern "C" fn on_pw_audio_capture_param_changed(
    data: *mut c_void,
    id: u32,
    param: *const c_void,
) {
    if id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    let shared = unsafe { &*(data as *const AudioCaptureShared) };
    let header = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), 8) };
    let Some(body_size) = read_u32_ne(header, 0) else {
        return;
    };
    let total = 8usize.saturating_add(body_size as usize);
    if total > 64 * 1024 {
        return;
    }
    let full = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), total) };
    if let Some(cfg) = parse_spa_audio_format_pod(full)
        && let Ok(mut g) = shared.negotiated.lock()
    {
        *g = cfg;
    }
}

unsafe extern "C" fn on_pw_audio_capture_process(data: *mut c_void) {
    let shared = unsafe { &*(data as *const AudioCaptureShared) };
    let stream_raw = shared.stream_ptr.load(Ordering::Acquire) as *mut c_void;
    if stream_raw.is_null() || shared.stopped.load(Ordering::Relaxed) {
        return;
    }

    let pw_buf = unsafe { (shared.lib.pw_stream_dequeue_buffer)(stream_raw) };
    if pw_buf.is_null() {
        return;
    }

    let spa_buf = unsafe { (*pw_buf).buffer };
    if !spa_buf.is_null() && unsafe { (*spa_buf).n_datas } > 0 {
        let spa_data = unsafe { &*(*spa_buf).datas };
        let (chunk_off, chunk_size) = if !spa_data.chunk.is_null() {
            let c = unsafe { &*spa_data.chunk };
            (c.offset as usize, c.size as usize)
        } else {
            (0, spa_data.maxsize as usize)
        };
        if !spa_data.data.is_null() && chunk_size > 0 {
            let off = chunk_off.min(spa_data.maxsize as usize);
            let avail = (spa_data.maxsize as usize).saturating_sub(off);
            let copy_len = chunk_size.min(avail);
            if copy_len > 0 {
                let pcm = unsafe {
                    std::slice::from_raw_parts(spa_data.data.cast::<u8>().add(off), copy_len)
                }
                .to_vec();
                let cfg = shared
                    .negotiated
                    .lock()
                    .map(|g| *g)
                    .unwrap_or(AudioConfig {
                        format: AudioSampleFormat::S16Le,
                        sample_rate: 48_000,
                        channels: 2,
                    });
                let seq = shared.seq.fetch_add(1, Ordering::Relaxed) + 1;
                if let Ok(mut q) = shared.queue.lock() {
                    if q.len() >= MAX_CAPTURE_CHUNKS {
                        q.pop_front();
                    }
                    q.push_back(PipeWireAudioChunk {
                        data: pcm,
                        format: cfg.format,
                        sample_rate: cfg.sample_rate,
                        channels: cfg.channels,
                        seq,
                    });
                }
                shared.chunk_ready.notify_all();
            }
        }
    }

    unsafe {
        (shared.lib.pw_stream_queue_buffer)(stream_raw, pw_buf);
    }
}

/// PipeWire desktop audio monitor loopback capture stream (`stream.capture.sink=true`).
pub struct PipeWireAudioCapture {
    lib: &'static PipeWireLib,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    shared: Arc<AudioCaptureShared>,
}

unsafe impl Send for PipeWireAudioCapture {}

impl PipeWireAudioCapture {
    /// Capture desktop audio output (default sink monitor, or a specific `target_node`).
    pub fn new(config: AudioConfig, target_node: Option<&str>) -> Result<Self, String> {
        if config.sample_rate == 0 || config.channels == 0 {
            return Err("invalid audio config: sample_rate and channels must be > 0".into());
        }
        let lib = PipeWireLib::load()?;
        let shared = Arc::new(AudioCaptureShared {
            lib,
            stream_ptr: AtomicU64::new(0),
            negotiated: Mutex::new(config),
            queue: Mutex::new(VecDeque::with_capacity(MAX_CAPTURE_CHUNKS)),
            chunk_ready: Condvar::new(),
            error: Mutex::new(None),
            stopped: AtomicBool::new(false),
            seq: AtomicU64::new(0),
        });

        let loop_name = CString::new("anchor-pw-audio-cap").unwrap();
        let thread_loop = unsafe { (lib.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            return Err("pw_thread_loop_new failed for audio capture".into());
        }

        let pw_loop = unsafe { (lib.pw_thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (lib.pw_context_new)(pw_loop, ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe { (lib.pw_thread_loop_destroy)(thread_loop) };
            return Err("pw_context_new failed for audio capture".into());
        }

        let core = unsafe { (lib.pw_context_connect)(context, ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("could not connect to PipeWire daemon for audio capture".into());
        }

        let mut props_string = format!(
            "media.type=Audio media.category=Capture media.role=Music stream.capture.sink=true node.name=anchor_audio_capture node.description=\"Anchor Audio Capture\" audio.rate={} audio.channels={}",
            config.sample_rate, config.channels
        );
        if let Some(target) = target_node.map(str::trim).filter(|s| !s.is_empty()) {
            let escaped = target.replace('\\', "\\\\").replace('"', "\\\"");
            props_string.push_str(&format!(" target.object=\"{escaped}\""));
        }
        let props_str = CString::new(props_string).map_err(|_| "invalid target_node string")?;
        let props = unsafe { (lib.pw_properties_new_string)(props_str.as_ptr()) };
        let stream_name = CString::new("Anchor Audio Capture").unwrap();
        let stream = unsafe { (lib.pw_stream_new)(core, stream_name.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err("pw_stream_new failed for audio capture".into());
        }
        shared.stream_ptr.store(stream as u64, Ordering::Release);

        let mut hook = Box::new(SpaHook::default());
        let events = Box::new(PwStreamEvents {
            version: PW_VERSION_STREAM_EVENTS,
            destroy: None,
            state_changed: Some(on_pw_audio_capture_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: Some(on_pw_audio_capture_param_changed),
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_pw_audio_capture_process),
            drained: None,
            command: None,
            trigger_done: None,
        });

        let user_data = Arc::as_ptr(&shared) as *mut c_void;
        unsafe {
            (lib.pw_stream_add_listener)(stream, hook.as_mut(), events.as_ref(), user_data);
        }

        let format_pod = build_audio_format_pod(config);
        let params = [format_pod.as_ptr()];
        let connect_rc = unsafe {
            (lib.pw_stream_connect)(
                stream,
                SPA_DIRECTION_INPUT,
                PW_ID_ANY,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                params.as_ptr(),
                params.len() as u32,
            )
        };
        if connect_rc < 0 {
            unsafe {
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_stream_connect failed for audio capture (rc={connect_rc})"
            ));
        }

        let start_rc = unsafe { (lib.pw_thread_loop_start)(thread_loop) };
        if start_rc < 0 {
            unsafe {
                (lib.pw_stream_disconnect)(stream);
                (lib.pw_stream_destroy)(stream);
                (lib.pw_core_disconnect)(core);
                (lib.pw_context_destroy)(context);
                (lib.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(format!(
                "pw_thread_loop_start failed for audio capture (rc={start_rc})"
            ));
        }

        Ok(Self {
            lib,
            thread_loop,
            context,
            core,
            stream,
            _hook: hook,
            _events: events,
            shared,
        })
    }

    /// Wait up to `timeout` for the next captured PCM audio chunk.
    pub fn next_chunk(&mut self, timeout: Duration) -> Result<PipeWireAudioChunk, String> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .shared
            .queue
            .lock()
            .map_err(|_| "PipeWire audio capture mutex poisoned")?;

        loop {
            if let Some(err) = self.shared.error.lock().ok().and_then(|g| g.clone()) {
                return Err(err);
            }
            if let Some(chunk) = guard.pop_front() {
                return Ok(chunk);
            }
            if self.shared.stopped.load(Ordering::Relaxed) {
                return Err("PipeWire audio capture stopped".into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for PipeWire audio chunk".into());
            }
            let (new_guard, _) = self
                .shared
                .chunk_ready
                .wait_timeout(guard, remaining)
                .map_err(|_| "PipeWire audio capture condvar poisoned")?;
            guard = new_guard;
        }
    }

    /// Return the currently negotiated (or configured) audio format.
    pub fn config(&self) -> AudioConfig {
        self.shared
            .negotiated
            .lock()
            .map(|g| *g)
            .unwrap_or(AudioConfig {
                format: AudioSampleFormat::S16Le,
                sample_rate: 48_000,
                channels: 2,
            })
    }
}

impl Drop for PipeWireAudioCapture {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.chunk_ready.notify_all();
        unsafe {
            (self.lib.pw_thread_loop_stop)(self.thread_loop);
            (self.lib.pw_thread_loop_lock)(self.thread_loop);
            (self.lib.pw_stream_disconnect)(self.stream);
            (self.lib.pw_stream_destroy)(self.stream);
            (self.lib.pw_core_disconnect)(self.core);
            (self.lib.pw_context_destroy)(self.context);
            (self.lib.pw_thread_loop_unlock)(self.thread_loop);
            (self.lib.pw_thread_loop_destroy)(self.thread_loop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_enum_format_pod_roundtrips() {
        let pod = build_video_enum_format_pod();
        assert!(pod.bytes.len().is_multiple_of(8));
        assert_eq!(read_u32_ne(&pod.bytes, 4), Some(SPA_TYPE_OBJECT));
        let parsed = parse_spa_video_format_pod(&pod.bytes).expect("enum format pod should parse");
        assert_eq!(
            parsed,
            NegotiatedVideoFormat {
                format: PixelFormat::Xrgb8888,
                width: 1920,
                height: 1080,
                modifier: None,
                modifier_dont_fixate: false,
                modifier_choices: Vec::new(),
            }
        );
    }

    #[test]
    fn dmabuf_unfixated_enum_format_pod_roundtrips() {
        let pod = build_video_enum_format_dmabuf_pod();
        assert!(pod.bytes.len().is_multiple_of(8));
        assert_eq!(read_u32_ne(&pod.bytes, 4), Some(SPA_TYPE_OBJECT));
        assert_eq!(read_u32_ne(&pod.bytes, 8), Some(SPA_TYPE_OBJECT_FORMAT));
        let parsed =
            parse_spa_video_format_pod(&pod.bytes).expect("unfixated dmabuf pod should parse");
        assert_eq!(parsed.format, PixelFormat::Xrgb8888);
        assert_eq!(parsed.width, 1920);
        assert_eq!(parsed.height, 1080);
        assert!(parsed.modifier_dont_fixate);
        assert_eq!(parsed.modifier, Some(DRM_FORMAT_MOD_LINEAR));
        assert_eq!(
            parsed.modifier_choices,
            vec![DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_MOD_INVALID]
        );
        assert_eq!(select_fixated_modifier(&parsed), DRM_FORMAT_MOD_LINEAR);
    }

    #[test]
    fn dmabuf_fixated_format_pod_roundtrips() {
        let unfixated = NegotiatedVideoFormat {
            format: PixelFormat::Argb8888,
            width: 3840,
            height: 2160,
            modifier: Some(DRM_FORMAT_MOD_INVALID),
            modifier_dont_fixate: true,
            modifier_choices: vec![DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR],
        };
        let chosen = select_fixated_modifier(&unfixated);
        assert_eq!(chosen, DRM_FORMAT_MOD_LINEAR);

        let pod = build_video_fixated_format_pod(&unfixated, chosen);
        assert!(pod.bytes.len().is_multiple_of(8));
        let parsed =
            parse_spa_video_format_pod(&pod.bytes).expect("fixated dmabuf pod should parse");
        assert_eq!(
            parsed,
            NegotiatedVideoFormat {
                format: PixelFormat::Argb8888,
                width: 3840,
                height: 2160,
                modifier: Some(DRM_FORMAT_MOD_LINEAR),
                modifier_dont_fixate: false,
                modifier_choices: vec![DRM_FORMAT_MOD_LINEAR],
            }
        );
    }

    #[test]
    fn buffers_param_pod_roundtrips_with_and_without_dmabuf() {
        let dmabuf_pod = build_buffers_param_pod(true);
        assert!(dmabuf_pod.bytes.len().is_multiple_of(8));
        let parsed_dma =
            parse_spa_buffers_param_pod(&dmabuf_pod.bytes).expect("dmabuf buffers pod should parse");
        assert_eq!(
            parsed_dma,
            ParsedBuffersParam {
                buffers: (4, 2, 8),
                blocks: 1,
                data_type_flags: (1 << SPA_DATA_DMA_BUF)
                    | (1 << SPA_DATA_MEM_FD)
                    | (1 << SPA_DATA_MEM_PTR),
            }
        );

        let cpu_pod = build_buffers_param_pod(false);
        assert!(cpu_pod.bytes.len().is_multiple_of(8));
        let parsed_cpu =
            parse_spa_buffers_param_pod(&cpu_pod.bytes).expect("cpu buffers pod should parse");
        assert_eq!(
            parsed_cpu,
            ParsedBuffersParam {
                buffers: (4, 2, 8),
                blocks: 1,
                data_type_flags: (1 << SPA_DATA_MEM_FD) | (1 << SPA_DATA_MEM_PTR),
            }
        );
    }

    #[test]
    fn concrete_negotiated_format_pod_parses() {
        let mut body = Vec::new();
        push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
        push_u32(&mut body, SPA_PARAM_FORMAT);
        push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
        push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
        push_prop_id(&mut body, SPA_FORMAT_VIDEO_FORMAT, SPA_VIDEO_FORMAT_RGBA);
        push_u32(&mut body, SPA_FORMAT_VIDEO_SIZE);
        push_u32(&mut body, 0);
        push_u32(&mut body, 8);
        push_u32(&mut body, SPA_TYPE_RECTANGLE);
        push_u32(&mut body, 2560);
        push_u32(&mut body, 1440);
        pad8(&mut body);
        let pod = wrap_object_pod(body);

        assert_eq!(
            parse_spa_video_format_pod(&pod.bytes),
            Some(NegotiatedVideoFormat {
                format: PixelFormat::Abgr8888,
                width: 2560,
                height: 1440,
                modifier: None,
                modifier_dont_fixate: false,
                modifier_choices: Vec::new(),
            })
        );
    }

    #[test]
    fn i420_camera_format_pod_is_aligned() {
        let pod = build_i420_camera_format_pod(1280, 720);
        assert!(pod.bytes.len().is_multiple_of(8));
        assert_eq!(read_u32_ne(&pod.bytes, 8), Some(SPA_TYPE_OBJECT_FORMAT));
    }

    #[test]
    fn dynamic_loader_works_if_pipewire_installed() {
        if let Ok(lib) = PipeWireLib::load() {
            assert!(!lib._handle.is_null());
        }
    }

    #[test]
    fn audio_format_pod_roundtrips_s16le_and_f32le() {
        for cfg in [
            AudioConfig {
                format: AudioSampleFormat::S16Le,
                sample_rate: 48_000,
                channels: 1,
            },
            AudioConfig {
                format: AudioSampleFormat::F32Le,
                sample_rate: 44_100,
                channels: 2,
            },
        ] {
            let pod = build_audio_format_pod(cfg);
            assert!(pod.bytes.len().is_multiple_of(8));
            assert_eq!(read_u32_ne(&pod.bytes, 4), Some(SPA_TYPE_OBJECT));
            assert_eq!(read_u32_ne(&pod.bytes, 8), Some(SPA_TYPE_OBJECT_FORMAT));
            assert_eq!(parse_spa_audio_format_pod(&pod.bytes), Some(cfg));
        }
    }

    #[test]
    fn audio_format_pod_choice_parses() {
        let mut body = Vec::new();
        push_u32(&mut body, SPA_TYPE_OBJECT_FORMAT);
        push_u32(&mut body, SPA_PARAM_FORMAT);
        push_prop_id(&mut body, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_AUDIO);
        push_prop_id(&mut body, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
        push_prop_choice_ids(
            &mut body,
            SPA_FORMAT_AUDIO_FORMAT,
            SPA_CHOICE_ENUM,
            &[SPA_AUDIO_FORMAT_S16_LE, SPA_AUDIO_FORMAT_F32_LE],
        );
        push_prop_int(&mut body, SPA_FORMAT_AUDIO_RATE, 48_000);
        push_prop_int(&mut body, SPA_FORMAT_AUDIO_CHANNELS, 2);
        let pod = wrap_object_pod(body);
        assert!(pod.bytes.len().is_multiple_of(8));
        assert_eq!(
            parse_spa_audio_format_pod(&pod.bytes),
            Some(AudioConfig {
                format: AudioSampleFormat::S16Le,
                sample_rate: 48_000,
                channels: 2,
            })
        );
    }

    #[test]
    fn ring_buffer_push_drain_and_underrun_silence() {
        let mut ring = AudioRingBuffer::new(16, 4);
        assert_eq!(ring.capacity(), 16);
        assert_eq!(ring.len(), 0);

        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(ring.len(), 8);

        let mut out = [0xAAu8; 12];
        let drained = ring.drain(&mut out);
        assert_eq!(drained, 8);
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0]);
        assert_eq!(ring.len(), 0);

        // Complete underrun fills all silence.
        out.fill(0xFF);
        assert_eq!(ring.drain(&mut out), 0);
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn ring_buffer_wraparound_and_frame_aligned_overflow() {
        let mut ring = AudioRingBuffer::new(12, 4);
        ring.push(&[1, 1, 1, 1, 2, 2, 2, 2]);
        let mut out = [0u8; 4];
        assert_eq!(ring.drain(&mut out), 4);
        assert_eq!(out, [1, 1, 1, 1]);

        // Push 12 bytes while 4 are still buffered -> drops oldest 4-byte frame.
        ring.push(&[3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5]);
        assert_eq!(ring.len(), 12);
        let mut full = [0u8; 12];
        assert_eq!(ring.drain(&mut full), 12);
        assert_eq!(full, [3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5]);
    }
}
