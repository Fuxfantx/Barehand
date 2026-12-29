//! Cooperative cancellation shared by a UI stop button, the delegate's Ctrl+C handler and the
//! network/shell workers.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    lock: Mutex<()>,
    wake: Condvar,
    parent: Option<Arc<Inner>>,
    deadline: Option<Instant>,
}

/// A cheap clone that signals the same cancellation flag.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

impl CancelToken {
    /// A fresh, not-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// A single monotonic budget shared by this operation and all its children. No timer
    /// thread is needed: both polling and blocking waits observe the same deadline.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                deadline: Instant::now().checked_add(timeout),
                ..Inner::default()
            }),
        }
    }

    /// Limit a blocking wait to the remaining operation budget, if any.
    pub fn limit_wait(&self, wait: Duration) -> Duration {
        self.inner
            .deadline
            .map_or(wait, |end| wait.min(end.saturating_duration_since(Instant::now())))
    }

    /// A separately stoppable operation which also observes this token's cancellation.
    /// No subscriber list is retained on the parent, so repeated operations do not grow it.
    pub fn child_token(&self) -> Self {
        self.child_with_deadline(self.inner.deadline)
    }

    /// Bound one attempt without spending its parent's cancellation token. A child can only
    /// shorten a deadline, never revive an expired or explicitly cancelled operation.
    pub fn child_with_timeout(&self, timeout: Duration) -> Self {
        let attempt = Instant::now().checked_add(timeout);
        self.child_with_deadline(self.inner.deadline.into_iter().chain(attempt).min())
    }

    fn child_with_deadline(&self, deadline: Option<Instant>) -> Self {
        Self {
            inner: Arc::new(Inner {
                parent: Some(Arc::clone(&self.inner)),
                deadline,
                ..Inner::default()
            }),
        }
    }

    /// Match an asynchronous receipt to the exact operation, including after a timeout.
    pub fn same_operation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Signal every holder. Idempotent and callable from any thread.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Recheck external predicates on this token without cancelling its operation.
    /// Update and unlock the predicate's state before waking the token.
    pub fn wake(&self) {
        let _guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.wake.notify_all();
    }

    /// True once cancelled explicitly or the operation's deadline has passed.
    pub fn is_cancelled(&self) -> bool {
        if self.inner.deadline.is_some_and(|end| Instant::now() >= end) {
            return true;
        }
        let mut inner = self.inner.as_ref();
        loop {
            if inner.cancelled.load(Ordering::SeqCst) {
                return true;
            }
            match inner.parent.as_deref() {
                Some(parent) => inner = parent,
                None => return false,
            }
        }
    }

    /// Wait up to `timeout` for a cancellation. Returns true when cancelled.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        self.wait_while(timeout, || true)
    }

    /// Wait until cancelled (true), the predicate becomes false, or the timeout expires.
    /// Checking under the same lock used by `wake` prevents a lost notification.
    pub fn wait_while(&self, timeout: Duration, mut pending: impl FnMut() -> bool) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let started = Instant::now();
        let mut guard = self.inner.lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.is_cancelled() {
                return true;
            }
            let remaining = self.limit_wait(timeout.saturating_sub(started.elapsed()));
            if remaining.is_zero() || !pending() {
                return self.is_cancelled();
            }
            // A child has its own condvar (so it can be stopped independently). Poll its parent
            // at a bounded interval instead of registering callbacks/children that need pruning.
            let wait = if self.inner.parent.is_some() {
                remaining.min(Duration::from_millis(50))
            } else {
                remaining
            };
            let (next, _) = self
                .inner
                .wake
                .wait_timeout(guard, wait)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_out_an_attempt_does_not_cancel_the_next_one() {
        let parent = CancelToken::new();
        assert!(parent.child_with_timeout(Duration::ZERO).is_cancelled());
        let next = parent.child_with_timeout(Duration::from_secs(60));
        assert!(!next.is_cancelled());
        parent.cancel();
        assert!(next.is_cancelled());
        let expired = CancelToken::with_timeout(Duration::ZERO);
        assert!(expired.child_with_timeout(Duration::from_secs(60)).is_cancelled());
    }

    #[test]
    fn deadline_bounds_waits_and_is_inherited_not_restarted() {
        let token = CancelToken::with_timeout(Duration::from_millis(20));
        let child = token.child_token();
        assert!(token.limit_wait(Duration::from_secs(5)) <= Duration::from_millis(20));
        assert!(child.wait_timeout(Duration::from_secs(2)));
        assert!(token.is_cancelled());
        assert!(token.child_token().is_cancelled());
        assert!(CancelToken::with_timeout(Duration::ZERO).is_cancelled());
        let plain = CancelToken::new();
        assert_eq!(plain.limit_wait(Duration::MAX), Duration::MAX);
    }

    #[test]
    fn child_cancellation_is_one_way_and_observes_parent_during_wait() {
        let parent = CancelToken::new();
        let child = parent.child_token();
        child.cancel();
        assert!(child.is_cancelled());
        assert!(!parent.is_cancelled());
        let child = parent.child_token();
        let grandchild = child.child_token();
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            assert!(grandchild.wait_timeout(Duration::from_secs(10)));
            started.elapsed()
        });
        parent.cancel();
        assert!(child.is_cancelled());
        assert!(waiter.join().unwrap() < Duration::from_secs(1));
        assert!(parent.child_token().is_cancelled());
    }

    #[test]
    fn repeated_child_operations_do_not_accumulate_parent_state() {
        let parent = CancelToken::new();
        for _ in 0..20_000 {
            let child = parent.child_token();
            child.cancel();
            assert!(!parent.is_cancelled());
        }
        assert_eq!(Arc::strong_count(&parent.inner), 1);
        let child = parent.child_token();
        parent.cancel();
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancellation_wakes_a_waiter() {
        let token = CancelToken::new();
        let other = token.clone();
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            let cancelled = other.wait_timeout(Duration::from_secs(5));
            (cancelled, start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(40));
        token.cancel();
        let (cancelled, elapsed) = handle.join().unwrap();
        assert!(cancelled);
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn a_plain_wait_times_out() {
        let token = CancelToken::new();
        assert!(!token.wait_timeout(Duration::from_millis(10)));
        assert!(!token.is_cancelled());
    }
}
