//! Connections, queries and cancelling.

use crate::{
    ConnectOptions, Error, Query, QueryResult, Result, ResultStream, Rowset, TokenSource,
    retry::{Attempts, Repeat, Retrier},
    service,
    soap::{Context, ENGINE, Request, Session, escape},
    tmschema::MetadataRow,
    trace::{self, ActivityId, EventClass, Trace, TraceCancellation, TraceInfo},
    transport::{Route, Transport, exchange, stream},
};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

/// A blocking XMLA session for one Power BI semantic model.
///
/// Reuse the session for sequential calls. It runs one request at a time.
/// Get a [`Canceller`] before starting a request to stop it from another thread.
/// Use [`Self::query`] for buffered results or [`Self::query_stream`] for large reads.
///
/// Dropping a connection leaves the session for the engine to expire. Call
/// [`close`](Self::close) to end it at once.
pub struct Connection {
    transport: Box<dyn Transport>,
    context: Context,
    canceller: Canceller,
}

impl Connection {
    /// Connects to a semantic model in the Power BI service.
    ///
    /// `workspace` is the address Power BI shows in a workspace's settings, such as
    /// `powerbi://api.powerbi.com/v1.0/myorg/My workspace`. The token's own tenant is used.
    ///
    /// `model` is the semantic model name, not a report name or ID. The workspace must
    /// offer XMLA and the caller must have permission to query the model.
    ///
    /// Supply a [`TokenSource`] for `https://analysis.windows.net/powerbi/api`.
    /// The driver asks for a token on open and again as it approaches expiry.
    /// A single [`AccessToken`](crate::AccessToken) works for a short-lived connection.
    ///
    /// Reuse the same [`ConnectOptions`] or a clone for faster reopens. Each call starts
    /// a new session and asks for a token. Only an exact token, workspace, model and timeout
    /// match can reuse the previous resolution. View As always resolves afresh.
    pub fn service(
        workspace: &str,
        model: &str,
        tokens: impl TokenSource + 'static,
        options: &ConnectOptions,
    ) -> Result<Self> {
        options.view_as.validate()?;
        service::connect(workspace, model, Arc::new(tokens), options)
    }

    /// Connects to a local Power BI Desktop as the current user (Windows only).
    ///
    /// [`find_desktop_instances`](crate::find_desktop_instances) finds the port.
    #[cfg(any(windows, doc))]
    pub fn desktop(port: u16, options: &ConnectOptions) -> Result<Self> {
        options.view_as.validate()?;
        if options.view_as.user.is_some() && options.view_as.roles.is_none() {
            return Err(Error::InvalidInput(
                "to simulate a user on Desktop, name at least one role".into(),
            ));
        }
        Self::open(
            Arc::new(crate::desktop::route(port, options)),
            None,
            options,
            Retrier::new(options),
        )
    }

