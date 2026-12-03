//! 极简 TTL 缓存：只服务「变化慢、读得多」的转发请求。
//!
//! 不做 LRU 淘汰，超过容量时清理最旧的一批；单实例、单进程足够用。

use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct TtlCache<V> {
    entries: HashMap<String, (Instant, V)>,
    capacity: usize,
    hits: u64,
    misses: u64,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            capacity,
            hits: 0,
            misses: 0,
        }
    }

    pub fn get(&mut self, key: &str) -> Option<V> {
        match self.entries.get(key) {
            Some((expires, value)) if *expires > Instant::now() => {
                self.hits += 1;
                Some(value.clone())
            }
            Some(_) => {
                self.entries.remove(key);
                self.misses += 1;
                None
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    pub fn put(&mut self, key: String, ttl: Duration, value: V) {
        if self.entries.len() >= self.capacity {
            self.entries
                .retain(|_, (expires, _)| *expires > Instant::now());
            if self.entries.len() >= self.capacity {
                if let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (expires, _))| *expires)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.entries.insert(key, (Instant::now() + ttl, value));
    }

    pub fn stats(&self) -> (u64, u64, usize) {
        (self.hits, self.misses, self.entries.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_value_before_expiry() {
        let mut cache = TtlCache::new(8);
        cache.put("k".into(), Duration::from_secs(30), "v".to_string());
        assert_eq!(cache.get("k").as_deref(), Some("v"));
        assert_eq!(cache.get("missing"), None);
    }

    #[test]
    fn expires_after_ttl() {
        let mut cache = TtlCache::new(8);
        cache.put("k".into(), Duration::from_millis(10), "v".to_string());
        std::thread::sleep(Duration::from_millis(20));
        assert!(cache.get("k").is_none());
    }
}
