//! H.264 for screen shares and cameras: a fast RGBA -> YUV 4:2:0 conversion, then the graphics card's encoder (on
//! Windows, through Media Foundation: NVIDIA NVENC, AMD AMF, Intel Quick Sync, as Discord itself uses) when there is
//! one, else openh264 in software. Software 1080p takes ~50 ms a frame on a fast CPU; the card, a few.

use openh264::formats::YUVSource;
use std::error::Error;

/// A YUV 4:2:0 picture in three planes (I420), even width and height.
#[derive(Default)]
pub struct Yuv {
    pub w: usize,
    pub h: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Yuv {
    /// From RGBA, BT.601 limited range (what openh264's own conversion makes, and what decoders assume without a VUI
    /// colour description), each 2×2 block's colour averaged. Split across the CPU's cores in bands of rows.
    pub fn from_rgba(&mut self, rgba: &[u8], w: usize, h: usize) {
        let (w, h) = (w & !1, h & !1);
        debug_assert!(rgba.len() >= w * h * 4);
        (self.w, self.h) = (w, h);
        self.y.resize(w * h, 0);
        self.u.resize(w * h / 4, 0);
        self.v.resize(w * h / 4, 0);
        if w == 0 || h == 0 || rgba.len() < w * h * 4 { return; }
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
        let band = (h / 2).div_ceil(threads).max(1) * 2; // rows per thread, even
        std::thread::scope(|s| {
            let bands = rgba[..w * h * 4].chunks(band * w * 4).zip(self.y.chunks_mut(band * w))
                .zip(self.u.chunks_mut(band * w / 4)).zip(self.v.chunks_mut(band * w / 4));
            for (((rgba, y), u), v) in bands { s.spawn(move || rgba_rows(rgba, w, y, u, v)); }
        });
    }

    /// NV12 (the Y plane, then U and V interleaved), what hardware encoders take.
    fn nv12(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(&self.y);
        out.extend(self.u.iter().zip(&self.v).flat_map(|(&u, &v)| [u, v]));
    }
}

/// One band of rows (an even number of them).
fn rgba_rows(rgba: &[u8], w: usize, y: &mut [u8], u: &mut [u8], v: &mut [u8]) {
    let rows = rgba.len() / (w * 4);
    for r in (0..rows).step_by(2) {
        for c in (0..w).step_by(2) {
            let (mut sr, mut sg, mut sb) = (0i32, 0i32, 0i32);
            for (dr, dc) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = (r + dr) * w + c + dc;
                let (red, green, blue) = (rgba[p * 4] as i32, rgba[p * 4 + 1] as i32, rgba[p * 4 + 2] as i32);
                y[p] = (((66 * red + 129 * green + 25 * blue + 128) >> 8) + 16) as u8;
                (sr, sg, sb) = (sr + red, sg + green, sb + blue);
            }
            let (red, green, blue) = ((sr + 2) >> 2, (sg + 2) >> 2, (sb + 2) >> 2);
            let q = r / 2 * (w / 2) + c / 2;
            u[q] = (((-38 * red - 74 * green + 112 * blue + 128) >> 8) + 128) as u8;
            v[q] = (((112 * red - 94 * green - 18 * blue + 128) >> 8) + 128) as u8;
        }
    }
}

impl YUVSource for Yuv {
    fn dimensions(&self) -> (usize, usize) { (self.w, self.h) }
    fn strides(&self) -> (usize, usize, usize) { (self.w, self.w / 2, self.w / 2) }
    fn y(&self) -> &[u8] { &self.y }
    fn u(&self) -> &[u8] { &self.u }
    fn v(&self) -> &[u8] { &self.v }
}

/// Seconds between keyframes when nobody asks for one: each is many times a normal frame's size, so not too often;
/// a viewer who joins or loses a frame asks (RTCP PLI) and gets one at once.
pub const KEYFRAME_SECONDS: u32 = 5;

/// An H.264 encoder for one stream: Annex B access units out, SPS and PPS with every keyframe.
pub struct H264 {
    size: (usize, usize),
    fps: u32,
    bitrate: u32,
    screen: bool,
    kind: Kind,
}

enum Kind {
    #[cfg(windows)]
    Card(card::Encoder, Vec<u8>), // and its NV12 buffer
    Software(Box<openh264::encoder::Encoder>),
}

