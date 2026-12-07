//! Video for calls: the webcam, the H.264 encoder that feeds the call, and
//! the decoder that turns the other side's video into a picture.
//!
//! The voip engine moves H.264 only: we hand it Annex-B access units and it
//! hands back the peer's. WhatsApp expects Constrained Baseline, so
//! OpenH264 (already in the app for video messages) does both ways.
//!
//! Light on purpose: 640x480 at 15 fps and ~600 kbps, a two-frame queue, and
//! only the newest decoded picture is kept. Turning the camera off, or
//! ending the call, stops the capture thread, which drops the encoder and
//! releases the camera.
//!
//! Camera opening and format handling follow the approach of
//! oxidezap/client's `crates/video` (MIT, Copyright (c) 2025 João Lucas de
//! Oliveira Lopes), much reduced.

use slint::{Rgb8Pixel, SharedPixelBuffer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use whatsapp_rust::voip::{VideoFrame, VideoSink, VideoSource};

pub const WIDTH: usize = 640;
pub const HEIGHT: usize = 480;
pub const FPS: u32 = 15;
const BITRATE_BPS: u32 = 600_000;
/// The engine drops non-IDR frames while a keyframe gate is closed, so an
/// IDR must come by itself every few seconds or video stops for good.
const KEYFRAME_SECONDS: u32 = 3;
/// The self-view is small; no need for full size.
const PREVIEW_SIDE: usize = 320;
/// Encoded frames waiting for the engine. Older ones are dropped.
const QUEUE: usize = 2;
/// RTP clock step per frame (90 kHz video clock).
pub const RTP_STRIDE: u32 = 90_000 / FPS;

/// The newest picture, shared with the UI timer.
pub type Slot = Arc<Mutex<Option<SharedPixelBuffer<Rgb8Pixel>>>>;

// ---------------------------------------------------------------- pictures

/// One camera picture in the layout the camera gave it.
pub enum Raw<'a> {
    Yuyv(&'a [u8]),
    Nv12(&'a [u8]),
    Gray(&'a [u8]),
    Rgb(&'a [u8]),
    Bgr(&'a [u8]),
}

/// Size that fits in WIDTHxHEIGHT, keeps the shape and is even both ways.
fn fit(w: usize, h: usize) -> (usize, usize) {
    let s = (w as f64 / WIDTH as f64).max(h as f64 / HEIGHT as f64).max(1.0);
    let even = |v: f64| ((v as usize) & !1).max(2);
    (even(w as f64 / s), even(h as f64 / s))
}

/// Any camera layout to I420 at `fit` size, scaling by nearest pixel. One
/// pass, no full-size copy.
pub fn to_i420(raw: &Raw, w: usize, h: usize) -> Result<openh264::formats::YUVBuffer, String> {
    let need = match raw {
        Raw::Yuyv(_) => w * h * 2,
        Raw::Nv12(_) => w * h * 3 / 2,
        Raw::Gray(_) => w * h,
        Raw::Rgb(_) | Raw::Bgr(_) => w * h * 3,
    };
    let len = match raw {
        Raw::Yuyv(b) | Raw::Nv12(b) | Raw::Gray(b) | Raw::Rgb(b) | Raw::Bgr(b) => b.len(),
    };
    if w < 2 || h < 2 || len < need {
        return Err(format!("short camera frame: {len} bytes for {w}x{h}"));
    }
    let (ow, oh) = fit(w, h);
    let mut out = vec![0u8; ow * oh * 3 / 2];
    let (yp, uv) = out.split_at_mut(ow * oh);
    let (up, vp) = uv.split_at_mut(ow * oh / 4);
    let rgb_yuv = |r: u8, g: u8, b: u8| {
        let (r, g, b) = (r as i32, g as i32, b as i32);
        (
            (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8,
            (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8,
            (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8,
        )
    };
    // (Y, U, V) of source pixel (x, y).
    let px = |x: usize, y: usize| -> (u8, u8, u8) {
        match raw {
            Raw::Yuyv(b) => {
                let p = (y * w + (x & !1)) * 2;
                (b[(y * w + x) * 2], b[p + 1], b[p + 3])
            }
            Raw::Nv12(b) => {
                let c = w * h + (y / 2) * w + (x & !1);
                (b[y * w + x], b[c], b[c + 1])
            }
            Raw::Gray(b) => (b[y * w + x], 128, 128),
            Raw::Rgb(b) => {
                let p = (y * w + x) * 3;
                rgb_yuv(b[p], b[p + 1], b[p + 2])
            }
            Raw::Bgr(b) => {
                let p = (y * w + x) * 3;
                rgb_yuv(b[p + 2], b[p + 1], b[p])
            }
        }
    };
    for oy in 0..oh {
        let sy = oy * h / oh;
        for ox in 0..ow {
            let sx = ox * w / ow;
            let (y, u, v) = px(sx, sy);
            yp[oy * ow + ox] = y;
            if oy % 2 == 0 && ox % 2 == 0 {
                let c = (oy / 2) * (ow / 2) + ox / 2;
                up[c] = u;
                vp[c] = v;
            }
        }
    }
    Ok(openh264::formats::YUVBuffer::from_vec(out, ow, oh))
}

/// Small mirrored self-view from an I420 picture.
fn preview(yuv: &impl openh264::formats::YUVSource) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut buf = crate::video::to_rgb_max(yuv, 0, PREVIEW_SIDE);
    let w = buf.width() as usize;
    for row in buf.make_mut_slice().chunks_mut(w) {
        row.reverse();
    }
    buf
}

// ---------------------------------------------------------------- camera

/// Where pictures come from: the webcam, or a fake one in tests.
pub trait Grabber {
    /// Blocks until the next picture; returns it as I420 at `fit` size.
    fn grab(&mut self) -> Result<openh264::formats::YUVBuffer, String>;
}

/// Opens a camera on the capture thread (some backends bind the device to
/// the thread that opened it).
pub type Opener = Arc<dyn Fn() -> Result<Box<dyn Grabber>, String> + Send + Sync>;

pub fn webcam() -> Opener {
    Arc::new(|| Webcam::open().map(|c| Box::new(c) as Box<dyn Grabber>))
}

struct Webcam(nokhwa::Camera);

impl Webcam {
    fn open() -> Result<Self, String> {
        use nokhwa::utils::{
            CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType, Resolution,
        };
        authorize()?;
        const FORMATS: &[FrameFormat] =
            &[FrameFormat::MJPEG, FrameFormat::YUYV, FrameFormat::NV12, FrameFormat::GRAY, FrameFormat::RAWRGB];
        let want = CameraFormat::new(Resolution::new(WIDTH as u32, HEIGHT as u32), FrameFormat::MJPEG, FPS);
        // Mac cameras list 15 fps but refuse it when it is set (only 30 is
        // accepted), so after the wanted format try 30 fps forms of the
        // usual sizes, then whatever the camera prefers. Frames are scaled
        // down to the call size anyway.
        let mut requests = vec![RequestedFormatType::Closest(want)];
        for (w, h) in [(640, 480), (1280, 720), (1920, 1080)] {
            for f in [FrameFormat::NV12, FrameFormat::YUYV, FrameFormat::MJPEG] {
                requests.push(RequestedFormatType::Exact(CameraFormat::new(Resolution::new(w, h), f, 30)));
            }
        }
        requests.extend([
            RequestedFormatType::HighestFrameRate(30),
            RequestedFormatType::AbsoluteHighestFrameRate,
            RequestedFormatType::None,
        ]);
        let mut errors = Vec::new();
        for request in requests {
            match nokhwa::Camera::new(CameraIndex::Index(0), RequestedFormat::with_formats(request, FORMATS)) {
                Ok(mut cam) => match cam.open_stream() {
                    Ok(()) => {
                        let f = cam.camera_format();
                        log::info!("camera open: {} {}@{}", f.format(), f.resolution(), f.frame_rate());
                        return Ok(Webcam(cam));
                    }
                    Err(e) => errors.push(e.to_string()),
                },
                Err(e) => errors.push(e.to_string()),
            }
        }
        Err(format!("no camera: {}", errors.join("; ")))
    }
}

impl Drop for Webcam {
    fn drop(&mut self) {
        let _ = self.0.stop_stream();
    }
}

impl Grabber for Webcam {
    fn grab(&mut self) -> Result<openh264::formats::YUVBuffer, String> {
        use nokhwa::utils::FrameFormat;
        let frame = self.0.frame().map_err(|e| e.to_string())?;
        let res = frame.resolution();
        let (w, h) = (res.width() as usize, res.height() as usize);
        let data = frame.buffer();
        match frame.source_frame_format() {
            FrameFormat::MJPEG => {
                let img = image::load_from_memory_with_format(data, image::ImageFormat::Jpeg)
                    .map_err(|e| e.to_string())?
                    .into_rgb8();
                let (w, h) = (img.width() as usize, img.height() as usize);
                to_i420(&Raw::Rgb(img.as_raw()), w, h)
            }
            FrameFormat::YUYV => to_i420(&Raw::Yuyv(data), w, h),
            FrameFormat::NV12 => to_i420(&Raw::Nv12(data), w, h),
            FrameFormat::GRAY => to_i420(&Raw::Gray(data), w, h),
            FrameFormat::RAWRGB => to_i420(&Raw::Rgb(data), w, h),
            FrameFormat::RAWBGR => to_i420(&Raw::Bgr(data), w, h),
        }
    }
}

/// macOS asks the user first, and the answer comes on a callback.
#[cfg(target_os = "macos")]
fn authorize() -> Result<(), String> {
    if nokhwa::nokhwa_check() {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    nokhwa::nokhwa_initialize(move |ok| {
        let _ = tx.try_send(ok);
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(true) => Ok(()),
        _ => Err("camera access not granted".into()),
    }
}

#[cfg(not(target_os = "macos"))]
fn authorize() -> Result<(), String> {
    Ok(())
}

// ---------------------------------------------------------------- encoder

fn new_encoder() -> Result<openh264::encoder::Encoder, String> {
    use openh264::encoder::{
        BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile, RateControlMode,
        SpsPpsStrategy, UsageType,
    };
    let config = EncoderConfig::new()
        .usage_type(UsageType::CameraVideoRealTime)
        .profile(Profile::Baseline)
        .level(Level::Level_3_1)
        .bitrate(BitRate::from_bps(BITRATE_BPS))
        .max_frame_rate(FrameRate::from_hz(FPS as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .skip_frames(false)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .intra_frame_period(IntraFramePeriod::from_num_frames(FPS * KEYFRAME_SECONDS))
        .num_threads(1);
    Encoder::with_api_config(openh264::OpenH264API::from_source(), config).map_err(|e| e.to_string())
}

/// One Annex-B access unit; None if the encoder skipped the frame.
fn encode(
    enc: &mut openh264::encoder::Encoder,
    yuv: &openh264::formats::YUVBuffer,
    n: u64,
    force_key: bool,
) -> Result<Option<(Vec<u8>, bool)>, String> {
    use openh264::encoder::FrameType;
    if force_key {
        enc.force_intra_frame();
    }
    let ts = openh264::Timestamp::from_millis(n * 1000 / FPS as u64);
    let bs = enc.encode_at(yuv, ts).map_err(|e| e.to_string())?;
    let kind = bs.frame_type();
    if matches!(kind, FrameType::Skip | FrameType::Invalid) {
        return Ok(None);
    }
    let data = bs.to_vec();
    Ok((!data.is_empty()).then_some((data, matches!(kind, FrameType::IDR | FrameType::I))))
}

// ---------------------------------------------------------------- outgoing

struct Capture {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Our side of a video call. `frames()` is what the voip engine reads; the
/// camera can be turned off and on while the call stays up.
/// Counters for the call log, to tell where a picture gets lost.
pub mod counts {
    use std::sync::atomic::{AtomicU32, Ordering};
    pub static ENCODED: AtomicU32 = AtomicU32::new(0);
    pub static QUEUE_FULL: AtomicU32 = AtomicU32::new(0);
    pub static RECEIVED: AtomicU32 = AtomicU32::new(0);
    pub static RECEIVED_KEY: AtomicU32 = AtomicU32::new(0);
    pub static SKIPPED_WAITING_KEY: AtomicU32 = AtomicU32::new(0);
    pub static DECODED: AtomicU32 = AtomicU32::new(0);
    pub static DECODE_ERRORS: AtomicU32 = AtomicU32::new(0);

    pub fn reset() {
        for c in [&ENCODED, &QUEUE_FULL, &RECEIVED, &RECEIVED_KEY, &SKIPPED_WAITING_KEY, &DECODED, &DECODE_ERRORS] {
            c.store(0, Ordering::Relaxed);
        }
    }

    pub fn line() -> String {
        let g = |c: &AtomicU32| c.load(Ordering::Relaxed);
        format!(
            "giden: kodlanan {} kuyruk dolu {} | gelen: {} (anahtar kare {}) anahtar bekleyen {} çözülen {} hata {}",
            g(&ENCODED),
            g(&QUEUE_FULL),
            g(&RECEIVED),
            g(&RECEIVED_KEY),
            g(&SKIPPED_WAITING_KEY),
            g(&DECODED),
            g(&DECODE_ERRORS)
        )
    }
}

pub struct Outgoing {
    tx: async_channel::Sender<Vec<u8>>,
    rx: async_channel::Receiver<Vec<u8>>,
    open: Opener,
    want_key: Arc<AtomicBool>,
    pub preview: Slot,
    capture: Mutex<Option<Capture>>,
}

impl Outgoing {
    pub fn new(open: Opener) -> Self {
        let (tx, rx) = async_channel::bounded(QUEUE);
        Outgoing {
            tx,
            rx,
            open,
            want_key: Arc::new(AtomicBool::new(false)),
            preview: Arc::default(),
            capture: Mutex::new(None),
        }
    }

    /// What the engine reads: one access unit per item, RTP_STRIDE apart.
    pub fn frames(&self) -> async_channel::Receiver<Vec<u8>> {
        self.rx.clone()
    }

    /// The far side lost the picture: send an IDR next.
    pub fn request_keyframe(&self) {
        self.want_key.store(true, Ordering::Relaxed);
    }

    pub fn camera_on(&self) -> bool {
        self.capture.lock().unwrap().as_ref().is_some_and(|c| !c.thread.is_finished())
    }

    /// Opens the camera and starts sending. Errors (no camera, in use)
    /// come back here so the UI can say so.
    pub fn start_camera(&self) -> Result<(), String> {
        let mut cap = self.capture.lock().unwrap();
        if cap.as_ref().is_some_and(|c| !c.thread.is_finished()) {
            return Ok(());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (open, tx, key, preview, halt) =
            (self.open.clone(), self.tx.clone(), self.want_key.clone(), self.preview.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("call-camera".into())
            .spawn(move || run_camera(&*open, &tx, &key, &preview, &halt, ready_tx))
            .map_err(|e| e.to_string())?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                *cap = Some(Capture { stop, thread });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err("camera thread ended".into())
            }
        }
    }

    /// Releases the camera and the encoder. The call keeps going.
    pub fn stop_camera(&self) {
        if let Some(c) = self.capture.lock().unwrap().take() {
            c.stop.store(true, Ordering::Relaxed);
            let _ = c.thread.join();
        }
        *self.preview.lock().unwrap() = None;
    }

    /// Camera on/off button. Returns whether it is on now.
    pub fn toggle_camera(&self) -> Result<bool, String> {
        if self.camera_on() {
            self.stop_camera();
            Ok(false)
        } else {
            self.start_camera().map(|()| true)
        }
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        self.stop_camera();
        self.tx.close();
    }
}

fn run_camera(
    open: &(dyn Fn() -> Result<Box<dyn Grabber>, String> + Send + Sync),
    tx: &async_channel::Sender<Vec<u8>>,
    want_key: &AtomicBool,
    preview_slot: &Slot,
    stop: &AtomicBool,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let opened = open().and_then(|cam| new_encoder().map(|enc| (cam, enc)));
    let (mut cam, mut enc) = match opened {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let step = Duration::from_secs(1) / FPS;
    let mut next = Instant::now();
    let mut n = 0u64;
    let mut fails = 0;
    while !stop.load(Ordering::Relaxed) && !tx.is_closed() {
        let yuv = match cam.grab() {
            Ok(y) => {
                fails = 0;
                y
            }
            Err(e) => {
                fails += 1;
                log::warn!("camera frame: {e}");
                if fails > 30 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
                continue;
            }
        };
        // Cameras often run at 30 fps: keep one frame in two.
        let now = Instant::now();
        if now < next {
            continue;
        }
        next = (next + step).max(now - step);
        *preview_slot.lock().unwrap() = Some(preview(&yuv));
        let key = n == 0 || want_key.swap(false, Ordering::Relaxed);
        match encode(&mut enc, &yuv, n, key) {
            Ok(Some((au, _))) => {
                counts::ENCODED.fetch_add(1, Ordering::Relaxed);
                // A full queue means the network is behind: drop this frame,
                // and send a keyframe next so the far side recovers.
                if tx.try_send(au).is_err() && !tx.is_closed() {
                    counts::QUEUE_FULL.fetch_add(1, Ordering::Relaxed);
                    want_key.store(true, Ordering::Relaxed);
                }
            }
            Ok(None) => {}
            Err(e) => log::warn!("video encode: {e}"),
        }
        n += 1;
    }
    // cam and enc drop here: camera released.
}

// ---------------------------------------------------------------- incoming

/// The other side's video: a decoder thread that keeps only the newest
/// picture in `frame`. It ends when the sender side is dropped.
pub struct Incoming {
    tx: async_channel::Sender<VideoFrame>,
    pub frame: Slot,
    thread: Option<JoinHandle<()>>,
}

impl Incoming {
    pub fn start() -> Self {
        let (tx, rx) = async_channel::bounded::<VideoFrame>(4);
        let frame: Slot = Arc::default();
        let out = frame.clone();
        let thread = std::thread::Builder::new()
            .name("call-video-in".into())
            .spawn(move || run_decoder(&rx, &out))
            .ok();
        Incoming { tx, frame, thread }
    }

    /// Where received access units go.
    pub fn sender(&self) -> async_channel::Sender<VideoFrame> {
        self.tx.clone()
    }

    pub fn take_frame(&self) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
        self.frame.lock().unwrap().take()
    }
}

// ---------------------------------------------------------------- engine ports

/// Both directions of one call's video.
pub struct CallVideo {
    pub out: Arc<Outgoing>,
    pub inc: Incoming,
}

impl CallVideo {
    pub fn new(open: Opener) -> Self {
        CallVideo { out: Arc::new(Outgoing::new(open)), inc: Incoming::start() }
    }

    /// The source and sink handed to the voip engine.
    pub fn ports(&self) -> (Source, Sink) {
        (Source(self.out.clone()), Sink(self.inc.sender()))
    }
}

pub struct Source(Arc<Outgoing>);

impl VideoSource for Source {
    fn frames(&self) -> async_channel::Receiver<Vec<u8>> {
        self.0.frames()
    }
    fn rtp_timestamp_stride(&self) -> u32 {
        RTP_STRIDE
    }
}

pub struct Sink(async_channel::Sender<VideoFrame>);

impl VideoSink for Sink {
    fn playout(&self) -> async_channel::Sender<VideoFrame> {
        self.0.clone()
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        self.tx.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        *self.frame.lock().unwrap() = None;
    }
}

fn run_decoder(rx: &async_channel::Receiver<VideoFrame>, out: &Slot) {
    let Ok(mut dec) = openh264::decoder::Decoder::with_api_config(
        openh264::OpenH264API::from_source(),
        openh264::decoder::DecoderConfig::new(),
    ) else {
        log::warn!("no H.264 decoder for call video");
        return;
    };
    // After a loss, wait for a keyframe rather than show smeared pictures.
    let mut synced = false;
    while let Ok(au) = rx.recv_blocking() {
        counts::RECEIVED.fetch_add(1, Ordering::Relaxed);
        if au.keyframe {
            counts::RECEIVED_KEY.fetch_add(1, Ordering::Relaxed);
        }
        // Behind? Skip to the newest keyframe-safe unit.
        if !au.keyframe && !synced {
            counts::SKIPPED_WAITING_KEY.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        match dec.decode(&au.data) {
            Ok(Some(yuv)) => {
                counts::DECODED.fetch_add(1, Ordering::Relaxed);
                synced = true;
                let turn = (au.orientation as u32 % 4) * 90;
                *out.lock().unwrap() = Some(crate::video::to_rgb_max(&yuv, turn, crate::video::MAX_SIDE));
            }
            Ok(None) => synced |= au.keyframe,
            Err(e) => {
                counts::DECODE_ERRORS.fetch_add(1, Ordering::Relaxed);
                log::debug!("call video decode: {e}");
                synced = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(data: Vec<u8>, keyframe: bool, orientation: u8) -> VideoFrame {
        VideoFrame::builder().data(data).keyframe(keyframe).orientation(orientation).timestamp(0).generation(0).build()
    }

    /// A fake camera: a moving YUYV gradient, at most `limit` frames.
    struct Fake {
        n: usize,
        limit: usize,
    }

    impl Grabber for Fake {
        fn grab(&mut self) -> Result<openh264::formats::YUVBuffer, String> {
            if self.n >= self.limit {
                return Err("unplugged".into());
            }
            self.n += 1;
            std::thread::sleep(Duration::from_millis(33));
            let (w, h) = (1280, 720);
            let mut b = vec![0u8; w * h * 2];
            for (i, p) in b.chunks_mut(2).enumerate() {
                p[0] = ((i % w + self.n * 8) % 220 + 16) as u8;
                p[1] = ((i / w) % 200 + 28) as u8;
            }
            to_i420(&Raw::Yuyv(&b), w, h)
        }
    }

    fn fake(limit: usize) -> Opener {
        Arc::new(move || Ok(Box::new(Fake { n: 0, limit }) as Box<dyn Grabber>))
    }

    #[test]
    fn layouts_scale_to_call_size() {
        let y = to_i420(&Raw::Yuyv(&vec![100; 1280 * 720 * 2]), 1280, 720).unwrap();
        use openh264::formats::YUVSource;
        assert_eq!(y.dimensions(), (640, 360));
        assert_eq!(to_i420(&Raw::Nv12(&vec![0; 320 * 240 * 3 / 2]), 320, 240).unwrap().dimensions(), (320, 240));
        assert_eq!(to_i420(&Raw::Rgb(&vec![0; 1920 * 1080 * 3]), 1920, 1080).unwrap().dimensions(), (640, 360));
        let white = to_i420(&Raw::Bgr(&[255; 8 * 8 * 3]), 8, 8).unwrap();
        assert_eq!(white.y()[0], 235);
        assert_eq!(white.u()[0], 128);
        assert!(to_i420(&Raw::Yuyv(&[0; 10]), 640, 480).is_err());
    }

    #[test]
    fn camera_encodes_decodes_and_turns_off() {
        let out = Outgoing::new(fake(1000));
        assert!(!out.camera_on());
        assert!(out.toggle_camera().unwrap());
        let frames = out.frames();
        let first = frames.recv_blocking().unwrap();
        assert!(first.starts_with(&[0, 0, 0, 1]), "Annex-B start code");
        assert_eq!(first[4] & 0x1f, 7, "first unit opens with SPS");
        assert!(out.preview.lock().unwrap().as_ref().is_some_and(|p| p.width() == PREVIEW_SIDE as u32));

        // Through the receiving side, as the engine would deliver it.
        let inc = Incoming::start();
        let tx = inc.sender();
        tx.send_blocking(au(first, true, 0)).unwrap();
        for _ in 0..3 {
            let next = frames.recv_blocking().unwrap();
            tx.send_blocking(au(next, false, 1)).unwrap();
        }
        let t = Instant::now();
        let pic = loop {
            if let Some(p) = inc.take_frame() {
                break p;
            }
            assert!(t.elapsed() < Duration::from_secs(5), "no decoded picture");
            std::thread::sleep(Duration::from_millis(10));
        };
        // 640x360 turned a quarter: portrait.
        assert!(pic.height() > pic.width());

        assert!(!out.toggle_camera().unwrap());
        assert!(!out.camera_on());
        assert!(out.preview.lock().unwrap().is_none());
        while frames.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(150));
        assert!(frames.try_recv().is_err(), "nothing sent with the camera off");

        // Back on: a fresh encoder starts with a keyframe again.
        out.start_camera().unwrap();
        let again = frames.recv_blocking().unwrap();
        assert_eq!(again[4] & 0x1f, 7);
        drop(out);
        while frames.try_recv().is_ok() {}
        assert!(frames.is_closed(), "call over: channel closed");
    }

    #[test]
    fn missing_or_failing_camera_is_reported() {
        let none: Opener = Arc::new(|| Err("no camera".into()));
        let out = Outgoing::new(none);
        assert_eq!(out.start_camera(), Err("no camera".into()));
        assert!(!out.camera_on());

        // A camera that dies mid-call ends its thread on its own.
        let out = Outgoing::new(fake(3));
        out.start_camera().unwrap();
        let t = Instant::now();
        while out.camera_on() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn decoder_waits_for_a_keyframe() {
        let inc = Incoming::start();
        inc.sender().send_blocking(au(vec![0, 0, 0, 1, 0x41, 1, 2, 3], false, 0)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(inc.take_frame().is_none());
    }
}
