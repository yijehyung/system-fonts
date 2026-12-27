use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    ptr::{null, null_mut, NonNull},
};

use objc2::rc::Retained;
use objc2_core_foundation::{
    CFArray, CFAttributedString, CFBoolean, CFDictionary, CFIndex, CFNumber, CFRange, CFRetained,
    CFString, CFType, CGFloat, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGGlyph, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_core_text::{
    kCTFontAttributeName, kCTFontCascadeListAttribute, kCTFontFamilyNameAttribute,
    kCTFontFeatureSettingsAttribute, kCTFontOpenTypeFeatureTag, kCTFontOpenTypeFeatureValue,
    kCTFontTraitsAttribute, kCTFontWeightTrait, kCTForegroundColorFromContextAttributeName,
    kCTLanguageAttributeName, kCTParagraphStyleAttributeName, CTFont, CTFontDescriptor,
    CTFontOrientation, CTFontSymbolicTraits, CTLine, CTParagraphStyle, CTParagraphStyleSetting,
    CTParagraphStyleSpecifier, CTRun, CTWritingDirection,
};

use crate::{
    raster::{
        GlyphFormat, GlyphRequest, InkBounds, PositionedGlyph, RasterizedGlyph, RasterizedText,
        RasterizerCapabilities, ShapedGlyphLine, TextDirection, TextImage, TextMeasurer,
        TextMetrics, TextRasterizer, TextRequest,
    },
    Error, FontStyle, Result, TextIndex, TextRange,
};

const MAX_BASE_FONTS: usize = 64;
const MAX_GLYPH_FONTS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct BaseFontKey {
    query: crate::FontQuery,
    size_bits: u32,
    features: Vec<([u8; 4], u32)>,
}

impl BaseFontKey {
    fn from_request(req: &TextRequest) -> Self {
        Self {
            query: req.query.clone(),
            size_bits: req.font_size.to_bits(),
            features: req.features.as_slice().to_vec(),
        }
    }
}

struct GlyphFontEntry {
    font: CFRetained<CTFont>,
    scale: f32,
    is_color: bool,
    last_used: u64,
}

fn evict_lru_quarter<K: Eq + Hash + Clone, V>(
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

fn compute_ct_glyph_font_key(font: &CTFont, scale: f32) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // SAFETY: CoreText getters on a valid CTFont. When present, the variation
    // dictionary maps axis identifier CFNumbers to coordinate CFNumbers; we
    // downcast dynamically before reading.
    unsafe {
        font.post_script_name().to_string().hash(&mut h);
        font.size().to_bits().hash(&mut h);
        scale.to_bits().hash(&mut h);
        if let Some(vars) = font.variation() {
            let vars: &CFDictionary<CFType, CFType> = vars.cast_unchecked();
            if !vars.is_empty() {
                let (keys, vals) = vars.to_vecs();
                let mut pairs: Vec<(i64, u64)> = keys
                    .into_iter()
                    .zip(vals)
                    .filter_map(|(k, v)| {
                        let k_num = k.downcast::<CFNumber>().ok()?;
                        let v_num = v.downcast::<CFNumber>().ok()?;
                        let axis = k_num.as_i64()?;
                        let coord = v_num.as_f64()?;
                        let norm = if coord == 0.0 { 0.0 } else { coord };
                        Some((axis, norm.to_bits()))
                    })
                    .collect();
                pairs.sort_unstable_by_key(|(axis, _)| *axis);
                pairs.hash(&mut h);
            }
        }
    }
    h.finish()
}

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
    base_fonts: HashMap<BaseFontKey, (CFRetained<CTFont>, u64)>,
    glyph_fonts: HashMap<u64, GlyphFontEntry>,
    color_space: Option<CFRetained<CGColorSpace>>,
    cache_tick: u64,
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
            self.cache_tick = self.cache_tick.wrapping_add(1);
            let tick = self.cache_tick;
            let key = BaseFontKey::from_request(request);
            let font = if let Some((f, used)) = self.base_fonts.get_mut(&key) {
                *used = tick;
                f.clone()
            } else {
                evict_lru_quarter(&mut self.base_fonts, MAX_BASE_FONTS, |(_, t)| *t);
                let created = line_font(request);
                self.base_fonts.insert(key, (created.clone(), tick));
                created
            };
            self.last = Some(Line::new(request, &font)?);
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
    fn new(req: &TextRequest, font: &CTFont) -> Result<Self> {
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
                (rect.size.width > 0.0 && rect.size.height > 0.0).then_some(InkBounds {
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
        self.prepare(request)?;
        let line = self.last.as_ref().unwrap();
        line.draw(request.color)
    }
    fn shape_glyphs(&mut self, request: &TextRequest) -> Result<Option<ShapedGlyphLine>> {
        self.prepare(request)?;
        let scale = request.pixels_per_point;
        let mut out = ShapedGlyphLine::empty();
        let line_metrics = self.last.as_ref().unwrap().metrics;
        out.advance_px = line_metrics.advance_px;
        out.ascent_px = line_metrics.ascent_px;
        out.descent_px = line_metrics.descent_px;
        if request.text.is_empty() {
            return Ok(Some(out));
        }

        // Build UTF-16 code-unit offset -> UTF-8 byte offset table once for cluster mapping.
        let mut utf16_to_utf8 = Vec::with_capacity(request.text.len() + 1);
        for (byte_idx, ch) in request.text.char_indices() {
            let u16_len = ch.len_utf16();
            for _ in 0..u16_len {
                utf16_to_utf8.push(byte_idx as u32);
            }
        }
        utf16_to_utf8.push(request.text.len() as u32);

        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;

        let native = self.last.as_ref().unwrap().native.clone();
        unsafe {
            let runs = native.glyph_runs();
            let runs: &CFArray<CTRun> = runs.cast_unchecked();
            let mut glyphs_buf: Vec<CGGlyph> = Vec::new();
            let mut pos_buf: Vec<CGPoint> = Vec::new();
            let mut adv_buf: Vec<CGSize> = Vec::new();
            let mut idx_buf: Vec<CFIndex> = Vec::new();

            for run in runs.iter() {
                let count = run.glyph_count();
                if count <= 0 {
                    continue;
                }
                let count_usize = count as usize;
                let attrs = run.attributes();
                let attrs: &CFDictionary<CFString, CFType> = attrs.cast_unchecked();
                let font = attrs
                    .get(kCTFontAttributeName)
                    .and_then(|f| f.downcast::<CTFont>().ok())
                    .ok_or_else(|| Error::Platform("Core Text run has no font".into()))?;
                let font_key = compute_ct_glyph_font_key(&font, scale);
                let is_color = if let Some(entry) = self.glyph_fonts.get_mut(&font_key) {
                    entry.last_used = tick;
                    entry.is_color
                } else {
                    let is_color = font
                        .symbolic_traits()
                        .contains(CTFontSymbolicTraits::ColorGlyphsTrait);
                    evict_lru_quarter(&mut self.glyph_fonts, MAX_GLYPH_FONTS, |e| e.last_used);
                    self.glyph_fonts.insert(
                        font_key,
                        GlyphFontEntry {
                            font: font.clone(),
                            scale,
                            is_color,
                            last_used: tick,
                        },
                    );
                    is_color
                };

                glyphs_buf.resize(count_usize, 0);
                pos_buf.resize(count_usize, CGPoint::new(0.0, 0.0));
                adv_buf.resize(count_usize, CGSize::new(0.0, 0.0));
                idx_buf.resize(count_usize, 0);
                let range = CFRange {
                    location: 0,
                    length: count,
                };
                run.glyphs(range, NonNull::new_unchecked(glyphs_buf.as_mut_ptr()));
                run.positions(range, NonNull::new_unchecked(pos_buf.as_mut_ptr()));
                run.advances(range, NonNull::new_unchecked(adv_buf.as_mut_ptr()));
                run.string_indices(range, NonNull::new_unchecked(idx_buf.as_mut_ptr()));

                out.glyphs.reserve(count_usize);
                for i in 0..count_usize {
                    let gid = glyphs_buf[i];
                    if gid == 0 {
                        out.missing_glyphs += 1;
                    }
                    let u16_pos = (idx_buf[i].max(0) as usize).min(utf16_to_utf8.len() - 1);
                    let cluster = utf16_to_utf8[u16_pos];
                    let x_px = (pos_buf[i].x as f32) * scale;
                    let y_px = -(pos_buf[i].y as f32) * scale;
                    let adv_px = (adv_buf[i].width as f32) * scale;
                    out.glyphs.push(PositionedGlyph::new(
                        font_key,
                        gid,
                        cluster,
                        [x_px, y_px],
                        adv_px,
                        is_color,
                    ));
                }
            }
        }
        Ok(Some(out))
    }
    fn rasterize_glyph(&mut self, request: &GlyphRequest) -> Result<Option<RasterizedGlyph>> {
        self.cache_tick = self.cache_tick.wrapping_add(1);
        let tick = self.cache_tick;
        let Some(entry) = self.glyph_fonts.get_mut(&request.font_key) else {
            return Ok(None);
        };
        entry.last_used = tick;
        let font = entry.font.clone();
        let scale = entry.scale;
        let is_color = entry.is_color;

        let gid: CGGlyph = request.glyph_id;
        let rect: CGRect = unsafe {
            font.bounding_rects_for_glyphs(
                CTFontOrientation::Default,
                NonNull::from(&gid),
                null_mut(),
                1,
            )
        };
        let format = if is_color {
            GlyphFormat::ColorRgba
        } else {
            GlyphFormat::AlphaMask
        };
        if rect.size.width <= 0.0 || rect.size.height <= 0.0 {
            return Ok(Some(RasterizedGlyph::new(0, 0, 0, 0, format, Vec::new())?));
        }

        let sub_x = request.subpixel_offset[0];
        let sub_y = request.subpixel_offset[1];
        let ink_left = (rect.origin.x as f32) * scale + sub_x;
        let ink_right = ((rect.origin.x + rect.size.width) as f32) * scale + sub_x;
        let ink_top = -((rect.origin.y + rect.size.height) as f32) * scale + sub_y;
        let ink_bottom = -(rect.origin.y as f32) * scale + sub_y;

        let left_px = ink_left.floor() as i32 - 1;
        let top_y_down = ink_top.floor() as i32 - 1;
        let right_px = ink_right.ceil() as i32 + 1;
        let bottom_px = ink_bottom.ceil() as i32 + 1;
        let width = (right_px - left_px).max(1) as u32;
        let height = (bottom_px - top_y_down).max(1) as u32;

        let mut pixels = vec![0u8; TextImage::byte_len(width, height)?];
        let space = match &self.color_space {
            Some(s) => s.clone(),
            None => {
                let s = CGColorSpace::new_device_rgb()
                    .ok_or_else(|| Error::Platform("RGB unavailable".into()))?;
                self.color_space = Some(s.clone());
                s
            }
        };
        let cg_format = CGImageByteOrderInfo::Order32Big.0 | CGImageAlphaInfo::PremultipliedLast.0;
        {
            let ctx = unsafe {
                CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    width as usize,
                    height as usize,
                    8,
                    width as usize * 4,
                    Some(&space),
                    cg_format,
                )
            }
            .ok_or_else(|| Error::Platform("could not create RGBA glyph bitmap".into()))?;
            let ctx_ref = Some(ctx.as_ref());
            if is_color {
                let [r, g, b, a] = request.color.map(|v| CGFloat::from(v) / 255.0);
                CGContext::set_rgb_fill_color(ctx_ref, r, g, b, 1.0);
                CGContext::set_alpha(ctx_ref, a);
            } else {
                CGContext::set_rgb_fill_color(ctx_ref, 1.0, 1.0, 1.0, 1.0);
                CGContext::set_alpha(ctx_ref, 1.0);
            }
            CGContext::set_should_smooth_fonts(ctx_ref, false);
            let scale_f = scale as CGFloat;
            CGContext::scale_ctm(ctx_ref, scale_f, scale_f);
            let pos = CGPoint::new(
                (sub_x - left_px as f32) as CGFloat / scale_f,
                ((height as f32 + top_y_down as f32) - sub_y) as CGFloat / scale_f,
            );
            unsafe {
                font.draw_glyphs(NonNull::from(&gid), NonNull::from(&pos), 1, &ctx);
            }
        }

        let top_px = -top_y_down;
        if is_color {
            super::super::apple_support::straight_rgba(&mut pixels);
            Ok(Some(RasterizedGlyph::new(
                width, height, left_px, top_px, format, pixels,
            )?))
        } else {
            let mut alpha = Vec::with_capacity((width * height) as usize);
            for px in pixels.chunks_exact(4) {
                alpha.push(px[3]);
            }
            Ok(Some(RasterizedGlyph::new(
                width, height, left_px, top_px, format, alpha,
            )?))
        }
    }
    fn refresh(&mut self) -> Result<()> {
        self.last = None;
        self.base_fonts.clear();
        self.glyph_fonts.clear();
        self.color_space = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_font_key_distinguishes_custom_variation_coordinates() {
        let base = system_font(16.0, ui_weight(400));
        let wght_axis = CFNumber::new_i64(i64::from(u32::from_be_bytes(*b"wght")));
        unsafe {
            let desc = base.font_descriptor();
            let d450 = desc.copy_with_variation(&wght_axis, 450.0);
            let d450_dup = desc.copy_with_variation(&wght_axis, 450.0);
            let d550 = desc.copy_with_variation(&wght_axis, 550.0);
            let f450 = CTFont::with_font_descriptor(&d450, 16.0, null());
            let f450_dup = CTFont::with_font_descriptor(&d450_dup, 16.0, null());
            let f550 = CTFont::with_font_descriptor(&d550, 16.0, null());

            let k450 = compute_ct_glyph_font_key(&f450, 2.0);
            let k450_dup = compute_ct_glyph_font_key(&f450_dup, 2.0);
            let k550 = compute_ct_glyph_font_key(&f550, 2.0);
            let k450_s1 = compute_ct_glyph_font_key(&f450, 1.0);

            assert_eq!(k450, k450_dup, "same variation must produce identical key");
            assert_ne!(
                k450,
                k550,
                "different variation coordinates must produce distinct keys (ps450={}, ps550={})",
                f450.post_script_name(),
                f550.post_script_name(),
            );
            assert_ne!(k450, k450_s1, "different scale must produce distinct keys");
        }
    }

    #[test]
    fn shape_and_rasterize_glyphs_cover_latin_hangul_and_color_emoji() {
        let mut r = CoreTextRasterizer::default();
        let req = TextRequest::new("AVATAR fi 한글 🎹")
            .font_size(20.0)
            .pixels_per_point(2.0);
        let shaped = r
            .shape_glyphs(&req)
            .expect("shape_glyphs")
            .expect("coretext supports glyph shaping");
        assert!(!shaped.glyphs.is_empty());
        assert_eq!(shaped.missing_glyphs, 0);
        assert!(shaped.advance_px > 0.0);

        let mut saw_alpha = false;
        let mut saw_color = false;
        for g in &shaped.glyphs {
            let greq = GlyphRequest::new(g.font_key, g.glyph_id);
            let rast = r
                .rasterize_glyph(&greq)
                .expect("rasterize_glyph")
                .expect("cached glyph font");
            if rast.width > 0 && rast.height > 0 {
                let nonzero = rast.data.iter().any(|&b| b > 0);
                assert!(nonzero, "non-empty glyph bitmap must have ink");
                match rast.format {
                    GlyphFormat::AlphaMask => saw_alpha = true,
                    GlyphFormat::ColorRgba => saw_color = true,
                }
            }
        }
        assert!(saw_alpha, "expected alpha-mask glyphs for Latin/Hangul");
        assert!(saw_color, "expected color-rgba glyph for emoji");
    }
}
