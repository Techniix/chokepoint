//! Ring buffer of snapshots. The collector thread pushes at the configured
//! interval; UI threads pull the last N. At 0.5-2 Hz sampling a mutex-protected
//! VecDeque has immeasurably low contention — no lock-free complexity needed.
use std::collections::VecDeque;
use std::sync::Mutex;

pub struct Ring<T> {
    buf: Mutex<VecDeque<T>>,
    cap: usize,
}

impl<T: Clone> Ring<T> {
    pub fn new(cap: usize) -> Self {
        Ring {
            buf: Mutex::new(VecDeque::with_capacity(cap.min(4096))),
            cap: cap.max(1),
        }
    }

    pub fn push(&self, v: T) {
        if let Ok(mut b) = self.buf.lock() {
            if b.len() >= self.cap {
                b.pop_front();
            }
            b.push_back(v);
        }
    }

    pub fn len(&self) -> usize {
        self.buf.lock().map(|b| b.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Most recent `n` snapshots, oldest first.
    pub fn last(&self, n: usize) -> Vec<T> {
        self.buf
            .lock()
            .map(|b| {
                let n = n.min(b.len());
                b.iter().rev().take(n).rev().cloned().collect()
            })
            .unwrap_or_default()
    }

    pub fn latest(&self) -> Option<T> {
        self.buf.lock().ok().and_then(|b| b.back().cloned())
    }

    pub fn clear(&self) {
        if let Ok(mut b) = self.buf.lock() {
            b.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_evicts_oldest() {
        let r: Ring<u32> = Ring::new(3);
        for i in 0..5 {
            r.push(i);
        }
        assert_eq!(r.len(), 3);
        assert_eq!(r.last(10), vec![2, 3, 4]);
    }
}
