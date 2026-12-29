//! GStreamer 1.x ABI, used exclusively inside the capture process. No plugin
//! code or library dependencies enter the desktop/portal process.
use super::{Failure, Plane, size};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    io::{self, Write},
    ptr::null_mut,
    time::Instant,
};

type Ptr = *mut c_void;
type Str = *const c_char;

fn library(name: &CStr) -> Result<Ptr, Failure> {
    // Keep the handles for the life of this process. GStreamer registers
    // global types and can leave plugin threads running after GST_STATE_NULL.
    let h = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if h.is_null() {
        Err(Failure::Runtime)
    } else {
        Ok(h)
    }
}

// SAFETY: all signatures below are from the GStreamer 1.x C ABI. Opaque
// pointers are only passed back to their corresponding library functions.
macro_rules! api {
    ($($lib:ident = $name:literal { $($symbol:ident : fn($($arg:ty),*) $(-> $ret:ty)?;)* })*) => {
        struct Api {
            $($( $symbol: unsafe extern "C" fn($($arg),*) $(-> $ret)?, )*)*
        }
        impl Api {
            fn load() -> Result<Self, Failure> {
                $(let $lib = library($name)?;)*
                unsafe {
                    Ok(Self {
                        $($( $symbol: {
                            let ptr = libc::dlsym($lib, concat!(stringify!($symbol), "\0").as_ptr().cast());
                            if ptr.is_null() { return Err(Failure::Runtime); }
                            std::mem::transmute::<Ptr, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(ptr)
                        }, )*)*
                    })
                }
            }
        }
    };
}

api! {
    core = c"libgstreamer-1.0.so.0" {
        gst_init_check: fn(Ptr, Ptr, Ptr) -> i32;
        gst_parse_launch: fn(Str, *mut Ptr) -> Ptr;
        gst_parse_error_quark: fn() -> u32;
        gst_core_error_quark: fn() -> u32;
        gst_stream_error_quark: fn() -> u32;
        g_error_matches: fn(Ptr, u32, i32) -> i32;
        g_error_free: fn(Ptr);
        gst_bin_get_by_name: fn(Ptr, Str) -> Ptr;
        gst_element_set_state: fn(Ptr, i32) -> i32;
        gst_element_get_current_running_time: fn(Ptr) -> u64;
        gst_element_get_bus: fn(Ptr) -> Ptr;
        gst_bus_pop_filtered: fn(Ptr, u32) -> Ptr;
        gst_message_parse_error: fn(Ptr, *mut Ptr, Ptr);
        gst_message_parse_error_details: fn(Ptr, *mut Ptr);
        gst_sample_get_buffer: fn(Ptr) -> Ptr;
        gst_sample_get_caps: fn(Ptr) -> Ptr;
        gst_sample_get_segment: fn(Ptr) -> Ptr;
        gst_segment_to_running_time: fn(Ptr, i32, u64) -> u64;
        gst_caps_get_structure: fn(Ptr, u32) -> Ptr;
        gst_structure_has_name: fn(Ptr, Str) -> i32;
        gst_structure_get_int: fn(Ptr, Str, *mut i32) -> i32;
        gst_structure_get_string: fn(Ptr, Str) -> Str;
        gst_buffer_get_size: fn(Ptr) -> usize;
        gst_buffer_get_flags: fn(Ptr) -> u32;
        gst_buffer_map: fn(Ptr, *mut MapInfo, i32) -> i32;
        gst_buffer_unmap: fn(Ptr, *mut MapInfo);
        gst_mini_object_unref: fn(Ptr);
        gst_object_unref: fn(Ptr);
    }
    app = c"libgstapp-1.0.so.0" {
        gst_app_sink_try_pull_sample: fn(Ptr, u64) -> Ptr;
        gst_app_sink_is_eos: fn(Ptr) -> i32;
    }
    video = c"libgstvideo-1.0.so.0" {
        gst_buffer_get_video_meta: fn(Ptr) -> Ptr;
        gst_video_format_from_string: fn(Str) -> i32;
        gst_video_meta_map: fn(Ptr, u32, *mut MapInfo, *mut Ptr, *mut i32, i32) -> i32;
        gst_video_meta_unmap: fn(Ptr, u32, *mut MapInfo) -> i32;
    }
}

