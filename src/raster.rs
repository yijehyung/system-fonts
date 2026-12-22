//! Single-line text measurement and rasterization contracts.

mod glyph;
mod measure;
#[cfg(feature = "raster")]
mod source;

use crate::{Error, FontFeatures, FontQuery, Result};
use std::sync::Arc;

pub use glyph::{GlyphFormat, GlyphRequest, PositionedGlyph, RasterizedGlyph, ShapedGlyphLine};
pub use measure::{CachedMeasurer, MeasureCacheLimits, MeasureCacheStats, MeasurementMode};
#[cfg(feature = "raster")]
pub use source::FontRasterizer;

/// A single-line renderer that can also measure without producing pixels.
/// Host rendering does not require access to the underlying font binaries.
pub trait TextBackend: TextMeasurer + TextRasterizer {}
impl<T: TextMeasurer + TextRasterizer + ?Sized> TextBackend for T {}

/// Create the platform's line renderer without exposing font-file handles.
///
/// ```no_run
/// use system_fonts::{system_text, raster::TextRequest};
/// let mut text = system_text()?;
/// let label = TextRequest::new("12:34 한글").font_size(16.0).pixels_per_point(2.0);
/// let geometry = text.measure(&label)?;
/// let bitmap = text.rasterize(&label)?;
/// assert_eq!(bitmap.advance_px, geometry.advance_px);
/// # Ok::<(), system_fonts::Error>(())
/// ```
///
/// Browser builds use Canvas, macOS and iOS use Core Text. Other native
/// targets use the system resolver plus the `raster` adapter.
/// Returns [`Error::BackendUnavailable`] when no implementation is enabled.
pub fn system_text() -> Result<Box<dyn TextBackend>> {
    #[cfg(all(target_arch = "wasm32", feature = "browser"))]
    {
        return Ok(Box::new(crate::CanvasRasterizer::new()?));
    }
    #[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "raster"))]
    {
        return Ok(Box::new(crate::CoreTextRasterizer::new()));
    }
    #[cfg(all(
        not(target_arch = "wasm32"),
        feature = "raster",
        not(any(target_os = "macos", target_os = "ios"))
    ))]
    {
        return Ok(Box::new(FontRasterizer::new(crate::SystemFonts::new()?)));
    }
    #[allow(unreachable_code)]
    Err(Error::BackendUnavailable)
}

/// Paragraph/base text direction requested for rasterization.
#[derive(Debug, Clone, Copy, Default, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextDirection {
    /// Inherit the host/document default writing direction.
    #[default]
    HostDefault,
    /// Force left-to-right base direction.
    LeftToRight,
    /// Force right-to-left base direction.
    RightToLeft,
}

/// Single-line text rasterization parameters. Every field participates in caching.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct TextRequest {
    /// Single-line UTF-8 text to rasterize (no line breaks).
    pub text: String,
    /// Font selection query (locale, generic family, weight, style, etc.).
    pub query: FontQuery,
    /// OpenType overrides. Unsupported backends must reject nonempty settings.
    pub features: FontFeatures,
    /// Font size in logical points (`1.0..=256.0`).
    pub font_size: f32,
    /// Device pixel ratio (`0.25..=4.0`).
    pub pixels_per_point: f32,
    /// Requested base text direction.
    pub direction: TextDirection,
    /// Straight-alpha RGBA8 foreground text color.
    pub color: [u8; 4],
}

