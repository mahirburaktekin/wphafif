//! The screen before sending media, like WhatsApp's: files dropped on the
//! window, pasted or picked from the attach menu gather here first. Photos
//! can be turned, cropped, drawn and written on (with undo/redo), every
//! item gets its own caption, "+" adds more, and the send button sends
//! them all, in order.
//!
//! Edits are kept as a list of operations in the coordinates of the
//! picture at that step (0..1 of its width and height), and replayed: on a
//! screen-sized copy for the preview, on the full picture when sending.
//! The original file is never changed.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use image::RgbaImage;
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::backend::Cmd;
use crate::ui::Shared;
use crate::{AppWindow, ComposerState, ComposerThumb};

/// Longest side of the preview picture.
const PREVIEW_SIDE: u32 = 1600;
/// Longest side of a strip thumbnail.
const THUMB_SIDE: u32 = 160;
/// Width of a pen line, as a share of the picture's shorter side.
pub const PEN_WIDTH: f32 = 0.012;
/// Height of written text, as a share of the picture's shorter side.
pub const TEXT_SIZE: f32 = 0.07;
/// Most items one send takes, as in WhatsApp.
const MAX_ITEMS: usize = 30;

/// One edit, in the coordinates of the picture it is applied to (0..1).
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// A quarter turn clockwise.
    Rotate,
    /// Keep only this part: x, y, width, height.
    Crop([f32; 4]),
    Stroke { color: [u8; 3], points: Vec<(f32, f32)> },
    /// Text centred on (x, y).
    Text { color: [u8; 3], x: f32, y: f32, text: String },
}

/// One file waiting to be sent.
#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    /// What `Cmd::SendFile` takes: "media", "document" or "audio".
    pub kind: String,
    pub caption: String,
    pub ops: Vec<Op>,
    /// Undone edits, for redo; cleared by a new edit.
    pub undone: Vec<Op>,
}

impl Item {
    pub fn new(path: PathBuf, kind: &str) -> Self {
        Item { path, kind: kind.to_string(), caption: String::new(), ops: Vec::new(), undone: Vec::new() }
    }

    /// A photo that can be edited (not a GIF, which would lose its motion).
    pub fn editable(&self) -> bool {
        self.kind == "media" && matches!(ext(&self.path).as_str(), "jpg" | "jpeg" | "png" | "webp")
    }

    pub fn is_video(&self) -> bool {
        self.kind == "media" && matches!(ext(&self.path).as_str(), "mp4" | "mov" | "m4v" | "3gp" | "webm" | "mkv")
    }

    pub fn push(&mut self, op: Op) {
        self.ops.push(op);
        self.undone.clear();
    }

