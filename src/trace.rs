//! Short-lived traces for a single query session.
//!
//! Tracing creates a server object and can slow the engine. It isn't available
//! under View As. Discard the measurement if any step fails.
//!
//! ```no_run
//! use xmla_rs::{Connection, trace::{ActivityId, EventClass::*}};
//! use std::time::Duration;
//!
//! # fn run(connection: &mut Connection) -> xmla_rs::Result<()> {
//! let mut trace = connection.start_trace(&[QueryBegin, QueryEnd, DaxQueryPlan])?;
//! let id = ActivityId::new_v4();
//! let (result, events) = std::thread::scope(|scope| {
//!     let collector = scope.spawn(|| trace.query_events(id, Duration::from_secs(300)));
//!     let result = connection.query_with_activity("EVALUATE {1}", id);
//!     (result, collector.join().unwrap())
//! });
//! trace.stop()?;
//! let (result, events) = (result?, events?);
//! # Ok(())
//! # }
//! ```
//!
//! Collect concurrently so the bounded event buffer drains during execution.
//! The collection timeout includes the query itself and the last events.
//! The trace filters by session. When subscribing to ExecutionMetrics it also
//! accepts the application name, because those events have no SessionID.
//! Give this connection a unique application name to avoid capturing other sessions.
//! Do not log events, even for failed queries. Raw fields can contain DAX,
//! model data and identities.
//!
//! A trace requests a five-minute server stop time. This does **not** delete it.
//! Always stop explicitly to see deletion errors. Drop also attempts deletion,
//! but cannot help after a process kill. Save the ID before creation with
//! [`Connection::start_trace_with_id`](crate::Connection::start_trace_with_id).
//! Use [`Connection::traces`](crate::Connection::traces)
//! and [`Connection::delete_trace`](crate::Connection::delete_trace) for abandoned traces.

mod deadline;
pub(crate) use deadline::{run_until, run_until_or_cancel};
mod event;
mod metadata;
#[cfg(test)]
mod tests;

pub use event::{EventClass, TraceEvent};
pub use metadata::TraceInfo;
pub(crate) use metadata::list;
pub use uuid::Uuid as ActivityId;

use crate::{
    Error, Result, ResultEvent, Rowset,
    retry::{Attempts, Repeat, Retrier},
    soap::{Context, ENGINE, Session, escape},
    transport::{Interrupt, Route, exchange, stream},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const PREFIX: &str = "xmla-rs-";
const LIFETIME: Duration = Duration::from_secs(300);
const CANCEL_POLL: Duration = Duration::from_millis(10);

/// One-way signal for interrupting trace startup. Clone it for another thread.
/// Cancelling after startup does not stop an active subscription.
#[derive(Clone, Default)]
pub struct TraceCancellation(Arc<AtomicBool>);

impl TraceCancellation {
    /// Cancels current and future starts using this signal.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub(crate) fn delete(
    route: &dyn Route,
    context: &Context,
    id: &str,
    attempts: Attempts<'_>,
) -> Result<()> {
    let request = context.execute(
        Session::Stateless,
        &format!(
            "<Delete xmlns=\"{ENGINE}\"><Object><TraceID>{}</TraceID></Object></Delete>",
            escape(id)
        ),
    );
    exchange(&mut *route.open()?, &request, attempts)?;
    Ok(())
}

pub(crate) struct Registration {
    id: String,
    route: Arc<dyn Route>,
    context: Context,
    removing: Mutex<()>,
    creation: Mutex<Creation>,
    cancellation: Option<TraceCancellation>,
    interrupt: Interrupt,
    retrier: Arc<Retrier>,
}

#[derive(Clone, Copy, PartialEq)]
enum Creation {
    NotCreated,
    MayExist,
    Deleted,
}

impl Registration {
    pub(crate) fn wait_step(&self, remaining: Duration) -> Duration {
        if self.cancellation.is_some() {
            remaining.min(CANCEL_POLL)
        } else {
            remaining
        }
    }

    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(TraceCancellation::is_cancelled)
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> {
        if self.cancelled() {
            // Report even a racing successful cleanup: cancellation after
            // dispatch always identifies the command the caller must reconcile.
            return Err(Error::TraceCancelled {
                trace_id: (*self.creation.lock().unwrap() != Creation::NotCreated)
                    .then(|| self.id.clone()),
            });
        }
        Ok(())
    }

    fn begin_create(&self, attempts: &Attempts<'_>) -> Result<()> {
        // A caller returning without an ID cannot race a later Create. Never
        // hold this lock across a callback, network operation or cleanup.
        let mut state = self.creation.lock().unwrap();
        if self.cancelled() {
            return Err(Error::TraceCancelled { trace_id: None });
        }
        attempts.check_cancelled()?;
        *state = Creation::MayExist;
        Ok(())
    }

    pub(crate) fn deadline_error(&self) -> Error {
        Error::TraceDeadline {
            trace_id: (*self.creation.lock().unwrap() == Creation::MayExist)
                .then(|| self.id.clone()),
        }
    }

    pub(crate) fn new(
        route: Arc<dyn Route>,
        retrier: Arc<Retrier>,
        context: &Context,
        cancellation: Option<TraceCancellation>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: format!("{PREFIX}{}", ActivityId::new_v4()),
            route,
            context: context.clone(),
            removing: Mutex::default(),
            creation: Mutex::new(Creation::NotCreated),
            cancellation,
            interrupt: Interrupt::default(),
            retrier,
        })
    }

    fn remove(&self, repeat: Repeat, deadline: Option<Instant>) -> Result<()> {
        self.interrupt.stop();
        self.retrier.cancel();
        let _guard = self
            .removing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *self.creation.lock().unwrap() == Creation::MayExist {
            let retrier = Retrier::new(&self.context.options);
            let attempts = retrier.start(repeat).until(deadline);
            attempts.check_cancelled()?;
            delete(&*self.route, &self.context, &self.id, attempts)?;
            *self.creation.lock().unwrap() = Creation::Deleted;
        }
        Ok(())
    }
}

