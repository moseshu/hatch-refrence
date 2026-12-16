//! Exact-marker observation at data boundaries. No payloads are retained.
//! A watch spans worker threads; only hits on its own nonce belong to it.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock, Weak};

static WATCHES: OnceLock<Mutex<Vec<Weak<Watch>>>> = OnceLock::new();

pub struct Watch {
    needle: String,
    hits: Mutex<BTreeSet<&'static str>>,
}

impl Watch {
    pub fn start(needle: &str) -> Arc<Self> {
        assert!(!needle.is_empty());
        let watch = Arc::new(Self {
            needle: needle.to_owned(),
            hits: Mutex::default(),
        });
        let mut list = WATCHES.get_or_init(Default::default).lock().unwrap();
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(&watch));
        watch
    }

    pub fn hits(&self) -> BTreeSet<&'static str> {
        self.hits.lock().unwrap().clone()
    }
}

pub fn observe(channel: &'static str, text: &str) {
    let Some(watches) = WATCHES.get() else { return };
    for watch in watches.lock().unwrap().iter().filter_map(Weak::upgrade) {
        if text.contains(&watch.needle) {
            watch.hits.lock().unwrap().insert(channel);
        }
    }
}

pub fn json(channel: &'static str, value: &impl serde::Serialize) {
    if WATCHES.get().is_some() {
        if let Ok(text) = serde_json::to_string(value) {
            observe(channel, &text);
        }
    }
}