    pub(crate) fn open(
        route: Arc<dyn Route>,
        catalog: Option<String>,
        options: &ConnectOptions,
        retrier: Arc<Retrier>,
    ) -> Result<Self> {
        let desktop = catalog.is_none();
        let mut context = Context {
            catalog,
            options: options.clone(),
            act_as: desktop && options.view_as.user.is_some(),
        };
        if desktop && options.view_as.roles.is_some() {
            // ExtAuth must be the first command on its own socket.
            let request = context.discover(
                Session::Stateless,
                &DiscoverRequest::new("DBSCHEMA_CATALOGS"),
            )?;
            let reply = exchange(&mut *route.open()?, &request, retrier.start(Repeat::Always))?;
            context.catalog = Some(crate::view_as::desktop_catalog(&reply.rowsets)?);
        }
        let mut transport = route.open()?;
        // Starting a session twice leaves one that nobody uses, which the engine expires.
        let reply = exchange(
            &mut *transport,
            &context.begin()?,
            retrier.start(Repeat::Always),
        )?;
        let session = reply
            .session_id
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| Error::Protocol("the engine did not start a session".into()))?;
        if context.act_as {
            // Desktop closes the socket after ExtAuth. The identity belongs to the session.
            transport = route.open()?;
        }
        let canceller = Canceller {
            route,
            context: context.clone(),
            session: session.into(),
            retrier,
            dispatch: Arc::default(),
        };
        let mut connection = Self {
            transport,
            context,
            canceller,
        };
        if options.view_as.enabled() {
            let catalog = connection
                .context
                .catalog
                .clone()
                .ok_or_else(|| Error::SignIn("no catalog for identity verification".into()))?;
            if let Err(error) = options.view_as.verify(&mut connection, &catalog) {
                // Don't replace the reason for the refusal with a possible teardown error.
                let _ = connection.close();
                return Err(error);
            }
        }
        Ok(connection)
    }

    /// Runs a DAX query and returns one rowset per `EVALUATE`. For results that may not fit in
    /// memory, use [`query_stream`](Self::query_stream).
    ///
    /// If an `EVALUATE` fails, [`ServerError::completed`](crate::ServerError::completed)
    /// holds the results that were complete before it.
    ///
    /// The text goes to the engine unchanged, and an engine also accepts other statements here.
    /// Don't pass text from a source you wouldn't trust with your permissions on the model.
    ///
    /// Pass a string or a [`Query`] with typed XMLA parameters.
    pub fn query<'a>(&mut self, dax: impl Into<Query<'a>>) -> Result<QueryResult> {
        self.run(
            self.query_request(dax.into(), None)?,
            self.query_repeat(),
            None,
        )
    }

    /// Makes a fresh activity ID cancellable before its query starts. Keep the
    /// guard alive until the query returns or its stream opens. Arm the activity
    /// **before** exposing the ID to the cancelling thread.
    ///
    /// Only one activity can be prepared at a time. Other queries neither
    /// consume the preparation nor inherit its cancellation. Dropping an unused
    /// guard releases the slot, including any cancellation.
    pub fn prepare_activity(&self, id: ActivityId) -> Result<PendingActivity> {
        let dispatch = &self.canceller.dispatch;
        let mut state = dispatch.lock();
        state.check_session()?;
        if state.prepared.is_some() || state.activity == Some(id) {
            return Err(Error::InvalidInput(
                "an activity is already prepared or the ID is still active".into(),
            ));
        }
        state.prepared = Some((id, false));
        Ok(PendingActivity {
            dispatch: dispatch.clone(),
            id,
        })
    }

    /// Runs a query with a caller-chosen activity ID for [`Trace::query_events`].
    /// Use a fresh [`ActivityId::new_v4()`] for each call. Never repeats a query
    /// that may have run, even with `repeat_queries` enabled.
    pub fn query_with_activity<'a>(
        &mut self,
        dax: impl Into<Query<'a>>,
        activity: ActivityId,
    ) -> Result<QueryResult> {
        let request = self.query_request(dax.into(), Some(&activity.to_string()))?;
        self.run(request, Repeat::IfNotRun, Some(activity))
    }

    fn run(
        &mut self,
        request: Request,
        repeat: Repeat,
        activity: Option<ActivityId>,
    ) -> Result<QueryResult> {
        let attempts = self.canceller.start(repeat, activity)?;
        let reply = exchange(
            ready(&mut self.transport, &self.canceller)?,
            &request,
            attempts,
        )?;
        if activity.is_some() {
            self.canceller.dispatch.lock().activity = None;
        }
        Ok(QueryResult {
            rowsets: reply.rowsets,
            warnings: reply.warnings,
        })
    }

    /// Runs a DAX query like [`query`](Self::query), and returns its rows as they arrive.
    ///
    /// The connection is busy until you drop the stream. To stop the engine as well, take a
    /// [`canceller`](Self::canceller) first and call it before you drop the stream.
    ///
    /// The driver can send the query again until its reply starts, by the same rules as `query`. A
    /// connection that drops later is an error in the stream.
    pub fn query_stream<'a>(&mut self, dax: impl Into<Query<'a>>) -> Result<ResultStream<'_>> {
        let request = self.query_request(dax.into(), None)?;
        self.stream_query(request, self.query_repeat(), None)
    }

    /// Streams a query tagged for [`Trace::query_events`]. As with
    /// [`Self::query_with_activity`], use a fresh ID; a possibly executed query
    /// is never replayed. To stop early, call [`Canceller::cancel_activity`]
    /// with that ID before dropping the stream.
    pub fn query_stream_with_activity<'a>(
        &mut self,
        dax: impl Into<Query<'a>>,
        activity: ActivityId,
    ) -> Result<ResultStream<'_>> {
        let request = self.query_request(dax.into(), Some(&activity.to_string()))?;
        self.stream_query(request, Repeat::IfNotRun, Some(activity))
    }

    fn stream_query(
        &mut self,
        request: Request,
        repeat: Repeat,
        activity: Option<ActivityId>,
    ) -> Result<ResultStream<'_>> {
        let attempts = self.canceller.start(repeat, activity)?;
        let rows = stream(
            ready(&mut self.transport, &self.canceller)?,
            &request,
            attempts,
        )?;
        if activity.is_some() {
            self.canceller.dispatch.lock().reply_started = true;
        }
        Ok(rows)
    }

    /// Like [`query`](Self::query), but returns Apache Arrow record batches instead of rows.
    /// Requires the `arrow` feature. Earlier complete results on engine failure are in
    /// [`ServerError::completed_arrow`](crate::ServerError::completed_arrow).
    ///
    /// ```no_run
    /// # fn run(connection: &mut xmla_rs::Connection) -> xmla_rs::Result<()> {
    /// let result = connection.query_arrow("EVALUATE {42}")?;
    /// assert_eq!(result.rowsets[0].batches[0].num_rows(), 1);
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "arrow")]
    pub fn query_arrow<'a>(&mut self, dax: impl Into<Query<'a>>) -> Result<crate::ArrowResult> {
        let request = self.query_request(dax.into(), None)?;
        let attempts = self.canceller.start(self.query_repeat(), None)?;
        crate::transport::exchange_with(
            ready(&mut self.transport, &self.canceller)?,
            &request,
            attempts,
            crate::ArrowResult::read,
        )
    }

    /// Like [`query_stream`](Self::query_stream), but builds Arrow batches as you read.
    /// Requires the `arrow` feature. Wait for [`ArrowEvent::RowsetEnd`](crate::ArrowEvent::RowsetEnd)
    /// before treating any batches in that rowset as complete.
    #[cfg(feature = "arrow")]
    pub fn query_arrow_stream<'a>(
        &mut self,
        dax: impl Into<Query<'a>>,
    ) -> Result<crate::ArrowStream<'_>> {
        self.query_stream(dax).map(crate::ArrowStream::new)
    }

    /// Like [`Self::query_stream_with_activity`], returning Arrow batches.
    #[cfg(feature = "arrow")]
    pub fn query_arrow_stream_with_activity<'a>(
        &mut self,
        dax: impl Into<Query<'a>>,
        activity: ActivityId,
    ) -> Result<crate::ArrowStream<'_>> {
        self.query_stream_with_activity(dax, activity)
            .map(crate::ArrowStream::new)
    }

    fn query_request(&self, query: Query<'_>, activity: Option<&str>) -> Result<Request> {
        self.context
            .query(Session::Use(&self.canceller.session), &query, activity)
    }

    fn query_repeat(&self) -> Repeat {
        match self.context.options.repeat_queries {
            true => Repeat::Always,
            false => Repeat::IfNotRun,
        }
    }

    /// Reads one engine or model rowset into memory. Use [`Self::discover_stream`]
    /// for large replies and [`Self::metadata`] for typed model records.
    ///
    /// Restrict `MDSCHEMA_MEMBERS` before requesting it. Otherwise the engine can
    /// return every distinct value of every column, including private data.
    pub fn discover(&mut self, request: &DiscoverRequest) -> Result<Rowset> {
        let request = self
            .context
            .discover(Session::Use(&self.canceller.session), request)?;
        let attempts = self.canceller.start(Repeat::Always, None)?;
        let transport = ready(&mut self.transport, &self.canceller)?;
        single_rowset(exchange(transport, &request, attempts)?.rowsets)
    }

    /// Runs a Discover request like [`discover`](Self::discover), and returns its rows as they
    /// arrive. What [`query_stream`](Self::query_stream) says about streams applies here too.
    pub fn discover_stream(&mut self, request: &DiscoverRequest) -> Result<ResultStream<'_>> {
        let request = self
            .context
            .discover(Session::Use(&self.canceller.session), request)?;
        let attempts = self.canceller.start(Repeat::Always, None)?;
        stream(
            ready(&mut self.transport, &self.canceller)?,
            &request,
            attempts,
        )
        .map(ResultStream::discover)
    }

    /// Reads all rows of a [`tmschema`](crate::tmschema) rowset.
    ///
    /// ```no_run
    /// use xmla_rs::tmschema::Table;
    ///
    /// # fn read(mut connection: xmla_rs::Connection) -> xmla_rs::Result<()> {
    /// let tables = connection.metadata::<Table>()?;
    /// println!("{} tables", tables.len());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Models at a low compatibility level lack some rowsets, such as functions. That is an
    /// [`Error::Server`] for which [`is_unavailable`](crate::ServerError::is_unavailable) is true.
    pub fn metadata<T: MetadataRow>(&mut self) -> Result<Vec<T>> {
        T::from_rowset(self.discover(&DiscoverRequest::new(T::ROWSET))?)
    }

    /// Clears the engine cache for this database, for **everyone** using the model.
    /// Requires more permission than querying. Does not unload columns already in memory.
    ///
    /// Fails without sending ClearCache unless the engine identifies exactly one matching
    /// database. Uses the current session, including any effective user or roles, and
    /// returns an engine refusal as [`Error::Server`] without trying another identity.
    pub fn clear_cache(&mut self) -> Result<()> {
        let retrier = self.canceller.retrier.clone();
        let _budget = retrier.share_budget();
        let mut request = DiscoverRequest::new("DBSCHEMA_CATALOGS");
        if let Some(name) = &self.context.catalog {
            request = request.restrict("CATALOG_NAME", name);
        }
        let catalogs = self.discover(&request)?;
        // Desktop has no explicit Catalog. Only a single database is unambiguous there.
        let (Some(name), Some(id)) = (
            catalogs.single_text("CATALOG_NAME"),
            catalogs.single_text("DATABASE_ID"),
        ) else {
            return Err(Error::Protocol(
                "expected one catalog and database ID for ClearCache".into(),
            ));
        };
        if id.trim().is_empty()
            || name.trim().is_empty()
            || self
                .context
                .catalog
                .as_deref()
                .is_some_and(|expected| expected != name)
        {
            return Err(Error::Protocol("unexpected catalog for ClearCache".into()));
        }
        let command = format!(
            "<ClearCache xmlns=\"{ENGINE}\"><Object><DatabaseID>{}</DatabaseID></Object></ClearCache>",
            escape(id)
        );
        let request = self
            .context
            .execute(Session::Use(&self.canceller.session), &command);
        match self.run(request, Repeat::IfNotRun, None) {
            Err(Error::Server(mut e)) if self.context.options.view_as.enabled() => {
                // The stream redacts the engine text, which can include either identity.
                for message in &mut e.messages {
                    if message.severity == crate::Severity::Error {
                        message.text = "ClearCache failed under the effective user or roles; engine text withheld".into();
                    }
                }
                Err(Error::Server(e))
            }
            result => result.map(|_| ()),
        }
    }

    /// Starts a short-lived engine trace of this session on a separate transport.
    /// For ExecutionMetrics, set a unique [`ConnectOptions::application_name`]
    /// when connecting. Tracing is unavailable under View As. Call [`Trace::stop`]
    /// to delete the server object and report cleanup errors. See [`trace`] for
    /// the filter and lifetime.
    pub fn start_trace(&mut self, classes: &[EventClass]) -> Result<Trace> {
        self.start_trace_with_id(classes, |_| Ok(()))
    }

    /// Starts a trace by an absolute deadline, including queued cancels,
    /// discovery, Create, retries and receipt of the Subscribe schema.
    /// The deadline does not shorten a ready subscription's lifetime.
    /// See [`Self::start_trace_with_id_until`] for recovery.
    pub fn start_trace_until(
        &mut self,
        classes: &[EventClass],
        deadline: Instant,
    ) -> Result<Trace> {
        self.start_trace_with_id_until(classes, deadline, |_| Ok(()))
    }

    /// Like [`Self::start_trace_until`], but records the ID before Create.
    /// The callback runs on a worker and can outlive the deadline. Returning an
    /// error or finishing after the deadline prevents Create. If
    /// [`Error::TraceDeadline`] contains an ID, a Create may still complete.
    /// Keep the record and check [`Self::traces`] again later on the same target.
    pub fn start_trace_with_id_until(
        &mut self,
        classes: &[EventClass],
        deadline: Instant,
        before_create: impl FnOnce(&str) -> Result<()> + Send + 'static,
    ) -> Result<Trace> {
        self.start_trace_bounded(classes, deadline, None, before_create)
    }

    /// Like [`Self::start_trace_until`], but also checks a one-way cancellation
    /// signal during discovery, before Create and while waiting for Subscribe.
    /// A racing completed start can win. Stop a returned trace explicitly.
    pub fn start_trace_cancellable_until(
        &mut self,
        classes: &[EventClass],
        deadline: Instant,
        cancel: &TraceCancellation,
    ) -> Result<Trace> {
        self.start_trace_with_id_cancellable_until(classes, deadline, cancel, |_| Ok(()))
    }

    /// Like [`Self::start_trace_with_id_until`] with cancellation. If
    /// [`Error::TraceCancelled`] carries an ID, keep the ownership record:
    /// Create may still finish and cleanup is best effort. The callback can
    /// outlive cancellation, but cannot start a late Create.
    pub fn start_trace_with_id_cancellable_until(
        &mut self,
        classes: &[EventClass],
        deadline: Instant,
        cancel: &TraceCancellation,
        before_create: impl FnOnce(&str) -> Result<()> + Send + 'static,
    ) -> Result<Trace> {
        self.start_trace_bounded(classes, deadline, Some(cancel.clone()), before_create)
    }

    fn start_trace_bounded(
        &mut self,
        classes: &[EventClass],
        deadline: Instant,
        cancellation: Option<TraceCancellation>,
        before_create: impl FnOnce(&str) -> Result<()> + Send + 'static,
    ) -> Result<Trace> {
        self.check_trace_access()?;
        let target = self.canceller();
        let retrier = Retrier::new(&self.context.options);
        let registration = trace::Registration::new(
            target.route.clone(),
            retrier.clone(),
            &self.context,
            cancellation,
        );
        let owner = registration.clone();
        let classes = classes.to_vec();
        trace::run_until_or_cancel(
            deadline,
            || owner.deadline_error(),
            Some(&owner),
            move || {
                let _budget = retrier.share_budget();
                let catalog = target.trace_discover(
                    &DiscoverRequest::new("DISCOVER_TRACE_EVENT_CATEGORIES"),
                    &retrier,
                    deadline,
                    Some(&registration),
                )?;
                Trace::start(
                    registration,
                    &target.session,
                    &classes,
                    catalog,
                    before_create,
                    Some(deadline),
                )
            },
        )
    }

    /// Like [`start_trace`](Self::start_trace), but calls `before_create` with the
    /// generated trace ID before sending Create. Save the ID durably here. Returning
    /// an error prevents creation.
    ///
    /// After a crash, check [`traces`](Self::traces) on the same target. If Create
    /// never ran, there is nothing to delete. Only use [`delete_trace`](Self::delete_trace)
    /// for a matching, abandoned driver trace.
    pub fn start_trace_with_id(
        &mut self,
        classes: &[EventClass],
        before_create: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Trace> {
        self.check_trace_access()?;
        let retrier = self.canceller.retrier.clone();
        let budget = retrier.share_budget();
        let catalog = self.discover(&DiscoverRequest::new("DISCOVER_TRACE_EVENT_CATEGORIES"))?;
        Trace::start(
            trace::Registration::new(
                self.canceller.route.clone(),
                budget.independent_retrier(),
                &self.context,
                None,
            ),
            &self.canceller.session,
            classes,
            catalog,
            before_create,
            None,
        )
    }

    /// Lists trace IDs and names visible to this connection, including other clients' traces.
    pub fn traces(&mut self) -> Result<Vec<TraceInfo>> {
        self.check_trace_access()?;
        // The service can deny DISCOVER_TRACES even to a workspace admin.
        let metadata = self.discover(&trace_metadata())?;
        trace::list(metadata)
    }

    /// Stops and removes one trace by ID. Rejects objects whose current name and ID
    /// do not both match this driver's naming convention. Check that the owner is gone first.
    pub fn delete_trace(&mut self, id: &str) -> Result<()> {
        let retrier = self.canceller.retrier.clone();
        let budget = retrier.share_budget();
        check_abandoned_id(&self.traces()?, id)?;
        trace::delete(
            &*self.canceller.route,
            &self.context,
            id,
            budget.independent_retrier().start(Repeat::IfNotRun),
        )
    }

    /// Like [`Self::delete_trace`], including the name and ID check in the
    /// deadline. On [`Error::TraceDeadline`] the trace may still exist. Check
    /// the saved ID on the same target before retrying.
    pub fn delete_trace_until(&mut self, id: &str, deadline: Instant) -> Result<()> {
        self.check_trace_access()?;
        let target = self.canceller();
        let owned = id.to_owned();
        trace::run_until(
            deadline,
            || Error::TraceDeadline {
                trace_id: Some(id.to_owned()),
            },
            move || {
                let retrier = Retrier::new(&target.context.options);
                let _budget = retrier.share_budget();
                let metadata =
                    target.trace_discover(&trace_metadata(), &retrier, deadline, None)?;
                check_abandoned_id(&trace::list(metadata)?, &owned)?;
                let attempts = retrier.start(Repeat::IfNotRun).until(Some(deadline));
                attempts.check_cancelled()?;
                trace::delete(&*target.route, &target.context, &owned, attempts)
            },
        )
    }

    fn check_trace_access(&self) -> Result<()> {
        if self.context.options.view_as.enabled() {
            return Err(Error::InvalidInput(
                "traces require a connection without impersonation".into(),
            ));
        }

        Ok(())
    }

    /// Returns a handle that can stop this connection's queries from another thread.
    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    /// Ends the session. Still available after an uncertain activity cancel.
    pub fn close(mut self) -> Result<()> {
        let request = self
            .context
            .statement(Session::End(&self.canceller.session), "");
        let attempts = self.canceller.end_session();
        let transport = ready(&mut self.transport, &self.canceller)?;
        match exchange(transport, &request, attempts) {
            // This is also how the engine confirms that the session ended.
            Err(Error::Server(e)) if e.is_session_lost() => Ok(()),
            other => other.map(|_| ()),
        }
    }
}

