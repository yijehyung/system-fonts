use crate::{Error, FontQuery, FontStretch, FontStyle, FontVariation, FontWeight, Result};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SfntMetadata {
    pub family_name: String,
    pub face_name: Option<String>,
    pub postscript_name: Option<String>,
    pub full_name: Option<String>,
    pub weight: Option<FontWeight>,
    pub stretch: Option<FontStretch>,
    pub style: Option<FontStyle>,
}

#[derive(Debug, Clone)]
pub(crate) struct SfntCoverage {
    cmap: Arc<[u8]>,
    subtable_offset: usize,
}

impl SfntCoverage {
    pub(crate) fn from_sfnt(data: &[u8], face_index: u32) -> Result<Self> {
        let sfnt_offset = sfnt_offset(data, face_index)?;
        let (cmap_offset, cmap_len) = table_range(data, sfnt_offset, b"cmap")?;
        let cmap: Arc<[u8]> = data
            .get(cmap_offset..cmap_offset + cmap_len)
            .ok_or_else(|| Error::FontParse("cmap table range is outside font file".into()))?
            .to_vec()
            .into();
        let subtable_offset = best_cmap_subtable_offset(&cmap)?
            .ok_or_else(|| Error::FontParse("supported cmap subtable was not found".into()))?;

        Ok(Self {
            cmap,
            subtable_offset,
        })
    }

    pub(crate) fn has_codepoint(&self, ch: char) -> Result<bool> {
        if is_default_ignorable_for_nominal_coverage(ch) {
            return Ok(true);
        }
        cmap_subtable_has_codepoint(&self.cmap, self.subtable_offset, u32::from(ch))
    }
}

pub(crate) fn parse_sfnt_metadata(data: &[u8], face_index: u32) -> Result<SfntMetadata> {
    let sfnt_offset = sfnt_offset(data, face_index)?;
    let (name_offset, name_len) = table_range(data, sfnt_offset, b"name")?;
    let name_table = data
        .get(name_offset..name_offset + name_len)
        .ok_or_else(|| Error::FontParse("name table range is outside font file".into()))?;

    let mut metadata = parse_name_table_metadata(name_table)?;

    if let Ok((os2_offset, os2_len)) = table_range(data, sfnt_offset, b"OS/2") {
        if let Some(os2) = data.get(os2_offset..os2_offset + os2_len) {
            apply_os2_metadata(os2, &mut metadata)?;
        }
    }

    if metadata.style.is_none() {
        metadata.style = metadata
            .face_name
            .as_deref()
            .and_then(infer_style_from_name)
            .or(Some(FontStyle::Normal));
    }

    Ok(metadata)
}

