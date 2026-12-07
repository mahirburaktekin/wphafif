//! In-app video playback (MP4: H.264 picture, AAC sound).
//!
//! Picked to stay light and build anywhere without CMake: `mp4` (pure Rust)
//! reads the file, OpenH264 (compiled from source by `cc`) decodes the
//! picture, Symphonia (pure Rust) decodes the sound, cpal plays it.
//! One background thread decodes only the frame due next and scales it to at
//! most `MAX_SIDE`; frames that are already late are decoded but not
//! converted. Sound is the clock. Closing drops the thread, decoder and
//! sound. Anything the decoder can't read (HEVC, broken files) falls back to
//! the system player.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Rgb8Pixel, SharedPixelBuffer};

use crate::{AppWindow, VideoState};

/// Longest side of a shown frame, in pixels.
pub(crate) const MAX_SIDE: usize = 960;
/// A frame later than this is skipped rather than shown.
const LATE: f64 = 0.08;

// ---------------------------------------------------------------- picture

struct VideoTrack {
    reader: mp4::Mp4Reader<BufReader<File>>,
    id: u32,
    count: u32,
    timescale: f64,
    syncs: Vec<u32>,
    length_size: usize,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    /// Clockwise turn from the file's matrix: 0, 90, 180 or 270.
    turn: u32,
    duration: f64,
}

fn open_video(path: &Path) -> Result<VideoTrack, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let reader = mp4::Mp4Reader::read_header(BufReader::new(file), size).map_err(|e| e.to_string())?;
    let track = reader
        .tracks()
        .values()
        .find(|t| t.trak.mdia.minf.stbl.stsd.avc1.is_some())
        .ok_or("H.264 görüntü yok")?;
    let avcc = &track.trak.mdia.minf.stbl.stsd.avc1.as_ref().unwrap().avcc;
    let m = &track.trak.tkhd.matrix;
    let turn = match (m.a.signum(), m.b.signum(), m.c.signum(), m.d.signum()) {
        (0, 1, -1, 0) => 90,
        (-1, 0, 0, -1) => 180,
        (0, -1, 1, 0) => 270,
        _ => 0,
    };
    let timescale = track.timescale().max(1) as f64;
    let v = VideoTrack {
        id: track.track_id(),
        count: track.sample_count(),
        timescale,
        syncs: track.trak.mdia.minf.stbl.stss.as_ref().map(|s| s.entries.clone()).unwrap_or_default(),
        length_size: avcc.length_size_minus_one as usize + 1,
        sps: avcc.sequence_parameter_sets.iter().map(|p| p.bytes.clone()).collect(),
        pps: avcc.picture_parameter_sets.iter().map(|p| p.bytes.clone()).collect(),
        turn,
        duration: track.duration().as_secs_f64(),
        reader,
    };
    if v.count == 0 {
        return Err("boş video".into());
    }
    Ok(v)
}

impl VideoTrack {
    /// The sample to start from to show time `t`: the key frame before it.
    fn key_before(&self, t: f64) -> u32 {
        let guess = ((t / self.duration.max(0.001)) * self.count as f64) as u32 + 1;
        if self.syncs.is_empty() {
            return 1;
        }
        self.syncs.iter().copied().take_while(|&s| s <= guess).last().unwrap_or(1)
    }

    /// Sample `n` as Annex B (start codes, parameter sets before key frames)
    /// with its display time in seconds.
    fn sample(&mut self, n: u32, out: &mut Vec<u8>) -> Option<f64> {
        let s = self.reader.read_sample(self.id, n).ok()??;
        out.clear();
        if s.is_sync {
            for p in self.sps.iter().chain(&self.pps) {
                out.extend([0, 0, 0, 1]);
                out.extend(p);
            }
        }
        let mut b = &s.bytes[..];
        while b.len() > self.length_size {
            let len = b[..self.length_size].iter().fold(0usize, |a, &x| (a << 8) | x as usize);
            b = &b[self.length_size..];
            let len = len.min(b.len());
            out.extend([0, 0, 0, 1]);
            out.extend(&b[..len]);
            b = &b[len..];
        }
        Some((s.start_time as f64 + s.rendering_offset as f64) / self.timescale)
    }
}

/// YUV 4:2:0 to RGB, scaled down to `MAX_SIDE` and turned upright.
fn to_rgb(yuv: &impl openh264::formats::YUVSource, turn: u32) -> SharedPixelBuffer<Rgb8Pixel> {
    to_rgb_max(yuv, turn, MAX_SIDE)
}

