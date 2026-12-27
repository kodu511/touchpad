//! Threads that draw parts of a frame at the same time.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, Thread};

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

/// More threads than this wait for each other more than they help.
const MOST: usize = 12;

type Task = dyn Fn(usize) + Sync;

pub struct Pool {
    state: Arc<State>,
    threads: Vec<JoinHandle<()>>,
}

struct State {
    job: Mutex<Job>,
    wake: Condvar,
    /// How many helpers still work on the job.
    busy: AtomicUsize,
}

struct Job {
    number: u64,
    /// `None` tells the helpers to end.
    task: Option<&'static Task>,
    caller: Thread,
}

impl Pool {
    pub fn new() -> Self {
        let state = Arc::new(State {
            job: Mutex::new(Job {
                number: 0,
                task: Some(&|_| ()),
                caller: thread::current(),
            }),
            wake: Condvar::new(),
            busy: AtomicUsize::new(0),
        });
        let count = thread::available_parallelism().map_or(4, |n| n.get());
        let threads = (1..count.min(MOST))
            .filter_map(|id| {
                let state = state.clone();
                thread::Builder::new()
                    .stack_size(128 * 1024)
                    .spawn(move || help(id, &state))
                    .ok()
            })
            .collect();
        Self { state, threads }
    }

    /// The number of every thread is below this.
    pub fn size(&self) -> usize {
        // A helper that could not start leaves a gap in the numbers.
        MOST
    }

    /// Calls `task` once on every thread, with the number of the thread, and
    /// returns when all are done.
    pub fn run(&self, task: &(dyn Fn(usize) + Sync)) {
        // Safety: no helper uses the task after `busy` is 0, and this function
        // does not return or unwind before that.
        let task: &'static Task = unsafe { std::mem::transmute(task) };
        self.state.busy.store(self.threads.len(), Ordering::Release);
        {
            let mut job = self.state.job.lock().unwrap();
            job.number += 1;
            job.task = Some(task);
            job.caller = thread::current();
        }
        self.state.wake.notify_all();
        let wait = Wait(&self.state);
        task(0);
        drop(wait);
    }
}

/// Waits for the helpers, even if the task of the caller panics.
struct Wait<'a>(&'a State);

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut tries = 0;
        while self.0.busy.load(Ordering::Acquire) > 0 {
            // The helpers end at almost the same time, so sleeping rarely pays.
            tries += 1;
            if tries < 2000 {
                std::hint::spin_loop();
            } else {
                thread::park();
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.state.job.lock().unwrap().task = None;
        self.state.wake.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn help(id: usize, state: &State) {
    // A frame is as late as its last strip, so other work should not delay one.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    let mut seen = 0;
    loop {
        let (task, caller) = {
            let mut job = state.job.lock().unwrap();
            while job.task.is_some() && job.number == seen {
                job = state.wake.wait(job).unwrap();
            }
            let Some(task) = job.task else {
                return;
            };
            seen = job.number;
            (task, job.caller.clone())
        };
        let done = Done(state, caller);
        task(id);
        drop(done);
    }
}

/// Reports the end of a task, even if it panics.
struct Done<'a>(&'a State, Thread);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        if self.0.busy.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.1.unpark();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_thread_runs_every_task_once() {
        let pool = Pool::new();
        for _ in 0..200 {
            let calls = [const { AtomicUsize::new(0) }; MOST];
            pool.run(&|id| {
                calls[id].fetch_add(1, Ordering::Relaxed);
            });
            let calls = calls.map(AtomicUsize::into_inner);
            let expected = pool.threads.len() + 1;
            assert_eq!(calls.iter().sum::<usize>(), expected);
            assert!(calls[..expected].iter().all(|&count| count == 1));
        }
    }
}