impl TextRequest {
    /// Create a default single-line rasterization request for `text`.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            query: FontQuery::default(),
            features: FontFeatures::default(),
            font_size: 24.0,
            pixels_per_point: 1.0,
            direction: TextDirection::HostDefault,
            color: [24, 32, 48, 255],
        }
    }

    #[cfg(feature = "raster")]
    pub(crate) fn same_geometry(&self, other: &Self) -> bool {
        measure::Key::new(self, &self.text) == measure::Key::new(other, &other.text)
    }

    /// Set the [`FontQuery`] used for font selection.
    pub fn query(mut self, query: FontQuery) -> Self {
        self.query = query;
        self
    }

    /// Request explicit OpenType features for both measuring and drawing.
    pub fn features(mut self, features: FontFeatures) -> Self {
        self.features = features;
        self
    }

    /// Set the logical font size in points (`1.0..=256.0`).
    pub fn font_size(mut self, font_size: f32) -> Self {
        self.font_size = font_size;
        self
    }

    /// Set the device scale factor (`0.25..=4.0`).
    pub fn pixels_per_point(mut self, pixels_per_point: f32) -> Self {
        self.pixels_per_point = pixels_per_point;
        self
    }

    /// Set the base text direction.
    pub fn direction(mut self, direction: TextDirection) -> Self {
        self.direction = direction;
        self
    }

    /// Set the foreground straight-alpha RGBA8 text color.
    pub fn color(mut self, color: [u8; 4]) -> Self {
        self.color = color;
        self
    }

    /// Validate that this request is single-line and within supported size/scale bounds.
    ///
    /// Note: unlike [`crate::SystemFonts::resolve`], an empty `text` (`""`) is accepted and
    /// rasterizes to a `0x0` [`TextImage`] with `0.0` advance.
    pub fn validate(&self) -> Result<()> {
        self.query.validate()?;
        if self.text.len() > 65536
            || self
                .text
                .chars()
                .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
            || !self.font_size.is_finite()
            || !(1.0..=256.0).contains(&self.font_size)
            || !self.pixels_per_point.is_finite()
            || !(0.25..=4.0).contains(&self.pixels_per_point)
        {
            return Err(Error::InvalidOptions(
                "invalid single-line text request".into(),
            ));
        }
        Ok(())
    }
}

/// Tight ink bounds in physical pixels relative to the left-aligned baseline origin.
/// Positive y points down. These exclude bitmap padding and may extend past the advance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InkBounds {
    /// Minimum x, possibly negative for a left overhang.
    pub left: f32,
    /// Minimum y (typically negative).
    pub top: f32,
    /// Maximum x.
    pub right: f32,
    /// Maximum y.
    pub bottom: f32,
}

/// Geometry of one line, independent of paint color and bitmap allocation.
/// Divide pixel values by the request's `pixels_per_point` for logical units.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct TextMetrics {
    /// Horizontal pen advance, including trailing spaces.
    pub advance_px: f32,
    /// Non-negative distance above the baseline.
    pub ascent_px: f32,
    /// Non-negative distance below the baseline.
    pub descent_px: f32,
    /// Non-negative font-recommended extra line gap (`0.0` if unavailable).
    pub leading_px: f32,
    /// Actual visible bounds before padding, or `None` for a line with no ink.
    pub ink_bounds_px: Option<InkBounds>,
}

impl TextMetrics {
    /// Construct line geometry with zero leading and no ink bounds.
    pub const fn new(advance_px: f32, ascent_px: f32, descent_px: f32) -> Self {
        Self {
            advance_px,
            ascent_px,
            descent_px,
            leading_px: 0.0,
            ink_bounds_px: None,
        }
    }

    /// Set [`Self::leading_px`].
    pub const fn with_leading(mut self, leading_px: f32) -> Self {
        self.leading_px = leading_px;
        self
    }

    /// Set [`Self::ink_bounds_px`].
    pub const fn with_ink_bounds(mut self, ink_bounds_px: Option<InkBounds>) -> Self {
        self.ink_bounds_px = ink_bounds_px;
        self
    }
}

/// Choose how to position a measured line without changing its glyphs.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum LineMetricsPolicy {
    /// Use the backend's ascent and descent.
    #[default]
    Font,
    /// Expand either side of the baseline to include overhanging ink.
    IncludeInk,
    /// Use a positive height in physical pixels. Split extra or negative
    /// leading evenly above and below the line. Ink may overflow the line.
    Fixed(f32),
}

/// Vertical layout relative to the top of a line in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMetrics {
    /// Distance from this line's top to the next line's top.
    pub height_px: f32,
    /// Distance down to the alphabetic baseline. Very tight fixed heights
    /// can place the baseline outside the line.
    pub baseline_px: f32,
}

impl InkBounds {
    pub(crate) fn is_finite(self) -> bool {
        [self.left, self.top, self.right, self.bottom]
            .iter()
            .all(|v| v.is_finite())
    }
}

