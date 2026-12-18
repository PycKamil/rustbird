// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! PDF preview rendering and signature stamping for the in-app signer.
//!
//! Pages are rendered with `hayro` for the on-screen preview; signatures are
//! stamped with `lopdf` as an image XObject (DeviceRGB + DeviceGray SMask)
//! wrapped in a `q ... cm /Name Do Q` content block. Placement is mapped
//! through the page's CropBox (falling back to MediaBox) and inherited
//! `/Rotate`, so the signature stays upright on rotated pages.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

/// Page geometry as displayed in a PDF viewer: the intersected CropBox /
/// MediaBox, rotated by the inherited `/Rotate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageGeometry {
    /// CropBox in unrotated PDF user space: `[x0, y0, x1, y1]`.
    pub crop: [f32; 4],
    /// Normalized 0/90/180/270 clockwise page rotation.
    pub rotation: u16,
    /// Display width in points (after rotation).
    pub width: f32,
    /// Display height in points (after rotation).
    pub height: f32,
}

impl PageGeometry {
    pub fn new(crop: [f32; 4], rotation: i64) -> Self {
        let rot = rotation.rem_euclid(360) as u16;
        let rotation = match rot {
            0..=44 => 0,
            45..=134 => 90,
            135..=224 => 180,
            225..=314 => 270,
            _ => 0,
        };
        let cw = (crop[2] - crop[0]).abs().max(1.0);
        let ch = (crop[3] - crop[1]).abs().max(1.0);
        let (width, height) = if rotation == 90 || rotation == 270 {
            (ch, cw)
        } else {
            (cw, ch)
        };
        Self {
            crop,
            rotation,
            width,
            height,
        }
    }

    /// Map a point in display space (origin top-left, y downwards, points)
    /// to unrotated PDF user space.
    pub fn display_to_pdf(&self, x: f32, y: f32) -> (f32, f32) {
        let [cx0, cy0, cx1, cy1] = self.crop;
        match self.rotation {
            90 => (cx0 + y, cy0 + x),
            180 => (cx1 - x, cy0 + y),
            270 => (cx1 - y, cy1 - x),
            _ => (cx0 + x, cy1 - y),
        }
    }
}

/// A rendered preview page written to disk.
#[derive(Clone, Debug)]
pub struct RenderedPage {
    pub index: usize,
    pub path: PathBuf,
    pub width_px: u32,
    pub height_px: u32,
    pub geometry: PageGeometry,
}

/// Render every page of `pdf_bytes` to PNG files under `out_dir` at a
/// preview scale bounded by `max_width_px`.
pub fn render_pages(
    pdf_bytes: &[u8],
    out_dir: &Path,
    max_width_px: f32,
) -> Result<Vec<RenderedPage>, String> {
    let geometries = page_geometries(pdf_bytes)?;
    if geometries.is_empty() {
        return Err("PDF has no pages".into());
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("Cannot create preview dir: {e}"))?;
    let pdf = hayro::hayro_syntax::Pdf::new(pdf_bytes.to_vec())
        .map_err(|e| format!("Cannot open PDF: {e:?}"))?;
    let cache = hayro::RenderCache::new();
    let interpreter = hayro::hayro_interpret::InterpreterSettings::default();
    let render_settings = hayro::RenderSettings::default();
    let mut out = Vec::new();
    for (idx, page) in pdf.pages().iter().enumerate() {
        let geometry = geometries.get(idx).copied().unwrap_or_else(|| {
            let (w, h) = page.render_dimensions();
            PageGeometry::new([0.0, 0.0, w, h], 0)
        });
        let (pw, ph) = page.render_dimensions();
        if pw <= 0.0 || ph <= 0.0 {
            continue;
        }
        let scale = (max_width_px / pw).clamp(0.2, 2.0);
        let pixmap_settings = hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: hayro::vello_cpu::color::palette::css::WHITE,
        };
        let rendered = hayro::render(
            page,
            &cache,
            &interpreter,
            &render_settings,
            &pixmap_settings,
        );
        let width_px = rendered.width() as u32;
        let height_px = rendered.height() as u32;
        let png = rendered
            .into_png()
            .map_err(|e| format!("Cannot encode page {} preview: {e}", idx + 1))?;
        let path = out_dir.join(format!("page-{:03}.png", idx + 1));
        std::fs::write(&path, &png).map_err(|e| format!("Cannot write preview: {e}"))?;
        out.push(RenderedPage {
            index: idx,
            path,
            width_px,
            height_px,
            geometry,
        });
    }
    if out.is_empty() {
        return Err("PDF has no renderable pages".into());
    }
    Ok(out)
}

