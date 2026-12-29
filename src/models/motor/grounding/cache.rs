//! Cache keys exclude the observation ID. A hit belongs to the caller's current frame.

use image::RgbaImage;
use xxhash_rust::xxh3::xxh3_64;

use crate::desktop::{NormPoint, Observation, Rect};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroundingCacheKey {
    pub digest: u64,
    pub query: String,
    pub bounds: Rect,
    geometry: Vec<u8>,
}

impl GroundingCacheKey {
    pub fn new(viewport: &[u8], normalized_query: &str, bounds: Rect) -> Self {
        Self {
            digest: xxh3_64(viewport),
            query: normalized_query.to_owned(),
            bounds,
            geometry: Vec::new(),
        }
    }

    pub(super) fn for_view(
        obs: &Observation,
        roi: Rect,
        viewport: &RgbaImage,
        query: &str,
    ) -> Self {
        // Compare metadata exactly, including the shape of both rasters and the unclipped window.
        let geometry = rmp_serde::to_vec_named(&(
            obs.bounds,
            obs.frame.dimensions(),
            viewport.dimensions(),
            &obs.active_window,
            &obs.monitors,
        ))
        .expect("observation geometry is serializable");
        Self {
            geometry,
            ..Self::new(viewport.as_raw(), query, roi)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CachedGrounding {
    pub point: NormPoint,
    pub bounds: Option<Rect>,
}

struct Entry {
    key: GroundingCacheKey,
    viewport: Box<[u8]>,
    value: CachedGrounding,
    bytes: usize,
}

/// A small per-adapter LRU. The front is the most recently used entry.
pub struct GroundingCache {
    capacity: usize,
    max_bytes: usize,
    retained_bytes: usize,
    entries: std::collections::VecDeque<Entry>,
}

impl Default for GroundingCache {
    fn default() -> Self {
        Self::new(4)
    }
}

impl GroundingCache {
    pub fn new(capacity: usize) -> Self {
        Self::with_limits(capacity, 32 * 1024 * 1024)
    }

    pub fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            retained_bytes: 0,
            entries: Default::default(),
        }
    }

    pub fn lookup(&mut self, key: &GroundingCacheKey, viewport: &[u8]) -> Option<CachedGrounding> {
        let index = self
            .entries
            .iter()
            .position(|e| &e.key == key && e.viewport.as_ref() == viewport)?;
        let entry = self.entries.remove(index)?;
        let value = entry.value;
        self.entries.push_front(entry);
        Some(value)
    }

    pub fn insert(&mut self, key: GroundingCacheKey, viewport: &[u8], value: CachedGrounding) {
        let bytes =
            size_of::<Entry>() + key.query.capacity() + key.geometry.capacity() + viewport.len();
        if self.capacity == 0 || bytes > self.max_bytes {
            return;
        }
        if let Some(index) = self.entries.iter().position(|entry| entry.key == key) {
            self.retained_bytes -= self.entries.remove(index).unwrap().bytes;
        }
        while self.entries.len() >= self.capacity || self.retained_bytes > self.max_bytes - bytes {
            self.retained_bytes -= self.entries.pop_back().unwrap().bytes;
        }
        self.retained_bytes += bytes;
        self.entries.push_front(Entry {
            key,
            viewport: viewport.into(),
            value,
            bytes,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_and_byte_pressure_preserve_the_most_recent_exact_hits() {
        let key = |query| {
            GroundingCacheKey::new(
                b"abcd",
                query,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
            )
        };
        let hit = CachedGrounding {
            point: NormPoint { x: 0.5, y: 0.5 },
            bounds: None,
        };
        let bytes = size_of::<Entry>() + 5;
        let mut cache = GroundingCache::with_limits(4, 2 * bytes);
        for query in ["a", "b", "b"] {
            cache.insert(key(query), b"abcd", hit);
        }
        assert_eq!(cache.retained_bytes, 2 * bytes);
        assert_eq!(cache.lookup(&key("a"), b"abce"), None);
        assert_eq!(cache.lookup(&key("a"), b"abcd"), Some(hit));
        cache.insert(key("c"), b"abcd", hit);
        assert_eq!(cache.lookup(&key("b"), b"abcd"), None);
        cache.insert(key("d"), &vec![0; 2 * bytes], hit);
        assert_eq!(cache.lookup(&key("d"), &vec![0; 2 * bytes]), None);
        assert_eq!(cache.lookup(&key("a"), b"abcd"), Some(hit));
        cache.insert(key("e"), &vec![0; bytes], hit);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.retained_bytes <= cache.max_bytes);
    }
}