/// As `to_rgb`, with the longest side at most `max_side`.
pub(crate) fn to_rgb_max(
    yuv: &impl openh264::formats::YUVSource,
    turn: u32,
    max_side: usize,
) -> SharedPixelBuffer<Rgb8Pixel> {
    let (w, h) = yuv.dimensions();
    let (sy, su, sv) = yuv.strides();
    let (yp, up, vp) = (yuv.y(), yuv.u(), yuv.v());
    let scale = (w.max(h) as f64 / max_side as f64).max(1.0);
    let (sw, sh) = (((w as f64 / scale) as usize).max(1), ((h as f64 / scale) as usize).max(1));
    let (ow, oh) = if turn % 180 == 90 { (sh, sw) } else { (sw, sh) };
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(ow as u32, oh as u32);
    let px = buf.make_mut_slice();
    for oy in 0..oh {
        for ox in 0..ow {
            // Where this output pixel sits in the upright, scaled picture.
            let (x, y) = match turn {
                90 => (oy, sh - 1 - ox),
                180 => (sw - 1 - ox, sh - 1 - oy),
                270 => (sw - 1 - oy, ox),
                _ => (ox, oy),
            };
            let (x, y) = (((x * w) / sw).min(w - 1), ((y * h) / sh).min(h - 1));
            let c = yp[y * sy + x] as i32 - 16;
            let d = up[(y / 2) * su + x / 2] as i32 - 128;
            let e = vp[(y / 2) * sv + x / 2] as i32 - 128;
            let r = (298 * c + 409 * e + 128) >> 8;
            let g = (298 * c - 100 * d - 208 * e + 128) >> 8;
            let b = (298 * c + 516 * d + 128) >> 8;
            px[oy * ow + ox] =
                Rgb8Pixel { r: r.clamp(0, 255) as u8, g: g.clamp(0, 255) as u8, b: b.clamp(0, 255) as u8 };
        }
    }
    buf
}

/// No flush after each packet: flushing early breaks streams that reorder
/// frames (Main/High profile).
fn new_decoder() -> Result<openh264::decoder::Decoder, String> {
    use openh264::decoder::{Decoder, DecoderConfig, Flush};
    let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    Decoder::with_api_config(openh264::OpenH264API::from_source(), config).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- sound

/// The whole sound track as mono samples; None if there is none.
fn decode_audio(path: &Path) -> Option<crate::voice::Pcm> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{CODEC_TYPE_AAC, DecoderOptions};
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = File::open(path).ok()?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp4");
    let mut format = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .ok()?
        .format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec == CODEC_TYPE_AAC)?.clone();
    let rate = track.codec_params.sample_rate?;
    let mut dec =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).ok()?;
    let mut samples = Vec::new();
    let mut tmp: Option<SampleBuffer<f32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track.id {
            continue;
        }
        let Ok(decoded) = dec.decode(&packet) else { continue };
        let spec = *decoded.spec();
        let ch = spec.channels.count().max(1);
        let buf = tmp.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if buf.capacity() < decoded.capacity() * ch {
            *buf = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        buf.copy_interleaved_ref(decoded);
        samples.extend(buf.samples().chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
    }
    (!samples.is_empty()).then_some(crate::voice::Pcm { samples, rate })
}

// ---------------------------------------------------------------- player

enum Ctl {
    Pause(bool),
    Seek(f64),
}

/// What the decoding thread hands to the UI.
#[derive(Default)]
struct Out {
    frame: Mutex<Option<SharedPixelBuffer<Rgb8Pixel>>>,
    /// Milliseconds.
    pos: AtomicU64,
    duration: AtomicU64,
    paused: AtomicBool,
    ended: AtomicBool,
    ready: AtomicBool,
    error: Mutex<Option<String>>,
    stop: AtomicBool,
    /// A first frame reached the screen (for the log).
    shown: AtomicBool,
}