pub(crate) fn sfnt_has_nominal_glyphs(data: &[u8], text: &str, face_index: u32) -> Result<bool> {
    let mut non_ignorables = text
        .chars()
        .filter(|&ch| !is_default_ignorable_for_nominal_coverage(ch));
    let Some(first) = non_ignorables.next() else {
        return Ok(false);
    };
    let sfnt_offset = sfnt_offset(data, face_index)?;
    let (cmap_offset, cmap_len) = table_range(data, sfnt_offset, b"cmap")?;
    let cmap = data
        .get(cmap_offset..cmap_offset + cmap_len)
        .ok_or_else(|| Error::FontParse("cmap table range is outside font file".into()))?;
    let Some(subtable_offset) = best_cmap_subtable_offset(cmap)? else {
        return Ok(false);
    };
    if !cmap_subtable_has_codepoint(cmap, subtable_offset, u32::from(first))? {
        return Ok(false);
    }
    for ch in non_ignorables {
        if !cmap_subtable_has_codepoint(cmap, subtable_offset, u32::from(ch))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The flag indicates a `wght` axis even when its default value needs no override.
#[cfg_attr(
    not(all(
        any(target_os = "macos", target_os = "ios", target_os = "linux"),
        feature = "resolver"
    )),
    allow(dead_code)
)]
pub(crate) fn sfnt_fvar_variations(
    data: &[u8],
    face_index: u32,
    query: &FontQuery,
) -> (Vec<FontVariation>, bool) {
    let Ok(offset) = sfnt_offset(data, face_index) else {
        return (Vec::new(), false);
    };
    let Ok((fvar_offset, fvar_len)) = table_range(data, offset, b"fvar") else {
        return (Vec::new(), false);
    };
    let Some(fvar) = data.get(fvar_offset..fvar_offset + fvar_len) else {
        return (Vec::new(), false);
    };
    if fvar.len() < 16 {
        return (Vec::new(), false);
    }
    let axes_offset = u16::from_be_bytes([fvar[4], fvar[5]]) as usize;
    let axis_count = u16::from_be_bytes([fvar[8], fvar[9]]) as usize;
    let axis_size = u16::from_be_bytes([fvar[10], fvar[11]]) as usize;
    if axis_size < 20 {
        return (Vec::new(), false);
    }
    let mut variations = Vec::new();
    let mut has_wght = false;
    for i in 0..axis_count {
        let Some(start) = axes_offset.checked_add(i.saturating_mul(axis_size)) else {
            break;
        };
        let Some(rec) = fvar.get(start..start + 20) else {
            break;
        };
        let tag = [rec[0], rec[1], rec[2], rec[3]];
        let min_val = i32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]) as f32 / 65536.0;
        let def_val = i32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]) as f32 / 65536.0;
        let max_val = i32::from_be_bytes([rec[12], rec[13], rec[14], rec[15]]) as f32 / 65536.0;
        if min_val > max_val {
            continue;
        }
        if tag == *b"wght" {
            has_wght = true;
            let target = (query.weight.value() as f32).clamp(min_val, max_val);
            if (target - def_val).abs() > 0.5 {
                if let Ok(var) = FontVariation::new(tag, target) {
                    variations.push(var);
                }
            }
        } else if tag == *b"wdth" {
            let target = (query.stretch.percentage() as f32).clamp(min_val, max_val);
            if (target - def_val).abs() > 0.5 {
                if let Ok(var) = FontVariation::new(tag, target) {
                    variations.push(var);
                }
            }
        }
    }
    (variations, has_wght)
}

pub(crate) fn is_default_ignorable_for_nominal_coverage(ch: char) -> bool {
    matches!(
        ch,
        '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}'
    )
}

fn sfnt_offset(data: &[u8], face_index: u32) -> Result<usize> {
    if data.len() < 12 {
        return Err(Error::FontParse("font file is too small".into()));
    }
    if data.get(0..4) == Some(b"ttcf") {
        let font_count = read_u32(data, 8)? as usize;
        if font_count == 0 {
            return Err(Error::FontParse("TTC contains no fonts".into()));
        }
        let face_index = face_index as usize;
        if face_index >= font_count {
            return Err(Error::FontParse(format!(
                "TTC face index {face_index} is out of range for {font_count} faces"
            )));
        }
        let entry_offset = face_index
            .checked_mul(4)
            .and_then(|bytes| bytes.checked_add(12))
            .ok_or_else(|| Error::FontParse("TTC face offset calculation overflow".into()))?;
        let offset = read_u32(data, entry_offset)? as usize;
        if offset < data.len() {
            return Ok(offset);
        }
        return Err(Error::FontParse(
            "TTC face offset is outside font file".into(),
        ));
    }
    if face_index != 0 {
        return Err(Error::FontParse(format!(
            "SFNT face index {face_index} is invalid for a single-face font"
        )));
    }
    Ok(0)
}

