mod fallback;

use fallback::build_generic_fallback;
use std::{
    collections::HashMap,
    fs,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr::null_mut,
    sync::{Arc, Mutex},
};

use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory2, IDWriteFactory3, IDWriteFont, IDWriteFontCollection,
    IDWriteFontFace, IDWriteFontFace5, IDWriteFontFallback, IDWriteLocalFontFileLoader,
    IDWriteLocalizedStrings, IDWriteNumberSubstitution, IDWriteTextAnalysisSource,
    IDWriteTextAnalysisSource_Impl, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_AXIS_VALUE,
    DWRITE_FONT_SIMULATIONS_BOLD, DWRITE_FONT_SIMULATIONS_NONE, DWRITE_FONT_SIMULATIONS_OBLIQUE,
    DWRITE_FONT_STRETCH, DWRITE_FONT_STRETCH_CONDENSED, DWRITE_FONT_STRETCH_EXPANDED,
    DWRITE_FONT_STRETCH_EXTRA_CONDENSED, DWRITE_FONT_STRETCH_EXTRA_EXPANDED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STRETCH_SEMI_CONDENSED,
    DWRITE_FONT_STRETCH_SEMI_EXPANDED, DWRITE_FONT_STRETCH_ULTRA_CONDENSED,
    DWRITE_FONT_STRETCH_ULTRA_EXPANDED, DWRITE_FONT_STYLE, DWRITE_FONT_STYLE_ITALIC,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STYLE_OBLIQUE, DWRITE_FONT_WEIGHT,
    DWRITE_INFORMATIONAL_STRING_FULL_NAME, DWRITE_INFORMATIONAL_STRING_ID,
    DWRITE_INFORMATIONAL_STRING_POSTSCRIPT_NAME, DWRITE_READING_DIRECTION,
    DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
};
use windows_core::{implement, w, Interface, OutRef, BOOL, PCWSTR};

use crate::{
    font_data::BoundedFileCache, BackendCapabilities, Error, FontBackend, FontFace, FontOrigin,
    FontPresentation, FontQuery, FontRun, FontStretch, FontStyle, FontVariation, FontWeight,
    GenericFamily, LoadedFont, Result, SyntheticStyle, TextRange,
};

/// Windows native font fallback backend powered by DirectWrite (`IDWriteFontFallback`).
#[derive(Debug, Clone)]
pub struct DirectWriteBackend {
    factory: IDWriteFactory2,
    collection: Arc<Mutex<IDWriteFontCollection>>,
    file_cache: Arc<Mutex<BoundedFileCache>>,
    default_locale: Arc<Mutex<String>>,
    generic_fallbacks: Arc<Mutex<HashMap<GenericFamily, IDWriteFontFallback>>>,
}

impl DirectWriteBackend {
    /// Initialize a DirectWrite font fallback backend against the Windows system font collection.
    pub fn new() -> Result<Self> {
        unsafe {
            let factory: IDWriteFactory2 =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(platform_error)?;

            let mut collection = None;
            factory
                .GetSystemFontCollection(&mut collection, false)
                .map_err(platform_error)?;

            Ok(Self {
                factory,
                collection: Arc::new(Mutex::new(collection.ok_or_else(|| {
                    Error::Platform("DirectWrite returned no font collection".into())
                })?)),
                file_cache: Arc::new(Mutex::new(BoundedFileCache::default())),
                default_locale: Arc::new(Mutex::new(
                    sys_locale::get_locale()
                        .map(|s| crate::query::normalize_bcp47_locale(&s))
                        .unwrap_or_else(|| "en-US".into()),
                )),
                generic_fallbacks: Arc::new(Mutex::new(HashMap::new())),
            })
        }
    }

    fn resolve_without_system_fallback(
        &self,
        collection: &IDWriteFontCollection,
        text: &str,
        options: &FontQuery,
    ) -> Result<Vec<FontRun>> {
        if options.base_families.is_empty() {
            return Ok(Vec::new());
        }
        let mut matched_fonts: Vec<(IDWriteFont, FontFace)> = Vec::new();
        for family_name in &options.base_families {
            let mut wide: Vec<u16> = family_name.encode_utf16().collect();
            wide.push(0);
            let mut index = 0u32;
            let mut exists = BOOL(0);
            unsafe {
                collection
                    .FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists)
                    .map_err(platform_error)?;
                if !exists.as_bool() {
                    continue;
                }
                let family = collection.GetFontFamily(index).map_err(platform_error)?;
                let font = family
                    .GetFirstMatchingFont(
                        directwrite_weight(options.weight),
                        directwrite_stretch(options.stretch),
                        directwrite_style(options.style),
                    )
                    .map_err(platform_error)?;
                let face = font_match(&font)?;
                matched_fonts.push((font, face));
            }
        }

