use super::SystemFonts;
use crate::{
    lock_or_recover, read_or_recover, write_or_recover, CacheOptions, CacheStats, Error, FontQuery,
    FontRun, Result,
};
use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

impl SystemFonts {
    /// Return the current [`CacheOptions`].
    pub fn cache_options(&self) -> CacheOptions {
        *lock_or_recover(&self.cache_options)
    }

    /// Update [`CacheOptions`], immediately trimming oversized caches in LRU order.
    pub fn set_cache_options(&self, options: CacheOptions) {
        *lock_or_recover(&self.cache_options) = options;
        let evicted = trim_lru_map(
            &mut write_or_recover(&self.cache),
            options.max_resolve_entries,
        );
        self.cache_evictions
            .fetch_add(evicted as u64, Ordering::Relaxed);
    }

    /// Return a snapshot of current cache hits, misses, evictions, entry count, and version.
    pub fn cache_stats(&self) -> CacheStats {
        let entries = read_or_recover(&self.cache).len();
        CacheStats {
            hits: self.cache_hits.load(Ordering::Relaxed),
            misses: self.cache_misses.load(Ordering::Relaxed),
            evictions: self.cache_evictions.load(Ordering::Relaxed),
            entries,
            version: self.cache_version.load(Ordering::Acquire),
        }
    }

    fn next_tick(&self) -> u64 {
        self.cache_tick.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) fn invalidate_resolver_cache(&self) {
        self.cache_version.fetch_add(1, Ordering::AcqRel);
        write_or_recover(&self.cache).clear();
    }

    pub(super) fn resolve_cached(&self, text: &str, query: &FontQuery) -> Result<Arc<[FontRun]>> {
        if text.is_empty() {
            return Err(Error::EmptyInput);
        }
        query.validate()?;
        let version = self.cache_version.load(Ordering::Acquire);
        let lookup = ResolveKeyLookup {
            text,
            query,
            version,
        };
        if let Some(entry) = read_or_recover(&self.cache).get(&lookup as &dyn ResolveKeyView) {
            entry.touch(self.next_tick());
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Arc::clone(&entry.runs));
        }
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
        let runs: Arc<[FontRun]> = self.resolve_uncached(text, query)?.into();
        let max_entries = self.cache_options().max_resolve_entries;
        if max_entries > 0 {
            let key = ResolveCacheKey {
                text: text.to_owned(),
                query: query.clone(),
                version,
            };
            let tick = self.next_tick();
            let mut cache = write_or_recover(&self.cache);
            if self.cache_version.load(Ordering::Acquire) == version {
                let evictions =
                    insert_lru_cache_entry(&mut cache, key, Arc::clone(&runs), tick, max_entries);
                self.cache_evictions
                    .fetch_add(evictions as u64, Ordering::Relaxed);
            }
        }
        Ok(runs)
    }
}

trait ResolveKeyView {
    fn text_ref(&self) -> &str;
    fn query_ref(&self) -> &FontQuery;
    fn version(&self) -> u64;
}

impl Hash for dyn ResolveKeyView + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text_ref().hash(state);
        self.query_ref().hash(state);
        self.version().hash(state);
    }
}

impl PartialEq for dyn ResolveKeyView + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.version() == other.version()
            && self.text_ref() == other.text_ref()
            && self.query_ref() == other.query_ref()
    }
}

impl Eq for dyn ResolveKeyView + '_ {}

pub(super) struct ResolveCacheKey {
    text: String,
    query: FontQuery,
    version: u64,
}

impl ResolveKeyView for ResolveCacheKey {
    fn text_ref(&self) -> &str {
        self.text.as_str()
    }
    fn query_ref(&self) -> &FontQuery {
        &self.query
    }
    fn version(&self) -> u64 {
        self.version
    }
}

impl Hash for ResolveCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self as &dyn ResolveKeyView).hash(state);
    }
}

impl PartialEq for ResolveCacheKey {
    fn eq(&self, other: &Self) -> bool {
        (self as &dyn ResolveKeyView) == (other as &dyn ResolveKeyView)
    }
}

impl Eq for ResolveCacheKey {}

impl<'a> Borrow<dyn ResolveKeyView + 'a> for ResolveCacheKey {
    fn borrow(&self) -> &(dyn ResolveKeyView + 'a) {
        self
    }
}

struct ResolveKeyLookup<'a> {
    text: &'a str,
    query: &'a FontQuery,
    version: u64,
}

impl ResolveKeyView for ResolveKeyLookup<'_> {
    fn text_ref(&self) -> &str {
        self.text
    }
    fn query_ref(&self) -> &FontQuery {
        self.query
    }
    fn version(&self) -> u64 {
        self.version
    }
}

pub(super) struct CacheEntry {
    runs: Arc<[FontRun]>,
    last_used: AtomicU64,
}

impl CacheEntry {
    fn new(runs: Arc<[FontRun]>, tick: u64) -> Self {
        Self {
            runs,
            last_used: AtomicU64::new(tick),
        }
    }

    fn touch(&self, tick: u64) {
        self.last_used.store(tick, Ordering::Relaxed);
    }
}

fn insert_lru_cache_entry<K: Eq + Hash>(
    cache: &mut HashMap<K, CacheEntry>,
    key: K,
    runs: Arc<[FontRun]>,
    tick: u64,
    max_entries: usize,
) -> usize {
    if max_entries == 0 {
        return 0;
    }
    let mut evicted = 0;
    if !cache.contains_key(&key) && cache.len() >= max_entries {
        evicted += trim_lru_map(cache, max_entries - 1);
    }
    cache.insert(key, CacheEntry::new(runs, tick));
    evicted
}

fn trim_lru_map<K: Eq + Hash>(cache: &mut HashMap<K, CacheEntry>, max_entries: usize) -> usize {
    if cache.len() <= max_entries {
        return 0;
    }
    if max_entries == 0 {
        let count = cache.len();
        cache.clear();
        return count;
    }
    let to_remove = cache.len() - max_entries;
    let mut ticks: Vec<u64> = cache
        .values()
        .map(|entry| entry.last_used.load(Ordering::Relaxed))
        .collect();
    ticks.sort_unstable();
    let cutoff = ticks[to_remove - 1];
    let mut removed = 0usize;
    cache.retain(|_, entry| {
        if removed < to_remove && entry.last_used.load(Ordering::Relaxed) <= cutoff {
            removed += 1;
            false
        } else {
            true
        }
    });
    removed
}