fn trace_metadata() -> DiscoverRequest {
    DiscoverRequest::new("DISCOVER_XML_METADATA").restrict("ObjectExpansion", "ExpandObject")
}

fn single_rowset(mut rowsets: Vec<Rowset>) -> Result<Rowset> {
    match (rowsets.pop(), rowsets.is_empty()) {
        (Some(rowset), true) => Ok(rowset),
        _ => Err(Error::Protocol(
            "a Discover reply without exactly one rowset".into(),
        )),
    }
}

fn check_abandoned_id(traces: &[TraceInfo], id: &str) -> Result<()> {
    if !traces.iter().any(|t| t.id == id && t.is_driver_trace()) {
        return Err(Error::InvalidInput("not an existing xmla-rs trace".into()));
    }
    Ok(())
}

/// Replaces a transport that can't be used again. The session doesn't depend on it.
fn ready<'a>(
    transport: &'a mut Box<dyn Transport>,
    canceller: &Canceller,
) -> Result<&'a mut dyn Transport> {
    if !transport.is_ready() {
        *transport = canceller.route.open()?;
    }
    Ok(&mut **transport)
}

/// Stops a [`Connection`]'s running request. Cheap to clone and usable from any thread.
#[derive(Clone)]
pub struct Canceller {
    route: Arc<dyn Route>,
    context: Context,
    session: Arc<str>,
    retrier: Arc<Retrier>,
    dispatch: Arc<Dispatch>,
}