        let mut utf16 = 0u32;
        let mut runs = Vec::new();
        for (start, cluster) in
            unicode_segmentation::UnicodeSegmentation::grapheme_indices(text, true)
        {
            let end = utf16 + cluster.encode_utf16().count() as u32;
            let mut chosen = None;
            let has_non_ignorable = cluster
                .chars()
                .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch));
            if has_non_ignorable {
                for (dw_font, face) in &matched_fonts {
                    let covered = cluster
                        .chars()
                        .filter(|&ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
                        .all(|ch| unsafe {
                            dw_font.HasCharacter(ch as u32).unwrap_or(BOOL(0)).as_bool()
                        });
                    if covered {
                        chosen = Some(face.clone());
                        break;
                    }
                }
            }
            let (face, origin) = match chosen {
                Some(face) => (face, FontOrigin::Requested),
                None => (FontFace::from_family(""), FontOrigin::Missing),
            };
            runs.push(FontRun {
                range: TextRange::new(start..start + cluster.len(), utf16..end),
                face,
                scale: 1.0,
                origin,
            });
            utf16 = end;
        }
        Ok(crate::coalesce_runs(runs))
    }
}

impl FontBackend for DirectWriteBackend {
    fn name(&self) -> &'static str {
        "directwrite"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            exact_system_fallback: true,
            text_runs: true,
            cluster_queries: true,
            nominal_glyph_coverage: true,
            app_fonts: false,
            cache_invalidation: true,
        }
    }

    fn fonts_for_text(&self, text: &str, options: &FontQuery) -> Result<Vec<FontRun>> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }

        options.validate()?;
        let collection = self
            .collection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !options.app_families.is_empty() {
            return Err(Error::InvalidOptions(
                "DirectWriteBackend does not support app_families yet".into(),
            ));
        }

        if !options.allow_system_fallback {
            return self.resolve_without_system_fallback(&collection, text, options);
        }

        let utf16: Vec<u16> = text.encode_utf16().collect();
        let utf16_to_utf8 = utf16_to_utf8_offsets(text);
        let default_locale = self
            .default_locale
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let locale = options
            .locales
            .first()
            .map(|s| crate::query::normalize_bcp47_locale(s))
            .unwrap_or(default_locale);
        let source: IDWriteTextAnalysisSource =
            TextAnalysisSource::new(utf16.clone(), &locale).into();
        unsafe {
            let mut runs = Vec::new();
            let mut position = 0u32;
            let total_len = u32::try_from(utf16.len()).map_err(|_| {
                Error::InvalidOptions("text exceeds the DirectWrite UTF-16 length limit".into())
            })?;

            for (end, presentation) in presentation_spans(text, total_len, options) {
                let fallback = self.fallback_for_query(options, presentation)?;
                let base_family_hint = directwrite_presentation_family(presentation)
                    .map(|name| (name.to_owned(), FontOrigin::Preferred))
                    .or_else(|| directwrite_base_family_hint(options));
                let base_family = base_family_hint.as_ref().map(|(family, _)| {
                    let mut wide: Vec<u16> = family.encode_utf16().collect();
                    wide.push(0);
                    wide
                });
                let base_family_name = base_family
                    .as_ref()
                    .map(|wide| PCWSTR(wide.as_ptr()))
                    .unwrap_or_else(PCWSTR::null);

                while position < end {
                    let mut mapped_len = 0u32;
                    let mut mapped_font = None;
                    let mut scale = 1.0f32;

                    fallback
                        .MapCharacters(
                            &source,
                            position,
                            end - position,
                            &collection,
                            base_family_name,
                            directwrite_weight(options.weight),
                            directwrite_style(options.style),
                            directwrite_stretch(options.stretch),
                            &mut mapped_len,
                            &mut mapped_font,
                            &mut scale,
                        )
                        .map_err(platform_error)?;

                    if mapped_len == 0 || mapped_len > end - position {
                        return Err(Error::Platform(
                            "DirectWrite returned an invalid mapped length".into(),
                        ));
                    }
                    let mut end_position = position + mapped_len;
                    if end_position < total_len
                        && (0xD800..=0xDBFF).contains(&utf16[(end_position - 1) as usize])
                        && (0xDC00..=0xDFFF).contains(&utf16[end_position as usize])
                    {
                        end_position += 1;
                    }

                    let start_utf8 = utf16_to_utf8[position as usize];
                    let end_utf8 = utf16_to_utf8[end_position as usize];

                    if let Some(font) = mapped_font {
                        let font = font_match(&font)?;
                        let source = base_family_hint
                            .as_ref()
                            .filter(|(base, _)| base.eq_ignore_ascii_case(&font.family_name))
                            .map(|(_, source)| *source)
                            .unwrap_or(FontOrigin::System);

                        runs.push(FontRun {
                            range: TextRange::new(start_utf8..end_utf8, position..end_position),
                            face: font,
                            scale,
                            origin: source,
                        });
                    } else {
                        runs.push(FontRun {
                            range: TextRange::new(start_utf8..end_utf8, position..end_position),
                            face: FontFace::from_family(""),
                            scale,
                            origin: FontOrigin::Missing,
                        });
                    }

                    position = end_position;
                }
            }

            Ok(crate::coalesce_runs(runs))
        }
    }

    fn candidates_for_cluster(&self, cluster: &str, options: &FontQuery) -> Result<Vec<FontFace>> {
        crate::validate_cluster(cluster)?;
        let mut candidates = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for run in self.fonts_for_text(cluster, options)? {
            if run.origin != FontOrigin::Missing
                && seen.insert(run.face.key())
                && self.has_nominal_glyphs(&run.face, cluster, options)?
            {
                candidates.push(run.face);
            }
        }
        Ok(candidates)
    }

    fn load(&self, font: &FontFace) -> Result<LoadedFont> {
        if let Some(data) = &font.data {
            if font
                .face_index
                .is_some_and(|index| index != data.face_index)
            {
                return Err(Error::FontUnavailable(
                    "font metadata disagrees with retained face index".into(),
                ));
            }
            return Ok(data.clone());
        }
        let path = font.file_path.as_ref().ok_or_else(|| {
            Error::FontUnavailable(format!("no local font source for {:?}", font.family_name))
        })?;
        let face_index = font
            .face_index
            .ok_or_else(|| Error::FontUnavailable("font source has no face index".into()))?;
        let cached = self
            .file_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path);
        let bytes = match cached {
            Some(cached) => cached,
            None => {
                let raw = fs::read(path).map_err(|error| {
                    Error::FontUnavailable(format!("{}: {error}", path.display()))
                })?;
                let shared = crate::FontBytes::from(raw);
                self.file_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.clone(), shared.clone());
                shared
            }
        };
        Ok(LoadedFont {
            bytes,
            face_index,
            synthetic: font.synthetic,
            variations: font.variations.clone(),
        })
    }

    fn refresh(&self) -> Result<()> {
        let mut collection = None;
        // SAFETY: DirectWrite initializes the out pointer; all COM objects are owned.
        unsafe { self.factory.GetSystemFontCollection(&mut collection, true) }
            .map_err(platform_error)?;
        let collection =
            collection.ok_or_else(|| Error::Platform("no refreshed font collection".into()))?;
        *self.collection.lock().unwrap_or_else(|e| e.into_inner()) = collection;
        *self
            .default_locale
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sys_locale::get_locale()
            .map(|s| crate::query::normalize_bcp47_locale(&s))
            .unwrap_or_else(|| "en-US".into());
        self.file_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.generic_fallbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    fn has_nominal_glyphs(&self, font: &FontFace, text: &str, options: &FontQuery) -> Result<bool> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        options.validate()?;

        if let Some(data) = &font.data {
            return crate::sfnt_has_nominal_glyphs(&data.bytes, text, data.face_index);
        }

        if font.file_path.is_some() {
            return self.file_font_has_nominal_glyphs(font, text);
        }

        let Some(font) = self.find_system_font(font, options)? else {
            return Ok(false);
        };

        unsafe {
            self.font_face_has_nominal_glyphs(&font.CreateFontFace().map_err(platform_error)?, text)
        }
    }
}