// Public struct prefixes used by the GST_BUFFER_PTS macro and GstVideoMeta.
// Keep native pointer alignment (GType and gsize are pointer-sized).
#[repr(C)]
struct MiniObject {
    gtype: usize,
    refcount: i32,
    lockstate: i32,
    flags: u32,
    callbacks: [Ptr; 3],
    private_uint: u32,
    private_ptr: Ptr,
}

#[repr(C)]
struct Buffer {
    object: MiniObject,
    pool: Ptr,
    pts: u64,
}

#[repr(C)]
struct VideoMeta {
    flags: u32,
    info: Ptr,
    buffer: Ptr,
    frame_flags: u32,
    format: i32,
    id: i32,
    width: u32,
    height: u32,
    planes: u32,
}

#[repr(C)]
struct MapInfo {
    memory: Ptr,
    flags: i32,
    data: *const u8,
    size: usize,
    max_size: usize,
    user: [Ptr; 4],
    reserved: [Ptr; 4],
}

pub(super) struct Pipeline {
    api: Api,
    pipeline: Ptr,
    sink: Ptr,
    bus: Ptr,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // SAFETY: these are the owned refs from parse_launch and the two getters.
        unsafe {
            if !self.pipeline.is_null() {
                (self.api.gst_element_set_state)(self.pipeline, 1); // GST_STATE_NULL
            }
            for object in [self.bus, self.sink, self.pipeline] {
                if !object.is_null() {
                    (self.api.gst_object_unref)(object);
                }
            }
        }
    }
}

impl Pipeline {
    pub(super) fn new(source: &str) -> Result<Self, Failure> {
        let api = Api::load()?;
        let description = CString::new(format!(
            "{source} ! videoconvert ! video/x-raw,format=RGBA ! appsink name=frames \
             max-buffers=1 drop=true sync=false enable-last-sample=false wait-on-eos=false"
        ))
        .map_err(|_| Failure::Capture)?;
        // SAFETY: the description is a fixed pipeline with a numeric remote
        // selector. Reject partial graphs, including missing source plugins.
        unsafe {
            if (api.gst_init_check)(null_mut(), null_mut(), null_mut()) == 0 {
                return Err(Failure::Capture);
            }
            let mut error = null_mut();
            let pipeline = (api.gst_parse_launch)(description.as_ptr(), &mut error);
            let mut stream = Self {
                api,
                pipeline,
                sink: null_mut(),
                bus: null_mut(),
            };
            let api = &stream.api;
            if !error.is_null() {
                let missing = (api.g_error_matches)(error, (api.gst_parse_error_quark)(), 1) != 0;
                (api.g_error_free)(error);
                return Err(if missing {
                    Failure::Runtime
                } else {
                    Failure::Capture
                });
            }
            if pipeline.is_null() {
                return Err(Failure::Capture);
            }
            stream.sink = (api.gst_bin_get_by_name)(pipeline, c"frames".as_ptr());
            stream.bus = (api.gst_element_get_bus)(pipeline);
            if stream.sink.is_null() || stream.bus.is_null() {
                return Err(Failure::Capture);
            }
            if (api.gst_element_set_state)(pipeline, 4) == 0 {
                // GST_STATE_PLAYING
                stream.check_bus()?;
                return Err(Failure::Capture);
            }
            Ok(stream)
        }
    }

