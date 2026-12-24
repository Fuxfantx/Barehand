//! Background reads for the window's views: a queued job runs on the host's single worker
//! thread and stores its outcome in a [`Slot`] the owner reads before drawing. Completion wakes
//! the host; idle views never poll, and no view waits on a disk, a listing or a child process.

use barehand_core::CancelToken;
use egui::Context;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};

/// One queued computation. It runs on the worker: it stores its result in the view's [`Slot`]
/// and wakes the window, so the frame that asked shows it.
pub(super) type Compute = Box<dyn FnOnce() + Send>;

/// The host's sink used to wake the window once per finished job.
pub(super) type Wake = Arc<dyn Fn() + Send + Sync>;

/// A job, and whether its result can simply be dropped because nobody is waiting for it.
pub(super) struct Request {
    job: Compute,
    /// True when the job was replaced or its owner moved on: the result is pointless now.
    pub(super) stale: Arc<AtomicBool>,
}

/// The process's one background worker. A view queues a job; the worker runs it, then wakes the
/// window so the frame that asked takes what landed in the view's [`Slot`].
pub(super) struct Queue {
    jobs: Sender<Request>,
    wake: Wake,
}

impl Queue {
    /// Start the process's one background worker.
    pub(super) fn start(wake: Wake) -> Result<Self, String> {
        let (jobs, requests) = mpsc::channel();
        let worker_wake = Arc::clone(&wake);
        std::thread::Builder::new()
            .name("barehand-workbench".to_owned())
            .spawn(move || serve(requests, worker_wake))
            .map_err(|error| format!("Could not start the background reader: {error}"))?;
        Ok(Self { jobs, wake })
    }

    /// The host's wake, for a view that lands its result itself.
    pub(super) fn waker(&self) -> Wake {
        Arc::clone(&self.wake)
    }

    /// Queue a job that ends by writing its view's slot; the worker then wakes the window.
    pub(super) fn push(&mut self, job: Compute) {
        self.push_cancellable(job);
    }

    /// Queue a job whose owner can cancel it before it starts (a view that moved on).
    pub(super) fn push_cancellable(&mut self, job: Compute) -> Arc<AtomicBool> {
        let stale = Arc::new(AtomicBool::new(false));
        if self
            .jobs
            .send(Request {
                job,
                stale: Arc::clone(&stale),
            })
            .is_err()
        {
            (self.wake)();
        }
        stale
    }
}

/// Run jobs in order on this thread. A job that panics lands nothing; its slot stays empty, so
/// the owner keeps drawing what it had and never waits on a job that will not arrive.
fn serve(requests: Receiver<Request>, wake: Wake) {
    while let Ok(request) = requests.recv() {
        if !request.stale.load(Ordering::Relaxed) {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(request.job));
        }
        wake();
    }
}

/// Where a queued job's value lands.
///
/// The owner keeps drawing its own value; a job's run stores its result in the slot and wakes
/// the window, and the owner takes it before drawing the next frame. A job whose owner moved on
/// still stores its result, and the owner simply never asks for it.
pub(super) struct Slot<T>(Arc<Mutex<Option<T>>>);

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }
}

impl<T: Send + 'static> Slot<T> {
    /// An empty slot: nothing has landed.
    pub(super) fn empty() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }

    /// Empty the slot and hand the job the box its result is stored in.
    pub(super) fn fill(&self) -> Box<dyn FnOnce(T) + Send> {
        let boxed = Arc::clone(&self.0);
        if let Ok(mut held) = boxed.lock() {
            *held = None;
        }
        Box::new(move |value| {
            if let Ok(mut held) = boxed.lock() {
                *held = Some(value);
            }
        })
    }

    /// The landed value, if any. The owner replaces its own state with it.
    pub(super) fn take(&self) -> Option<T> {
        self.0.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// A small worker mailbox. Results and disconnects wake the UI, including on panic.
/// Dropping the owner cancels the operation without joining on the window thread.
pub(super) struct Worker<T> {
    cancel: CancelToken,
    result: Receiver<T>,
}

pub(super) struct WorkerSender<T> {
    sender: Option<mpsc::SyncSender<T>>,
    ctx: Context,
}

impl<T> WorkerSender<T> {
    pub fn send(&self, value: T) -> Result<(), mpsc::SendError<T>> {
        let result = self.sender.as_ref().expect("sender is live until drop").send(value);
        self.ctx.request_repaint();
        result
    }
}

impl<T> Drop for WorkerSender<T> {
    fn drop(&mut self) {
        // Disconnect before waking: the receiving frame must be able to observe completion.
        self.sender.take();
        self.ctx.request_repaint();
    }
}

impl<T: Send + 'static> Worker<T> {
    pub fn spawn(
        ctx: &Context,
        name: &str,
        work: impl FnOnce(&CancelToken, WorkerSender<T>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let (sender, result) = mpsc::sync_channel(2);
        let sender = WorkerSender {
            sender: Some(sender),
            ctx: ctx.clone(),
        };
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || work(&worker_cancel, sender))?;
        Ok(Self { cancel, result })
    }
}

impl<T> Worker<T> {
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.result.try_recv()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Snapshot<T> {
    pub value: Option<Arc<T>>,
    pub error: Option<String>,
    job: Option<Worker<std::io::Result<T>>>,
}

impl<T> Default for Snapshot<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
            job: None,
        }
    }
}