impl DirectWriteBackend {
    fn fallback_for_query(
        &self,
        options: &FontQuery,
        span_presentation: FontPresentation,
    ) -> Result<IDWriteFontFallback> {
        let generic = if options.base_families.is_empty()
            && options.presentation == FontPresentation::Auto
            && span_presentation == FontPresentation::Auto
        {
            options.generic_family.filter(|g| {
                matches!(
                    g,
                    GenericFamily::Serif | GenericFamily::Cursive | GenericFamily::Monospace
                )
            })
        } else {
            None
        };

        let Some(generic) = generic else {
            return unsafe { self.factory.GetSystemFontFallback() }.map_err(platform_error);
        };

        if let Some(cached) = self
            .generic_fallbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&generic)
            .cloned()
        {
            return Ok(cached);
        }

        let built = build_generic_fallback(&self.factory, generic)?;
        self.generic_fallbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(generic, built.clone());
        Ok(built)
    }

    fn file_font_has_nominal_glyphs(&self, font: &FontFace, text: &str) -> Result<bool> {
        let Some(path) = font.file_path.as_ref() else {
            return Ok(false);
        };

        let mut wide_path: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide_path.push(0);

        unsafe {
            let factory: IDWriteFactory3 = self.factory.cast().map_err(platform_error)?;
            let reference = factory
                .CreateFontFaceReference2(
                    PCWSTR(wide_path.as_ptr()),
                    None,
                    font.face_index.unwrap_or(0),
                    DWRITE_FONT_SIMULATIONS_NONE,
                )
                .map_err(platform_error)?;
            let face = reference.CreateFontFace().map_err(platform_error)?;

            self.font_face_has_nominal_glyphs(&face, text)
        }
    }

    unsafe fn font_face_has_nominal_glyphs(
        &self,
        face: &IDWriteFontFace,
        text: &str,
    ) -> Result<bool> {
        let codepoints: Vec<u32> = text
            .chars()
            .filter(|ch| !crate::is_default_ignorable_for_nominal_coverage(*ch))
            .map(u32::from)
            .collect();

        if codepoints.is_empty() {
            return Ok(false);
        }

        let mut glyph_indices = vec![0u16; codepoints.len()];
        face.GetGlyphIndices(
            codepoints.as_ptr(),
            codepoints.len() as u32,
            glyph_indices.as_mut_ptr(),
        )
        .map_err(platform_error)?;

        Ok(glyph_indices.into_iter().all(|glyph| glyph != 0))
    }

    fn find_system_font(
        &self,
        font: &FontFace,
        options: &FontQuery,
    ) -> Result<Option<IDWriteFont>> {
        let mut family_name: Vec<u16> = font.family_name.encode_utf16().collect();
        family_name.push(0);

        unsafe {
            let mut index = 0u32;
            let mut exists = BOOL(0);
            let collection = self
                .collection
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            collection
                .FindFamilyName(PCWSTR(family_name.as_ptr()), &mut index, &mut exists)
                .map_err(platform_error)?;

            if !exists.as_bool() {
                return Ok(None);
            }

            let family = collection.GetFontFamily(index).map_err(platform_error)?;
            let font = family
                .GetFirstMatchingFont(
                    directwrite_weight(font.weight.unwrap_or(options.weight)),
                    directwrite_stretch(font.stretch.unwrap_or(options.stretch)),
                    directwrite_style(font.style.unwrap_or(options.style)),
                )
                .map_err(platform_error)?;

            Ok(Some(font))
        }
    }
}

