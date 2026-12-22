//! Backend and host-neutral font source trait contracts.
use crate::{
    segment::validate_cluster, BackendCapabilities, Error, FontFace, FontQuery, FontRun,
    LoadedFont, Result,
};
use std::sync::Arc;

/// Host-neutral font source contract. May be implemented by thread-local or
/// virtual hosts without forcing `Send + Sync`.
pub trait FontSource {
    /// Resolve `text` into ordered font runs under `query`.
    fn resolve_fonts(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>>;
    /// Load raw font bytes and exact face metadata for a previously selected `face`.
    fn load_face(&self, face: &FontFace) -> Result<LoadedFont>;

    /// Invalidate host font caches when a dependent renderer is refreshed.
    fn refresh_fonts(&self) -> Result<()> {
        Ok(())
    }
}

impl<T: FontSource + ?Sized> FontSource for &T {
    fn resolve_fonts(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        (**self).resolve_fonts(text, query)
    }

    fn load_face(&self, face: &FontFace) -> Result<LoadedFont> {
        (**self).load_face(face)
    }

    fn refresh_fonts(&self) -> Result<()> {
        (**self).refresh_fonts()
    }
}

impl<T: FontSource + ?Sized> FontSource for Box<T> {
    fn resolve_fonts(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        (**self).resolve_fonts(text, query)
    }

    fn load_face(&self, face: &FontFace) -> Result<LoadedFont> {
        (**self).load_face(face)
    }

    fn refresh_fonts(&self) -> Result<()> {
        (**self).refresh_fonts()
    }
}

impl<T: FontSource + ?Sized> FontSource for Arc<T> {
    fn resolve_fonts(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>> {
        (**self).resolve_fonts(text, query)
    }

    fn load_face(&self, face: &FontFace) -> Result<LoadedFont> {
        (**self).load_face(face)
    }

    fn refresh_fonts(&self) -> Result<()> {
        (**self).refresh_fonts()
    }
}

/// Platform or portable font fallback backend.
pub trait FontBackend {
    /// Static backend identifier (for example `"directwrite"`, `"coretext"`, `"fontconfig"`).
    fn name(&self) -> &'static str;

    /// Feature flags supported by this backend.
    fn capabilities(&self) -> BackendCapabilities;

    /// Resolve `text` into ordered font runs under `query`.
    fn fonts_for_text(&self, text: &str, query: &FontQuery) -> Result<Vec<FontRun>>;

    /// Enumerate ordered fallback candidate faces for a single Unicode grapheme cluster.
    fn candidates_for_cluster(&self, cluster: &str, query: &FontQuery) -> Result<Vec<FontFace>>;

    /// Return the first candidate face that nominally covers `cluster`.
    fn match_cluster(&self, cluster: &str, query: &FontQuery) -> Result<Option<FontFace>> {
        validate_cluster(cluster)?;
        for face in self.candidates_for_cluster(cluster, query)? {
            if self.has_nominal_glyphs(&face, cluster, query)? {
                return Ok(Some(face));
            }
        }
        Ok(None)
    }

    /// Check whether `face` nominally maps all non-ignorable code points in `text`.
    fn has_nominal_glyphs(&self, face: &FontFace, text: &str, query: &FontQuery) -> Result<bool> {
        let _ = (face, text, query);
        Err(Error::UnsupportedBackend(self.name()))
    }

    /// Load the exact selected face, without reselecting it by family name.
    fn load(&self, face: &FontFace) -> Result<LoadedFont> {
        match &face.data {
            Some(data)
                if face
                    .face_index
                    .is_some_and(|index| index != data.face_index) =>
            {
                Err(Error::FontUnavailable(
                    "font metadata disagrees with retained face index".into(),
                ))
            }
            Some(data) => Ok(data.clone()),
            None => LoadedFont::from_file(face),
        }
    }

    /// Reload host font collections, locale defaults, and clear internal caches.
    fn refresh(&self) -> Result<()> {
        Ok(())
    }
}
