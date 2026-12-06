//! Microphone recording and speaker playback through cpal (WASAPI on
//! Windows). cpal streams cannot move between threads on every platform, so
//! each recording and each playback owns a small thread that holds its stream.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};

use crate::voice::{self, VOICE_RATE};

/// Longest voice note we keep recording (WhatsApp allows far more, but a
/// desktop note this long is almost certainly a forgotten recording).
pub const MAX_RECORD_SECS: u64 = 15 * 60;

pub struct Recording {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    buf: Arc<Mutex<Vec<f32>>>,
    rate: u32,
    level: Arc<AtomicU32>,
    started: Instant,
}

impl Recording {
    /// Loudness of the last few milliseconds, 0.0–1.0.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Stops and returns mono samples at [`VOICE_RATE`].
    pub fn finish(mut self) -> Vec<f32> {
        self.halt();
        let raw = std::mem::take(&mut *self.buf.lock().unwrap());
        voice::resample(&raw, self.rate, VOICE_RATE)
    }

    fn halt(&mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Starts recording from the default microphone.
pub fn record() -> Result<Recording, String> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let buf = Arc::new(Mutex::new(Vec::<f32>::new()));
    let level = Arc::new(AtomicU32::new(0));
    let (b, l) = (buf.clone(), level.clone());
    let thread = std::thread::Builder::new()
        .name("mikrofon".into())
        .spawn(move || {
            let stream = (|| {
                let host = cpal::default_host();
                let dev = host.default_input_device().ok_or("Mikrofon bulunamadı")?;
                let sup = dev.default_input_config().map_err(|e| format!("Mikrofon açılamadı: {e}"))?;
                let format = sup.sample_format();
                let config: StreamConfig = sup.config();
                let rate = config.sample_rate;
                let ch = config.channels as usize;
                let max = rate as usize * MAX_RECORD_SECS as usize;
                let stream = match format {
                    SampleFormat::F32 => input::<f32>(&dev, config, ch, max, b, l),
                    SampleFormat::I16 => input::<i16>(&dev, config, ch, max, b, l),
                    SampleFormat::I32 => input::<i32>(&dev, config, ch, max, b, l),
                    SampleFormat::U16 => input::<u16>(&dev, config, ch, max, b, l),
                    SampleFormat::U8 => input::<u8>(&dev, config, ch, max, b, l),
                    other => Err(format!("Desteklenmeyen mikrofon biçimi: {other}")),
                }?;
                stream.play().map_err(|e| format!("Mikrofon başlatılamadı: {e}"))?;
                Ok::<_, String>((stream, rate))
            })();
            match stream {
                Ok((stream, rate)) => {
                    let _ = ready_tx.send(Ok(rate));
                    let _ = stop_rx.recv_timeout(Duration::from_secs(MAX_RECORD_SECS + 5));
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let rate = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "Mikrofon yanıt vermedi".to_string())??;
    Ok(Recording { stop: stop_tx, thread: Some(thread), buf, rate, level, started: Instant::now() })
}

fn input<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    ch: usize,
    max: usize,
    buf: Arc<Mutex<Vec<f32>>>,
    level: Arc<AtomicU32>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            let mut peak = 0f32;
            let mut b = buf.lock().unwrap();
            for frame in data.chunks(ch.max(1)) {
                let s = frame.iter().map(|x| f32::from_sample(*x)).sum::<f32>() / frame.len() as f32;
                peak = peak.max(s.abs());
                if b.len() < max {
                    b.push(s);
                }
            }
            // Speech peaks rarely pass 0.5; scale so the meter moves.
            let shown = (peak * 2.0).min(1.0);
            let old = f32::from_bits(level.load(Ordering::Relaxed));
            level.store((old * 0.6 + shown * 0.4).to_bits(), Ordering::Relaxed);
        },
        |e| log::warn!("mikrofon hatası: {e}"),
        None,
    )
    .map_err(|e| format!("Mikrofon açılamadı: {e}"))
}

/// A voice note playing on the default speaker.
pub struct Playback {
    stop: mpsc::Sender<()>,
    pos: Arc<AtomicUsize>,
    paused: Arc<AtomicBool>,
    len: usize,
    rate: u32,
}

impl Playback {
    /// 0.0–1.0.
    pub fn progress(&self) -> f32 {
        if self.len == 0 {
            return 1.0;
        }
        (self.pos.load(Ordering::Relaxed) as f32 / self.len as f32).min(1.0)
    }

