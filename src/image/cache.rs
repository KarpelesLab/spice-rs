//! Client-side image (pixmap) and palette caches.
//!
//! Both caches are *server-managed*: the server decides what the client holds
//! (`CACHE_ME`, `PAL_CACHE_ME`) and tells it what to drop (`INVAL_LIST`,
//! `INVAL_PALETTE`, `INVAL_ALL_*`). The server's own accounting
//! (`server/dcc.cpp` `dcc_pixmap_cache_unlocked_add`) keeps the sum of
//! `width * height` of the cached images within the `pixmap_cache_size` the
//! client announced in `DISPLAY_INIT`, and sends the matching `INVAL_LIST`
//! *before* the message that needs the room. A well-behaved server therefore
//! never makes these caches evict on their own; the limits below only bound
//! memory against a hostile or buggy server, evicting least-recently-used
//! entries.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::codec::bitmap::Palette;
use crate::pixmap::Pixmap;

/// A small LRU map keyed by `u64` with a per-entry weight.
struct Lru<V> {
    map: HashMap<u64, Slot<V>>,
    /// `stamp -> key`, oldest first.
    order: BTreeMap<u64, u64>,
    clock: u64,
    weight: u64,
}

struct Slot<V> {
    value: V,
    weight: u64,
    stamp: u64,
}

