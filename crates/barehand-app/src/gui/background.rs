//! Background reads for the window's views: a queued job runs on the host's single worker
//! thread and stores its outcome in a [`Slot`] the owner reads before drawing. Completion wakes
//! the host; idle views never poll, and no view waits on a disk, a listing or a child process.

use barehand_agent::{FileStamp, current_stamp};
use barehand_core::CancelToken;
use egui::Context;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};

/// One queued computation. It runs on the worker: it stores its result in the view's [`Slot`]
/// and wakes the window, so the frame that asked shows it.
type Compute = Box<dyn FnOnce(&AtomicBool) + Send>;

/// The host's sink used to wake the window once per finished job.
pub(super) type Wake = Arc<dyn Fn() + Send + Sync>;

/// A job, and whether its result can simply be dropped because nobody is waiting for it.
struct Request {
    job: Compute,
    /// True when the job was replaced or its owner moved on: the result is pointless now.
    stale: Arc<AtomicBool>,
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

    fn enqueue(&self, request: Request) {
        if self.jobs.send(request).is_err() {
            (self.wake)();
        }
    }
}

/// Run jobs in order on this thread. A job that panics lands nothing; its slot stays empty, so
/// the owner keeps drawing what it had and never waits on a job that will not arrive.
fn serve(requests: Receiver<Request>, wake: Wake) {
    while let Ok(request) = requests.recv() {
        if request.stale.load(Ordering::Relaxed) {
            continue;
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (request.job)(&request.stale)));
        wake();
    }
}

/// Where a queued job's value lands.
///
/// Each request has a single producer. Replacing the receiver detaches even a running job:
/// a late result from the previous directory cannot become the answer to the new request.
pub(super) struct Slot<T> {
    receiver: Option<Receiver<T>>,
    stale: Option<Arc<AtomicBool>>,
}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        if let Some(stale) = &self.stale {
            stale.store(true, Ordering::Relaxed);
        }
    }
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            receiver: None,
            stale: None,
        }
    }
}

impl<T: Send + 'static> Slot<T> {
    /// An empty slot: nothing has landed.
    pub(super) fn empty() -> Self {
        Self::default()
    }

    pub(super) fn pending(&self) -> bool {
        self.receiver.is_some()
    }

    /// Results and cancellation share an owner. Replacing or dropping a slot skips
    /// the queued read, and a running directory walk can check the same flag.
    pub(super) fn request(&mut self, queue: &Queue, read: impl FnOnce(&AtomicBool) -> T + Send + 'static) {
        let land = self.fill();
        let stale = Arc::new(AtomicBool::new(false));
        self.stale = Some(stale.clone());
        queue.enqueue(Request {
            stale,
            job: Box::new(move |cancel| land(read(cancel))),
        });
    }

    #[cfg(test)]
    pub(super) fn ticket(&self) -> Option<Arc<AtomicBool>> {
        self.stale.clone()
    }

    /// The only send always fits. The closure lives inline in the queued job.
    pub(super) fn fill(&mut self) -> impl FnOnce(T) + Send + use<T> {
        let (sender, receiver) = mpsc::sync_channel(1);
        *self = Self {
            receiver: Some(receiver),
            stale: None,
        };
        move |value| {
            let _ = sender.send(value);
        }
    }

    /// The landed value, if any. The owner replaces its own state with it.
    pub(super) fn take(&mut self) -> Option<T> {
        let result = self.receiver.as_ref()?.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return None;
        }
        *self = Self::empty();
        result.ok()
    }
}

/// Watches one session file only while its view is active. The first sample comes
/// after arming the directory notification, so opening a view cannot lose a save.
#[derive(Default)]
pub(super) struct FileWatch {
    worker: Option<Worker<()>>,
    pending: LatestStamp,
    // Unseen and observed missing are different: deletion is itself a revision.
    seen: Option<Option<FileStamp>>,
}

/// A watch reports state, not an event log. Never block the directory thread on a
/// full channel during a slow decode; publish only the newest revision. The lock
/// covers a single Copy swap, never file IO or a callback into the UI.
#[derive(Clone, Default)]
struct LatestStamp(Arc<Mutex<Option<Option<FileStamp>>>>);

impl LatestStamp {
    fn replace(&self, next: Option<Option<FileStamp>>) -> Option<Option<FileStamp>> {
        std::mem::replace(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()), next)
    }
}

impl FileWatch {
    pub fn stop(&mut self) {
        self.worker = None;
    }

    #[cfg(test)]
    pub fn running(&self) -> bool {
        self.worker.is_some()
    }

    pub fn stamp(&self) -> Option<FileStamp> {
        self.seen.flatten()
    }

