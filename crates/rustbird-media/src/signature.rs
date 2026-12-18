// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird 142's PDF signature editor and
// pdf.js `SignatureExtractor` (MPL-2.0); see NOTICE.

//! Saved PDF signatures: decode Thunderbird/pdf.js compressed signature
//! drawings, rasterize typed/drawn/uploaded signatures to transparent PNGs,
//! keep the per-profile signature library, and import Thunderbird's saved
//! signatures from its IndexedDB files.

use base64::Engine as _;
use flate2::read::DeflateDecoder;
use image::ImageEncoder as _;
use serde::{Deserialize, Serialize};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const LIBRARY_JSON: &str = "signatures.json";
const LIBRARY_DIR: &str = "signatures";

/// One entry in `<profile>/signatures.json`. `file` is the PNG file name
/// inside `<profile>/signatures/`; `source` tags imported items so a
/// re-import (e.g. Thunderbird sync) does not duplicate them.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedSignature {
    pub id: String,
    pub name: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A decoded pdf.js/Thunderbird signature drawing. Coordinates are in the
/// header's pixel space (origin top-left, y downwards).
#[derive(Clone, Debug, PartialEq)]
pub struct SignatureDrawing {
    pub width: u32,
    pub height: u32,
    pub are_contours: bool,
    pub thickness: f32,
    pub paths: Vec<Vec<(f32, f32)>>,
}

/// Decode a base64 pdf.js `compressSignature` payload.
///
/// Layout after raw RFC-1951 inflate: 8 little-endian u32 header fields
/// `[total_bytes, version, width, height, are_contours, thickness,
/// numberOfDrawings, bufferBytes]`, then `numberOfDrawings` triples
/// `[len, x0, y0]`, then the delta-encoded interleaved x/y coordinates
/// (signed i8/i16/i32 values). Splitting the diffs into two values per
/// point reconstructs absolute coordinates as `coords[j+2] = coords[j] +
/// diff[j]`.
pub fn decode_pdfjs_signature(b64: &str) -> Result<SignatureDrawing, String> {
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() {
        return Err("empty signature data".into());
    }
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|e| format!("invalid base64 signature: {e}"))?;
    let mut raw = Vec::new();
    let mut dec = DeflateDecoder::new(Cursor::new(&compressed));
    dec.read_to_end(&mut raw)
        .map_err(|e| format!("invalid signature stream: {e}"))?;
    decode_pdfjs_signature_raw(&raw)
}

