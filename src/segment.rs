use crate::{
    sfnt::is_default_ignorable_for_nominal_coverage, Error, FontRun, Result, TextRange, TextScript,
    TextSegment,
};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Split `text` into contiguous strong-script segments on grapheme- and context-safe boundaries.
///
/// Script-neutral characters (spaces, digits, punctuation, combiners) stay attached to the
/// surrounding strong script so shaping context is preserved.
pub fn script_segments(text: &str) -> Result<Vec<TextSegment>> {
    if text.is_empty() {
        return Err(Error::EmptyInput);
    }

    let mut segments = Vec::new();
    let mut segment_start = 0usize;
    let mut segment_utf16_start = 0u32;
    let mut current_utf16 = 0u32;
    let mut segment_script: Option<TextScript> = None;

    for (utf8_index, ch) in text.char_indices() {
        let script = classify_text_script(ch);
        if script != TextScript::Common {
            match segment_script {
                None => segment_script = Some(script),
                Some(current)
                    if current != script && is_browser_safe_chunk_boundary(text, utf8_index) =>
                {
                    segments.push(TextSegment {
                        range: TextRange::new(
                            segment_start..utf8_index,
                            segment_utf16_start..current_utf16,
                        ),
                        script: current,
                    });
                    segment_start = utf8_index;
                    segment_utf16_start = current_utf16;
                    segment_script = Some(script);
                }
                Some(_) => {}
            }
        }
        current_utf16 += ch.len_utf16() as u32;
    }

    segments.push(TextSegment {
        range: TextRange::new(
            segment_start..text.len(),
            segment_utf16_start..current_utf16,
        ),
        script: segment_script.unwrap_or(TextScript::Common),
    });

    Ok(segments)
}

/// Bidirectional UTF-8 byte / UTF-16 code unit index for one immutable text snapshot.
///
/// Lookups use binary search over sparse checkpoints and a short local scan.
/// Ranges must end on Unicode scalar boundaries. Use grapheme segmentation
/// separately for user-visible cursor movement.
///
/// ```
/// use system_fonts::TextIndex;
/// let index = TextIndex::new("A🎹한")?;
/// assert_eq!(index.range_from_utf16(1..3)?.utf8, 1..5);
/// assert!(index.range_from_utf16(1..2).is_err()); // split surrogate pair
/// # Ok::<(), system_fonts::Error>(())
/// ```
#[derive(Debug)]
pub struct TextIndex<'a> {
    text: &'a str,
    /// `(utf8_byte_offset, utf16_code_unit_offset)` sampled roughly every `STRIDE` bytes.
    checkpoints: Vec<(usize, u32)>,
}

impl<'a> TextIndex<'a> {
    const STRIDE: usize = 256;

    /// Index `text`. Returns an error if its UTF-16 length exceeds `u32::MAX`.
    pub fn new(text: &'a str) -> Result<Self> {
        let mut checkpoints = Vec::with_capacity(text.len() / Self::STRIDE + 1);
        checkpoints.push((0, 0));
        if text.len() > Self::STRIDE {
            let mut next_mark = Self::STRIDE;
            let mut utf16 = 0u32;
            for (idx, ch) in text.char_indices() {
                if idx >= next_mark {
                    checkpoints.push((idx, utf16));
                    next_mark = idx + Self::STRIDE;
                }
                utf16 = utf16.checked_add(ch.len_utf16() as u32).ok_or_else(|| {
                    Error::InvalidOptions("text exceeds UTF-16 offset limit".into())
                })?;
            }
        }
        Ok(Self { text, checkpoints })
    }

    /// Convert a byte range, rejecting reversed, out-of-bounds and split UTF-8 ranges.
    /// Empty ranges are valid caret positions.
    pub fn range_from_utf8(&self, range: Range<usize>) -> Result<TextRange> {
        if self.text.get(range.clone()).is_none() {
            return Err(Error::InvalidOptions("invalid UTF-8 text range".into()));
        }
        Ok(self.text_range(range))
    }

