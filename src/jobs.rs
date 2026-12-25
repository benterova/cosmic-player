// SPDX-License-Identifier: GPL-3.0-only

//! Opens and closes files away from the thread of the window, one after the other.
//!
//! Both wait for the decoder, which can take seconds. There is only one in hardware, so a file is opened when the one
//! before it is completely closed.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
};
use tokio::sync::oneshot;

#[derive(Debug)]
enum Slot<T> {
    Waiting,
    /// Nobody wants the result any more
    Cancelled,
    Done(T),
}

fn lock<T>(slot: &Mutex<Slot<T>>) -> MutexGuard<'_, Slot<T>> {
    slot.lock().unwrap_or_else(|x| x.into_inner())
}

/// A row of jobs. At most one of them makes a result that is still wanted.
pub struct Jobs<T> {
    last: Option<JoinHandle<()>>,
    wanted: Option<(u64, Arc<Mutex<Slot<T>>>)>,
    count: u64,
}

impl<T> Default for Jobs<T> {
    fn default() -> Self {
        Self {
            last: None,
            wanted: None,
            count: 0,
        }
    }
}

impl<T: Send + 'static> Jobs<T> {
    fn add(&mut self, job: impl FnOnce() + Send + 'static) {
        let before = self.last.take();
        self.last = Some(thread::spawn(move || {
            if let Some(before) = before {
                // If it failed, the next one can still work
                let _ = before.join();
            }
            job();
        }));
    }

    /// Make something when all jobs before are done. The receiver ends when [`Self::take`] can be called.
    pub fn open(
        &mut self,
        open: impl FnOnce() -> T + Send + 'static,
    ) -> (u64, oneshot::Receiver<()>) {
        self.cancel();
        self.count += 1;
        let slot = Arc::new(Mutex::new(Slot::Waiting));
        self.wanted = Some((self.count, Arc::clone(&slot)));
        // It is dropped at the end, also if opening panics
        let (done, receiver) = oneshot::channel::<()>();
        self.add(move || {
            let _done = done;
            if matches!(*lock(&slot), Slot::Cancelled) {
                return;
            }
            let result = open();
            let mut slot = lock(&slot);
            // Otherwise the result is dropped here, before the next job begins
            if matches!(*slot, Slot::Waiting) {
                *slot = Slot::Done(result);
            }
        });
        (self.count, receiver)
    }

    /// Whether a result is still to come
    pub fn is_open(&self) -> bool {
        self.wanted.is_some()
    }

    /// The result of a job. `None` if another one is wanted now, `Some(None)` if it crashed.
    pub fn take(&mut self, number: u64) -> Option<Option<T>> {
        let (_, slot) = self.wanted.take_if(|x| x.0 == number)?;
        match std::mem::replace(&mut *lock(&slot), Slot::Cancelled) {
            Slot::Done(result) => Some(Some(result)),
            _ => Some(None),
        }
    }

    /// Nobody wants the last result any more
    pub fn cancel(&mut self) {
        if let Some((_, slot)) = self.wanted.take()
            && let Slot::Done(result) = std::mem::replace(&mut *lock(&slot), Slot::Cancelled)
        {
            self.close(result);
        }
    }

    /// Drop something before the next job begins
    pub fn close(&mut self, old: impl Send + 'static) {
        self.add(move || drop(old));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU32, Ordering},
        time::Duration,
    };

    static ALIVE: AtomicU32 = AtomicU32::new(0);

    /// Stands for a video. There must never be two of them.
    struct Only(u32);

    impl Only {
        fn new(name: u32) -> Self {
            assert_eq!(ALIVE.fetch_add(1, Ordering::SeqCst), 0, "two at a time");
            thread::sleep(Duration::from_millis(20));
            Self(name)
        }
    }

    impl Drop for Only {
        fn drop(&mut self) {
            thread::sleep(Duration::from_millis(20));
            ALIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn one_after_the_other() {
        let mut jobs = Jobs::default();
        let (one, done) = jobs.open(|| Only::new(1));
        done.blocking_recv().unwrap_err();
        let first = jobs.take(one).unwrap().unwrap();
        assert!(!jobs.is_open());
        jobs.close(first);
        // Cancelled while it waits, and cancelled when it is there
        let (two, _) = jobs.open(|| Only::new(2));
        let (three, done) = jobs.open(|| Only::new(3));
        done.blocking_recv().unwrap_err();
        let (four, done) = jobs.open(|| Only::new(4));
        done.blocking_recv().unwrap_err();
        assert!(jobs.take(two).is_none());
        assert!(jobs.take(three).is_none());
        assert_eq!(jobs.take(four).unwrap().unwrap().0, 4);
        // A crash does not stop the next one
        let (five, done) = jobs.open(|| -> Only { panic!("on purpose") });
        done.blocking_recv().unwrap_err();
        assert!(jobs.take(five).unwrap().is_none());
        let (six, done) = jobs.open(|| Only::new(6));
        done.blocking_recv().unwrap_err();
        assert!(jobs.take(six).unwrap().is_some());
    }
}
