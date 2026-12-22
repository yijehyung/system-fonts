mod glyph;
mod layout;

use super::{
    GlyphRequest, RasterizedGlyph, RasterizedText, RasterizerCapabilities, ShapedGlyphLine,
    TextDirection, TextMeasurer, TextMetrics, TextRasterizer, TextRequest,
};
use crate::{
    script_segments, Error, FontFace, FontFaceKey, FontOrigin, FontRun, FontSource, LoadedFont,
    Result, ShapingReport, SystemFonts, TextSegment,
};
use glyph::GlyphFaceEntry;
use layout::Line;
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
};
use swash::{scale::ScaleContext, FontRef};
use unicode_bidi::{Level, ParagraphBidiInfo};

const MAX_RECENT_LINES: usize = 128;

/// Single-line HarfRust shaping and CPU painting of exact faces from a [`FontSource`].
///
/// Uses the source's nominal fallback and scale, including app fonts. A missing
/// or uncovered range returns [`Error::FontUnavailable`] instead of collapsing
/// the text. Recent shaped lines retain their glyph positions for repainting.
/// Refresh the renderer after changing the source's font registry.
pub struct FontRasterizer<S = SystemFonts> {
    source: S,
    scaler: ScaleContext,
    recent: VecDeque<Line>,
    loaded_faces: HashMap<FontFaceKey, LoadedFont>,
    glyph_faces: HashMap<u64, GlyphFaceEntry>,
}

impl<S> std::fmt::Debug for FontRasterizer<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontRasterizer")
            .field("cached_lines", &self.recent.len())
            .finish_non_exhaustive()
    }
}

impl<S: FontSource> FontRasterizer<S> {
    /// Use an OS resolver, an application-only registry or a custom font source.
    pub fn new(source: S) -> Self {
        Self {
            source,
            scaler: ScaleContext::new(),
            recent: VecDeque::new(),
            loaded_faces: HashMap::new(),
            glyph_faces: HashMap::new(),
        }
    }

    /// Recover the font source and discard retained geometry.
    pub fn into_source(self) -> S {
        self.source
    }
}

impl<S: FontSource> TextMeasurer for FontRasterizer<S> {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        Ok(self.prepare(request)?.metrics)
    }
}

impl<S: FontSource> TextRasterizer for FontRasterizer<S> {
    fn name(&self) -> &'static str {
        "harfrust-swash"
    }

    fn capabilities(&self) -> RasterizerCapabilities {
        RasterizerCapabilities::default()
            .with_explicit_direction(true)
            .with_open_type_features(true)
            .with_missing_glyph_detection(true)
    }

    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        self.prepare(request)?;
        self.recent
            .front()
            .unwrap()
            .draw(&mut self.scaler, request.color)
    }

    fn shape_glyphs(&mut self, request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        request.validate()?;
        let mut line = ShapedGlyphLine::empty();
        line.glyphs.reserve(request.text.len());
        let mut pen = 0.0;
        let scaler = &mut self.scaler;
        let cache = &mut self.glyph_faces;
        shape_runs(&self.source, request, &mut self.loaded_faces, |run| {
            glyph::append(cache, scaler, run, &mut line, &mut pen)
        })?;
        line.advance_px = pen as f32;
        Ok(Some(line))
    }

    fn rasterize_glyph(&mut self, request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        glyph::rasterize(&self.glyph_faces, &mut self.scaler, request)
    }

    fn refresh(&mut self) -> Result<()> {
        self.recent.clear();
        self.loaded_faces.clear();
        self.glyph_faces.clear();
        self.scaler = ScaleContext::new();
        self.source.refresh_fonts()
    }
}

impl<S: FontSource> FontRasterizer<S> {
    fn prepare(&mut self, request: &TextRequest) -> Result<&Line> {
        request.validate()?;
        if let Some(pos) = self
            .recent
            .iter()
            .position(|l| l.request.same_geometry(request))
        {
            if pos != 0 {
                if let Some(hit) = self.recent.remove(pos) {
                    self.recent.push_front(hit);
                }
            }
            return Ok(self.recent.front().unwrap());
        }
        let line = Line::layout(&self.source, &mut self.scaler, request)?;
        if self.recent.len() >= MAX_RECENT_LINES {
            self.recent.pop_back();
        }
        self.recent.push_front(line);
        Ok(self.recent.front().unwrap())
    }
}

struct VisualRun<'a> {
    face_key: &'a FontFaceKey,
    face: &'a LoadedFont,
    start: usize,
    size: f32,
    unit: f64,
    report: ShapingReport,
}

