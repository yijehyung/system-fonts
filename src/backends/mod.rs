//! Platform-specific font backend implementations.
#[cfg(all(target_os = "windows", feature = "resolver"))]
mod directwrite;

#[cfg(all(target_os = "windows", feature = "resolver"))]
pub use directwrite::DirectWriteBackend;

#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "resolver"))]
mod coretext;

#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "resolver"))]
pub use coretext::CoreTextBackend;

#[cfg(all(any(target_os = "macos", target_os = "ios"), feature = "raster"))]
pub use coretext::{CoreTextRasterizer, CoreTextRun};

#[cfg(any(
    test,
    all(any(target_os = "macos", target_os = "ios"), feature = "resolver")
))]
mod apple_support;

#[cfg(all(target_os = "linux", feature = "resolver"))]
mod fontconfig;

#[cfg(all(target_os = "linux", feature = "resolver"))]
pub use fontconfig::FontconfigBackend;

#[cfg(all(target_os = "android", feature = "resolver"))]
mod android;

#[cfg(all(target_os = "android", feature = "resolver"))]
pub use android::AndroidBackend;

#[cfg(all(target_arch = "wasm32", feature = "browser"))]
mod browser;

#[cfg(all(target_arch = "wasm32", feature = "browser"))]
pub use browser::CanvasRasterizer;
