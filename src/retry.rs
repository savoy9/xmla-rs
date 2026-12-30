//! Decides whether a failed request is sent again, and waits before it is.

use crate::{ConnectOptions, Error, Result};
use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// A network that keeps failing is not worth the whole retry time.
const NETWORK_RETRIES: u32 = 3;

/// A request that failed and is about to be sent again. See
/// [`ConnectOptions::on_retry`](crate::ConnectOptions::on_retry).
#[derive(Debug)]
#[non_exhaustive]
pub struct Retry {
    /// Why the last attempt failed.
    pub cause: Error,
    /// How long the driver waits before the next attempt.
    pub delay: Duration,
    /// Whether the engine may have run the failed attempt, so that the request may run twice.
    pub may_have_run: bool,
}

/// When a request may be sent again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Repeat {
    Never,
    /// Only if the failed attempt did not run.
    IfNotRun,
    /// Running it twice does no harm.
    Always,
}

/// The retry settings of a connection, and the signal that ends its waits.
pub(crate) struct Retrier {
    options: ConnectOptions,
    shared: Mutex<Option<Budget>>,
    /// Counts cancels.
    cancels: Mutex<u64>,
    cancelled: Condvar,
}

type Budget = Arc<Mutex<Duration>>;

pub(crate) struct SharedBudget<'a>(&'a Retrier);

impl SharedBudget<'_> {
    /// Trace startup shares the call's wait budget, but stopping the subscriber
    /// must not cancel requests on the query connection.
    pub(crate) fn independent_retrier(&self) -> Arc<Retrier> {
        let retrier = Retrier::new(&self.0.options);
        *retrier
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self
            .0
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        retrier
    }
}

impl Drop for SharedBudget<'_> {
    fn drop(&mut self) {
        *self.0.shared.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl Retrier {
    pub(crate) fn new(options: &ConnectOptions) -> Arc<Self> {
        Arc::new(Self {
            options: options.clone(),
            shared: Mutex::default(),
            cancels: Mutex::default(),
            cancelled: Condvar::new(),
        })
    }

    /// One public call can contain several exchanges, e.g. discovery and BeginSession.
    pub(crate) fn share_budget(&self) -> SharedBudget<'_> {
        *self.shared.lock().unwrap_or_else(PoisonError::into_inner) = Some(Budget::default());
        SharedBudget(self)
    }

    pub(crate) fn start(&self, repeat: Repeat) -> Attempts<'_> {
        Attempts {
            retrier: self,
            deadline: None,
            repeat,
            cancels: self.cancels(),
            retries: 0,
            waited: self
                .shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
                .unwrap_or_default(),
        }
    }

    /// Stops requests that already started from being sent again.
    pub(crate) fn cancel(&self) {
        *self.cancels.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.cancelled.notify_all();
    }

    /// Tells the caller about a retry.
    pub(crate) fn report(&self, retry: &Retry) {
        if let Some(callback) = &self.options.on_retry {
            callback.0(retry);
        }
    }

    fn cancels(&self) -> u64 {
        *self.cancels.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The attempts at one request.
pub(crate) struct Attempts<'a> {
    retrier: &'a Retrier,
    deadline: Option<Instant>,
    repeat: Repeat,
    cancels: u64,
    retries: u32,
    waited: Budget,
}

