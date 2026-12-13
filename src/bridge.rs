//! Hands work from the D-Bus thread to the GPUI main thread.
//!
//! Every GPUI type lives on the main thread. A method call that needs a window sends a closure
//! through [`Ui`]; [`pump`] runs the closures in order on the main thread.

use futures::{
    StreamExt,
    channel::{mpsc, oneshot},
};
use gpui::App;

type Job = Box<dyn FnOnce(&mut App) + Send>;

/// The sending side, cloned into every interface.
#[derive(Clone)]
pub struct Ui(mpsc::UnboundedSender<Job>);

/// The receiving side, given to [`pump`].
pub struct Jobs(mpsc::UnboundedReceiver<Job>);

pub fn channel() -> (Ui, Jobs) {
    let (tx, rx) = mpsc::unbounded();
    (Ui(tx), Jobs(rx))
}

impl Ui {
    /// Runs `job` on the main thread without waiting for it.
    pub fn run(&self, job: impl FnOnce(&mut App) + Send + 'static) {
        // The receiver lives as long as the GPUI app, which is the whole process.
        let _ = self.0.unbounded_send(Box::new(job));
    }
}

/// Runs blocking work (files, processes) on a thread of its own, off the bus executor.
pub async fn unblock<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)));
    });
    match rx.await {
        Ok(Ok(value)) => value,
        // Re-raise the worker's own payload so its message survives.
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => unreachable!("the worker thread always sends its result"),
    }
}

/// Runs the jobs sent through [`Ui`] for as long as the app runs.
pub fn pump(mut jobs: Jobs, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(job) = jobs.0.next().await {
            cx.update(job);
        }
    })
    .detach();
}