impl<V> Lru<V> {
    fn new() -> Self {
        Lru {
            map: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
            weight: 0,
        }
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn get(&mut self, key: u64) -> Option<&V> {
        let slot = self.map.get_mut(&key)?;
        self.clock += 1;
        self.order.remove(&slot.stamp);
        slot.stamp = self.clock;
        self.order.insert(self.clock, key);
        Some(&slot.value)
    }

    fn contains(&self, key: u64) -> bool {
        self.map.contains_key(&key)
    }

    fn insert(&mut self, key: u64, value: V, weight: u64) {
        self.remove(key);
        self.clock += 1;
        self.order.insert(self.clock, key);
        self.weight += weight;
        self.map.insert(
            key,
            Slot {
                value,
                weight,
                stamp: self.clock,
            },
        );
    }

    fn remove(&mut self, key: u64) -> Option<V> {
        let slot = self.map.remove(&key)?;
        self.order.remove(&slot.stamp);
        self.weight -= slot.weight;
        Some(slot.value)
    }

    fn pop_lru(&mut self) {
        if let Some((_, key)) = self.order.pop_first()
            && let Some(slot) = self.map.remove(&key)
        {
            self.weight -= slot.weight;
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.weight = 0;
    }
}

/// An entry of the [`ImageCache`].
#[derive(Clone, Debug)]
pub struct CachedImage {
    /// The decoded image, shared with whoever is drawing it.
    pub pixmap: Arc<Pixmap>,
    /// Whether the image was lossy-compressed (`JPEG`, `JPEG_ALPHA`).
    pub lossy: bool,
}

/// The pixmap cache (`SPICE_IMAGE_FLAGS_CACHE_ME` / `IMAGE_TYPE_FROM_CACHE`),
/// keyed by the 64-bit image id of the image descriptor.
///
/// Capacity is in pixels, the unit of `pixmap_cache_size` in
/// `SPICE_MSGC_DISPLAY_INIT`; an image weighs `width * height` (at least 1).
/// The server tracks the same sizes and sends `INVAL_LIST` before it would
/// overflow the announced capacity, so a well-behaved server never makes
/// this cache evict on its own; if one does, least-recently-used entries go.
pub struct ImageCache {
    lru: Lru<CachedImage>,
    capacity: u64,
}

impl ImageCache {
    /// Hard cap on the number of entries, whatever their size, so that a
    /// flood of tiny images cannot exhaust memory through per-entry overhead.
    pub const MAX_ENTRIES: usize = 1 << 18;

    /// Creates an empty cache holding at most `capacity_pixels` pixels.
    pub fn new(capacity_pixels: u64) -> Self {
        ImageCache {
            lru: Lru::new(),
            capacity: capacity_pixels,
        }
    }

    /// Capacity in pixels.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Changes the capacity, evicting least-recently-used entries if needed.
    pub fn set_capacity(&mut self, capacity_pixels: u64) {
        self.capacity = capacity_pixels;
        self.make_room(0);
    }

    /// Pixels currently held.
    pub fn used(&self) -> u64 {
        self.lru.weight
    }

    /// Number of cached images.
    pub fn len(&self) -> usize {
        self.lru.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.lru.len() == 0
    }

    /// Whether image `id` is cached (does not count as a use).
    pub fn contains(&self, id: u64) -> bool {
        self.lru.contains(id)
    }

    /// Looks up image `id`, marking it as recently used.
    pub fn get(&mut self, id: u64) -> Option<CachedImage> {
        self.lru.get(id).cloned()
    }

    fn weight(p: &Pixmap) -> u64 {
        (u64::from(p.width) * u64::from(p.height)).max(1)
    }

    /// Evicts until `weight` more pixels (and, if `weight > 0`, one more
    /// entry) fit.
    fn make_room(&mut self, weight: u64) {
        while self.lru.len() > 0
            && (self.lru.weight + weight > self.capacity
                || (weight > 0 && self.lru.len() >= Self::MAX_ENTRIES))
        {
            self.lru.pop_lru();
        }
    }

    /// Stores image `id` (`CACHE_ME`), replacing any previous entry with that
    /// id. Returns `false` (and caches nothing) if the image alone exceeds
    /// the capacity; the server never asks for that.
    pub fn insert(&mut self, id: u64, pixmap: Arc<Pixmap>, lossy: bool) -> bool {
        let weight = Self::weight(&pixmap);
        self.lru.remove(id);
        if weight > self.capacity {
            return false;
        }
        self.make_room(weight);
        self.lru.insert(id, CachedImage { pixmap, lossy }, weight);
        true
    }

    /// Replaces a lossy entry with its lossless version
    /// (`CACHE_REPLACE_ME`). The image is stored as lossless whether or not
    /// an entry was present (spice-gtk ignores the request when it is not;
    /// storing it is harmless and more robust).
    pub fn replace_lossy(&mut self, id: u64, pixmap: Arc<Pixmap>) -> bool {
        self.insert(id, pixmap, false)
    }

    /// Drops image `id` (`INVAL_LIST`). Returns whether it was cached.
    pub fn remove(&mut self, id: u64) -> bool {
        self.lru.remove(id).is_some()
    }

    /// Drops every image (`INVAL_ALL_PIXMAPS`).
    pub fn clear(&mut self) {
        self.lru.clear();
    }
}

/// The palette cache (`SPICE_BITMAP_FLAGS_PAL_CACHE_ME` /
/// `PAL_FROM_CACHE`), keyed by [`Palette::unique`].
///
/// The server keeps at most 128 palettes cached per client
/// (`CLIENT_PALETTE_CACHE_SIZE`) and sends `INVAL_PALETTE` for the ones it
/// evicts; [`MAX_PALETTES`](Self::MAX_PALETTES) and
/// [`MAX_TOTAL_ENTRIES`](Self::MAX_TOTAL_ENTRIES) leave ample slack for that
/// while bounding memory.
pub struct PaletteCache {
    lru: Lru<Arc<Palette>>,
}

impl core::fmt::Debug for ImageCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ImageCache")
            .field("len", &self.len())
            .field("used", &self.used())
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl core::fmt::Debug for PaletteCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PaletteCache")
            .field("len", &self.len())
            .field("entries", &self.lru.weight)
            .finish()
    }
}

impl Default for PaletteCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PaletteCache {
    /// Most palettes retained at once.
    pub const MAX_PALETTES: usize = 1024;
    /// Most palette entries (colours) retained across all palettes.
    pub const MAX_TOTAL_ENTRIES: u64 = 1 << 20;

    /// Creates an empty palette cache.
    pub fn new() -> Self {
        PaletteCache { lru: Lru::new() }
    }

    /// Number of cached palettes.
    pub fn len(&self) -> usize {
        self.lru.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.lru.len() == 0
    }

    /// Looks up palette `id`, marking it as recently used.
    pub fn get(&mut self, id: u64) -> Option<Arc<Palette>> {
        self.lru.get(id).cloned()
    }