pub struct Player {
    ctl: mpsc::Sender<Ctl>,
    out: Arc<Out>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.out.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Playback time: the speaker's position when there is sound, else a clock.
struct Clock {
    sound: Option<crate::audio_io::Playback>,
    started: Instant,
    base: f64,
    paused: bool,
}

impl Clock {
    fn now(&self) -> f64 {
        match &self.sound {
            Some(p) => p.seconds(),
            None if self.paused => self.base,
            None => self.base + self.started.elapsed().as_secs_f64(),
        }
    }
    fn pause(&mut self, p: bool) {
        if p == self.paused {
            return;
        }
        self.base = self.now();
        self.started = Instant::now();
        self.paused = p;
        if let Some(s) = &self.sound {
            s.set_paused(p);
        }
    }
    fn seek(&mut self, t: f64, duration: f64) {
        self.base = t;
        self.started = Instant::now();
        if let Some(s) = &self.sound {
            s.seek((t / duration.max(0.001)) as f32);
        }
    }
}

impl Player {
    pub fn start(path: PathBuf, sound: bool) -> Player {
        let out = Arc::new(Out::default());
        let (tx, rx) = mpsc::channel();
        let o = out.clone();
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                if let Err(e) = run(&path, sound, &o, rx) {
                    *o.error.lock().unwrap() = Some(e);
                }
            })
            .ok();
        Player { ctl: tx, out, thread }
    }

    fn take_frame(&self) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
        self.out.frame.lock().unwrap().take()
    }
}

