use super::{Error, Instant, Repeat, Result, Trace, mpsc, thread};

// Opening a socket, renewing a token and joining a subscriber can all block
// outside a transport timeout. Only the worker owns that work. A rendezvous
// keeps a late Trace (and its blocking Drop) on the worker, never in a queue.
pub(crate) fn run_until<T: Send + 'static>(
    deadline: Instant,
    expired: impl FnOnce() -> Error,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::sync_channel(0);
    thread::Builder::new()
        .name("xmla-trace".into())
        .spawn(move || {
            let result = work();
            if Instant::now() < deadline {
                let _ = tx.send(result);
            }
        })?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() < deadline => {
            Err(Error::IncompleteTrace("trace management worker panicked"))
        }
        Err(_) => Err(expired()),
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