impl<T: Send + 'static> Snapshot<T> {
    /// Re-read on the next update. The value stays readable until the refresh lands, so a page
    /// that refreshes still paints its rows instead of a placeholder. A cancelled reader stays
    /// owned until it exits, including across closing and reopening its view.
    pub fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel();
        }
        self.poll();
    }

    /// Drop the value and the error, so a view that no longer owns this data starts empty.
    pub fn clear(&mut self) {
        self.invalidate();
        self.value = None;
        self.error = None;
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(std::io::Error::other("the background reader stopped")),
        };
        if !job.cancelled() {
            match result {
                Ok(value) => self.value = Some(Arc::new(value)),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        self.job = None;
    }

    pub fn ready(&self) -> bool {
        self.value.is_some() || self.error.is_some()
    }

    /// Start a read unless one is already running or its result is known. The read receives the
    /// value still on screen, so a refresh can keep work it has already proven unchanged.
    pub fn update(
        &mut self,
        ctx: &Context,
        load: impl FnOnce(Option<&T>, &CancelToken) -> std::io::Result<T> + Send + 'static,
    ) where
        T: Sync + 'static,
    {
        self.poll();
        if self.job.is_some() || self.value.is_some() || self.error.is_some() {
            return;
        }
        let previous = self.value.clone();
        match Worker::spawn(ctx, "barehand-snapshot", move |cancel, sender| {
            let result = load(previous.as_deref(), cancel);
            if !cancel.is_cancelled() {
                let _ = sender.send(result);
            }
        }) {
            Ok(job) => self.job = Some(job),
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn until(mut ready: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < until, "worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn worker_bounds_its_mailbox_and_drop_releases_a_blocked_sender() {
        let ctx = Context::default();
        let (sent, received) = mpsc::channel();
        let (done, exited) = mpsc::channel();
        let worker = Worker::spawn(&ctx, "test-bounded-worker", move |cancel, sender| {
            sender.send(1).unwrap();
            sender.send(2).unwrap();
            sent.send(()).unwrap();
            assert!(sender.send(3).is_err());
            done.send(cancel.is_cancelled()).unwrap();
        })
        .unwrap();
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(exited.try_recv().is_err());
        drop(worker);
        assert!(exited.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn pending_worker_does_not_schedule_repaints_and_completion_wakes() {
        let ctx = Context::default();
        let (release, blocked) = mpsc::channel();
        let (wake, woke) = mpsc::channel();
        let worker = Worker::spawn(&ctx, "test-worker-wake", move |_, sender| {
            blocked.recv().unwrap();
            sender.send(7).unwrap();
        })
        .unwrap();
        for _ in 0..4 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
                assert!(matches!(worker.try_recv(), Err(TryRecvError::Empty)));
            });
            output.textures_delta.clear();
        }
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        assert!(output.viewport_output[&egui::ViewportId::ROOT].repaint_delay > Duration::from_secs(1));
        output.textures_delta.clear();
        ctx.set_request_repaint_callback(move |_| {
            let _ = wake.send(());
        });
        release.send(()).unwrap();
        woke.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(worker.try_recv().unwrap(), 7);
    }

    #[test]
    fn invalidation_keeps_the_rows_visible_until_the_refresh_lands() {
        let ctx = Context::default();
        let mut state: Snapshot<Vec<u32>> = Snapshot::default();
        state.update(&ctx, |_, _| Ok(vec![1]));
        until(|| {
            state.poll();
            state.ready()
        });
        // A ready snapshot starts no reader, and its rows stay readable.
        state.invalidate();
        state.update(&ctx, |_, _| panic!("a ready snapshot re-read itself"));
        assert_eq!(state.value.as_deref().map(Vec::as_slice), Some(&[1][..]));
        // A refresh computes against the rows it was given.
        state.clear();
        state.update(&ctx, |previous, _| {
            Ok(vec![previous.map_or(0, |rows| rows.len()) as u32 + 2])
        });
        until(|| {
            state.poll();
            state.value.as_deref().map(Vec::as_slice) == Some(&[2][..])
        });
    }

    #[test]
    fn failure_stays_quiet_until_explicitly_cleared() {
        let ctx = Context::default();
        let mut state = Snapshot::<()>::default();
        state.update(&ctx, |_, _| Err(std::io::Error::other("unavailable")));
        until(|| {
            state.poll();
            state.error.is_some()
        });
        state.update(&ctx, |_, _| panic!("failed jobs must not spin"));
        assert_eq!(state.error.as_deref(), Some("unavailable"));
        state.clear();
        state.update(&ctx, |_, _| Ok(()));
        until(|| {
            state.poll();
            state.value.is_some()
        });
    }

    #[test]
    fn worker_panic_wakes_the_host_and_becomes_a_stable_error() {
        let ctx = Context::default();
        let (wake, woke) = mpsc::channel();
        ctx.set_request_repaint_callback(move |_| {
            let _ = wake.send(());
        });
        let mut state = Snapshot::<()>::default();
        state.update(&ctx, |_, _| panic!("injected loader failure"));
        woke.recv_timeout(Duration::from_secs(5)).unwrap();
        until(|| {
            state.poll();
            state.error.is_some()
        });
        assert_eq!(state.error.as_deref(), Some("the background reader stopped"));
        state.update(&ctx, |_, _| panic!("failed worker restarted"));
    }

    #[test]
    fn dropping_the_owner_cancels_its_worker() {
        let ctx = Context::default();
        let mut state = Snapshot::<()>::default();
        let (done, result) = mpsc::channel();
        state.update(&ctx, move |_, cancel| {
            done.send(cancel.wait_timeout(Duration::from_secs(5))).unwrap();
            Ok(())
        });
        drop(state);
        assert!(result.recv_timeout(Duration::from_secs(5)).unwrap());
    }
}
