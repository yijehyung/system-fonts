use crate::{
    font_data::BoundedFileCache, BackendCapabilities, Error, FontBackend, FontBytes, FontFace,
    FontOrigin, FontPresentation, FontQuery, FontRun, FontStyle, FontVariation, FontWeight,
    GenericFamily, LoadedFont, Result, SfntMetadata, SyntheticStyle, TextRange,
};
use std::{
    collections::HashMap,
    ffi::{c_char, c_void, CStr, CString},
    fs,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{Mutex, OnceLock},
};
use unicode_segmentation::UnicodeSegmentation;

#[repr(C)]
struct AFontMatcher {
    _private: [u8; 0],
}

#[repr(C)]
struct AFont {
    _private: [u8; 0],
}

struct AndroidFontApi {
    _handle: *mut c_void,
    matcher_create: unsafe extern "C" fn() -> *mut AFontMatcher,
    matcher_destroy: unsafe extern "C" fn(*mut AFontMatcher),
    matcher_set_style: unsafe extern "C" fn(*mut AFontMatcher, u16, bool),
    matcher_set_locales: unsafe extern "C" fn(*mut AFontMatcher, *const c_char),
    matcher_match: unsafe extern "C" fn(
        *const AFontMatcher,
        *const c_char,
        *const u16,
        u32,
        *mut u32,
    ) -> *mut AFont,
    font_close: unsafe extern "C" fn(*mut AFont),
    font_get_file_path: unsafe extern "C" fn(*const AFont) -> *const c_char,
    font_get_weight: unsafe extern "C" fn(*const AFont) -> u16,
    font_is_italic: unsafe extern "C" fn(*const AFont) -> bool,
    font_get_collection_index: unsafe extern "C" fn(*const AFont) -> usize,
    font_get_axis_count: unsafe extern "C" fn(*const AFont) -> usize,
    font_get_axis_tag: unsafe extern "C" fn(*const AFont, u32) -> u32,
    font_get_axis_value: unsafe extern "C" fn(*const AFont, u32) -> f32,
}

// SAFETY: Resolved function pointers in libandroid.so are process-global and thread-safe.
unsafe impl Send for AndroidFontApi {}
unsafe impl Sync for AndroidFontApi {}

unsafe fn load_sym<T>(handle: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = libc::dlsym(handle, name.as_ptr());
    if ptr.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy(&ptr))
}

fn load_android_api() -> Option<&'static AndroidFontApi> {
    static API: OnceLock<Option<AndroidFontApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        // AFontMatcher_match crashes outside Zygote/ART; check /proc/self/maps instead of dlopen.
        let maps = fs::read_to_string("/proc/self/maps").ok()?;
        if !maps.contains("libandroid_runtime.so") {
            return None;
        }

        let handle = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if handle.is_null() {
            return None;
        }
        let api = AndroidFontApi {
            _handle: handle,
            matcher_create: load_sym(handle, c"AFontMatcher_create")?,
            matcher_destroy: load_sym(handle, c"AFontMatcher_destroy")?,
            matcher_set_style: load_sym(handle, c"AFontMatcher_setStyle")?,
            matcher_set_locales: load_sym(handle, c"AFontMatcher_setLocales")?,
            matcher_match: load_sym(handle, c"AFontMatcher_match")?,
            font_close: load_sym(handle, c"AFont_close")?,
            font_get_file_path: load_sym(handle, c"AFont_getFontFilePath")?,
            font_get_weight: load_sym(handle, c"AFont_getWeight")?,
            font_is_italic: load_sym(handle, c"AFont_isItalic")?,
            font_get_collection_index: load_sym(handle, c"AFont_getCollectionIndex")?,
            font_get_axis_count: load_sym(handle, c"AFont_getAxisCount")?,
            font_get_axis_tag: load_sym(handle, c"AFont_getAxisTag")?,
            font_get_axis_value: load_sym(handle, c"AFont_getAxisValue")?,
        };
        Some(api)
    })
    .as_ref()
}

struct MatcherGuard {
    api: &'static AndroidFontApi,
    ptr: NonNull<AFontMatcher>,
}

// SAFETY: Access to `MatcherGuard` is serialized by `Mutex<State>`.
unsafe impl Send for MatcherGuard {}

impl Drop for MatcherGuard {
    fn drop(&mut self) {
        unsafe { (self.api.matcher_destroy)(self.ptr.as_ptr()) };
    }
}