impl Attempts<'_> {
    pub(crate) fn until(mut self, deadline: Option<Instant>) -> Self {
        self.deadline = deadline;
        self
    }

    /// New backoff sequence, same cancellation snapshot and remaining wait budget.
    pub(crate) fn nested(&self, repeat: Repeat) -> Attempts<'_> {
        Attempts {
            retrier: self.retrier,
            deadline: self.deadline,
            repeat,
            cancels: self.cancels,
            retries: 0,
            waited: self.waited.clone(),
        }
    }

    pub(crate) fn repeat(&self) -> Repeat {
        self.repeat
    }

    pub(crate) fn report(&self, retry: &Retry) {
        self.retrier.report(retry);
    }

    /// Waits until the request should be sent again, or returns the error if it should not.
    pub(crate) fn after(&mut self, cause: Error) -> Result<()> {
        let (may_have_run, asked, limit) = match &cause {
            Error::Http {
                status: 429,
                retry_after,
                ..
            } => (false, *retry_after, u32::MAX),
            // We don't know whether this can stop a request that is already running.
            Error::Server(e) if e.is_throttled() => (true, None, u32::MAX),
            Error::Http {
                status: 502..=504,
                retry_after,
                ..
            } => (true, *retry_after, NETWORK_RETRIES),
            Error::Network {
                may_have_run,
                source,
                ..
            } if is_passing(source.as_ref()) => (*may_have_run, None, NETWORK_RETRIES),
            _ => return Err(cause),
        };
        let is_allowed = match self.repeat {
            Repeat::Never => false,
            Repeat::IfNotRun => !may_have_run,
            Repeat::Always => true,
        };
        let backoff = Duration::from_secs(1 << self.retries.min(16));
        let delay = asked.unwrap_or_default().max(backoff);
        if !is_allowed || self.retries >= limit || self.is_cancelled() {
            return Err(cause);
        }
        {
            let mut waited = self.waited.lock().unwrap_or_else(PoisonError::into_inner);
            if delay > self.retrier.options.retry_time.saturating_sub(*waited) {
                return Err(cause);
            }
            *waited += delay;
        }
        self.retries += 1;
        let retry = Retry {
            cause,
            delay,
            may_have_run,
        };
        self.retrier.report(&retry);
        let cancels = self.retrier.cancels.lock();
        let cancels = cancels.unwrap_or_else(PoisonError::into_inner);
        let wait_for = self.deadline.map_or(delay, |at| {
            delay.min(at.saturating_duration_since(Instant::now()))
        });
        let wait = self
            .retrier
            .cancelled
            .wait_timeout_while(cancels, wait_for, |now| *now == self.cancels);
        drop(wait);
        if self.is_cancelled() {
            return Err(retry.cause);
        }
        Ok(())
    }

    /// Whether anything was cancelled since the request started.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.retrier.cancels() != self.cancels
            || self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "request cancelled before sending",
            )
            .into());
        }
        Ok(())
    }
}

/// Whether the same request could work a moment later. A reply that took too long is left out,
/// because the request could still be running.
fn is_passing(source: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    use ureq::{Error as E, Timeout};
    match source.downcast_ref() {
        // This kind is a certificate or TLS problem.
        Some(E::Io(e)) => e.kind() != std::io::ErrorKind::InvalidData,
        Some(E::HostNotFound | E::ConnectionFailed) => true,
        Some(E::Timeout(at)) => matches!(at, Timeout::Resolve | Timeout::Connect),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, time::Instant};

    fn throttled(seconds: u64) -> Error {
        Error::Http {
            step: "test",
            status: 429,
            code: None,
            retry_after: Some(Duration::from_secs(seconds)),
        }
    }

    #[test]
    fn waits_are_limited_in_total() {
        let options = ConnectOptions::default().retry_time(Duration::from_secs(1));
        let retrier = Retrier::new(&options);
        let mut attempts = retrier.start(Repeat::IfNotRun);
        assert!(attempts.after(throttled(2)).is_err(), "too long a wait");
        assert!(attempts.after(throttled(0)).is_ok());
        assert!(attempts.after(throttled(0)).is_err(), "no time left");
    }

    #[test]
    fn a_cancel_ends_the_wait() {
        let retrier = Retrier::new(&ConnectOptions::default());
        retrier.cancel();
        let mut attempts = retrier.start(Repeat::Always);
        let start = Instant::now();
        thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                retrier.cancel();
            });
            assert!(matches!(
                attempts.after(throttled(30)),
                Err(Error::Http { status: 429, .. })
            ));
        });
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(attempts.after(throttled(0)).is_err(), "still cancelled");
    }
}
