//! Running the requests in the background, without freezing the interface.

use std::sync::mpsc;

/// Where the background tasks run.
#[derive(Clone)]
pub struct Spawner {
    runtime: tokio::runtime::Handle,
    ctx: eframe::egui::Context,
}

impl Spawner {
    /// Builds the spawner.
    pub fn new(runtime: tokio::runtime::Handle, ctx: eframe::egui::Context) -> Self {
        Self { runtime, ctx }
    }

    /// Runs the future in the background. The interface is redrawn when it finishes.
    pub fn spawn<T: Send + 'static>(&self, f: impl Future<Output = T> + Send + 'static) -> Task<T> {
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            let _ = tx.send(f.await);
            ctx.request_repaint();
        });
        Task { rx, done: false }
    }
}

/// A task running in the background.
pub struct Task<T> {
    rx: mpsc::Receiver<T>,
    done: bool,
}

impl<T> Task<T> {
    /// Returns the result once, when the task finished.
    pub fn poll(&mut self) -> Option<T> {
        if self.done {
            return None;
        }
        match self.rx.try_recv() {
            Ok(value) => {
                self.done = true;
                Some(value)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.done = true;
                None
            }
        }
    }
}

/// Polls an optional task, and clears it once it finished.
pub fn poll_slot<T>(slot: &mut Option<Task<T>>) -> Option<T> {
    let result = slot.as_mut()?.poll();
    if result.is_some() {
        *slot = None;
    }
    result
}