#[derive(Default)]
struct Dispatch {
    state: Mutex<DispatchState>,
    idle: Condvar,
    serial: Mutex<()>,
}

#[derive(Default)]
struct DispatchState {
    pending: usize,
    prepared: Option<(ActivityId, bool)>,
    activity: Option<ActivityId>,
    reply_started: bool,
    uncertain_cancel: bool,
}

impl DispatchState {
    fn check_session(&self) -> Result<()> {
        if self.uncertain_cancel {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "activity cancellation was not confirmed; open a new session",
            )
            .into());
        }
        Ok(())
    }
}

/// Keeps a [`Connection::prepare_activity`] reservation until dispatch or drop.
#[must_use = "dropping the guard disarms pre-dispatch cancellation"]
pub struct PendingActivity {
    dispatch: Arc<Dispatch>,
    id: ActivityId,
}

impl Drop for PendingActivity {
    fn drop(&mut self) {
        self.dispatch
            .lock()
            .prepared
            .take_if(|(id, _)| *id == self.id);
    }
}

impl Dispatch {
    fn lock(&self) -> std::sync::MutexGuard<'_, DispatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_for_cancels(
        &self,
        activity: Option<ActivityId>,
    ) -> std::sync::MutexGuard<'_, DispatchState> {
        self.idle
            .wait_while(self.lock(), |state| {
                state.pending != 0
                    && !matches!(state.prepared, Some((id, true)) if Some(id) == activity)
            })
            .unwrap_or_else(PoisonError::into_inner)
    }
}

