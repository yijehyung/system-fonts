use crate::{
    font_data::BoundedFileCache, BackendCapabilities, Error, FontBackend, FontBytes, FontFace,
    FontOrigin, FontPresentation, FontQuery, FontRun, FontStretch, FontStyle, FontWeight,
    GenericFamily, LoadedFont, Result, SfntMetadata, SyntheticStyle, TextRange,
};
use fontconfig_sys::{
    constants::{FC_CHARSET, FC_FAMILY, FC_FILE, FC_INDEX, FC_LANG, FC_SLANT, FC_WEIGHT, FC_WIDTH},
    statics::{LIB, LIB_RESULT},
    FcBool, FcChar8, FcCharSet, FcConfig, FcFontSet, FcMatchPattern, FcPattern, FcResultMatch,
};
use std::{
    collections::HashMap,
    ffi::{c_int, CStr, CString, OsStr},
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::{null_mut, NonNull},
    sync::{Arc, Mutex},
};
use unicode_segmentation::UnicodeSegmentation;

struct FcConfigGuard(NonNull<FcConfig>);
// SAFETY: access to `FcConfigGuard` is serialized by `Mutex<State>`.
unsafe impl Send for FcConfigGuard {}

impl Drop for FcConfigGuard {
    fn drop(&mut self) {
        unsafe { (LIB.FcConfigDestroy)(self.0.as_ptr()) };
    }
}

struct FcPatternGuard(NonNull<FcPattern>);
impl Drop for FcPatternGuard {
    fn drop(&mut self) {
        unsafe { (LIB.FcPatternDestroy)(self.0.as_ptr()) };
    }
}

struct FcCharSetGuard(NonNull<FcCharSet>);
// SAFETY: Copied FcCharSet is only read via FcCharSetHasChar after creation, and destroyed on Drop.
unsafe impl Send for FcCharSetGuard {}
unsafe impl Sync for FcCharSetGuard {}

impl FcCharSetGuard {
    fn has_char(&self, ch: char) -> bool {
        unsafe { (LIB.FcCharSetHasChar)(self.0.as_ptr(), ch as u32) != 0 }
    }
}

impl Drop for FcCharSetGuard {
    fn drop(&mut self) {
        unsafe { (LIB.FcCharSetDestroy)(self.0.as_ptr()) };
    }
}

struct FcFontSetGuard(NonNull<FcFontSet>);
impl Drop for FcFontSetGuard {
    fn drop(&mut self) {
        unsafe { (LIB.FcFontSetDestroy)(self.0.as_ptr()) };
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct SortKey {
    base_families: Vec<String>,
    generic_family: Option<GenericFamily>,
    weight: FontWeight,
    stretch: FontStretch,
    style: FontStyle,
    presentation: FontPresentation,
    allow_system_fallback: bool,
    langs: Vec<String>,
}

#[derive(Clone)]
struct FcCandidate {
    path: PathBuf,
    face_index: u32,
    family_name: String,
    embolden: bool,
    charset: Option<Arc<FcCharSetGuard>>,
}

const MAX_CLUSTER_CACHE_ENTRIES: usize = 4096;

struct State {
    config: FcConfigGuard,
    default_lang: Option<String>,
    file_cache: BoundedFileCache,
    meta_cache: HashMap<(PathBuf, u32), Option<SfntMetadata>>,
    sort_cache: HashMap<SortKey, Arc<Vec<FcCandidate>>>,
    cluster_cache: HashMap<SortKey, HashMap<String, Option<(FontFace, FontOrigin)>>>,
    cluster_cache_len: usize,
}

/// Linux native font fallback backend powered by Fontconfig (`dlopen`).
pub struct FontconfigBackend {
    state: Mutex<State>,
}

impl std::fmt::Debug for FontconfigBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontconfigBackend").finish_non_exhaustive()
    }
}

impl FontconfigBackend {
    /// Initialize a Fontconfig backend by dynamically loading `libfontconfig`.
    pub fn new() -> Result<Self> {
        if LIB_RESULT.is_err() {
            return Err(Error::BackendUnavailable);
        }
        Ok(Self {
            state: Mutex::new(State {
                config: load_config()?,
                default_lang: sys_locale::get_locale().map(|s| normalize_fc_lang(&s)),
                file_cache: BoundedFileCache::default(),
                meta_cache: HashMap::new(),
                sort_cache: HashMap::new(),
                cluster_cache: HashMap::new(),
                cluster_cache_len: 0,
            }),
        })
    }