impl H264 {
    /// The graphics card's encoder if there is one that takes this size, else openh264. `screen`: tuned for screens
    /// (text, sharp edges) rather than cameras.
    pub fn new(w: usize, h: usize, fps: u32, bitrate: u32, screen: bool) -> Result<Self, Box<dyn Error>> {
        Ok(H264 { size: (w, h), fps, bitrate, screen, kind: Self::make(w, h, fps, bitrate, screen)? })
    }

    fn make(w: usize, h: usize, fps: u32, bitrate: u32, screen: bool) -> Result<Kind, Box<dyn Error>> {
        #[cfg(windows)]
        if let Ok(e) = card::Encoder::new(w as u32, h as u32, fps, bitrate) { return Ok(Kind::Card(e, Vec::new())); }
        Self::make_software(fps, bitrate, screen)
    }

    fn make_software(fps: u32, bitrate: u32, screen: bool) -> Result<Kind, Box<dyn Error>> {
        use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, UsageType};
        let usage = if screen { UsageType::ScreenContentRealTime } else { UsageType::CameraVideoRealTime };
        let config = EncoderConfig::new().bitrate(BitRate::from_bps(bitrate)).max_frame_rate(FrameRate::from_hz(fps as f32)).usage_type(usage);
        Ok(Kind::Software(Box::new(Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?)))
    }

    /// "graphics card" or "software": for the call log.
    pub fn which(&self) -> &'static str {
        match self.kind {
            #[cfg(windows)]
            Kind::Card(..) => "graphics card",
            Kind::Software(_) => "software",
        }
    }

    /// Changes the bitrate from the next frame on (following the viewers' bandwidth), without a new keyframe.
    pub fn set_bitrate(&mut self, bps: u32) {
        self.bitrate = bps; // an encoder made again for a new size starts at it too
        match &mut self.kind {
            #[cfg(windows)]
            Kind::Card(e, _) => e.set_bitrate(bps),
            Kind::Software(e) => {
                #[repr(C)]
                struct BitrateInfo { layer: i32, bitrate: i32 } // openh264's SBitrateInfo
                let mut info = BitrateInfo { layer: 4, bitrate: bps as i32 }; // 4: SPATIAL_LAYER_ALL
                // SAFETY: option 5 (ENCODER_OPTION_BITRATE) takes a pointer to an SBitrateInfo, which `info` is laid out as
                unsafe { e.raw_api().set_option(5, &mut info as *mut BitrateInfo as *mut std::ffi::c_void); }
            }
        }
    }

    /// One picture. `key`: make it a keyframe. May come back empty: the card works a frame behind (its output then
    /// arrives with the next call), and openh264 skips frames it can't fit in the bitrate.
    pub fn encode(&mut self, yuv: &Yuv, mut key: bool) -> Result<Vec<u8>, Box<dyn Error>> {
        if yuv.w < 2 || yuv.h < 2 { return Ok(Vec::new()); }
        if self.size != (yuv.w, yuv.h) { // a resized window: a new encoder for the new size, starting with a keyframe
            self.size = (yuv.w, yuv.h);
            self.kind = match &self.kind {
                #[cfg(windows)]
                Kind::Card(..) => Self::make(yuv.w, yuv.h, self.fps, self.bitrate, self.screen)?,
                Kind::Software(_) => Self::make_software(self.fps, self.bitrate, self.screen)?,
            };
            key = true;
        }
        match &mut self.kind {
            #[cfg(windows)]
            Kind::Card(e, nv12) => {
                yuv.nv12(nv12);
                Ok(e.encode(nv12, key)?)
            }
            Kind::Software(e) => {
                if key { e.force_intra_frame(); }
                Ok(e.encode(yuv)?.to_vec())
            }
        }
    }
}

/// An H.264 decoder for one incoming stream: Windows' own (Media Foundation's, as Discord itself uses; it takes
/// every encoder's H.264, which openh264 doesn't: hardware encoders' streams made it give up every ~20 frames), else
/// openh264. Pictures come out as RGBA in `rgba`.
pub struct H264Decoder {
    kind: DecKind,
    pub rgba: Vec<u8>,
}

enum DecKind {
    #[cfg(windows)]
    Windows(card::Decoder),
    Software(Box<openh264::decoder::Decoder>),
}