struct FontGuard {
    api: &'static AndroidFontApi,
    ptr: NonNull<AFont>,
}

impl Drop for FontGuard {
    fn drop(&mut self) {
        unsafe { (self.api.font_close)(self.ptr.as_ptr()) };
    }
}

struct State {
    matcher: MatcherGuard,
    default_locale: Option<String>,
    file_cache: BoundedFileCache,
    meta_cache: HashMap<(PathBuf, u32), Option<SfntMetadata>>,
}

/// Android native font fallback backend powered by NDK `AFontMatcher` (API 29+).
pub struct AndroidBackend {
    api: &'static AndroidFontApi,
    state: Mutex<State>,
}

impl std::fmt::Debug for AndroidBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidBackend").finish_non_exhaustive()
    }
}

impl AndroidBackend {
    /// Initialize an Android NDK `AFontMatcher` backend (requires Android API 29+).
    pub fn new() -> Result<Self> {
        let api = load_android_api().ok_or(Error::BackendUnavailable)?;
        let raw = unsafe { (api.matcher_create)() };
        let ptr = NonNull::new(raw)
            .ok_or_else(|| Error::Platform("AFontMatcher_create returned null".into()))?;
        Ok(Self {
            api,
            state: Mutex::new(State {
                matcher: MatcherGuard { api, ptr },
                default_locale: sys_locale::get_locale()
                    .map(|s| crate::query::normalize_bcp47_locale(&s)),
                file_cache: BoundedFileCache::default(),
                meta_cache: HashMap::new(),
            }),
        })
    }

    fn resolve_face_from_afont(
        &self,
        state: &mut State,
        afont: &FontGuard,
        options: &FontQuery,
    ) -> Result<(FontFace, FontOrigin)> {
        let path_ptr = unsafe { (self.api.font_get_file_path)(afont.ptr.as_ptr()) };
        if path_ptr.is_null() {
            return Err(Error::FontUnavailable(
                "AFont_getFontFilePath returned null".into(),
            ));
        }
        let path_str = unsafe { CStr::from_ptr(path_ptr) }.to_string_lossy();
        let path = PathBuf::from(path_str.as_ref());
        let face_index = unsafe { (self.api.font_get_collection_index)(afont.ptr.as_ptr()) } as u32;
        let af_weight = unsafe { (self.api.font_get_weight)(afont.ptr.as_ptr()) };
        let af_italic = unsafe { (self.api.font_is_italic)(afont.ptr.as_ptr()) };

        let axis_count = unsafe { (self.api.font_get_axis_count)(afont.ptr.as_ptr()) };
        let mut variations = Vec::with_capacity(axis_count);
        let mut has_wght_axis = false;
        for idx in 0..axis_count {
            let tag_u32 = unsafe { (self.api.font_get_axis_tag)(afont.ptr.as_ptr(), idx as u32) };
            let tag = tag_u32.to_be_bytes();
            let value = unsafe { (self.api.font_get_axis_value)(afont.ptr.as_ptr(), idx as u32) };
            if &tag == b"wght" {
                has_wght_axis = true;
            }
            if let Ok(var) = FontVariation::new(tag, value) {
                variations.push(var);
            }
        }

        let bytes = load_cached_bytes(&mut state.file_cache, &path)?;
        let meta_key = (path.clone(), face_index);
        let metadata = state
            .meta_cache
            .entry(meta_key)
            .or_insert_with(|| crate::parse_sfnt_metadata(&bytes, face_index).ok())
            .clone();

        if variations.is_empty() {
            let (fvar_vars, fvar_wght) = crate::sfnt_fvar_variations(&bytes, face_index, options);
            variations = fvar_vars;
            has_wght_axis = fvar_wght;
        }

        let family_name = metadata
            .as_ref()
            .map(|m| m.family_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_owned()
            });

        let want_bold = options.weight >= FontWeight::BOLD;
        let want_italic = matches!(options.style, FontStyle::Italic | FontStyle::Oblique);
        let synthetic = SyntheticStyle {
            bold: want_bold && !has_wght_axis && af_weight < 600,
            italic: want_italic && !af_italic,
        };

        let data = LoadedFont {
            bytes,
            face_index,
            synthetic,
            variations: variations.clone(),
        };

