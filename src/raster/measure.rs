use super::{
    GlyphRequest, RasterizedGlyph, RasterizedText, RasterizerCapabilities, ShapedGlyphLine,
    TextDirection, TextMeasurer, TextMetrics, TextRasterizer, TextRequest,
};
use crate::{FontFeatures, FontQuery, Result};
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    mem::size_of,
};

/// Total limits across both generations. Zero disables storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeasureCacheLimits {
    /// Maximum number of retained measurements.
    pub entries: usize,
    /// Maximum estimated payload bytes, excluding map and allocator overhead.
    pub bytes: usize,
}

impl MeasureCacheLimits {
    /// Use explicit entry and byte ceilings.
    pub const fn new(entries: usize, bytes: usize) -> Self {
        Self { entries, bytes }
    }
}

impl Default for MeasureCacheLimits {
    fn default() -> Self {
        Self::new(2048, 1024 * 1024)
    }
}

/// Measurement counters include numeric singles and pairs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MeasureCacheStats {
    /// Reused results.
    pub hits: u64,
    /// Backend measurements attempted.
    pub misses: u64,
    /// Results evicted by capacity pressure.
    pub evictions: u64,
    /// Number of cached measurements.
    pub entries: usize,
    /// Estimated payload bytes in both generations.
    pub bytes: usize,
    /// Incremented on explicit invalidation, including refresh.
    pub generation: u64,
}

/// Width calculation for [`CachedMeasurer::advance`]. Full metrics always use exact measurement.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MeasurementMode {
    /// Measure the entire line with its shaping context.
    #[default]
    Exact,
    /// Estimate changing numeric labels from single and pair advances.
    /// Contextual substitutions and rounding can cause differences.
    /// Ineligible requests automatically use exact measurement.
    Numeric,
}

/// Two generations of exact, color-independent measurements. Hits in the
/// previous generation are promoted. Failed measurements are never cached.
///
/// Call [`Self::clear`] when host fonts, implicit locale or document direction change.
/// For a drawing backend, [`TextRasterizer::refresh`] also refreshes the wrapped backend.
#[derive(Debug)]
pub struct CachedMeasurer<M> {
    inner: M,
    limits: MeasureCacheLimits,
    stats: MeasureCacheStats,
    hash: RandomState,
    current: Generation,
    previous: Generation,
}

impl<M> CachedMeasurer<M> {
    /// Wrap a layout-only measurer or a combined measurement and drawing backend.
    pub fn new(inner: M, limits: MeasureCacheLimits) -> Self {
        Self {
            inner,
            limits,
            stats: MeasureCacheStats::default(),
            hash: RandomState::new(),
            current: Generation::default(),
            previous: Generation::default(),
        }
    }

    /// Current occupancy and lifetime counters.
    pub fn stats(&self) -> MeasureCacheStats {
        MeasureCacheStats {
            entries: self.current.entries.len() + self.previous.entries.len(),
            bytes: self.current.bytes + self.previous.bytes,
            ..self.stats
        }
    }

    /// Drop cached results while retaining hit and miss counts.
    pub fn clear(&mut self) {
        self.current = Generation::default();
        self.previous = Generation::default();
        self.stats.generation += 1;
    }

    /// Return the wrapped backend, discarding the cache.
    pub fn into_inner(self) -> M {
        self.inner
    }

    fn insert(&mut self, hash: u64, entry: Entry) {
        let limits = self.limits;
        let total = self.stats();
        if self.current.entries.len() >= limits.entries.div_ceil(2)
            || self.current.bytes >= limits.bytes.div_ceil(2)
            || total.entries >= limits.entries
            || total.bytes > limits.bytes - entry.bytes
        {
            self.stats.evictions += self.previous.entries.len() as u64;
            std::mem::swap(&mut self.previous, &mut self.current);
            self.current.entries.clear();
            self.current.bytes = 0;
            if self.previous.entries.len() >= limits.entries
                || self.previous.bytes > limits.bytes - entry.bytes
            {
                self.stats.evictions += self.previous.entries.len() as u64;
                self.previous.entries.clear();
                self.previous.bytes = 0;
            }
        }
        self.current.bytes += entry.bytes;
        if let Some(old) = self.current.entries.insert(hash, entry) {
            self.current.bytes -= old.bytes;
            self.stats.evictions += 1;
        }
    }
}

