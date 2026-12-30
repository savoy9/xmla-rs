//! Connection settings.

use crate::{Retry, service::LastRoute, view_as::ViewAs};
use std::{fmt, sync::Arc, time::Duration};

/// Preferred reply format. The engine can answer in another supported format.
/// Floating-point values keep the sign of zero sent on the wire: binary XML
/// can preserve negative zero where text XML sends zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encoding {
    /// Plain XML.
    Plain,
    /// XML compressed by the engine.
    #[default]
    Xpress,
    /// Binary XML. Without compression this can be slower than XML for text.
    Sx,
    /// Compressed binary XML, for faster reads of large results.
    SxXpress,
}

/// Settings for a [`Connection`](crate::Connection).
///
/// Start with [`ConnectOptions::default`] and set options before opening a session.
/// The default requests compressed text XML, sets a ten-minute engine timeout and
/// allows up to one minute of retry delays. Queries that may have run aren't repeated
/// unless you opt in with [`repeat_queries`](Self::repeat_queries).
///
/// Clones share one in-memory service resolution, including credentials. It can be
/// reused for up to one minute. The credentials may stay in memory longer, until
/// replaced or the last holder is dropped. Use fresh options to force a new lookup.
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub(crate) last_route: LastRoute,
    pub(crate) encoding: Encoding,
    pub(crate) timeout: Duration,
    pub(crate) application_name: Option<String>,
    pub(crate) retry_time: Duration,
    pub(crate) repeat_queries: bool,
    pub(crate) on_retry: Option<OnRetry>,
    pub(crate) view_as: ViewAs,
}

#[derive(Clone)]
pub(crate) struct OnRetry(pub(crate) Arc<dyn Fn(&Retry) + Send + Sync>);

impl fmt::Debug for OnRetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnRetry(..)")
    }
}

impl Default for ConnectOptions {
    /// Compressed replies, a 10 minute timeout, no application name, up to a minute of waiting to
    /// retry, and no repeated queries.
    fn default() -> Self {
        Self {
            last_route: LastRoute::default(),
            encoding: Encoding::default(),
            timeout: Duration::from_secs(600),
            application_name: None,
            retry_time: Duration::from_secs(60),
            repeat_queries: false,
            on_retry: None,
            view_as: ViewAs::default(),
        }
    }
}

impl ConnectOptions {
    /// Restricts a new session to the named roles. Supply one name per item, not a
    /// comma-separated string. An empty list is an error, not a return to full access.
    ///
    /// Opening fails unless the catalog reports exactly these roles. Use a separate
    /// unrestricted connection for metadata.
    #[must_use]
    pub fn roles(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.view_as.roles = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Sets the user name for a new session. Opening fails unless the engine confirms it.
    ///
    /// On Desktop, also specify [`roles`](Self::roles). The name can be fictitious:
    /// Desktop simulates the identity, not its membership. On the service, supply a
    /// real UPN; the caller must be a workspace admin. Only the signed-in admin's own
    /// UPN has been tested successfully there, without explicit roles.
    #[must_use]
    pub fn effective_user(mut self, name: impl Into<String>) -> Self {
        self.view_as.user = Some(name.into());
        self
    }

    /// Requests a reply format. The default is [`Encoding::Xpress`].
    #[must_use]
    pub fn encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// Sets how long the engine may work on one request, rounded up to a whole second. The engine
    /// enforces it; the driver gives up a minute later if no reply has come.
    /// While you read a stream, the time you take between rows can count too.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the application name that appears in the engine's session list and traces.
    #[must_use]
    pub fn application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = Some(name.into());
        self
    }

    /// Sets how long one call may wait, in total, before sending a request to the service again.
    /// The limit includes discovery, redirects, token renewal and the XMLA exchange.
    /// Zero turns off retries and rediscovery. A refused capacity token (HTTP 401) can
    /// still be replaced once without waiting, except for cancel, session teardown,
    /// trace subscription and automatic trace cleanup.
    ///
    /// The driver tries again when the service is throttling, when it can't be reached, and when a
    /// connection drops. If the service asks for a longer wait than this, the call fails at once
    /// and the error says how long to wait.
    ///
    /// A request that may already have run is sent again only if that does no harm. That is true of
    /// Discover requests and starting a session. For queries, see
    /// [`repeat_queries`](Self::repeat_queries).
    #[must_use]
    pub fn retry_time(mut self, time: Duration) -> Self {
        self.retry_time = time;
        self
    }

    /// Allows [`query`](crate::Connection::query) to send its text again when the engine may already
    /// have run it: after a dropped connection, or when the engine reports that
    /// [it was throttled](crate::ServerError::is_throttled). Turn this on only if every text you pass
    /// is a query that changes nothing.
    #[must_use]
    pub fn repeat_queries(mut self, allow: bool) -> Self {
        self.repeat_queries = allow;
        self
    }

    /// Calls a function before each retry, including those made while connecting.
    #[must_use]
    pub fn on_retry(mut self, callback: impl Fn(&Retry) + Send + Sync + 'static) -> Self {
        self.on_retry = Some(OnRetry(Arc::new(callback)));
        self
    }

    /// The engine reads zero as "no limit", so the shortest timeout is one second.
    pub(crate) fn timeout_seconds(&self) -> u64 {
        let whole = self.timeout.as_secs();
        (whole + u64::from(self.timeout.subsec_nanos() > 0)).max(1)
    }

    /// How long to wait on the network before giving up.
    pub(crate) fn network_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds().saturating_add(60))
    }
}
