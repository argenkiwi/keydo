use crate::keyboard_types::*;

impl Keyboard {
    pub(super) fn cache_set(&mut self, code: u8, ent: Option<CacheEntry>) -> bool {
        let mut slot = None;
        for (i, entry) in self.cache.iter().enumerate() {
            if let Some(c) = entry {
                if c.code == code {
                    slot = Some(i);
                    break;
                }
            } else if slot.is_none() {
                slot = Some(i);
            }
        }

        if let Some(i) = slot {
            if let Some(mut e) = ent {
                e.code = code;
                debug_assert_eq!(
                    e.layer, 0,
                    "cache_set must insert sentinel layer=0 for code {code}; only \
                     activate_layer may stamp a real layer index (see layer.rs)"
                );
                log::trace!("cache insert: code {code} -> slot {i}");
                self.cache[i] = Some(e);
            } else {
                log::trace!("cache evict: code {code} <- slot {i}");
                self.cache[i] = None;
            }
            true
        } else {
            log::trace!("cache full ({CACHE_SIZE} slots): code {code} not cached");
            false
        }
    }

    pub(super) fn cache_get(&self, code: u8) -> Option<CacheEntry> {
        self.cache.iter().flatten().find(|c| c.code == code).copied()
    }

    /// Mutable handle on the cache entry holding `code`, for callers that need
    /// to rewrite a held key's stored descriptor in place.
    pub(super) fn cache_find_mut(&mut self, code: u8) -> Option<&mut CacheEntry> {
        self.cache.iter_mut().flatten().find(|c| c.code == code)
    }
}
