//! Browser Canvas 2D `TextRasterizer` implementation for `wasm32`.
//! It lets the browser/device choose the system font and never claims font bytes,
//! exact face identity, or proven glyph coverage. Keep it on the owning thread.

use crate::{
    raster::{
        InkBounds, RasterizedText, RasterizerCapabilities, TextDirection, TextImage, TextMeasurer,
        TextMetrics, TextRasterizer, TextRequest,
    },
    Error, FontPresentation, FontStyle, GenericFamily, Result,
};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

/// Browser HTML5 Canvas 2D [`TextRasterizer`] backed by the host's `system-ui` font stack.
pub struct CanvasRasterizer {
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    last_font: String,
    last_lang: String,
    last_direction: &'static str,
    baseline_initialized: bool,
    cached_host_dir: Option<&'static str>,
}

impl std::fmt::Debug for CanvasRasterizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CanvasRasterizer")
            .field("width", &self.canvas.width())
            .field("height", &self.canvas.height())
            .finish()
    }
}

impl CanvasRasterizer {
    /// Create a new off-screen Canvas 2D rasterizer in the current browser document.
    pub fn new() -> Result<Self> {
        Self::with_readback_hint(false)
    }

    /// Request `willReadFrequently` on first context creation for readback-heavy workloads.
    /// With `false`, leave the browser's context defaults unchanged.
    pub fn with_readback_hint(frequent_readback: bool) -> Result<Self> {
        let document = web_sys::window()
            .and_then(|w| w.document())
            .ok_or_else(|| Error::Platform("browser document unavailable".into()))?;
        let canvas: HtmlCanvasElement = document
            .create_element("canvas")
            .map_err(browser_error)?
            .dyn_into()
            .map_err(|e| browser_error(e.into()))?;
        let ctx = context(&canvas, frequent_readback)?;
        Ok(Self {
            canvas,
            ctx,
            last_font: String::new(),
            last_lang: String::new(),
            last_direction: "",
            baseline_initialized: false,
            cached_host_dir: None,
        })
    }
}

impl TextMeasurer for CanvasRasterizer {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        validate_request(request)?;
        self.configure(request)?;
        let metrics = self
            .ctx
            .measure_text(&request.text)
            .map_err(browser_error)?;
        let size = (request.font_size * request.pixels_per_point) as f64;
        let ascent = metrics.font_bounding_box_ascent();
        let descent = metrics.font_bounding_box_descent();
        let bounds = InkBounds {
            left: -metrics.actual_bounding_box_left() as f32,
            top: -metrics.actual_bounding_box_ascent() as f32,
            right: metrics.actual_bounding_box_right() as f32,
            bottom: metrics.actual_bounding_box_descent() as f32,
        };
        if !bounds.is_finite() || bounds.left > bounds.right || bounds.top > bounds.bottom {
            return Err(Error::Platform("invalid Canvas ink bounds".into()));
        }
        let empty = bounds.left == bounds.right || bounds.top == bounds.bottom;
        let result = TextMetrics::new(
            metrics.width() as f32,
            if ascent.is_finite() && ascent > 0.0 {
                ascent as f32
            } else {
                (size * 0.8) as f32
            },
            if descent.is_finite() && descent >= 0.0 {
                descent as f32
            } else {
                (size * 0.2) as f32
            },
        )
        .with_ink_bounds((!empty).then_some(bounds));
        result.validate()?;
        Ok(result)
    }
}

impl TextRasterizer for CanvasRasterizer {
    fn name(&self) -> &'static str {
        "browser-canvas"
    }

    fn capabilities(&self) -> RasterizerCapabilities {
        RasterizerCapabilities {
            explicit_direction: true,
            open_type_features: false,
            strict_presentation: false,
            missing_glyph_detection: false,
        }
    }

    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        let metrics = self.measure(request)?;
        self.draw(request, metrics)
    }

    fn refresh(&mut self) -> Result<()> {
        self.canvas.set_width(0);
        self.canvas.set_height(0);
        self.last_font.clear();
        self.last_lang.clear();
        self.last_direction = "";
        self.baseline_initialized = false;
        self.cached_host_dir = None;
        Ok(())
    }
}

impl CanvasRasterizer {
    fn configure(&mut self, request: &TextRequest) -> Result<()> {
        let lang = request
            .query
            .locales
            .first()
            .map(|s| crate::query::normalize_bcp47_locale(s))
            .unwrap_or_default();
        if self.last_lang != lang {
            self.canvas.set_lang(&lang);
            self.last_lang = lang;
        }
        let font = css_font(request)?;
        if self.last_font != font {
            self.ctx.set_font(&font);
            self.last_font = font;
        }
        if !self.baseline_initialized {
            self.ctx.set_text_baseline("alphabetic");
            self.ctx.set_text_align("left");
            self.baseline_initialized = true;
        }
        let direction = match request.direction {
            TextDirection::HostDefault => *self.cached_host_dir.get_or_insert_with(|| {
                let rtl = web_sys::window()
                    .and_then(|w| {
                        let root = w.document()?.document_element()?;
                        w.get_computed_style(&root)
                            .ok()??
                            .get_property_value("direction")
                            .ok()
                    })
                    .is_some_and(|value| value == "rtl");
                if rtl {
                    "rtl"
                } else {
                    "ltr"
                }
            }),
            TextDirection::LeftToRight => "ltr",
            TextDirection::RightToLeft => "rtl",
        };
        if self.last_direction != direction {
            js_sys::Reflect::set(self.ctx.as_ref(), &"direction".into(), &direction.into())
                .map_err(browser_error)?;
            self.last_direction = direction;
        }
        Ok(())
    }

