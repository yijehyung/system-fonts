use crate::{Error, FontBytes, FontVariation, Result};
use crate::{FontStretch, FontStyle, FontWeight};
use std::{
    fmt, fs,
    ops::Range,
    path::{Path, PathBuf},
};

/// Byte and UTF-16 code-unit slice range within an input string.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct TextRange {
    /// UTF-8 byte range in the source `&str`.
    pub utf8: Range<usize>,
    /// Corresponding UTF-16 code-unit range (useful for DirectWrite/CoreText/Web APIs).
    pub utf16: Range<u32>,
}

impl TextRange {
    /// Construct a `TextRange` from paired UTF-8 and UTF-16 ranges.
    pub fn new(utf8: Range<usize>, utf16: Range<u32>) -> Self {
        Self { utf8, utf16 }
    }

    /// Returns `true` when both UTF-8 and UTF-16 spans are empty.
    pub fn is_empty(&self) -> bool {
        self.utf8.is_empty() && self.utf16.is_empty()
    }

    /// Length of this range in UTF-8 bytes.
    pub fn len_utf8(&self) -> usize {
        self.utf8.end.saturating_sub(self.utf8.start)
    }

    /// Length of this range in UTF-16 code units.
    pub fn len_utf16(&self) -> u32 {
        self.utf16.end.saturating_sub(self.utf16.start)
    }
}

/// Coarse writing script classification used by [`crate::script_segments`].
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextScript {
    /// Script-neutral punctuation, whitespace, digits, or combiners.
    Common,
    /// Latin script.
    Latin,
    /// Korean Hangul script.
    Hangul,
    /// CJK Unified Ideographs (Han).
    Han,
    /// Japanese Hiragana.
    Hiragana,
    /// Japanese Katakana.
    Katakana,
    /// Arabic script.
    Arabic,
    /// Hebrew script.
    Hebrew,
    /// Devanagari script.
    Devanagari,
    /// Thai script.
    Thai,
    /// Emoji blocks.
    Emoji,
    /// Any other strong script not listed above.
    Other,
}

/// A contiguous strong-script slice produced by [`crate::script_segments`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TextSegment {
    /// Byte and UTF-16 range within the input string.
    pub range: TextRange,
    /// Dominant strong script for this segment.
    pub script: TextScript,
}

impl TextSegment {
    /// Slice `source` using this segment's UTF-8 byte range.
    ///
    /// # Panics
    /// Panics if `self.range.utf8` is out of bounds or not on UTF-8 char boundaries of `source`.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.range.utf8.clone()]
    }

    /// Checked variant of [`Self::text`] returning `None` if `source` does not match this range.
    pub fn get_text<'a>(&self, source: &'a str) -> Option<&'a str> {
        source.get(self.range.utf8.clone())
    }
}

/// A contiguous text span resolved to a single font face.
#[derive(Debug, Clone, PartialEq)]
pub struct FontRun {
    /// Span within the resolved input string.
    pub range: TextRange,
    /// Selected font face metadata and source handle.
    pub face: FontFace,
    /// Platform-recommended optical scale factor (typically `1.0`).
    pub scale: f32,
    /// Provenance explaining how this face was selected.
    pub origin: FontOrigin,
}

impl FontRun {
    /// Slice `source` using this run's UTF-8 byte range.
    ///
    /// # Panics
    /// Panics if `self.range.utf8` is out of bounds or not on UTF-8 char boundaries of `source`.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.range.utf8.clone()]
    }

    /// Checked variant of [`Self::text`] returning `None` if `source` does not match this range.
    pub fn get_text<'a>(&self, source: &'a str) -> Option<&'a str> {
        source.get(self.range.utf8.clone())
    }
}

/// A resolved run paired with the exact data needed by a shaper or renderer.
/// Created by [`crate::SystemFonts::resolve_loaded`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LoadedRun {
    /// Original UTF-8/UTF-16 range, face metadata, scale and provenance.
    pub run: FontRun,
    /// Owned, shared font bytes and face settings. `None` only for [`FontOrigin::Missing`].
    pub loaded: Option<LoadedFont>,
}

