use crate::{Error, Result, SfntMetadata};

/// A collection may contain many weights with the same family. The array
/// length is untrusted, so validate it before iterating the face table.
pub(super) fn collection_face(bytes: &[u8], ps: &str, full: &str) -> Result<(u32, SfntMetadata)> {
    if !bytes.starts_with(b"ttcf") {
        return Ok((0, crate::parse_sfnt_metadata(bytes, 0)?));
    }
    let header = bytes
        .get(8..12)
        .ok_or_else(|| Error::FontParse("truncated TTC".into()))?;
    let count = u32::from_be_bytes(header.try_into().unwrap());
    if count == 0 || count as usize > (bytes.len() - 12) / 4 {
        return Err(Error::FontParse("invalid TTC face count".into()));
    }
    select_face(
        (0..count).filter_map(|i| crate::parse_sfnt_metadata(bytes, i).ok().map(|m| (i, m))),
        ps,
        full,
    )
}

fn select_face(
    faces: impl Iterator<Item = (u32, SfntMetadata)>,
    ps: &str,
    full: &str,
) -> Result<(u32, SfntMetadata)> {
    let mut by_name = None;
    let mut ambiguous = false;
    for (i, face) in faces {
        if !ps.is_empty() && face.postscript_name.as_deref() == Some(ps) {
            return Ok((i, face));
        }
        if !full.is_empty() && face.full_name.as_deref() == Some(full) {
            ambiguous |= by_name.is_some();
            by_name = Some((i, face));
        }
    }
    by_name
        .filter(|_| !ambiguous)
        .ok_or_else(|| Error::FontUnavailable(format!("no exact TTC face for {ps} ({full})")))
}

pub(super) fn covers(face: &crate::FontFace, text: &str, native: impl FnOnce() -> bool) -> bool {
    if face.postscript_name.as_deref().is_some_and(|ps| {
        ps.trim_start_matches('.')
            .eq_ignore_ascii_case("LastResort")
    }) {
        return false;
    }
    face.data
        .as_ref()
        .and_then(|f| crate::sfnt_has_nominal_glyphs(&f.bytes, text, f.face_index).ok())
        .unwrap_or_else(native)
}

#[cfg(any(test, feature = "raster"))]
pub(super) fn straight_rgba(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 {
            pixel[..3].fill(0);
        } else if alpha != 255 {
            for c in &mut pixel[..3] {
                *c = ((u32::from(*c) * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_file_availability_is_not_glyph_coverage() {
        use crate::{FontFace, LoadedFont};
        let mut face = FontFace::from_family("Native");
        assert!(covers(&face, "A", || true));
        assert!(matches!(
            LoadedFont::from_file(&face),
            Err(Error::FontUnavailable(_))
        ));
        face.file_path = Some("missing-file.ttc".into());
        assert!(covers(&face, "A", || true));
        assert!(matches!(
            LoadedFont::from_file(&face),
            Err(Error::FontUnavailable(_))
        ));
        face.data = Some(LoadedFont {
            bytes: vec![0; 4].into(),
            face_index: 0,
            synthetic: Default::default(),
            variations: Vec::new(),
        });
        assert!(covers(&face, "A", || true));
        assert!(!covers(&face, "A", || false));
        face.postscript_name = Some(".LastResort".into());
        assert!(!covers(&face, "A", || true));
    }

    #[test]
    fn exact_collection_identity() {
        let face = |ps: &str, full: &str| SfntMetadata {
            family_name: "Shared".into(),
            postscript_name: Some(ps.into()),
            full_name: Some(full.into()),
            ..Default::default()
        };
        let faces = || {
            [
                (0, face("Book", "Same")),
                (1, face("Bold", "Same")),
                (2, face("Black", "Unique")),
            ]
            .into_iter()
        };
        assert_eq!(select_face(faces(), "Bold", "Same").unwrap().0, 1);
        assert_eq!(select_face(faces(), "", "Unique").unwrap().0, 2);
        assert!(select_face(faces(), "", "Same").is_err());
        assert!(select_face(faces(), "Shared", "Shared").is_err());
        assert!(collection_face(b"ttcf\0\0\0\0\xff\xff\xff\xff", "", "").is_err());
        assert!(collection_face(b"not a font", "", "").is_err());
    }

    #[test]
    fn straight_alpha_conversion_is_bounded() {
        let mut bytes = [17, 20, 25, 0, 32, 64, 128, 128, 250, 60, 42, 255];
        straight_rgba(&mut bytes);
        assert_eq!(bytes, [0, 0, 0, 0, 64, 128, 255, 128, 250, 60, 42, 255]);
    }
}