    // Only explicit negotiation failures permit a new consumer. Never parse
    // free-form (possibly sensitive) diagnostics to infer permission or format.
    fn check_bus(&self) -> Result<(), Failure> {
        let api = &self.api;
        let mut result = Ok(());
        // SAFETY: pop_filtered returns an owned message. Its details are
        // borrowed; parse_error returns an independently owned GError.
        unsafe {
            loop {
                let message = (api.gst_bus_pop_filtered)(self.bus, 2); // GST_MESSAGE_ERROR
                if message.is_null() {
                    return result;
                }
                let mut error = null_mut();
                let mut details = null_mut();
                let mut flow = 0;
                (api.gst_message_parse_error)(message, &mut error, null_mut());
                (api.gst_message_parse_error_details)(message, &mut details);
                let core = (api.gst_core_error_quark)();
                // GstBaseSrc may wrap GST_FLOW_NOT_NEGOTIATED (-4) in
                // GST_STREAM_ERROR_FAILED. A generic stream, format or
                // resource error alone cannot establish unsupported caps.
                let not_negotiated = !details.is_null()
                    && (api.gst_structure_get_int)(details, c"flow-return".as_ptr(), &mut flow)
                        != 0
                    && flow == -4;
                let negotiation = !error.is_null()
                    && ((api.g_error_matches)(error, core, 7) != 0 // GST_CORE_ERROR_NEGOTIATION
                        || (api.g_error_matches)(error, core, 10) != 0 // GST_CORE_ERROR_CAPS
                        || (not_negotiated
                            && (api.g_error_matches)(error, (api.gst_stream_error_quark)(), 1) != 0));
                if !error.is_null() {
                    (api.g_error_free)(error);
                }
                (api.gst_mini_object_unref)(message);
                if !negotiation {
                    return Err(Failure::Capture);
                }
                result = Err(Failure::Caps);
            }
        }
    }

    pub(super) fn reply(
        &mut self,
        serial: u64,
        output: &mut impl Write,
    ) -> Result<io::Result<()>, Failure> {
        let api = &self.api;
        let deadline = Instant::now() + super::super::FRAME_WAIT;
        // SAFETY: pipeline and sink stay in PLAYING for the entire pull. The
        // sample owns the buffer, segment and caps through unmap and write.
        unsafe {
            let barrier = (api.gst_element_get_current_running_time)(self.pipeline);
            while Instant::now() < deadline {
                self.check_bus()?;
                let sample = (api.gst_app_sink_try_pull_sample)(self.sink, 100_000_000);
                if sample.is_null() {
                    self.check_bus()?;
                    if (api.gst_app_sink_is_eos)(self.sink) != 0 {
                        break;
                    }
                    continue;
                }
                let sample = Sample { api, sample };
                self.check_bus()?;
                let buffer = (api.gst_sample_get_buffer)(sample.sample);
                if buffer.is_null() {
                    return Err(Failure::Capture);
                }
                // The first pull only discovers geometry. On later requests
                // discard queued and in-flight pre-barrier frames, even if
                // they reached appsink after the caller hid the HUD.
                if serial != 1 {
                    let segment = (api.gst_sample_get_segment)(sample.sample);
                    let pts = (*buffer.cast::<Buffer>()).pts;
                    if segment.is_null() || pts == u64::MAX || barrier == u64::MAX {
                        return Err(Failure::Capture);
                    }
                    let time = (api.gst_segment_to_running_time)(segment, 3, pts); // GST_FORMAT_TIME
                    let now = (api.gst_element_get_current_running_time)(self.pipeline);
                    if !fresh(time, barrier, now) {
                        continue;
                    }
                }
                return sample.reply(buffer, serial, output);
            }
        }
        Err(Failure::Capture)
    }
}

fn fresh(time: u64, barrier: u64, now: u64) -> bool {
    now != u64::MAX && (barrier..=now).contains(&time)
}

struct Sample<'a> {
    api: &'a Api,
    sample: Ptr,
}

impl Drop for Sample<'_> {
    fn drop(&mut self) {
        // SAFETY: try_pull_sample transferred one GstSample reference.
        unsafe { (self.api.gst_mini_object_unref)(self.sample) }
    }
}

