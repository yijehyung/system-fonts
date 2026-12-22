#[cfg(feature = "raster")]
mod line;
#[cfg(feature = "raster")]
pub use line::{CoreTextRasterizer, CoreTextRun};

use crate::{
    font_data::BoundedFileCache, BackendCapabilities, Error, FontBackend, FontBytes, FontFace,
    FontOrigin, FontPresentation, FontQuery, FontRun, FontStretch, FontStyle, FontWeight,
    GenericFamily, LoadedFont, Result, SfntMetadata, SyntheticStyle, TextRange,
};
use core::ptr::null;
use objc2_core_foundation::{
    CFArray, CFRange, CFRetained, CFString, CFType, CFURLPathStyle, CFURL,
};
use objc2_core_text::{
    kCTFontURLAttribute, CTFont, CTFontDescriptor, CTFontSymbolicTraits, CTFontUIFontType,
};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};
use unicode_segmentation::UnicodeSegmentation;

const MAX_CLUSTER_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Hash, PartialEq, Eq)]
struct ClusterCacheKey {
    base_families: Vec<String>,
    generic_family: Option<GenericFamily>,
    weight: FontWeight,
    stretch: FontStretch,
    style: FontStyle,
    presentation: FontPresentation,
    allow_system_fallback: bool,
    locale: Option<String>,
}

#[derive(Default)]
struct ClusterCache {
    entries: HashMap<ClusterCacheKey, HashMap<String, Option<(FontFace, FontOrigin)>>>,
    len: usize,
}

#[derive(Clone)]
struct CachedFace {
    face_index: u32,
    metadata: SfntMetadata,
}

/// macOS and iOS native font fallback backend powered by Core Text.
pub struct CoreTextBackend {
    default_locale: Mutex<Option<String>>,
    file_cache: Mutex<BoundedFileCache>,
    face_cache: Mutex<HashMap<(PathBuf, String), CachedFace>>,
    cluster_cache: Mutex<ClusterCache>,
}

impl std::fmt::Debug for CoreTextBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreTextBackend").finish_non_exhaustive()
    }
}

fn preferred_family(options: &FontQuery) -> Option<&'static str> {
    match options.presentation {
        FontPresentation::Emoji => Some("Apple Color Emoji"),
        FontPresentation::Text | FontPresentation::Symbol => Some("Apple Symbols"),
        FontPresentation::Math => Some("STIX Two Math"),
        FontPresentation::Auto => match options.generic_family {
            Some(GenericFamily::Emoji) => Some("Apple Color Emoji"),
            Some(GenericFamily::Math) => Some("STIX Two Math"),
            Some(GenericFamily::Monospace) => Some("Menlo"),
            Some(GenericFamily::Serif) => Some("Times"),
            Some(GenericFamily::Cursive) => Some("Apple Chancery"),
            Some(GenericFamily::Fantasy) => Some("Papyrus"),
            Some(GenericFamily::SansSerif) => Some("Helvetica"),
            Some(GenericFamily::SystemUi) | None => None,
        },
    }
}

impl CoreTextBackend {
    /// Initialize a Core Text font fallback backend.
    pub fn new() -> Result<Self> {
        Ok(Self {
            default_locale: Mutex::new(
                sys_locale::get_locale().map(|s| crate::query::normalize_bcp47_locale(&s)),
            ),
            file_cache: Mutex::new(BoundedFileCache::default()),
            face_cache: Mutex::new(HashMap::new()),
            cluster_cache: Mutex::new(ClusterCache::default()),
        })
    }

    fn effective_locale(&self, options: &FontQuery) -> Result<Option<String>> {
        if let Some(first) = options.locales.first() {
            return Ok(Some(crate::query::normalize_bcp47_locale(first)));
        }
        Ok(self
            .default_locale
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    fn load_cached_bytes(&self, path: &Path) -> Result<FontBytes> {
        if let Some(bytes) = self
            .file_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
        {
            return Ok(bytes);
        }
        let raw = fs::read(path)
            .map_err(|err| Error::FontUnavailable(format!("{}: {err}", path.display())))?;
        let bytes = FontBytes::from(raw);
        self.file_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), bytes.clone());
        Ok(bytes)
    }