fn table_range(data: &[u8], sfnt_offset: usize, tag: &[u8; 4]) -> Result<(usize, usize)> {
    let num_tables_off = sfnt_offset
        .checked_add(4)
        .ok_or_else(|| Error::FontParse("SFNT header offset overflow".into()))?;
    let num_tables = read_u16(data, num_tables_off)? as usize;
    let records_offset = sfnt_offset
        .checked_add(12)
        .ok_or_else(|| Error::FontParse("SFNT table directory offset overflow".into()))?;
    for index in 0..num_tables {
        let record_offset = index
            .checked_mul(16)
            .and_then(|bytes| records_offset.checked_add(bytes))
            .ok_or_else(|| Error::FontParse("table record offset overflow".into()))?;
        let record_tag_end = record_offset
            .checked_add(4)
            .ok_or_else(|| Error::FontParse("table record offset overflow".into()))?;
        let record_tag = data
            .get(record_offset..record_tag_end)
            .ok_or_else(|| Error::FontParse("table record is outside font file".into()))?;
        if record_tag != tag {
            continue;
        }
        let offset = read_u32(data, record_offset + 8)? as usize;
        let len = read_u32(data, record_offset + 12)? as usize;
        if offset.checked_add(len).is_some_and(|end| end <= data.len()) {
            return Ok((offset, len));
        }
        return Err(Error::FontParse("table range is outside font file".into()));
    }
    Err(Error::FontParse(format!(
        "required table {:?} was not found",
        String::from_utf8_lossy(tag)
    )))
}

fn parse_name_table_metadata(name_table: &[u8]) -> Result<SfntMetadata> {
    if name_table.len() < 6 {
        return Err(Error::FontParse("name table is too small".into()));
    }
    let count = read_u16(name_table, 2)? as usize;
    let string_offset = read_u16(name_table, 4)? as usize;
    let strings = name_table
        .get(string_offset..)
        .ok_or_else(|| Error::FontParse("name string storage is outside name table".into()))?;

    let mut family: Option<(u8, String)> = None;
    let mut face: Option<(u8, String)> = None;
    let mut full: Option<(u8, String)> = None;
    let mut postscript: Option<(u8, String)> = None;

    for index in 0..count {
        let record_offset = 6 + index * 12;
        let platform_id = read_u16(name_table, record_offset)?;
        let encoding_id = read_u16(name_table, record_offset + 2)?;
        let language_id = read_u16(name_table, record_offset + 4)?;
        let name_id = read_u16(name_table, record_offset + 6)?;
        let len = read_u16(name_table, record_offset + 8)? as usize;
        let offset = read_u16(name_table, record_offset + 10)? as usize;

        if !matches!(name_id, 1 | 2 | 4 | 6 | 16 | 17) {
            continue;
        }
        let Some(bytes) = strings.get(offset..offset + len) else {
            continue;
        };
        let Some(name) = decode_name_record(platform_id, encoding_id, bytes) else {
            continue;
        };
        let name = name.trim_matches(char::from(0)).trim().to_owned();
        if name.is_empty() {
            continue;
        }
        let score = name_record_score(name_id, platform_id, language_id);
        match name_id {
            1 | 16 => update_name_candidate(&mut family, score, name),
            2 | 17 => update_name_candidate(&mut face, score, name),
            4 => update_name_candidate(&mut full, score, name),
            6 => update_name_candidate(&mut postscript, score, name),
            _ => {}
        }
    }

    let family_name = family
        .map(|(_, name)| name)
        .ok_or_else(|| Error::FontParse("font family name was not found".into()))?;

    Ok(SfntMetadata {
        family_name,
        face_name: face.map(|(_, name)| name),
        postscript_name: postscript.map(|(_, name)| name),
        full_name: full.map(|(_, name)| name),
        ..SfntMetadata::default()
    })
}

fn update_name_candidate(candidate: &mut Option<(u8, String)>, score: u8, name: String) {
    if candidate
        .as_ref()
        .is_none_or(|(best_score, _)| score > *best_score)
    {
        *candidate = Some((score, name));
    }
}