fn font_match(font: &IDWriteFont) -> Result<FontFace> {
    unsafe {
        let family = font.GetFontFamily().map_err(platform_error)?;
        let names = family.GetFamilyNames().map_err(platform_error)?;
        let family_name = localized_string(&names)?;
        let face_name = localized_string(&font.GetFaceNames().map_err(platform_error)?).ok();
        let postscript_name =
            informational_string(font, DWRITE_INFORMATIONAL_STRING_POSTSCRIPT_NAME)?;
        let full_name = informational_string(font, DWRITE_INFORMATIONAL_STRING_FULL_NAME)?;
        let simulations = font.GetSimulations();
        let face = font.CreateFontFace().map_err(platform_error)?;
        let file_path = local_font_path(&face)?;
        let face_index = Some(face.GetIndex());
        let variations = face_variations(&face);

        Ok(FontFace {
            app_font_id: None,
            family_name,
            face_name,
            postscript_name,
            full_name,
            weight: Some(font_weight(font.GetWeight())),
            stretch: Some(font_stretch(font.GetStretch())),
            style: Some(font_style(font.GetStyle())),
            file_path,
            face_index,
            variations,
            data: None,
            synthetic: SyntheticStyle {
                bold: (simulations.0 & DWRITE_FONT_SIMULATIONS_BOLD.0) != 0,
                italic: (simulations.0 & DWRITE_FONT_SIMULATIONS_OBLIQUE.0) != 0,
            },
        })
    }
}

