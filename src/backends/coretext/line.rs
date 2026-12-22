use std::ptr::{null, NonNull};

use objc2::rc::Retained;
use objc2_core_foundation::{
    CFArray, CFAttributedString, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
    CGFloat,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_core_text::{
    kCTFontAttributeName, kCTFontCascadeListAttribute, kCTFontFamilyNameAttribute,
    kCTFontFeatureSettingsAttribute, kCTFontOpenTypeFeatureTag, kCTFontOpenTypeFeatureValue,
    kCTFontTraitsAttribute, kCTFontWeightTrait, kCTForegroundColorFromContextAttributeName,
    kCTLanguageAttributeName, kCTParagraphStyleAttributeName, CTFont, CTFontDescriptor,
    CTFontSymbolicTraits, CTLine, CTParagraphStyle, CTParagraphStyleSetting,
    CTParagraphStyleSpecifier, CTRun, CTWritingDirection,
};

use crate::{
    raster::{
        InkBounds, RasterizedText, RasterizerCapabilities, TextDirection, TextImage, TextMeasurer,
        TextMetrics, TextRasterizer, TextRequest,
    },
    Error, FontStyle, Result, TextIndex, TextRange,
};

/// Actual font used for a run of a Core Text line, in visual run order.
/// The logical ranges in RTL text need not be monotonically increasing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CoreTextRun {
    /// Logical range in the requested string.
    pub range: TextRange,
    /// Family selected after fallback.
    pub family_name: String,
    /// Native PostScript name, not a guarantee of file access.
    pub postscript_name: String,
}

struct Line {
    request: TextRequest,
    native: CFRetained<CTLine>,
    metrics: TextMetrics,
}

/// Measures and paints one line on macOS and iOS without opening font files.
/// The last shaped line can be redrawn in another color. Keep this object
/// on its owning thread and refresh it when system fonts or settings change.
#[derive(Default)]
pub struct CoreTextRasterizer {
    last: Option<Line>,
}

impl std::fmt::Debug for CoreTextRasterizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreTextRasterizer")
            .field("has_line", &self.last.is_some())
            .finish()
    }
}

impl CoreTextRasterizer {
    /// Create a renderer. Font selection is deferred until a line is requested.
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the current user's preferred iOS body size in logical points.
    /// Re-read on a content size category change, before applying display scale.
    #[cfg(target_os = "ios")]
    pub fn preferred_body_size() -> f32 {
        // SAFETY: UIKit's immutable body style and the returned live font.
        unsafe {
            objc2_ui_kit::UIFont::preferredFontForTextStyle(objc2_ui_kit::UIFontTextStyleBody)
                .pointSize() as f32
        }
    }

    fn prepare(&mut self, request: &TextRequest) -> Result<&Line> {
        request.validate()?;
        if !request.query.app_families.is_empty()
            || !request.query.allow_system_fallback
            || request.query.stretch.percentage() != 100
        {
            return Err(Error::UnsupportedFeature(
                "Core Text line app registry, restricted fallback or stretch",
            ));
        }
        if self
            .last
            .as_ref()
            .is_none_or(|l| !l.request.same_geometry(request))
        {
            self.last = Some(Line::new(request)?);
        }
        Ok(self.last.as_ref().unwrap())
    }

