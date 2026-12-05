//! Voice notes: Ogg/Opus encoding and decoding, waveforms and the small
//! sample-rate helpers that recording, playback and transcription share.
//!
//! WhatsApp voice notes ("PTT") are mono Ogg/Opus files with a 64-value
//! waveform (0–100) in the message. Everything here is pure Rust (opus-rs,
//! ogg) so the Windows build needs no C toolchain extras.

use std::io::Cursor;

use ogg::writing::PacketWriteEndInfo;
use opus_rs::{Application, OpusDecoder, OpusEncoder};

/// Rate voice notes are recorded and encoded at; also what Whisper wants.
pub const VOICE_RATE: u32 = 16_000;
/// Opus granule positions always count 48 kHz samples.
const GRANULE_RATE: u32 = 48_000;
/// 20 ms frames.
const FRAME: usize = (VOICE_RATE / 50) as usize;
const BITRATE: i32 = 24_000;
/// Bars in a WhatsApp waveform.
pub const WAVE_BARS: usize = 64;
pub const MIME: &str = "audio/ogg; codecs=opus";

/// Encodes mono samples at [`VOICE_RATE`] (±1.0) into an Ogg/Opus file.
pub fn encode_ogg(pcm: &[f32]) -> Result<Vec<u8>, String> {
    let mut enc = OpusEncoder::new(VOICE_RATE as i32, 1, Application::Voip).map_err(str::to_string)?;
    enc.bitrate_bps = BITRATE;
    let pre_skip = (enc.lookahead() as u32 * GRANULE_RATE / VOICE_RATE) as u16;
    let serial = 0x4841_4649; // "HAFI"

    let mut out = Vec::with_capacity(pcm.len() / 8 + 256);
    {
        let mut w = ogg::writing::PacketWriter::new(&mut out);
        w.write_packet(opus_head(1, pre_skip, VOICE_RATE), serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(|e| e.to_string())?;
        w.write_packet(opus_tags(), serial, PacketWriteEndInfo::EndPage, 0)
            .map_err(|e| e.to_string())?;

        // Pad so the decoder's look-ahead does not cut the last word.
        let total = pcm.len() + enc.lookahead();
        let frames = total.div_ceil(FRAME).max(1);
        let mut frame = vec![0f32; FRAME];
        let mut packet = vec![0u8; 1500];
        for i in 0..frames {
            frame.fill(0.0);
            let start = i * FRAME;
            if start < pcm.len() {
                let end = (start + FRAME).min(pcm.len());
                frame[..end - start].copy_from_slice(&pcm[start..end]);
            }
            let n = enc.encode(&frame, FRAME, &mut packet).map_err(str::to_string)?;
            let granule = pre_skip as u64 + ((i + 1) * FRAME) as u64 * (GRANULE_RATE / VOICE_RATE) as u64;
            let granule = granule.min(pre_skip as u64 + pcm.len() as u64 * 3);
            let last = i + 1 == frames;
            let info = if last {
                PacketWriteEndInfo::EndStream
            } else if (i + 1) % 50 == 0 {
                PacketWriteEndInfo::EndPage
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            w.write_packet(packet[..n].to_vec(), serial, info, granule).map_err(|e| e.to_string())?;
        }
    }
    Ok(out)
}

fn opus_head(channels: u8, pre_skip: u16, rate: u32) -> Vec<u8> {
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels);
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&rate.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes());
    h.push(0);
    h
}

fn opus_tags() -> Vec<u8> {
    let vendor = b"Hafif";
    let mut t = b"OpusTags".to_vec();
    t.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    t.extend_from_slice(vendor);
    t.extend_from_slice(&0u32.to_le_bytes());
    t
}

/// Decoded audio: mono samples at `rate`.
pub struct Pcm {
    pub samples: Vec<f32>,
    pub rate: u32,
}

impl Pcm {
    #[cfg(test)]
    pub fn seconds(&self) -> f32 {
        self.samples.len() as f32 / self.rate.max(1) as f32
    }
}

/// Decodes an Ogg/Opus file (any voice note) to mono 48 kHz samples.
pub fn decode_ogg(bytes: &[u8]) -> Result<Pcm, String> {
    let mut reader = ogg::reading::PacketReader::new(Cursor::new(bytes));
    let head = reader
        .read_packet()
        .map_err(|e| e.to_string())?
        .ok_or("boş dosya")?;
    if head.data.len() < 19 || &head.data[..8] != b"OpusHead" {
        return Err("Opus değil".into());
    }
    let channels = head.data[9].clamp(1, 2) as usize;
    let pre_skip = u16::from_le_bytes([head.data[10], head.data[11]]) as usize;
    let mut dec = OpusDecoder::new(GRANULE_RATE as i32, channels).map_err(str::to_string)?;
    // 120 ms is the longest Opus packet.
    let max = 5760;
    let mut buf = vec![0f32; max * channels];
    let mut samples = Vec::new();
    let mut last_granule = 0u64;
    let mut first = true;
    while let Some(p) = reader.read_packet().map_err(|e| e.to_string())? {
        if first {
            first = false;
            if p.data.starts_with(b"OpusTags") {
                continue;
            }
        }
        if p.data.is_empty() {
            continue;
        }
        let n = dec.decode(&p.data, max, &mut buf).map_err(str::to_string)?;
        if channels == 1 {
            samples.extend_from_slice(&buf[..n]);
        } else {
            samples.extend(buf[..n * 2].chunks_exact(2).map(|c| (c[0] + c[1]) * 0.5));
        }
        if p.last_in_page() {
            last_granule = p.absgp_page();
        }
    }
    let skip = pre_skip.min(samples.len());
    samples.drain(..skip);
    // The last granule position says where the real audio ends.
    if last_granule > pre_skip as u64 {
        let end = (last_granule - pre_skip as u64) as usize;
        if end < samples.len() {
            samples.truncate(end);
        }
    }
    Ok(Pcm { samples, rate: GRANULE_RATE })
}

