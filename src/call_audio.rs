//! Sound for calls (#19): the default microphone and speaker through cpal,
//! turned into the 16 kHz mono 60 ms frames whatsapp-rust's call engine
//! takes and gives (`AudioSource` / `AudioSink`). Each stream lives on its
//! own small thread, like `audio_io`; dropping [`CallAudio`] stops both and
//! frees the devices.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};

/// Rate of call audio.
pub const CALL_RATE: u32 = 16_000;
/// Samples per frame: 60 ms at 16 kHz.
pub const FRAME: usize = 960;
/// Speaker buffer cap: older sound is dropped so delay cannot grow.
const MAX_BUFFER_MS: usize = 240;

/// Microphone frames for the engine.
pub struct Mic(pub async_channel::Receiver<Vec<i16>>);
/// Where the engine puts decoded frames for the speaker.
pub struct Speaker(pub async_channel::Sender<Vec<i16>>);

impl whatsapp_rust::voip::AudioSource for Mic {
    fn frames(&self) -> async_channel::Receiver<Vec<i16>> {
        self.0.clone()
    }
}

impl whatsapp_rust::voip::AudioSink for Speaker {
    fn playout(&self) -> async_channel::Sender<Vec<i16>> {
        self.0.clone()
    }
}

/// Linear resampler that keeps its place across chunks, so frame edges do
/// not click.
pub struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to.max(1) as f64, pos: 0.0, last: 0.0 }
    }

    /// Appends the resampled `input` to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        // pos is measured from the sample before input[0] (self.last).
        let n = input.len() as f64;
        while self.pos < n {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let i = i as usize;
            let a = if i == 0 { self.last } else { input[i - 1] };
            let b = input[i];
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= n;
        if let Some(&l) = input.last() {
            self.last = l;
        }
    }
}

/// Cuts a stream of samples into engine frames.
#[derive(Default)]
pub struct Framer {
    buf: Vec<i16>,
}

impl Framer {
    pub fn push(&mut self, samples: &[f32], mut emit: impl FnMut(Vec<i16>)) {
        for &s in samples {
            self.buf.push((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16);
            if self.buf.len() == FRAME {
                emit(std::mem::replace(&mut self.buf, Vec::with_capacity(FRAME)));
            }
        }
    }
}

/// Microphone and speaker of a running call.
pub struct CallAudio {
    muted: Arc<AtomicBool>,
    stops: Vec<mpsc::Sender<()>>,
}

impl CallAudio {
    /// Opens both devices. The returned ends go to `.audio_opus(mic, speaker)`.
    /// A missing device is not fatal: that side stays silent and the error is
    /// returned next to the ends so the screen can say so.
    pub fn start(muted: bool) -> (Self, Mic, Speaker, Option<String>) {
        let (mic_tx, mic_rx) = async_channel::bounded::<Vec<i16>>(8);
        let (spk_tx, spk_rx) = async_channel::bounded::<Vec<i16>>(16);
        let muted = Arc::new(AtomicBool::new(muted));
        let mut stops = Vec::new();
        let mut err = None;
        match open(Side::Mic(mic_tx, muted.clone())) {
            Ok(s) => stops.push(s),
            Err(e) => err = Some(e),
        }
        match open(Side::Speaker(spk_rx)) {
            Ok(s) => stops.push(s),
            Err(e) => err = err.or(Some(e)),
        }
        (Self { muted, stops }, Mic(mic_rx), Speaker(spk_tx), err)
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
    }
}

impl Drop for CallAudio {
    fn drop(&mut self) {
        for s in &self.stops {
            let _ = s.send(());
        }
    }
}

enum Side {
    Mic(async_channel::Sender<Vec<i16>>, Arc<AtomicBool>),
    Speaker(async_channel::Receiver<Vec<i16>>),
}

/// Starts one stream on its own thread; the returned sender stops it.
fn open(side: Side) -> Result<mpsc::Sender<()>, String> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let name = if matches!(side, Side::Mic(..)) { "arama-mikrofon" } else { "arama-hoparlör" };
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let built = build(side);
            match built {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    // A call longer than a day is a forgotten one.
                    let _ = stop_rx.recv_timeout(Duration::from_secs(24 * 3600));
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    ready_rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "Ses aygıtı yanıt vermedi".to_string())??;
    Ok(stop_tx)
}

