use super::{push_coalesced_range, SystemFonts};
use crate::{
    lock_or_recover,
    segment::rebase_range,
    sfnt::{parse_sfnt_metadata, sfnt_has_nominal_glyphs, SfntCoverage, SfntMetadata},
    AppFont, AppFontId, AppFontSource, Error, FontBytes, FontOrigin, FontQuery, FontRun, Result,
    TextRange,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, path::PathBuf};
use unicode_segmentation::UnicodeSegmentation;

impl SystemFonts {
    /// Register an in-memory application font, extracting its family name from the SFNT `name` table.
    pub fn register_bytes_auto(&self, bytes: impl Into<FontBytes>) -> Result<AppFont> {
        let bytes = bytes.into();
        let meta = parse_sfnt_metadata(&bytes, 0)?;
        let mut app = AppFont::from_bytes(meta.family_name.clone(), bytes.clone());
        merge_sfnt_metadata(&mut app, meta);
        self.register_app_font_with_data(app, Some(bytes.as_ref()))
    }

    /// Register a local file-backed application font, extracting its family name from the SFNT `name` table.
    pub fn register_file_auto(&self, file_path: impl Into<PathBuf>) -> Result<AppFont> {
        let path = file_path.into();
        let bytes = fs::read(&path)
            .map_err(|e| Error::FontUnavailable(format!("{}: {e}", path.display())))?;
        let meta = parse_sfnt_metadata(&bytes, 0)?;
        let mut app = AppFont::from_file(meta.family_name.clone(), path);
        merge_sfnt_metadata(&mut app, meta);
        self.register_app_font_with_data(app, Some(&bytes))
    }

    /// Register a customized [`AppFont`] descriptor, invalidating resolution caches.
    pub fn register_app_font(&self, app_font: AppFont) -> Result<AppFont> {
        self.register_app_font_with_data(app_font, None)
    }

    /// Unregister an [`AppFont`] by id, invalidating resolution caches if it existed.
    pub fn unregister(&self, id: AppFontId) -> Option<AppFont> {
        let removed = {
            let mut fonts = lock_or_recover(&self.app_fonts);
            fonts
                .iter()
                .position(|f| f.id == Some(id))
                .map(|i| fonts.remove(i))
        };
        if removed.is_some() {
            lock_or_recover(&self.app_font_coverages).remove(&id);
            self.invalidate_resolver_cache();
        }
        removed
    }

    /// Unregister all application fonts and invalidate resolution caches if any were removed.
    pub fn clear_app_fonts(&self) {
        let had_any = {
            let mut fonts = lock_or_recover(&self.app_fonts);
            let any = !fonts.is_empty();
            fonts.clear();
            any
        };
        if had_any {
            lock_or_recover(&self.app_font_coverages).clear();
            self.invalidate_resolver_cache();
        }
    }

    pub(super) fn resolve_app_family_chain(
        &self,
        text: &str,
        options: &FontQuery,
        mut pending: Vec<TextRange>,
    ) -> Result<(Vec<FontRun>, Vec<TextRange>)> {
        let mut resolved = Vec::new();
        for family in &options.app_families {
            let mut fonts: Vec<AppFont> = lock_or_recover(&self.app_fonts)
                .iter()
                .filter(|f| f.family_name.eq_ignore_ascii_case(family))
                .cloned()
                .collect();
            if fonts.is_empty() {
                continue;
            }
            fonts.sort_by_key(|f| app_font_style_distance(f, options));
            let mut next_pending = Vec::new();
            for segment in pending {
                let seg_text = &text[segment.utf8.clone()];
                let mut cursor_u16 = 0u32;
                for (u8_start, cluster) in seg_text.grapheme_indices(true) {
                    let u8_end = u8_start + cluster.len();
                    let u16_end = cursor_u16 + cluster.encode_utf16().count() as u32;
                    let range = TextRange::new(u8_start..u8_end, cursor_u16..u16_end);
                    let mut matched = None;
                    for app_font in &fonts {
                        if self.app_font_has_nominal_glyphs(app_font, cluster)? {
                            matched = Some(app_font);
                            break;
                        }
                    }
                    if let Some(app_font) = matched {
                        resolved.push(FontRun {
                            range: rebase_range(&range, &segment),
                            face: app_font.font_face(),
                            scale: 1.0,
                            origin: FontOrigin::App,
                        });
                    } else {
                        push_coalesced_range(&mut next_pending, rebase_range(&range, &segment));
                    }
                    cursor_u16 = u16_end;
                }
            }
            pending = next_pending;
            if pending.is_empty() {
                break;
            }
        }
        Ok((resolved, pending))
    }