impl TextMetrics {
    /// Derive a line box without remeasuring or clipping the original bounds.
    pub fn line_metrics(&self, policy: LineMetricsPolicy) -> Result<LineMetrics> {
        self.validate()?;
        let (mut above, mut below) = (self.ascent_px, self.descent_px);
        if let LineMetricsPolicy::Fixed(height_px) = policy {
            if !height_px.is_finite() || height_px <= 0.0 {
                return Err(Error::InvalidOptions(
                    "fixed line height must be finite and positive".into(),
                ));
            }
            return Ok(LineMetrics {
                height_px,
                baseline_px: height_px * 0.5 + (above - below) * 0.5,
            });
        }
        if let (LineMetricsPolicy::IncludeInk, Some(ink)) = (policy, self.ink_bounds_px) {
            above = above.max(-ink.top);
            below = below.max(ink.bottom);
        }
        let height_px = above + below;
        if !height_px.is_finite() {
            return Err(Error::Platform("line height overflow".into()));
        }
        Ok(LineMetrics {
            height_px,
            baseline_px: above,
        })
    }

    /// Reject nonfinite values, negative distances and inverted or empty ink rectangles.
    pub fn validate(&self) -> Result<()> {
        if [
            self.advance_px,
            self.ascent_px,
            self.descent_px,
            self.leading_px,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
            || self
                .ink_bounds_px
                .is_some_and(|b| !b.is_finite() || b.left >= b.right || b.top >= b.bottom)
        {
            return Err(Error::Platform("invalid text metrics".into()));
        }
        Ok(())
    }
}

/// Measure one line without rasterizing it or reading back pixels.
///
/// Independent of [`TextRasterizer`] so layout-only hosts need no drawing surface.
/// The request's color does not affect geometry. Implementations may be thread-local.
pub trait TextMeasurer {
    /// Measure a validated single line. Whitespace may advance without drawing any ink.
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics>;
}

impl<T: TextMeasurer + ?Sized> TextMeasurer for &mut T {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        (**self).measure(request)
    }
}

impl<T: TextMeasurer + ?Sized> TextMeasurer for Box<T> {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        (**self).measure(request)
    }
}

/// Capabilities advertised by a [`TextRasterizer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RasterizerCapabilities {
    /// Rasterizer honors explicit [`TextDirection::LeftToRight`] / [`TextDirection::RightToLeft`].
    pub explicit_direction: bool,
    /// Backend accepts OpenType feature overrides. Support per tag depends on the font.
    pub open_type_features: bool,
    /// Rasterizer enforces strict [`crate::FontPresentation`] constraints.
    pub strict_presentation: bool,
    /// Rasterizer accurately populates [`RasterizedText::missing_glyphs`].
    pub missing_glyph_detection: bool,
}

impl RasterizerCapabilities {
    /// Set [`Self::explicit_direction`].
    pub const fn with_explicit_direction(mut self, supported: bool) -> Self {
        self.explicit_direction = supported;
        self
    }

    /// Advertise OpenType feature support.
    pub const fn with_open_type_features(mut self, supported: bool) -> Self {
        self.open_type_features = supported;
        self
    }

    /// Set [`Self::strict_presentation`].
    pub const fn with_strict_presentation(mut self, supported: bool) -> Self {
        self.strict_presentation = supported;
        self
    }

    /// Set [`Self::missing_glyph_detection`].
    pub const fn with_missing_glyph_detection(mut self, supported: bool) -> Self {
        self.missing_glyph_detection = supported;
        self
    }
}

/// Straight-alpha RGBA8 rasterized glyph/line bitmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextImage {
    /// Bitmap width in physical pixels.
    pub width: u32,
    /// Bitmap height in physical pixels.
    pub height: u32,
    /// Tightly packed straight-alpha RGBA8 pixels (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
}

impl TextImage {
    /// Maximum permitted pixel count (`16,000,000` pixels).
    pub const MAX_PIXELS: usize = 16_000_000;

    /// Construct an empty `0x0` bitmap.
    pub fn empty() -> Self {
        Self {
            width: 0,
            height: 0,
            rgba: Arc::from([]),
        }
    }