impl Sample<'_> {
    fn dimensions(&self) -> Result<(u32, u32), Failure> {
        let api = self.api;
        // SAFETY: caps and all structure fields are borrowed from the sample.
        unsafe {
            let caps = (api.gst_sample_get_caps)(self.sample);
            if caps.is_null() {
                return Err(Failure::Caps);
            }
            let fields = (api.gst_caps_get_structure)(caps, 0);
            if fields.is_null()
                || (api.gst_structure_has_name)(fields, c"video/x-raw".as_ptr()) == 0
            {
                return Err(Failure::Caps);
            }
            let mut w = 0;
            let mut h = 0;
            if (api.gst_structure_get_int)(fields, c"width".as_ptr(), &mut w) == 0
                || (api.gst_structure_get_int)(fields, c"height".as_ptr(), &mut h) == 0
                || w <= 0
                || h <= 0
            {
                return Err(Failure::Capture);
            }
            size(w as u32, h as u32)?;
            let format = (api.gst_structure_get_string)(fields, c"format".as_ptr());
            if format.is_null() || CStr::from_ptr(format) != c"RGBA" {
                return Err(Failure::Caps);
            }
            Ok((w as u32, h as u32))
        }
    }

    fn reply(
        &self,
        buffer: Ptr,
        serial: u64,
        output: &mut impl Write,
    ) -> Result<io::Result<()>, Failure> {
        let api = self.api;
        // SAFETY: this read-only mapping never escapes the sample's lifetime.
        // Use the video mapper for padded/offset planes, including custom maps.
        unsafe {
            // GST_BUFFER_FLAG_DECODE_ONLY, CORRUPTED, GAP
            if (api.gst_buffer_get_flags)(buffer) & (0x20 | 0x100 | 0x800) != 0 {
                return Err(Failure::Capture);
            }
            let (w, h) = self.dimensions()?;
            let bytes = (api.gst_buffer_get_size)(buffer);
            if bytes > super::super::FRAME_LIMIT {
                return Err(Failure::Capture);
            }
            let meta = (api.gst_buffer_get_video_meta)(buffer);
            let mut map: MapInfo = std::mem::zeroed();
            let mut stride = (w * 4) as i32;
            let mut start = null_mut();
            if meta.is_null() {
                if bytes != size(w, h)? || (api.gst_buffer_map)(buffer, &mut map, 1) == 0 {
                    return Err(Failure::Capture);
                }
                start = map.data.cast_mut().cast();
            } else {
                let video = &*meta.cast::<VideoMeta>();
                if (video.width, video.height, video.planes) != (w, h, 1)
                    || video.format != (api.gst_video_format_from_string)(c"RGBA".as_ptr())
                    || (api.gst_video_meta_map)(meta, 0, &mut map, &mut start, &mut stride, 1) == 0
                {
                    return Err(Failure::Capture);
                }
            }
            let result = (|| {
                if map.data.is_null()
                    || map.size > super::super::FRAME_LIMIT
                    || map.size > map.max_size
                {
                    return Err(Failure::Capture);
                }
                let offset = (start as usize)
                    .checked_sub(map.data as usize)
                    .ok_or(Failure::Capture)?;
                let data = std::slice::from_raw_parts(map.data, map.size);
                Ok(Plane::new(data, w, h, offset, stride)?.reply(serial, output))
            })();
            if meta.is_null() {
                (api.gst_buffer_unmap)(buffer, &mut map);
            } else {
                (api.gst_video_meta_unmap)(meta, 0, &mut map);
            }
            result
        }
    }
}

#[test]
fn presentation_time_must_be_inside_the_request() {
    assert!(!fresh(99, 100, 110));
    assert!(fresh(100, 100, 110));
    assert!(!fresh(111, 100, 110));
    assert!(!fresh(u64::MAX, 100, u64::MAX));
}