        let origin = if options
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
                face_name: metadata.as_ref().and_then(|m| m.face_name.clone()),
                postscript_name: metadata.as_ref().and_then(|m| m.postscript_name.clone()),
                full_name: metadata.as_ref().and_then(|m| m.full_name.clone()),
                weight: FontWeight::new(af_weight)
                    .ok()
                    .or_else(|| metadata.as_ref().and_then(|m| m.weight)),
                stretch: metadata.as_ref().and_then(|m| m.stretch),
                style: Some(if af_italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                }),
                file_path: Some(path),
                face_index: Some(face_index),
                synthetic,
                variations,
                data: Some(data),
            },
            origin,
        ))
    }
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

fn android_family_name(options: &FontQuery) -> CString {
    if let Some(first) = options.base_families.first() {
        if let Ok(c) = CString::new(first.as_str()) {
            return c;
        }
    }
    let generic = match options.presentation {
        FontPresentation::Emoji => "emoji",
        FontPresentation::Math => "math",
        _ => match options.generic_family.unwrap_or(GenericFamily::SansSerif) {
            GenericFamily::Serif => "serif",
            GenericFamily::SansSerif | GenericFamily::SystemUi => "sans-serif",
            GenericFamily::Monospace => "monospace",
            GenericFamily::Cursive => "cursive",
            GenericFamily::Fantasy => "fantasy",
            GenericFamily::Emoji => "emoji",
            GenericFamily::Math => "math",
        },
    };
    CString::new(generic).expect("static family name has no interior NUL")
}

fn clamp_utf16_run_len(utf16: &[u16], pos: u32, raw_len: u32) -> u32 {
    let start = pos as usize;
    let remaining = utf16.len().saturating_sub(start);
    if remaining == 0 {
        return 0;
    }
    let mut len = if raw_len == 0 || (raw_len as usize) > remaining {
        1usize
    } else {
        raw_len as usize
    };
    let end = start + len;
    if end < utf16.len()
        && (0xD800..=0xDBFF).contains(&utf16[end - 1])
        && (0xDC00..=0xDFFF).contains(&utf16[end])
    {
        len += 1;
    }
    len as u32
}

fn utf16_to_utf8_offsets(text: &str) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(text.encode_utf16().count() + 1);
    for (byte_idx, ch) in text.char_indices() {
        let len_utf16 = ch.len_utf16();
        for _ in 0..len_utf16 {
            offsets.push(byte_idx);
        }
    }
    offsets.push(text.len());
    offsets
}

impl FontBackend for AndroidBackend {
    fn name(&self) -> &'static str {
        "android-ndk"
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

        let utf16: Vec<u16> = text.encode_utf16().collect();
        let total_len = u32::try_from(utf16.len()).map_err(|_| {
            Error::InvalidOptions("text exceeds Android UTF-16 length limit".into())
        })?;
        let utf16_to_utf8 = utf16_to_utf8_offsets(text);
        let family_c = android_family_name(options);

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let want_italic = matches!(options.style, FontStyle::Italic | FontStyle::Oblique);
        let locales_str = if !options.locales.is_empty() {
            options
                .locales
                .iter()
                .map(|s| crate::query::normalize_bcp47_locale(s))
                .collect::<Vec<_>>()
                .join(",")
        } else {
            state.default_locale.clone().unwrap_or_default()
        };
        let locales_c = CString::new(locales_str.as_str()).unwrap_or_default();

        unsafe {
            (self.api.matcher_set_style)(
                state.matcher.ptr.as_ptr(),
                options.weight.value(),
                want_italic,
            );
            (self.api.matcher_set_locales)(state.matcher.ptr.as_ptr(), locales_c.as_ptr());
        }