    fn build_sort_key(options: &FontQuery, default_lang: Option<&str>) -> (SortKey, Vec<String>) {
        let langs: Vec<String> = if !options.locales.is_empty() {
            options
                .locales
                .iter()
                .map(|s| normalize_fc_lang(s))
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            default_lang.map(|s| vec![s.to_owned()]).unwrap_or_default()
        };
        let sort_key = SortKey {
            base_families: options.base_families.clone(),
            generic_family: options.generic_family,
            weight: options.weight,
            stretch: options.stretch,
            style: options.style,
            presentation: options.presentation,
            allow_system_fallback: options.allow_system_fallback,
            langs: langs.clone(),
        };
        (sort_key, langs)
    }

    fn get_or_build_sort_list(
        state: &mut State,
        sort_key: &SortKey,
        options: &FontQuery,
        langs: &[String],
    ) -> Result<Arc<Vec<FcCandidate>>> {
        if let Some(cached) = state.sort_cache.get(sort_key) {
            return Ok(Arc::clone(cached));
        }
        let sorted = Arc::new(run_fc_sort(&state.config, options, langs, None)?);
        const MAX_SORT_CACHE_ENTRIES: usize = 256;
        if state.sort_cache.len() >= MAX_SORT_CACHE_ENTRIES {
            state.sort_cache.clear();
        }
        state
            .sort_cache
            .insert(sort_key.clone(), Arc::clone(&sorted));
        Ok(sorted)
    }

    fn lookup_candidates_locked(
        state: &mut State,
        cached_list: &[FcCandidate],
        langs: &[String],
        cluster: &str,
        options: &FontQuery,
        max_candidates: usize,
    ) -> Result<Vec<(FontFace, FontOrigin)>> {
        if max_candidates == 0
            || !cluster
                .chars()
                .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
        {
            return Ok(Vec::new());
        }
        let mut results =
            collect_matching_candidates(state, cached_list, cluster, options, max_candidates);

        if results.is_empty() && options.allow_system_fallback {
            let targeted = run_fc_sort(&state.config, options, langs, Some(cluster))?;
            results =
                collect_matching_candidates(state, &targeted, cluster, options, max_candidates);
        }
        Ok(results)
    }