/// Identity and source of a selected font face.
///
/// `face_index` is an index inside the font file/collection (TTC/OTC), not a glyph index.
/// Synthetic bold/italic flags are advisory renderer work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFace {
    /// Set when this face came from a registered [`AppFont`].
    pub app_font_id: Option<AppFontId>,
    /// Font family name reported by the OS or SFNT `name` table.
    pub family_name: String,
    /// Optional subfamily/style face name (e.g. `"Bold"`).
    pub face_name: Option<String>,
    /// Optional PostScript name.
    pub postscript_name: Option<String>,
    /// Optional full human-readable font name.
    pub full_name: Option<String>,
    /// Reported face weight, if known.
    pub weight: Option<FontWeight>,
    /// Reported face stretch, if known.
    pub stretch: Option<FontStretch>,
    /// Reported face posture, if known.
    pub style: Option<FontStyle>,
    /// Local filesystem path to the font binary, if backed by a file.
    pub file_path: Option<PathBuf>,
    /// Collection index inside the font binary (`0` for standalone TTF/OTF).
    pub face_index: Option<u32>,
    /// Synthetic styling requested because no native bold/italic face matched.
    pub synthetic: SyntheticStyle,
    /// Variable font axis coordinates selected for this instance.
    pub variations: Vec<FontVariation>,
    /// Optional retained font payload (for memory-only or backend-pinned faces).
    pub data: Option<LoadedFont>,
}

/// Stable, hashable identity key for a [`FontFace`].
///
/// Suitable for renderer font caches and run deduplication without comparing raw font bytes.
/// Two [`FontFace`] values pointing to the same OS font file or registered [`AppFont`] produce
/// equal keys even when one carries retained `data` and the other does not.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct FontFaceKey {
    app_font_id: Option<AppFontId>,
    family_name: String,
    face_name: Option<String>,
    postscript_name: Option<String>,
    full_name: Option<String>,
    file_path: Option<PathBuf>,
    face_index: Option<u32>,
    synthetic: SyntheticStyle,
    variations: Vec<FontVariation>,
    inline_data_id: Option<(usize, usize)>,
}

impl FontFace {
    /// Construct a minimal `FontFace` carrying only `family_name`.
    pub fn from_family(family_name: impl Into<String>) -> Self {
        Self {
            app_font_id: None,
            family_name: family_name.into(),
            face_name: None,
            postscript_name: None,
            full_name: None,
            weight: None,
            stretch: None,
            style: None,
            file_path: None,
            face_index: None,
            synthetic: SyntheticStyle::default(),
            variations: Vec::new(),
            data: None,
        }
    }

    /// Compute a hashable O(1)-comparable identity key for caching and deduplication.
    pub fn key(&self) -> FontFaceKey {
        let inline_data_id = if self.file_path.is_none() && self.app_font_id.is_none() {
            self.data
                .as_ref()
                .map(|d| (d.bytes.as_ptr() as usize, d.bytes.len()))
        } else {
            None
        };
        FontFaceKey {
            app_font_id: self.app_font_id,
            family_name: self.family_name.clone(),
            face_name: self.face_name.clone(),
            postscript_name: self.postscript_name.clone(),
            full_name: self.full_name.clone(),
            file_path: self.file_path.clone(),
            face_index: self.face_index,
            synthetic: self.synthetic,
            variations: self.variations.clone(),
            inline_data_id,
        }
    }

