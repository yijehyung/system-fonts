//! Optional diagnostics and browser-style contextual shaping on exact selected font data.

mod fallback;

use std::{
    collections::VecDeque,
    ops::Range,
    sync::{Mutex, OnceLock},
};

use crate::{
    Error, FontBytes, FontFace, FontFeatures, FontOrigin, FontQuery, LoadedFont, Result,
    SystemFonts, TextRange,
};

/// Positioned glyph emitted by [`LoadedFont::shape`] or [`SystemFonts::shape_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapedGlyph {
    /// Font-local glyph index (`0` denotes `.notdef`).
    pub glyph_id: u32,
    /// UTF-8 byte offset in the input, as reported by the shaper.
    pub cluster: u32,
    /// Horizontal advance in font units.
    pub x_advance: i32,
    /// Vertical advance in font units.
    pub y_advance: i32,
    /// Horizontal placement offset in font units.
    pub x_offset: i32,
    /// Vertical placement offset in font units.
    pub y_offset: i32,
}

/// Observable shaping result, not a guarantee of correct appearance.
/// No missing glyphs alone does not prove support for a ZWJ emoji ligature.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShapingReport {
    /// Positioned glyphs produced by the shaper.
    pub glyphs: Vec<ShapedGlyph>,
    /// Units per EM of the shaped font face.
    pub units_per_em: i32,
    /// Count of glyphs whose `glyph_id == 0` (`.notdef`).
    pub missing_glyphs: usize,
}

/// A contiguous run of text shaped with a single resolved font face,
/// preserving surrounding pre/post context across font fallback and style splits.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShapedRun {
    /// Span within the full input string.
    pub range: TextRange,
    /// Selected font face metadata.
    pub face: FontFace,
    /// Loaded font binary used to shape this run.
    pub loaded: LoadedFont,
    /// Provenance explaining how this face was selected.
    pub origin: FontOrigin,
    /// Shaping output for this run (with `cluster` rebased to `full_text` byte offsets).
    pub shaping: ShapingReport,
}

impl ShapedRun {
    /// Slice `source` using this run's UTF-8 byte range.
    ///
    /// # Panics
    /// Panics if `self.range.utf8` is out of bounds or not on UTF-8 char boundaries of `source`.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.range.utf8.clone()]
    }

    /// Checked variant of [`Self::text`] returning `None` if `source` does not match this range.
    pub fn get_text<'a>(&self, source: &'a str) -> Option<&'a str> {
        source.get(self.range.utf8.clone())
    }
}

/// Shaping settings shared by all runs and fallback attempts within one call.
/// These settings do not affect nominal face resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShapeOptions {
    /// OpenType settings for the whole requested range.
    pub features: FontFeatures,
    /// Reject candidates that yield glyph_id 0 (`.notdef`).
    pub forbid_missing_glyphs: bool,
    /// For ZWJ sequences (`\u{200d}`), require the shaper to compose them into
    /// a ligature (fewer glyphs than non-control characters).
    pub require_ligature: bool,
}

impl Default for ShapeOptions {
    fn default() -> Self {
        Self {
            features: FontFeatures::default(),
            forbid_missing_glyphs: true,
            require_ligature: false,
        }
    }
}

impl ShapeOptions {
    /// Default shaper features and fallback checks (`forbid_missing_glyphs = true`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Strict fallback checks requiring both zero missing glyphs and ZWJ ligature composition.
    pub fn strict() -> Self {
        Self {
            features: FontFeatures::default(),
            forbid_missing_glyphs: true,
            require_ligature: true,
        }
    }

    /// Set OpenType overrides.
    pub fn features(mut self, features: FontFeatures) -> Self {
        self.features = features;
        self
    }

    /// Set [`Self::forbid_missing_glyphs`].
    pub const fn with_forbid_missing_glyphs(mut self, forbid: bool) -> Self {
        self.forbid_missing_glyphs = forbid;
        self
    }

