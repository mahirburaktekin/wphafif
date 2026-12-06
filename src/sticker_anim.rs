//! Plays animated WebP stickers. Frames are decoded on a helper thread the
//! first time a sticker is on screen and kept for a few stickers only. The
//! bubble asks for the frame at its own clock, and that clock (a Slint
//! `Timer`) runs only while the bubble is scrolled into view: the message
//! list keeps a whole page of bubbles alive, so existing is not enough.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use image::AnimationDecoder;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Frames are scaled down to this many pixels per side (the bubble is 150
/// logical pixels wide).
const SIDE: u32 = 192;
/// At most this many frames per sticker; longer ones play their start.
/// One frame is 192 x 192 x 4 = 147 KB, plus its copy on the GPU.
const MAX_FRAMES: usize = 48;
/// Decoded stickers kept in memory; they play only under the pointer.
const KEEP: usize = 2;

pub struct Frames {
    pub frames: Vec<(SharedPixelBuffer<Rgba8Pixel>, u32)>,
}

/// Index of the frame shown `ms` milliseconds after the start, looping.
pub fn frame_index(delays: &[u32], ms: u64) -> usize {
    let total = delays.iter().sum::<u32>().max(1);
    let mut t = (ms % total as u64) as u32;
    for (i, d) in delays.iter().enumerate() {
        if t < *d {
            return i;
        }
        t -= d;
    }
    delays.len().saturating_sub(1)
}

/// Whether a WebP file is animated: the VP8X header's animation flag.
pub fn is_animated(head: &[u8]) -> bool {
    head.len() > 20 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" && &head[12..16] == b"VP8X" && head[20] & 0x02 != 0
}

pub fn file_is_animated(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 32];
    std::fs::File::open(path).and_then(|mut f| f.read(&mut head)).is_ok_and(|n| is_animated(&head[..n]))
}

/// Decodes the frames of an animated WebP, scaled to fit [`SIDE`].
pub fn decode(bytes: &[u8]) -> Result<Frames, String> {
    let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
    if !decoder.has_animation() {
        return Err("hareketsiz".into());
    }
    let mut frames = Vec::new();
    for f in decoder.into_frames().take(MAX_FRAMES) {
        let f = f.map_err(|e| e.to_string())?;
        let (num, den) = f.delay().numer_denom_ms();
        // Browsers treat very short delays as 100 ms; so does WhatsApp.
        let delay = if den == 0 { 100 } else { num / den };
        let delay = if delay < 20 { 100 } else { delay.min(2000) };
        let mut img = f.into_buffer();
        if img.width() > SIDE || img.height() > SIDE {
            img = image::imageops::resize(&img, SIDE, SIDE * img.height() / img.width().max(1), image::imageops::FilterType::Triangle);
        }
        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(img.as_raw(), img.width(), img.height());
        frames.push((buf, delay));
    }
    if frames.is_empty() {
        return Err("kare yok".into());
    }
    Ok(Frames { frames })
}

enum Entry {
    Loading,
    Failed,
    Ready { frames: Vec<Image>, delays: Vec<u32>, used: u64 },
}

thread_local! {
    static CACHE: RefCell<HashMap<String, Entry>> = RefCell::default();
    static USE: RefCell<u64> = const { RefCell::new(0) };
    /// Whether each sticker file is animated, by message id.
    static KIND: RefCell<HashMap<String, bool>> = RefCell::default();
}

/// Whether the sticker of message `id` (stored as `<stem>.webp` in `dir`)
/// moves. Remembered, so the file is read once.
pub fn animated(dir: &Path, id: &str) -> bool {
    if let Some(k) = KIND.with_borrow(|k| k.get(id).copied()) {
        return k;
    }
    let path = dir.join(format!("{}.webp", crate::backend::media_stem(id)));
    if !path.is_file() {
        return false;
    }
    let a = file_is_animated(&path);
    KIND.with_borrow_mut(|k| k.insert(id.to_string(), a));
    a
}