enum Message {
    Ready,
    Event(TraceEvent),
}

/// A live subscription. A separate connection drains Subscribe while the query runs.
#[must_use = "dropping the handle stops the trace"]
pub struct Trace {
    registration: Arc<Registration>,
    classes: Vec<EventClass>,
    events: Receiver<Message>,
    worker: Option<thread::JoinHandle<Result<()>>>,
    cleanup_on_drop: bool,
    paused: Option<Collection>,
}

struct Collection {
    activity: ActivityId,
    events: Vec<TraceEvent>,
    end: bool,
    metrics: bool,
    request: Option<String>,
}

impl Trace {
    pub(crate) fn start(
        registration: Arc<Registration>,
        session: &str,
        classes: &[EventClass],
        catalog: Rowset,
        before_create: impl FnOnce(&str) -> Result<()>,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let context = &registration.context;
        let attempts = registration.retrier.start(Repeat::IfNotRun).until(deadline);
        let create = metadata::create(
            &registration.id,
            session,
            context.options.application_name.as_deref(),
            classes,
            catalog,
            |id| {
                registration.check_cancelled()?;
                attempts.check_cancelled()?;
                before_create(id)
            },
        )?;
        registration.check_cancelled()?;
        attempts.check_cancelled()?;
        let request = context.execute(Session::Stateless, &create);
        let mut transport = registration.route.open()?;
        let (tx, events) = mpsc::sync_channel(4096);
        // Arm cleanup before Create: even a lost reply can leave a server object.
        let mut trace = Self {
            registration: registration.clone(),
            classes: classes.to_vec(),
            events,
            worker: None,
            cleanup_on_drop: true,
            paused: None,
        };
        registration.begin_create(&attempts)?;
        // Only this single-command exchange can prove refusal. IfNotRun
        // forbids retrying a Create whose outcome was uncertain.
        match exchange(&mut *transport, &request, attempts) {
            Err(Error::Server(e)) if e.create_refused() => {
                *registration.creation.lock().unwrap() = Creation::NotCreated;
                return Err(Error::TraceCreateRefused(e));
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        drop(transport);
        registration.check_cancelled()?;
        let selected = classes.to_vec();
        // Return the terminal error through join: sending it on a full channel
        // would block the worker while stop waits for it to exit.
        let worker = thread::Builder::new()
            .name("xmla-subscribe".into())
            .spawn(move || {
                let result = subscribe(&registration, &selected, &tx, deadline);
                if result.is_err() && !registration.interrupt.is_stopped() {
                    // Never run a credential provider on the worker being joined.
                    let _ = registration.remove(Repeat::Never, None);
                }
                result
            })?;
        trace.worker = Some(worker);
        let until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30));
        loop {
            trace.registration.check_cancelled()?;
            let wait = trace
                .registration
                .wait_step(until.saturating_duration_since(Instant::now()));
            match trace.poll(wait)? {
                Some(Message::Ready) => return Ok(trace),
                Some(Message::Event(_)) => {
                    return Err(Error::Protocol("event before Subscribe schema".into()));
                }
                None if Instant::now() >= until => {
                    return Err(Error::IncompleteTrace("timed out waiting for an event"));
                }
                None => {}
            }
        }
    }