    /// Set [`Self::require_ligature`].
    pub const fn with_require_ligature(mut self, require: bool) -> Self {
        self.require_ligature = require;
        self
    }
}

impl LoadedFont {
    /// Shape one directional/script run in font units. This is a diagnostic;
    /// callers must itemize mixed-script/bidi paragraphs before calling it.
    /// Synthetic bold/italic are intentionally left for the renderer.
    pub fn shape(&self, text: &str, locale: Option<&str>) -> Result<ShapingReport> {
        self.shape_with_context(text, "", "", locale)
    }

    /// Shape `text` while supplying surrounding `pre_context` and `post_context`
    /// strings to HarfRust so cursive joining (e.g. Arabic) and contextual
    /// substitutions across span or fallback boundaries are preserved.
    pub fn shape_with_context(
        &self,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
    ) -> Result<ShapingReport> {
        self.shape_run(text, pre_context, post_context, locale, &[])
    }

    /// Shape an exact face with explicit OpenType settings and surrounding context.
    pub fn shape_with_features(
        &self,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
        features: &FontFeatures,
    ) -> Result<ShapingReport> {
        self.shape_run(text, pre_context, post_context, locale, &features.compile())
    }

    pub(crate) fn shape_run(
        &self,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
        features: &[harfrust::Feature],
    ) -> Result<ShapingReport> {
        self.shape_directed(
            text,
            pre_context,
            post_context,
            locale,
            features,
            harfrust::Direction::Invalid,
        )
    }

    pub(crate) fn shaper_font(&self) -> Result<harfrust::Font> {
        let base = cached_shaper_font(&self.bytes, self.face_index)?;
        if self.variations.is_empty() {
            Ok(base)
        } else {
            Ok(base
                .instance_builder()
                .variations(
                    self.variations.iter().map(|coordinate| {
                        (harfrust::Tag::new(coordinate.tag()), coordinate.value())
                    }),
                )
                .build())
        }
    }