fn face_variations(face: &IDWriteFontFace) -> Vec<FontVariation> {
    let Ok(face5) = face.cast::<IDWriteFontFace5>() else {
        return Vec::new();
    };
    unsafe {
        if !face5.HasVariations().as_bool() {
            return Vec::new();
        }
        let count = face5.GetFontAxisValueCount() as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut axes = vec![DWRITE_FONT_AXIS_VALUE::default(); count];
        if face5.GetFontAxisValues(&mut axes).is_err() {
            return Vec::new();
        }
        axes.into_iter()
            .filter_map(|axis| FontVariation::new(axis.axisTag.0.to_le_bytes(), axis.value).ok())
            .collect()
    }
}

fn local_font_path(face: &IDWriteFontFace) -> Result<Option<PathBuf>> {
    // SAFETY: the file/key objects outlive every call using their borrowed data.
    unsafe {
        let mut count = 0;
        face.GetFiles(&mut count, None).map_err(platform_error)?;
        if count != 1 {
            return Ok(None);
        }
        let mut file = None;
        face.GetFiles(&mut count, Some(&mut file))
            .map_err(platform_error)?;
        let file = file.ok_or_else(|| Error::Platform("font face has no file".into()))?;
        let loader = file.GetLoader().map_err(platform_error)?;
        let Ok(loader) = loader.cast::<IDWriteLocalFontFileLoader>() else {
            return Ok(None);
        };
        let mut key = null_mut();
        let mut key_size = 0;
        file.GetReferenceKey(&mut key, &mut key_size)
            .map_err(platform_error)?;
        let length = loader
            .GetFilePathLengthFromKey(key, key_size)
            .map_err(platform_error)?;
        let mut path = vec![0; length as usize + 1];
        loader
            .GetFilePathFromKey(key, key_size, &mut path)
            .map_err(platform_error)?;
        path.truncate(length as usize);
        Ok(Some(std::ffi::OsString::from_wide(&path).into()))
    }
}

unsafe fn informational_string(
    font: &IDWriteFont,
    id: DWRITE_INFORMATIONAL_STRING_ID,
) -> Result<Option<String>> {
    let mut strings = None;
    let mut exists = BOOL(0);
    font.GetInformationalStrings(id, &mut strings, &mut exists)
        .map_err(platform_error)?;

    if exists.as_bool() {
        strings.as_ref().map(localized_string).transpose()
    } else {
        Ok(None)
    }
}

fn localized_string(strings: &IDWriteLocalizedStrings) -> Result<String> {
    unsafe {
        let mut index = 0u32;
        let mut exists = BOOL(0);
        strings
            .FindLocaleName(w!("en-us"), &mut index, &mut exists)
            .map_err(platform_error)?;

        if !exists.as_bool() {
            index = 0;
        }

        let len = strings.GetStringLength(index).map_err(platform_error)?;
        let mut buffer = vec![0u16; len as usize + 1];
        strings
            .GetString(index, &mut buffer)
            .map_err(platform_error)?;

        Ok(String::from_utf16_lossy(&buffer[..len as usize]))
    }
}

fn utf16_to_utf8_offsets(text: &str) -> Vec<usize> {
    let utf16_len = text.encode_utf16().count();
    let mut offsets = vec![text.len(); utf16_len + 1];
    let mut utf16_position = 0usize;

    offsets[0] = 0;

    for (byte_index, ch) in text.char_indices() {
        let char_utf16_len = ch.len_utf16();
        for unit in 0..char_utf16_len {
            offsets[utf16_position + unit] = byte_index;
        }
        utf16_position += char_utf16_len;
        offsets[utf16_position] = byte_index + ch.len_utf8();
    }

    offsets
}

