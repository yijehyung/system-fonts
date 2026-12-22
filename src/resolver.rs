mod cache;
mod registry;

use crate::{
    backend::{FontBackend, FontSource},
    lock_or_recover,
    segment::{coalesce_runs, rebase_range, rebase_run, validate_cluster},
    sfnt::SfntCoverage,
    AppFont, AppFontId, AppFontSource, BackendCapabilities, CacheOptions, Error, FontFace,
    FontOrigin, FontQuery, FontRun, LoadedFont, LoadedRun, Result, TextRange,
};
use cache::{CacheEntry, ResolveCacheKey};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, RwLock,
    },
};

/// Thread-safe, cached system font resolver with application font registry.
pub struct SystemFonts {
    backend: Box<dyn FontBackend + Send + Sync>,
    app_fonts: Mutex<Vec<AppFont>>,
    app_font_coverages: Mutex<HashMap<AppFontId, SfntCoverage>>,
    cache_options: Mutex<CacheOptions>,
    cache: RwLock<HashMap<ResolveCacheKey, CacheEntry>>,
    cache_tick: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    cache_evictions: AtomicU64,
    cache_version: AtomicU64,
}

impl fmt::Debug for SystemFonts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let app_font_count = lock_or_recover(&self.app_fonts).len();
        f.debug_struct("SystemFonts")
            .field("backend", &self.backend_name())
            .field("app_fonts", &app_font_count)
            .field("cache_version", &self.cache_version.load(Ordering::Relaxed))
            .finish()
    }
}

impl FontSource for SystemFonts {
    fn resolve_fonts(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        self.resolve(text, query)
    }

    fn load_face(&self, face: &FontFace) -> Result<LoadedFont> {
        self.load(face)
    }

    fn refresh_fonts(&self) -> Result<()> {
        self.refresh()
    }
}

impl SystemFonts {
    /// Construct a `SystemFonts` resolver backed by the device's default OS backend.
    pub fn new() -> Result<Self> {
        Ok(Self::from_boxed_backend(default_os_backend()?))
    }

    /// Construct an empty, host-independent `SystemFonts` resolver with no OS fonts.
    ///
    /// Works on every target (including `wasm32 --no-default-features`) for resolving and shaping
    /// application-registered [`AppFont`]s without querying host OS font services.
    pub fn empty() -> Self {
        Self::from_backend(EmptyBackend)
    }

    /// Construct a `SystemFonts` resolver from an explicit [`FontBackend`].
    pub fn from_backend(backend: impl FontBackend + Send + Sync + 'static) -> Self {
        Self::from_boxed_backend(Box::new(backend))
    }

    /// Static identifier of the underlying backend.
    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    /// Capabilities advertised by the underlying backend.
    pub fn capabilities(&self) -> BackendCapabilities {
        self.backend.capabilities()
    }

    /// Resolve `text` into ordered [`FontRun`]s under `query`.
    ///
    /// When `query.allow_system_fallback` is `true` (the default), the returned runs cover the
    /// entire `text` (using [`FontOrigin::Missing`] for unmapped characters). When
    /// `query.allow_system_fallback` is `false`, characters uncovered by `app_families` and
    /// `base_families` are omitted from the output.
    pub fn resolve(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        Ok(self.resolve_cached(text, query)?.to_vec())
    }