fn u32_at(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

/// Decode the already-inflated pdf.js signature byte buffer.
pub fn decode_pdfjs_signature_raw(data: &[u8]) -> Result<SignatureDrawing, String> {
    if data.len() < 32 {
        return Err("signature header is too short".into());
    }
    let total = u32_at(data, 0) as usize;
    let _version = u32_at(data, 4);
    let width = u32_at(data, 8);
    let height = u32_at(data, 12);
    let are_contours = u32_at(data, 16) != 0;
    let thickness = u32_at(data, 20) as f32;
    let n_drawings = u32_at(data, 24) as usize;
    let buf_bytes = u32_at(data, 28) as usize;
    if width == 0 || height == 0 || width > 20_000 || height > 20_000 {
        return Err(format!("invalid signature dimensions {width}x{height}"));
    }
    if !matches!(buf_bytes, 1 | 2 | 4) {
        return Err(format!("invalid signature buffer width {buf_bytes}"));
    }
    if n_drawings == 0 || n_drawings > 10_000 {
        return Err(format!("invalid signature drawing count {n_drawings}"));
    }
    if total < 32 || total > data.len() {
        return Err("signature total length is out of range".into());
    }
    let table_end = (8 + 3 * n_drawings)
        .checked_mul(4)
        .ok_or_else(|| "signature table overflow".to_string())?;
    if table_end > total || table_end > data.len() {
        return Err("signature drawing table is truncated".into());
    }
    let mut paths = Vec::with_capacity(n_drawings);
    let mut off = table_end;
    for i in 0..n_drawings {
        let base = 32 + i * 12;
        let len = u32_at(data, base) as usize;
        let x0 = u32_at(data, base + 4) as i64;
        let y0 = u32_at(data, base + 8) as i64;
        if len == 0 || len % 2 != 0 {
            return Err("invalid signature drawing length".into());
        }
        let bytes = len
            .checked_mul(buf_bytes)
            .ok_or_else(|| "signature drawing overflow".to_string())?;
        if off + bytes > total {
            return Err("signature drawing data is truncated".into());
        }
        let mut diffs = Vec::with_capacity(len);
        for j in 0..len {
            let p = off + j * buf_bytes;
            let v = match buf_bytes {
                1 => data[p] as i8 as i64,
                2 => i16::from_le_bytes([data[p], data[p + 1]]) as i64,
                _ => i32::from_le_bytes([data[p], data[p + 1], data[p + 2], data[p + 3]]) as i64,
            };
            diffs.push(v);
        }
        off += bytes;
        let mut coords = Vec::with_capacity(len + 2);
        coords.push(x0);
        coords.push(y0);
        for j in 0..len {
            let prev = coords[j];
            coords.push(prev + diffs[j]);
        }
        let mut pts = Vec::with_capacity(coords.len() / 2);
        for pair in coords.as_chunks::<2>().0 {
            pts.push((pair[0] as f32, pair[1] as f32));
        }
        paths.push(pts);
    }
    Ok(SignatureDrawing {
        width,
        height,
        are_contours,
        thickness,
        paths,
    })
}

fn png_encode_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

/// Trim transparent borders (with a little padding) and encode as PNG.
fn trim_and_encode(img: image::RgbaImage, pad: u32) -> Result<Vec<u8>, String> {
    let (w, h) = (img.width(), img.height());
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut any = false;
    for y in 0..h {
        for x in 0..w {
            if img.get_pixel(x, y)[3] > 4 {
                any = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if !any {
        return Err("signature is empty".into());
    }
    let x0 = min_x.saturating_sub(pad);
    let y0 = min_y.saturating_sub(pad);
    let x1 = (max_x + pad + 1).min(w);
    let y1 = (max_y + pad + 1).min(h);
    let cropped = image::imageops::crop_imm(&img, x0, y0, x1 - x0, y1 - y0).to_image();
    png_encode_rgba(cropped.width(), cropped.height(), cropped.as_raw())
}

/// Rasterize a decoded drawing: contour drawings are filled closed paths,
/// ink drawings are stroked polylines (round caps/joins).
pub fn drawing_to_png(drawing: &SignatureDrawing) -> Result<Vec<u8>, String> {
    let w = drawing.width.max(1);
    let h = drawing.height.max(1);
    let mut pixmap =
        tiny_skia::Pixmap::new(w, h).ok_or_else(|| "pixmap allocation failed".to_string())?;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;
    let stroke_width = if drawing.thickness > 0.0 {
        drawing.thickness
    } else {
        2.5
    };
    let stroke = tiny_skia::Stroke {
        width: stroke_width,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    for path in &drawing.paths {
        if path.is_empty() {
            continue;
        }
        if drawing.are_contours {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(path[0].0, path[0].1);
            for &(x, y) in &path[1..] {
                pb.line_to(x, y);
            }
            pb.close();
            if let Some(p) = pb.finish() {
                pixmap.fill_path(
                    &p,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
        } else if path.len() == 1 {
            if let Some(c) = tiny_skia::PathBuilder::from_circle(
                path[0].0,
                path[0].1,
                (stroke_width / 2.0).max(0.75),
            ) {
                pixmap.fill_path(
                    &c,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    None,
                );
            }
        } else {
            let mut pb = tiny_skia::PathBuilder::new();
            pb.move_to(path[0].0, path[0].1);
            for &(x, y) in &path[1..] {
                pb.line_to(x, y);
            }
            if let Some(p) = pb.finish() {
                pixmap.stroke_path(&p, &paint, &stroke, tiny_skia::Transform::identity(), None);
            }
        }
    }
    let data = pixmap.data();
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for (i, px) in data.as_chunks::<4>().0.iter().enumerate() {
        let a = px[3];
        rgba[i * 4] = 0;
        rgba[i * 4 + 1] = 0;
        rgba[i * 4 + 2] = 0;
        rgba[i * 4 + 3] = a;
    }
    let img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| "image allocation failed".to_string())?;
    trim_and_encode(img, 8)
}

/// Candidate fonts for typed signatures, in preference order.
fn signature_font_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("RUSTBIRD_SIGNATURE_FONT") {
        if !p.is_empty() {
            out.push(PathBuf::from(p));
        }
    }
    if cfg!(windows) {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts = windir.join("Fonts");
        for name in [
            "segoesc.ttf",
            "segoepr.ttf",
            "Inkfree.ttf",
            "Gabriola.ttf",
            "timesi.ttf",
            "georgiai.ttf",
            "ariali.ttf",
            "BRUSHSCI.TTF",
            "FREESCPT.TTF",
            "MTCORSVA.TTF",
            "LHANDW.TTF",
        ] {
            out.push(fonts.join(name));
        }
    } else if cfg!(target_os = "macos") {
        for name in [
            "/System/Library/Fonts/Supplemental/Snell Roundhand.ttc",
            "/System/Library/Fonts/Supplemental/Brush Script.ttf",
            "/System/Library/Fonts/Supplemental/Times New Roman Italic.ttf",
            "/System/Library/Fonts/Supplemental/Arial Italic.ttf",
            "/Library/Fonts/Arial Italic.ttf",
        ] {
            out.push(PathBuf::from(name));
        }
    } else {
        for name in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif-Italic.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Italic.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSerif-Italic.ttf",
            "/usr/share/fonts/TTF/DejaVuSerif-Italic.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",
        ] {
            out.push(PathBuf::from(name));
        }
    }
    out
}

/// Find a readable TTF/OTF font for typed signatures.
pub fn find_signature_font() -> Option<PathBuf> {
    signature_font_candidates()
        .into_iter()
        .find(|p| p.is_file())
}

/// Render typed text into a trimmed transparent-black-ink PNG.
pub fn render_typed_signature(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("type a name to use as a signature".into());
    }
    let path = find_signature_font().ok_or_else(|| {
        "No signature font found (set RUSTBIRD_SIGNATURE_FONT to a TTF/OTF file)".to_string()
    })?;
    let bytes =
        std::fs::read(&path).map_err(|e| format!("Cannot read font {}: {e}", path.display()))?;
    let font = fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default())
        .map_err(|e| format!("Cannot parse font {}: {e}", path.display()))?;
    let px = 96.0f32;
    let line = font
        .horizontal_line_metrics(px)
        .ok_or_else(|| "font has no horizontal metrics".to_string())?;
    let ascent = line.ascent.max(px * 0.75);
    let descent = line.descent.min(-px * 0.25).abs();
    let pad = 24.0f32;
    let mut glyphs = Vec::new();
    let mut pen_x = 0.0f32;
    for ch in text.chars() {
        let ch = if ch == '\n' || ch == '\r' { ' ' } else { ch };
        let (m, bitmap) = font.rasterize(ch, px);
        glyphs.push((m, bitmap, pen_x));
        pen_x += m.advance_width;
    }
    let text_w = pen_x.max(1.0);
    let w = (text_w + pad * 2.0).ceil() as u32;
    let h = (ascent + descent + pad * 2.0).ceil() as u32;
    let mut canvas = image::RgbaImage::new(w.max(1), h.max(1));
    let baseline_y = pad + ascent;
    for (m, bitmap, gx) in glyphs {
        if m.width == 0 || m.height == 0 || bitmap.len() < m.width * m.height {
            continue;
        }
        let bx = (gx + pad + m.xmin as f32).round() as i32;
        let by = (baseline_y - (m.ymin as f32 + m.height as f32)).round() as i32;
        for row in 0..m.height {
            for col in 0..m.width {
                let cov = bitmap[row * m.width + col];
                if cov == 0 {
                    continue;
                }
                let x = bx + col as i32;
                let y = by + row as i32;
                if x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h {
                    let p = canvas.get_pixel_mut(x as u32, y as u32);
                    let a = (cov as u16).min(255) as u8;
                    p[0] = 0;
                    p[1] = 0;
                    p[2] = 0;
                    p[3] = p[3].max(a);
                }
            }
        }
    }
    trim_and_encode(canvas, 8)
}

/// Rasterize freehand mouse strokes (in canvas pixel coordinates) into a
/// trimmed transparent PNG. The canvas is rendered at 2x for crisp edges.
pub fn rasterize_strokes(
    strokes: &[Vec<(f32, f32)>],
    canvas_w: f32,
    canvas_h: f32,
) -> Result<Vec<u8>, String> {
    if !strokes
        .iter()
        .any(|s| s.iter().any(|(x, y)| *x != 0.0 || *y != 0.0))
        || strokes.is_empty()
    {
        return Err("draw your signature first".into());
    }
    let scale = 2.0f32;
    let w = ((canvas_w * scale).ceil() as u32).max(1);
    let h = ((canvas_h * scale).ceil() as u32).max(1);
    let mut pixmap =
        tiny_skia::Pixmap::new(w, h).ok_or_else(|| "pixmap allocation failed".to_string())?;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(0, 0, 0, 255);
    paint.anti_alias = true;
    let stroke = tiny_skia::Stroke {
        width: 2.1 * scale,
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..tiny_skia::Stroke::default()
    };
    let mut drew = false;
    for s in strokes {
        if s.is_empty() {
            continue;
        }
        if s.len() == 1 {
            if let Some(c) =
                tiny_skia::PathBuilder::from_circle(s[0].0 * scale, s[0].1 * scale, 1.5 * scale)
            {
                pixmap.fill_path(
                    &c,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    tiny_skia::Transform::identity(),
                    None,
                );
                drew = true;
            }
            continue;
        }
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(s[0].0 * scale, s[0].1 * scale);
        for &(x, y) in &s[1..] {
            pb.line_to(x * scale, y * scale);
        }
        if let Some(p) = pb.finish() {
            pixmap.stroke_path(&p, &paint, &stroke, tiny_skia::Transform::identity(), None);
            drew = true;
        }
    }
    if !drew {
        return Err("draw your signature first".into());
    }
    let data = pixmap.data();
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for (i, px) in data.as_chunks::<4>().0.iter().enumerate() {
        rgba[i * 4 + 3] = px[3];
    }
    let img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| "image allocation failed".to_string())?;
    trim_and_encode(img, 12)
}

/// Import an image (PNG/JPEG) as a signature: remove a plain paper
/// background, convert ink to black, trim transparent borders.
pub fn import_signature_image(path: &Path) -> Result<Vec<u8>, String> {
    let img = image::open(path)
        .map_err(|e| format!("Cannot open image: {e}"))?
        .to_rgba8();
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("image is empty".into());
    }
    let transparent_pixels = img.pixels().filter(|p| p[3] < 250).count();
    let has_transparency = transparent_pixels > 0;
    // Estimate the paper brightness from the image border so off-white
    // scans (rather than just #ffffff) are removed cleanly.
    let mut border_lums: Vec<f32> = Vec::new();
    for x in 0..w {
        for y in [0, h.saturating_sub(1)] {
            if y < h {
                let p = img.get_pixel(x, y);
                border_lums.push(0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32);
            }
        }
    }
    for y in 0..h {
        for x in [0, w.saturating_sub(1)] {
            if x < w {
                let p = img.get_pixel(x, y);
                border_lums.push(0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32);
            }
        }
    }
    border_lums.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let bg_lum = border_lums
        .get(border_lums.len() / 2)
        .copied()
        .unwrap_or(255.0);
    let light_paper = bg_lum >= 170.0;
    let mut out = image::RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            if has_transparency && p[3] < 250 {
                let a = p[3];
                if a <= 4 {
                    out.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
                } else {
                    out.put_pixel(x, y, image::Rgba([0, 0, 0, a]));
                }
            } else {
                let lum = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
                if light_paper {
                    let diff = bg_lum - lum;
                    if diff <= 14.0 {
                        out.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
                    } else {
                        let alpha = ((diff - 8.0) * 1.35).clamp(0.0, 255.0) as u8;
                        let alpha = if lum < 85.0 { 255 } else { alpha };
                        out.put_pixel(x, y, image::Rgba([0, 0, 0, alpha]));
                    }
                } else if lum >= 240.0 {
                    out.put_pixel(x, y, image::Rgba([0, 0, 0, 0]));
                } else {
                    let alpha = ((255.0 - lum) * 1.15).clamp(0.0, 255.0) as u8;
                    out.put_pixel(x, y, image::Rgba([0, 0, 0, alpha]));
                }
            }
        }
    }
    // Keep very wide uploads reasonable while preserving aspect.
    if out.width() > 1200 {
        let nh = ((out.height() as f32) * 1200.0 / out.width() as f32)
            .round()
            .max(1.0) as u32;
        out = image::imageops::resize(&out, 1200, nh, image::imageops::FilterType::Lanczos3);
    }
    trim_and_encode(out, 8)
}
/// Pixel dimensions of a PNG payload (reads the IHDR chunk, no decode).
pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[0..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    Some((w, h))
}