fn directwrite_weight(weight: FontWeight) -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT(weight.value() as i32)
}

fn font_weight(weight: DWRITE_FONT_WEIGHT) -> FontWeight {
    FontWeight::clamped(weight.0.clamp(1, 1000) as u16)
}

fn directwrite_style(style: FontStyle) -> DWRITE_FONT_STYLE {
    match style {
        FontStyle::Normal => DWRITE_FONT_STYLE_NORMAL,
        FontStyle::Italic => DWRITE_FONT_STYLE_ITALIC,
        FontStyle::Oblique => DWRITE_FONT_STYLE_OBLIQUE,
    }
}

fn font_style(style: DWRITE_FONT_STYLE) -> FontStyle {
    match style {
        DWRITE_FONT_STYLE_ITALIC => FontStyle::Italic,
        DWRITE_FONT_STYLE_OBLIQUE => FontStyle::Oblique,
        _ => FontStyle::Normal,
    }
}

fn directwrite_stretch(stretch: FontStretch) -> DWRITE_FONT_STRETCH {
    match stretch.percentage() {
        0..=61 => DWRITE_FONT_STRETCH_ULTRA_CONDENSED,
        62..=74 => DWRITE_FONT_STRETCH_EXTRA_CONDENSED,
        75..=86 => DWRITE_FONT_STRETCH_CONDENSED,
        87..=99 => DWRITE_FONT_STRETCH_SEMI_CONDENSED,
        100 => DWRITE_FONT_STRETCH_NORMAL,
        101..=112 => DWRITE_FONT_STRETCH_SEMI_EXPANDED,
        113..=125 => DWRITE_FONT_STRETCH_EXPANDED,
        126..=150 => DWRITE_FONT_STRETCH_EXTRA_EXPANDED,
        _ => DWRITE_FONT_STRETCH_ULTRA_EXPANDED,
    }
}

fn font_stretch(stretch: DWRITE_FONT_STRETCH) -> FontStretch {
    let percentage = match stretch {
        DWRITE_FONT_STRETCH_ULTRA_CONDENSED => 50,
        DWRITE_FONT_STRETCH_EXTRA_CONDENSED => 62,
        DWRITE_FONT_STRETCH_CONDENSED => 75,
        DWRITE_FONT_STRETCH_SEMI_CONDENSED => 87,
        DWRITE_FONT_STRETCH_NORMAL => 100,
        DWRITE_FONT_STRETCH_SEMI_EXPANDED => 112,
        DWRITE_FONT_STRETCH_EXPANDED => 125,
        DWRITE_FONT_STRETCH_EXTRA_EXPANDED => 150,
        DWRITE_FONT_STRETCH_ULTRA_EXPANDED => 200,
        _ => 100,
    };

    FontStretch::clamped(percentage)
}

// Split MapCharacters at presentation changes so neighbors cannot inherit a VS.
fn presentation_spans<'a>(
    text: &'a str,
    len: u32,
    query: &FontQuery,
) -> impl Iterator<Item = (u32, FontPresentation)> + 'a {
    use unicode_segmentation::UnicodeSegmentation;
    use FontPresentation::{Auto, Emoji, Text};
    let infer = query.presentation == Auto
        && query.base_families.is_empty()
        && text.contains(['\u{fe0e}', '\u{fe0f}', '\u{20e3}']);
    let mut clusters = text.graphemes(true).peekable();
    let mut end = 0;
    std::iter::from_fn(move || {
        if end == len {
            return None;
        }
        if !infer {
            end = len;
            return Some((end, Auto));
        }
        let hint = |cluster: &str| {
            if cluster.starts_with(['\u{fe0e}', '\u{fe0f}']) {
                return Auto;
            }
            match cluster
                .chars()
                .find(|c| matches!(c, '\u{fe0e}' | '\u{fe0f}'))
            {
                Some('\u{fe0e}') => Text,
                Some(_) => Emoji,
                None if cluster
                    .strip_suffix('\u{20e3}')
                    .is_some_and(|base| matches!(base.as_bytes(), [b'0'..=b'9' | b'#' | b'*'])) =>
                {
                    Emoji
                }
                None => Auto,
            }
        };
        let cluster = clusters.next()?;
        let presentation = hint(cluster);
        end += cluster.encode_utf16().count() as u32;
        while let Some(next) = clusters.next_if(|next| hint(next) == presentation) {
            end += next.encode_utf16().count() as u32;
        }
        Some((end, presentation))
    })
}

