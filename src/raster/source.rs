mod glyph;
mod layout;

use super::{
    GlyphRequest, RasterizedGlyph, RasterizedText, RasterizerCapabilities, ShapedGlyphLine,
    TextDirection, TextMeasurer, TextMetrics, TextRasterizer, TextRequest,
};
use crate::{
    script_segments, Error, FontFace, FontFaceKey, FontOrigin, FontQuery, FontRun, FontSource,
    LoadedFont, Result, ShapingReport, SystemFonts, TextSegment,
};
use glyph::GlyphFaceEntry;
use layout::Line;
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::OnceLock,
};
use swash::{scale::ScaleContext, FontRef};
use unicode_bidi::{Level, ParagraphBidiInfo};

const MAX_RECENT_LINES: usize = 128;
const MAX_LOADED_FACES: usize = 128;
const MAX_QUERY_PRIMARY: usize = 64;

pub(super) struct LoadedFaceEntry {
    pub(super) face: LoadedFont,
    shaper_font: OnceLock<harfrust::Font>,
    last_used: u64,
}

impl LoadedFaceEntry {
    fn new(face: LoadedFont, tick: u64) -> Self {
        Self {
            face,
            shaper_font: OnceLock::new(),
            last_used: tick,
        }
    }

    fn shape_directed(
        &self,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
        features: &[harfrust::Feature],
        direction: harfrust::Direction,
    ) -> Result<ShapingReport> {
        let font = match self.shaper_font.get() {
            Some(f) => f,
            None => {
                let f = self.face.shaper_font()?;
                let _ = self.shaper_font.set(f);
                self.shaper_font.get().unwrap()
            }
        };
        self.face.shape_directed_with_font(
            font,
            text,
            pre_context,
            post_context,
            locale,
            features,
            direction,
        )
    }
}

pub(super) struct CachedPrimaryFace {
    face_key: FontFaceKey,
    scale: f32,
    ascii_mask: u128,
    extra_cov: HashMap<char, bool>,
    last_used: u64,
}

pub(super) fn evict_lru_quarter<K: Eq + std::hash::Hash + Clone, V>(
    map: &mut HashMap<K, V>,
    limit: usize,
    mut last_used: impl FnMut(&V) -> u64,
) {
    if map.len() < limit {
        return;
    }
    let to_remove = (limit / 4).max(1);
    let mut keys: Vec<(u64, K)> = map.iter().map(|(k, v)| (last_used(v), k.clone())).collect();
    keys.sort_unstable_by_key(|(t, _)| *t);
    for (_, k) in keys.into_iter().take(to_remove) {
        map.remove(&k);
    }
}

#[inline]
fn is_safe_primary_cmap_char(ch: char) -> bool {
    matches!(
        ch,
        ' '..='~'
            | '\u{00A0}'..='\u{024F}'
            | '\u{2010}'..='\u{2027}'
            | '\u{AC00}'..='\u{D7A3}'
            | '\u{4E00}'..='\u{9FFF}'
    )
}

#[inline]
fn is_single_ltr_latin_common(text: &str) -> bool {
    text.chars().all(|ch| {
        matches!(
            ch,
            ' '..='~' | '\u{00A0}'..='\u{00BF}' | '\u{2010}'..='\u{2027}'
        )
    })
}

fn compute_ascii_mask(face: &LoadedFont) -> u128 {
    let Ok(font) = font_ref(face) else {
        return 0;
    };
    let cmap = font.charmap();
    let mut mask = 0u128;
    for b in 0x20u8..=0x7Eu8 {
        if cmap.map(b as char) != 0 {
            mask |= 1u128 << b;
        }
    }
    mask
}

