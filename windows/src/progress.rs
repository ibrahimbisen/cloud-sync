//! The files that are on their way right now, byte by byte, and what the current round of work comes to.
//!
//! Everything here is a counter that the transfers keep up themselves: asking for it costs the same with ten known items
//! and with 443,000.

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    Up,
    Down,
}

#[derive(Debug)]
pub struct Transfer {
    pub id: u64,
    /// The server path.
    pub rel: String,
    pub way: Way,
    pub total: u64,
    done: AtomicU64,
    complete: AtomicBool,
}

impl Transfer {
    pub fn add(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
    }

    /// It starts over, or goes on from here.
    pub fn at(&self, n: u64) {
        self.done.store(n, Ordering::Relaxed);
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed).min(self.total)
    }
}

#[derive(Default)]
struct Inner {
    last_id: u64,
    running: BTreeMap<u64, Arc<Transfer>>,
    /// Bytes of the transfers that are complete, since there was last nothing to do.
    finished: u64,
}

#[derive(Default)]
pub struct Transfers(Mutex<Inner>);

/// A transfer that runs, for as long as this lives.
pub struct Running {
    all: Arc<Transfers>,
    pub transfer: Arc<Transfer>,
}

impl Running {
    /// All of it has arrived.
    pub fn complete(&self) {
        self.transfer.complete.store(true, Ordering::Relaxed);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut s = self.all.lock();
        s.running.remove(&self.transfer.id);
        if self.transfer.complete.load(Ordering::Relaxed) {
            s.finished += self.transfer.total;
        }
    }
}

/// What the transfers come to.
#[derive(Debug, Default, PartialEq)]
pub struct Sum {
    pub running: usize,
    pub done: u64,
    pub total: u64,
}

impl Transfers {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn begin(self: &Arc<Self>, rel: &str, way: Way, total: u64) -> Running {
        let mut s = self.lock();
        s.last_id += 1;
        let transfer = Arc::new(Transfer { id: s.last_id, rel: rel.into(), way, total, done: AtomicU64::new(0), complete: AtomicBool::new(false) });
        s.running.insert(transfer.id, transfer.clone());
        drop(s);
        Running { all: self.clone(), transfer }
    }

    /// The oldest `most` that run.
    pub fn list(&self, most: usize) -> Vec<Arc<Transfer>> {
        self.lock().running.values().take(most).cloned().collect()
    }

    #[cfg(test)]
    pub fn count(&self, way: Way) -> usize {
        self.lock().running.values().filter(|t| t.way == way).count()
    }

    pub fn sum(&self) -> Sum {
        let s = self.lock();
        let of = |f: fn(&Transfer) -> u64| s.finished + s.running.values().map(|t| f(t)).sum::<u64>();
        Sum { running: s.running.len(), done: of(Transfer::done), total: of(|t| t.total) }
    }

    /// Nothing waits any more. When nothing runs either, the next transfer begins a new round.
    pub fn round_over(&self) {
        let mut s = self.lock();
        if s.running.is_empty() {
            s.finished = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_adds_up() {
        let all = Arc::new(Transfers::default());
        let a = all.begin("a.bin", Way::Up, 100);
        let b = all.begin("b.bin", Way::Down, 50);
        a.transfer.add(30);
        b.transfer.add(80); // (never more than all of it)
        assert_eq!(all.sum(), Sum { running: 2, done: 80, total: 150 });
        assert_eq!((all.count(Way::Up), all.count(Way::Down), all.list(1)[0].rel.as_str()), (1, 1, "a.bin"));
        b.complete();
        drop(b);
        all.round_over(); // one still runs
        assert_eq!(all.sum(), Sum { running: 1, done: 80, total: 150 });
        a.transfer.at(0); // it starts over
        assert_eq!(all.sum().done, 50);
        drop(a); // it failed
        assert_eq!(all.sum(), Sum { running: 0, done: 50, total: 50 });
        all.round_over();
        assert_eq!(all.sum(), Sum::default());
    }
}