fn directwrite_base_family_hint(options: &FontQuery) -> Option<(String, FontOrigin)> {
    options
        .base_families
        .first()
        .map(|family| (family.clone(), FontOrigin::Requested))
        .or_else(|| {
            directwrite_presentation_family(options.presentation)
                .map(|family| (family.to_owned(), FontOrigin::Preferred))
        })
        .or_else(|| {
            options
                .generic_family
                .and_then(directwrite_generic_family)
                .map(|family| (family.to_owned(), FontOrigin::Preferred))
        })
}

fn directwrite_presentation_family(presentation: FontPresentation) -> Option<&'static str> {
    match presentation {
        FontPresentation::Auto => None,
        FontPresentation::Emoji => Some("Segoe UI Emoji"),
        FontPresentation::Text | FontPresentation::Symbol => Some("Segoe UI Symbol"),
        FontPresentation::Math => Some("Cambria Math"),
    }
}

fn directwrite_generic_family(family: GenericFamily) -> Option<&'static str> {
    match family {
        GenericFamily::SansSerif | GenericFamily::SystemUi => Some("Segoe UI"),
        GenericFamily::Serif => Some("Times New Roman"),
        GenericFamily::Monospace => Some("Consolas"),
        GenericFamily::Cursive => Some("Segoe Script"),
        GenericFamily::Fantasy => Some("Impact"),
        GenericFamily::Emoji => Some("Segoe UI Emoji"),
        GenericFamily::Math => Some("Cambria Math"),
    }
}

fn platform_error(error: windows_core::Error) -> Error {
    Error::Platform(error.to_string())
}

#[implement(IDWriteTextAnalysisSource)]
struct TextAnalysisSource {
    text: Vec<u16>,
    locale: Vec<u16>,
}

impl TextAnalysisSource {
    fn new(text: Vec<u16>, locale: &str) -> Self {
        let mut locale: Vec<u16> = locale.encode_utf16().collect();
        locale.push(0);

        Self { text, locale }
    }
}

#[allow(non_snake_case)]
impl IDWriteTextAnalysisSource_Impl for TextAnalysisSource_Impl {
    fn GetTextAtPosition(
        &self,
        textposition: u32,
        textstring: *mut *mut u16,
        textlength: *mut u32,
    ) -> windows_core::Result<()> {
        let position = textposition as usize;

        unsafe {
            if position >= self.text.len() {
                *textstring = null_mut();
                *textlength = 0;
            } else {
                *textstring = self.text.as_ptr().add(position).cast_mut();
                *textlength = (self.text.len() - position) as u32;
            }
        }

        Ok(())
    }

    fn GetTextBeforePosition(
        &self,
        textposition: u32,
        textstring: *mut *mut u16,
        textlength: *mut u32,
    ) -> windows_core::Result<()> {
        let position = (textposition as usize).min(self.text.len());

        unsafe {
            if position == 0 {
                *textstring = null_mut();
                *textlength = 0;
            } else {
                *textstring = self.text.as_ptr().cast_mut();
                *textlength = position as u32;
            }
        }

        Ok(())
    }

    fn GetParagraphReadingDirection(&self) -> DWRITE_READING_DIRECTION {
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }

    fn GetLocaleName(
        &self,
        textposition: u32,
        textlength: *mut u32,
        localename: *mut *mut u16,
    ) -> windows_core::Result<()> {
        let position = (textposition as usize).min(self.text.len());

        unsafe {
            *localename = self.locale.as_ptr().cast_mut();
            *textlength = (self.text.len() - position) as u32;
        }

        Ok(())
    }

