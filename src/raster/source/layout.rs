use super::{
    font_ref, normalized_coords, shape_runs, CachedPrimaryFace, LoadedFaceEntry, VisualRun,
};
use crate::{
    raster::{InkBounds, RasterizedText, TextImage, TextMetrics, TextRequest},
    Error, FontFaceKey, FontQuery, FontSource, LoadedFont, Result,
};
use std::collections::HashMap;
use swash::{
    scale::{
        image::{Content, Image},
        Render, ScaleContext, Scaler, Source, StrikeWith,
    },
    zeno::{Transform, Vector},
};

struct Glyph {
    id: u16,
    x: f32,
    y: f32,
    source: Source,
}

struct Run {
    loaded: LoadedFont,
    size: f32,
    coords: Vec<i16>,
    glyphs: Vec<Glyph>,
}

impl Run {
    fn transform(&self) -> Option<Transform> {
        self.loaded
            .synthetic
            .italic
            .then(|| Transform::new(1., 0., 0.2, 1., 0., 0.))
    }

    fn bold(&self) -> f32 {
        if self.loaded.synthetic.bold {
            self.size * 0.03
        } else {
            0.
        }
    }

    fn bounds(
        &self,
        scaler: &mut Scaler<'_>,
        bitmap_scratch: &mut Image,
        id: u16,
    ) -> Result<Option<(Source, InkBounds)>> {
        let color = scaler.scale_color_outline(id);
        if color.is_none() && (scaler.has_color_bitmaps() || scaler.has_bitmaps()) {
            bitmap_scratch.clear();
            let source = if scaler.has_color_bitmaps()
                && scaler.scale_color_bitmap_into(id, StrikeWith::BestFit, bitmap_scratch)
            {
                Some(Source::ColorBitmap(StrikeWith::BestFit))
            } else if scaler.has_bitmaps()
                && scaler.scale_bitmap_into(id, StrikeWith::BestFit, bitmap_scratch)
            {
                Some(Source::Bitmap(StrikeWith::BestFit))
            } else {
                None
            };
            if let Some(source) = source {
                let p = bitmap_scratch.placement;
                if p.width != 0 && p.height != 0 {
                    TextImage::byte_len(p.width, p.height)?;
                    let left = p.left as f32;
                    let top = -(p.top as f32);
                    return Ok(Some((
                        source,
                        InkBounds {
                            left,
                            top,
                            right: left + p.width as f32,
                            bottom: top + p.height as f32,
                        },
                    )));
                }
            }
        }
        let (source, mut outline) = if let Some(outline) = color {
            (Source::ColorOutline(0), outline)
        } else if let Some(outline) = scaler.scale_outline(id) {
            (Source::Outline, outline)
        } else {
            return Ok(None);
        };
        if outline.is_empty() {
            return Ok(None);
        }
        if matches!(source, Source::Outline) && self.bold() > 0. {
            outline.embolden(self.bold(), self.bold());
        }
        if let Some(t) = self.transform() {
            outline.transform(&t);
        }
        let b = outline.bounds();
        if b.width() <= 0. || b.height() <= 0. {
            return Ok(None);
        }
        Ok(Some((
            source,
            InkBounds {
                left: b.min.x,
                right: b.max.x,
                top: -b.max.y,
                bottom: -b.min.y,
            },
        )))
    }
}

pub(super) struct Line {
    pub(super) request: TextRequest,
    pub(super) metrics: TextMetrics,
    missing: usize,
    runs: Vec<Run>,
}

impl Line {
    pub(super) fn layout(
        source: &impl FontSource,
        ctx: &mut ScaleContext,
        req: &TextRequest,
        loaded: &mut HashMap<FontFaceKey, LoadedFaceEntry>,
        query_primary: &mut HashMap<FontQuery, CachedPrimaryFace>,
        tick: u64,
    ) -> Result<Self> {
        let mut line = Self {
            request: req.clone(),
            missing: 0,
            runs: Vec::new(),
            metrics: TextMetrics::new(0., 0., 0.),
        };
        let mut pen = 0.0f64;

        shape_runs(source, req, loaded, Some(query_primary), tick, |visual| {
            let VisualRun {
                face,
                size,
                unit,
                report,
                ..
            } = visual;
            line.missing += report.missing_glyphs;
            let font = font_ref(face)?;
            let coords = normalized_coords(&font, face);
            let metrics = font.metrics(&coords).scale(size);
            line.metrics.ascent_px = line.metrics.ascent_px.max(metrics.ascent);
            line.metrics.descent_px = line.metrics.descent_px.max(metrics.descent.abs());
            line.metrics.leading_px = line.metrics.leading_px.max(metrics.leading.max(0.0));
            let mut run = Run {
                loaded: face.clone(),
                size,
                coords,
                glyphs: Vec::with_capacity(report.glyphs.len()),
            };
            let mut scaler = ctx
                .builder(font)
                .size(size)
                .normalized_coords(&run.coords)
                .build();
            let mut bitmap_scratch = Image::new();
            for g in report.glyphs {
                let id = u16::try_from(g.glyph_id)
                    .map_err(|_| Error::FontParse("invalid glyph id".into()))?;
                let x = (pen + g.x_offset as f64 * unit) as f32;
                let y = (-f64::from(g.y_offset) * unit) as f32;
                pen += g.x_advance as f64 * unit;
                if let Some((source, mut b)) = run.bounds(&mut scaler, &mut bitmap_scratch, id)? {
                    b.left += x;
                    b.right += x;
                    b.top += y;
                    b.bottom += y;
                    if let Some(prev) = line.metrics.ink_bounds_px.as_mut() {
                        prev.left = prev.left.min(b.left);
                        prev.right = prev.right.max(b.right);
                        prev.top = prev.top.min(b.top);
                        prev.bottom = prev.bottom.max(b.bottom);
                    } else {
                        line.metrics.ink_bounds_px = Some(b);
                    }
                    run.glyphs.push(Glyph { id, x, y, source });
                }
            }
            line.runs.push(run);

            Ok(())
        })?;
        line.metrics.advance_px = pen as f32;
        line.metrics.validate()?;
        Ok(line)
    }

