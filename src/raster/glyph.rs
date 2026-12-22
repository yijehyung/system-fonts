use super::TextImage;
use crate::{Error, Result};

/// Single positioned glyph produced by [`super::TextRasterizer::shape_glyphs`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct PositionedGlyph {
    /// Opaque key identifying the resolved font face, scaled pixel size, variations, and synthetic flags.
    pub font_key: u64,
    /// Font-local glyph index.
    pub glyph_id: u16,
    /// UTF-8 byte offset (cluster) within the original request text.
    pub cluster: u32,
    /// Pen-relative X coordinate in physical pixels.
    pub x_px: f32,
    /// Pen-relative Y coordinate in physical pixels (positive down).
    pub y_px: f32,
    /// Horizontal pen advance in physical pixels.
    pub x_advance_px: f32,
    /// Whether this glyph may render as a multi-color bitmap/outline (e.g. color emoji).
    pub is_color: bool,
}

impl PositionedGlyph {
    /// Set the glyph's origin and advance in physical pixels and its UTF-8 cluster offset.
    pub const fn new(
        font_key: u64,
        glyph_id: u16,
        cluster: u32,
        [x_px, y_px]: [f32; 2],
        x_advance_px: f32,
        is_color: bool,
    ) -> Self {
        Self {
            font_key,
            glyph_id,
            cluster,
            x_px,
            y_px,
            x_advance_px,
            is_color,
        }
    }
}

/// Shaped single-line glyph sequence returned by [`super::TextRasterizer::shape_glyphs`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ShapedGlyphLine {
    /// Total horizontal advance in physical pixels.
    pub advance_px: f32,
    /// Font ascent above the baseline in physical pixels.
    pub ascent_px: f32,
    /// Font descent below the baseline in physical pixels.
    pub descent_px: f32,
    /// Number of `.notdef` glyphs observed during shaping.
    pub missing_glyphs: usize,
    /// Positioned glyphs in visual paint order.
    pub glyphs: Vec<PositionedGlyph>,
}

impl ShapedGlyphLine {
    /// Construct an empty shaped line with zero advance and no glyphs.
    pub fn empty() -> Self {
        Self {
            advance_px: 0.0,
            ascent_px: 0.0,
            descent_px: 0.0,
            missing_glyphs: 0,
            glyphs: Vec::new(),
        }
    }
}

/// Pixel buffer format of a [`RasterizedGlyph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GlyphFormat {
    /// Single-channel 8-bit coverage mask (`width * height` bytes).
    AlphaMask,
    /// Straight-alpha RGBA8 pixels (`width * height * 4` bytes).
    ColorRgba,
}

impl GlyphFormat {
    /// Returns `true` for multi-channel color glyph formats such as [`Self::ColorRgba`].
    pub const fn is_color(self) -> bool {
        matches!(self, Self::ColorRgba)
    }
}

/// Parameters for rasterizing a single glyph via [`super::TextRasterizer::rasterize_glyph`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct GlyphRequest {
    /// Opaque font key from [`PositionedGlyph::font_key`].
    pub font_key: u64,
    /// Font-local glyph index from [`PositionedGlyph::glyph_id`].
    pub glyph_id: u16,
    /// Subpixel placement offset `[x, y]` in physical pixels (typically `0.0..1.0`).
    pub subpixel_offset: [f32; 2],
    /// Foreground straight-alpha RGBA8 color used for default-colored `COLR` layers.
    pub color: [u8; 4],
}

impl GlyphRequest {
    /// Create a glyph rasterization request at zero subpixel offset with opaque white default color.
    pub const fn new(font_key: u64, glyph_id: u16) -> Self {
        Self {
            font_key,
            glyph_id,
            subpixel_offset: [0.0, 0.0],
            color: [255, 255, 255, 255],
        }
    }

    /// Create a glyph rasterization request targeting `glyph`.
    pub const fn from_glyph(glyph: &PositionedGlyph) -> Self {
        Self::new(glyph.font_key, glyph.glyph_id)
    }

    /// Set `[x, y]` subpixel placement offsets in physical pixels.
    pub const fn subpixel_offset(mut self, offset: [f32; 2]) -> Self {
        self.subpixel_offset = offset;
        self
    }

    /// Set the horizontal subpixel placement offset in physical pixels.
    pub const fn subpixel_x(mut self, x: f32) -> Self {
        self.subpixel_offset[0] = x;
        self
    }

    /// Set the foreground straight-alpha RGBA8 color.
    pub const fn color(mut self, color: [u8; 4]) -> Self {
        self.color = color;
        self
    }
}

/// Single rasterized glyph bitmap returned by [`super::TextRasterizer::rasterize_glyph`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RasterizedGlyph {
    /// Bitmap width in physical pixels (`0` for whitespace/invisible glyphs).
    pub width: u32,
    /// Bitmap height in physical pixels (`0` for whitespace/invisible glyphs).
    pub height: u32,
    /// Left bearing in physical pixels relative to glyph origin X (`draw_x = floor(gx) + left_px`).
    pub left_px: i32,
    /// Top bearing in physical pixels above the baseline (`draw_y = baseline_y - top_px`).
    pub top_px: i32,
    /// Pixel format describing [`Self::data`].
    pub format: GlyphFormat,
    /// Tightly packed pixel buffer.
    pub data: Vec<u8>,
}

impl RasterizedGlyph {
    /// Validate the bitmap dimensions and tightly packed pixel data.
    /// Invisible glyphs use a zero-by-zero bitmap.
    pub fn new(
        width: u32,
        height: u32,
        left_px: i32,
        top_px: i32,
        format: GlyphFormat,
        data: Vec<u8>,
    ) -> Result<Self> {
        let pixels = TextImage::pixel_count(width, height)?;
        let expected = match format {
            GlyphFormat::AlphaMask => pixels,
            GlyphFormat::ColorRgba => pixels * 4,
        };
        if data.len() != expected {
            return Err(Error::InvalidOptions(format!(
                "glyph has {} bytes, expected {expected}",
                data.len()
            )));
        }
        Ok(Self {
            width,
            height,
            left_px,
            top_px,
            format,
            data,
        })
    }
}