        let mut runs = Vec::new();
        let mut pos = 0u32;
        while pos < total_len {
            let mut run_len = 0u32;
            let raw_font = unsafe {
                (self.api.matcher_match)(
                    state.matcher.ptr.as_ptr(),
                    family_c.as_ptr(),
                    utf16.as_ptr().add(pos as usize),
                    total_len - pos,
                    &mut run_len,
                )
            };
            run_len = clamp_utf16_run_len(&utf16, pos, run_len);
            let matched = NonNull::new(raw_font).map(|ptr| FontGuard { api: self.api, ptr });
            let mut face_pair = match matched {
                Some(ref afont) => self
                    .resolve_face_from_afont(&mut state, afont, options)
                    .ok(),
                None => None,
            };

            // minikin aliases are lowercase and case-sensitive.
            if !options.base_families.is_empty()
                && !face_pair.as_ref().is_some_and(|(face, _)| {
                    options
                        .base_families
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&face.family_name))
                })
            {
                let mut fallbacks: Vec<CString> = Vec::new();
                if let Some(first) = options.base_families.first() {
                    let lower = first.to_ascii_lowercase();
                    if lower != *first {
                        if let Ok(c) = CString::new(lower) {
                            fallbacks.push(c);
                        }
                    }
                    let hyphen = first.to_ascii_lowercase().replace(' ', "-");
                    if let Ok(c) = CString::new(hyphen) {
                        fallbacks.push(c);
                    }
                }
                fallbacks.push(CString::new("sans-serif").unwrap());

                for alt_c in fallbacks {
                    let mut alt_len = 0u32;
                    let alt_raw = unsafe {
                        (self.api.matcher_match)(
                            state.matcher.ptr.as_ptr(),
                            alt_c.as_ptr(),
                            utf16.as_ptr().add(pos as usize),
                            total_len - pos,
                            &mut alt_len,
                        )
                    };
                    if let Some(alt_guard) =
                        NonNull::new(alt_raw).map(|ptr| FontGuard { api: self.api, ptr })
                    {
                        if let Ok((alt_face, alt_origin)) =
                            self.resolve_face_from_afont(&mut state, &alt_guard, options)
                        {
                            if options
                                .base_families
                                .iter()
                                .any(|name| name.eq_ignore_ascii_case(&alt_face.family_name))
                            {
                                run_len = clamp_utf16_run_len(&utf16, pos, alt_len);
                                face_pair = Some((alt_face, alt_origin));
                                break;
                            }
                        }
                    }
                }
            }

            let end_pos = pos + run_len;
            let start_u8 = utf16_to_utf8[pos as usize];
            let end_u8 = utf16_to_utf8[end_pos as usize];
            let slice = &text[start_u8..end_u8];

            let family_allowed = face_pair.as_ref().is_some_and(|(face, _)| {
                options.allow_system_fallback
                    || options
                        .base_families
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&face.family_name))
            });

            if let (true, Some((face, origin))) = (family_allowed, face_pair) {
                let loaded = face.data.as_ref();
                let mut local_u16 = pos;
                for (g_start, cluster) in slice.grapheme_indices(true) {
                    let g_u16_end = local_u16 + cluster.encode_utf16().count() as u32;
                    let covered = loaded.is_some_and(|lf| {
                        crate::sfnt_has_nominal_glyphs(&lf.bytes, cluster, lf.face_index)
                            .unwrap_or(false)
                    });
                    if covered {
                        runs.push(FontRun {
                            range: TextRange::new(
                                start_u8 + g_start..start_u8 + g_start + cluster.len(),
                                local_u16..g_u16_end,
                            ),
                            face: face.clone(),
                            scale: 1.0,
                            origin,
                        });
                    } else {
                        runs.push(FontRun {
                            range: TextRange::new(
                                start_u8 + g_start..start_u8 + g_start + cluster.len(),
                                local_u16..g_u16_end,
                            ),
                            face: FontFace::from_family(""),
                            scale: 1.0,
                            origin: FontOrigin::Missing,
                        });
                    }
                    local_u16 = g_u16_end;
                }
            } else {
                runs.push(FontRun {
                    range: TextRange::new(start_u8..end_u8, pos..end_pos),
                    face: FontFace::from_family(""),
                    scale: 1.0,
                    origin: FontOrigin::Missing,
                });
            }

            pos = end_pos;
        }

        Ok(crate::coalesce_runs(runs))
    }

    fn candidates_for_cluster(&self, cluster: &str, options: &FontQuery) -> Result<Vec<FontFace>> {
        crate::validate_cluster(cluster)?;
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for run in self.fonts_for_text(cluster, options)? {
            if run.origin != FontOrigin::Missing && seen.insert(run.face.key()) {
                out.push(run.face);
            }
        }
        Ok(out)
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
        state.default_locale =
            sys_locale::get_locale().map(|s| crate::query::normalize_bcp47_locale(&s));
        state.file_cache.clear();
        state.meta_cache.clear();
        Ok(())
    }
}