    fn lookup_candidates(
        &self,
        cluster: &str,
        options: &FontQuery,
        max_candidates: usize,
    ) -> Result<Vec<(FontFace, FontOrigin)>> {
        options.validate()?;
        if max_candidates == 0
            || !cluster
                .chars()
                .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
        {
            return Ok(Vec::new());
        }
        if !options.app_families.is_empty() {
            return Err(Error::InvalidOptions(
                "app_families are handled by SystemFonts".into(),
            ));
        }
        if options.base_families.is_empty() && !options.allow_system_fallback {
            return Ok(Vec::new());
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (sort_key, langs) = Self::build_sort_key(options, state.default_lang.as_deref());
        let cached_list = Self::get_or_build_sort_list(&mut state, &sort_key, options, &langs)?;
        Self::lookup_candidates_locked(
            &mut state,
            &cached_list,
            &langs,
            cluster,
            options,
            max_candidates,
        )
    }
}

fn run_fc_sort(
    config: &FcConfigGuard,
    options: &FontQuery,
    langs: &[String],
    charset_cluster: Option<&str>,
) -> Result<Vec<FcCandidate>> {
    let pattern = FcPatternGuard(
        NonNull::new(unsafe { (LIB.FcPatternCreate)() })
            .ok_or_else(|| Error::Platform("FcPatternCreate returned null".into()))?,
    );

    unsafe {
        if !options.base_families.is_empty() {
            for family in &options.base_families {
                if let Ok(c_fam) = CString::new(family.as_str()) {
                    (LIB.FcPatternAddString)(
                        pattern.0.as_ptr(),
                        FC_FAMILY.as_ptr(),
                        c_fam.as_ptr().cast::<FcChar8>(),
                    );
                }
            }
        }
        if options.allow_system_fallback {
            let generic = fc_generic_name(options);
            (LIB.FcPatternAddString)(
                pattern.0.as_ptr(),
                FC_FAMILY.as_ptr(),
                generic.as_ptr().cast::<FcChar8>(),
            );
        }

        (LIB.FcPatternAddInteger)(
            pattern.0.as_ptr(),
            FC_WEIGHT.as_ptr(),
            fc_weight(options.weight),
        );
        (LIB.FcPatternAddInteger)(
            pattern.0.as_ptr(),
            FC_SLANT.as_ptr(),
            fc_slant(options.style),
        );
        (LIB.FcPatternAddInteger)(
            pattern.0.as_ptr(),
            FC_WIDTH.as_ptr(),
            fc_width(options.stretch),
        );

        for lang in langs {
            if let Ok(c_lang) = CString::new(lang.as_str()) {
                (LIB.FcPatternAddString)(
                    pattern.0.as_ptr(),
                    FC_LANG.as_ptr(),
                    c_lang.as_ptr().cast::<FcChar8>(),
                );
            }
        }

        match options.presentation {
            FontPresentation::Emoji => {
                (LIB.FcPatternAddBool)(pattern.0.as_ptr(), c"color".as_ptr(), 1);
            }
            FontPresentation::Text | FontPresentation::Symbol => {
                (LIB.FcPatternAddBool)(pattern.0.as_ptr(), c"color".as_ptr(), 0);
            }
            FontPresentation::Auto | FontPresentation::Math => {}
        }

        if let Some(cluster) = charset_cluster {
            let charset = FcCharSetGuard(
                NonNull::new((LIB.FcCharSetCreate)())
                    .ok_or_else(|| Error::Platform("FcCharSetCreate returned null".into()))?,
            );
            for ch in cluster
                .chars()
                .filter(|&ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
            {
                (LIB.FcCharSetAddChar)(charset.0.as_ptr(), ch as u32);
            }
            (LIB.FcPatternAddCharSet)(pattern.0.as_ptr(), FC_CHARSET.as_ptr(), charset.0.as_ptr());
        }

        (LIB.FcConfigSubstitute)(config.0.as_ptr(), pattern.0.as_ptr(), FcMatchPattern);
        (LIB.FcDefaultSubstitute)(pattern.0.as_ptr());

        let mut fc_result = FcResultMatch;
        let raw_set = (LIB.FcFontSort)(
            config.0.as_ptr(),
            pattern.0.as_ptr(),
            1, // trim to unique coverage
            null_mut(),
            &mut fc_result,
        );
        let Some(font_set) = NonNull::new(raw_set).map(FcFontSetGuard) else {
            return Ok(Vec::new());
        };

        let nfont = (*font_set.0.as_ptr()).nfont.max(0) as usize;
        let fonts_ptr = (*font_set.0.as_ptr()).fonts;
        if fonts_ptr.is_null() || nfont == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(nfont.min(64));
        let mut seen: std::collections::HashSet<(PathBuf, u32)> =
            std::collections::HashSet::with_capacity(nfont.min(64));

        for i in 0..nfont {
            let candidate = *fonts_ptr.add(i);
            if candidate.is_null() {
                continue;
            }
            let Some(path) = fc_get_path(candidate, FC_FILE) else {
                continue;
            };
            // Lower 16 bits hold the TTC face index; upper 16 bits hold the VF instance index.
            let face_index = (fc_get_int(candidate, FC_INDEX).unwrap_or(0).max(0) as u32) & 0xFFFF;
            let key = (path.clone(), face_index);
            if seen.contains(&key) {
                continue;
            }
            let family_name =
                fc_get_string(candidate, FC_FAMILY).unwrap_or_else(|| "unknown".to_string());
            if !options.allow_system_fallback
                && !options
                    .base_families
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&family_name))
            {
                continue;
            }
            seen.insert(key);
            let embolden = fc_get_bool(candidate, c"embolden").unwrap_or(false);
            let charset = fc_get_charset(candidate).map(Arc::new);
            out.push(FcCandidate {
                path,
                face_index,
                family_name,
                embolden,
                charset,
            });
        }
        Ok(out)
    }
}