    /// Resolve text and load each selected face once for this call.
    ///
    /// Preserves the order, scale and ranges of [`Self::resolve`], including
    /// [`FontOrigin::Missing`] with `loaded: None`. When fallback is disabled,
    /// uncovered ranges may be absent as in [`Self::resolve`]. A load error on a
    /// selected face is returned to the caller. Use [`Self::resolve`] and
    /// [`Self::load`] separately for lazy loading or per-face error recovery.
    pub fn resolve_loaded(&self, text: &str, query: &FontQuery) -> Result<Vec<LoadedRun>> {
        let runs = self.resolve(text, query)?;
        let mut faces = HashMap::new();
        let mut result = Vec::with_capacity(runs.len());
        for run in runs {
            let loaded = if run.origin == FontOrigin::Missing {
                None
            } else {
                let font = match faces.entry(run.face.key()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(self.load(&run.face)?)
                    }
                };
                Some(font.clone())
            };
            result.push(LoadedRun { run, loaded });
        }
        Ok(result)
    }

    /// Match a single Unicode grapheme cluster to the highest-priority face with nominal coverage.
    pub fn match_cluster(&self, cluster: &str, query: &FontQuery) -> Result<Option<FontFace>> {
        validate_cluster(cluster)?;
        for font in self.candidates_for_cluster(cluster, query)? {
            if self.has_nominal_glyphs(&font, cluster, query)? {
                return Ok(Some(font));
            }
        }
        Ok(None)
    }

    /// Check whether `face` nominally maps all non-ignorable code points in `text`.
    pub fn has_nominal_glyphs(
        &self,
        face: &FontFace,
        text: &str,
        query: &FontQuery,
    ) -> Result<bool> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        query.validate()?;
        if let Some(id) = face.app_font_id {
            let app_font = self.app_font(id).ok_or_else(|| {
                Error::FontUnavailable(format!("app font {} has been unregistered", id.0))
            })?;
            return self.app_font_has_nominal_glyphs(&app_font, text);
        }
        self.backend.has_nominal_glyphs(face, text, query)
    }

    /// Load the exact selected face's raw bytes and collection index.
    ///
    /// Returned [`LoadedFont`] values retain shared byte ownership and remain valid even after
    /// `self` is dropped, caches are cleared, or the corresponding [`AppFont`] is unregistered.
    pub fn load(&self, face: &FontFace) -> Result<LoadedFont> {
        if let Some(id) = face.app_font_id {
            let app = self.app_font(id).ok_or_else(|| {
                Error::FontUnavailable(format!("app font {} has been unregistered", id.0))
            })?;
            check_face_index(face, app.face_index)?;
            return match app.source {
                AppFontSource::Bytes(bytes) => Ok(LoadedFont {
                    bytes,
                    face_index: app.face_index,
                    synthetic: app.synthetic,
                    variations: Vec::new(),
                }),
                AppFontSource::File(_) => LoadedFont::from_file(&app.font_face()),
            };
        }
        let loaded = self.backend.load(face)?;
        check_face_index(face, loaded.face_index)?;
        Ok(loaded)
    }

    /// Reload OS font collections and locale defaults, clear backend/shaper/resolver caches,
    /// and bump [`crate::CacheStats::version`].
    pub fn refresh(&self) -> Result<()> {
        self.backend.refresh()?;
        #[cfg(feature = "shaping")]
        crate::shaping::clear_shaper_cache();
        self.invalidate_resolver_cache();
        Ok(())
    }

    pub(crate) fn candidates_for_cluster(
        &self,
        cluster: &str,
        query: &FontQuery,
    ) -> Result<Vec<FontFace>> {
        validate_cluster(cluster)?;
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for run in self.resolve(cluster, query)? {
            if run.origin != FontOrigin::Missing && seen.insert(run.face.key()) {
                candidates.push(run.face);
            }
        }
        if query.allow_system_fallback {
            let mut system_query = query.clone();
            system_query.app_families.clear();
            for font in self
                .backend
                .candidates_for_cluster(cluster, &system_query)?
            {
                if seen.insert(font.key()) {
                    candidates.push(font);
                }
            }
        }
        Ok(candidates)
    }

    fn from_boxed_backend(backend: Box<dyn FontBackend + Send + Sync>) -> Self {
        Self {
            backend,
            app_fonts: Mutex::new(Vec::new()),
            app_font_coverages: Mutex::new(HashMap::new()),
            cache_options: Mutex::new(CacheOptions::default()),
            cache: RwLock::new(HashMap::new()),
            cache_tick: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            cache_evictions: AtomicU64::new(0),
            cache_version: AtomicU64::new(0),
        }
    }

    fn resolve_uncached(&self, text: &str, options: &FontQuery) -> Result<Vec<FontRun>> {
        let total_utf16 = text.encode_utf16().count() as u32;
        let pending = vec![TextRange::new(0..text.len(), 0..total_utf16)];
        let (mut resolved, pending) = self.resolve_app_family_chain(text, options, pending)?;

        if options.base_families.is_empty() {
            if options.allow_system_fallback {
                let mut fallback_options = options.clone();
                fallback_options.app_families.clear();
                for segment in pending {
                    let segment_text = &text[segment.utf8.clone()];
                    for run in self
                        .backend
                        .fonts_for_text(segment_text, &fallback_options)?
                    {
                        resolved.push(rebase_run(run, &segment));
                    }
                }
            }
            return Ok(coalesce_runs(resolved));
        }

        self.resolve_family_chain(text, options, resolved, pending)
    }

    fn resolve_family_chain(
        &self,
        text: &str,
        options: &FontQuery,
        mut resolved: Vec<FontRun>,
        mut pending: Vec<TextRange>,
    ) -> Result<Vec<FontRun>> {
        for family in &options.base_families {
            let mut next_pending = Vec::new();
            for segment in pending {
                let segment_text = &text[segment.utf8.clone()];
                let mut family_query = options.clone();
                family_query.base_families.clear();
                family_query.base_families.push(family.clone());
                family_query.app_families.clear();
                family_query.allow_system_fallback = true;

                let runs = self.backend.fonts_for_text(segment_text, &family_query)?;
                if runs.is_empty() {
                    next_pending.push(segment);
                    continue;
                }

                let mut cursor_u8 = 0usize;
                let mut cursor_u16 = 0u32;
                let seg_u16_len = segment.utf16.end - segment.utf16.start;

                for run in runs {
                    if run.range.utf8.start > cursor_u8 || run.range.utf16.start > cursor_u16 {
                        push_coalesced_range(
                            &mut next_pending,
                            rebase_range(
                                &TextRange::new(
                                    cursor_u8..run.range.utf8.start,
                                    cursor_u16..run.range.utf16.start,
                                ),
                                &segment,
                            ),
                        );
                    }
                    cursor_u8 = run.range.utf8.end;
                    cursor_u16 = run.range.utf16.end;

                    let is_requested_family = run.origin == FontOrigin::Requested
                        || run.face.family_name.eq_ignore_ascii_case(family);
                    if is_requested_family && run.origin != FontOrigin::Missing {
                        resolved.push(rebase_run(run, &segment));
                    } else {
                        push_coalesced_range(&mut next_pending, rebase_range(&run.range, &segment));
                    }
                }

                if cursor_u8 < segment_text.len() || cursor_u16 < seg_u16_len {
                    push_coalesced_range(
                        &mut next_pending,
                        rebase_range(
                            &TextRange::new(cursor_u8..segment_text.len(), cursor_u16..seg_u16_len),
                            &segment,
                        ),
                    );
                }
            }

            pending = next_pending;
            if pending.is_empty() {
                break;
            }
        }

        if !pending.is_empty() && options.allow_system_fallback {
            let mut fallback_query = options.clone();
            fallback_query.base_families.clear();
            fallback_query.app_families.clear();
            for segment in pending {
                let segment_text = &text[segment.utf8.clone()];
                for run in self.backend.fonts_for_text(segment_text, &fallback_query)? {
                    resolved.push(rebase_run(run, &segment));
                }
            }
        }

        Ok(coalesce_runs(resolved))
    }
}