    fn base_font(&self, options: &FontQuery, locale: Option<&CFString>) -> CFRetained<CTFont> {
        let font_by_name = |name: &str| {
            let cf_name = CFString::from_str(name);
            let desc = unsafe { CTFontDescriptor::with_name_and_size(&cf_name, 0.0) };
            unsafe { CTFont::with_font_descriptor(&desc, 0.0, null()) }
        };
        let preferred_name = preferred_family(options);
        let base = if let Some(name) = options.base_families.first() {
            font_by_name(name)
        } else if let Some(name) = preferred_name {
            font_by_name(name)
        } else {
            unsafe { CTFont::new_ui_font_for_language(CTFontUIFontType::System, 0.0, locale) }
                .unwrap_or_else(|| font_by_name("Helvetica"))
        };

        let mut trait_bits = 0u32;
        if matches!(options.style, FontStyle::Italic | FontStyle::Oblique) {
            trait_bits |= 1 << 0;
        }
        if options.weight >= FontWeight::BOLD {
            trait_bits |= 1 << 1;
        }
        if trait_bits != 0 {
            let mask = CTFontSymbolicTraits(trait_bits);
            let desc = unsafe { base.font_descriptor() };
            if let Some(styled_desc) = unsafe { desc.copy_with_symbolic_traits(mask, mask) } {
                return unsafe { CTFont::with_font_descriptor(&styled_desc, 0.0, null()) };
            }
        }
        base
    }

    fn font_match_from_ct(
        &self,
        font: &CTFont,
        options: &FontQuery,
    ) -> Result<(FontFace, FontOrigin)> {
        let family_name = unsafe { font.family_name() }.to_string();
        let ps_name = unsafe { font.post_script_name() }.to_string();
        let full_name = unsafe { font.full_name() }.to_string();

        let descriptor = unsafe { font.font_descriptor() };
        let file_path = unsafe { descriptor.attribute(kCTFontURLAttribute) }
            .and_then(|attr: CFRetained<CFType>| attr.downcast::<CFURL>().ok())
            .and_then(|url: CFRetained<CFURL>| {
                url.file_system_path(CFURLPathStyle::CFURLPOSIXPathStyle)
            })
            .map(|s: CFRetained<CFString>| PathBuf::from(s.to_string()));

        let mut face_index = None;
        let mut data = None;
        let mut metadata = None;
        let mut variations = Vec::new();

        if let Some(path) = file_path.as_ref() {
            if let Ok(bytes) = self.load_cached_bytes(path) {
                let face_key = (path.clone(), ps_name.clone());
                let cached_face = self
                    .face_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&face_key)
                    .cloned();
                let cached = cached_face.or_else(|| {
                    let (face_index, metadata) =
                        super::apple_support::collection_face(&bytes, &ps_name, &full_name).ok()?;
                    let entry = CachedFace {
                        face_index,
                        metadata,
                    };
                    crate::lock_or_recover(&self.face_cache).insert(face_key, entry.clone());
                    Some(entry)
                });
                if let Some(cached) = cached {
                    face_index = Some(cached.face_index);
                    let parsed = cached.metadata;
                    let (fvar_vars, has_wght_axis) =
                        crate::sfnt_fvar_variations(&bytes, cached.face_index, options);
                    let want_bold = options.weight >= FontWeight::BOLD;
                    let want_italic =
                        matches!(options.style, FontStyle::Italic | FontStyle::Oblique);
                    let synthetic = SyntheticStyle {
                        bold: want_bold
                            && !has_wght_axis
                            && parsed.weight.is_none_or(|w| w.value() < 600),
                        italic: want_italic && parsed.style == Some(FontStyle::Normal),
                    };
                    variations = fvar_vars.clone();
                    data = Some(LoadedFont {
                        bytes,
                        face_index: cached.face_index,
                        synthetic,
                        variations: fvar_vars,
                    });
                    metadata = Some((parsed, synthetic));
                }
            }
        }

        let (parsed, synthetic) = match metadata {
            Some((p, s)) => (Some(p), s),
            None => (None, SyntheticStyle::default()),
        };