fn collect_matching_candidates(
    state: &mut State,
    candidates: &[FcCandidate],
    cluster: &str,
    options: &FontQuery,
    max_candidates: usize,
) -> Vec<(FontFace, FontOrigin)> {
    let mut results = Vec::new();
    for cand in candidates {
        if let Some(charset) = cand.charset.as_ref() {
            let in_charset = cluster
                .chars()
                .filter(|&ch| !crate::is_default_ignorable_for_nominal_coverage(ch))
                .all(|ch| charset.has_char(ch));
            if !in_charset {
                continue;
            }
        }
        let Ok(bytes) = load_cached_bytes(&mut state.file_cache, &cand.path) else {
            continue;
        };
        if !crate::sfnt_has_nominal_glyphs(&bytes, cluster, cand.face_index).unwrap_or(false) {
            continue;
        }

        let meta_key = (cand.path.clone(), cand.face_index);
        let metadata = state
            .meta_cache
            .entry(meta_key)
            .or_insert_with(|| crate::parse_sfnt_metadata(&bytes, cand.face_index).ok())
            .clone();

        let (variations, has_wght_axis) =
            crate::sfnt_fvar_variations(&bytes, cand.face_index, options);
        let want_italic = matches!(options.style, FontStyle::Italic | FontStyle::Oblique);
        let synthetic = SyntheticStyle {
            bold: cand.embolden && !has_wght_axis,
            italic: want_italic
                && metadata
                    .as_ref()
                    .is_some_and(|m| m.style == Some(FontStyle::Normal)),
        };
        let data = LoadedFont {
            bytes,
            face_index: cand.face_index,
            synthetic,
            variations: variations.clone(),
        };
        let source = if options
            .base_families
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&cand.family_name))
        {
            FontOrigin::Requested
        } else if options.generic_family.is_some() || options.presentation != FontPresentation::Auto
        {
            FontOrigin::Preferred
        } else {
            FontOrigin::System
        };

        results.push((
            FontFace {
                app_font_id: None,
                family_name: cand.family_name.clone(),
                face_name: metadata.as_ref().and_then(|m| m.face_name.clone()),
                postscript_name: metadata.as_ref().and_then(|m| m.postscript_name.clone()),
                full_name: metadata.as_ref().and_then(|m| m.full_name.clone()),
                weight: metadata.as_ref().and_then(|m| m.weight),
                stretch: metadata.as_ref().and_then(|m| m.stretch),
                style: metadata.as_ref().and_then(|m| m.style),
                file_path: Some(cand.path.clone()),
                face_index: Some(cand.face_index),
                synthetic,
                variations,
                data: Some(data),
            },
            source,
        ));
        if results.len() >= max_candidates {
            break;
        }
    }
    results
}

fn load_config() -> Result<FcConfigGuard> {
    let raw = unsafe { (LIB.FcInitLoadConfig)() };
    let config = FcConfigGuard(
        NonNull::new(raw)
            .ok_or_else(|| Error::Platform("FcInitLoadConfig returned null".into()))?,
    );
    if unsafe { (LIB.FcConfigBuildFonts)(config.0.as_ptr()) } == 0 {
        return Err(Error::Platform("FcConfigBuildFonts failed".into()));
    }
    Ok(config)
}

fn load_cached_bytes(cache: &mut BoundedFileCache, path: &Path) -> Result<FontBytes> {
    if let Some(bytes) = cache.get(path) {
        return Ok(bytes);
    }
    let raw =
        fs::read(path).map_err(|e| Error::FontUnavailable(format!("{}: {e}", path.display())))?;
    let bytes = FontBytes::from(raw);
    cache.insert(path.to_path_buf(), bytes.clone());
    Ok(bytes)
}

unsafe fn fc_get_string(pat: *mut FcPattern, object: &CStr) -> Option<String> {
    let mut dest: *mut FcChar8 = null_mut();
    let res = unsafe { (LIB.FcPatternGetString)(pat, object.as_ptr(), 0, &mut dest) };
    if res != FcResultMatch || dest.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(dest.cast()) }
            .to_string_lossy()
            .into_owned(),
    )
}

unsafe fn fc_get_path(pat: *mut FcPattern, object: &CStr) -> Option<PathBuf> {
    let mut dest: *mut FcChar8 = null_mut();
    let res = unsafe { (LIB.FcPatternGetString)(pat, object.as_ptr(), 0, &mut dest) };
    if res != FcResultMatch || dest.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(dest.cast()) }.to_bytes();
    Some(PathBuf::from(OsStr::from_bytes(bytes)))
}

unsafe fn fc_get_int(pat: *mut FcPattern, object: &CStr) -> Option<i32> {
    let mut dest: c_int = 0;
    let res = unsafe { (LIB.FcPatternGetInteger)(pat, object.as_ptr(), 0, &mut dest) };
    if res != FcResultMatch {
        return None;
    }
    Some(dest)
}

unsafe fn fc_get_charset(pat: *mut FcPattern) -> Option<FcCharSetGuard> {
    let mut dest: *mut FcCharSet = null_mut();
    let res = unsafe { (LIB.FcPatternGetCharSet)(pat, FC_CHARSET.as_ptr(), 0, &mut dest) };
    if res != FcResultMatch || dest.is_null() {
        return None;
    }
    let copied = unsafe { (LIB.FcCharSetCopy)(dest) };
    NonNull::new(copied).map(FcCharSetGuard)
}