fn deref_obj<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    let mut cur = obj;
    for _ in 0..16 {
        match cur {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(o) => cur = o,
                Err(_) => break,
            },
            _ => break,
        }
    }
    cur
}

fn number_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Integer(n) => Some(*n as f32),
        Object::Real(n) => Some(*n as f32),
        _ => None,
    }
}

fn number_i64(obj: &Object) -> Option<i64> {
    match obj {
        Object::Integer(n) => Some(*n),
        Object::Real(n) => Some(*n as i64),
        _ => None,
    }
}

fn rect_array(doc: &Document, obj: &Object) -> Option<[f32; 4]> {
    let arr = deref_obj(doc, obj).as_array().ok()?;
    if arr.len() < 4 {
        return None;
    }
    let mut r = [0.0f32; 4];
    for (i, slot) in r.iter_mut().enumerate() {
        *slot = number_f32(deref_obj(doc, &arr[i]))?;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (r[0], r[1], r[2], r[3]);
    if x0 > x1 {
        std::mem::swap(&mut x0, &mut x1);
    }
    if y0 > y1 {
        std::mem::swap(&mut y0, &mut y1);
    }
    if (x1 - x0).abs() < 1e-3 || (y1 - y0).abs() < 1e-3 {
        return None;
    }
    Some([x0, y0, x1, y1])
}

/// Read CropBox (or MediaBox) and `/Rotate` for a page, following `/Parent`
/// for inherited values.
fn geometry_for_page(doc: &Document, page_id: ObjectId) -> PageGeometry {
    let mut media: Option<[f32; 4]> = None;
    let mut crop: Option<[f32; 4]> = None;
    let mut rotate: Option<i64> = None;
    let mut cur = Some(page_id);
    let mut depth = 0;
    while let Some(id) = cur {
        depth += 1;
        if depth > 64 {
            break;
        }
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };
        if crop.is_none() {
            if let Ok(o) = dict.get(b"CropBox") {
                crop = rect_array(doc, o);
            }
        }
        if media.is_none() {
            if let Ok(o) = dict.get(b"MediaBox") {
                media = rect_array(doc, o);
            }
        }
        if rotate.is_none() {
            if let Ok(o) = dict.get(b"Rotate") {
                rotate = number_i64(deref_obj(doc, o));
            }
        }
        cur = match dict.get(b"Parent") {
            Ok(Object::Reference(pid)) => Some(*pid),
            _ => None,
        };
    }
    let base = media.unwrap_or([0.0, 0.0, 612.0, 792.0]);
    let crop = match crop {
        Some(c) => {
            // Intersect CropBox with MediaBox so out-of-bounds crop values
            // still map onto the visible page.
            let x0 = c[0].max(base[0]);
            let y0 = c[1].max(base[1]);
            let x1 = c[2].min(base[2]);
            let y1 = c[3].min(base[3]);
            if x1 - x0 > 1.0 && y1 - y0 > 1.0 {
                [x0, y0, x1, y1]
            } else {
                c
            }
        }
        None => base,
    };
    PageGeometry::new(crop, rotate.unwrap_or(0))
}