    pub fn changed(&mut self, ctx: &Context, dir: &Path, name: &'static str) -> std::io::Result<bool> {
        if self.worker.is_none() {
            let dir = dir.to_owned();
            let path = dir.join(name);
            // A stopped watcher may still be in its final callback. It must
            // never publish into the mailbox of a newly opened view.
            self.pending = LatestStamp::default();
            let pending = self.pending.clone();
            let mut last = self.seen;
            self.worker = Some(Worker::spawn(ctx, "barehand-file-watch", move |cancel, tx| {
                barehand_platform::system::watch_directory(&dir, cancel, || {
                    let stamp = current_stamp(&path);
                    if last == Some(stamp) {
                        return true;
                    }
                    last = Some(stamp);
                    if pending.replace(Some(stamp)).is_none() {
                        tx.ctx.request_repaint();
                    }
                    true
                });
            })?);
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|w| matches!(w.try_recv(), Err(TryRecvError::Disconnected)))
        {
            self.stop();
            return Err(std::io::Error::other("File watcher stopped unexpectedly."));
        }
        let before = self.seen;
        if let Some(stamp) = self.pending.replace(None) {
            self.seen = Some(stamp);
        }
        Ok(self.seen != before)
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
    /// One result per read. Cancelling a stale query must not publish its partial list.
    pub fn read(
        ctx: &Context,
        name: &str,
        load: impl FnOnce(&CancelToken) -> T + Send + 'static,
    ) -> std::io::Result<Self> {
        Self::spawn(ctx, name, move |cancel, sender| {
            let result = load(cancel);
            if !cancel.is_cancelled() {
                let _ = sender.send(result);
            }
        })
    }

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
    #[cfg(test)]
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Result<T, mpsc::RecvTimeoutError> {
        self.result.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.result.try_recv()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Shutdown barrier for a single-result writer. Never use this on a live frame or
    /// for jobs that can require an answer from the host.
    pub fn finish_writer(self) -> Option<T> {
        self.result.recv().ok()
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
    /// A displayed value may still be useful while a replacement is due or in flight.
    dirty: bool,
    job: Option<Worker<std::io::Result<T>>>,
}

impl<T> Default for Snapshot<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
            dirty: true,
            job: None,
        }
    }
}

impl<T: Send + 'static> Snapshot<T> {
    /// Re-read on the next update. The value stays readable until the refresh lands, so a page
    /// that refreshes still paints its rows instead of a placeholder. A cancelled reader stays
    /// owned until it exits, including across closing and reopening its view.
    pub fn invalidate(&mut self) {
        self.dirty = true;
        self.error = None;
        if let Some(job) = &self.job {
            job.cancel();
        }
        self.poll();
    }

    /// Drop the value and the error, so a view that no longer owns this data starts empty.
    pub fn clear(&mut self) {
        self.invalidate();
        self.value = None;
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
                Err(error) => self.fail(error),
            }
        }
        self.job = None;
    }

    fn fail(&mut self, error: std::io::Error) {
        // Do not leave stale actions visible in place of the refresh error.
        self.value = None;
        self.error = Some(error.to_string());
    }

    /// Poll before preparing potentially expensive inputs for the next read.
    pub fn needs_load(&mut self) -> bool {
        self.poll();
        self.dirty && self.job.is_none()
    }

    pub fn pending(&self) -> bool {
        self.dirty || self.job.is_some()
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
        if !self.needs_load() {
            return;
        }
        self.dirty = false;
        let previous = self.value.clone();
        match Worker::read(ctx, "barehand-snapshot", move |cancel| {
            load(previous.as_deref(), cancel)
        }) {
            Ok(job) => self.job = Some(job),
            Err(error) => self.fail(error),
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
    fn slot_cancels_both_running_and_not_yet_started_reads() {
        let queue = Queue::start(Arc::new(|| {})).unwrap();
        let mut slot = Slot::empty();
        let (entered, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (result, observed) = mpsc::channel();
        slot.request(&queue, move |cancel| {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            result.send(cancel.load(Ordering::Relaxed)).unwrap();
            1
        });
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        let (called, obsolete) = mpsc::channel();
        slot.request(&queue, move |_| {
            called.send(()).unwrap();
            2
        });
        slot.request(&queue, |_| 3);
        release.send(()).unwrap();
        assert!(observed.recv_timeout(Duration::from_secs(5)).unwrap());
        until(|| slot.take() == Some(3));
        assert!(matches!(obsolete.try_recv(), Err(TryRecvError::Disconnected)));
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
    fn replacing_a_slot_rejects_old_results_even_if_the_old_job_is_running() {
        let mut slot = Slot::empty();
        let old = slot.fill();
        let new = slot.fill();
        old(1);
        assert_eq!(slot.take(), None);
        new(2);
        assert_eq!(slot.take(), Some(2));
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn invalidation_keeps_the_rows_visible_until_the_refresh_lands() {
        let ctx = Context::default();
        let mut state: Snapshot<Vec<u32>> = Snapshot::default();
        state.update(&ctx, |_, _| Ok(vec![1]));
        until(|| {
            state.poll();
            state.value.is_some()
        });
        state.update(&ctx, |_, _| panic!("a ready snapshot re-read itself"));
        state.invalidate();
        assert!(state.needs_load());
        state.update(&ctx, |previous, _| Ok(vec![previous.unwrap()[0] + 1]));
        assert_eq!(state.value.as_deref().map(Vec::as_slice), Some(&[1][..]));
        until(|| {
            state.poll();
            state.value.as_deref().map(Vec::as_slice) == Some(&[2][..])
        });
        assert!(!state.needs_load());
    }

    #[test]
    fn cancelled_snapshot_does_not_publish_or_swallow_the_next_refresh() {
        let ctx = Context::default();
        let mut state = Snapshot::default();
        let (release, blocked) = mpsc::channel();
        state.update(&ctx, move |_, _| {
            blocked.recv().unwrap();
            Ok(1)
        });
        state.invalidate();
        assert!(!state.needs_load());
        release.send(()).unwrap();
        until(|| state.needs_load());
        assert!(state.value.is_none());
        state.update(&ctx, |_, _| Ok(2));
        until(|| {
            state.poll();
            state.value.as_deref() == Some(&2)
        });
        state.invalidate();
        state.update(&ctx, |_, _| Err(std::io::Error::other("gone")));
        until(|| {
            state.poll();
            state.error.is_some()
        });
        assert!(state.value.is_none());
        assert!(!state.needs_load());
        state.invalidate();
        assert!(state.needs_load());
        assert!(state.error.is_none());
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
