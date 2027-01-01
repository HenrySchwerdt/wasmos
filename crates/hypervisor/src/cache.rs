//! A cache with a limit in bytes that forgets the oldest entries first.

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::{Arc, Mutex};

pub struct Cache<K: ?Sized, V> {
    limit: usize,
    inner: Mutex<Inner<K, V>>,
}
struct Inner<K: ?Sized, V> {
    entries: HashMap<Arc<K>, (V, usize)>,
    order: VecDeque<Arc<K>>,
    bytes: usize,
}

impl<K: ?Sized + Hash + Eq, V: Clone> Cache<K, V> {
    pub fn new(limit: usize) -> Self {
        Self { limit, inner: Mutex::new(Inner { entries: HashMap::new(), order: VecDeque::new(), bytes: 0 }) }
    }
    pub fn get(&self, key: &K) -> Option<V>
    where
        Arc<K>: Borrow<K>,
    {
        self.inner.lock().unwrap().entries.get(key).map(|e| e.0.clone())
    }
    pub fn insert(&self, key: Arc<K>, value: V, bytes: usize) {
        let mut c = self.inner.lock().unwrap();
        if c.entries.contains_key(&key) {
            return;
        }
        c.entries.insert(key.clone(), (value, bytes));
        c.order.push_back(key);
        c.bytes += bytes;
        while c.bytes > self.limit {
            let Some(old) = c.order.pop_front() else { break };
            let (_, n) = c.entries.remove(&old).expect("all keys are in order");
            c.bytes -= n;
        }
    }
}