    /// Convert a UTF-16 range. Rejects reversed ranges, out-of-bounds offsets and
    /// offsets between a surrogate pair. Empty ranges are valid caret positions.
    pub fn range_from_utf16(&self, range: Range<u32>) -> Result<TextRange> {
        if range.start <= range.end {
            if let (Some(start), Some(end)) =
                (self.utf8_offset(range.start), self.utf8_offset(range.end))
            {
                return Ok(TextRange::new(start..end, range));
            }
        }
        Err(Error::InvalidOptions("invalid UTF-16 text range".into()))
    }

    fn utf8_offset(&self, offset: u32) -> Option<usize> {
        let pos = self
            .checkpoints
            .partition_point(|&(_, units)| units <= offset);
        let (mut byte, mut units) = self.checkpoints[pos - 1];
        for ch in self.text[byte..].chars() {
            if units >= offset {
                break;
            }
            byte += ch.len_utf8();
            units += ch.len_utf16() as u32;
        }
        (units == offset).then_some(byte)
    }

    fn utf16_offset(&self, utf8_offset: usize) -> u32 {
        let pos = self
            .checkpoints
            .partition_point(|&(byte_off, _)| byte_off <= utf8_offset)
            .saturating_sub(1);
        let (base_u8, base_u16) = self.checkpoints[pos];
        base_u16 + self.text[base_u8..utf8_offset].encode_utf16().count() as u32
    }

    pub(crate) fn text_range(&self, utf8: Range<usize>) -> TextRange {
        let start_u16 = self.utf16_offset(utf8.start);
        let end_u16 = if utf8.end - utf8.start <= Self::STRIDE {
            start_u16 + self.text[utf8.clone()].encode_utf16().count() as u32
        } else {
            self.utf16_offset(utf8.end)
        };
        TextRange::new(utf8, start_u16..end_u16)
    }
}

pub(crate) fn validate_cluster(cluster: &str) -> Result<()> {
    if cluster.is_empty() {
        return Err(Error::EmptyInput);
    }
    if cluster.graphemes(true).count() != 1 {
        return Err(Error::InvalidOptions(
            "expected exactly one Unicode grapheme cluster".into(),
        ));
    }
    Ok(())
}

pub(crate) fn coalesce_runs(mut runs: Vec<FontRun>) -> Vec<FontRun> {
    runs.sort_by_key(|run| run.range.utf8.start);
    let mut coalesced: Vec<FontRun> = Vec::with_capacity(runs.len());
    for run in runs {
        if let Some(last) = coalesced.last_mut() {
            if last.range.utf8.end == run.range.utf8.start
                && last.range.utf16.end == run.range.utf16.start
                && last.face.same_face(&run.face)
                && (last.scale - run.scale).abs() <= f32::EPSILON
                && last.origin == run.origin
            {
                last.range.utf8.end = run.range.utf8.end;
                last.range.utf16.end = run.range.utf16.end;
                if last.face.data.is_none() && run.face.data.is_some() {
                    last.face.data = run.face.data;
                }
                continue;
            }
        }
        coalesced.push(run);
    }
    coalesced
}

pub(crate) fn rebase_range(range: &TextRange, base: &TextRange) -> TextRange {
    TextRange::new(
        (base.utf8.start + range.utf8.start)..(base.utf8.start + range.utf8.end),
        (base.utf16.start + range.utf16.start)..(base.utf16.start + range.utf16.end),
    )
}

pub(crate) fn rebase_run(mut run: FontRun, base: &TextRange) -> FontRun {
    run.range = rebase_range(&run.range, base);
    run
}

