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
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const PREFIX: &str = "xmla-rs-";
const LIFETIME: Duration = Duration::from_secs(300);

fn command(route: &dyn Route, context: &Context, xml: &str, attempts: Attempts<'_>) -> Result<()> {
    let request = context.execute(Session::Stateless, xml);
    exchange(&mut *route.open()?, &request, attempts)?;
    Ok(())
}

pub(crate) fn delete(
    route: &dyn Route,
    context: &Context,
    id: &str,
    attempts: Attempts<'_>,
) -> Result<()> {
    command(
        route,
        context,
        &format!(
            "<Delete xmlns=\"{ENGINE}\"><Object><TraceID>{}</TraceID></Object></Delete>",
            escape(id)
        ),
        attempts,
    )
}

struct Registration {
    id: String,
    route: Arc<dyn Route>,
    context: Context,
    deleted: Mutex<bool>,
    interrupt: Interrupt,
    retrier: Arc<Retrier>,
}

impl Registration {
    fn remove(&self, repeat: Repeat) -> Result<()> {
        self.interrupt.stop();
        self.retrier.cancel();
        let mut deleted = self
            .deleted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*deleted {
            let retrier = Retrier::new(&self.context.options);
            delete(&*self.route, &self.context, &self.id, retrier.start(repeat))?;
            *deleted = true;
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
}

impl Trace {
    pub(crate) fn start(
        route: Arc<dyn Route>,
        retrier: Arc<Retrier>,
        context: &Context,
        session: &str,
        classes: &[EventClass],
        catalog: Rowset,
        before_create: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Self> {
        let id = format!("{PREFIX}{}", ActivityId::new_v4());
        let create = metadata::create(
            &id,
            session,
            context.options.application_name.as_deref(),
            classes,
            catalog,
            before_create,
        )?;
        let registration = Arc::new(Registration {
            id,
            route,
            context: context.clone(),
            deleted: Mutex::new(false),
            interrupt: Interrupt::default(),
            retrier,
        });
        let (tx, events) = mpsc::sync_channel(4096);
        // Arm cleanup before Create: even a lost reply can leave a server object.
        let mut trace = Self {
            registration: registration.clone(),
            classes: classes.to_vec(),
            events,
            worker: None,
        };
        command(
            &*registration.route,
            context,
            &create,
            registration.retrier.start(Repeat::IfNotRun),
        )?;
        let selected = classes.to_vec();
        // Return the terminal error through join: sending it on a full channel
        // would block the worker while stop waits for it to exit.
        let worker = thread::Builder::new()
            .name("xmla-subscribe".into())
            .spawn(move || {
                let result = subscribe(&registration, &selected, &tx);
                if result.is_err() {
                    // Never run a credential provider on the worker being joined.
                    let _ = registration.remove(Repeat::Never);
                }
                result
            })?;
        trace.worker = Some(worker);
        match trace.receive(Duration::from_secs(30))? {
            Message::Ready => Ok(trace),
            Message::Event(_) => Err(Error::Protocol("event before Subscribe schema".into())),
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
        match self.events.recv_timeout(timeout) {
            Ok(message) => Ok(message),
            Err(RecvTimeoutError::Timeout) => {
                Err(Error::IncompleteTrace("timed out waiting for an event"))
            }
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
        use EventClass::*;
        if !self.classes.contains(&QueryBegin) || !self.classes.contains(&QueryEnd) {
            return Err(Error::InvalidInput(
                "query_events requires QueryBegin and QueryEnd".into(),
            ));
        }
        let start = Instant::now();
        let mut events = Vec::new();
        let mut end = false;
        let mut metrics = !self.classes.contains(&ExecutionMetrics);
        let mut request: Option<String> = None;
        while !end || !metrics {
            let remaining = timeout
                .checked_sub(start.elapsed())
                .ok_or(Error::IncompleteTrace("query deadline elapsed"))?;
            let event = self.recv_timeout(remaining)?;
            let activity_id = event
                .activity_id()
                .and_then(|s| ActivityId::parse_str(s).ok());
            let id = event.request_id().filter(|id| !id.is_empty());
            // Desktop's Discover metrics can arrive after the next QueryBegin.
            if event.class == ExecutionMetrics
                && activity_id.is_some_and(|other| other != activity)
                && request
                    .as_ref()
                    .is_none_or(|expected| id.is_some_and(|id| !id.eq_ignore_ascii_case(expected)))
            {
                continue;
            }
            let id = id.ok_or(Error::IncompleteTrace("missing RequestID"))?;
            if let Some(expected) = &request {
                if !id.eq_ignore_ascii_case(expected) || event.class == QueryBegin {
                    return Err(Error::IncompleteTrace("mixed requests"));
                }
            } else {
                if event.class != QueryBegin {
                    return Err(Error::IncompleteTrace("missing QueryBegin"));
                }
                request = Some(id.to_owned());
            }
            if matches!(event.class, QueryBegin | QueryEnd | ExecutionMetrics)
                && activity_id != Some(activity)
            {
                return Err(Error::IncompleteTrace("wrong query activity"));
            }
            match event.class {
                QueryEnd if end => return Err(Error::IncompleteTrace("duplicate QueryEnd")),
                ExecutionMetrics if metrics => {
                    return Err(Error::IncompleteTrace("duplicate ExecutionMetrics"));
                }
                QueryEnd => end = true,
                ExecutionMetrics => metrics = true,
                _ => {}
            }
            events.push(event);
        }
        for (begin, end) in [
            (VertiPaqSeQueryBegin, VertiPaqSeQueryEnd),
            (DirectQueryBegin, DirectQueryEnd),
        ] {
            if self.classes.contains(&begin) && self.classes.contains(&end) {
                check_pairs(&events, begin, end)?;
            }
        }
        Ok(events)
    }

    /// Interrupts the subscription, joins the worker and deletes the server trace. This does not
    /// cancel a running query or certify that all its events were received.
    pub fn stop(self) -> Result<()> {
        self.registration.remove(Repeat::IfNotRun)
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        let _ = self.registration.remove(Repeat::Never);
        let _ = self.join();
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
) -> Result<()> {
    let mut context = registration.context.clone();
    context.options.timeout = LIFETIME;
    let xml = format!(
        "<Subscribe xmlns=\"{ENGINE}\"><Object><TraceID>{}</TraceID></Object></Subscribe>",
        registration.id
    );
    let request = context.execute(Session::Stateless, &xml);
    let attempts = registration.retrier.start(Repeat::IfNotRun);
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