fn apply_os2_metadata(os2: &[u8], metadata: &mut SfntMetadata) -> Result<()> {
    if os2.len() < 64 {
        return Ok(());
    }
    let weight = read_u16(os2, 4)?;
    let width = read_u16(os2, 6)?;
    let selection = read_u16(os2, 62)?;

    metadata.weight = Some(FontWeight::clamped(weight));
    metadata.stretch = os2_width_class_to_stretch(width);
    metadata.style = if selection & 0x0200 != 0 {
        Some(FontStyle::Oblique)
    } else if selection & 0x0001 != 0 {
        Some(FontStyle::Italic)
    } else {
        None
    };
    Ok(())
}

fn os2_width_class_to_stretch(width: u16) -> Option<FontStretch> {
    let percentage = match width {
        1 => 50,
        2 => 62,
        3 => 75,
        4 => 87,
        5 => 100,
        6 => 112,
        7 => 125,
        8 => 150,
        9 => 200,
        _ => return None,
    };
    Some(FontStretch::clamped(percentage))
}

fn infer_style_from_name(name: &str) -> Option<FontStyle> {
    let lowercase = name.to_ascii_lowercase();
    if lowercase.contains("italic") {
        Some(FontStyle::Italic)
    } else if lowercase.contains("oblique") {
        Some(FontStyle::Oblique)
    } else if lowercase.contains("regular") || lowercase.contains("normal") {
        Some(FontStyle::Normal)
    } else {
        None
    }
}

fn best_cmap_subtable_offset(cmap: &[u8]) -> Result<Option<usize>> {
    if cmap.len() < 4 {
        return Err(Error::FontParse("cmap table is too small".into()));
    }
    let num_tables = read_u16(cmap, 2)? as usize;
    let mut best: Option<(u8, usize)> = None;
    for index in 0..num_tables {
        let record_offset = 4 + index * 8;
        let platform_id = read_u16(cmap, record_offset)?;
        let encoding_id = read_u16(cmap, record_offset + 2)?;
        let subtable_offset = read_u32(cmap, record_offset + 4)? as usize;
        let Some(subtable) = cmap.get(subtable_offset..) else {
            continue;
        };
        if subtable.len() < 2 {
            continue;
        }
        let format = read_u16(subtable, 0)?;
        let score = match (platform_id, encoding_id, format) {
            (3, 10, 12) => 60,
            (0, _, 12) => 50,
            (3, 1, 4) => 40,
            (0, _, 4) => 30,
            (3, 0, 4) => 20,
            _ => 0,
        };
        if score == 0 {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, subtable_offset));
        }
    }
    Ok(best.map(|(_, subtable_offset)| subtable_offset))
}

fn cmap_subtable_has_codepoint(
    cmap: &[u8],
    subtable_offset: usize,
    codepoint: u32,
) -> Result<bool> {
    let subtable = &cmap[subtable_offset..];
    match read_u16(subtable, 0)? {
        4 => cmap_format4_has_codepoint(subtable, codepoint),
        12 => cmap_format12_has_codepoint(subtable, codepoint),
        _ => Ok(false),
    }
}