fn classify_text_script(ch: char) -> TextScript {
    if is_script_common(ch) {
        return TextScript::Common;
    }
    if matches!(ch, '\u{1F000}'..='\u{1FAFF}' | '\u{2600}'..='\u{27BF}') {
        return TextScript::Emoji;
    }
    match ch {
        '\u{0041}'..='\u{005A}'
        | '\u{0061}'..='\u{007A}'
        | '\u{00C0}'..='\u{024F}'
        | '\u{1E00}'..='\u{1EFF}' => TextScript::Latin,
        '\u{1100}'..='\u{11FF}'
        | '\u{3130}'..='\u{318F}'
        | '\u{A960}'..='\u{A97F}'
        | '\u{AC00}'..='\u{D7AF}'
        | '\u{D7B0}'..='\u{D7FF}' => TextScript::Hangul,
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{2A6DF}'
        | '\u{2A700}'..='\u{2B73F}'
        | '\u{2B740}'..='\u{2B81F}'
        | '\u{2B820}'..='\u{2CEAF}'
        | '\u{2CEB0}'..='\u{2EBEF}'
        | '\u{30000}'..='\u{3134F}' => TextScript::Han,
        '\u{3040}'..='\u{309F}' | '\u{1B001}'..='\u{1B11F}' => TextScript::Hiragana,
        '\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF66}'..='\u{FF9F}' => {
            TextScript::Katakana
        }
        '\u{0590}'..='\u{05FF}' | '\u{FB1D}'..='\u{FB4F}' => TextScript::Hebrew,
        '\u{0600}'..='\u{06FF}'
        | '\u{0750}'..='\u{077F}'
        | '\u{08A0}'..='\u{08FF}'
        | '\u{FB50}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
        | '\u{10E60}'..='\u{10E7F}'
        | '\u{1EE00}'..='\u{1EEFF}' => TextScript::Arabic,
        '\u{0900}'..='\u{097F}' | '\u{A8E0}'..='\u{A8FF}' | '\u{11B00}'..='\u{11B5F}' => {
            TextScript::Devanagari
        }
        '\u{0E00}'..='\u{0E7F}' => TextScript::Thai,
        _ => TextScript::Other,
    }
}

fn is_script_common(ch: char) -> bool {
    ch.is_ascii_whitespace()
        || ch.is_ascii_digit()
        || ch.is_ascii_punctuation()
        || ch.is_whitespace()
        || matches!(
            ch,
            '\u{200C}'
                | '\u{200D}'
                | '\u{20E3}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{E0100}'..='\u{E01EF}'
                | '\u{1F3FB}'..='\u{1F3FF}'
                | '\u{E0020}'..='\u{E007F}'
                | '\u{0300}'..='\u{036F}'
                | '\u{064B}'..='\u{065F}'
                | '\u{0670}'
                | '\u{00A0}'
                | '\u{202F}'
                | '\u{2000}'..='\u{200A}'
                | '\u{2010}'..='\u{2027}'
                | '\u{2030}'..='\u{205E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3000}'..='\u{303F}'
                | '\u{FE10}'..='\u{FE1F}'
                | '\u{FE30}'..='\u{FE6F}'
                | '\u{FF00}'..='\u{FF65}'
        )
        || is_default_ignorable_for_nominal_coverage(ch)
}

fn is_browser_safe_chunk_boundary(text: &str, boundary: usize) -> bool {
    if boundary == 0 || boundary == text.len() {
        return true;
    }
    if !text.is_char_boundary(boundary) {
        return false;
    }
    let mut cursor = unicode_segmentation::GraphemeCursor::new(boundary, text.len(), true);
    cursor.is_boundary(text, 0).unwrap_or(false) && is_context_safe_boundary(text, boundary)
}

fn is_context_safe_boundary(text: &str, boundary: usize) -> bool {
    if boundary == 0 || boundary == text.len() {
        return true;
    }
    let prev = text[..boundary].chars().next_back().unwrap();
    let next = text[boundary..].chars().next().unwrap();
    !(matches!(prev, '\u{200C}' | '\u{200D}' | '\u{202F}')
        || matches!(next, '\u{200C}' | '\u{200D}' | '\u{202F}'))
}