        let source = if options
            .base_families
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&family_name))
        {
            FontOrigin::Requested
        } else if options.generic_family.is_some() || options.presentation != FontPresentation::Auto
        {
            FontOrigin::Preferred
        } else {
            FontOrigin::System
        };

        Ok((
            FontFace {
                app_font_id: None,
                family_name,
                face_name: parsed.as_ref().and_then(|m| m.face_name.clone()),
                postscript_name: Some(ps_name),
                full_name: Some(full_name),
                weight: parsed.as_ref().and_then(|m| m.weight),
                stretch: parsed.as_ref().and_then(|m| m.stretch),
                style: parsed.as_ref().and_then(|m| m.style),
                file_path,
                face_index,
                synthetic,
                variations,
                data,
            },
            source,
        ))
    }

    fn lookup_cluster(
        &self,
        cluster: &str,
        options: &FontQuery,
    ) -> Result<Option<(FontFace, FontOrigin)>> {
        options.validate()?;
        if !cluster
            .chars()
            .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
        {
            return Ok(None);
        }
        if !options.app_families.is_empty() {
            return Err(Error::InvalidOptions(
                "app_families are handled by SystemFonts".into(),
            ));
        }
        if options.base_families.is_empty() && !options.allow_system_fallback {
            return Ok(None);
        }

        let locale_str = self.effective_locale(options)?;
        let locale_cf = locale_str.as_deref().map(CFString::from_str);
        let base = self.base_font(options, locale_cf.as_deref());
        self.lookup_cluster_with_base(cluster, options, &base, locale_cf.as_deref())
    }

    fn lookup_cluster_with_base(
        &self,
        cluster: &str,
        options: &FontQuery,
        base: &CTFont,
        locale_cf: Option<&CFString>,
    ) -> Result<Option<(FontFace, FontOrigin)>> {
        let cf_text = CFString::from_str(cluster);
        let range = CFRange {
            location: 0,
            length: cf_text.length(),
        };
        let matched = unsafe {
            if let Some(lang) = locale_cf {
                CTFont::for_string_with_language(base, &cf_text, range, Some(lang))
            } else {
                CTFont::for_string(base, &cf_text, range)
            }
        };

        let (font_match, source) = self.font_match_from_ct(&matched, options)?;
        if !options.allow_system_fallback && source != FontOrigin::Requested {
            return Ok(None);
        }

        if !super::apple_support::covers(&font_match, cluster, || {
            native_coverage(&matched, cluster)
        }) {
            return Ok(None);
        }

        Ok(Some((font_match, source)))
    }
}

fn native_coverage(font: &CTFont, cluster: &str) -> bool {
    let mut chars = [0u16; 2];
    let mut glyphs = [0u16; 2];
    cluster.chars().all(|ch| {
        if crate::is_default_ignorable_for_nominal_coverage(ch) {
            return true;
        }
        let units = ch.encode_utf16(&mut chars);
        // SAFETY: both buffers hold the complete UTF-16 scalar (one or two units).
        unsafe {
            font.glyphs_for_characters(
                std::ptr::NonNull::from(&mut *units).cast(),
                std::ptr::NonNull::from(&mut glyphs).cast(),
                units.len() as _,
            )
        }
    })
}

impl FontBackend for CoreTextBackend {
    fn name(&self) -> &'static str {
        "coretext"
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
        if options.base_families.is_empty() && !options.allow_system_fallback {
            return Ok(Vec::new());
        }
        let locale_str = self.effective_locale(options)?;
        let locale_cf = locale_str.as_deref().map(CFString::from_str);
        let base = self.base_font(options, locale_cf.as_deref());
        let base_match = self.font_match_from_ct(&base, options).ok();
        let cache_key = ClusterCacheKey {
            base_families: options.base_families.clone(),
            generic_family: options.generic_family,
            weight: options.weight,
            stretch: options.stretch,
            style: options.style,
            presentation: options.presentation,
            allow_system_fallback: options.allow_system_fallback,
            locale: locale_str,
        };