    pub fn undo(&mut self) -> bool {
        match self.ops.pop() {
            Some(op) => {
                self.undone.push(op);
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.undone.pop() {
            Some(op) => {
                self.ops.push(op);
                true
            }
            None => false,
        }
    }
}

fn ext(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

// ------------------------------------------------------------------ drawing

/// Applies `ops` to `img`, in order.
pub fn render(mut img: RgbaImage, ops: &[Op]) -> RgbaImage {
    for op in ops {
        img = match op {
            Op::Rotate => image::imageops::rotate90(&img),
            Op::Crop(r) => crop(&img, *r),
            Op::Stroke { color, points } => {
                stroke(&mut img, *color, points);
                img
            }
            Op::Text { color, x, y, text } => {
                write(&mut img, *color, *x, *y, text);
                img
            }
        };
    }
    img
}

fn crop(img: &RgbaImage, r: [f32; 4]) -> RgbaImage {
    let (w, h) = (img.width() as f32, img.height() as f32);
    let x = (r[0].clamp(0.0, 1.0) * w) as u32;
    let y = (r[1].clamp(0.0, 1.0) * h) as u32;
    let cw = ((r[2].clamp(0.0, 1.0) * w) as u32).clamp(1, img.width() - x.min(img.width() - 1));
    let ch = ((r[3].clamp(0.0, 1.0) * h) as u32).clamp(1, img.height() - y.min(img.height() - 1));
    image::imageops::crop_imm(img, x.min(img.width() - 1), y.min(img.height() - 1), cw, ch).to_image()
}

fn blend(img: &mut RgbaImage, x: i64, y: i64, c: [u8; 3], a: f32) {
    if x < 0 || y < 0 || x >= img.width() as i64 || y >= img.height() as i64 || a <= 0.0 {
        return;
    }
    let p = img.get_pixel_mut(x as u32, y as u32);
    let a = a.min(1.0);
    for i in 0..3 {
        p.0[i] = (p.0[i] as f32 * (1.0 - a) + c[i] as f32 * a).round() as u8;
    }
    p.0[3] = p.0[3].max((a * 255.0) as u8);
}

/// A round-ended line through `points`, with soft edges. Coverage is
/// gathered first (max per pixel) so overlapping segments blend once.
fn stroke(img: &mut RgbaImage, color: [u8; 3], points: &[(f32, f32)]) {
    let (iw, ih) = img.dimensions();
    let (w, h) = (iw as f32, ih as f32);
    let r = (PEN_WIDTH * w.min(h) / 2.0).max(1.0);
    let px: Vec<(f32, f32)> = points.iter().map(|(x, y)| (x * w, y * h)).collect();
    let segs: Vec<((f32, f32), (f32, f32))> = match px.len() {
        0 => return,
        1 => vec![(px[0], px[0])],
        _ => px.windows(2).map(|s| (s[0], s[1])).collect(),
    };
    let mut cover: std::collections::HashMap<(u32, u32), f32> = std::collections::HashMap::new();
    for (a, b) in segs {
        let x0 = (a.0.min(b.0) - r - 1.0).max(0.0) as u32;
        let x1 = ((a.0.max(b.0) + r + 1.0) as u32).min(iw.saturating_sub(1));
        let y0 = (a.1.min(b.1) - r - 1.0).max(0.0) as u32;
        let y1 = ((a.1.max(b.1) + r + 1.0) as u32).min(ih.saturating_sub(1));
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let t = if len2 > 0.0 { (((fx - a.0) * dx + (fy - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
                let d = ((fx - (a.0 + t * dx)).powi(2) + (fy - (a.1 + t * dy)).powi(2)).sqrt();
                let c = (r + 0.5 - d).clamp(0.0, 1.0);
                if c > 0.0 {
                    let e = cover.entry((x, y)).or_insert(0.0);
                    *e = e.max(c);
                }
            }
        }
    }
    for ((x, y), c) in cover {
        blend(img, x as i64, y as i64, color, c);
    }
}

/// A bold system font for written text; None where none is found.
fn font() -> Option<&'static FontVec> {
    static FONT: OnceLock<Option<FontVec>> = OnceLock::new();
    FONT.get_or_init(|| {
        const PATHS: &[&str] = &[
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/SFNS.ttf",
            "C:\\Windows\\Fonts\\segoeuib.ttf",
            "C:\\Windows\\Fonts\\arialbd.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        ];
        PATHS.iter().find_map(|p| {
            let data = std::fs::read(p).ok()?;
            FontVec::try_from_vec_and_index(data, 0).ok()
        })
    })
    .as_ref()
}

pub fn can_write() -> bool {
    font().is_some()
}

/// `text` centred on (x, y), with a soft dark shadow so it reads on any
/// picture. Several lines are split on '\n'.
fn write(img: &mut RgbaImage, color: [u8; 3], x: f32, y: f32, text: &str) {
    let Some(font) = font() else { return };
    let (w, h) = (img.width() as f32, img.height() as f32);
    let size = TEXT_SIZE * w.min(h);
    let sf = font.as_scaled(PxScale::from(size));
    let lines: Vec<&str> = text.lines().collect();
    let line_h = sf.height() + sf.line_gap();
    let top = y * h - line_h * lines.len() as f32 / 2.0;
    let shadow = (size / 18.0).max(1.0);
    for (i, line) in lines.iter().enumerate() {
        let width: f32 = line.chars().map(|c| sf.h_advance(font.glyph_id(c))).sum();
        let mut caret = x * w - width / 2.0;
        let base = top + i as f32 * line_h + sf.ascent();
        for c in line.chars() {
            let id = font.glyph_id(c);
            let g = id.with_scale_and_position(sf.scale, ab_glyph::point(caret, base));
            caret += sf.h_advance(id);
            let Some(outline) = font.outline_glyph(g) else { continue };
            let bounds = outline.px_bounds();
            for (dx, dy, col) in [(shadow, shadow, [0, 0, 0]), (0.0, 0.0, color)] {
                let a = if dx > 0.0 { 0.55 } else { 1.0 };
                outline.draw(|gx, gy, cover| {
                    let px = (bounds.min.x + dx) as i64 + gx as i64;
                    let py = (bounds.min.y + dy) as i64 + gy as i64;
                    blend(img, px, py, col, cover * a);
                });
            }
        }
    }
}

/// `img` scaled down so its longest side is at most `side`.
fn fit(img: &RgbaImage, side: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w.max(h) <= side {
        return img.clone();
    }
    let s = side as f32 / w.max(h) as f32;
    image::imageops::resize(img, ((w as f32 * s) as u32).max(1), ((h as f32 * s) as u32).max(1), image::imageops::FilterType::Triangle)
}

pub struct EditedPhoto(pub PathBuf);

impl Drop for EditedPhoto {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            log::warn!("temporary photo cleanup: {e}");
        }
    }
}

/// Writes the edited photo as a JPEG next to the other temporary files and
/// returns its path.
pub fn export(item: &Item, dir: &Path) -> Result<PathBuf, String> {
    let img = image::open(&item.path).map_err(|e| e.to_string())?.into_rgba8();
    let out = render(img, &item.ops);
    let rgb = image::DynamicImage::ImageRgba8(out).into_rgb8();
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stem = item.path.file_stem().and_then(|s| s.to_str()).unwrap_or("foto");
    let path = dir.join(format!("{stem}-{}.jpg", chrono::Utc::now().timestamp_millis()));
    let file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    let result = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 90)
        .encode_image(&rgb).map_err(|e| e.to_string())
        .and_then(|_| std::io::Write::flush(&mut writer).map_err(|e| e.to_string()));
    drop(writer);
    if let Err(e) = result {
        drop(EditedPhoto(path));
        return Err(e);
    }
    Ok(path)
}

// ------------------------------------------------------------------ screen

struct Screen {
    chat: String,
    items: Vec<Item>,
    current: usize,
    /// Only the current preview, with the number of operations baked in.
    base: Option<(PathBuf, usize, RgbaImage)>,
    /// Strip thumbnails by path.
    thumbs: Vec<(PathBuf, Image)>,
    /// The line being drawn right now (0..1 of the picture).
    live: Vec<(f32, f32)>,
}

thread_local! {
    static SCREEN: std::cell::RefCell<Option<Screen>> = const { std::cell::RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Screen) -> R) -> Option<R> {
    SCREEN.with_borrow_mut(|s| s.as_mut().map(f))
}

fn to_image(img: &RgbaImage) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(img.as_raw(), img.width(), img.height());
    Image::from_rgba8(buf)
}

/// Adds files to the screen for `chat`, opening it if needed. Files for
/// another chat start the screen over for that chat.
pub fn add(app: &AppWindow, chat: &str, files: Vec<(PathBuf, String)>) {
    if files.is_empty() || chat.is_empty() {
        return;
    }
    let fresh = SCREEN.with_borrow_mut(|s| {
        let reuse = s.as_ref().is_some_and(|x| x.chat == chat);
        if !reuse {
            *s = Some(Screen {
                chat: chat.to_string(),
                items: Vec::new(),
                current: 0,
                base: None,
                thumbs: Vec::new(),
                live: Vec::new(),
            });
        }
        let sc = s.as_mut().unwrap();
        let first_new = sc.items.len();
        if first_new < MAX_ITEMS { sc.base = None; }
        for (path, kind) in files {
            if sc.items.len() >= MAX_ITEMS {
                break;
            }
            sc.items.push(Item::new(path, &kind));
        }
        sc.current = first_new.min(sc.items.len().saturating_sub(1));
        !reuse
    });
    let g = app.global::<ComposerState>();
    if fresh {
        g.set_tool("".into());
        g.set_caption("".into());
    }
    g.set_can_write(can_write());
    g.set_open(true);
    show(app);
}

/// Writes the current item into `ComposerState`.
fn show(app: &AppWindow) {
    let g = app.global::<ComposerState>();
    let Some((item, thumbs)) = with(|sc| {
        let item = sc.items.get(sc.current).cloned();
        // Thumbnails of items not seen yet.
        for it in &sc.items {
            if sc.thumbs.iter().any(|(p, _)| *p == it.path) {
                continue;
            }
            let img = if it.kind == "media" && !it.is_video() {
                image::open(&it.path).ok().map(|i| {
                    let pixels = i.into_rgba8();
                    let thumb = to_image(&fit(&pixels, THUMB_SIDE));
                    if item.as_ref().is_some_and(|current| current.path == it.path) {
                        sc.base = Some((it.path.clone(), 0, fit(&pixels, PREVIEW_SIDE)));
                    }
                    thumb
                })
            } else {
                None
            };
            sc.thumbs.push((it.path.clone(), img.unwrap_or_default()));
        }
        let thumbs: Vec<ComposerThumb> = sc
            .items
            .iter()
            .map(|it| {
                let picture = sc.thumbs.iter().find(|(p, _)| *p == it.path).map(|(_, i)| i.clone()).unwrap_or_default();
                ComposerThumb {
                    picture,
                    kind: kind_of(it).into(),
                    label: it.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default().into(),
                }
            })
            .collect();
        (item, thumbs)
    }) else {
        return;
    };
    let current = with(|sc| sc.current).unwrap_or(0);
    g.set_items(ModelRc::from(Rc::new(VecModel::from(thumbs))));
    g.set_current(current as i32);
    let Some(item) = item else {
        close(app);
        return;
    };
    g.set_caption(item.caption.clone().into());
    g.set_kind(kind_of(&item).into());
    g.set_editable(item.editable());
    g.set_can_undo(!item.ops.is_empty());
    g.set_can_redo(!item.undone.is_empty());
    g.set_live_stroke("".into());
    let name = item.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let size = std::fs::metadata(&item.path).map(|m| crate::media::human_size(m.len())).unwrap_or_default();
    g.set_file_label(name.into());
    g.set_file_info(size.into());
    if item.kind == "media" && !item.is_video() {
        let base = with(|sc| {
            // Apply only the new stroke/rotation. Undo reconstructs the
            // preview from the original, without keeping a second buffer.
            let (_, applied, pixels) = sc.base.take()
                .filter(|(p, n, _)| *p == item.path && *n <= item.ops.len())
                .or_else(|| image::open(&item.path).ok()
                    .map(|i| (item.path.clone(), 0, fit(&i.into_rgba8(), PREVIEW_SIDE))))?;
            let shown = render(pixels, &item.ops[applied..]);
            let ratio = shown.width() as f32 / shown.height().max(1) as f32;
            let picture = to_image(&shown);
            sc.base = Some((item.path.clone(), item.ops.len(), shown));
            Some((ratio, picture))
        })
        .flatten();
        match base {
            Some((ratio, picture)) => {
                g.set_ratio(ratio);
                g.set_picture(picture);
                g.set_has_picture(true);
            }
            None => g.set_has_picture(false),
        }
    } else {
        g.set_has_picture(false);
        g.set_ratio(1.0);
    }
}

fn kind_of(it: &Item) -> &'static str {
    match it.kind.as_str() {
        "media" if it.is_video() => "video",
        "media" => "image",
        "audio" => "audio",
        _ => "document",
    }
}