struct EmptyBackend;

impl FontBackend for EmptyBackend {
    fn name(&self) -> &'static str {
        "empty"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
            .with_text_runs(true)
            .with_cluster_queries(true)
            .with_nominal_glyph_coverage(true)
            .with_app_fonts(true)
            .with_cache_invalidation(true)
    }

    fn fonts_for_text(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        query.validate()?;
        if !query.allow_system_fallback {
            return Ok(Vec::new());
        }
        let total_utf16 = text.encode_utf16().count() as u32;
        Ok(vec![FontRun {
            range: TextRange::new(0..text.len(), 0..total_utf16),
            face: FontFace::from_family(""),
            scale: 1.0,
            origin: FontOrigin::Missing,
        }])
    }

    fn candidates_for_cluster(&self, cluster: &str, query: &FontQuery) -> Result<Vec<FontFace>> {
        validate_cluster(cluster)?;
        query.validate()?;
        Ok(Vec::new())
    }

    fn has_nominal_glyphs(&self, _face: &FontFace, text: &str, query: &FontQuery) -> Result<bool> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        query.validate()?;
        Ok(false)
    }
}

fn default_os_backend() -> Result<Box<dyn FontBackend + Send + Sync>> {
    #[cfg(all(target_os = "windows", feature = "resolver"))]
    {
        Ok(Box::new(crate::DirectWriteBackend::new()?))
    }
    #[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "resolver"))]
    {
        Ok(Box::new(crate::CoreTextBackend::new()?))
    }
    #[cfg(all(target_os = "linux", feature = "resolver"))]
    {
        Ok(Box::new(crate::FontconfigBackend::new()?))
    }
    #[cfg(all(target_os = "android", feature = "resolver"))]
    {
        Ok(Box::new(crate::AndroidBackend::new()?))
    }
    #[cfg(not(all(
        feature = "resolver",
        any(
            target_os = "windows",
            target_os = "macos",
            target_os = "ios",
            target_os = "linux",
            target_os = "android"
        )
    )))]
    {
        Err(Error::BackendUnavailable)
    }
}

fn check_face_index(face: &FontFace, actual: u32) -> Result<()> {
    if let Some(expected) = face.face_index {
        if expected != actual {
            return Err(Error::FontUnavailable(format!(
                "face index mismatch for {:?}: selected {expected}, loaded {actual}",
                face.family_name
            )));
        }
    }
    Ok(())
}

fn push_coalesced_range(ranges: &mut Vec<TextRange>, range: TextRange) {
    if let Some(last) = ranges.last_mut() {
        if last.utf8.end == range.utf8.start && last.utf16.end == range.utf16.start {
            last.utf8.end = range.utf8.end;
            last.utf16.end = range.utf16.end;
            return;
        }
    }
    ranges.push(range);
}
