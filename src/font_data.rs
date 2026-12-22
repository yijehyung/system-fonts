use crate::{Error, Result};
use std::{
    collections::VecDeque,
    fmt,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Validated OpenType variation coordinate, with stable equality for cache keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontVariation {
    tag: [u8; 4],
    bits: u32,
}

impl FontVariation {
    /// Create a validated OpenType variation coordinate.
    ///
    /// Returns [`Error::InvalidOptions`] if `value` is non-finite or `tag` contains
    /// non-printable ASCII bytes outside `0x20..=0x7E`.
    pub fn new(tag: [u8; 4], value: f32) -> Result<Self> {
        if !value.is_finite() || !tag.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
            return Err(Error::InvalidOptions(
                "invalid variation tag or coordinate".into(),
            ));
        }
        Ok(Self {
            tag,
            bits: if value == 0.0 { 0 } else { value.to_bits() },
        })
    }

    /// Coordinate value along this variation axis.
    pub fn value(self) -> f32 {
        f32::from_bits(self.bits)
    }

    /// Four-byte OpenType axis tag (for example `b"wght"`).
    pub fn tag(&self) -> &[u8; 4] {
        &self.tag
    }
}

impl fmt::Display for FontVariation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tag = std::str::from_utf8(&self.tag).unwrap_or("????");
        write!(f, "{tag}={}", self.value())
    }
}

#[derive(Clone)]
enum FontBytesInner {
    Slice(Arc<[u8]>),
    Owner(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

/// Shared owned bytes, a memory mapping, or another thread-safe font owner.
///
/// No platform library type leaks into the common font data interface.
/// [`PartialEq`] compares byte contents (fast-pathing via [`Self::same_storage`]).
#[derive(Clone)]
pub struct FontBytes(FontBytesInner);

impl FontBytes {
    /// Retain the owner's lifetime without copying its font data.
    pub fn from_shared(owner: Arc<dyn AsRef<[u8]> + Send + Sync>) -> Self {
        Self(FontBytesInner::Owner(owner))
    }

    /// Clone the underlying shared owner handle without copying font bytes.
    pub fn shared(&self) -> Arc<dyn AsRef<[u8]> + Send + Sync> {
        match &self.0 {
            FontBytesInner::Slice(slice) => Arc::new(Arc::clone(slice)),
            FontBytesInner::Owner(owner) => Arc::clone(owner),
        }
    }

    /// Fast O(1) storage identity check (pointer and length equality).
    pub fn same_storage(&self, other: &Self) -> bool {
        self.as_ptr() == other.as_ptr() && self.len() == other.len()
    }
}

impl Deref for FontBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            FontBytesInner::Slice(slice) => slice,
            FontBytesInner::Owner(owner) => (**owner).as_ref(),
        }
    }
}

impl AsRef<[u8]> for FontBytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl From<Vec<u8>> for FontBytes {
    fn from(value: Vec<u8>) -> Self {
        Self(FontBytesInner::Slice(Arc::from(value)))
    }
}

impl From<Box<[u8]>> for FontBytes {
    fn from(value: Box<[u8]>) -> Self {
        Self(FontBytesInner::Slice(Arc::from(value)))
    }
}

impl From<Arc<[u8]>> for FontBytes {
    fn from(value: Arc<[u8]>) -> Self {
        Self(FontBytesInner::Slice(value))
    }
}

impl From<&[u8]> for FontBytes {
    fn from(value: &[u8]) -> Self {
        Self(FontBytesInner::Slice(Arc::from(value)))
    }
}

impl PartialEq for FontBytes {
    fn eq(&self, other: &Self) -> bool {
        self.same_storage(other) || self.as_ref() == other.as_ref()
    }
}

impl Eq for FontBytes {}

impl fmt::Debug for FontBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontBytes")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) struct BoundedFileCache {
    entries: VecDeque<(PathBuf, FontBytes)>,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

#[allow(dead_code)]
impl BoundedFileCache {
    pub(crate) const DEFAULT_MAX_ENTRIES: usize = 32;
    pub(crate) const DEFAULT_MAX_BYTES: usize = 128 * 1024 * 1024;

    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(crate) fn get(&mut self, path: &Path) -> Option<FontBytes> {
        let pos = self.entries.iter().position(|(p, _)| p == path)?;
        let entry = self.entries.remove(pos)?;
        let data = entry.1.clone();
        self.entries.push_back(entry);
        Some(data)
    }

    pub(crate) fn insert(&mut self, path: PathBuf, data: FontBytes) {
        let len = data.len();
        if self.max_entries == 0 || len > self.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(p, _)| p == &path) {
            let old = self.entries.remove(pos).unwrap();
            self.bytes = self.bytes.saturating_sub(old.1.len());
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries || self.bytes + len > self.max_bytes)
        {
            let evicted = self.entries.pop_front().unwrap();
            self.bytes = self.bytes.saturating_sub(evicted.1.len());
        }
        self.bytes += len;
        self.entries.push_back((path, data));
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

impl Default for BoundedFileCache {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_ENTRIES, Self::DEFAULT_MAX_BYTES)
    }
}