/// Keeps what is typed in the caption field with the current item.
fn keep_caption(app: &AppWindow) {
    let text = app.global::<ComposerState>().get_caption().to_string();
    with(|sc| {
        if let Some(it) = sc.items.get_mut(sc.current) {
            it.caption = text;
        }
    });
}

fn edit(app: &AppWindow, f: impl FnOnce(&mut Item) -> bool) {
    let changed = with(|sc| sc.items.get_mut(sc.current).is_some_and(f)).unwrap_or(false);
    if changed {
        show(app);
    }
}

/// Closes the screen when `chat` is not the chat it is sending to.
pub fn chat_opened(app: &AppWindow, chat: &str) {
    if SCREEN.with_borrow(|s| s.as_ref().is_some_and(|x| x.chat != chat)) {
        close(app);
    }
}

pub fn close(app: &AppWindow) {
    SCREEN.with_borrow_mut(|s| *s = None);
    let g = app.global::<ComposerState>();
    g.set_open(false);
    g.set_items(ModelRc::default());
    g.set_picture(Image::default());
}

fn send(app: &AppWindow, s: &Arc<Shared>) {
    keep_caption(app);
    let dir = std::env::temp_dir().join("hafif-send");
    // Prepare the entire batch before queuing anything. A failed redaction
    // must never send the original or discard the user's edits.
    let Some(batch) = with(|sc| sc.items.iter().map(|it| {
        let chat = sc.chat.clone();
        let caption = it.caption.clone();
        if it.editable() && !it.ops.is_empty() {
            let file = EditedPhoto(export(it, &dir)?);
            Ok(Cmd::EditedPhoto { chat, file, caption })
        } else {
            Ok(Cmd::SendFile { chat, path: it.path.clone(), kind: it.kind.clone(), caption })
        }
    }).collect::<Result<Vec<_>, String>>()) else { return };
    let Ok(batch) = batch else {
        s.toast("Fotoğraf düzenlemeleri kaydedilemedi. Hiçbir dosya gönderilmedi.");
        return;
    };
    close(app);
    for cmd in batch {
        s.send(cmd);
    }
    app.invoke_scroll_to_bottom();
}

