//! Bounded thread-local caches for compiled CSS selectors, XPath ASTs,
//! CSS-to-XPath translations, and compiled regular expressions.
//!
//! All caches are bounded (FIFO eviction at `MAX_ENTRIES`) and store `Rc<V>`
//! so cache hits never allocate a lookup key or clone compiled structures, and
//! `RefCell` borrows are dropped before executing the cached plan (safe under
//! re-entrant/nested evaluation).

use regex::{Regex, RegexBuilder};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

pub(crate) const MAX_ENTRIES: usize = 256;

/// Bounded FIFO string-keyed cache with zero-allocation `&str` lookups.
pub(crate) struct BoundedStrCache<V> {
    map: HashMap<String, V>,
    order: VecDeque<String>,
    capacity: usize,
}

impl<V> BoundedStrCache<V> {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            map: HashMap::with_capacity(capacity.min(64)),
            order: VecDeque::with_capacity(capacity.min(64)),
            capacity,
        }
    }

    #[inline]
    pub(crate) fn lookup(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    pub(crate) fn store_entry(&mut self, key: String, value: V) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = value;
            return;
        }
        if self.map.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }
}

thread_local! {
    static REGEX_CS_CACHE: RefCell<BoundedStrCache<Rc<Regex>>> =
        RefCell::new(BoundedStrCache::with_capacity(MAX_ENTRIES));
    static REGEX_CI_CACHE: RefCell<BoundedStrCache<Rc<Regex>>> =
        RefCell::new(BoundedStrCache::with_capacity(MAX_ENTRIES));
}

/// Compile or retrieve a thread-local cached `Regex` with zero allocation on
/// cache hit.
pub(crate) fn get_or_compile_regex(
    pattern: &str,
    case_sensitive: bool,
) -> Result<Rc<Regex>, regex::Error> {
    let cache = if case_sensitive {
        &REGEX_CS_CACHE
    } else {
        &REGEX_CI_CACHE
    };
    if let Some(hit) = cache.with(|c| c.borrow().lookup(pattern).cloned()) {
        return Ok(hit);
    }
    let compiled = Rc::new(
        RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()?,
    );
    cache.with(|c| {
        c.borrow_mut()
            .store_entry(pattern.to_owned(), Rc::clone(&compiled));
    });
    Ok(compiled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_cache_evicts_oldest_at_capacity() {
        let mut cache = BoundedStrCache::with_capacity(3);
        cache.store_entry("a".into(), 1);
        cache.store_entry("b".into(), 2);
        cache.store_entry("c".into(), 3);
        assert_eq!(cache.lookup("a"), Some(&1));
        cache.store_entry("d".into(), 4);
        assert_eq!(cache.lookup("a"), None);
        assert_eq!(cache.lookup("b"), Some(&2));
        assert_eq!(cache.lookup("d"), Some(&4));
    }

    #[test]
    fn regex_cache_separates_case_sensitivity() {
        let cs = get_or_compile_regex("abc", true).unwrap();
        let ci = get_or_compile_regex("abc", false).unwrap();
        assert!(!cs.is_match("ABC"));
        assert!(ci.is_match("ABC"));
        let cs2 = get_or_compile_regex("abc", true).unwrap();
        assert!(Rc::ptr_eq(&cs, &cs2));
    }
}