impl H264Decoder {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        #[cfg(windows)]
        if let Ok(d) = card::Decoder::new() { return Ok(H264Decoder { kind: DecKind::Windows(d), rgba: Vec::new() }); }
        Ok(H264Decoder { kind: DecKind::Software(Box::new(openh264::decoder::Decoder::new()?)), rgba: Vec::new() })
    }

    /// "Windows" or "openh264": for the call log.
    pub fn which(&self) -> &'static str {
        match self.kind {
            #[cfg(windows)]
            DecKind::Windows(_) => "Windows",
            DecKind::Software(_) => "openh264",
        }
    }

    /// One access unit (Annex B); the size of the picture it completes, now in `rgba`, or None if there isn't one yet.
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Option<(usize, usize)>, Box<dyn Error>> {
        match &mut self.kind {
            #[cfg(windows)]
            DecKind::Windows(d) => Ok(d.decode(annexb, &mut self.rgba)?),
            DecKind::Software(d) => {
                let Some(yuv) = d.decode(annexb)? else { return Ok(None) };
                let (w, h) = yuv.dimensions();
                self.rgba.resize(w * h * 4, 0);
                yuv.write_rgba8(&mut self.rgba);
                Ok(Some((w, h)))
            }
        }
    }
}

/// NV12 (`stride` bytes a row, the UV plane after `rows` rows of Y) to RGBA, BT.601 limited range (the inverse of
/// `rgba_rows`), the visible `w`×`h`. Split across the CPU's cores in bands of rows, as the other way.
fn nv12_to_rgba(src: &[u8], stride: usize, rows: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 4, 0);
    if w < 2 || h < 2 { return; }
    let (y_plane, uv_plane) = src.split_at((stride * rows).min(src.len()));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8);
    let band = (h / 2).div_ceil(threads).max(1) * 2;
    std::thread::scope(|s| {
        for (b, chunk) in out.chunks_mut(band * w * 4).enumerate() {
            s.spawn(move || for (i, row) in chunk.chunks_mut(w * 4).enumerate() {
                let r = b * band + i;
                let (ys, uvs) = (&y_plane[r * stride..], &uv_plane[(r / 2) * stride..]);
                for c in 0..w {
                    let (y, u, v) = (ys[c] as i32 - 16, uvs[c & !1] as i32 - 128, uvs[c | 1] as i32 - 128);
                    let px = &mut row[c * 4..c * 4 + 4];
                    px[0] = ((298 * y + 409 * v + 128) >> 8).clamp(0, 255) as u8;
                    px[1] = ((298 * y - 100 * u - 208 * v + 128) >> 8).clamp(0, 255) as u8;
                    px[2] = ((298 * y + 516 * u + 128) >> 8).clamp(0, 255) as u8;
                    px[3] = 255;
                }
            });
        }
    });
}

/// The hardware encoder through Media Foundation. Hardware encoders are asynchronous: they say when they want a frame
/// (METransformNeedInput) and when one is done (METransformHaveOutput); `encode` waits for the first and takes
/// whatever is done.
#[cfg(windows)]
mod card {
    use std::mem::ManuallyDrop;
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
    use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
    use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
    use windows::core::{Interface, Result};

    pub struct Encoder {
        mft: IMFTransform,
        events: IMFMediaEventGenerator,
        codec: Option<ICodecAPI>,
        ids: (u32, u32),   // input and output stream ids
        wanted: u32,       // frames asked for and not yet given
        frame: i64,        // frames given, for sample times
        frame_time: i64,   // one frame, in 100 ns units
    }

