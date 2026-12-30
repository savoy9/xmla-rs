use super::{CANCEL_POLL, Error, Instant, Registration, Repeat, Result, Trace, mpsc, thread};

// Opening a socket, renewing a token and joining a subscriber can all block
// outside a transport timeout. Only the worker owns that work. A rendezvous
// keeps a late Trace (and its blocking Drop) on the worker, never in a queue.
pub(crate) fn run_until<T: Send + 'static>(
    deadline: Instant,
    expired: impl FnOnce() -> Error,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    run_until_or_cancel(deadline, expired, None, work)
}

pub(crate) fn run_until_or_cancel<T: Send + 'static>(
    deadline: Instant,
    expired: impl FnOnce() -> Error,
    startup: Option<&Registration>,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let startup = startup.filter(|owner| owner.cancellation.is_some());
    if let Some(owner) = startup {
        owner.check_cancelled()?;
    }
    let (tx, rx) = mpsc::sync_channel(0);
    thread::Builder::new()
        .name("xmla-trace".into())
        .spawn(move || {
            let result = work();
            if Instant::now() < deadline {
                let _ = tx.send(result);
            }
        })?;
    loop {
        let mut wait = deadline.saturating_duration_since(Instant::now());
        if let Some(owner) = startup {
            if let Err(error) = owner.check_cancelled() {
                owner.retrier.cancel();
                return Err(error);
            }
            wait = wait.min(CANCEL_POLL);
        }
        match rx.recv_timeout(wait) {
            Ok(result) => return result,
            Err(_) if Instant::now() >= deadline => return Err(expired()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Error::IncompleteTrace("trace management worker panicked"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

impl Trace {
    /// Like [`Self::stop`], but bounds the wait for interruption, deletion and
    /// worker exit. Consumes the handle even on timeout. On [`Error::TraceDeadline`]
    /// retain any returned ID for recovery; a pending delete may still complete.
    pub fn stop_until(mut self, deadline: Instant) -> Result<()> {
        let registration = self.registration.clone();
        // Do not run Drop's unbounded retry on timeout or thread creation failure.
        self.cleanup_on_drop = false;
        run_until(
            deadline,
            || registration.deadline_error(),
            move || {
                let removed = self.registration.remove(Repeat::IfNotRun, Some(deadline));
                // Interruption normally ends the stream with a read error.
                let _ = self.join();
                removed
            },
        )
    }
}