    /// Construct a validated `TextImage`, verifying dimensions and RGBA byte length.
    pub fn new(width: u32, height: u32, rgba: impl Into<Arc<[u8]>>) -> Result<Self> {
        let expected = Self::byte_len(width, height)?;
        let rgba = rgba.into();
        if rgba.len() != expected {
            return Err(Error::InvalidOptions(format!(
                "text image rgba length {} does not match {}x{} ({} bytes)",
                rgba.len(),
                width,
                height,
                expected
            )));
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    /// Compute and validate the expected RGBA8 byte length for `(width, height)`.
    pub fn byte_len(width: u32, height: u32) -> Result<usize> {
        Ok(Self::pixel_count(width, height)? * 4)
    }

    fn pixel_count(width: u32, height: u32) -> Result<usize> {
        let pixels = (width as usize).checked_mul(height as usize);
        if width > 16384
            || height > 16384
            || pixels.is_none_or(|n| n > Self::MAX_PIXELS)
            || (width == 0) != (height == 0)
        {
            return Err(Error::InvalidOptions(
                "text bitmap exceeds image limits".into(),
            ));
        }
        Ok(pixels.unwrap())
    }
}

/// Rasterized bitmap and baseline metrics returned by [`TextRasterizer::rasterize`].
#[derive(Debug, Clone, PartialEq)]
pub struct RasterizedText {
    /// Rendered RGBA8 bitmap (may be `0x0` for whitespace-only text).
    pub image: TextImage,
    /// Top-left bitmap offset in physical pixels relative to the baseline origin.
    pub offset_px: [f32; 2],
    /// Horizontal advance width in physical pixels.
    pub advance_px: f32,
    /// Font ascent above the baseline in physical pixels.
    pub ascent_px: f32,
    /// Font descent below the baseline in physical pixels.
    pub descent_px: f32,
    /// Number of missing glyphs if the host can observe them, or `None` if unknown.
    pub missing_glyphs: Option<usize>,
}

impl RasterizedText {
    /// Verify bitmap byte length and finite non-negative metrics.
    pub fn validate(&self) -> Result<()> {
        if TextImage::byte_len(self.image.width, self.image.height)? != self.image.rgba.len()
            || self.offset_px.iter().any(|v| !v.is_finite())
            || [self.advance_px, self.ascent_px, self.descent_px]
                .iter()
                .any(|v| !v.is_finite() || *v < 0.0)
        {
            return Err(Error::Platform("invalid rasterizer result".into()));
        }
        Ok(())
    }
}

/// Host-neutral single-line text rasterizer contract.
///
/// Intentionally does not require `Send + Sync` so browser/virtual hosts stay on their owning thread.
pub trait TextRasterizer {
    /// Static identifier for diagnostics (for example `"browser-canvas"`).
    fn name(&self) -> &'static str;
    /// Capabilities advertised by this rasterizer.
    fn capabilities(&self) -> RasterizerCapabilities;
    /// Rasterize a single line of text according to `request`.
    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText>;
    /// Optional fast path: shape `request` into positioned glyphs without CPU pixel rasterization.
    /// Backends that do not expose per-glyph access (such as browser Canvas) return `Ok(None)`.
    fn shape_glyphs(&mut self, _request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        Ok(None)
    }
    /// Optional fast path: rasterize a single glyph previously returned by [`Self::shape_glyphs`].
    fn rasterize_glyph(&mut self, _request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        Ok(None)
    }
    /// Notify the rasterizer that host fonts or display settings changed.
    fn refresh(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<T: TextRasterizer + ?Sized> TextRasterizer for &mut T {
    fn name(&self) -> &'static str {
        (**self).name()
    }
    fn capabilities(&self) -> RasterizerCapabilities {
        (**self).capabilities()
    }
    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        (**self).rasterize(request)
    }
    fn shape_glyphs(&mut self, request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        (**self).shape_glyphs(request)
    }
    fn rasterize_glyph(&mut self, request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        (**self).rasterize_glyph(request)
    }
    fn refresh(&mut self) -> Result<()> {
        (**self).refresh()
    }
}

impl<T: TextRasterizer + ?Sized> TextRasterizer for Box<T> {
    fn name(&self) -> &'static str {
        (**self).name()
    }
    fn capabilities(&self) -> RasterizerCapabilities {
        (**self).capabilities()
    }
    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        (**self).rasterize(request)
    }
    fn shape_glyphs(&mut self, request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        (**self).shape_glyphs(request)
    }
    fn rasterize_glyph(&mut self, request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        (**self).rasterize_glyph(request)
    }
    fn refresh(&mut self) -> Result<()> {
        (**self).refresh()
    }
}