    /// Seconds played so far.
    pub fn position_secs(&self) -> u32 {
        (self.pos.load(Ordering::Relaxed).min(self.len) / self.rate.max(1) as usize) as u32
    }

    /// Exact position in seconds.
    pub fn seconds(&self) -> f64 {
        self.pos.load(Ordering::Relaxed).min(self.len) as f64 / self.rate.max(1) as f64
    }

    pub fn done(&self) -> bool {
        self.pos.load(Ordering::Relaxed) >= self.len
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Ordering::Relaxed);
    }

    pub fn seek(&self, frac: f32) {
        let to = (frac.clamp(0.0, 1.0) * self.len as f32) as usize;
        self.pos.store(to.min(self.len.saturating_sub(1)), Ordering::Relaxed);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

/// Plays mono samples from the start (or from `from`, 0.0–1.0).
pub fn play(pcm: &voice::Pcm, from: f32) -> Result<Playback, String> {
    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or("Hoparlör bulunamadı")?;
    let sup = dev.default_output_config().map_err(|e| format!("Hoparlör açılamadı: {e}"))?;
    let format = sup.sample_format();
    let config: StreamConfig = sup.config();
    let samples = Arc::new(voice::resample(&pcm.samples, pcm.rate, config.sample_rate));
    let len = samples.len();
    let rate = config.sample_rate;
    let pos = Arc::new(AtomicUsize::new((from.clamp(0.0, 1.0) * len as f32) as usize));
    let paused = Arc::new(AtomicBool::new(false));
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (p, pa) = (pos.clone(), paused.clone());
    std::thread::Builder::new()
        .name("hoparlör".into())
        .spawn(move || {
            let built = (|| {
                let s = match format {
                    SampleFormat::F32 => output::<f32>(&dev, config, samples, p, pa),
                    SampleFormat::I16 => output::<i16>(&dev, config, samples, p, pa),
                    SampleFormat::I32 => output::<i32>(&dev, config, samples, p, pa),
                    SampleFormat::U16 => output::<u16>(&dev, config, samples, p, pa),
                    SampleFormat::U8 => output::<u8>(&dev, config, samples, p, pa),
                    other => Err(format!("Desteklenmeyen hoparlör biçimi: {other}")),
                }?;
                s.play().map_err(|e| format!("Çalınamadı: {e}"))?;
                Ok::<_, String>(s)
            })();
            match built {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    // Ends on stop, or an hour later at most.
                    let _ = stop_rx.recv_timeout(Duration::from_secs(3600));
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "Hoparlör yanıt vermedi".to_string())??;
    Ok(Playback { stop: stop_tx, pos, paused, len, rate })
}

fn output<T>(
    dev: &cpal::Device,
    config: StreamConfig,
    samples: Arc<Vec<f32>>,
    pos: Arc<AtomicUsize>,
    paused: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let ch = config.channels as usize;
    dev.build_output_stream::<T, _, _>(
        config,
        move |out: &mut [T], _| {
            let mut i = pos.load(Ordering::Relaxed);
            let hold = paused.load(Ordering::Relaxed);
            for frame in out.chunks_mut(ch.max(1)) {
                let s = if hold || i >= samples.len() {
                    0.0
                } else {
                    i += 1;
                    samples[i - 1]
                };
                let v = T::from_sample(s);
                frame.fill(v);
            }
            pos.store(i, Ordering::Relaxed);
        },
        |e| log::warn!("hoparlör hatası: {e}"),
        None,
    )
    .map_err(|e| format!("Hoparlör açılamadı: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Containers have no sound card: both calls must fail cleanly, not
    /// hang or panic.
    #[test]
    fn no_device_is_an_error_not_a_hang() {
        let start = Instant::now();
        let _ = record().map(|r| r.finish());
        let pcm = voice::Pcm { samples: vec![0.0; 100], rate: 16_000 };
        let _ = play(&pcm, 0.0);
        assert!(start.elapsed() < Duration::from_secs(12));
    }
}