    fn register_app_font_with_data(
        &self,
        mut app_font: AppFont,
        preloaded_bytes: Option<&[u8]>,
    ) -> Result<AppFont> {
        if app_font.family_name.trim().is_empty() || app_font.family_name.contains('\0') {
            return Err(Error::InvalidOptions(
                "app font family name must be nonempty and contain no NUL".into(),
            ));
        }
        match &app_font.source {
            AppFontSource::File(path) if path.as_os_str().is_empty() => {
                return Err(Error::InvalidOptions(
                    "app font file path cannot be empty".into(),
                ));
            }
            AppFontSource::Bytes(bytes) if bytes.is_empty() => {
                return Err(Error::InvalidOptions(
                    "app font bytes cannot be empty".into(),
                ));
            }
            _ => {}
        }

        let (parsed_meta, parsed_cov) = {
            let owned_file_bytes = match (&app_font.source, preloaded_bytes) {
                (AppFontSource::File(path), None) => fs::read(path).ok(),
                _ => None,
            };
            let inspected_bytes: Option<&[u8]> =
                preloaded_bytes.or_else(|| match &app_font.source {
                    AppFontSource::Bytes(bytes) => Some(bytes.as_ref()),
                    AppFontSource::File(_) => owned_file_bytes.as_deref(),
                });
            let meta = if preloaded_bytes.is_none() {
                inspected_bytes
                    .and_then(|bytes| parse_sfnt_metadata(bytes, app_font.face_index).ok())
            } else {
                None
            };
            let cov = inspected_bytes
                .and_then(|bytes| SfntCoverage::from_sfnt(bytes, app_font.face_index).ok());
            (meta, cov)
        };

        if let Some(meta) = parsed_meta {
            merge_sfnt_metadata(&mut app_font, meta);
        }

        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = AppFontId(NEXT_ID.fetch_add(1, Ordering::AcqRel));
        app_font.id = Some(id);

        if let Some(cov) = parsed_cov {
            lock_or_recover(&self.app_font_coverages).insert(id, cov);
        }
        lock_or_recover(&self.app_fonts).push(app_font.clone());
        self.invalidate_resolver_cache();
        Ok(app_font)
    }

    pub(super) fn app_font(&self, id: AppFontId) -> Option<AppFont> {
        lock_or_recover(&self.app_fonts)
            .iter()
            .find(|f| f.id == Some(id))
            .cloned()
    }

    pub(super) fn app_font_has_nominal_glyphs(
        &self,
        app_font: &AppFont,
        text: &str,
    ) -> Result<bool> {
        let Some(id) = app_font.id else {
            return Ok(false);
        };
        let has_non_ignorable = text
            .chars()
            .any(|ch| !crate::is_default_ignorable_for_nominal_coverage(ch));
        if !has_non_ignorable {
            return Ok(false);
        }
        let cov = lock_or_recover(&self.app_font_coverages).get(&id).cloned();
        if let Some(cov) = cov {
            for ch in text.chars() {
                if !cov.has_codepoint(ch)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let bytes = match &app_font.source {
            AppFontSource::Bytes(b) => b.to_vec(),
            AppFontSource::File(p) => {
                fs::read(p).map_err(|e| Error::FontUnavailable(format!("{}: {e}", p.display())))?
            }
        };
        sfnt_has_nominal_glyphs(&bytes, text, app_font.face_index)
    }
}

fn app_font_style_distance(font: &AppFont, query: &FontQuery) -> (u8, u16, u16) {
    let style_penalty = match (font.style, query.style) {
        (Some(a), b) if a == b => 0,
        (Some(crate::FontStyle::Italic), crate::FontStyle::Oblique)
        | (Some(crate::FontStyle::Oblique), crate::FontStyle::Italic) => 1,
        (None, _) => 2,
        _ => 3,
    };
    let weight_diff = font
        .weight
        .map_or(0, |w| w.value().abs_diff(query.weight.value()));
    let stretch_diff = font
        .stretch
        .map_or(0, |s| s.percentage().abs_diff(query.stretch.percentage()));
    (style_penalty, weight_diff, stretch_diff)
}

fn merge_sfnt_metadata(app_font: &mut AppFont, meta: SfntMetadata) {
    if app_font.face_name.is_none() {
        app_font.face_name = meta.face_name;
    }
    if app_font.postscript_name.is_none() {
        app_font.postscript_name = meta.postscript_name;
    }
    if app_font.full_name.is_none() {
        app_font.full_name = meta.full_name;
    }
    if app_font.weight.is_none() {
        app_font.weight = meta.weight;
    }
    if app_font.stretch.is_none() {
        app_font.stretch = meta.stretch;
    }
    if app_font.style.is_none() {
        app_font.style = meta.style;
    }
}
