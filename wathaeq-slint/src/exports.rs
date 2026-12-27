// SPDX-License-Identifier: MPL-2.0
//! The files that are being written beside the window. Closing it and an update both ask.

use crate::TabSet;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[derive(Default)]
struct Jobs {
    /// How many were started. The last one has this number.
    started: u64,
    counts: BTreeMap<u64, (usize, Option<usize>)>,
    failures: u64,
    /// What stops each of those that run.
    running: BTreeMap<u64, Arc<AtomicBool>>,
}

/// The work that writes files for one window.
#[derive(Default)]
pub(crate) struct Exports {
    jobs: Mutex<Jobs>,
    ended: Condvar,
}

impl Exports {
    fn jobs(&self) -> MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn failures(&self) -> u64 {
        self.jobs().failures
    }
    pub(crate) fn progress(&self) -> Option<(usize, Option<usize>)> {
        self.jobs()
            .counts
            .values()
            .copied()
            .reduce(|(a, b), (c, d)| (a + c, b.zip(d).map(|(x, y)| x + y)))
    }

    pub(crate) fn busy(&self) -> bool {
        self.newest().is_some()
    }

    /// The number of the job that was started last, of those that still run.
    pub(crate) fn newest(&self) -> Option<u64> {
        self.jobs().running.keys().next_back().copied()
    }

    /// Ask everything that runs to stop.
    pub(crate) fn stop(&self) {
        for stop in self.jobs().running.values() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    /// Wait until nothing runs. False when that takes longer than `at_most`.
    fn wait(&self, at_most: Duration) -> bool {
        let waited = self
            .ended
            .wait_timeout_while(self.jobs(), at_most, |jobs| !jobs.running.is_empty());
        waited
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .running
            .is_empty()
    }
}

/// One job, which runs until this is dropped.
pub(crate) struct ExportFlightGuard {
    exports: Arc<Exports>,
    number: u64,
}

impl ExportFlightGuard {
    pub(crate) fn track(&self, total: Option<usize>) {
        self.exports.jobs().counts.insert(self.number, (0, total));
    }
    pub(crate) fn written(&self) {
        if let Some((count, _)) = self.exports.jobs().counts.get_mut(&self.number) {
            *count += 1;
        }
    }
    pub(crate) fn failed(&self) {
        self.exports.jobs().failures += 1;
    }
    /// `stop` is set when the window closes before the job is done.
    pub(crate) fn enter(exports: Arc<Exports>, stop: &Arc<AtomicBool>) -> Self {
        let number = {
            let mut jobs = exports.jobs();
            jobs.started += 1;
            let number = jobs.started;
            jobs.running.insert(number, Arc::clone(stop));
            number
        };
        Self { exports, number }
    }
}

impl Drop for ExportFlightGuard {
    fn drop(&mut self) {
        let mut jobs = self.exports.jobs();
        jobs.counts.remove(&self.number);
        jobs.running.remove(&self.number);
        drop(jobs);
        self.exports.ended.notify_all();
    }
}

impl TabSet {
    /// The window closed: stop what is still written for it, and wait for that. False when it
    /// did not end in time.
    pub fn stop_writing(&self, at_most: Duration) -> bool {
        let exports = self.exports();
        exports.stop();
        exports.wait(at_most)
    }
}

#[test]
fn counts_only_persisted_files_in_active_jobs() {
    let jobs = Arc::new(Exports::default());
    let job = ExportFlightGuard::enter(jobs.clone(), &Arc::default());
    job.track(Some(3));
    job.written();
    assert_eq!(jobs.progress(), Some((1, Some(3))));
    drop(job);
    assert_eq!(jobs.progress(), None);
}