fn run(path: &Path, want_sound: bool, out: &Out, rx: mpsc::Receiver<Ctl>) -> Result<(), String> {
    let mut v = open_video(path)?;
    let mut dec = new_decoder()?;
    let duration = v.duration;
    log::warn!(
        "video: {} kare, {:.1} sn, döndürme {}° ({})",
        v.count,
        duration,
        v.turn,
        path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
    );
    out.duration.store((duration * 1000.0) as u64, Ordering::Relaxed);
    let sound = if want_sound {
        decode_audio(path).and_then(|pcm| {
            crate::audio_io::play(&pcm, 0.0).map_err(|e| log::warn!("video sesi yok: {e}")).ok()
        })
    } else {
        None
    };
    let mut clock = Clock { sound, started: Instant::now(), base: 0.0, paused: false };

    let mut next = 1u32;
    let mut packet = Vec::new();
    // Display times of frames sent in but not out yet (B-frames come out
    // in display order, later than they go in).
    let mut pending: BTreeSet<u64> = BTreeSet::new();
    // Show nothing before this time (after a seek).
    let mut skip_before = 0.0f64;
    let mut decoded_any = false;
    let mut first = true;
    out.ready.store(true, Ordering::Relaxed);

    loop {
        if out.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Controls.
        let wait = if clock.paused || out.ended.load(Ordering::Relaxed) {
            Duration::from_millis(100)
        } else {
            Duration::ZERO
        };
        match rx.recv_timeout(wait) {
            Ok(Ctl::Pause(p)) => {
                clock.pause(p);
                out.paused.store(p, Ordering::Relaxed);
                continue;
            }
            Ok(Ctl::Seek(t)) => {
                let t = t.clamp(0.0, duration);
                clock.seek(t, duration);
                next = v.key_before(t);
                pending.clear();
                dec = new_decoder()?;
                skip_before = t - 0.001;
                out.ended.store(false, Ordering::Relaxed);
                out.pos.store((t * 1000.0) as u64, Ordering::Relaxed);
                first = true;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if (clock.paused && !first) || out.ended.load(Ordering::Relaxed) {
            continue;
        }
        let now = clock.now();
        out.pos.store((now.min(duration) * 1000.0) as u64, Ordering::Relaxed);

        if next > v.count {
            let sound_done = clock.sound.as_ref().is_none_or(|s| s.done());
            if now >= duration || sound_done {
                out.ended.store(true, Ordering::Relaxed);
                out.pos.store((duration * 1000.0) as u64, Ordering::Relaxed);
            } else {
                std::thread::sleep(Duration::from_millis(20));
            }
            continue;
        }

        let Some(pts) = v.sample(next, &mut packet) else {
            next += 1;
            continue;
        };
        next += 1;
        pending.insert((pts * 1_000_000.0) as u64);
        let frame = match dec.decode(&packet) {
            Ok(Some(yuv)) => Some(yuv),
            Ok(None) => None,
            Err(e) => {
                if !decoded_any && next > 30 {
                    return Err(format!("çözülemedi: {e}"));
                }
                None
            }
        };
        let Some(yuv) = frame else { continue };
        decoded_any = true;
        let shown_at = pending.pop_first().map(|x| x as f64 / 1_000_000.0).unwrap_or(pts);
        if shown_at < skip_before {
            continue;
        }
        let now = clock.now();
        if !first && shown_at < now - LATE {
            continue; // late: decoded, not drawn
        }
        let rgb = to_rgb(&yuv, v.turn);
        drop(yuv);
        if !first {
            // Wait for its time, still answering controls.
            loop {
                let ahead = shown_at - clock.now();
                if ahead <= 0.0 || out.stop.load(Ordering::Relaxed) || clock.paused {
                    break;
                }
                match rx.recv_timeout(Duration::from_secs_f64(ahead.min(0.02))) {
                    Ok(Ctl::Pause(p)) => {
                        clock.pause(p);
                        out.paused.store(p, Ordering::Relaxed);
                    }
                    Ok(Ctl::Seek(t)) => {
                        let t = t.clamp(0.0, duration);
                        clock.seek(t, duration);
                        next = v.key_before(t);
                        pending.clear();
                        dec = new_decoder()?;
                        skip_before = t - 0.001;
                        first = true;
                        break;
                    }
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
            if first {
                continue;
            }
        }
        if first && !out.shown.swap(true, Ordering::Relaxed) {
            log::warn!("video: ilk kare gösterildi ({}x{})", rgb.width(), rgb.height());
        }
        first = false;
        *out.frame.lock().unwrap() = Some(rgb);
    }
}

// ---------------------------------------------------------------- UI

struct Active {
    player: Player,
    path: PathBuf,
    _timer: slint::Timer,
    shown_error: bool,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
}

fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Plays `path` inside the window; on any failure opens the system player.
pub fn play(app: &AppWindow, path: &Path) {
    stop(app);
    let sound = std::env::var_os("HAFIF_VIDEO_MUTE").is_none();
    log::warn!("video: oynatılıyor {}", path.display());
    let player = Player::start(path.to_path_buf(), sound);
    let g = app.global::<VideoState>();
    g.set_active(true);
    g.set_playing(true);
    g.set_ended(false);
    g.set_progress(0.0);
    g.set_time("0:00".into());
    g.set_frame(Image::default());
    let timer = slint::Timer::default();
    let w = app.as_weak();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(33), move || {
        if let Some(app) = w.upgrade() {
            tick(&app);
        }
    });
    ACTIVE.with_borrow_mut(|a| {
        *a = Some(Active { player, path: path.to_path_buf(), _timer: timer, shown_error: false })
    });
}

fn tick(app: &AppWindow) {
    let g = app.global::<VideoState>();
    let failed = ACTIVE.with_borrow_mut(|a| {
        let a = a.as_mut()?;
        let o = &a.player.out;
        if let Some(e) = o.error.lock().unwrap().clone() {
            if a.shown_error {
                return None;
            }
            a.shown_error = true;
            return Some((e, a.path.clone()));
        }
        if let Some(f) = a.player.take_frame() {
            g.set_ratio((f.width() as f32 / f.height().max(1) as f32).clamp(0.1, 10.0));
            g.set_frame(Image::from_rgb8(f));
        }
        let (pos, dur) = (o.pos.load(Ordering::Relaxed), o.duration.load(Ordering::Relaxed));
        let ended = o.ended.load(Ordering::Relaxed);
        g.set_progress(if dur > 0 { (pos as f32 / dur as f32).min(1.0) } else { 0.0 });
        let time: slint::SharedString = format!("{} / {}", fmt_time(pos), fmt_time(dur)).into();
        if g.get_time() != time {
            g.set_time(time);
        }
        g.set_ended(ended);
        g.set_playing(!ended && !o.paused.load(Ordering::Relaxed));
        None
    });
    if let Some((e, path)) = failed {
        log::warn!("video oynatılamadı, sistem oynatıcısı açılıyor: {e}");
        stop(app);
        crate::ui::show_toast(app, "Bu video burada oynatılamadı, oynatıcıda açılıyor");
        let _ = opener::open(&path);
    }
}

/// Stops playback and frees the decoder, sound and last frame.
pub fn stop(app: &AppWindow) {
    let old = ACTIVE.with_borrow_mut(|a| a.take());
    if let Some(a) = &old {
        let o = &a.player.out;
        log::warn!(
            "video: kapatıldı, {} / {}{}",
            fmt_time(o.pos.load(Ordering::Relaxed)),
            fmt_time(o.duration.load(Ordering::Relaxed)),
            if o.shown.load(Ordering::Relaxed) { "" } else { " (hiç kare gösterilmedi)" }
        );
    }
    drop(old);
    let g = app.global::<VideoState>();
    g.set_active(false);
    g.set_playing(false);
    g.set_frame(Image::default());
}

pub fn install(app: &AppWindow) {
    let g = app.global::<VideoState>();
    g.on_toggle(|| {
        ACTIVE.with_borrow(|a| {
            let Some(a) = a else { return };
            let o = &a.player.out;
            if o.ended.load(Ordering::Relaxed) {
                let _ = a.player.ctl.send(Ctl::Seek(0.0));
                let _ = a.player.ctl.send(Ctl::Pause(false));
                o.paused.store(false, Ordering::Relaxed);
            } else {
                let p = !o.paused.load(Ordering::Relaxed);
                o.paused.store(p, Ordering::Relaxed);
                let _ = a.player.ctl.send(Ctl::Pause(p));
            }
        });
    });
    g.on_seek(|frac| {
        ACTIVE.with_borrow(|a| {
            let Some(a) = a else { return };
            let dur = a.player.out.duration.load(Ordering::Relaxed) as f64 / 1000.0;
            let _ = a.player.ctl.send(Ctl::Seek(frac.clamp(0.0, 1.0) as f64 * dur));
        });
    });
    let w = app.as_weak();
    g.on_close(move || {
        if let Some(app) = w.upgrade() {
            stop(&app);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes a short H.264 (High, with B-frames) + AAC clip with ffmpeg;
    /// None where ffmpeg is missing.
    fn sample() -> Option<PathBuf> {
        let dir = std::env::temp_dir().join(format!("hafif-video-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        // One file per call: tests run in parallel and would overwrite it.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let out = dir.join(format!("clip-{}.mp4", N.fetch_add(1, Ordering::Relaxed)));
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25:duration=2",
            ])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
            .args([
                "-c:v",
                "libx264",
                "-profile:v",
                "high",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&out)
            .status()
            .ok()?
            .success();
        ok.then_some(out)
    }

    #[test]
    fn decodes_picture_and_sound() {
        let Some(path) = sample() else {
            eprintln!("ffmpeg yok, atlandı");
            return;
        };
        let mut v = open_video(&path).unwrap();
        assert!((v.duration - 2.0).abs() < 0.2, "{}", v.duration);
        let mut dec = new_decoder().unwrap();
        let mut buf = Vec::new();
        let mut frames = 0;
        let mut last = None;
        for n in 1..=v.count {
            v.sample(n, &mut buf).unwrap();
            if let Ok(Some(yuv)) = dec.decode(&buf) {
                frames += 1;
                last = Some(to_rgb(&yuv, 0));
            }
        }
        assert!(frames >= 40, "{frames}");
        let f = last.unwrap();
        assert_eq!((f.width(), f.height()), (320, 240));
        let pcm = decode_audio(&path).unwrap();
        let secs = pcm.samples.len() as f32 / pcm.rate as f32;
        assert!((secs - 2.0).abs() < 0.2, "{secs}");
        assert!(pcm.samples.iter().any(|s| s.abs() > 0.1));
    }

    #[test]
    fn plays_seeks_and_ends_without_sound_device() {
        let Some(path) = sample() else { return };
        let p = Player::start(path, false);
        let t = Instant::now();
        let mut got = false;
        while t.elapsed() < Duration::from_secs(1) {
            got |= p.take_frame().is_some();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(got, "no frame");
        assert!(p.out.error.lock().unwrap().is_none());
        p.ctl.send(Ctl::Seek(1.5)).unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        assert!(p.out.ended.load(Ordering::Relaxed), "did not end");
    }

    #[test]
    fn turns_upright_and_rejects_bad_files() {
        if let Some(path) = sample() {
            // Shown turned a quarter left, as a phone might mark it.
            let turned = path.with_file_name("turned.mp4");
            let ok = std::process::Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-display_rotation", "90", "-i"])
                .arg(&path)
                .args(["-c", "copy"])
                .arg(&turned)
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                let mut v = open_video(&turned).unwrap();
                assert_eq!(v.turn, 270);
                let mut dec = new_decoder().unwrap();
                let mut buf = Vec::new();
                let f = (1..=v.count)
                    .find_map(|n| {
                        v.sample(n, &mut buf)?;
                        dec.decode(&buf).ok().flatten().map(|y| to_rgb(&y, v.turn))
                    })
                    .unwrap();
                assert_eq!((f.width(), f.height()), (240, 320));
            }
        }
        let junk = std::env::temp_dir().join("hafif-junk.mp4");
        std::fs::write(&junk, b"not a video").unwrap();
        assert!(open_video(&junk).is_err());
        let p = Player::start(junk, false);
        std::thread::sleep(Duration::from_millis(300));
        assert!(p.out.error.lock().unwrap().is_some());
    }
}