    fn GetNumberSubstitution(
        &self,
        textposition: u32,
        textlength: *mut u32,
        numbersubstitution: OutRef<IDWriteNumberSubstitution>,
    ) -> windows_core::Result<()> {
        let position = (textposition as usize).min(self.text.len());

        unsafe {
            *textlength = (self.text.len() - position) as u32;
        }

        numbersubstitution.write(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_spans_keep_graphemes_and_explicit_choices() {
        use FontPresentation::*;
        let text = "😀A▶︎▶️1️⃣#\u{20e3}👩‍⚕️한";
        let len = text.encode_utf16().count() as u32;
        let spans = |q: FontQuery| presentation_spans(text, len, &q).collect::<Vec<_>>();
        assert_eq!(
            spans(FontQuery::new()),
            [(3, Auto), (5, Text), (17, Emoji), (18, Auto)]
        );
        assert_eq!(spans(FontQuery::new().family("Arial")), [(len, Auto)]);
        assert_eq!(spans(FontQuery::new().presentation(Text)), [(len, Auto)]);
    }

    #[test]
    fn automatic_selectors_match_explicit_directwrite_hints() -> Result<()> {
        use FontPresentation::*;
        let backend = DirectWriteBackend::new()?;
        let q = FontQuery::new().locale("ko-KR");
        for (cluster, presentation) in [
            ("▶︎", Text),
            ("▶️", Emoji),
            ("☑︎", Text),
            ("1️⃣", Emoji),
            ("#\u{20e3}", Emoji),
        ] {
            let expected =
                backend.fonts_for_text(cluster, &q.clone().presentation(presentation))?;
            assert!(expected.iter().any(|r| r.origin != FontOrigin::Missing));
            let mixed = format!("😀한{cluster}A");
            let runs = backend.fonts_for_text(&mixed, &q)?;
            let run = runs
                .iter()
                .find(|r| r.range.utf8.contains(&"😀한".len()))
                .unwrap();
            assert_eq!(run.face.key(), expected[0].face.key(), "{cluster}");
            assert!(run.range.utf16.contains(&3));
            assert_eq!(runs.last().unwrap().range.utf8.end, mixed.len());
            assert_eq!(
                runs.last().unwrap().range.utf16.end as usize,
                mixed.encode_utf16().count()
            );
        }
        Ok(())
    }

    #[test]
    fn family_hint_priority() {
        let serif = FontQuery::new().generic(GenericFamily::Serif);
        let emoji = serif.clone().presentation(FontPresentation::Emoji);
        for (query, family, origin) in [
            (serif, "Times New Roman", FontOrigin::Preferred),
            (emoji.clone(), "Segoe UI Emoji", FontOrigin::Preferred),
            (emoji.family("Arial"), "Arial", FontOrigin::Requested),
        ] {
            assert_eq!(
                directwrite_base_family_hint(&query),
                Some((family.into(), origin))
            );
        }
    }

    #[test]
    fn generic_serif_resolves_cjk_serif_fonts_when_installed() -> Result<()> {
        let backend = DirectWriteBackend::new()?;
        let korean = ["Noto Serif KR", "Noto Serif CJK KR", "Batang"];
        for (locale, text, families) in [
            ("ko-KR", "A가", korean.as_slice()),
            (
                "ja-JP",
                "Aあ",
                &[
                    "Noto Serif JP",
                    "Noto Serif CJK JP",
                    "Yu Mincho",
                    "MS PMincho",
                ],
            ),
            (
                "zh-Hans",
                "A简",
                &["Noto Serif SC", "Noto Serif CJK SC", "SimSun", "NSimSun"],
            ),
        ] {
            let query = FontQuery::new()
                .locale(locale)
                .generic(GenericFamily::Serif);
            let runs = backend.fonts_for_text(text, &query)?;
            assert_eq!(runs[0].face.family_name, "Times New Roman");
            for &family in families {
                if backend
                    .find_system_font(&FontFace::from_family(family), &query)?
                    .is_some()
                {
                    let run = runs.iter().find(|r| r.range.utf8.contains(&1)).unwrap();
                    assert!(
                        families.contains(&run.face.family_name.as_str()),
                        "{locale}: {:?}",
                        run.face
                    );
                    break;
                }
            }
        }
        let sans = FontQuery::new()
            .locale("ko-KR")
            .generic(GenericFamily::SansSerif);
        let runs = backend.fonts_for_text("가", &sans)?;
        assert!(!korean.contains(&runs[0].face.family_name.as_str()));
        Ok(())
    }
}