    /// Returns `true` when `self` and `other` identify the same font face instance,
    /// without scanning raw font bytes.
    pub fn same_face(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

/// Owned font data ready for a renderer or shaper. Bytes fonts share their `Arc`.
#[derive(Clone, PartialEq, Eq)]
pub struct LoadedFont {
    /// Shared raw SFNT/TTC/OTF bytes.
    pub bytes: FontBytes,
    /// Exact face index within `bytes`.
    pub face_index: u32,
    /// Synthetic bold/italic hint for the renderer.
    pub synthetic: SyntheticStyle,
    /// Variable font axis coordinates for this instance.
    pub variations: Vec<FontVariation>,
}

impl fmt::Debug for LoadedFont {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedFont")
            .field("byte_len", &self.bytes.len())
            .field("face_index", &self.face_index)
            .field("synthetic", &self.synthetic)
            .field("variations", &self.variations)
            .finish()
    }
}

impl LoadedFont {
    /// Read a local font file directly from `face.file_path` and `face.face_index`.
    pub fn from_file(face: &FontFace) -> Result<Self> {
        let path = face.file_path.as_ref().ok_or_else(|| {
            Error::FontUnavailable(format!("no local font source for {:?}", face.family_name))
        })?;
        let face_index = face
            .face_index
            .ok_or_else(|| Error::FontUnavailable("font source has no face index".into()))?;
        let bytes = fs::read(path)
            .map_err(|error| Error::FontUnavailable(format!("{}: {error}", path.display())))?;
        Ok(Self {
            bytes: bytes.into(),
            face_index,
            synthetic: face.synthetic,
            variations: face.variations.clone(),
        })
    }
}

/// Unique identifier assigned when registering an [`AppFont`].
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct AppFontId(pub u64);

/// Application-provided font face registered with [`crate::SystemFonts`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AppFont {
    /// Assigned identifier after registration (`None` before registration).
    pub id: Option<AppFontId>,
    /// Family name used to match [`crate::FontQuery::app_families`].
    pub family_name: String,
    /// Optional subfamily/style name (auto-populated from SFNT metadata when omitted).
    pub face_name: Option<String>,
    /// Optional PostScript name (auto-populated from SFNT metadata when omitted).
    pub postscript_name: Option<String>,
    /// Optional full name (auto-populated from SFNT metadata when omitted).
    pub full_name: Option<String>,
    /// Weight used when choosing the closest registered face within a family.
    pub weight: Option<FontWeight>,
    /// Stretch used when choosing the closest registered face within a family.
    pub stretch: Option<FontStretch>,
    /// Posture used when choosing the closest registered face within a family.
    pub style: Option<FontStyle>,
    /// Backing file path or in-memory bytes.
    pub source: AppFontSource,
    /// Collection index inside `source` (`0` by default).
    pub face_index: u32,
    /// Synthetic style metadata attached to this face.
    pub synthetic: SyntheticStyle,
}

/// Backing storage for an [`AppFont`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum AppFontSource {
    /// Font stored on the local filesystem.
    File(PathBuf),
    /// Font stored in shared memory bytes.
    Bytes(FontBytes),
}

impl AppFont {
    /// Create a file-backed application font descriptor.
    pub fn from_file(family_name: impl Into<String>, file_path: impl Into<PathBuf>) -> Self {
        Self {
            id: None,
            family_name: family_name.into(),
            face_name: None,
            postscript_name: None,
            full_name: None,
            weight: None,
            stretch: None,
            style: None,
            source: AppFontSource::File(file_path.into()),
            face_index: 0,
            synthetic: SyntheticStyle::default(),
        }
    }

    /// Create an in-memory application font descriptor.
    pub fn from_bytes(family_name: impl Into<String>, bytes: impl Into<FontBytes>) -> Self {
        Self {
            id: None,
            family_name: family_name.into(),
            face_name: None,
            postscript_name: None,
            full_name: None,
            weight: None,
            stretch: None,
            style: None,
            source: AppFontSource::Bytes(bytes.into()),
            face_index: 0,
            synthetic: SyntheticStyle::default(),
        }
    }

    /// Set the TTC/OTC collection face index.
    pub fn with_face_index(mut self, face_index: u32) -> Self {
        self.face_index = face_index;
        self
    }

    /// Set the explicit font weight metadata for style matching.
    pub fn with_weight(mut self, weight: FontWeight) -> Self {
        self.weight = Some(weight);
        self
    }

    /// Set the explicit font stretch metadata for style matching.
    pub fn with_stretch(mut self, stretch: FontStretch) -> Self {
        self.stretch = Some(stretch);
        self
    }

    /// Set the explicit font style metadata for style matching.
    pub fn with_style(mut self, style: FontStyle) -> Self {
        self.style = Some(style);
        self
    }

    /// Set synthetic style flags for this face.
    pub fn with_synthetic(mut self, synthetic: SyntheticStyle) -> Self {
        self.synthetic = synthetic;
        self
    }

    /// Borrow the backing file path, if this font is file-backed.
    pub fn file_path(&self) -> Option<&Path> {
        match &self.source {
            AppFontSource::File(path) => Some(path.as_path()),
            AppFontSource::Bytes(_) => None,
        }
    }