fn cmap_format4_has_codepoint(subtable: &[u8], codepoint: u32) -> Result<bool> {
    if codepoint > 0xFFFF {
        return Ok(false);
    }
    let length = read_u16(subtable, 2)? as usize;
    let subtable = subtable
        .get(..length)
        .ok_or_else(|| Error::FontParse("cmap format 4 length is outside table".into()))?;
    let seg_count = read_u16(subtable, 6)? as usize / 2;
    let seg_bytes = seg_count
        .checked_mul(2)
        .ok_or_else(|| Error::FontParse("cmap format 4 segment count overflow".into()))?;
    let end_codes_offset = 14usize;
    let start_codes_offset = end_codes_offset
        .checked_add(seg_bytes)
        .and_then(|v| v.checked_add(2))
        .ok_or_else(|| Error::FontParse("cmap format 4 offset overflow".into()))?;
    let id_deltas_offset = start_codes_offset
        .checked_add(seg_bytes)
        .ok_or_else(|| Error::FontParse("cmap format 4 offset overflow".into()))?;
    let id_range_offsets_offset = id_deltas_offset
        .checked_add(seg_bytes)
        .ok_or_else(|| Error::FontParse("cmap format 4 offset overflow".into()))?;
    let cp = codepoint as u16;

    for index in 0..seg_count {
        let delta_bytes = index * 2;
        let end_code = read_u16(subtable, end_codes_offset + delta_bytes)?;
        let start_code = read_u16(subtable, start_codes_offset + delta_bytes)?;
        if cp < start_code || cp > end_code {
            continue;
        }
        let id_delta = read_u16(subtable, id_deltas_offset + delta_bytes)?;
        let id_range_offset_pos = id_range_offsets_offset + delta_bytes;
        let id_range_offset = read_u16(subtable, id_range_offset_pos)?;
        let glyph = if id_range_offset == 0 {
            cp.wrapping_add(id_delta)
        } else {
            let glyph_offset = id_range_offset_pos
                .checked_add(id_range_offset as usize)
                .and_then(|v| v.checked_add((cp - start_code) as usize * 2))
                .ok_or_else(|| Error::FontParse("cmap format 4 glyph offset overflow".into()))?;
            let raw_glyph = read_u16(subtable, glyph_offset)?;
            if raw_glyph == 0 {
                0
            } else {
                raw_glyph.wrapping_add(id_delta)
            }
        };
        return Ok(glyph != 0);
    }
    Ok(false)
}

fn cmap_format12_has_codepoint(subtable: &[u8], codepoint: u32) -> Result<bool> {
    if read_u16(subtable, 0)? != 12 {
        return Ok(false);
    }
    let length = read_u32(subtable, 4)? as usize;
    let subtable = subtable
        .get(..length)
        .ok_or_else(|| Error::FontParse("cmap format 12 length is outside table".into()))?;
    let group_count = read_u32(subtable, 12)? as usize;
    for index in 0..group_count {
        let group_offset = index
            .checked_mul(12)
            .and_then(|v| v.checked_add(16))
            .ok_or_else(|| Error::FontParse("cmap format 12 group offset overflow".into()))?;
        let start = read_u32(subtable, group_offset)?;
        let end = read_u32(subtable, group_offset + 4)?;
        let start_glyph = read_u32(subtable, group_offset + 8)?;
        if (start..=end).contains(&codepoint) {
            let glyph = start_glyph
                .checked_add(codepoint - start)
                .ok_or_else(|| Error::FontParse("cmap format 12 glyph id overflow".into()))?;
            return Ok(glyph != 0);
        }
    }
    Ok(false)
}

fn name_record_score(name_id: u16, platform_id: u16, language_id: u16) -> u8 {
    let mut score = 0;
    if name_id == 16 || name_id == 17 {
        score += 4;
    }
    if platform_id == 3 {
        score += 3;
    }
    if language_id == 0x0409 || language_id == 0 {
        score += 2;
    }
    score
}