fn shape_runs(
    source: &impl FontSource,
    req: &TextRequest,
    loaded: &mut HashMap<FontFaceKey, LoadedFont>,
    mut visit: impl FnMut(VisualRun<'_>) -> Result<()>,
) -> Result<()> {
    let text = req.text.as_str();
    if text.is_empty() {
        return Ok(());
    }
    let faces = source.resolve_fonts(text, &req.query)?;
    validate_font_runs(text, &faces)?;

    let bidi = ParagraphBidiInfo::new(text, bidi_level(req.direction));
    let (levels, visual) = bidi.visual_runs(0..text.len());
    let scripts = script_segments(text)?;
    let features = req.features.compile();
    for span in visual {
        let rtl = levels[span.start].is_rtl();
        let direction = if rtl {
            harfrust::Direction::RightToLeft
        } else {
            harfrust::Direction::LeftToRight
        };
        for (range, selection) in intersect_visual_parts(span, rtl, &faces, &scripts) {
            let size = req.font_size * req.pixels_per_point * selection.scale;
            if !size.is_finite() || size <= 0. || size > 4096. {
                return Err(Error::InvalidOptions("invalid scaled font size".into()));
            }

            let face_key = selection.face.key();
            if loaded.len() >= 128 && !loaded.contains_key(&face_key) {
                loaded.clear();
            }
            let face = match loaded.entry(face_key.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(load_verified_face(source, &selection.face)?)
                }
            };
            let report = face.shape_directed(
                &text[range.clone()],
                &text[..range.start],
                &text[range.end..],
                req.query.locales.first().map(String::as_str),
                &features,
                direction,
            )?;
            if report.units_per_em <= 0 {
                return Err(Error::FontParse("zero units per em".into()));
            }
            let unit = size as f64 / report.units_per_em as f64;

            visit(VisualRun {
                face_key: &face_key,
                face,
                start: range.start,
                size,
                unit,
                report,
            })?;
        }
    }
    Ok(())
}
fn bidi_level(direction: TextDirection) -> Option<Level> {
    match direction {
        TextDirection::HostDefault => None,
        TextDirection::LeftToRight => Some(Level::ltr()),
        TextDirection::RightToLeft => Some(Level::rtl()),
    }
}

fn validate_font_runs(text: &str, faces: &[FontRun]) -> Result<()> {
    let mut end = 0;
    for run in faces {
        let range = &run.range.utf8;
        if range.start != end
            || range.is_empty()
            || text.get(range.clone()).is_none()
            || run.origin == FontOrigin::Missing
        {
            return Err(Error::FontUnavailable(format!(
                "uncovered or invalid range at byte {end}"
            )));
        }
        end = range.end;
    }
    if end != text.len() {
        return Err(Error::FontUnavailable(format!(
            "uncovered text at byte {end}"
        )));
    }
    Ok(())
}

fn intersect_visual_parts<'a>(
    span: Range<usize>,
    rtl: bool,
    faces: &'a [FontRun],
    scripts: &[TextSegment],
) -> Vec<(Range<usize>, &'a FontRun)> {
    let mut parts = Vec::new();
    let mut start = span.start;
    let mut fi = faces.partition_point(|r| r.range.utf8.end <= start);
    let mut si = scripts.partition_point(|r| r.range.utf8.end <= start);
    while start < span.end {
        let stop = span
            .end
            .min(faces[fi].range.utf8.end)
            .min(scripts[si].range.utf8.end);
        parts.push((start..stop, &faces[fi]));
        if stop == faces[fi].range.utf8.end {
            fi += 1;
        }
        if stop == scripts[si].range.utf8.end {
            si += 1;
        }
        start = stop;
    }
    if rtl {
        parts.reverse();
    }
    parts
}

fn load_verified_face(source: &impl FontSource, face: &FontFace) -> Result<LoadedFont> {
    let font = source.load_face(face)?;
    if face.face_index.is_some_and(|i| i != font.face_index) {
        return Err(Error::FontUnavailable(
            "source returned a different face index".into(),
        ));
    }
    Ok(font)
}

fn font_ref(loaded: &LoadedFont) -> Result<FontRef<'_>> {
    FontRef::from_index(&loaded.bytes, loaded.face_index as usize)
        .ok_or_else(|| Error::FontParse("invalid Swash face index".into()))
}

fn normalized_coords(font: &FontRef<'_>, face: &LoadedFont) -> Vec<i16> {
    font.variations()
        .normalized_coords(face.variations.iter().map(|v| swash::Setting {
            tag: u32::from_be_bytes(*v.tag()),
            value: v.value(),
        }))
        .collect()
}