// ------------------------------------------------------------- library

pub fn signatures_path(profile_dir: &Path) -> PathBuf {
    profile_dir.join(LIBRARY_JSON)
}

pub fn signatures_dir(profile_dir: &Path) -> PathBuf {
    profile_dir.join(LIBRARY_DIR)
}

pub fn signature_path(profile_dir: &Path, sig: &SavedSignature) -> PathBuf {
    signatures_dir(profile_dir).join(&sig.file)
}

pub fn load_signatures(profile_dir: &Path) -> Vec<SavedSignature> {
    let p = signatures_path(profile_dir);
    let Ok(bytes) = rustbird_core::secure::read_profile_bytes(profile_dir, &p) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<SavedSignature>>(&bytes).unwrap_or_default()
}

pub fn save_signatures(profile_dir: &Path, sigs: &[SavedSignature]) -> Result<(), String> {
    std::fs::create_dir_all(profile_dir).map_err(|e| e.to_string())?;
    let data = serde_json::to_vec_pretty(sigs).map_err(|e| e.to_string())?;
    rustbird_core::secure::write_profile_bytes(
        profile_dir,
        &signatures_path(profile_dir),
        &data,
        true,
    )
    .map_err(|e| e.to_string())
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn new_signature_id(source: Option<&str>) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    if let Some(src) = source {
        let cleaned: String = src
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let cleaned = cleaned.trim_matches('-').to_string();
        if !cleaned.is_empty() {
            return format!("sig-{stamp}-{n}-{cleaned}");
        }
    }
    format!("sig-{stamp}-{n}")
}