struct PendingCancel<'a>(&'a Dispatch);

impl Drop for PendingCancel<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.pending -= 1;
        if state.pending == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl Canceller {
    // A deadline can return while a Discover reply is still in flight.
    // Never leave it on the query session or share that session's retry state.
    fn trace_discover(
        &self,
        request: &DiscoverRequest,
        retrier: &Retrier,
        deadline: Instant,
        startup: Option<&trace::Registration>,
    ) -> Result<Rowset> {
        let attempts = retrier.start(Repeat::Always).until(Some(deadline));
        let mut pending = self.dispatch.lock();
        while pending.pending != 0 {
            let mut wait = deadline.saturating_duration_since(Instant::now());
            if let Some(owner) = startup {
                owner.check_cancelled()?;
                wait = owner.wait_step(wait);
            }
            attempts.check_cancelled()?;
            (pending, _) = self
                .dispatch
                .idle
                .wait_timeout(pending, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
        pending.check_session()?;
        drop(pending);
        if let Some(owner) = startup {
            owner.check_cancelled()?;
        }
        attempts.check_cancelled()?;
        let request = self.context.discover(Session::Stateless, request)?;
        let reply = exchange(&mut *self.route.open()?, &request, attempts)?;
        single_rowset(reply.rowsets)
    }

    fn start(&self, repeat: Repeat, activity: Option<ActivityId>) -> Result<Attempts<'_>> {
        // Snapshot the generation only after any session-wide Cancel finishes.
        // Release before I/O so the new request itself remains cancellable.
        let mut state = self.dispatch.wait_for_cancels(activity);
        // Consume the reservation and register the request under the same lock
        // as cancel_if: a cancel sees one side or the other, never a gap.
        if let Some((_, true)) = state.prepared.take_if(|(id, _)| Some(*id) == activity) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "activity cancelled before dispatch",
            )
            .into());
        }
        state.check_session()?;
        state.activity = activity;
        state.reply_started = false;
        Ok(self.retrier.start(repeat))
    }

    fn end_session(&self) -> Attempts<'_> {
        let mut state = self.dispatch.wait_for_cancels(None);
        state.activity = None;
        self.retrier.start(Repeat::Never)
    }

    /// Asks the engine to stop what the connection is running, over a separate connection.
    ///
    /// A call stopped by the engine returns an [`Error::Server`] for which
    /// [`is_cancelled`](crate::ServerError::is_cancelled) is true. If stopped during
    /// setup before sending, it returns [`Error::Io`] with [`std::io::ErrorKind::Interrupted`].
    /// The connection stays usable.
    /// The request can still finish first, and nothing happens if none is running. A request that
    /// starts later is not affected.
    ///
    /// A call that is waiting to be retried isn't sent again. It returns the error it was going to
    /// retry. The cancel itself is never retried, because a late one could stop the next request.
    pub fn cancel(&self) -> Result<()> {
        self.cancel_if(None)
    }

    /// Sends a session Cancel only if the last request dispatched on this
    /// connection has this activity ID. Use a fresh ID per query. For a
    /// [`Connection::prepare_activity`] reservation, prevents dispatch instead;
    /// the query returns [`std::io::ErrorKind::Interrupted`]. Other IDs are ignored.
    /// Before the stream opens, Cancel may reach the engine first. In that
    /// case even an acknowledged Cancel returns [`Error::Io`] with
    /// [`std::io::ErrorKind::ConnectionAborted`]. This includes cancellation
    /// during a buffered query. After this race or a lost Cancel reply, only
    /// [`Connection::close`] can use the session. Reconnect to run more queries.
    pub fn cancel_activity(&self, activity: ActivityId) -> Result<()> {
        self.cancel_if(Some(activity))
    }

    fn cancel_if(&self, activity: Option<ActivityId>) -> Result<()> {
        // Count queued cancels too: a mutex alone can admit a query between two of them.
        let mut state = self.dispatch.lock();
        if let Some((id, cancelled)) = &mut state.prepared
            && Some(*id) == activity
        {
            *cancelled = true;
            self.dispatch.idle.notify_all();
            return Ok(());
        }
        if activity.is_some() && activity != state.activity {
            return Ok(());
        }
        // Cancel uses a different connection. Until a reply arrives we can't
        // prove the engine saw the tagged request before it saw Cancel.
        let may_overtake = activity.is_some() && !state.reply_started;
        state.pending += 1;
        drop(state);
        let _pending = PendingCancel(&self.dispatch);
        let _gate = self
            .dispatch
            .serial
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.retrier.cancel();
        let mut transport = self.route.open()?;
        let request = self.context.cancel(&self.session);
        let result = exchange(&mut *transport, &request, self.retrier.start(Repeat::Never));
        if may_overtake || (activity.is_some() && result.is_err()) {
            self.dispatch.lock().uncertain_cancel = true;
        }
        result?;
        if may_overtake {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "Cancel may have preceded the tagged request; close this session",
            )
            .into());
        }
        Ok(())
    }
}