    /// ID and name of the server object. Save this if you need to identify it after a crash.
    pub fn id(&self) -> &str {
        &self.registration.id
    }

    fn join(&mut self) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| Error::IncompleteTrace("subscription panicked"))??;
        }
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> Result<Message> {
        self.poll(timeout)?
            .ok_or(Error::IncompleteTrace("timed out waiting for an event"))
    }

    fn poll(&mut self, timeout: Duration) -> Result<Option<Message>> {
        match self.events.recv_timeout(timeout) {
            Ok(message) => Ok(Some(message)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.join()?;
                Err(Error::IncompleteTrace("subscription ended"))
            }
        }
    }

    /// Receives one raw event. An error, including timeout or unexpected EOF, is
    /// not evidence that a query did no work. Do not combine with `query_events`
    /// for the same query: both consume events.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<TraceEvent> {
        if self.paused.is_some() {
            return Err(Error::InvalidInput("resume the paused query first".into()));
        }
        match self.receive(timeout)? {
            Message::Event(event) => Ok(event),
            Message::Ready => Err(Error::IncompleteTrace("second Subscribe schema")),
        }
    }

    /// Collects one query at a time, in issue order. Requires QueryBegin and QueryEnd.
    /// Waits for ExecutionMetrics too if requested, skipping unrelated metrics.
    /// Rejects missing boundaries, mixed requests and unpaired storage events
    /// when both halves were requested.
    /// Discard the run on **any** error. The engine gives no sequence number;
    /// this cannot prove a whole pair or optional event was emitted.
    pub fn query_events(
        &mut self,
        activity: ActivityId,
        timeout: Duration,
    ) -> Result<Vec<TraceEvent>> {
        let start = Instant::now();
        self.collect_query(activity, || timeout.checked_sub(start.elapsed()), None)?
            .ok_or(Error::IncompleteTrace("query deadline elapsed"))
    }

    /// Like [`Self::query_events`], but returns `Ok(None)` when the absolute
    /// deadline passes or `cancelled()` returns true. No query or subscription
    /// is cancelled. Resume with the same activity ID and a fresh deadline.
    /// Once collection has begun, another ID or a raw read is rejected until
    /// the query is complete. A racing complete result may win.
    ///
    /// The predicate should be quick and nonblocking. It is checked between
    /// events and every 10 ms while idle. The subscription keeps buffering
    /// while paused; resume promptly to avoid overflow.
    pub fn query_events_until(
        &mut self,
        activity: ActivityId,
        deadline: Instant,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Vec<TraceEvent>>> {
        self.collect_query(
            activity,
            || deadline.checked_duration_since(Instant::now()),
            Some(&mut cancelled),
        )
    }

    fn collect_query(
        &mut self,
        activity: ActivityId,
        remaining: impl Fn() -> Option<Duration>,
        mut cancelled: Option<&mut dyn FnMut() -> bool>,
    ) -> Result<Option<Vec<TraceEvent>>> {
        use EventClass::*;
        if !self.classes.contains(&QueryBegin) || !self.classes.contains(&QueryEnd) {
            return Err(Error::InvalidInput(
                "query_events requires QueryBegin and QueryEnd".into(),
            ));
        }
        if self.paused.as_ref().is_some_and(|p| p.activity != activity) {
            return Err(Error::InvalidInput("resume the paused query first".into()));
        }
        let mut pending = self.paused.take().unwrap_or_else(|| Collection {
            activity,
            events: Vec::new(),
            end: false,
            metrics: !self.classes.contains(&ExecutionMetrics),
            request: None,
        });
        while !pending.end || !pending.metrics {
            let stop = cancelled.as_mut().is_some_and(|check| check());
            let Some(wait) = remaining().filter(|d| !stop && !d.is_zero()) else {
                if cancelled.is_some() && !pending.events.is_empty() {
                    self.paused = Some(pending);
                }
                return Ok(None);
            };
            let wait = if cancelled.is_some() {
                wait.min(CANCEL_POLL)
            } else {
                wait
            };
            let event = match self.poll(wait)? {
                None if cancelled.is_none() => {
                    return Err(Error::IncompleteTrace("timed out waiting for an event"));
                }
                None => continue,
                Some(Message::Event(event)) => event,
                Some(Message::Ready) => {
                    return Err(Error::IncompleteTrace("second Subscribe schema"));
                }
            };
            let activity_id = event
                .activity_id()
                .and_then(|s| ActivityId::parse_str(s).ok());
            let id = event.request_id().filter(|id| !id.is_empty());
            // Desktop's Discover metrics can arrive after the next QueryBegin.
            if event.class == ExecutionMetrics
                && activity_id.is_some_and(|other| other != activity)
                && pending
                    .request
                    .as_ref()
                    .is_none_or(|expected| id.is_some_and(|id| !id.eq_ignore_ascii_case(expected)))
            {
                continue;
            }
            let id = id.ok_or(Error::IncompleteTrace("missing RequestID"))?;
            if let Some(expected) = &pending.request {
                if !id.eq_ignore_ascii_case(expected) || event.class == QueryBegin {
                    return Err(Error::IncompleteTrace("mixed requests"));
                }
            } else {
                if event.class != QueryBegin {
                    return Err(Error::IncompleteTrace("missing QueryBegin"));
                }
                pending.request = Some(id.to_owned());
            }
            if matches!(event.class, QueryBegin | QueryEnd | ExecutionMetrics)
                && activity_id != Some(activity)
            {
                return Err(Error::IncompleteTrace("wrong query activity"));
            }
            match event.class {
                QueryEnd if pending.end => {
                    return Err(Error::IncompleteTrace("duplicate QueryEnd"));
                }
                ExecutionMetrics if pending.metrics => {
                    return Err(Error::IncompleteTrace("duplicate ExecutionMetrics"));
                }
                QueryEnd => pending.end = true,
                ExecutionMetrics => pending.metrics = true,
                _ => {}
            }
            pending.events.push(event);
        }
        for (begin, end) in [
            (VertiPaqSeQueryBegin, VertiPaqSeQueryEnd),
            (DirectQueryBegin, DirectQueryEnd),
        ] {
            if self.classes.contains(&begin) && self.classes.contains(&end) {
                check_pairs(&pending.events, begin, end)?;
            }
        }
        Ok(Some(pending.events))
    }

    /// Interrupts the subscription, joins the worker and deletes the server trace. This does not
    /// cancel a running query or certify that all its events were received.
    pub fn stop(self) -> Result<()> {
        self.registration.remove(Repeat::IfNotRun, None)
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = self.registration.remove(Repeat::Never, None);
            let _ = self.join();
        } else {
            // If spawning the stop worker failed, don't leave Subscribe running.
            self.registration.interrupt.stop();
        }
    }
}