    /// Inspect the same shaped line used by measure and draw, without loading SFNT data.
    pub fn runs(&mut self, request: &TextRequest) -> Result<Vec<CoreTextRun>> {
        let line = self.prepare(request)?;
        let index = TextIndex::new(&request.text)?;
        // SAFETY: CTLineGetGlyphRuns returns CTRun objects. Each run's attributes
        // are keyed by CFString; verify the dynamic font type before use.
        unsafe {
            let runs = line.native.glyph_runs();
            let runs: &CFArray<CTRun> = runs.cast_unchecked();
            runs.iter()
                .map(|run| {
                    let attrs = run.attributes();
                    let attrs: &CFDictionary<CFString, CFType> = attrs.cast_unchecked();
                    let font = attrs
                        .get(kCTFontAttributeName)
                        .and_then(|f| f.downcast::<CTFont>().ok())
                        .ok_or_else(|| Error::Platform("Core Text run has no font".into()))?;
                    let range = run.string_range();
                    let start = u32::try_from(range.location)
                        .map_err(|_| Error::Platform("invalid run start".into()))?;
                    let end = range
                        .location
                        .checked_add(range.length)
                        .and_then(|n| u32::try_from(n).ok())
                        .ok_or_else(|| Error::Platform("invalid run end".into()))?;
                    Ok(CoreTextRun {
                        range: index.range_from_utf16(start..end)?,
                        family_name: font.family_name().to_string(),
                        postscript_name: font.post_script_name().to_string(),
                    })
                })
                .collect()
        }
    }
}

fn ui_weight(value: u16) -> CGFloat {
    #[cfg(target_os = "macos")]
    use objc2_app_kit::{
        NSFontWeightBlack as Black, NSFontWeightBold as Bold, NSFontWeightHeavy as Heavy,
        NSFontWeightLight as Light, NSFontWeightMedium as Medium, NSFontWeightRegular as Regular,
        NSFontWeightSemibold as Semibold, NSFontWeightThin as Thin,
        NSFontWeightUltraLight as UltraLight,
    };
    #[cfg(target_os = "ios")]
    use objc2_ui_kit::{
        UIFontWeightBlack as Black, UIFontWeightBold as Bold, UIFontWeightHeavy as Heavy,
        UIFontWeightLight as Light, UIFontWeightMedium as Medium, UIFontWeightRegular as Regular,
        UIFontWeightSemibold as Semibold, UIFontWeightThin as Thin,
        UIFontWeightUltraLight as UltraLight,
    };
    // SAFETY: immutable platform constants.
    unsafe {
        match value {
            0..=149 => UltraLight,
            150..=249 => Thin,
            250..=349 => Light,
            350..=449 => Regular,
            450..=549 => Medium,
            550..=649 => Semibold,
            650..=749 => Bold,
            750..=849 => Heavy,
            _ => Black,
        }
    }
}

fn system_font(size: CGFloat, weight: CGFloat) -> CFRetained<CTFont> {
    #[cfg(target_os = "macos")]
    use objc2_app_kit::NSFont as PlatformFont;
    #[cfg(target_os = "ios")]
    use objc2_ui_kit::UIFont as PlatformFont;
    let f = PlatformFont::systemFontOfSize_weight(size, weight);
    // SAFETY: NSFont and UIFont bridge to CTFont. Move the retained reference once.
    unsafe { CFRetained::from_raw(NonNull::new(Retained::into_raw(f).cast()).unwrap()) }
}