/// Linear resampling, good enough for speech.
pub fn resample(pcm: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || pcm.is_empty() {
        return pcm.to_vec();
    }
    // Average neighbours first when shrinking, so high tones do not alias.
    let smoothed;
    let src = if to < from {
        let k = (from / to).max(1) as usize;
        smoothed = if k > 1 {
            (0..pcm.len())
                .map(|i| {
                    let a = i.saturating_sub(k / 2);
                    let b = (i + k.div_ceil(2)).min(pcm.len());
                    pcm[a..b].iter().sum::<f32>() / (b - a) as f32
                })
                .collect()
        } else {
            pcm.to_vec()
        };
        &smoothed[..]
    } else {
        pcm
    };
    let out_len = (src.len() as u64 * to as u64 / from as u64) as usize;
    let step = from as f64 / to as f64;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let j = pos as usize;
            let frac = (pos - j as f64) as f32;
            let a = src[j.min(src.len() - 1)];
            let b = src[(j + 1).min(src.len() - 1)];
            a + (b - a) * frac
        })
        .collect()
}

/// WhatsApp-style waveform: [`WAVE_BARS`] loudness values from 0 to 100.
pub fn waveform(pcm: &[f32]) -> Vec<u8> {
    if pcm.is_empty() {
        return vec![0; WAVE_BARS];
    }
    let rms: Vec<f32> = (0..WAVE_BARS)
        .map(|i| {
            let a = i * pcm.len() / WAVE_BARS;
            let b = ((i + 1) * pcm.len() / WAVE_BARS).max(a + 1).min(pcm.len());
            let part = &pcm[a.min(b - 1)..b];
            (part.iter().map(|s| s * s).sum::<f32>() / part.len() as f32).sqrt()
        })
        .collect();
    let peak = rms.iter().cloned().fold(0f32, f32::max);
    if peak < 1e-4 {
        return vec![0; WAVE_BARS];
    }
    rms.iter().map(|v| ((v / peak) * 100.0).round().clamp(0.0, 100.0) as u8).collect()
}

/// Bar heights for the UI (0.0–1.0), always [`WAVE_BARS`] long, with a
/// small floor so silence still shows a line.
pub fn bars(wave: &[u8]) -> Vec<f32> {
    if wave.is_empty() {
        // Unknown waveform: a gentle fixed pattern.
        return (0..WAVE_BARS).map(|i| 0.25 + 0.2 * ((i as f32) * 0.7).sin().abs()).collect();
    }
    (0..WAVE_BARS)
        .map(|i| {
            let v = wave[i * wave.len() / WAVE_BARS] as f32 / 100.0;
            v.clamp(0.0, 1.0).max(0.08)
        })
        .collect()
}