unsafe fn fc_get_bool(pat: *mut FcPattern, object: &CStr) -> Option<bool> {
    let mut dest: FcBool = 0;
    let res = unsafe { (LIB.FcPatternGetBool)(pat, object.as_ptr(), 0, &mut dest) };
    if res != FcResultMatch {
        return None;
    }
    Some(dest != 0)
}

fn fc_generic_name(options: &FontQuery) -> &'static CStr {
    match options.presentation {
        FontPresentation::Emoji => return c"emoji",
        FontPresentation::Math => return c"math",
        _ => {}
    }
    match options.generic_family.unwrap_or(GenericFamily::SansSerif) {
        GenericFamily::Serif => c"serif",
        GenericFamily::SansSerif => c"sans-serif",
        GenericFamily::Monospace => c"monospace",
        GenericFamily::Cursive => c"cursive",
        GenericFamily::Fantasy => c"fantasy",
        GenericFamily::SystemUi => c"system-ui",
        GenericFamily::Emoji => c"emoji",
        GenericFamily::Math => c"math",
    }
}

fn fc_weight(weight: FontWeight) -> c_int {
    match weight.value() {
        0..=150 => 0,
        151..=250 => 40,
        251..=350 => 50,
        351..=450 => 80,
        451..=550 => 100,
        551..=650 => 180,
        651..=750 => 200,
        751..=850 => 205,
        _ => 210,
    }
}

fn fc_slant(style: FontStyle) -> c_int {
    match style {
        FontStyle::Normal => 0,
        FontStyle::Italic => 100,
        FontStyle::Oblique => 110,
    }
}

fn fc_width(stretch: FontStretch) -> c_int {
    stretch.percentage() as c_int
}

fn normalize_fc_lang(raw: &str) -> String {
    let base = raw.split(['.', '@']).next().unwrap_or("").trim();
    let lower = base.replace('_', "-").to_ascii_lowercase();
    match lower.as_str() {
        "ko" | "ko-kr" | "ko-kp" => "ko".into(),
        "ja" | "ja-jp" => "ja".into(),
        "zh-hans" | "zh-hans-cn" | "zh-cn" | "zh-sg" => "zh-cn".into(),
        "zh-hant" | "zh-hant-tw" | "zh-tw" => "zh-tw".into(),
        "zh-hk" | "zh-mo" | "zh-hant-hk" => "zh-hk".into(),
        _ => lower,
    }
}

impl FontBackend for FontconfigBackend {
    fn name(&self) -> &'static str {
        "fontconfig"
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
        if !options.app_families.is_empty() {
            return Err(Error::InvalidOptions(
                "app_families are handled by SystemFonts".into(),
            ));
        }
        if options.base_families.is_empty() && !options.allow_system_fallback {
            return Ok(Vec::new());
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (sort_key, langs) = Self::build_sort_key(options, state.default_lang.as_deref());
        let cached_list = Self::get_or_build_sort_list(&mut state, &sort_key, options, &langs)?;

        let mut utf16 = 0u32;
        let mut runs = Vec::new();
        for (start, cluster) in text.grapheme_indices(true) {
            let end = utf16 + cluster.encode_utf16().count() as u32;
            let resolved = if let Some(hit) = state
                .cluster_cache
                .get(&sort_key)
                .and_then(|m| m.get(cluster))
            {
                hit.clone()
            } else {
                let first = Self::lookup_candidates_locked(
                    &mut state,
                    &cached_list,
                    &langs,
                    cluster,
                    options,
                    1,
                )?
                .into_iter()
                .next();
                if state.cluster_cache_len >= MAX_CLUSTER_CACHE_ENTRIES {
                    state.cluster_cache.clear();
                    state.cluster_cache_len = 0;
                }
                state
                    .cluster_cache
                    .entry(sort_key.clone())
                    .or_default()
                    .insert(cluster.to_owned(), first.clone());
                state.cluster_cache_len += 1;
                first
            };
            let (font, source) =
                resolved.unwrap_or_else(|| (FontFace::from_family(""), FontOrigin::Missing));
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
        Ok(self
            .lookup_candidates(cluster, options, 8)?
            .into_iter()
            .map(|(font, _)| font)
            .collect())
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
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.config = load_config()?;
        state.default_lang = sys_locale::get_locale().map(|s| normalize_fc_lang(&s));
        state.file_cache.clear();
        state.meta_cache.clear();
        state.sort_cache.clear();
        state.cluster_cache.clear();
        state.cluster_cache_len = 0;
        Ok(())
    }
}