/// The frame of sticker `id` at `ms` milliseconds, or an empty image while
/// it is being decoded (the bubble then shows the still picture). Runs on
/// the UI thread.
pub fn frame(dir: &Path, id: &str, ms: i64) -> Image {
    let stamp = USE.with_borrow_mut(|u| {
        *u += 1;
        *u
    });
    let hit = CACHE.with_borrow_mut(|c| match c.get_mut(id) {
        Some(Entry::Ready { frames, delays, used }) => {
            *used = stamp;
            let i = frame_index(delays, ms.max(0) as u64);
            Some(frames.get(i).cloned().unwrap_or_default())
        }
        Some(_) => Some(Image::default()),
        None => {
            c.insert(id.to_string(), Entry::Loading);
            None
        }
    });
    if let Some(img) = hit {
        return img;
    }
    let path = dir.join(format!("{}.webp", crate::backend::media_stem(id)));
    let id = id.to_string();
    std::thread::spawn(move || {
        let decoded = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| decode(&b));
        let _ = slint::invoke_from_event_loop(move || store(id, decoded));
    });
    Image::default()
}

fn store(id: String, decoded: Result<Frames, String>) {
    CACHE.with_borrow_mut(|c| {
        let entry = match decoded {
            Ok(f) => {
                let delays = f.frames.iter().map(|x| x.1).collect();
                let frames = f.frames.into_iter().map(|(b, _)| Image::from_rgba8(b)).collect();
                Entry::Ready { frames, delays, used: USE.with_borrow(|u| *u) }
            }
            Err(e) => {
                log::debug!("sticker {id} not animated: {e}");
                Entry::Failed
            }
        };
        c.insert(id, entry);
        // Forget the stickers not shown for longest.
        let ready = c.values().filter(|e| matches!(e, Entry::Ready { .. })).count();
        if ready > KEEP {
            let mut used: Vec<(String, u64)> = c
                .iter()
                .filter_map(|(k, e)| match e {
                    Entry::Ready { used, .. } => Some((k.clone(), *used)),
                    _ => None,
                })
                .collect();
            used.sort_by_key(|x| x.1);
            for (k, _) in used.into_iter().take(ready - KEEP) {
                c.remove(&k);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANIM: &[u8] = include_bytes!("../assets/demo-anim.webp");

    #[test]
    fn recognises_and_decodes_animation() {
        assert!(is_animated(ANIM));
        assert!(!is_animated(b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\0\0"));
        let f = decode(ANIM).unwrap();
        assert_eq!(f.frames.len(), 8);
        assert!(f.frames.iter().all(|(b, _)| b.width() <= SIDE && b.height() <= SIDE));
        let delays: Vec<u32> = f.frames.iter().map(|x| x.1).collect();
        let total = delays.iter().sum::<u32>() as u64;
        assert_eq!(frame_index(&delays, 0), 0);
        assert_eq!(frame_index(&delays, total - 1), 7);
        assert_eq!(frame_index(&delays, total), 0, "loops");
        assert_eq!(frame_index(&[100, 50], 120), 1);
    }

    #[test]
    fn still_picture_is_not_animated() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(8, 8).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let webp = crate::media::make_sticker(png.get_ref()).unwrap();
        assert!(!is_animated(&webp));
        assert!(decode(&webp).is_err());
    }
}

/// Animated stickers held decoded: (stickers, frames, bytes of pixels).
pub fn stats() -> (usize, usize, usize) {
    CACHE.with_borrow(|c| {
        let mut out = (0, 0, 0);
        for e in c.values() {
            if let Entry::Ready { frames, .. } = e {
                out.0 += 1;
                out.1 += frames.len();
                out.2 += frames.iter().map(|f| f.size().width as usize * f.size().height as usize * 4).sum::<usize>();
            }
        }
        out
    })
}