impl CachedPrimaryFace {
    fn covers_all(&mut self, text: &str, face: &LoadedFont) -> bool {
        let mut need_cmap = false;
        for ch in text.chars() {
            if ch.is_ascii() {
                let b = ch as u8;
                if !(0x20..=0x7E).contains(&b) || (self.ascii_mask & (1u128 << b)) == 0 {
                    return false;
                }
            } else if !is_safe_primary_cmap_char(ch) {
                return false;
            } else if let Some(&ok) = self.extra_cov.get(&ch) {
                if !ok {
                    return false;
                }
            } else {
                need_cmap = true;
            }
        }
        if !need_cmap {
            return true;
        }
        let Ok(font) = font_ref(face) else {
            return false;
        };
        let cmap = font.charmap();
        let mut all_ok = true;
        for ch in text.chars() {
            if !ch.is_ascii() {
                if self.extra_cov.len() >= 2048 && !self.extra_cov.contains_key(&ch) {
                    self.extra_cov.clear();
                }
                let ok = *self
                    .extra_cov
                    .entry(ch)
                    .or_insert_with(|| cmap.map(ch) != 0);
                if !ok {
                    all_ok = false;
                }
            }
        }
        all_ok
    }
}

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
    loaded_faces: HashMap<FontFaceKey, LoadedFaceEntry>,
    glyph_faces: HashMap<u64, GlyphFaceEntry>,
    query_primary: HashMap<FontQuery, CachedPrimaryFace>,
    cache_tick: u64,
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
            query_primary: HashMap::new(),
            cache_tick: 0,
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
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        shape_runs(
            &self.source,
            request,
            &mut self.loaded_faces,
            Some(&mut self.query_primary),
            tick,
            |run| glyph::append(cache, scaler, run, &mut line, &mut pen, tick),
        )?;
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
        self.query_primary.clear();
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
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        let line = Line::layout(
            &self.source,
            &mut self.scaler,
            request,
            &mut self.loaded_faces,
            &mut self.query_primary,
            tick,
        )?;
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
    loaded: &mut HashMap<FontFaceKey, LoadedFaceEntry>,
    mut query_primary: Option<&mut HashMap<FontQuery, CachedPrimaryFace>>,
    tick: u64,
    mut visit: impl FnMut(VisualRun<'_>) -> Result<()>,
) -> Result<()> {
    let text = req.text.as_str();
    if text.is_empty() {
        return Ok(());
    }

    // Fast path: if this FontQuery's Primary face is already loaded and its cmap covers every
    // character in `text`, skip OS font resolution (e.g. DirectWrite COM) while still running
    // 100% full HarfRust OpenType shaping (kerning, ligatures, features, variations).
    if req.direction != TextDirection::RightToLeft && is_single_ltr_latin_common(text) {
        if let Some(qp) = query_primary.as_deref_mut() {
            if let Some(cached) = qp.get_mut(&req.query) {
                if let Some(entry) = loaded.get_mut(&cached.face_key) {
                    if cached.covers_all(text, &entry.face) {
                        cached.last_used = tick;
                        entry.last_used = tick;
                        let size = req.font_size * req.pixels_per_point * cached.scale;
                        if !size.is_finite() || size <= 0. || size > 4096. {
                            return Err(Error::InvalidOptions("invalid scaled font size".into()));
                        }
                        let features = req.features.compile();
                        let report = entry.shape_directed(
                            text,
                            "",
                            "",
                            req.query.locales.first().map(String::as_str),
                            &features,
                            harfrust::Direction::LeftToRight,
                        )?;
                        if report.units_per_em <= 0 {
                            return Err(Error::FontParse("zero units per em".into()));
                        }
                        let unit = size as f64 / report.units_per_em as f64;
                        return visit(VisualRun {
                            face_key: &cached.face_key,
                            face: &entry.face,
                            start: 0,
                            size,
                            unit,
                            report,
                        });
                    }
                }
            }
        }
    }

    let faces = source.resolve_fonts(text, &req.query)?;
    validate_font_runs(text, &faces)?;

    let primary_single = if faces.len() == 1
        && matches!(
            faces[0].origin,
            FontOrigin::Requested | FontOrigin::App | FontOrigin::Preferred
        ) {
        Some((faces[0].face.key(), faces[0].scale))
    } else {
        None
    };

    let features = req.features.compile();
    if faces.len() == 1
        && req.direction != TextDirection::RightToLeft
        && is_single_ltr_latin_common(text)
    {
        let selection = &faces[0];
        let size = req.font_size * req.pixels_per_point * selection.scale;
        if !size.is_finite() || size <= 0. || size > 4096. {
            return Err(Error::InvalidOptions("invalid scaled font size".into()));
        }
        let face_key = selection.face.key();
        if !loaded.contains_key(&face_key) {
            evict_lru_quarter(loaded, MAX_LOADED_FACES, |e| e.last_used);
        }
        let entry = match loaded.entry(face_key.clone()) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.get_mut().last_used = tick;
                e.into_mut()
            }
            std::collections::hash_map::Entry::Vacant(e) => e.insert(LoadedFaceEntry::new(
                load_verified_face(source, &selection.face)?,
                tick,
            )),
        };
        if let (Some(qp), Some((pk, pscale))) = (query_primary.as_deref_mut(), primary_single) {
            if !qp.contains_key(&req.query) {
                evict_lru_quarter(qp, MAX_QUERY_PRIMARY, |c| c.last_used);
            }
            qp.entry(req.query.clone())
                .or_insert_with(|| CachedPrimaryFace {
                    face_key: pk,
                    scale: pscale,
                    ascii_mask: compute_ascii_mask(&entry.face),
                    extra_cov: HashMap::new(),
                    last_used: tick,
                });
        }
        let report = entry.shape_directed(
            text,
            "",
            "",
            req.query.locales.first().map(String::as_str),
            &features,
            harfrust::Direction::LeftToRight,
        )?;
        if report.units_per_em <= 0 {
            return Err(Error::FontParse("zero units per em".into()));
        }
        let unit = size as f64 / report.units_per_em as f64;
        return visit(VisualRun {
            face_key: &face_key,
            face: &entry.face,
            start: 0,
            size,
            unit,
            report,
        });
    }

    let bidi = ParagraphBidiInfo::new(text, bidi_level(req.direction));
    let (levels, visual) = bidi.visual_runs(0..text.len());
    let scripts = script_segments(text)?;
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
            if !loaded.contains_key(&face_key) {
                evict_lru_quarter(loaded, MAX_LOADED_FACES, |e| e.last_used);
            }
            let entry = match loaded.entry(face_key.clone()) {
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    e.get_mut().last_used = tick;
                    e.into_mut()
                }
                std::collections::hash_map::Entry::Vacant(e) => e.insert(LoadedFaceEntry::new(
                    load_verified_face(source, &selection.face)?,
                    tick,
                )),
            };
            if let (Some(qp), Some((ref pk, pscale))) =
                (query_primary.as_deref_mut(), primary_single.as_ref())
            {
                if &face_key == pk {
                    if !qp.contains_key(&req.query) {
                        evict_lru_quarter(qp, MAX_QUERY_PRIMARY, |c| c.last_used);
                    }
                    qp.entry(req.query.clone())
                        .or_insert_with(|| CachedPrimaryFace {
                            face_key: pk.clone(),
                            scale: *pscale,
                            ascii_mask: compute_ascii_mask(&entry.face),
                            extra_cov: HashMap::new(),
                            last_used: tick,
                        });
                }
            }
            let report = entry.shape_directed(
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
                face: &entry.face,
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