/// Page geometries in page-tree order (matching hayro page indices).
pub fn page_geometries(pdf_bytes: &[u8]) -> Result<Vec<PageGeometry>, String> {
    let doc = Document::load_mem(pdf_bytes).map_err(|e| format!("Cannot open PDF: {e}"))?;
    let pages = doc.get_pages();
    Ok(pages
        .values()
        .map(|id| geometry_for_page(&doc, *id))
        .collect())
}

/// A decoded RGBA signature image ready for stamping.
struct StampImage {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    alpha: Vec<u8>,
}

fn decode_stamp_png(png_bytes: &[u8]) -> Result<StampImage, String> {
    let img = image::load_from_memory(png_bytes)
        .map_err(|e| format!("Cannot decode signature image: {e}"))?
        .to_rgba8();
    let (width, height) = (img.width(), img.height());
    if width == 0 || height == 0 {
        return Err("signature image is empty".into());
    }
    // PDF image XObjects are limited to 255 * 256 - 1 pixels per side in
    // practice; signatures are never that large.
    if width > 10_000 || height > 10_000 {
        return Err("signature image is too large".into());
    }
    let raw = img.as_raw();
    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    let mut alpha = Vec::with_capacity((width * height) as usize);
    for px in raw.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
        alpha.push(px[3]);
    }
    Ok(StampImage {
        width,
        height,
        rgb,
        alpha,
    })
}

fn zlib(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).map_err(|e| e.to_string())?;
    enc.finish().map_err(|e| e.to_string())
}