fn build(side: Side) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    match side {
        Side::Mic(tx, muted) => {
            let dev = host.default_input_device().ok_or("Mikrofon bulunamadı")?;
            let sup = dev.default_input_config().map_err(|e| format!("Mikrofon açılamadı: {e}"))?;
            let format = sup.sample_format();
            let config: StreamConfig = sup.config();
            let s = match format {
                SampleFormat::F32 => mic::<f32>(&dev, config, tx, muted),
                SampleFormat::I16 => mic::<i16>(&dev, config, tx, muted),
                SampleFormat::I32 => mic::<i32>(&dev, config, tx, muted),
                SampleFormat::U16 => mic::<u16>(&dev, config, tx, muted),
                SampleFormat::U8 => mic::<u8>(&dev, config, tx, muted),
                other => Err(format!("Desteklenmeyen mikrofon biçimi: {other}")),
            }?;
            s.play().map_err(|e| format!("Mikrofon başlatılamadı: {e}"))?;
            Ok(s)
        }
        Side::Speaker(rx) => {
            let dev = host.default_output_device().ok_or("Hoparlör bulunamadı")?;
            let sup = dev.default_output_config().map_err(|e| format!("Hoparlör açılamadı: {e}"))?;
            let format = sup.sample_format();
            let config: StreamConfig = sup.config();
            let buf = Arc::new(Mutex::new(VecDeque::<f32>::new()));
            pump(rx, buf.clone(), config.sample_rate);
            let s = match format {
                SampleFormat::F32 => speaker::<f32>(&dev, config, buf),
                SampleFormat::I16 => speaker::<i16>(&dev, config, buf),
                SampleFormat::I32 => speaker::<i32>(&dev, config, buf),
                SampleFormat::U16 => speaker::<u16>(&dev, config, buf),
                SampleFormat::U8 => speaker::<u8>(&dev, config, buf),
                other => Err(format!("Desteklenmeyen hoparlör biçimi: {other}")),
            }?;
            s.play().map_err(|e| format!("Hoparlör başlatılamadı: {e}"))?;
            Ok(s)
        }
    }
}

fn mic<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    tx: async_channel::Sender<Vec<i16>>,
    muted: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = (config.channels as usize).max(1);
    let mut rs = Resampler::new(config.sample_rate, CALL_RATE);
    let mut framer = Framer::default();
    let mut mono = Vec::new();
    let mut out = Vec::new();
    dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            let silent = muted.load(Ordering::Relaxed);
            mono.clear();
            mono.extend(data.chunks(ch).map(|f| {
                if silent {
                    0.0
                } else {
                    f.iter().map(|x| f32::from_sample(*x)).sum::<f32>() / f.len() as f32
                }
            }));
            out.clear();
            rs.push(&mono, &mut out);
            // A full queue means the engine is behind: drop, never block the
            // audio thread.
            framer.push(&out, |f| {
                let _ = tx.try_send(f);
            });
        },
        |e| log::warn!("arama mikrofonu: {e}"),
        None,
    )
    .map_err(|e| format!("Mikrofon açılamadı: {e}"))
}

/// Moves engine frames into the speaker buffer at the device's rate.
fn pump(rx: async_channel::Receiver<Vec<i16>>, buf: Arc<Mutex<VecDeque<f32>>>, rate: u32) {
    let _ = std::thread::Builder::new().name("arama-ses".into()).spawn(move || {
        let mut rs = Resampler::new(CALL_RATE, rate);
        let cap = rate as usize * MAX_BUFFER_MS / 1000;
        let mut f = Vec::with_capacity(FRAME);
        let mut out = Vec::new();
        // Ends when the engine drops its sender at the end of the call.
        while let Ok(frame) = rx.recv_blocking() {
            f.clear();
            f.extend(frame.iter().map(|s| *s as f32 / i16::MAX as f32));
            out.clear();
            rs.push(&f, &mut out);
            let mut b = buf.lock().unwrap();
            b.extend(out.iter().copied());
            while b.len() > cap {
                b.pop_front();
            }
        }
    });
}

fn speaker<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    buf: Arc<Mutex<VecDeque<f32>>>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = (config.channels as usize).max(1);
    dev.build_output_stream::<T, _, _>(
        config,
        move |out: &mut [T], _| {
            let mut b = buf.lock().unwrap();
            for frame in out.chunks_mut(ch) {
                frame.fill(T::from_sample(b.pop_front().unwrap_or(0.0)));
            }
        },
        |e| log::warn!("arama hoparlörü: {e}"),
        None,
    )
    .map_err(|e| format!("Hoparlör açılamadı: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_keeps_length_across_chunks() {
        let mut rs = Resampler::new(48_000, CALL_RATE);
        let mut out = Vec::new();
        for _ in 0..100 {
            rs.push(&[0.5; 480], &mut out);
        }
        // 48 000 samples at 48 kHz are one second: 16 000 at 16 kHz.
        assert!((out.len() as i64 - 16_000).abs() <= 1, "{}", out.len());
        assert!(out[10..].iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn resampler_upsamples() {
        let mut rs = Resampler::new(CALL_RATE, 48_000);
        let mut out = Vec::new();
        rs.push(&[0.0; FRAME], &mut out);
        assert_eq!(out.len(), FRAME * 3);
    }

    #[test]
    fn framer_emits_whole_frames() {
        let mut f = Framer::default();
        let mut frames = Vec::new();
        f.push(&vec![1.0; FRAME * 2 + 10], |x| frames.push(x));
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|x| x.len() == FRAME && x[0] == i16::MAX));
    }

    /// Containers have no sound card: starting must not hang or panic.
    #[test]
    fn no_device_is_not_fatal() {
        let start = std::time::Instant::now();
        let (audio, mic, spk, _err) = CallAudio::start(false);
        audio.set_muted(true);
        drop((audio, mic, spk));
        assert!(start.elapsed() < Duration::from_secs(12));
    }
}