fn line_font(req: &TextRequest) -> CFRetained<CTFont> {
    let q = &req.query;
    let size = req.font_size as CGFloat;
    let weight = ui_weight(q.weight.value());
    // SAFETY: the documented descriptor dictionaries use CFString keys and
    // CFNumber traits. All objects are retained through descriptor creation.
    unsafe {
        let weight_value = CFNumber::new_cgfloat(weight);
        let traits = CFDictionary::<CFString, CFType>::from_slices(
            &[kCTFontWeightTrait],
            &[weight_value.as_ref()],
        );
        let mut fonts = q
            .base_families
            .iter()
            .map(String::as_str)
            .chain(super::preferred_family(q))
            .filter_map(|name| {
                let family = CFString::from_str(name);
                let attrs = CFDictionary::<CFString, CFType>::from_slices(
                    &[kCTFontFamilyNameAttribute, kCTFontTraitsAttribute],
                    &[family.as_ref(), traits.as_ref()],
                );
                let desc = CTFontDescriptor::with_attributes(attrs.as_opaque());
                let f = CTFont::with_font_descriptor(&desc, size, null());
                f.family_name()
                    .to_string()
                    .eq_ignore_ascii_case(name)
                    .then_some(f)
            });
        let mut base = fonts.next().unwrap_or_else(|| system_font(size, weight));
        if q.style != FontStyle::Normal {
            let italic = CTFontSymbolicTraits(1);
            if let Some(styled) = base.copy_with_symbolic_traits(size, null(), italic, italic) {
                base = styled;
            }
        }
        let cascade: Vec<_> = fonts.map(|f| f.font_descriptor()).collect();
        if !cascade.is_empty() {
            let list = CFArray::from_retained_objects(&cascade);
            let attrs = CFDictionary::<CFString, CFType>::from_slices(
                &[kCTFontCascadeListAttribute],
                &[list.as_ref()],
            );
            let desc = CTFontDescriptor::with_attributes(attrs.as_opaque());
            base = base.copy_with_attributes(size, null(), Some(&desc));
        }
        if !req.features.is_empty() {
            let pairs: Vec<_> = req
                .features
                .as_slice()
                .iter()
                .map(|(tag, value)| {
                    let name =
                        CFString::from_str(std::str::from_utf8(tag).expect("validated ASCII tag"));
                    let n = CFNumber::new_i64(i64::from(*value));
                    CFDictionary::<CFString, CFType>::from_slices(
                        &[kCTFontOpenTypeFeatureTag, kCTFontOpenTypeFeatureValue],
                        &[name.as_ref(), n.as_ref()],
                    )
                })
                .collect();
            let list = CFArray::from_retained_objects(&pairs);
            let attrs = CFDictionary::<CFString, CFType>::from_slices(
                &[kCTFontFeatureSettingsAttribute],
                &[list.as_ref()],
            );
            let desc = CTFontDescriptor::with_attributes(attrs.as_opaque());
            base = base.copy_with_attributes(size, null(), Some(&desc));
        }
        base
    }
}

impl Line {
    fn new(req: &TextRequest) -> Result<Self> {
        let font = line_font(req);
        let text = CFString::from_str(&req.text);
        let lang = req
            .query
            .locales
            .first()
            .map(|s| CFString::from_str(&crate::query::normalize_bcp47_locale(s)));
        let dir = match req.direction {
            TextDirection::HostDefault => CTWritingDirection::Natural,
            TextDirection::LeftToRight => CTWritingDirection::LeftToRight,
            TextDirection::RightToLeft => CTWritingDirection::RightToLeft,
        };
        let setting = CTParagraphStyleSetting {
            spec: CTParagraphStyleSpecifier::BaseWritingDirection,
            valueSize: size_of_val(&dir),
            value: NonNull::from(&dir).cast(),
        };
        // SAFETY: the paragraph setting points to a live CTWritingDirection;
        // the attributed string retains the immutable values and CTLine retains
        // the shaped result. The two out-pointers are separate CGFloat variables.
        unsafe {
            let paragraph = CTParagraphStyle::new(&setting, 1);
            let mut keys = vec![
                kCTFontAttributeName,
                kCTParagraphStyleAttributeName,
                kCTForegroundColorFromContextAttributeName,
            ];
            let mut values: Vec<&CFType> = vec![
                font.as_ref(),
                paragraph.as_ref(),
                CFBoolean::new(true).as_ref(),
            ];
            if let Some(lang) = &lang {
                keys.push(kCTLanguageAttributeName);
                values.push(lang.as_ref());
            }
            let attrs = CFDictionary::from_slices(&keys, &values);
            let attributed = CFAttributedString::new(None, Some(&text), Some(attrs.as_opaque()))
                .ok_or_else(|| Error::Platform("could not create attributed line".into()))?;
            let native = CTLine::with_attributed_string(&attributed);
            let (mut ascent, mut descent, mut leading) = (0.0, 0.0, 0.0);
            let advance = native.typographic_bounds(&mut ascent, &mut descent, &mut leading);
            if req.text.is_empty() {
                ascent = font.ascent();
                descent = font.descent();
                leading = font.leading();
            }
            let rect = native.image_bounds(None);
            let scale = req.pixels_per_point;
            let ink_bounds_px =
                (rect.size.width > 0.0 && rect.size.height > 0.0).then(|| InkBounds {
                    left: rect.origin.x as f32 * scale,
                    top: -(rect.origin.y + rect.size.height) as f32 * scale,
                    right: (rect.origin.x + rect.size.width) as f32 * scale,
                    bottom: -rect.origin.y as f32 * scale,
                });
            let metrics = TextMetrics::new(
                advance as f32 * scale,
                ascent as f32 * scale,
                descent as f32 * scale,
            )
            .with_leading((leading as f32 * scale).max(0.0))
            .with_ink_bounds(ink_bounds_px);
            metrics.validate()?;
            Ok(Self {
                request: req.clone(),
                native,
                metrics,
            })
        }
    }