/// A Discover request: which rowset to return, and which rows of it.
///
/// Pass the request to [`Connection::discover`] or [`Connection::discover_stream`].
/// Restrictions are specific to each rowset. For example, to request only measures:
///
/// ```
/// use xmla_rs::DiscoverRequest;
///
/// let request = DiscoverRequest::new("MDSCHEMA_MEMBERS")
///     .restrict("DIMENSION_UNIQUE_NAME", "[Measures]");
/// ```
#[derive(Clone, Debug)]
pub struct DiscoverRequest {
    pub(crate) request_type: String,
    pub(crate) restrictions: Vec<(String, String)>,
}

impl DiscoverRequest {
    /// Asks for a rowset by name, such as `TMSCHEMA_COLUMNS` or `DISCOVER_SESSIONS`.
    pub fn new(request_type: impl Into<String>) -> Self {
        Self {
            request_type: request_type.into(),
            restrictions: Vec::new(),
        }
    }

    /// Keeps only rows with this value. Each rowset has its own list of allowed names, which
    /// `DISCOVER_SCHEMA_ROWSETS` returns.
    #[must_use]
    pub fn restrict(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.restrictions.push((name.into(), value.into()));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const REPLY: &str = "<Envelope><Header><Session SessionId=\"S\"/></Header><Body><ExecuteResponse><root><schema>\
        <complexType name=\"row\"><element name=\"n\" type=\"long\"/></complexType></schema>\
        <row><n>1</n></row></root></ExecuteResponse></Body></Envelope>";

    /// Can be used again only after a reply was read to its end, like a local connection.
    struct Once {
        reply: &'static [u8],
    }

    impl Transport for Once {
        fn send(&mut self, request: &Request) -> Result<()> {
            assert!(self.is_ready());
            assert!(request.envelope.contains("Session"));
            self.reply = REPLY.as_bytes();
            Ok(())
        }

        fn reply(&mut self) -> Result<crate::transport::Body<'_>> {
            Ok(self.into())
        }

        fn is_ready(&self) -> bool {
            self.reply.is_empty()
        }
    }