impl<M: TextMeasurer> CachedMeasurer<M> {
    /// Return only the pen advance in physical pixels. Numeric mode is limited
    /// to explicit LTR ASCII digits and separators with default font features.
    /// Use exact mode for caret placement, clipping and final line breaking.
    pub fn advance(&mut self, request: &TextRequest, mode: MeasurementMode) -> Result<f32> {
        request.validate()?;
        let text = request.text.as_str();
        if mode == MeasurementMode::Numeric
            && request.direction == TextDirection::LeftToRight
            && request.features.is_empty()
            && self.limits.entries > 0
            && self.limits.bytes > 0
            && (3..=64).contains(&text.len())
            && text
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'.' | b',' | b':' | b'+' | b'-' | b' '))
            && text.bytes().any(|b| b.is_ascii_digit())
        {
            let mut width = f64::from(self.lookup(request, &text[..2])?.advance_px);
            for i in 1..text.len() - 1 {
                width += f64::from(self.lookup(request, &text[i..i + 2])?.advance_px)
                    - f64::from(self.lookup(request, &text[i..i + 1])?.advance_px);
            }
            let width = width as f32;
            if width.is_finite() && width >= 0.0 {
                return Ok(width);
            }
        }
        Ok(self.lookup(request, text)?.advance_px)
    }

    fn cached(&mut self, key: Key<'_>, hash: u64) -> Option<TextMetrics> {
        let matches = |e: &&Entry| Key::new(&e.request, &e.request.text) == key;
        if let Some(e) = self.current.entries.get(&hash).filter(matches) {
            self.stats.hits += 1;
            return Some(e.metrics);
        }
        if self.previous.entries.get(&hash).filter(matches).is_some() {
            let entry = self.previous.entries.remove(&hash).unwrap();
            self.previous.bytes -= entry.bytes;
            let metrics = entry.metrics;
            self.insert(hash, entry);
            self.stats.hits += 1;
            return Some(metrics);
        }
        None
    }

    fn lookup(&mut self, request: &TextRequest, text: &str) -> Result<TextMetrics> {
        let key = Key::new(request, text);
        let hash = self.hash.hash_one(key);
        if let Some(metrics) = self.cached(key, hash) {
            return Ok(metrics);
        }
        self.stats.misses += 1;
        let part = (text != request.text).then(|| TextRequest {
            text: text.to_owned(),
            query: request.query.clone(),
            features: request.features.clone(),
            font_size: request.font_size,
            pixels_per_point: request.pixels_per_point,
            direction: request.direction,
            color: request.color,
        });
        let metrics = self.inner.measure(part.as_ref().unwrap_or(request))?;
        metrics.validate()?;
        let bytes = key.bytes();
        if self.limits.entries > 0 && bytes <= self.limits.bytes {
            self.insert(
                hash,
                Entry {
                    request: part.unwrap_or_else(|| request.clone()),
                    metrics,
                    bytes,
                },
            );
        }
        Ok(metrics)
    }
}

impl<M: TextMeasurer> TextMeasurer for CachedMeasurer<M> {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        request.validate()?;
        self.lookup(request, &request.text)
    }
}

impl<M: TextMeasurer + TextRasterizer> TextRasterizer for CachedMeasurer<M> {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn capabilities(&self) -> RasterizerCapabilities {
        self.inner.capabilities()
    }

    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        request.validate()?;
        self.inner.rasterize(request)
    }

    fn shape_glyphs(&mut self, request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        self.inner.shape_glyphs(request)
    }

    fn rasterize_glyph(&mut self, request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        self.inner.rasterize_glyph(request)
    }

    fn refresh(&mut self) -> Result<()> {
        self.clear();
        self.inner.refresh()
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct Key<'a> {
    text: &'a str,
    query: &'a FontQuery,
    features: &'a FontFeatures,
    size: u32,
    scale: u32,
    direction: TextDirection,
}

impl<'a> Key<'a> {
    pub(super) fn new(req: &'a TextRequest, text: &'a str) -> Self {
        Self {
            text,
            query: &req.query,
            features: &req.features,
            size: req.font_size.to_bits(),
            scale: req.pixels_per_point.to_bits(),
            direction: req.direction,
        }
    }

    fn bytes(&self) -> usize {
        let query = self.query;
        let strings = query
            .locales
            .iter()
            .chain(&query.app_families)
            .chain(&query.base_families);
        size_of::<Entry>()
            + self.text.len()
            + size_of_val(self.features.as_slice())
            + strings
                .map(|s| size_of::<String>() + s.len())
                .sum::<usize>()
    }
}

#[derive(Debug)]
struct Entry {
    request: TextRequest,
    metrics: TextMetrics,
    bytes: usize,
}

#[derive(Debug, Default)]
struct Generation {
    entries: HashMap<u64, Entry>,
    bytes: usize,
}
