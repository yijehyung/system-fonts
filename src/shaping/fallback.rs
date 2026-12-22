use super::{parse_shaping_locale, ShapeOptions, ShapedRun, ShapingReport};
use crate::{
    script_segments, FontFace, FontFaceKey, FontOrigin, FontQuery, Result, SystemFonts, TextIndex,
};
use std::{
    collections::{HashSet, VecDeque},
    ops::Range,
};
use unicode_segmentation::UnicodeSegmentation;

struct Pending {
    range: Range<usize>,
    preferred: Option<(FontFace, FontOrigin)>,
    tried: HashSet<FontFaceKey>,
}

pub(super) fn shape(
    fonts: &SystemFonts,
    full_text: &str,
    range: Range<usize>,
    query: &FontQuery,
    options: ShapeOptions,
) -> Result<Vec<ShapedRun>> {
    let ShapeOptions {
        features,
        forbid_missing_glyphs,
        require_ligature,
    } = options;
    let features = features.compile();
    let locale = query.locales.first().map(|s| s.as_str());
    let _ = parse_shaping_locale(locale)?;
    let utf16_index = TextIndex::new(full_text)?;
    let slice = &full_text[range.clone()];
    let segments = script_segments(slice)?;

    let mut completed = Vec::new();
    let mut queue = VecDeque::new();
    for segment in segments {
        let start = range.start + segment.range.utf8.start;
        let end = range.start + segment.range.utf8.end;
        for run in fonts.resolve(&full_text[start..end], query)? {
            queue.push_back(Pending {
                range: start + run.range.utf8.start..start + run.range.utf8.end,
                preferred: (run.origin != FontOrigin::Missing).then_some((run.face, run.origin)),
                tried: HashSet::new(),
            });
        }
    }
    'pending: while let Some(mut job) = queue.pop_front() {
        let start = job.range.start;
        let text = &full_text[job.range.clone()];
        let nominal = job.preferred.is_some();
        let alternatives = if nominal {
            Vec::new()
        } else {
            let Some(cluster) = text.graphemes(true).next() else {
                continue;
            };
            fonts.candidates_for_cluster(cluster, query)?
        };
        let fallback = alternatives.into_iter().map(|face| {
            let origin = if face.app_font_id.is_some() {
                FontOrigin::App
            } else {
                FontOrigin::System
            };
            (face, origin)
        });
        for (face, origin) in job.preferred.take().into_iter().chain(fallback) {
            let key = face.key();
            if job.tried.contains(&key) {
                continue;
            }
            let attempt = fonts.load(&face).and_then(|loaded| {
                let report = loaded.shape_run(
                    text,
                    &full_text[..start],
                    &full_text[job.range.end..],
                    locale,
                    &features,
                )?;
                Ok((loaded, report))
            });
            let Ok((loaded, report)) = attempt else {
                job.tried.insert(key);
                continue;
            };
            let (goods, holes) =
                partition_shaping_holes(text, &report, forbid_missing_glyphs, require_ligature);
            if holes.is_empty() {
                completed.push(ShapedRun {
                    range: utf16_index.text_range(job.range),
                    face,
                    loaded,
                    origin,
                    shaping: rebase_shaping_report(report, start),
                });
                continue 'pending;
            }
            if goods.is_empty() {
                job.tried.insert(key);
                continue;
            }
            // Cutting a shaping run can change ligatures. Recheck each shorter span.
            for good in goods {
                queue.push_back(Pending {
                    range: start + good.start..start + good.end,
                    preferred: Some((face.clone(), origin)),
                    tried: job.tried.clone(),
                });
            }
            job.tried.insert(key);
            for hole in holes {
                queue.push_back(Pending {
                    range: start + hole.start..start + hole.end,
                    preferred: None,
                    tried: job.tried.clone(),
                });
            }
            continue 'pending;
        }
        if nominal {
            queue.push_back(job);
        }
    }
    completed.sort_by_key(|run| run.range.utf8.start);
    Ok(completed)
}

fn partition_shaping_holes(
    sub_text: &str,
    report: &ShapingReport,
    forbid_missing_glyphs: bool,
    require_ligature: bool,
) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if (!forbid_missing_glyphs || report.missing_glyphs == 0)
        && (!require_ligature || !sub_text.contains('\u{200d}'))
    {
        return (Vec::new(), Vec::new());
    }
    let graphemes: Vec<Range<usize>> = sub_text
        .grapheme_indices(true)
        .map(|(start, g)| start..start + g.len())
        .collect();
    if graphemes.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut failing = vec![false; graphemes.len()];
    let mut glyph_counts = if require_ligature {
        vec![0usize; graphemes.len()]
    } else {
        Vec::new()
    };

    let find_grapheme = |offset: usize| -> Option<usize> {
        graphemes
            .binary_search_by(|r| {
                if offset < r.start {
                    std::cmp::Ordering::Greater
                } else if offset >= r.end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()
    };

    for glyph in &report.glyphs {
        let offset = glyph.cluster as usize;
        if let Some(i) = find_grapheme(offset) {
            if forbid_missing_glyphs && glyph.glyph_id == 0 {
                failing[i] = true;
            }
            if require_ligature {
                glyph_counts[i] += 1;
            }
        }
    }

    if require_ligature {
        for (i, range) in graphemes.iter().enumerate() {
            let cluster_str = &sub_text[range.clone()];
            if cluster_str.contains('\u{200d}') {
                let non_control_count = cluster_str
                    .chars()
                    .filter(|c| !matches!(*c, '\u{200d}' | '\u{fe0f}'))
                    .count();
                if non_control_count > 1 {
                    let glyph_count = glyph_counts[i];
                    if glyph_count == 0 || glyph_count >= non_control_count {
                        failing[i] = true;
                    }
                }
            }
        }
    }

    let mut goods: Vec<Range<usize>> = Vec::new();
    let mut holes: Vec<Range<usize>> = Vec::new();
    for (range, is_fail) in graphemes.into_iter().zip(failing) {
        let target = if is_fail { &mut holes } else { &mut goods };
        if let Some(last) = target.last_mut() {
            if last.end == range.start {
                last.end = range.end;
                continue;
            }
        }
        target.push(range);
    }

    (goods, holes)
}

fn rebase_shaping_report(mut report: ShapingReport, utf8_offset: usize) -> ShapingReport {
    let offset = u32::try_from(utf8_offset).unwrap_or(u32::MAX);
    for glyph in &mut report.glyphs {
        glyph.cluster = glyph.cluster.saturating_add(offset);
    }
    report
}