/// Stamp `png_bytes` onto `page_index` (0-based) of `pdf_bytes` inside the
/// normalized placement rectangle `rect = [u0, v0, u1, v1]` (u from the left,
/// v from the top of the displayed page). Returns the new PDF bytes.
pub fn stamp_pdf(
    pdf_bytes: &[u8],
    page_index: usize,
    png_bytes: &[u8],
    rect: [f32; 4],
) -> Result<Vec<u8>, String> {
    let img = decode_stamp_png(png_bytes)?;
    let mut doc = Document::load_mem(pdf_bytes).map_err(|e| format!("Cannot open PDF: {e}"))?;
    if doc.is_encrypted() {
        return Err("This PDF is encrypted and cannot be modified.".into());
    }
    let pages = doc.get_pages();
    let page_id = *pages
        .get(&(page_index as u32 + 1))
        .ok_or_else(|| "PDF page does not exist".to_string())?;
    let geom = geometry_for_page(&doc, page_id);
    let (u0, v0, u1, v1) = (
        rect[0].min(rect[2]).clamp(0.0, 1.0),
        rect[1].min(rect[3]).clamp(0.0, 1.0),
        rect[0].max(rect[2]).clamp(0.0, 1.0),
        rect[1].max(rect[3]).clamp(0.0, 1.0),
    );
    if (u1 - u0) < 0.001 || (v1 - v0) < 0.001 {
        return Err("Place the signature on the page first.".into());
    }
    // Display-space corner points (origin top-left, y downwards, points).
    let dl = (u0 * geom.width, v1 * geom.height);
    let dr = (u1 * geom.width, v1 * geom.height);
    let ul = (u0 * geom.width, v0 * geom.height);
    let p_dl = geom.display_to_pdf(dl.0, dl.1);
    let p_dr = geom.display_to_pdf(dr.0, dr.1);
    let p_ul = geom.display_to_pdf(ul.0, ul.1);
    let a = p_dr.0 - p_dl.0;
    let b = p_dr.1 - p_dl.1;
    let c = p_ul.0 - p_dl.0;
    let d = p_ul.1 - p_dl.1;
    let e = p_dl.0;
    let f = p_dl.1;

    let rgb_z = zlib(&img.rgb)?;
    let alpha_z = zlib(&img.alpha)?;

    let mut smask_dict = Dictionary::new();
    smask_dict.set("Type", Object::Name(b"XObject".to_vec()));
    smask_dict.set("Subtype", Object::Name(b"Image".to_vec()));
    smask_dict.set("Width", img.width as i64);
    smask_dict.set("Height", img.height as i64);
    smask_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
    smask_dict.set("BitsPerComponent", 8i64);
    smask_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    let smask_id = doc.add_object(Stream::new(smask_dict, alpha_z));

    let mut img_dict = Dictionary::new();
    img_dict.set("Type", Object::Name(b"XObject".to_vec()));
    img_dict.set("Subtype", Object::Name(b"Image".to_vec()));
    img_dict.set("Width", img.width as i64);
    img_dict.set("Height", img.height as i64);
    img_dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
    img_dict.set("BitsPerComponent", 8i64);
    img_dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    img_dict.set("SMask", Object::Reference(smask_id));
    let img_id = doc.add_object(Stream::new(img_dict, rgb_z));

    // Pick an XObject name not already used on this page.
    let mut name_num = 0u32;
    let name;
    loop {
        let candidate = if name_num == 0 {
            b"RustbirdSig".to_vec()
        } else {
            format!("RustbirdSig{name_num}").into_bytes()
        };
        let taken = doc
            .get_dictionary(page_id)
            .ok()
            .and_then(|p| p.get(b"Resources").ok())
            .and_then(|res| deref_obj(&doc, res).as_dict().ok())
            .and_then(|res| res.get(b"XObject").ok())
            .and_then(|x| deref_obj(&doc, x).as_dict().ok())
            .map(|xobjects| xobjects.has(&candidate))
            .unwrap_or(false);
        if !taken {
            name = candidate;
            break;
        }
        name_num += 1;
        if name_num > 10_000 {
            return Err("Too many signature stamps on one page".into());
        }
    }
    doc.add_xobject(page_id, name.clone(), img_id)
        .map_err(|e| format!("Cannot attach signature to page: {e}"))?;

    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    Object::Real(a as f64),
                    Object::Real(b as f64),
                    Object::Real(c as f64),
                    Object::Real(d as f64),
                    Object::Real(e as f64),
                    Object::Real(f as f64),
                ],
            ),
            Operation::new("Do", vec![Object::Name(name)]),
            Operation::new("Q", vec![]),
        ],
    };
    doc.add_to_page_content(page_id, content)
        .map_err(|e| format!("Cannot append signature to page content: {e}"))?;

    let mut out = Vec::new();
    doc.save_to(&mut out)
        .map_err(|e| format!("Cannot save stamped PDF: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_pdf(rotation: i64, media: [i64; 4]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let content_id = doc.add_object(Stream::new(Dictionary::new(), b"".to_vec()));
        let mut page = Dictionary::new();
        page.set("Type", Object::Name(b"Page".to_vec()));
        page.set("Parent", Object::Reference(pages_id));
        page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(media[0]),
                Object::Integer(media[1]),
                Object::Integer(media[2]),
                Object::Integer(media[3]),
            ]),
        );
        page.set("Contents", Object::Reference(content_id));
        if rotation != 0 {
            page.set("Rotate", rotation);
        }
        let page_id = doc.add_object(Object::Dictionary(page));
        let mut pages = Dictionary::new();
        pages.set("Type", Object::Name(b"Pages".to_vec()));
        pages.set("Count", 1i64);
        pages.set("Kids", Object::Array(vec![Object::Reference(page_id)]));
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(Object::Dictionary({
            let mut c = Dictionary::new();
            c.set("Type", Object::Name(b"Catalog".to_vec()));
            c.set("Pages", Object::Reference(pages_id));
            c
        }));
        doc.trailer.set("Root", Object::Reference(catalog_id));
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = Vec::new();
        let enc = image::codecs::png::PngEncoder::new(&mut out);
        use image::ImageEncoder as _;
        enc.write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn geometry_rotation_mapping() {
        let g0 = PageGeometry::new([0.0, 0.0, 200.0, 100.0], 0);
        assert_eq!((g0.width, g0.height), (200.0, 100.0));
        assert_eq!(g0.display_to_pdf(0.0, 0.0), (0.0, 100.0));
        assert_eq!(g0.display_to_pdf(200.0, 100.0), (200.0, 0.0));
        let g90 = PageGeometry::new([0.0, 0.0, 200.0, 100.0], 90);
        assert_eq!((g90.width, g90.height), (100.0, 200.0));
        assert_eq!(g90.display_to_pdf(0.0, 0.0), (0.0, 0.0));
        assert_eq!(g90.display_to_pdf(100.0, 0.0), (0.0, 100.0));
        let g180 = PageGeometry::new([0.0, 0.0, 200.0, 100.0], 180);
        assert_eq!(g180.display_to_pdf(0.0, 0.0), (200.0, 0.0));
        let g270 = PageGeometry::new([0.0, 0.0, 200.0, 100.0], 270);
        assert_eq!(g270.display_to_pdf(0.0, 0.0), (200.0, 100.0));
        assert_eq!(g270.display_to_pdf(100.0, 200.0), (0.0, 0.0));
    }

    #[test]
    fn stamps_pdf_and_renders_preview() {
        let pdf = tiny_pdf(0, [0, 0, 200, 100]);
        let png = solid_png(20, 10, [255, 0, 0, 255]);
        let stamped = stamp_pdf(&pdf, 0, &png, [0.25, 0.25, 0.75, 0.75]).unwrap();
        let geoms = page_geometries(&stamped).unwrap();
        assert_eq!(geoms.len(), 1);
        assert_eq!((geoms[0].width, geoms[0].height), (200.0, 100.0));
        let dir = std::env::temp_dir().join(format!(
            "rustbird-pdf-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pages = render_pages(&stamped, &dir, 400.0).unwrap();
        assert_eq!(pages.len(), 1);
        assert!(pages[0].path.is_file());
        let img = image::open(&pages[0].path).unwrap().to_rgba8();
        // Signature covers x 50..150, y 25..75 of a 200x100 page; sample the
        // displayed pixel at the center, which must be red.
        let px = img.get_pixel(img.width() / 2, img.height() / 2);
        assert!(px[0] > 200 && px[1] < 60 && px[2] < 60, "center px={px:?}");
        // Outside placement stays white.
        let corner = img.get_pixel(2, 2);
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);
        // Stamping again appends a second XObject without name collision.
        let twice = stamp_pdf(&stamped, 0, &png, [0.0, 0.0, 0.25, 0.25]).unwrap();
        assert!(twice.len() > stamped.len() - 100);
        let dir2 = dir.join("b");
        let pages2 = render_pages(&twice, &dir2, 400.0).unwrap();
        assert!(pages2[0].path.is_file());
        // Bad inputs.
        assert!(stamp_pdf(&pdf, 5, &png, [0.1, 0.1, 0.2, 0.2]).is_err());
        assert!(stamp_pdf(&pdf, 0, &png, [0.5, 0.5, 0.5, 0.5]).is_err());
        assert!(stamp_pdf(&pdf, 0, b"not a png", [0.1, 0.1, 0.2, 0.2]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamps_rotated_page_upright() {
        let pdf = tiny_pdf(90, [0, 0, 200, 100]);
        let geoms = page_geometries(&pdf).unwrap();
        assert_eq!((geoms[0].width, geoms[0].height), (100.0, 200.0));
        let png = solid_png(10, 10, [0, 0, 255, 255]);
        let stamped = stamp_pdf(&pdf, 0, &png, [0.25, 0.25, 0.75, 0.75]).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "rustbird-pdf-rot-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pages = render_pages(&stamped, &dir, 400.0).unwrap();
        let img = image::open(&pages[0].path).unwrap().to_rgba8();
        // Display is portrait; center must be blue, corners white.
        assert!(
            img.height() > img.width(),
            "{}x{}",
            img.width(),
            img.height()
        );
        let px = img.get_pixel(img.width() / 2, img.height() / 2);
        assert!(px[2] > 200 && px[0] < 60, "center px={px:?}");
        let corner = img.get_pixel(2, 2);
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
