use super::{Store, allocate_id};
use crate::util::lock::lock;
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

#[derive(Clone, Debug, Default)]
pub struct NotificationIds {
    pub(super) counter: Arc<AtomicU32>,
    occupied: Arc<Mutex<HashSet<u32>>>,
}

impl From<Arc<AtomicU32>> for NotificationIds {
    fn from(counter: Arc<AtomicU32>) -> Self {
        Self {
            counter,
            ..Self::default()
        }
    }
}

impl NotificationIds {
    pub(crate) fn next(&self) -> u32 {
        let occupied = lock(&self.occupied);
        loop {
            let id = allocate_id(&self.counter);
            if !occupied.contains(&id) {
                return id;
            }
        }
    }

    pub(super) fn record(&self, id: u32, store: &Store) {
        let mut occupied = lock(&self.occupied);
        // Rebuild occasionally so removed entries do not accumulate.
        let count = store.toasts.len() + store.history.len() + store.held.len();
        if occupied.len() > count * 2 + 64 {
            occupied.clear();
            occupied.extend(
                store
                    .toasts()
                    .chain(store.history())
                    .chain(store.held())
                    .map(|entry| entry.notification.id),
            );
        }
        occupied.insert(id);
        self.counter.fetch_max(id, Ordering::Relaxed);
    }
}