    pub(crate) fn shape_directed(
        &self,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
        features: &[harfrust::Feature],
        direction: harfrust::Direction,
    ) -> Result<ShapingReport> {
        let font = self.shaper_font()?;
        self.shape_directed_with_font(
            &font,
            text,
            pre_context,
            post_context,
            locale,
            features,
            direction,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn shape_directed_with_font(
        &self,
        font: &harfrust::Font,
        text: &str,
        pre_context: &str,
        post_context: &str,
        locale: Option<&str>,
        features: &[harfrust::Feature],
        direction: harfrust::Direction,
    ) -> Result<ShapingReport> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        let shaper_font = harfrust::ShaperFont::new(font);
        let mut buffer = harfrust::Buffer::new();
        buffer.push_str(text);
        if !pre_context.is_empty() {
            buffer.set_pre_context(pre_context);
        }
        if !post_context.is_empty() {
            buffer.set_post_context(post_context);
        }
        if let Some(language) = parse_shaping_locale(locale)? {
            buffer.set_language(Some(language));
        }
        buffer.set_flags(harfrust::BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        buffer.set_direction(direction);
        buffer.guess_segment_properties();
        harfrust::shape(
            &shaper_font,
            &mut buffer,
            harfrust::ShapeOptions::default().features(features),
        )
        .map_err(|error| Error::FontParse(format!("{error:?}")))?;
        let glyphs: Vec<_> = buffer
            .glyph_infos()
            .iter()
            .zip(buffer.glyph_positions())
            .map(|(info, position)| ShapedGlyph {
                glyph_id: info.glyph_id,
                cluster: info.cluster,
                x_advance: position.x_advance,
                y_advance: position.y_advance,
                x_offset: position.x_offset,
                y_offset: position.y_offset,
            })
            .collect();
        Ok(ShapingReport {
            missing_glyphs: glyphs.iter().filter(|glyph| glyph.glyph_id == 0).count(),
            glyphs,
            units_per_em: i32::from(font.units_per_em()),
        })
    }
}

impl SystemFonts {
    /// Browser-style contextual shaping with run-level hole-splitting fallback.
    ///
    /// 1. Splits `text` into strong-script segments.
    /// 2. Shapes each resolved run as a whole while passing surrounding pre/post
    ///    context from `text` to `harfrust`.
    /// 3. If `.notdef` glyphs or broken ZWJ ligatures occur (per `options`), extracts
    ///    only the failing grapheme-aligned holes and retries fallback candidates
    ///    with full surrounding context preserved.
    ///
    /// Spans are omitted if no loadable face satisfies the requested [`ShapeOptions`].
    /// Returned byte and UTF-16 offsets still refer to the original text.
    pub fn shape_text(
        &self,
        text: &str,
        query: &FontQuery,
        options: ShapeOptions,
    ) -> Result<Vec<ShapedRun>> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        self.shape_range(text, 0..text.len(), query, options)
    }

    /// Shape a UTF-8 byte `range` of `full_text` using browser-style hole-splitting
    /// fallback while preserving `full_text[..range.start]` as pre-context and
    /// `full_text[range.end..]` as post-context (e.g. for inline `<span>` style
    /// boundaries inside cursive Arabic text).
    ///
    /// Spans are omitted if no loadable face satisfies the requested [`ShapeOptions`].
    /// Returned byte and UTF-16 offsets still refer to the original text.
    pub fn shape_range(
        &self,
        full_text: &str,
        range: Range<usize>,
        query: &FontQuery,
        options: ShapeOptions,
    ) -> Result<Vec<ShapedRun>> {
        if full_text.is_empty() || range.is_empty() {
            return Err(Error::EmptyInput);
        }
        if range.start > range.end
            || range.end > full_text.len()
            || !full_text.is_char_boundary(range.start)
            || !full_text.is_char_boundary(range.end)
        {
            return Err(Error::InvalidOptions(
                "shaping range must be a valid UTF-8 boundary slice within full_text".into(),
            ));
        }
        query.validate()?;

        fallback::shape(self, full_text, range, query, options)
    }
}
type ShaperCacheEntry = (FontBytes, u32, harfrust::Font);

pub(crate) fn clear_shaper_cache() {
    if let Ok(mut cache) = shaper_cache().lock() {
        cache.clear();
    }
}

fn shaper_cache() -> &'static Mutex<VecDeque<ShaperCacheEntry>> {
    static CACHE: OnceLock<Mutex<VecDeque<ShaperCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn cached_shaper_font(bytes: &FontBytes, face_index: u32) -> Result<harfrust::Font> {
    const MAX_SHAPER_FACES: usize = 64;
    if let Ok(mut cache) = shaper_cache().lock() {
        if let Some(pos) = cache
            .iter()
            .position(|(b, idx, _)| *idx == face_index && b.same_storage(bytes))
        {
            let entry = cache.remove(pos).unwrap();
            let font = entry.2.clone();
            cache.push_back(entry);
            return Ok(font);
        }
    }
    let font = harfrust::Font::new(bytes.shared(), face_index)
        .ok_or_else(|| Error::FontParse(format!("invalid font face index {face_index}")))?;
    if let Ok(mut cache) = shaper_cache().lock() {
        if cache.len() >= MAX_SHAPER_FACES {
            cache.pop_front();
        }
        cache.push_back((bytes.clone(), face_index, font.clone()));
    }
    Ok(font)
}

fn parse_shaping_locale(locale: Option<&str>) -> Result<Option<harfrust::Language>> {
    let Some(locale) = locale else {
        return Ok(None);
    };
    let normalized = crate::query::normalize_bcp47_locale(locale);
    if normalized.is_empty()
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::InvalidOptions(format!(
            "invalid shaping locale: {locale:?}"
        )));
    }
    let language: harfrust::Language = normalized
        .parse()
        .map_err(|_| Error::InvalidOptions(format!("invalid shaping locale: {locale:?}")))?;
    Ok(Some(language))
}
