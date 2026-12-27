use super::{evict_lru_quarter, font_ref, normalized_coords, VisualRun};
use crate::{
    raster::{GlyphFormat, GlyphRequest, PositionedGlyph, RasterizedGlyph, ShapedGlyphLine},
    Error, FontFaceKey, LoadedFont, Result,
};
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};
use swash::{
    scale::{image::Content, Render, ScaleContext, Source, StrikeWith},
    zeno::{Transform, Vector},
};

pub(super) struct GlyphFaceEntry {
    loaded: LoadedFont,
    size: f32,
    coords: Vec<i16>,
    embolden: f32,
    italic: bool,
    has_color: bool,
    ascent_px: f32,
    descent_px: f32,
    last_used: u64,
}

pub(super) fn append(
    cache: &mut HashMap<u64, GlyphFaceEntry>,
    scaler: &mut ScaleContext,
    run: VisualRun<'_>,
    line: &mut ShapedGlyphLine,
    pen: &mut f64,
    tick: u64,
) -> Result<()> {
    let VisualRun {
        face_key,
        face,
        size,
        unit,
        report,
        start,
    } = run;
    line.missing_glyphs += report.missing_glyphs;

    let glyph_font_key = compute_glyph_face_key(face_key, face, size);
    let (ascent, descent, has_color) = if let Some(entry) = cache.get_mut(&glyph_font_key) {
        entry.last_used = tick;
        (entry.ascent_px, entry.descent_px, entry.has_color)
    } else {
        let font = font_ref(face)?;
        let coords = normalized_coords(&font, face);
        let m = font.metrics(&coords).scale(size);
        let a = m.ascent;
        let d = m.descent.abs();
        let scaler = scaler
            .builder(font)
            .size(size)
            .normalized_coords(&coords)
            .build();
        let has_color = scaler.has_color_bitmaps() || scaler.has_color_outlines();
        let embolden = if face.synthetic.bold {
            size * 0.03
        } else {
            0.0
        };
        evict_lru_quarter(cache, 512, |e| e.last_used);
        cache.insert(
            glyph_font_key,
            GlyphFaceEntry {
                loaded: face.clone(),
                size,
                coords,
                embolden,
                italic: face.synthetic.italic,
                has_color,
                ascent_px: a,
                descent_px: d,
                last_used: tick,
            },
        );
        (a, d, has_color)
    };
    line.ascent_px = line.ascent_px.max(ascent);
    line.descent_px = line.descent_px.max(descent);

    for g in report.glyphs {
        let id =
            u16::try_from(g.glyph_id).map_err(|_| Error::FontParse("invalid glyph id".into()))?;
        let x_px = (*pen + g.x_offset as f64 * unit) as f32;
        let y_px = (-f64::from(g.y_offset) * unit) as f32;
        let adv = (g.x_advance as f64 * unit) as f32;
        *pen += g.x_advance as f64 * unit;

        line.glyphs.push(PositionedGlyph::new(
            glyph_font_key,
            id,
            start as u32 + g.cluster,
            [x_px, y_px],
            adv,
            has_color,
        ));
    }
    Ok(())
}

pub(super) fn rasterize(
    cache: &HashMap<u64, GlyphFaceEntry>,
    scaler: &mut ScaleContext,
    request: &GlyphRequest,
) -> Result<Option<RasterizedGlyph>> {
    let Some(entry) = cache.get(&request.font_key) else {
        return Ok(None);
    };
    let font = font_ref(&entry.loaded)?;
    let mut scaler = scaler
        .builder(font)
        .size(entry.size)
        .normalized_coords(&entry.coords)
        .build();
    let transform = entry
        .italic
        .then(|| Transform::new(1., 0., 0.2, 1., 0., 0.));
    let sources = [
        Source::ColorOutline(0),
        Source::ColorBitmap(StrikeWith::BestFit),
        Source::Outline,
        Source::Bitmap(StrikeWith::BestFit),
    ];
    let Some(image) = Render::new(&sources)
        .embolden(entry.embolden)
        .transform(transform)
        .default_color([request.color[0], request.color[1], request.color[2], 255])
        .offset(Vector::new(
            request.subpixel_offset[0],
            request.subpixel_offset[1],
        ))
        .render(&mut scaler, request.glyph_id)
    else {
        return Ok(Some(empty_glyph()));
    };
    let p = image.placement;
    if p.width == 0 || p.height == 0 {
        return Ok(Some(empty_glyph()));
    }

    let (format, data) = match image.content {
        Content::Mask => (GlyphFormat::AlphaMask, image.data),
        Content::Color => {
            let mut rgba = image.data;
            if matches!(image.source, Source::ColorOutline(_)) {
                for px in rgba.chunks_exact_mut(4) {
                    let a = u32::from(px[3]);
                    if a > 0 && a < 255 {
                        for ch in px.iter_mut().take(3) {
                            *ch = ((u32::from(*ch) * 255 + a / 2) / a).min(255) as u8;
                        }
                    }
                }
            }

            (GlyphFormat::ColorRgba, rgba)
        }
        Content::SubpixelMask => return Err(Error::UnsupportedFeature("subpixel mask")),
    };
    RasterizedGlyph::new(p.width, p.height, p.left, p.top, format, data).map(Some)
}
fn empty_glyph() -> RasterizedGlyph {
    RasterizedGlyph {
        width: 0,
        height: 0,
        left_px: 0,
        top_px: 0,
        format: GlyphFormat::AlphaMask,
        data: Vec::new(),
    }
}

fn compute_glyph_face_key(face_key: &FontFaceKey, loaded: &LoadedFont, size: f32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    face_key.hash(&mut h);
    loaded.face_index.hash(&mut h);
    size.to_bits().hash(&mut h);
    loaded.synthetic.bold.hash(&mut h);
    loaded.synthetic.italic.hash(&mut h);
    for v in &loaded.variations {
        v.tag().hash(&mut h);
        v.value().to_bits().hash(&mut h);
    }
    h.finish()
}
