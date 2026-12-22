//! Connections, queries and cancelling.

use crate::{
    AccessToken, ConnectOptions, Error, QueryResult, Result, Rowset, service,
    soap::{Context, Session},
    transport::{Route, Transport, exchange},
};
use std::sync::Arc;

/// The engine's way of saying that the session just ended, sent in reply to a request to end it.
const SESSION_ENDED: u32 = 0xc10c_000a;

/// A session with an engine.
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
    pub fn service(
        workspace: &str,
        model: &str,
        token: AccessToken,
        options: &ConnectOptions,
    ) -> Result<Self> {
        let route = service::route(workspace, model, &token, options)?;
        Self::open(Arc::new(route), Some(model.to_owned()), options)
    }

    /// Connects to a local Power BI Desktop as the current Windows user.
    ///
    /// [`find_desktop_instances`](crate::find_desktop_instances) finds the port.
    #[cfg(windows)]
    pub fn desktop(port: u16, options: &ConnectOptions) -> Result<Self> {
        Self::open(
            Arc::new(crate::desktop::route(port, options)),
            None,
            options,
        )
    }

    pub(crate) fn open(
        route: Arc<dyn Route>,
        catalog: Option<String>,
        options: &ConnectOptions,
    ) -> Result<Self> {
        let context = Context {
            catalog,
            options: options.clone(),
        };
        let mut transport = route.open()?;
        let reply = exchange(&mut *transport, &context.statement(Session::Begin, ""))?;
        let session = reply
            .session_id
            .ok_or_else(|| Error::Protocol("the engine did not start a session".into()))?;
        let canceller = Canceller {
            route,
            context: context.clone(),
            session: session.into(),
        };
        Ok(Self {
            transport,
            context,
            canceller,
        })
    }

    /// Runs a DAX query and returns one rowset per `EVALUATE`.
    ///
    /// If an `EVALUATE` fails, the error holds the results that were complete before it.
    ///
    /// The text goes to the engine unchanged, and an engine also accepts other statements here.
    /// Don't pass text from a source you wouldn't trust with your permissions on the model.
    pub fn query(&mut self, dax: &str) -> Result<QueryResult> {
        let request = self
            .context
            .statement(Session::Use(&self.canceller.session), dax);
        let reply = exchange(&mut *self.transport, &request)?;
        Ok(QueryResult {
            rowsets: reply.rowsets,
            warnings: reply.warnings,
        })
    }

    /// Runs a Discover request, which reads metadata about the engine or model.
    pub fn discover(&mut self, request: &DiscoverRequest) -> Result<Rowset> {
        let request = self
            .context
            .discover(Session::Use(&self.canceller.session), request)?;
        let mut rowsets = exchange(&mut *self.transport, &request)?.rowsets;
        match (rowsets.pop(), rowsets.is_empty()) {
            (Some(rowset), true) => Ok(rowset),
            _ => Err(Error::Protocol(
                "a Discover reply without exactly one rowset".into(),
            )),
        }
    }

    /// Returns a handle that can stop this connection's queries from another thread.
    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    /// Ends the session.
    pub fn close(mut self) -> Result<()> {
        let request = self
            .context
            .statement(Session::End(&self.canceller.session), "");
        match exchange(&mut *self.transport, &request) {
            Err(Error::Server(e)) if e.messages.iter().any(|m| m.code == Some(SESSION_ENDED)) => {
                Ok(())
            }
            other => other.map(|_| ()),
        }
    }
}

/// Stops a [`Connection`]'s running request. Cheap to clone and usable from any thread.
#[derive(Clone)]
pub struct Canceller {
    route: Arc<dyn Route>,
    context: Context,
    session: Arc<str>,
}

impl Canceller {
    /// Asks the engine to stop what the connection is running, over a separate connection.
    ///
    /// The stopped call returns an [`Error::Server`] for which
    /// [`is_cancelled`](crate::ServerError::is_cancelled) is true, and the connection stays usable.
    /// The request can still finish first, and nothing happens if none is running. A request that
    /// starts later is not affected.
    pub fn cancel(&self) -> Result<()> {
        let mut transport = self.route.open()?;
        exchange(&mut *transport, &self.context.cancel(&self.session)).map(|_| ())
    }
}

/// A Discover request: which rowset to return, and which rows of it.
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
