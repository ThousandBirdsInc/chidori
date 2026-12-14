//! Long-lived threads for running VMs.
//!
//! A VM's object slots come from a pool that belongs to the thread the VM
//! runs on (see [`crate::gc`]). The pool is what lets the next VM on that
//! thread start without allocating, but it cannot follow a thread that
//! exits: its memory stays allocated and unused. An embedder that starts a
//! thread per run would therefore grow by one pool per run.
//!
//! [`spawn`] is the fix: it has the same shape as `std::thread::spawn`, but
//! runs the closure on a worker that goes back to an idle list afterwards
//! instead of exiting. The number of workers, and so the number of pools, is
//! the peak number of closures that were running at once.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct Idle {
    stack_size: usize,
    jobs: Sender<Job>,
}

static IDLE: Mutex<Vec<Idle>> = Mutex::new(Vec::new());

fn idle() -> std::sync::MutexGuard<'static, Vec<Idle>> {
    // The list is only ever pushed to and removed from, so a panic while it
    // was held cannot have left it inconsistent.
    IDLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The result of a closure started with [`spawn`].
pub struct JoinHandle<T> {
    result: Receiver<Result<T, Box<dyn Any + Send + 'static>>>,
}

impl<T> JoinHandle<T> {
    /// Wait for the closure to finish. `Err` carries its panic payload, as
    /// `std::thread::JoinHandle::join` does.
    pub fn join(self) -> std::thread::Result<T> {
        match self.result.recv() {
            Ok(r) => r,
            Err(_) => Err(Box::new("VM worker thread exited without a result")),
        }
    }
}

/// Run `f` on a pooled worker thread with at least `stack_size` bytes of
/// stack, starting a new worker only when none is idle.
pub fn spawn<F, T>(stack_size: usize, f: F) -> std::io::Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = channel();
    let mut job: Job = Box::new(move || {
        // The receiver may be gone (the caller did not keep the handle).
        let _ = tx.send(catch_unwind(AssertUnwindSafe(f)));
    });
    loop {
        // The idle worker with the smallest adequate stack.
        let picked = {
            let mut list = idle();
            let best = list
                .iter()
                .enumerate()
                .filter(|(_, w)| w.stack_size >= stack_size)
                .min_by_key(|(_, w)| w.stack_size)
                .map(|(i, _)| i);
            best.map(|i| list.swap_remove(i))
        };
        let Some(worker) = picked else { break };
        match worker.jobs.send(job) {
            Ok(()) => return Ok(JoinHandle { result: rx }),
            // That worker is gone; try another.
            Err(back) => job = back.0,
        }
    }
    let (jobs, inbox) = channel::<Job>();
    let own = jobs.clone();
    std::thread::Builder::new()
        .name("chidori-vm".to_string())
        .stack_size(stack_size)
        .spawn(move || {
            while let Ok(job) = inbox.recv() {
                job();
                idle().push(Idle {
                    stack_size,
                    jobs: own.clone(),
                });
            }
        })?;
    jobs.send(job)
        .map_err(|_| std::io::Error::other("VM worker thread exited before starting"))?;
    Ok(JoinHandle { result: rx })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_are_reused_and_report_results_and_panics() {
        // A stack size no other test uses, so this test owns its workers.
        const STACK: usize = 3 * 1024 * 1024 + 4096;
        let first = spawn(STACK, || std::thread::current().id())
            .unwrap()
            .join()
            .unwrap();
        // The worker re-lists itself just after sending the result.
        let mut reused = false;
        for _ in 0..1000 {
            let id = spawn(STACK, || std::thread::current().id())
                .unwrap()
                .join()
                .unwrap();
            if id == first {
                reused = true;
                break;
            }
            std::thread::yield_now();
        }
        assert!(reused, "an idle worker should take the next job");

        let panicked = spawn(STACK, || -> u32 { panic!("boom") }).unwrap().join();
        assert!(panicked.is_err());
        // The worker survives a panicking job.
        assert_eq!(spawn(STACK, || 7).unwrap().join().unwrap(), 7);
    }
}