/// Add a PNG signature to the library. If `source` matches an existing
/// entry the existing record is returned (dedupe for repeated imports).
pub fn add_signature(
    profile_dir: &Path,
    name: &str,
    png: &[u8],
    source: Option<&str>,
) -> Result<SavedSignature, String> {
    if png_dimensions(png).is_none() {
        return Err("signature is not a valid PNG".into());
    }
    let mut sigs = load_signatures(profile_dir);
    if let Some(src) = source {
        if let Some(existing) = sigs.iter().find(|s| s.source.as_deref() == Some(src)) {
            return Ok(existing.clone());
        }
    }
    std::fs::create_dir_all(signatures_dir(profile_dir)).map_err(|e| e.to_string())?;
    let id = new_signature_id(source);
    let file = format!("{id}.png");
    let path = signatures_dir(profile_dir).join(&file);
    rustbird_core::secure::write_profile_bytes(profile_dir, &path, png, true)
        .map_err(|e| e.to_string())?;
    let clean_name = name.trim();
    let sig = SavedSignature {
        id,
        name: if clean_name.is_empty() {
            "Signature".to_string()
        } else {
            clean_name.to_string()
        },
        file,
        source: source.map(str::to_string),
    };
    sigs.push(sig.clone());
    if let Err(e) = save_signatures(profile_dir, &sigs) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(sig)
}

