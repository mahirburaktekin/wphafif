//! A background photo the user picked from their computer. It is copied
//! into the data folder (so it stays when the original moves), scaled down
//! to at most `MAX_SIDE` pixels to keep memory low, and two small copies
//! are made: a blurred one for the glass panels and a thumbnail for the
//! settings page.

use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageEncoder, imageops::FilterType};
use sha2::{Digest, Sha256};

/// Longest side of the stored photo. A 2560 × 1440 picture is ~14 MB once
/// decoded, the same as the built-in one.
pub const MAX_SIDE: u32 = 2560;
/// Photos kept for the "recent" row; older ones are deleted.
pub const KEEP: usize = 6;
/// File types the picker offers.
pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

/// The full photo, its blurred copy and its thumbnail.
pub struct Files {
    pub full: PathBuf,
    pub blur: PathBuf,
    pub thumb: PathBuf,
}

pub fn dir(data: &Path) -> PathBuf {
    data.join("backgrounds")
}

pub fn files(data: &Path, name: &str) -> Files {
    let d = dir(data);
    Files {
        full: d.join(format!("{name}.jpg")),
        blur: d.join(format!("{name}-blur.jpg")),
        thumb: d.join(format!("{name}-thumb.jpg")),
    }
}

/// Whether all three files of `name` are there.
pub fn exists(data: &Path, name: &str) -> bool {
    let f = files(data, name);
    !name.is_empty() && f.full.is_file() && f.blur.is_file() && f.thumb.is_file()
}

fn save_jpeg(img: &DynamicImage, path: &Path, quality: u8) -> Result<(), String> {
    let rgb = img.to_rgb8();
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), quality)
        .write_image(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())
}

/// Copies the photo at `src` into the data folder and returns its name for
/// the settings. The same photo picked twice gets the same name.
pub fn import(data: &Path, src: &Path) -> Result<String, String> {
    let bytes = std::fs::read(src).map_err(|e| format!("Dosya okunamadı: {e}"))?;
    let img = image::load_from_memory(&bytes).map_err(|_| "Bu dosya bir resim olarak açılamadı".to_string())?;
    if img.width() < 2 || img.height() < 2 {
        return Err("Resim çok küçük".into());
    }
    let hash = Sha256::digest(&bytes);
    let name: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    let d = dir(data);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let f = files(data, &name);
    if !exists(data, &name) {
        let full = if img.width().max(img.height()) > MAX_SIDE {
            img.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle)
        } else {
            img.clone()
        };
        // The panels show the blurred copy stretched over the window, so a
        // small one is enough and blurs fast.
        let small = img.resize(480, 480, FilterType::Triangle);
        let blur = DynamicImage::ImageRgba8(image::imageops::blur(&small.to_rgba8(), 6.0));
        let thumb = img.resize(240, 240, FilterType::Triangle);
        save_jpeg(&full, &f.full, 90)?;
        save_jpeg(&blur, &f.blur, 85)?;
        save_jpeg(&thumb, &f.thumb, 80)?;
    }
    prune(data, &name);
    Ok(name)
}

/// Names of the stored photos, newest first.
pub fn recent(data: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir(data)) else { return Vec::new() };
    let mut found: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let name = file.strip_suffix(".jpg")?;
            if name.ends_with("-blur") || name.ends_with("-thumb") || !exists(data, name) {
                return None;
            }
            Some((e.metadata().and_then(|m| m.modified()).ok()?, name.to_string()))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, n)| n).collect()
}

/// Deletes all but the newest `KEEP` photos; `keep` always stays.
fn prune(data: &Path, keep: &str) {
    for name in recent(data).into_iter().filter(|n| n != keep).skip(KEEP - 1) {
        let f = files(data, &name);
        for p in [f.full, f.blur, f.thumb] {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hafif-bg-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn photo(dir: &Path, name: &str, w: u32, h: u32, shade: u8) -> PathBuf {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([shade, (x % 255) as u8, (y % 255) as u8]));
        let p = dir.join(name);
        img.save(&p).unwrap();
        p
    }

    #[test]
    fn imports_scaled_copy_with_blur_and_thumb() {
        let d = temp("import");
        let src = photo(&d, "big.png", 3000, 1500, 10);
        let name = import(&d, &src).unwrap();
        assert!(exists(&d, &name));
        let f = files(&d, &name);
        let full = image::image_dimensions(&f.full).unwrap();
        assert_eq!(full, (2560, 1280));
        assert!(image::image_dimensions(&f.blur).unwrap().0 <= 480);
        assert!(image::image_dimensions(&f.thumb).unwrap().0 <= 240);
        // Still there after the original is gone; same photo, same name.
        std::fs::remove_file(&src).unwrap();
        assert!(exists(&d, &name));
        let again = photo(&d, "again.png", 3000, 1500, 10);
        assert_eq!(import(&d, &again).unwrap(), name);
        assert_eq!(recent(&d), vec![name]);
    }

    #[test]
    fn not_a_picture_is_refused() {
        let d = temp("bad");
        let p = d.join("x.jpg");
        std::fs::write(&p, b"not a picture").unwrap();
        assert!(import(&d, &p).is_err());
        assert!(recent(&d).is_empty());
    }

    #[test]
    fn keeps_only_the_newest_few() {
        let d = temp("prune");
        let mut last = String::new();
        for i in 0..(KEEP + 2) {
            let src = photo(&d, &format!("p{i}.png"), 40, 30, i as u8 * 20);
            last = import(&d, &src).unwrap();
            // Distinct modification times.
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let r = recent(&d);
        assert_eq!(r.len(), KEEP);
        assert_eq!(r[0], last);
    }
}