    pub(super) fn draw(&self, ctx: &mut ScaleContext, color: [u8; 4]) -> Result<RasterizedText> {
        let m = self.metrics;
        let mut result = RasterizedText {
            image: TextImage::empty(),
            offset_px: [0.; 2],
            advance_px: m.advance_px,
            ascent_px: m.ascent_px,
            descent_px: m.descent_px,
            missing_glyphs: Some(self.missing),
        };
        let Some(ink) = m.ink_bounds_px else {
            return Ok(result);
        };
        let left = ink.left.floor() - 2.;
        let top = ink.top.floor() - 2.;
        let width = (ink.right.ceil() - left + 2.) as u32;
        let height = (ink.bottom.ceil() - top + 2.) as u32;
        let mut pixels = vec![0; TextImage::byte_len(width, height)?];
        for run in &self.runs {
            let font = font_ref(&run.loaded)?;
            let mut scaler = ctx
                .builder(font)
                .size(run.size)
                .normalized_coords(&run.coords)
                .build();
            for g in &run.glyphs {
                let image = Render::new(&[g.source])
                    .embolden(run.bold())
                    .transform(run.transform())
                    .default_color([color[0], color[1], color[2], 255])
                    .offset(Vector::new(g.x - g.x.floor(), g.y.floor() - g.y))
                    .render(&mut scaler, g.id)
                    .ok_or_else(|| Error::Platform(format!("cannot render glyph {}", g.id)))?;
                let x = (g.x.floor() - left) as i32 + image.placement.left;
                let y = (g.y.floor() - top) as i32 - image.placement.top;
                composite(&mut pixels, width, height, x, y, &image, color)?;
            }
        }
        result.image = TextImage::new(width, height, pixels)?;
        result.offset_px = [left, top];
        result.validate()?;
        Ok(result)
    }
}

fn composite(
    dst: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    image: &Image,
    color: [u8; 4],
) -> Result<()> {
    let p = image.placement;
    if p.width == 0 || p.height == 0 {
        return Ok(());
    }
    let channels = match image.content {
        Content::Mask => 1,
        Content::Color => 4,
        Content::SubpixelMask => return Err(Error::UnsupportedFeature("subpixel mask")),
    };
    if image.data.len() != TextImage::byte_len(p.width, p.height)? / 4 * channels {
        return Err(Error::Platform("invalid glyph image size".into()));
    }
    for (i, src) in image.data.chunks_exact(channels).enumerate() {
        let alpha = u32::from(src[channels - 1]);
        if alpha == 0 || color[3] == 0 {
            continue;
        }
        let col = x + (i as u32 % p.width) as i32;
        let row = y + (i as u32 / p.width) as i32;
        if col < 0 || row < 0 || col >= width as i32 || row >= height as i32 {
            return Err(Error::Platform("glyph exceeds measured ink bounds".into()));
        }
        let index = (row as usize * width as usize + col as usize) * 4;
        let out = &mut dst[index..index + 4];
        let a = (alpha * u32::from(color[3]) + 127) / 255;
        let behind = (u32::from(out[3]) * (255 - a) + 127) / 255;
        let total = a + behind;
        if total == 0 {
            continue;
        }
        for c in 0..3 {
            let rgb = match image.source {
                Source::ColorOutline(_) => ((u32::from(src[c]) * 255 + alpha / 2) / alpha).min(255),
                _ if channels == 4 => u32::from(src[c]),
                _ => u32::from(color[c]),
            };
            out[c] = ((rgb * a + u32::from(out[c]) * behind + total / 2) / total) as u8;
        }
        out[3] = total as u8;
    }
    Ok(())
}