fn check_pairs(events: &[TraceEvent], begin: EventClass, end: EventClass) -> Result<()> {
    let mut open = std::collections::HashMap::new();
    for event in events.iter().filter(|e| e.class == begin || e.class == end) {
        let id = event
            .activity_id()
            .ok_or(Error::IncompleteTrace("missing storage activity"))?;
        let count = open
            .entry((id.to_ascii_lowercase(), event.subclass()))
            .or_insert(0);
        if event.class == begin {
            *count += 1;
        } else if *count > 0 {
            *count -= 1;
        } else {
            return Err(Error::IncompleteTrace("missing storage begin"));
        }
    }
    if open.values().any(|&n| n != 0) {
        return Err(Error::IncompleteTrace("missing storage end"));
    }
    Ok(())
}

fn subscribe(
    registration: &Registration,
    classes: &[EventClass],
    tx: &SyncSender<Message>,
    deadline: Option<Instant>,
) -> Result<()> {
    let mut context = registration.context.clone();
    context.options.timeout = LIFETIME;
    let xml = format!(
        "<Subscribe xmlns=\"{ENGINE}\"><Object><TraceID>{}</TraceID></Object></Subscribe>",
        registration.id
    );
    let request = context.execute(Session::Stateless, &xml);
    let attempts = registration.retrier.start(Repeat::IfNotRun).until(deadline);
    registration.check_cancelled()?;
    attempts.check_cancelled()?;
    let mut transport = registration
        .route
        .open_subscription(context.options.network_timeout(), &registration.interrupt)?;
    let reply = stream(&mut *transport, &request, attempts)?;
    let mut columns = Vec::new();
    for item in reply {
        let message = match item? {
            ResultEvent::RowsetStart(schema) => {
                columns = schema;
                Message::Ready
            }
            ResultEvent::Row(row) => Message::Event(TraceEvent::decode(&columns, row, classes)?),
            ResultEvent::Warning(_) => return Err(Error::IncompleteTrace("engine warning")),
            ResultEvent::RowsetEnd => break,
        };
        match tx.try_send(message) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                return Err(Error::IncompleteTrace("event buffer overflow"));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return Ok(()),
        }
    }
    Err(Error::IncompleteTrace("subscription ended early"))
}