        let mut utf16 = 0u32;
        let mut runs = Vec::new();
        for (start, cluster) in text.grapheme_indices(true) {
            let end = utf16 + cluster.encode_utf16().count() as u32;
            let covered_by_base = base_match
                .as_ref()
                .filter(|(face, origin)| {
                    cluster.is_ascii()
                        && (options.allow_system_fallback || *origin == FontOrigin::Requested)
                        && super::apple_support::covers(face, cluster, || {
                            native_coverage(&base, cluster)
                        })
                })
                .cloned();
            let (font, source) = if let Some(pair) = covered_by_base {
                pair
            } else {
                let cached = self
                    .cluster_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entries
                    .get(&cache_key)
                    .and_then(|m| m.get(cluster))
                    .cloned();
                let resolved = match cached {
                    Some(hit) => hit,
                    None => {
                        let miss = if !cluster
                            .chars()
                            .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
                        {
                            None
                        } else {
                            self.lookup_cluster_with_base(
                                cluster,
                                options,
                                &base,
                                locale_cf.as_deref(),
                            )?
                        };
                        let mut cache =
                            self.cluster_cache.lock().unwrap_or_else(|e| e.into_inner());
                        if cache.len >= MAX_CLUSTER_CACHE_ENTRIES {
                            cache.entries.clear();
                            cache.len = 0;
                        }
                        cache
                            .entries
                            .entry(cache_key.clone())
                            .or_default()
                            .insert(cluster.to_owned(), miss.clone());
                        cache.len += 1;
                        miss
                    }
                };
                resolved.unwrap_or_else(|| (FontFace::from_family(""), FontOrigin::Missing))
            };
            runs.push(FontRun {
                range: TextRange::new(start..start + cluster.len(), utf16..end),
                face: font,
                scale: 1.0,
                origin: source,
            });
            utf16 = end;
        }
        Ok(crate::coalesce_runs(runs))
    }

    fn candidates_for_cluster(&self, cluster: &str, options: &FontQuery) -> Result<Vec<FontFace>> {
        crate::validate_cluster(cluster)?;
        options.validate()?;
        if !cluster
            .chars()
            .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
        {
            return Ok(Vec::new());
        }
        if options.base_families.is_empty() && !options.allow_system_fallback {
            return Ok(Vec::new());
        }

        let mut candidates = Vec::new();
        if let Some((primary, _)) = self.lookup_cluster(cluster, options)? {
            candidates.push(primary);
        }
        if !options.allow_system_fallback {
            return Ok(candidates);
        }

        let cf_langs: Vec<CFRetained<CFString>> = if !options.locales.is_empty() {
            options
                .locales
                .iter()
                .map(|lang| CFString::from_str(&crate::query::normalize_bcp47_locale(lang)))
                .collect()
        } else {
            self.effective_locale(options)?
                .map(|lang| vec![CFString::from_str(&lang)])
                .unwrap_or_default()
        };
        let locale_cf = cf_langs.first().map(|s| s.as_ref());
        let base = self.base_font(options, locale_cf);
        let lang_array =
            (!cf_langs.is_empty()).then(|| CFArray::<CFString>::from_retained_objects(&cf_langs));
        let cascade = unsafe {
            base.default_cascade_list_for_languages(lang_array.as_deref().map(|a| a.as_opaque()))
        };

        if let Some(cascade) = cascade {
            let descriptors: &CFArray<CTFontDescriptor> = unsafe { cascade.cast_unchecked() };
            for desc in descriptors.iter() {
                let ct_font = unsafe { CTFont::with_font_descriptor(&desc, 0.0, null()) };
                let Ok((fm, _)) = self.font_match_from_ct(&ct_font, options) else {
                    continue;
                };
                if !super::apple_support::covers(&fm, cluster, || {
                    native_coverage(&ct_font, cluster)
                }) {
                    continue;
                }
                let duplicate = candidates.iter().any(|existing: &FontFace| {
                    existing.file_path == fm.file_path
                        && existing.face_index == fm.face_index
                        && existing.postscript_name == fm.postscript_name
                });
                if !duplicate {
                    candidates.push(fm);
                    if candidates.len() >= 8 {
                        break;
                    }
                }
            }
        }

        Ok(candidates)
    }

    fn has_nominal_glyphs(&self, font: &FontFace, text: &str, query: &FontQuery) -> Result<bool> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        query.validate()?;
        let data = self.load(font)?;
        crate::sfnt_has_nominal_glyphs(&data.bytes, text, data.face_index)
    }

    fn refresh(&self) -> Result<()> {
        *self
            .default_locale
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            sys_locale::get_locale().map(|s| crate::query::normalize_bcp47_locale(&s));
        self.file_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.face_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut cluster_cache = self.cluster_cache.lock().unwrap_or_else(|e| e.into_inner());
        cluster_cache.entries.clear();
        cluster_cache.len = 0;
        Ok(())
    }
}