    fn draw(&mut self, request: &TextRequest, metrics: TextMetrics) -> Result<RasterizedText> {
        let mut result = RasterizedText {
            image: TextImage::empty(),
            offset_px: [0.0, 0.0],
            advance_px: metrics.advance_px,
            ascent_px: metrics.ascent_px,
            descent_px: metrics.descent_px,
            missing_glyphs: None,
        };
        if let Some(bounds) = metrics.ink_bounds_px {
            let left = bounds.left.floor() - 1.0;
            let top = bounds.top.floor() - 1.0;
            let width = (bounds.right.ceil() - left + 1.0) as u32;
            let height = (bounds.bottom.ceil() - top + 1.0) as u32;
            TextImage::byte_len(width, height)?;
            if self.canvas.width() < width || self.canvas.height() < height {
                let grow_w = self.canvas.width().max(width);
                let grow_h = self.canvas.height().max(height);
                let (grow_w, grow_h) = if TextImage::byte_len(grow_w, grow_h).is_ok() {
                    (grow_w, grow_h)
                } else {
                    (width, height)
                };
                self.canvas.set_width(grow_w);
                self.canvas.set_height(grow_h);
                // Resizing an HTML5 canvas resets its 2D context state.
                self.last_font.clear();
                self.last_direction = "";
                self.baseline_initialized = false;
                self.configure(request)?;
            }
            self.ctx.set_global_alpha(request.color[3] as f64 / 255.0);
            self.ctx.set_fill_style_str(&format!(
                "rgb({},{},{})",
                request.color[0], request.color[1], request.color[2]
            ));
            self.ctx.clear_rect(0.0, 0.0, width as f64, height as f64);
            self.ctx
                .fill_text(&request.text, -f64::from(left), -f64::from(top))
                .map_err(browser_error)?;
            let data = self
                .ctx
                .get_image_data(0.0, 0.0, width as f64, height as f64)
                .map_err(browser_error)?;
            result.image = TextImage {
                width,
                height,
                rgba: data.data().0.into(),
            };
            result.offset_px = [left, top];
        }
        result.validate()?;
        Ok(result)
    }
}

fn validate_request(request: &TextRequest) -> Result<()> {
    request.validate()?;
    if !request.features.is_empty() {
        return Err(Error::UnsupportedFeature(
            "Canvas OpenType feature overrides",
        ));
    }
    if request.query.presentation != FontPresentation::Auto
        || request.query.stretch.percentage() != 100
        || !request.query.app_families.is_empty()
        || !request.query.allow_system_fallback
    {
        return Err(Error::UnsupportedFeature(
            "Canvas strict presentation/stretch/app-font registry/fallback restriction",
        ));
    }
    Ok(())
}

fn context(
    canvas: &HtmlCanvasElement,
    frequent_readback: bool,
) -> Result<CanvasRenderingContext2d> {
    let context = if frequent_readback {
        let options = js_sys::Object::new();
        js_sys::Reflect::set(&options, &"willReadFrequently".into(), &JsValue::TRUE)
            .map_err(browser_error)?;
        canvas.get_context_with_context_options("2d", &options)
    } else {
        canvas.get_context("2d")
    };
    context
        .map_err(browser_error)?
        .ok_or_else(|| Error::Platform("Canvas 2D context unavailable".into()))?
        .dyn_into()
        .map_err(|e| browser_error(e.into()))
}

fn css_font(request: &TextRequest) -> Result<String> {
    let mut families = request
        .query
        .base_families
        .iter()
        .map(|n| quoted_family(n))
        .collect::<Result<Vec<_>>>()?;
    families.push(
        match request
            .query
            .generic_family
            .unwrap_or(GenericFamily::SystemUi)
        {
            GenericFamily::Serif => "serif",
            GenericFamily::SansSerif => "sans-serif",
            GenericFamily::Monospace => "monospace",
            GenericFamily::Cursive => "cursive",
            GenericFamily::Fantasy => "fantasy",
            GenericFamily::SystemUi => "system-ui",
            GenericFamily::Emoji => "emoji",
            GenericFamily::Math => "math",
        }
        .into(),
    );
    Ok(format!(
        "{} {} {}px {}",
        match request.query.style {
            FontStyle::Normal => "normal",
            FontStyle::Italic => "italic",
            FontStyle::Oblique => "oblique",
        },
        request.query.weight.value(),
        request.font_size * request.pixels_per_point,
        families.join(", ")
    ))
}

fn quoted_family(name: &str) -> Result<String> {
    if name.chars().any(char::is_control) {
        return Err(Error::InvalidOptions(
            "CSS font family contains control characters".into(),
        ));
    }
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn browser_error(error: JsValue) -> Error {
    Error::Platform(format!("browser Canvas: {error:?}"))
}