    fn draw(&self, color: [u8; 4]) -> Result<RasterizedText> {
        let metrics = self.metrics;
        let mut result = RasterizedText {
            image: TextImage::empty(),
            offset_px: [0.0; 2],
            advance_px: metrics.advance_px,
            ascent_px: metrics.ascent_px,
            descent_px: metrics.descent_px,
            missing_glyphs: None,
        };
        let Some(ink) = metrics.ink_bounds_px else {
            return Ok(result);
        };
        let left = ink.left.floor() - 1.0;
        let top = ink.top.floor() - 1.0;
        let width = (ink.right.ceil() - left + 1.0) as u32;
        let height = (ink.bottom.ceil() - top + 1.0) as u32;
        let mut pixels = vec![0u8; TextImage::byte_len(width, height)?];
        let space = CGColorSpace::new_device_rgb()
            .ok_or_else(|| Error::Platform("RGB unavailable".into()))?;
        let format = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
        // SAFETY: checked, tightly packed RGBA allocation. This context is
        // destroyed before the buffer is read, moved, resized or freed.
        {
            let ctx = unsafe {
                CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    width as usize,
                    height as usize,
                    8,
                    width as usize * 4,
                    Some(&space),
                    format,
                )
            }
            .ok_or_else(|| Error::Platform("could not create RGBA bitmap".into()))?;
            let context = ctx;
            let ctx = Some(context.as_ref());
            let [r, g, b, a] = color.map(|v| CGFloat::from(v) / 255.0);
            CGContext::set_rgb_fill_color(ctx, r, g, b, 1.0);
            CGContext::set_alpha(ctx, a);
            CGContext::set_should_smooth_fonts(ctx, false);
            let scale = self.request.pixels_per_point as CGFloat;
            CGContext::scale_ctm(ctx, scale, scale);
            // Quartz uses y up. The bitmap's first row is the visual top.
            CGContext::set_text_position(
                ctx,
                -left as CGFloat / scale,
                (height as CGFloat + top as CGFloat) / scale,
            );
            unsafe {
                self.native.draw(&context);
            }
        }
        super::super::apple_support::straight_rgba(&mut pixels);
        result.image = TextImage::new(width, height, pixels)?;
        result.offset_px = [left, top];
        result.validate()?;
        Ok(result)
    }
}

impl TextMeasurer for CoreTextRasterizer {
    fn measure(&mut self, request: &TextRequest) -> Result<TextMetrics> {
        Ok(self.prepare(request)?.metrics)
    }
}
impl TextRasterizer for CoreTextRasterizer {
    fn name(&self) -> &'static str {
        "coretext"
    }
    fn capabilities(&self) -> RasterizerCapabilities {
        RasterizerCapabilities::default()
            .with_explicit_direction(true)
            .with_open_type_features(true)
    }
    fn rasterize(&mut self, request: &TextRequest) -> Result<RasterizedText> {
        self.prepare(request)?.draw(request.color)
    }
    fn refresh(&mut self) -> Result<()> {
        self.last = None;
        Ok(())
    }
}