    /// Stores `palette` under its [`unique`](Palette::unique) id, replacing
    /// any previous palette with that id.
    pub fn insert(&mut self, palette: Arc<Palette>) {
        let weight = (palette.entries.len() as u64).max(1);
        let id = palette.unique;
        self.lru.remove(id);
        while self.lru.len() > 0
            && (self.lru.len() >= Self::MAX_PALETTES
                || self.lru.weight + weight > Self::MAX_TOTAL_ENTRIES)
        {
            self.lru.pop_lru();
        }
        self.lru.insert(id, palette, weight);
    }

    /// Drops palette `id` (`INVAL_PALETTE`). Returns whether it was cached.
    pub fn remove(&mut self, id: u64) -> bool {
        self.lru.remove(id).is_some()
    }

    /// Drops every palette (`INVAL_ALL_PALETTES`).
    pub fn clear(&mut self) {
        self.lru.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pm(w: u32, h: u32) -> Arc<Pixmap> {
        Arc::new(Pixmap::new(w, h).unwrap())
    }

    #[test]
    fn store_hit_miss_remove() {
        let mut c = ImageCache::new(100);
        assert!(c.get(1).is_none());
        assert!(c.insert(1, pm(5, 5), false));
        assert!(c.insert(2, pm(2, 5), true));
        assert_eq!(c.used(), 35);
        let e = c.get(2).unwrap();
        assert!(e.lossy);
        assert_eq!(e.pixmap.width, 2);
        // Replacing an id re-accounts its size.
        assert!(c.replace_lossy(2, pm(1, 1)));
        assert_eq!(c.used(), 26);
        assert!(!c.get(2).unwrap().lossy);
        assert!(c.remove(1));
        assert!(!c.remove(1));
        assert_eq!(c.used(), 1);
        c.clear();
        assert!(c.is_empty());
        assert_eq!(c.used(), 0);
    }

    #[test]
    fn lru_eviction_by_pixels() {
        let mut c = ImageCache::new(100);
        for id in 0..4 {
            assert!(c.insert(id, pm(5, 5), false));
        }
        assert_eq!(c.used(), 100);
        // Touch 0 so that 1 is now the least recently used.
        c.get(0).unwrap();
        assert!(c.insert(9, pm(5, 6), false));
        assert!(!c.contains(1) && !c.contains(2));
        assert!(c.contains(0) && c.contains(3) && c.contains(9));
        assert!(c.used() <= 100);
        // An image larger than the whole cache is refused and evicts nothing.
        assert!(!c.insert(10, pm(11, 10), false));
        assert!(!c.contains(10));
        assert!(c.contains(0));
        // Shrinking evicts, least recently used first.
        c.set_capacity(30);
        assert!(c.used() <= 30);
        assert!(c.contains(9));
    }

    #[test]
    fn zero_sized_images_still_count() {
        let mut c = ImageCache::new(3);
        for id in 0..10 {
            c.insert(id, pm(0, 0), false);
        }
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn palette_cache() {
        let mut c = PaletteCache::default();
        assert!(c.get(5).is_none());
        c.insert(Arc::new(Palette {
            unique: 5,
            entries: vec![1, 2, 3],
        }));
        assert_eq!(c.get(5).unwrap().entries, [1, 2, 3]);
        assert!(c.remove(5));
        assert!(c.is_empty());
        for id in 0..(PaletteCache::MAX_PALETTES as u64 + 10) {
            c.insert(Arc::new(Palette {
                unique: id,
                entries: vec![0; 256],
            }));
        }
        assert_eq!(c.len(), PaletteCache::MAX_PALETTES);
        assert!(c.get(0).is_none());
        assert!(c.get(PaletteCache::MAX_PALETTES as u64 + 9).is_some());
        // Total entry cap.
        c.clear();
        for id in 0..40 {
            c.insert(Arc::new(Palette {
                unique: id,
                entries: vec![0; 65535],
            }));
        }
        assert!(c.lru.weight <= PaletteCache::MAX_TOTAL_ENTRIES);
        assert!(c.get(39).is_some());
    }
}