/// Turns the live stroke into Path commands over a 1000×1000 box.
fn live_commands(points: &[(f32, f32)]) -> String {
    let mut out = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        let (x, y) = (x * 1000.0, y * 1000.0);
        out.push_str(&format!("{} {x:.1} {y:.1} ", if i == 0 { "M" } else { "L" }));
    }
    if points.len() == 1 {
        let (x, y) = (points[0].0 * 1000.0, points[0].1 * 1000.0);
        out.push_str(&format!("L {:.1} {y:.1}", x + 0.5));
    }
    out
}

fn color_of(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

pub fn install(app: &AppWindow, shared: &Arc<Shared>) {
    let g = app.global::<ComposerState>();
    let w = app.as_weak();
    g.on_close(move || {
        if let Some(app) = w.upgrade() {
            close(&app);
        }
    });
    let (w, s) = (app.as_weak(), shared.clone());
    g.on_send(move || {
        if let Some(app) = w.upgrade() {
            send(&app, &s);
        }
    });
    let w = app.as_weak();
    g.on_select(move |i| {
        let Some(app) = w.upgrade() else { return };
        keep_caption(&app);
        with(|sc| {
            let index = (i.max(0) as usize).min(sc.items.len().saturating_sub(1));
            if sc.current != index { sc.base = None; }
            sc.current = index;
        });
        app.global::<ComposerState>().set_tool("".into());
        show(&app);
    });
    let w = app.as_weak();
    g.on_remove(move |i| {
        let Some(app) = w.upgrade() else { return };
        keep_caption(&app);
        let empty = with(|sc| {
            let i = i.max(0) as usize;
            if i < sc.items.len() {
                if i == sc.current { sc.base = None; }
                sc.items.remove(i);
            }
            if sc.current >= sc.items.len() {
                sc.current = sc.items.len().saturating_sub(1);
            } else if i < sc.current {
                sc.current -= 1;
            }
            sc.items.is_empty()
        })
        .unwrap_or(true);
        if empty {
            close(&app);
        } else {
            show(&app);
        }
    });
    let w = app.as_weak();
    g.on_add(move || {
        let Some(app) = w.upgrade() else { return };
        keep_caption(&app);
        let Some(chat) = with(|sc| sc.chat.clone()) else { return };
        let files = pick_files();
        add(&app, &chat, files);
    });
    let w = app.as_weak();
    g.on_rotate(move || {
        if let Some(app) = w.upgrade() {
            edit(&app, |it| {
                it.push(Op::Rotate);
                true
            });
        }
    });
    let w = app.as_weak();
    g.on_undo(move || {
        if let Some(app) = w.upgrade() {
            edit(&app, Item::undo);
        }
    });
    let w = app.as_weak();
    g.on_redo(move || {
        if let Some(app) = w.upgrade() {
            edit(&app, Item::redo);
        }
    });
    let w = app.as_weak();
    g.on_crop(move |x, y, cw, ch| {
        let Some(app) = w.upgrade() else { return };
        // A tiny box is a slip, not a crop.
        if cw < 0.02 || ch < 0.02 || (x <= 0.001 && y <= 0.001 && cw >= 0.999 && ch >= 0.999) {
            return;
        }
        app.global::<ComposerState>().set_tool("".into());
        edit(&app, |it| {
            it.push(Op::Crop([x, y, cw, ch]));
            true
        });
    });
    let w = app.as_weak();
    g.on_stroke_point(move |x, y| {
        let Some(app) = w.upgrade() else { return };
        let cmds = with(|sc| {
            sc.live.push((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
            live_commands(&sc.live)
        })
        .unwrap_or_default();
        app.global::<ComposerState>().set_live_stroke(cmds.into());
    });
    let w = app.as_weak();
    g.on_stroke_end(move || {
        let Some(app) = w.upgrade() else { return };
        let color = color_of(app.global::<ComposerState>().get_color());
        let points = with(|sc| std::mem::take(&mut sc.live)).unwrap_or_default();
        if points.is_empty() {
            return;
        }
        edit(&app, |it| {
            it.push(Op::Stroke { color, points });
            true
        });
    });
    let w = app.as_weak();
    g.on_write(move |text, x, y| {
        let Some(app) = w.upgrade() else { return };
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        let color = color_of(app.global::<ComposerState>().get_color());
        edit(&app, |it| {
            it.push(Op::Text { color, x, y, text });
            true
        });
    });
}

/// Photos, videos and files picked with the system dialog for "+", several
/// at once, each sent as what it looks like.
pub fn pick_files() -> Vec<(PathBuf, String)> {
    pick(None)
}

/// The attach menu's pick: "media" (photos and videos) or "document"
/// (anything, sent as a file).
pub fn pick_files_as(kind: &str) -> Vec<(PathBuf, String)> {
    pick(Some(kind))
}

fn pick(as_kind: Option<&str>) -> Vec<(PathBuf, String)> {
    if cfg!(test) {
        return Vec::new();
    }
    let mut dialog = rfd::FileDialog::new();
    if as_kind == Some("media") {
        dialog = dialog.add_filter("Fotoğraf ve video", &["jpg", "jpeg", "png", "gif", "webp", "mp4", "mov", "m4v", "3gp", "webm"]);
    }
    let picked = dialog.pick_files().unwrap_or_default();
    picked
        .into_iter()
        .filter_map(|p| {
            let size = std::fs::metadata(&p).ok().filter(|m| m.is_file())?.len();
            let kind = match as_kind {
                Some("document") => "document".to_string(),
                _ => crate::window::drop_kind(&p, size).to_string(),
            };
            Some((p, kind))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]))
    }

    #[test]
    fn rotate_and_crop_change_the_shape() {
        let out = render(img(40, 20), &[Op::Rotate]);
        assert_eq!(out.dimensions(), (20, 40));
        let out = render(img(40, 20), &[Op::Crop([0.25, 0.0, 0.5, 0.5])]);
        assert_eq!(out.dimensions(), (20, 10));
        // Crop after a turn works on the turned picture.
        let out = render(img(40, 20), &[Op::Rotate, Op::Crop([0.0, 0.0, 1.0, 0.5])]);
        assert_eq!(out.dimensions(), (20, 20));
    }

    #[test]
    fn crop_outside_the_picture_stays_inside() {
        let out = render(img(10, 10), &[Op::Crop([0.9, 0.9, 0.5, 0.5])]);
        assert!(out.width() >= 1 && out.width() <= 1 + 1 && out.height() <= 2);
    }

    #[test]
    fn stroke_paints_along_its_line() {
        let out = render(img(100, 100), &[Op::Stroke { color: [255, 0, 0], points: vec![(0.1, 0.5), (0.9, 0.5)] }]);
        assert_eq!(out.get_pixel(50, 50).0[..3], [255, 0, 0]);
        assert_eq!(out.get_pixel(50, 10).0[..3], [10, 20, 30], "far from the line");
        // A dot (one point) still shows.
        let out = render(img(400, 400), &[Op::Stroke { color: [0, 255, 0], points: vec![(0.5, 0.5)] }]);
        assert_eq!(out.get_pixel(200, 200).0[..3], [0, 255, 0]);
    }

    #[test]
    fn text_is_written_where_asked() {
        if !can_write() {
            return;
        }
        let out = render(img(400, 400), &[Op::Text { color: [255, 255, 255], x: 0.5, y: 0.5, text: "HHH".into() }]);
        let white = (150..250).flat_map(|x| (180..220).map(move |y| (x, y))).filter(|&(x, y)| out.get_pixel(x, y).0[0] > 200).count();
        assert!(white > 50, "text pixels near the middle: {white}");
        let corner = (0..40).flat_map(|x| (0..40).map(move |y| (x, y))).filter(|&(x, y)| out.get_pixel(x, y).0[0] > 200).count();
        assert_eq!(corner, 0);
    }

    #[test]
    fn undo_and_redo() {
        let mut it = Item::new("a.jpg".into(), "media");
        assert!(it.editable());
        it.push(Op::Rotate);
        it.push(Op::Crop([0.0, 0.0, 0.5, 0.5]));
        assert!(it.undo());
        assert_eq!(it.ops, vec![Op::Rotate]);
        assert!(it.redo());
        assert_eq!(it.ops.len(), 2);
        assert!(it.undo());
        // A new edit drops what was undone.
        it.push(Op::Rotate);
        assert!(!it.redo());
        assert!(it.undo() && it.undo());
        assert!(!it.undo());
    }

    #[test]
    fn only_still_photos_are_editable() {
        assert!(!Item::new("a.gif".into(), "media").editable());
        assert!(!Item::new("a.mp4".into(), "media").editable());
        assert!(Item::new("a.mp4".into(), "media").is_video());
        assert!(!Item::new("a.jpg".into(), "document").editable());
        assert!(Item::new("a.PNG".into(), "media").editable());
    }

    #[test]
    fn export_writes_an_edited_jpeg() {
        let dir = std::env::temp_dir().join(format!("hafif-composer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("kaynak.png");
        img(60, 30).save(&src).unwrap();
        let mut it = Item::new(src, "media");
        it.push(Op::Rotate);
        let out = export(&it, &dir).unwrap();
        let back = image::open(&out).unwrap();
        assert_eq!((back.width(), back.height()), (30, 60));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_stroke_commands() {
        assert_eq!(live_commands(&[(0.0, 0.5), (1.0, 0.5)]).trim(), "M 0.0 500.0 L 1000.0 500.0");
        assert!(live_commands(&[(0.5, 0.5)]).contains('L'), "a dot still draws");
    }
}