    impl Read for Once {
        /// Hands over one byte at a time, so that a reader can't finish early.
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.reply.read(&mut buffer[..1])
        }
    }

    #[derive(Default)]
    struct Counted(AtomicUsize);

    impl Route for Counted {
        fn open(&self) -> Result<Box<dyn Transport>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(Once { reply: b"" }))
        }
    }

    #[test]
    fn mutable_statements_remain_query_arguments() {
        let options = ConnectOptions::default();
        let mut connection = Connection::open(
            Arc::new(Counted::default()),
            None,
            &options,
            Retrier::new(&options),
        )
        .unwrap();
        let mut dax = String::from("q");
        assert_eq!(connection.query(&mut dax).unwrap().rowsets.len(), 1);
        assert_eq!(
            connection.query_stream(dax.as_mut_str()).unwrap().count(),
            3
        );
    }

    #[test]
    fn delayed_cancel_cannot_overtake_the_next_request() {
        use std::{
            sync::{Barrier, mpsc},
            thread,
            time::Duration,
        };
        struct Paused {
            opens: AtomicUsize,
            entered: Barrier,
            resume: Barrier,
        }
        impl Route for Paused {
            fn open(&self) -> Result<Box<dyn Transport>> {
                if self.opens.fetch_add(1, Ordering::Relaxed) > 0 {
                    self.entered.wait();
                    self.resume.wait();
                }
                Ok(Box::new(Once { reply: b"" }))
            }
        }
        let route = Arc::new(Paused {
            opens: AtomicUsize::new(0),
            entered: Barrier::new(2),
            resume: Barrier::new(2),
        });
        let options = ConnectOptions::default();
        let mut connection =
            Connection::open(route.clone(), None, &options, Retrier::new(&options)).unwrap();
        let cancel = connection.canceller();
        let (tx, rx) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| cancel.cancel().unwrap());
            route.entered.wait();
            s.spawn(move || {
                connection.discover(&DiscoverRequest::new("test")).unwrap();
                tx.send(()).unwrap();
            });
            let early = rx.recv_timeout(Duration::from_millis(150));
            s.spawn(|| cancel.cancel().unwrap());
            while cancel.dispatch.lock().pending != 2 {
                thread::yield_now();
            }
            route.resume.wait();
            route.entered.wait();
            let between = rx.recv_timeout(Duration::from_millis(150));
            route.resume.wait();
            assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
            assert!(matches!(between, Err(mpsc::RecvTimeoutError::Timeout)));
            rx.recv().unwrap();
        });
    }

    #[test]
    fn cancel_during_socket_replacement_prevents_sending() {
        let options = ConnectOptions::default();
        let cancel = Retrier::new(&options);
        struct Reopen(Arc<Retrier>, AtomicUsize);
        impl Route for Reopen {
            fn open(&self) -> Result<Box<dyn Transport>> {
                if self.1.fetch_add(1, Ordering::Relaxed) > 0 {
                    self.0.cancel();
                }
                Ok(Box::new(Once { reply: b"" }))
            }
        }
        let route = Arc::new(Reopen(cancel.clone(), AtomicUsize::new(0)));
        let mut connection = Connection::open(route, None, &options, cancel).unwrap();
        drop(connection.query_stream("q").unwrap());
        assert!(
            matches!(connection.query("cancelled"), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted)
        );
        connection.query("next").unwrap();
    }

    #[test]
    fn an_unusable_transport_is_replaced() {
        let route = Arc::new(Counted::default());
        let options = ConnectOptions::default();
        let retrier = Retrier::new(&options);
        let mut connection = Connection::open(route.clone(), None, &options, retrier).unwrap();
        let opened = || route.0.load(Ordering::Relaxed);

        assert_eq!(connection.query_stream("q").unwrap().count(), 3);
        assert_eq!(connection.query("q").unwrap().rowsets[0].rows.len(), 1);
        assert_eq!(opened(), 1);
        assert!(connection.query_stream("q").unwrap().next().is_some());
        assert_eq!(connection.query("q").unwrap().rowsets[0].rows.len(), 1);
        assert_eq!(opened(), 2);
    }

    #[test]
    fn cancellation_before_registration_prevents_dispatch() {
        struct NoSend;
        impl Transport for NoSend {
            fn send(&mut self, _: &Request) -> Result<()> {
                panic!("cancelled query reached the transport")
            }

            fn reply(&mut self) -> Result<crate::transport::Body<'_>> {
                unreachable!()
            }
        }
        let options = ConnectOptions::default();
        let route = Arc::new(Counted::default());
        let mut connection =
            Connection::open(route.clone(), None, &options, Retrier::new(&options)).unwrap();
        let cancel = connection.canceller();
        let id = ActivityId::new_v4();
        let _guard = connection.prepare_activity(id).unwrap();
        cancel.cancel_activity(id).unwrap();
        assert!(connection.prepare_activity(ActivityId::new_v4()).is_err());
        connection
            .query_with_activity("other", ActivityId::new_v4())
            .unwrap();
        connection.transport = Box::new(NoSend);
        assert!(matches!(connection.query_stream_with_activity("q", id),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted));
        let id = ActivityId::new_v4();
        let _guard = connection.prepare_activity(id).unwrap();
        cancel.cancel_activity(id).unwrap();
        assert!(matches!(connection.query_with_activity("q", id),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted));
        #[cfg(feature = "arrow")]
        {
            let id = ActivityId::new_v4();
            let _guard = connection.prepare_activity(id).unwrap();
            cancel.cancel_activity(id).unwrap();
            assert!(
                matches!(connection.query_arrow_stream_with_activity("q", id),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::Interrupted)
            );
        }
        assert_eq!(route.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cancel_between_the_send_check_and_delivery_is_uncertain() {
        struct Overtaken(Canceller, ActivityId, Once);
        impl Transport for Overtaken {
            fn send(&mut self, request: &Request) -> Result<()> {
                // The default send_with has just passed check_cancelled().
                assert!(matches!(self.0.cancel_activity(self.1), Err(Error::Io(e))
                    if e.kind() == std::io::ErrorKind::ConnectionAborted));
                self.2.send(request)
            }

            fn reply(&mut self) -> Result<crate::transport::Body<'_>> {
                self.2.reply()
            }
        }
        let options = ConnectOptions::default();
        let mut connection = Connection::open(
            Arc::new(Counted::default()),
            None,
            &options,
            Retrier::new(&options),
        )
        .unwrap();
        let id = ActivityId::new_v4();
        let _guard = connection.prepare_activity(id).unwrap();
        connection.transport = Box::new(Overtaken(connection.canceller(), id, Once { reply: b"" }));
        drop(connection.query_stream_with_activity("q", id).unwrap());
        assert!(
            matches!(connection.start_trace_until(&[EventClass::QueryBegin], Instant::now() + std::time::Duration::from_secs(5)),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionAborted)
        );
        assert!(matches!(connection.query("next"), Err(Error::Io(e))
            if e.kind() == std::io::ErrorKind::ConnectionAborted));
        assert!(
            matches!(connection.delete_trace_until("abandoned", Instant::now() + std::time::Duration::from_secs(5)),
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionAborted)
        );
    }

    #[test]
    fn a_lost_activity_cancel_reply_prevents_session_reuse() {
        struct Lost;
        impl Route for Lost {
            fn open(&self) -> Result<Box<dyn Transport>> {
                Ok(Box::new(Lost))
            }
        }
        impl Transport for Lost {
            fn send(&mut self, request: &Request) -> Result<()> {
                assert!(request.envelope.contains("<Cancel "));
                Ok(())
            }

            fn reply(&mut self) -> Result<crate::transport::Body<'_>> {
                Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into())
            }
        }
        let options = ConnectOptions::default();
        let mut connection = Connection::open(
            Arc::new(Counted::default()),
            None,
            &options,
            Retrier::new(&options),
        )
        .unwrap();
        let mut cancel = connection.canceller();
        cancel.route = Arc::new(Lost);
        let id = ActivityId::new_v4();
        let stream = connection.query_stream_with_activity("q", id).unwrap();
        assert!(cancel.cancel_activity(id).is_err());
        drop(stream);
        assert!(
            matches!(connection.query("next"), Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::ConnectionAborted)
        );
        connection.close().unwrap();
    }

    #[test]
    fn tagged_streams_keep_bindings_and_never_replay_an_uncertain_send() {
        struct Check(Once);
        impl Transport for Check {
            fn send(&mut self, request: &Request) -> Result<()> {
                self.0.send(request)
            }

            fn send_with(
                &mut self,
                request: &Request,
                attempts: &Attempts<'_>,
                streaming: bool,
            ) -> Result<()> {
                assert!(streaming && request.redact);
                assert_eq!(attempts.repeat(), Repeat::IfNotRun);
                for property in ["DbpropMsmdActivityID", "DbpropMsmdRequestID"] {
                    assert!(
                        request
                            .envelope
                            .contains(&format!("<{property}>{}", ActivityId::nil()))
                    );
                }
                assert!(request.envelope.contains("<Name>p</Name>"));
                self.send(request)
            }

            fn reply(&mut self) -> Result<crate::transport::Body<'_>> {
                self.0.reply()
            }

            fn is_ready(&self) -> bool {
                self.0.is_ready()
            }
        }
        let options = ConnectOptions::default().repeat_queries(true);
        let route = Arc::new(Counted::default());
        let mut connection =
            Connection::open(route.clone(), None, &options, Retrier::new(&options)).unwrap();
        connection.transport = Box::new(Check(Once { reply: b"" }));
        let cancel = connection.canceller();
        let query = Query::new("EVALUATE {@p}").bind("p", crate::Value::Integer(1));
        let mut rows = connection
            .query_stream_with_activity(query, ActivityId::nil())
            .unwrap();
        assert!(matches!(rows.nth(1), Some(Ok(crate::ResultEvent::Row(_)))));
        cancel.cancel_activity(ActivityId::nil()).unwrap();
        drop(rows);
        let mut next = connection.query_stream("next").unwrap();
        cancel.cancel_activity(ActivityId::nil()).unwrap();
        assert!(matches!(next.nth(1), Some(Ok(crate::ResultEvent::Row(_)))));
        assert_eq!(route.0.load(Ordering::Relaxed), 3);
    }

    #[cfg(feature = "arrow")]
    #[test]
    fn arrow_queries_share_the_session_with_rows_and_discover() {
        let route = Arc::new(Counted::default());
        let options = ConnectOptions::default();
        let retrier = Retrier::new(&options);
        let mut connection = Connection::open(route.clone(), None, &options, retrier).unwrap();
        let result = connection.query_arrow("q").unwrap();
        assert_eq!(result.rowsets[0].batches[0].num_rows(), 1);
        let rows = connection.discover(&DiscoverRequest::new("test")).unwrap();
        assert_eq!(rows.rows, [[crate::Value::Integer(1)]]);
        assert_eq!(route.0.load(Ordering::Relaxed), 1);
        let mut stream = connection.query_arrow_stream("q").unwrap();
        assert!(matches!(
            stream.nth(1),
            Some(Ok(crate::ArrowEvent::Batch(_)))
        ));
        drop(stream);
        assert_eq!(connection.query("q").unwrap().rowsets[0], rows);
        assert_eq!(route.0.load(Ordering::Relaxed), 2);
    }
}