pub fn delete_signature(profile_dir: &Path, id: &str) -> Result<bool, String> {
    let mut sigs = load_signatures(profile_dir);
    let Some(pos) = sigs.iter().position(|s| s.id == id) else {
        return Ok(false);
    };
    let sig = sigs.remove(pos);
    let _ = std::fs::remove_file(signature_path(profile_dir, &sig));
    save_signatures(profile_dir, &sigs)?;
    Ok(true)
}

// ------------------------------------------------- Thunderbird IDB import

/// A parsed signature record from Thunderbird's IndexedDB `signatures` store.
#[derive(Clone, Debug)]
pub struct ThunderbirdSignature {
    pub uuid: Option<String>,
    pub name: String,
    pub drawing: SignatureDrawing,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_uuid_ascii(b: &[u8]) -> bool {
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn find_uuid(blob: &[u8]) -> Option<String> {
    for w in blob.windows(36) {
        if is_uuid_ascii(w) {
            return Some(String::from_utf8_lossy(w).to_ascii_lowercase());
        }
    }
    None
}

/// Find the human description in a SpiderMonkey structured-clone blob:
/// after the `description` key there is a printable ASCII run.
fn find_description(blob: &[u8]) -> Option<String> {
    let pos = find_subslice(blob, b"description")?;
    let mut i = pos + b"description".len();
    while i < blob.len() {
        if (0x20..=0x7e).contains(&blob[i]) {
            let start = i;
            while i < blob.len() && (0x20..=0x7e).contains(&blob[i]) {
                i += 1;
            }
            let s = String::from_utf8_lossy(&blob[start..i]);
            let trimmed = s.trim();
            if trimmed == "Data" {
                break;
            }
            if trimmed.len() >= 2 {
                return Some(trimmed.to_string());
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Parse one Thunderbird IndexedDB value blob into a signature. Heuristic
/// on the structured clone: UUID, description string after `description`,
/// and the longest base64 run that inflates to a valid pdf.js drawing.
pub fn parse_thunderbird_signature_blob(blob: &[u8]) -> Option<ThunderbirdSignature> {
    let uuid = find_uuid(blob);
    let name = find_description(blob).unwrap_or_else(|| "Thunderbird signature".to_string());
    let mut candidates: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    while i < blob.len() {
        let b = blob[i];
        if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=' {
            let start = i;
            while i < blob.len() {
                let c = blob[i];
                if c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=' {
                    i += 1;
                } else {
                    break;
                }
            }
            if i - start >= 40 {
                candidates.push((
                    i - start,
                    String::from_utf8_lossy(&blob[start..i]).into_owned(),
                ));
            }
        } else {
            i += 1;
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.0));
    for (_, cand) in candidates {
        if let Ok(drawing) = decode_pdfjs_signature(&cand) {
            return Some(ThunderbirdSignature {
                uuid,
                name,
                drawing,
            });
        }
    }
    None
}

static TB_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Read the `signatures` object store blobs from one Thunderbird profile's
/// IndexedDB sqlite files. The database (and its `-wal`/`-shm` siblings) is
/// copied to a temp directory first so Thunderbird's live locks are never
/// touched.
pub fn read_thunderbird_signature_blobs(tb_profile_dir: &Path) -> Vec<Vec<u8>> {
    let idb_dir = tb_profile_dir
        .join("storage")
        .join("permanent")
        .join("chrome")
        .join("idb");
    let Ok(rd) = std::fs::read_dir(&idb_dir) else {
        return Vec::new();
    };
    let mut dbs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("sqlite"))
        .collect();
    dbs.sort();
    let mut out = Vec::new();
    for db in dbs {
        let n = TB_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_dir =
            std::env::temp_dir().join(format!("rustbird-tb-idb-{}-{}", std::process::id(), n));
        if std::fs::create_dir_all(&tmp_dir).is_err() {
            continue;
        }
        let base_name = db
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "idb.sqlite".to_string());
        let copy_db = tmp_dir.join(&base_name);
        let mut copied = std::fs::copy(&db, &copy_db).is_ok();
        if copied {
            for suffix in ["-wal", "-shm"] {
                let src = PathBuf::from(format!("{}{}", db.to_string_lossy(), suffix));
                if src.is_file() {
                    let dst = PathBuf::from(format!("{}{}", copy_db.to_string_lossy(), suffix));
                    let _ = std::fs::copy(&src, &dst);
                }
            }
            let read_from = |flags: rusqlite::OpenFlags| -> Vec<Vec<u8>> {
                let Ok(conn) = rusqlite::Connection::open_with_flags(&copy_db, flags) else {
                    return Vec::new();
                };
                let mut stmt = match conn.prepare(
                    "SELECT d.data FROM object_data d JOIN object_store s ON s.id = d.object_store_id WHERE s.name = 'signatures'",
                ) {
                    Ok(s) => s,
                    Err(_) => return Vec::new(),
                };
                let rows = stmt.query_map([], |row| {
                    let data: Vec<u8> = row.get(0)?;
                    Ok(data)
                });
                match rows {
                    Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
                    Err(_) => Vec::new(),
                }
            };
            let rows = read_from(rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY);
            if rows.is_empty() && copied {
                copied = false;
                let rows = read_from(
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                );
                out.extend(rows);
            } else {
                out.extend(rows);
            }
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
    out
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Import saved PDF signatures from the given Thunderbird profile roots.
/// Returns the number of newly added signatures.
pub fn import_thunderbird_signatures_from_roots(profile_dir: &Path, roots: &[PathBuf]) -> usize {
    let mut added = 0usize;
    for root in roots {
        for blob in read_thunderbird_signature_blobs(root) {
            let Some(parsed) = parse_thunderbird_signature_blob(&blob) else {
                continue;
            };
            let source = match &parsed.uuid {
                Some(u) => format!("thunderbird:{u}"),
                None => format!("thunderbird:blob-{:016x}", fnv1a(&blob)),
            };
            if load_signatures(profile_dir)
                .iter()
                .any(|s| s.source.as_deref() == Some(source.as_str()))
            {
                continue;
            }
            let Ok(png) = drawing_to_png(&parsed.drawing) else {
                continue;
            };
            match add_signature(profile_dir, &parsed.name, &png, Some(&source)) {
                Ok(sig) => {
                    // add_signature returns an existing record without
                    // adding; only count when the source was new.
                    if sig.source.as_deref() == Some(source.as_str()) && !sig.id.is_empty() {
                        // Detect whether it was already there before the call
                        // via the pre-check above (we already skipped those).
                        added += 1;
                    }
                }
                Err(_) => continue,
            }
        }
    }
    added
}

const SIGNATURES_MARKER: &str = ".rustbird-thunderbird-signatures-migrated";

/// Whether the one-time automatic Thunderbird PDF-signature import has
/// already run for this Rustbird profile.
pub fn signatures_migration_done(profile_dir: &Path) -> bool {
    profile_dir.join(SIGNATURES_MARKER).is_file()
}

/// Record that automatic Thunderbird signature import has run.
pub fn mark_signatures_migration_done(profile_dir: &Path) {
    let _ = std::fs::write(profile_dir.join(SIGNATURES_MARKER), b"1\n");
}

/// Import saved PDF signatures from auto-discovered Thunderbird profiles.
pub fn import_thunderbird_signatures(profile_dir: &Path) -> usize {
    let roots = rustbird_core::discover_thunderbird_profile_dirs();
    let added = import_thunderbird_signatures_from_roots(profile_dir, &roots);
    if !roots.is_empty() {
        mark_signatures_migration_done(profile_dir);
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_B64: &str = "TVLPKwRhGH5mZn/aRllik+Ig+VGUk5MDaSP5A5ST/BGulFz8BYpyVPYoRVxc3ORGLopt/ahl2Vl2Z+fxfLOTfF/PzDvP+77PfO8zs2gjXCULmLfwt5KCSR0KO+JNKiFsKUjp3iXcmFzEnwunUbwpfEfxhlAXuoUToyPMchl5LuGFcRjlNIxmwEsUWMARt7mKK06CbNLBDy1UFQX0aaPGNB7ZjycO4Z19KHMUDWZDBVtatnTieKaLEgdxzRyK6rekFcMbR+CzRzUJ7Riy4nPwOKc6B6bKRVyZpCrapeiiKY0yZ3DHcbyGOoHOsM9pHHABH+wInbKlZXYKjp7Iqk5a14ZO5qLCFRxzDRdMosV5Uioyg11OyYM2TefobGRDPWQlvJ5xQlNk8KlaTxmj6uCLA9LJC+vYYyLUC5SF3mpmJO3ouwXyqcZO3MunBw5H+abYMntxyzHNbIWsmanVY7opn//zdflGpjSX4QMpUP76NP9ATPNCHvliq6r9BQ==";

    #[test]
    fn decodes_real_pdfjs_signature() {
        let d = decode_pdfjs_signature(FIXTURE_B64).unwrap();
        assert_eq!((d.width, d.height), (488, 329));
        assert!(!d.are_contours);
        assert_eq!(d.paths.len(), 7);
        assert_eq!(d.paths[0].len(), 86);
        assert_eq!(d.paths[6].len(), 12);
        assert_eq!(d.paths[0][0], (397.0, 1.0));
        let png = drawing_to_png(&d).unwrap();
        let (w, h) = png_dimensions(&png).unwrap();
        assert!(w > 100 && w <= 488 + 16, "w={w}");
        assert!(h > 50 && h <= 329 + 16, "h={h}");
    }

    #[test]
    fn rejects_bad_signature_data() {
        assert!(decode_pdfjs_signature("").is_err());
        assert!(decode_pdfjs_signature("not base64 !!!").is_err());
        assert!(decode_pdfjs_signature("AAAA").is_err());
        // Valid deflate, but garbage header.
        assert!(decode_pdfjs_signature_raw(&[0u8; 40]).is_err());
        assert!(decode_pdfjs_signature_raw(&[]).is_err());
    }

    #[test]
    fn parses_thunderbird_blob_heuristic() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&[0xc8, 0x05, 0x04, 0x03, 0x00, 0x01, 0x01]);
        blob.extend_from_slice(b"uuid");
        blob.extend_from_slice(b"\x0d\x10\xa0");
        blob.extend_from_slice(b"bcdcc928-c670-4782-9c86-226f23c09bb1");
        blob.extend_from_slice(b"\x00\x00\x00\x00\x0b\x0d\x30\x28description\x01\x47\x04\x00\x09\x0d\x18\x20 Signature\x05\x16\x08\x00\x00\x0d\x0d\x18\x00s\x11\x18\x20Data\x00\x00\x00\xfc\x01\x09\x88\xf4\x02\x02");
        blob.extend_from_slice(FIXTURE_B64.as_bytes());
        blob.extend_from_slice(&[0x00, 0x00, 0x00]);
        let parsed = parse_thunderbird_signature_blob(&blob).unwrap();
        assert_eq!(
            parsed.uuid.as_deref(),
            Some("bcdcc928-c670-4782-9c86-226f23c09bb1")
        );
        assert_eq!(parsed.name, "Signature");
        assert_eq!((parsed.drawing.width, parsed.drawing.height), (488, 329));
        // Unrelated bytes do not parse.
        assert!(parse_thunderbird_signature_blob(b"no signature here at all").is_none());
    }

    #[test]
    fn drawn_and_typed_signature_helpers() {
        let strokes = vec![vec![(10.0, 10.0), (60.0, 40.0), (120.0, 20.0)]];
        let png = rasterize_strokes(&strokes, 320.0, 140.0).unwrap();
        let (w, h) = png_dimensions(&png).unwrap();
        assert!(w > 100 && h > 30, "w={w} h={h}");
        assert!(rasterize_strokes(&[], 320.0, 140.0).is_err());
        if find_signature_font().is_some() {
            let png = render_typed_signature("Alice Example").unwrap();
            let (w, h) = png_dimensions(&png).unwrap();
            assert!(w > 80 && h > 20, "w={w} h={h}");
            assert!(render_typed_signature("   ").is_err());
        }
    }

    #[test]
    fn library_add_dedupe_and_delete() {
        let dir = std::env::temp_dir().join(format!(
            "rustbird-sig-lib-test-{}-{}",
            std::process::id(),
            TB_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let strokes = vec![vec![(5.0, 5.0), (80.0, 30.0)]];
        let png = rasterize_strokes(&strokes, 200.0, 100.0).unwrap();
        let sig = add_signature(&dir, " Work ", &png, Some("thunderbird:abc")).unwrap();
        assert_eq!(sig.name, "Work");
        assert_eq!(sig.source.as_deref(), Some("thunderbird:abc"));
        assert!(signature_path(&dir, &sig).is_file());
        let again = add_signature(&dir, "Other", &png, Some("thunderbird:abc")).unwrap();
        assert_eq!(again.id, sig.id);
        assert_eq!(load_signatures(&dir).len(), 1);
        let sig2 = add_signature(&dir, "Second", &png, None).unwrap();
        assert_ne!(sig2.id, sig.id);
        assert_eq!(load_signatures(&dir).len(), 2);
        assert!(delete_signature(&dir, &sig.id).unwrap());
        assert_eq!(load_signatures(&dir).len(), 1);
        assert!(!signature_path(&dir, &sig).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn imports_discovered_thunderbird_profile_if_present() {
        let roots = rustbird_core::discover_thunderbird_profile_dirs();
        if roots.is_empty() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "rustbird-sig-real-tb-test-{}-{}",
            std::process::id(),
            TB_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let blobs: usize = roots
            .iter()
            .map(|r| read_thunderbird_signature_blobs(r).len())
            .sum();
        let added = import_thunderbird_signatures_from_roots(&dir, &roots);
        eprintln!("roots={} blobs={} added={}", roots.len(), blobs, added);
        if blobs > 0 {
            assert!(
                added > 0,
                "found {blobs} Thunderbird signature blob(s) but imported none"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn signatures_migration_marker_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "rustbird-sig-marker-test-{}-{}",
            std::process::id(),
            TB_TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!signatures_migration_done(&dir));
        mark_signatures_migration_done(&dir);
        assert!(signatures_migration_done(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