    /// A VARIANT holding a u32, for ICodecAPI.
    fn uint(v: u32) -> VARIANT {
        let mut var = VARIANT::default();
        // SAFETY: a fresh VARIANT; a plain u32 needs no clean-up when it's dropped
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_UI4;
            inner.Anonymous.ulVal = v;
        }
        var
    }

    /// A VARIANT holding a bool (VT_BOOL), for the ICodecAPI settings that are on/off.
    fn boolean(on: bool) -> VARIANT {
        let mut var = VARIANT::default();
        // SAFETY: as uint(): a fresh VARIANT holding a plain value
        unsafe {
            let inner = &mut *var.Anonymous.Anonymous;
            inner.vt = VT_BOOL;
            inner.Anonymous.boolVal = if on { VARIANT_TRUE } else { VARIANT_FALSE };
        }
        var
    }

    impl Encoder {
        pub fn new(w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
            // SAFETY: Media Foundation calls with arguments that live through each call; the array MFTEnumEx hands back
            // is released (each activation object, then the array) before it goes out of scope
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED); // this thread may already have COM: either is fine
                MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
                let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
                let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
                let (mut list, mut count): (*mut Option<IMFActivate>, u32) = (std::ptr::null_mut(), 0);
                let found = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
                    Some(&input), Some(&output), &mut list, &mut count);
                let mut first = None;
                if !list.is_null() {
                    for a in std::slice::from_raw_parts_mut(list, count as usize) {
                        if first.is_none() { first = a.clone(); }
                        drop(a.take());
                    }
                    CoTaskMemFree(Some(list as *const _));
                }
                if let Err(e) = found { let _ = MFShutdown(); return Err(e); } // balance MFStartup
                let Some(activate) = first else {
                    let _ = MFShutdown();
                    return Err(windows::core::Error::new(E_FAIL, "no hardware H.264 encoder"));
                };
                let made = Self::start(&activate, w, h, fps, bitrate);
                if made.is_err() { let _ = MFShutdown(); }
                made
            }
        }

        unsafe fn start(activate: &IMFActivate, w: u32, h: u32, fps: u32, bitrate: u32) -> Result<Self> {
            unsafe {
                let mft: IMFTransform = activate.ActivateObject()?;
                let attrs = mft.GetAttributes()?;
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?; // hardware encoders are asynchronous: say we handle that
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                let codec = mft.cast::<ICodecAPI>().ok();
                if let Some(c) = &codec { // best effort: not every encoder takes every setting
                    let _ = c.SetValue(&CODECAPI_AVEncCommonRateControlMode, &uint(eAVEncCommonRateControlMode_CBR.0 as u32));
                    let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &uint(bitrate));
                    let _ = c.SetValue(&CODECAPI_AVEncMPVGOPSize, &uint(fps * super::KEYFRAME_SECONDS)); // viewers ask (PLI) when they need one sooner
                    let _ = c.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &uint(0)); // frames in order: no waiting to show them
                    let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &boolean(true));
                }
                let (mut i, mut o) = ([0u32], [0u32]);
                let ids = if mft.GetStreamIDs(&mut i, &mut o).is_ok() { (i[0], o[0]) } else { (0, 0) }; // E_NOTIMPL: ids are 0
                let size = ((w as u64) << 32) | h as u64;
                let rate = ((fps as u64) << 32) | 1;
                let out = MFCreateMediaType()?; // encoders want their output type first
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?; // baseline: what every viewer decodes
                mft.SetOutputType(ids.1, &out, 0)?;
                let inp = MFCreateMediaType()?;
                inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                inp.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                inp.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                mft.SetInputType(ids.0, &inp, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                let events: IMFMediaEventGenerator = mft.cast()?;
                Ok(Encoder { mft, events, codec, ids, wanted: 0, frame: 0, frame_time: 10_000_000 / fps.max(1) as i64 })
            }
        }

        /// A new target bitrate (CBR), from the next frame on.
        pub fn set_bitrate(&self, bps: u32) {
            // SAFETY: an ICodecAPI call with a VARIANT that lives through it
            if let Some(c) = &self.codec { unsafe { let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &uint(bps)); } }
        }

        /// One NV12 frame in; the access units finished so far out (often the previous frame's).
        pub fn encode(&mut self, nv12: &[u8], key: bool) -> Result<Vec<u8>> {
            let mut out = Vec::new();
            // SAFETY: Media Foundation calls; the buffer is locked only while copied into, its length set within its size
            unsafe {
                while self.wanted == 0 { self.event(&mut out, true)?; } // wait for the card to want a frame
                if key && let Some(c) = &self.codec { let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &uint(1)); }
                let buf = MFCreateMemoryBuffer(nv12.len() as u32)?;
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(nv12.as_ptr(), p, nv12.len());
                buf.Unlock()?;
                buf.SetCurrentLength(nv12.len() as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(self.frame * self.frame_time)?;
                sample.SetSampleDuration(self.frame_time)?;
                self.frame += 1;
                self.mft.ProcessInput(self.ids.0, &sample, 0)?;
                self.wanted -= 1;
                while self.event(&mut out, false)? {} // whatever else is ready, without waiting
            }
            Ok(out)
        }

        /// Handles one event (waiting for one if `wait`); false if there was none.
        unsafe fn event(&mut self, out: &mut Vec<u8>, wait: bool) -> Result<bool> {
            unsafe {
                let flags = if wait { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) } else { MF_EVENT_FLAG_NO_WAIT };
                let ev = match self.events.GetEvent(flags) {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
                    Err(e) => return Err(e),
                };
                match MF_EVENT_TYPE(ev.GetType()? as i32) {
                    t if t == METransformNeedInput => self.wanted += 1,
                    t if t == METransformHaveOutput => self.output(out)?,
                    _ => {}
                }
                Ok(true)
            }
        }

        /// Takes one finished access unit and appends it to `out`.
        unsafe fn output(&mut self, out: &mut Vec<u8>) -> Result<()> {
            unsafe {
                let info = self.mft.GetOutputStreamInfo(self.ids.1)?;
                let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                let ours = if info.dwFlags & provides != 0 { None } else { // we supply the sample: room for a whole frame
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(4 << 20))?)?;
                    Some(s)
                };
                let mut data = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: self.ids.1, pSample: ManuallyDrop::new(ours), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
                let mut status = 0;
                let done = self.mft.ProcessOutput(0, &mut data, &mut status);
                let sample = ManuallyDrop::take(&mut data[0].pSample);
                drop(ManuallyDrop::take(&mut data[0].pEvents));
                match done {
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => { // it wants its output type confirmed again
                        let t = self.mft.GetOutputAvailableType(self.ids.1, 0)?;
                        return self.mft.SetOutputType(self.ids.1, &t, 0);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    other => other?,
                }
                let Some(sample) = sample else { return Ok(()) };
                let buf = sample.ConvertToContiguousBuffer()?;
                let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                buf.Lock(&mut p, None, Some(&mut len))?;
                out.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
                buf.Unlock()?;
                Ok(())
            }
        }
    }

    /// Microsoft's H.264 decoder (a synchronous MFT), in low-latency mode: one frame in, its picture out, no reordering
    /// delay. NV12 out.
    pub struct Decoder {
        mft: IMFTransform,
        layout: Option<(usize, usize, usize, usize)>, // the output's (stride, rows in the Y plane, visible width, height)
        frame: i64,
    }

    impl Decoder {
        pub fn new() -> Result<Self> {
            // SAFETY: Media Foundation calls with arguments that live through each call
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
                let made = (|| {
                    let mft: IMFTransform = windows::Win32::System::Com::CoCreateInstance(&CLSID_MSH264DecoderMFT, None,
                        windows::Win32::System::Com::CLSCTX_INPROC_SERVER)?;
                    // low latency: a picture per frame at once; else it holds up to 16 back for reordering we never need
                    if let Ok(a) = mft.GetAttributes() { let _ = a.SetUINT32(&MF_LOW_LATENCY, 1); let _ = a.SetUINT32(&CODECAPI_AVLowLatencyMode, 1); }
                    if let Ok(c) = mft.cast::<ICodecAPI>() { let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &boolean(true)); }
                    let inp = MFCreateMediaType()?;
                    inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    mft.SetInputType(0, &inp, 0)?;
                    let layout = Self::nv12_out(&mft).ok(); // may only be known once the stream says its size
                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    Ok(Decoder { mft, layout, frame: 0 })
                })();
                if made.is_err() { let _ = MFShutdown(); }
                made
            }
        }

        /// Picks NV12 output; its layout: stride, rows of Y (the coded height, a multiple of 16), the visible size.
        unsafe fn nv12_out(mft: &IMFTransform) -> Result<(usize, usize, usize, usize)> {
            unsafe {
                for i in 0.. {
                    let t = mft.GetOutputAvailableType(0, i)?; // runs out with an error: no NV12 on offer
                    if t.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_NV12 { continue; }
                    mft.SetOutputType(0, &t, 0)?;
                    let size = t.GetUINT64(&MF_MT_FRAME_SIZE)?;
                    let (cw, ch) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
                    let stride = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(cw, |s| (s as i32).unsigned_abs() as usize).max(cw);
                    let mut area = MFVideoArea::default();
                    let shown = t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE,
                        std::slice::from_raw_parts_mut(&mut area as *mut MFVideoArea as *mut u8, std::mem::size_of::<MFVideoArea>()), None);
                    let (w, h) = match shown {
                        Ok(()) if area.Area.cx > 0 && area.Area.cy > 0 => ((area.Area.cx as usize).min(cw), (area.Area.cy as usize).min(ch)),
                        _ => (cw, ch),
                    };
                    return Ok((stride, ch, w & !1, h & !1));
                }
                unreachable!()
            }
        }

        /// One access unit in; the newest picture it gave, as RGBA into `rgba`, and its size.
        pub fn decode(&mut self, annexb: &[u8], rgba: &mut Vec<u8>) -> Result<Option<(usize, usize)>> {
            // SAFETY: Media Foundation calls; buffers are locked only while copied, within their lengths
            unsafe {
                let buf = MFCreateMemoryBuffer(annexb.len() as u32)?;
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(annexb.as_ptr(), p, annexb.len());
                buf.Unlock()?;
                buf.SetCurrentLength(annexb.len() as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buf)?;
                sample.SetSampleTime(self.frame * 166_667)?; // 60 a second; only their order matters here
                self.frame += 1;
                let mut shown = None;
                if let Err(e) = self.mft.ProcessInput(0, &sample, 0) {
                    if e.code() != MF_E_NOTACCEPTING { return Err(e); }
                    shown = self.drain(rgba)?; // it still holds pictures: take them, then it takes this frame
                    self.mft.ProcessInput(0, &sample, 0)?;
                }
                Ok(self.drain(rgba)?.or(shown))
            }
        }

        /// Takes every finished picture (keeping the newest); its size, if there was one.
        unsafe fn drain(&mut self, rgba: &mut Vec<u8>) -> Result<Option<(usize, usize)>> {
            unsafe {
                let mut got = None;
                loop {
                    let info = self.mft.GetOutputStreamInfo(0)?;
                    let provides = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                    let ours = if info.dwFlags & provides != 0 || info.cbSize == 0 { None } else {
                        let s = MFCreateSample()?;
                        s.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
                        Some(s)
                    };
                    let mut data = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(ours), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
                    let mut status = 0;
                    let done = self.mft.ProcessOutput(0, &mut data, &mut status);
                    let sample = ManuallyDrop::take(&mut data[0].pSample);
                    drop(ManuallyDrop::take(&mut data[0].pEvents));
                    match done {
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => { self.layout = Some(Self::nv12_out(&self.mft)?); continue; } // the size is known (or changed)
                        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(got),
                        other => other?,
                    }
                    let (Some(sample), Some((stride, rows, w, h))) = (sample, self.layout) else { continue };
                    let buf = sample.ConvertToContiguousBuffer()?;
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    buf.Lock(&mut p, None, Some(&mut len))?;
                    let src = std::slice::from_raw_parts(p, len as usize);
                    if w >= 2 && h >= 2 && src.len() >= stride * rows + stride * (h / 2) && h <= rows { // a whole picture, as the layout says
                        super::nv12_to_rgba(src, stride, rows, w, h, rgba);
                        got = Some((w, h));
                    }
                    buf.Unlock()?;
                }
            }
        }
    }

    impl Drop for Decoder {
        fn drop(&mut self) {
            // SAFETY: ends the stream and balances new()'s MFStartup
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                let _ = MFShutdown();
            }
        }
    }

    impl Drop for Encoder {
        fn drop(&mut self) {
            // SAFETY: ends the stream and balances new()'s MFStartup
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                let _ = MFShutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The conversion matches openh264's own (BT.601 limited range) on flat colours, in planes of the right sizes.
    #[test]
    fn rgba_to_yuv() {
        let (w, h) = (64, 18); // more rows than threads, odd number of row pairs
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| if i % w < w / 2 { [255, 255, 255, 255] } else { [0, 0, 255, 255] }).collect();
        let mut yuv = Yuv::default();
        yuv.from_rgba(&rgba, w, h);
        assert_eq!((yuv.y.len(), yuv.u.len(), yuv.v.len()), (w * h, w * h / 4, w * h / 4));
        assert_eq!((yuv.y[0], yuv.u[0], yuv.v[0]), (235, 128, 128)); // white
        assert_eq!((yuv.y[w - 1], yuv.u[w / 2 - 1], yuv.v[w / 2 - 1]), (41, 240, 110)); // blue
        assert_eq!(yuv.y[(h - 1) * w], 235); // the last row pair too
        let mut nv12 = Vec::new();
        yuv.nv12(&mut nv12);
        assert_eq!(nv12.len(), w * h * 3 / 2);
        assert_eq!(&nv12[w * h..w * h + 2], &[128, 128]);
    }

    /// Windows' decoder (where there is one) turns our encoder's frames back into the picture: the right (cropped) size,
    /// the right colours, a picture for every frame with no delay, keyframe first and also after a size change.
    #[test]
    fn decoder_round_trip() {
        let mut dec = H264Decoder::new().unwrap();
        println!("decoder: {}", dec.which());
        #[cfg(windows)]
        assert_eq!(dec.which(), "Windows");
        for (w, h, color) in [(640usize, 360usize, [200u8, 40, 40]), (1280, 720, [40, 200, 40])] { // 360: not a multiple of 16
            let rgba: Vec<u8> = (0..w * h).flat_map(|_| [color[0], color[1], color[2], 255]).collect();
            let mut yuv = Yuv::default();
            yuv.from_rgba(&rgba, w, h);
            let mut enc = H264::new(w, h, 60, 4_000_000, false).unwrap();
            let mut shown = 0;
            for n in 0..20 {
                let au = enc.encode(&yuv, n == 0).unwrap();
                if au.is_empty() { continue; }
                if let Some(size) = dec.decode(&au).unwrap() {
                    assert_eq!(size, (w, h));
                    let px = &dec.rgba[(h / 2 * w + w / 2) * 4..][..3]; // the middle pixel
                    for (got, want) in px.iter().zip(color) { assert!((*got as i32 - want as i32).abs() < 12, "{px:?} vs {color:?}"); }
                    shown += 1;
                }
            }
            assert!(shown >= 15, "{shown} pictures of 20 frames at {w}x{h}");
        }
    }

    /// Whichever encoder this machine has, its output is H.264 openh264 decodes, at the right size, and a keyframe
    /// asked for comes with SPS and PPS. `cargo test --release encoder_ -- --nocapture` says which one it was.
    #[test]
    fn encoder_makes_decodable_h264() {
        let (w, h) = (640, 360);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, 40, 200, 255]).collect();
        let mut yuv = Yuv::default();
        yuv.from_rgba(&rgba, w, h);
        let mut enc = H264::new(w, h, 30, 2_000_000, true).unwrap();
        let mut stream = Vec::new();
        for n in 0..5 { stream.extend(enc.encode(&yuv, n == 0).unwrap()); }
        println!("encoder: {}, {} bytes for 5 frames", enc.which(), stream.len());
        let types: Vec<u8> = crate::dave::nal_units(&stream).iter().filter_map(|n| n.first().map(|b| b & 0x1f)).collect();
        assert!(types.contains(&7) && types.contains(&8) && types.contains(&5), "SPS, PPS and an IDR slice: {types:?}");
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let mut size = None;
        for nal in crate::dave::nal_units(&stream) {
            if let Ok(Some(pic)) = dec.decode(&[&[0, 0, 0, 1][..], nal].concat()) { size = Some(pic.dimensions()); }
        }
        assert_eq!(size, Some((w, h)));
        // resizing a shared window under software encoding recreates the encoder and emits a fresh keyframe
        let mut sw = H264 { size: (w, h), fps: 30, bitrate: 2_000_000, screen: true, kind: H264::make_software(30, 2_000_000, true).unwrap() };
        assert!(!sw.encode(&yuv, true).unwrap().is_empty());
        let (w2, h2) = (320, 180);
        yuv.from_rgba(&rgba[..w2 * h2 * 4], w2, h2);
        let resized = sw.encode(&yuv, false).unwrap();
        let rtypes: Vec<u8> = crate::dave::nal_units(&resized).iter().filter_map(|n| n.first().map(|b| b & 0x1f)).collect();
        assert!(rtypes.contains(&7) && rtypes.contains(&5), "resized software frame has SPS + IDR: {rtypes:?}");
    }
}
