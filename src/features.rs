use crate::{Error, Result};

/// OpenType settings for an entire span. Unset tags use the shaper's defaults.
/// Tags are sorted, with the last value winning, so the set is a stable cache key.
#[derive(Debug, Clone, Default, Hash, PartialEq, Eq)]
pub struct FontFeatures(Vec<([u8; 4], u32)>);

impl FontFeatures {
    /// Start with the shaper's defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a four-byte printable ASCII tag. An explicit zero disables a feature.
    pub fn feature(self, tag: [u8; 4], value: u32) -> Result<Self> {
        if !tag.iter().all(|b| (b' '..=b'~').contains(b)) {
            return Err(Error::InvalidOptions(
                "OpenType tags must be printable ASCII".into(),
            ));
        }
        Ok(self.set(tag, value))
    }

    fn set(mut self, tag: [u8; 4], value: u32) -> Self {
        match self.0.binary_search_by_key(&tag, |entry| entry.0) {
            Ok(i) => self.0[i].1 = value,
            Err(i) => self.0.insert(i, (tag, value)),
        }
        self
    }

    /// Request equal-width digits where supported.
    pub fn tabular_numbers(self) -> Self {
        self.set(*b"pnum", 0).set(*b"tnum", 1)
    }

    /// Request proportional digits where supported.
    pub fn proportional_numbers(self) -> Self {
        self.set(*b"tnum", 0).set(*b"pnum", 1)
    }

    /// Request a slashed zero.
    pub fn slashed_zero(self) -> Self {
        self.set(*b"zero", 1)
    }

    /// Enable or disable standard ligatures (liga). Required ligatures are unaffected.
    pub fn ligatures(self, enabled: bool) -> Self {
        self.set(*b"liga", enabled as u32)
    }

    /// Enable or disable pair kerning.
    pub fn kerning(self, enabled: bool) -> Self {
        self.set(*b"kern", enabled as u32)
    }

    /// Explicit tag/value pairs in ascending tag order.
    pub fn as_slice(&self) -> &[([u8; 4], u32)] {
        &self.0
    }

    /// Whether no feature overrides were requested.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(feature = "shaping")]
    pub(crate) fn compile(&self) -> Vec<harfrust::Feature> {
        self.0
            .iter()
            .map(|(tag, value)| harfrust::Feature::new(harfrust::Tag::new(tag), *value, ..))
            .collect()
    }
}