/// "0:07", "1:05".
pub fn clock(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// 16-bit mono WAV, the input format of whisper.cpp.
pub fn wav(pcm: &[f32], rate: u32) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f32, hz: f32, rate: u32) -> Vec<f32> {
        (0..(secs * rate as f32) as usize)
            .map(|i| 0.4 * (i as f32 * hz * std::f32::consts::TAU / rate as f32).sin())
            .collect()
    }

    /// Strength of `hz` in `pcm` (Goertzel), normalised by length.
    fn power_at(pcm: &[f32], hz: f32, rate: u32) -> f32 {
        let w = std::f32::consts::TAU * hz / rate as f32;
        let (mut s1, mut s2) = (0f32, 0f32);
        for x in pcm {
            let s = x + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2).sqrt() / pcm.len() as f32
    }

    #[test]
    fn ogg_roundtrip_keeps_length_and_pitch() {
        let pcm = tone(1.5, 440.0, VOICE_RATE);
        let ogg = encode_ogg(&pcm).unwrap();
        assert!(ogg.starts_with(b"OggS"));
        // 24 kbit/s for 1.5 s plus headers.
        assert!(ogg.len() < 8_000, "{} bytes", ogg.len());
        let back = decode_ogg(&ogg).unwrap();
        assert_eq!(back.rate, 48_000);
        assert!((back.seconds() - 1.5).abs() < 0.03, "{}", back.seconds());
        let p440 = power_at(&back.samples, 440.0, back.rate);
        let p1000 = power_at(&back.samples, 1000.0, back.rate);
        assert!(p440 > 0.1, "440 Hz too weak: {p440}");
        assert!(p440 > 20.0 * p1000, "{p440} vs {p1000}");
    }

    #[test]
    fn ogg_of_silence_and_of_nothing() {
        let back = decode_ogg(&encode_ogg(&[]).unwrap()).unwrap();
        assert!(back.samples.len() < 2000);
        let quiet = decode_ogg(&encode_ogg(&vec![0.0; 16_000]).unwrap()).unwrap();
        assert!(quiet.samples.iter().all(|s| s.abs() < 0.01));
    }

    #[test]
    fn decode_rejects_other_files() {
        assert!(decode_ogg(b"not an ogg file").is_err());
        assert!(decode_ogg(&[]).is_err());
    }

    /// ffmpeg (real libopus) must be able to play what we send, because the
    /// other side is the official app. Skipped where ffmpeg is missing.
    #[test]
    fn ffmpeg_decodes_our_file() {
        let Ok(out) = std::process::Command::new("ffmpeg").arg("-version").output() else { return };
        if !out.status.success() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("hafif-ff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.ogg");
        let dst = dir.join("a.raw");
        std::fs::write(&src, encode_ogg(&tone(2.0, 300.0, VOICE_RATE)).unwrap()).unwrap();
        let st = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-c:a", "libopus", "-i"])
            .arg(&src)
            .args(["-f", "f32le", "-ac", "1", "-ar", "16000"])
            .arg(&dst)
            .status()
            .unwrap();
        if !st.success() {
            // Build without libopus: fall back to ffmpeg's own decoder.
            let st = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&src)
                .args(["-f", "f32le", "-ac", "1", "-ar", "16000"])
                .arg(&dst)
                .status()
                .unwrap();
            assert!(st.success());
        }
        let raw = std::fs::read(&dst).unwrap();
        let pcm: Vec<f32> = raw.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let secs = pcm.len() as f32 / 16_000.0;
        assert!((secs - 2.0).abs() < 0.05, "{secs}");
        assert!(power_at(&pcm, 300.0, 16_000) > 0.1);

        // And the other way: what phones send (libopus, 48 kHz, stereo too).
        for (rate, ch) in [("48000", "1"), ("16000", "1"), ("48000", "2")] {
            let wav_in = dir.join("in.wav");
            std::fs::write(&wav_in, wav(&tone(1.0, 500.0, 16_000), 16_000)).unwrap();
            let theirs = dir.join("theirs.ogg");
            let st = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&wav_in)
                .args(["-c:a", "libopus", "-b:a", "32k", "-ar", rate, "-ac", ch])
                .arg(&theirs)
                .status()
                .unwrap();
            if !st.success() {
                break; // no libopus encoder in this ffmpeg
            }
            let back = decode_ogg(&std::fs::read(&theirs).unwrap()).unwrap();
            assert!((back.seconds() - 1.0).abs() < 0.05, "{rate}/{ch}: {}", back.seconds());
            assert!(power_at(&back.samples, 500.0, back.rate) > 0.1, "{rate}/{ch}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resample_changes_length_and_keeps_tone() {
        let pcm = tone(1.0, 200.0, 48_000);
        let down = resample(&pcm, 48_000, 16_000);
        assert_eq!(down.len(), 16_000);
        assert!(power_at(&down, 200.0, 16_000) > 0.15);
        let up = resample(&down, 16_000, 44_100);
        assert_eq!(up.len(), 44_100);
        assert_eq!(resample(&pcm, 48_000, 48_000).len(), pcm.len());
        assert!(resample(&[], 1, 2).is_empty());
    }

    #[test]
    fn waveform_follows_loudness() {
        let mut pcm = vec![0.0; 16_000];
        pcm.extend(tone(1.0, 300.0, 16_000));
        let w = waveform(&pcm);
        assert_eq!(w.len(), WAVE_BARS);
        assert!(w[..30].iter().all(|v| *v == 0));
        assert!(w[34..].iter().all(|v| *v > 90));
        assert_eq!(waveform(&[]), vec![0; WAVE_BARS]);
        assert_eq!(waveform(&[0.0; 100]), vec![0; WAVE_BARS]);
    }

    #[test]
    fn bars_scale_and_fill() {
        let b = bars(&[0, 50, 100]);
        assert_eq!(b.len(), WAVE_BARS);
        assert!((b[0] - 0.08).abs() < 1e-6);
        assert!((b[WAVE_BARS - 1] - 1.0).abs() < 1e-6);
        assert_eq!(bars(&[]).len(), WAVE_BARS);
    }

    #[test]
    fn clock_format() {
        assert_eq!(clock(7), "0:07");
        assert_eq!(clock(65), "1:05");
    }

    #[test]
    fn wav_header() {
        let w = wav(&[0.0, 1.0, -1.0], 16_000);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(w.len(), 44 + 6);
        assert_eq!(i16::from_le_bytes([w[46], w[47]]), 32767);
    }
}
