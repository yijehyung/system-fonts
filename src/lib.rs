//! Device-decided cross-platform system font fallback, exact face loading,
//! optional browser-style contextual shaping, and host-neutral text rasterizer contracts.
//!
//! # Cargo Features
//!
//! | Feature | Default | Enables |
//! |---|---|---|
//! | `resolver` | Yes | OS native font fallback (`DirectWrite` / `CoreText` / `Fontconfig` / `Android`) |
//! | `shaping` | No | Contextual HarfRust shaping (`shape_text`, `shape_range`, `LoadedFont::shape*`; implies `resolver`) |
//! | `raster` | No | Native measurement & rasterization (`FontRasterizer`, `CoreTextRasterizer`, `system_text()`; implies `shaping`) |
//! | `browser` | No | `wasm32` HTML5 Canvas 2D `CanvasRasterizer` and `system_text()` (recommend `default-features = false, features = ["browser"]`) |
//!
//! # Quick Start
//! ```no_run
//! use system_fonts::{FontQuery, SystemFonts};
//!
//! let fonts = SystemFonts::new()?;
//! let runs = fonts.resolve_loaded("Hello 한글 😀", &FontQuery::new().locale("ko-KR"))?;
//! for run in &runs {
//!     if let Some(loaded) = &run.loaded {
//!         assert!(!loaded.bytes.is_empty());
//!     }
//! }
//! # Ok::<(), system_fonts::Error>(())
//! ```

#![warn(missing_docs, missing_debug_implementations)]

pub mod backend;
pub mod backends;
mod error;
mod features;
mod font_data;
mod query;
pub mod raster;
mod resolver;
mod segment;
pub(crate) mod sfnt;
#[cfg(feature = "shaping")]
pub mod shaping;
mod types;

pub use backend::{FontBackend, FontSource};
pub use error::{Error, Result};
pub use features::FontFeatures;
pub use font_data::{FontBytes, FontVariation};
pub use query::{FontPresentation, FontQuery, FontStretch, FontStyle, FontWeight, GenericFamily};
#[cfg(feature = "raster")]
pub use raster::FontRasterizer;
pub use raster::{system_text, TextBackend};
pub use resolver::SystemFonts;
pub use segment::{script_segments, TextIndex};
pub use types::{
    AppFont, AppFontId, AppFontSource, BackendCapabilities, CacheOptions, CacheStats, FontFace,
    FontFaceKey, FontOrigin, FontRun, LoadedFont, LoadedRun, SyntheticStyle, TextRange, TextScript,
    TextSegment,
};

#[cfg(feature = "shaping")]
pub use shaping::{ShapeOptions, ShapedGlyph, ShapedRun, ShapingReport};

#[cfg(all(target_os = "android", feature = "resolver"))]
pub use backends::AndroidBackend;
#[cfg(all(target_arch = "wasm32", feature = "browser"))]
pub use backends::CanvasRasterizer;
#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "resolver"))]
pub use backends::CoreTextBackend;
#[cfg(all(target_os = "windows", feature = "resolver"))]
pub use backends::DirectWriteBackend;
#[cfg(all(target_os = "linux", feature = "resolver"))]
pub use backends::FontconfigBackend;
#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "raster"))]
pub use backends::{CoreTextRasterizer, CoreTextRun};

#[allow(unused_imports)]
pub(crate) use segment::{coalesce_runs, validate_cluster};
#[allow(unused_imports)]
pub(crate) use sfnt::{
    is_default_ignorable_for_nominal_coverage, parse_sfnt_metadata, sfnt_fvar_variations,
    sfnt_has_nominal_glyphs, SfntMetadata,
};

#[allow(dead_code)]
pub(crate) fn lock_or_recover<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[allow(dead_code)]
pub(crate) fn read_or_recover<T>(lock: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

#[allow(dead_code)]
pub(crate) fn write_or_recover<T>(
    lock: &std::sync::RwLock<T>,
) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}