    /// Borrow the backing memory bytes, if this font is byte-backed.
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.source {
            AppFontSource::File(_) => None,
            AppFontSource::Bytes(bytes) => Some(bytes),
        }
    }

    pub(crate) fn font_face(&self) -> FontFace {
        FontFace {
            app_font_id: self.id,
            family_name: self.family_name.clone(),
            face_name: self.face_name.clone(),
            postscript_name: self.postscript_name.clone(),
            full_name: self.full_name.clone(),
            weight: self.weight,
            stretch: self.stretch,
            style: self.style,
            file_path: self.file_path().map(Path::to_path_buf),
            face_index: Some(self.face_index),
            synthetic: self.synthetic,
            variations: Vec::new(),
            data: None,
        }
    }
}

/// Synthetic styling flags indicating renderer-side emboldening or obliquing.
#[derive(Debug, Clone, Copy, Default, Hash, PartialEq, Eq)]
pub struct SyntheticStyle {
    /// Renderer should synthesize bold weight.
    pub bold: bool,
    /// Renderer should synthesize italic/oblique slant.
    pub italic: bool,
}

/// Provenance of a resolved [`FontRun`].
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub enum FontOrigin {
    /// Matched a family explicitly requested in [`crate::FontQuery::base_families`].
    Requested,
    /// Matched a registered [`AppFont`] from [`crate::FontQuery::app_families`].
    App,
    /// Matched another face within the requested family.
    IntraFamily,
    /// Matched a generic or locale-preferred UI family.
    Preferred,
    /// Matched an OS fallback font.
    System,
    /// Matched a last-resort fallback face.
    LastResort,
    /// No available font covers this text range.
    Missing,
}

/// Feature flags advertised by a [`crate::FontBackend`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct BackendCapabilities {
    /// Backend queries the host OS fallback engine directly.
    pub exact_system_fallback: bool,
    /// Backend supports multi-run full-text resolution.
    pub text_runs: bool,
    /// Backend supports single-cluster candidate enumeration.
    pub cluster_queries: bool,
    /// Backend supports nominal glyph coverage checks.
    pub nominal_glyph_coverage: bool,
    /// Backend supports application font integration.
    pub app_fonts: bool,
    /// Backend supports explicit cache invalidation.
    pub cache_invalidation: bool,
}

impl BackendCapabilities {
    /// Set [`Self::exact_system_fallback`].
    pub const fn with_exact_system_fallback(mut self, supported: bool) -> Self {
        self.exact_system_fallback = supported;
        self
    }

    /// Set [`Self::text_runs`].
    pub const fn with_text_runs(mut self, supported: bool) -> Self {
        self.text_runs = supported;
        self
    }

    /// Set [`Self::cluster_queries`].
    pub const fn with_cluster_queries(mut self, supported: bool) -> Self {
        self.cluster_queries = supported;
        self
    }

    /// Set [`Self::nominal_glyph_coverage`].
    pub const fn with_nominal_glyph_coverage(mut self, supported: bool) -> Self {
        self.nominal_glyph_coverage = supported;
        self
    }

    /// Set [`Self::app_fonts`].
    pub const fn with_app_fonts(mut self, supported: bool) -> Self {
        self.app_fonts = supported;
        self
    }

    /// Set [`Self::cache_invalidation`].
    pub const fn with_cache_invalidation(mut self, supported: bool) -> Self {
        self.cache_invalidation = supported;
        self
    }
}

/// Runtime cache metrics reported by [`crate::SystemFonts::cache_stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheStats {
    /// Number of cache hits since creation.
    pub hits: u64,
    /// Number of cache misses since creation.
    pub misses: u64,
    /// Number of evicted cache entries since creation.
    pub evictions: u64,
    /// Total entries currently held in the resolver cache.
    pub entries: usize,
    /// Monotonic invalidation generation counter.
    pub version: u64,
}

/// Entry capacity limits for [`crate::SystemFonts`] internal resolution cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CacheOptions {
    /// Maximum entries in the `resolve` cache.
    pub max_resolve_entries: usize,
}

impl Default for CacheOptions {
    fn default() -> Self {
        Self {
            max_resolve_entries: 4096,
        }
    }
}

impl CacheOptions {
    /// Set [`Self::max_resolve_entries`].
    pub const fn with_max_resolve_entries(mut self, max_entries: usize) -> Self {
        self.max_resolve_entries = max_entries;
        self
    }
}