fn decode_name_record(platform_id: u16, encoding_id: u16, bytes: &[u8]) -> Option<String> {
    if platform_id == 3 || platform_id == 0 {
        if bytes.len() & 1 != 0 {
            return None;
        }
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    if platform_id == 1 && encoding_id == 0 {
        return Some(bytes.iter().map(|&b| char::from(b)).collect());
    }
    None
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| Error::FontParse("u16 offset overflow".into()))?;
    let bytes = data
        .get(offset..end)
        .ok_or_else(|| Error::FontParse("unexpected EOF reading u16".into()))?;
    Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::FontParse("u32 offset overflow".into()))?;
    let bytes = data
        .get(offset..end)
        .ok_or_else(|| Error::FontParse("unexpected EOF reading u32".into()))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os2_oblique_bit_takes_precedence_and_normal_defers_to_name() {
        let mut os2 = vec![0u8; 64];
        os2[4..6].copy_from_slice(&400u16.to_be_bytes());
        os2[6..8].copy_from_slice(&5u16.to_be_bytes());
        os2[62..64].copy_from_slice(&0x0200u16.to_be_bytes());
        let mut meta = SfntMetadata::default();
        apply_os2_metadata(&os2, &mut meta).unwrap();
        assert_eq!(meta.style, Some(FontStyle::Oblique));

        os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes());
        let mut meta2 = SfntMetadata::default();
        apply_os2_metadata(&os2, &mut meta2).unwrap();
        assert_eq!(meta2.style, None);
    }

    #[test]
    fn cmap_format4_adds_id_delta_when_id_range_offset_is_nonzero() {
        let mut sub = Vec::new();
        sub.extend_from_slice(&4u16.to_be_bytes());
        sub.extend_from_slice(&34u16.to_be_bytes());
        sub.extend_from_slice(&0u16.to_be_bytes());
        sub.extend_from_slice(&4u16.to_be_bytes());
        sub.extend_from_slice(&4u16.to_be_bytes());
        sub.extend_from_slice(&1u16.to_be_bytes());
        sub.extend_from_slice(&0u16.to_be_bytes());
        sub.extend_from_slice(&65u16.to_be_bytes());
        sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
        sub.extend_from_slice(&0u16.to_be_bytes());
        sub.extend_from_slice(&65u16.to_be_bytes());
        sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
        sub.extend_from_slice(&65531u16.to_be_bytes());
        sub.extend_from_slice(&1u16.to_be_bytes());
        sub.extend_from_slice(&4u16.to_be_bytes());
        sub.extend_from_slice(&0u16.to_be_bytes());
        sub.extend_from_slice(&5u16.to_be_bytes());
        assert_eq!(sub.len(), 34);
        assert!(!cmap_format4_has_codepoint(&sub, 65).unwrap());

        sub[32..34].copy_from_slice(&6u16.to_be_bytes());
        assert!(cmap_format4_has_codepoint(&sub, 65).unwrap());
    }

    #[test]
    fn cmap_format12_rejects_glyph_overflow_without_panicking() {
        let mut sub = Vec::new();
        sub.extend_from_slice(&12u16.to_be_bytes());
        sub.extend_from_slice(&0u16.to_be_bytes());
        sub.extend_from_slice(&28u32.to_be_bytes());
        sub.extend_from_slice(&0u32.to_be_bytes());
        sub.extend_from_slice(&1u32.to_be_bytes());
        sub.extend_from_slice(&0x1F600u32.to_be_bytes());
        sub.extend_from_slice(&0x1F605u32.to_be_bytes());
        sub.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(cmap_format12_has_codepoint(&sub, 0x1F601).is_err());
    }

    #[test]
    fn ignores_reversed_variation_bounds() {
        let mut font = [0u8; 64];
        font[4..6].copy_from_slice(&1u16.to_be_bytes());
        font[12..16].copy_from_slice(b"fvar");
        font[20..24].copy_from_slice(&28u32.to_be_bytes());
        font[24..28].copy_from_slice(&36u32.to_be_bytes());
        let fvar = &mut font[28..];
        fvar[4..6].copy_from_slice(&16u16.to_be_bytes());
        fvar[8..10].copy_from_slice(&1u16.to_be_bytes());
        fvar[10..12].copy_from_slice(&20u16.to_be_bytes());
        fvar[16..20].copy_from_slice(b"wght");
        fvar[20..24].copy_from_slice(&(700i32 << 16).to_be_bytes());
        fvar[28..32].copy_from_slice(&(400i32 << 16).to_be_bytes());
        assert_eq!(
            sfnt_fvar_variations(&font, 0, &FontQuery::new()),
            (vec![], false)
        );
        font[48..52].copy_from_slice(&(100i32 << 16).to_be_bytes());
        assert!(sfnt_fvar_variations(&font, 0, &FontQuery::new()).1);
    }

    #[test]
    fn malformed_ttc_large_face_index_errors_without_overflow() {
        let mut ttc = Vec::new();
        ttc.extend_from_slice(b"ttcf");
        ttc.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        ttc.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(sfnt_offset(&ttc, 0x4000_0000).is_err());
    }
}
