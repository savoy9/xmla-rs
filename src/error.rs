//! Errors.

use crate::Rowset;
use std::{fmt, io, time::Duration};

/// Shorthand for a result with this crate's [`enum@Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Why a call failed. Treat errors as private: they can name workspaces, contain
/// engine messages or carry completed results. The driver withholds token source
/// error details because they may contain credentials.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The engine ran the request and reported a failure.
    Server(ServerError),
    /// An argument is not usable, such as a malformed workspace address.
    InvalidInput(String),
    /// The token's user cannot see a workspace with this name.
    WorkspaceNotFound(String),
    /// The workspace has no capacity that offers XMLA.
    NoCapacity(String),
    /// The [`TokenSource`](crate::TokenSource) gave no token.
    Token(Box<dyn std::error::Error + Send + Sync>),
    /// A service call was refused. Status 401 or 403 can mean that the token has expired.
    Http {
        /// The call that failed.
        step: &'static str,
        /// The HTTP status code.
        status: u16,
        /// The service's name for the problem, if it gave one.
        code: Option<String>,
        /// How long the service asked to be left alone.
        retry_after: Option<Duration>,
    },
    /// The network failed while talking to the service.
    Network {
        /// The call that failed.
        step: &'static str,
        /// Whether the request may have reached the engine and run.
        may_have_run: bool,
        /// What went wrong.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// Reading or writing failed.
    Io(io::Error),
    /// Sign-in failed or the engine did not confirm the requested identity.
    SignIn(String),
    /// A reply named a host outside Microsoft's Power BI domains, so nothing was sent to it.
    UntrustedHost(String),
    /// The reply is not what the protocol describes.
    Protocol(String),
    /// Discard the measurement. The trace ended, timed out or is missing events.
    IncompleteTrace(&'static str),
    /// The engine refused the trace Create. This call created no trace.
    /// The original error, including all engine codes, is retained.
    TraceCreateRefused(ServerError),
    /// Trace startup was cancelled. Cleanup, if needed, runs on a worker.
    TraceCancelled {
        /// Keep this ID for reconciliation if Create may have been sent.
        trace_id: Option<String>,
    },
    /// The caller's trace management deadline elapsed. An in-flight command can
    /// still finish. This is not a subscription or query timeout.
    TraceDeadline {
        /// If present, the trace may still exist. Reconcile this ID on the same
        /// target before discarding the ownership record. `None` means no Create
        /// could run or deletion was confirmed.
        trace_id: Option<String>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server(e) => e.fmt(f),
            Self::InvalidInput(why) => f.write_str(why),
            Self::WorkspaceNotFound(name) => write!(f, "workspace {name:?} was not found"),
            Self::NoCapacity(name) => {
                write!(
                    f,
                    "workspace {name:?} is not on a capacity that offers XMLA"
                )
            }
            Self::Token(e) => write!(f, "getting an access token: {e}"),
            Self::Http {
                step, status, code, ..
            } => match code {
                Some(code) => write!(f, "{step}: HTTP {status} ({code})"),
                None => write!(f, "{step}: HTTP {status}"),
            },
            Self::Network { step, source, .. } => write!(f, "{step}: {source}"),
            Self::Io(e) => e.fmt(f),
            Self::SignIn(why) => write!(f, "sign-in failed: {why}"),
            Self::UntrustedHost(host) => write!(f, "refused to contact untrusted host {host:?}"),
            Self::Protocol(why) => write!(f, "unexpected reply: {why}"),
            Self::IncompleteTrace(why) => write!(f, "incomplete trace: {why}"),
            Self::TraceCreateRefused(e) => write!(f, "trace Create refused: {e}"),
            Self::TraceCancelled { trace_id: Some(_) } => {
                f.write_str("trace startup cancelled; the trace may still exist")
            }
            Self::TraceCancelled { trace_id: None } => f.write_str("trace startup cancelled"),
            Self::TraceDeadline { trace_id: Some(_) } => {
                f.write_str("trace deadline elapsed; the trace may still exist")
            }
            Self::TraceDeadline { trace_id: None } => f.write_str("trace deadline elapsed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Network { source, .. } | Self::Token(source) => Some(source.as_ref()),
            Self::Io(e) => e.source(),
            Self::TraceCreateRefused(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    /// Unwraps this crate's own errors, which readers have to pass through `io::Error`.
    fn from(e: io::Error) -> Self {
        e.downcast::<Error>().unwrap_or_else(Self::Io)
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        io::Error::other(e)
    }
}

/// A failure reported by the engine.
///
/// Start with [`Self::primary`] for the error code and location. Check
/// [`Self::is_session_lost`] before reusing a connection. A throttled request
/// may already have run; see [`ConnectOptions::repeat_queries`](crate::ConnectOptions::repeat_queries).
#[derive(Clone, PartialEq)]
#[non_exhaustive]
pub struct ServerError {
    /// What the engine said, warnings included. There is always at least one error.
    pub messages: Vec<ServerMessage>,
    /// Row results that were complete before the failure. For `query`, the failed `EVALUATE` is at
    /// index `completed.len()`; any rows it had already returned are dropped. This is always empty
    /// in the error that ends a [`ResultStream`](crate::ResultStream).
    pub completed: Vec<Rowset>,
    /// Complete results before a failed [`Connection::query_arrow`](crate::Connection::query_arrow).
    /// Empty for streams and row queries. The failed rowset is never included.
    #[cfg(feature = "arrow")]
    pub completed_arrow: Vec<crate::ArrowRowset>,
}

impl fmt::Debug for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let completed = self.completed.len();
        #[cfg(feature = "arrow")]
        let completed = completed + self.completed_arrow.len();
        f.debug_struct("ServerError")
            .field("messages", &self.messages)
            .field("completed_rowsets", &completed)
            .finish()
    }
}

impl ServerError {
    /// The message that best explains the failure.
    pub fn primary(&self) -> Option<&ServerMessage> {
        let errors = || {
            self.messages
                .iter()
                .filter(|m| m.severity == Severity::Error)
        };
        errors().find(|m| m.is_primary).or_else(|| errors().next())
    }

    /// Whether the request stopped because it was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.has_code(CANCELLED)
    }

    /// Whether the session no longer exists, so that only a new connection can help. The engine ends
    /// sessions that are idle for long, or when it moves or reloads the model.
    pub fn is_session_lost(&self) -> bool {
        self.has_code(SESSION_LOST) || self.has_code(SESSION_MOVED)
    }

    /// Whether the engine's edition or the model's compatibility level lacks what was asked for. For
    /// example, a model below level 1702 has no functions to list.
    pub fn is_unavailable(&self) -> bool {
        self.has_code(UNAVAILABLE)
    }

    /// Whether the service refused or stopped the request to protect a busy server. The same request
    /// can work a little later, but the engine may already have run part of it.
    pub fn is_throttled(&self) -> bool {
        self.has_code(THROTTLED)
    }

    pub(crate) fn create_refused(&self) -> bool {
        // Positive evidence only: a generic XMLA failure (including a SOAP
        // fault) can describe communication trouble or an interrupted command.
        const E_ACCESSDENIED: u32 = 0x8007_0005;
        self.completed.is_empty()
            && self.primary().is_some()
            && self
                .messages
                .iter()
                .filter(|m| m.severity == Severity::Error)
                .all(|m| m.code == Some(E_ACCESSDENIED))
    }

    fn has_code(&self, code: u32) -> bool {
        self.messages.iter().any(|m| m.code == Some(code))
    }
}

/// "The operation was cancelled by the user."
const CANCELLED: u32 = 0xc11c_000a;
/// "Either the session does not exist or it has already expired." Also the reply to a request to
/// end a session.
const SESSION_LOST: u32 = 0xc10c_000a;
/// "The session was cancelled because the session's current owning core service has changed."
const SESSION_MOVED: u32 = 0xc11c_001f;
/// "The operation was throttled by Power BI because the server is under memory pressure."
const THROTTLED: u32 = 0xc101_0029;
/// "... unavailable in the current edition of the server or the compatibility level of the database."
const UNAVAILABLE: u32 = 0xc142_0029;

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.primary() {
            Some(m) => m.fmt(f),
            None => f.write_str("the engine reported a failure without a message"),
        }
    }
}

impl std::error::Error for ServerError {}

/// Whether a [`ServerMessage`] stopped the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// The request failed.
    Error,
    /// The request went on.
    Warning,
}

/// An error or warning from the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerMessage {
    /// Whether the request failed because of it.
    pub severity: Severity,
    /// The engine's error code, usually written in hexadecimal.
    pub code: Option<u32>,
    /// The message, without the tags the engine puts around names from the model.
    /// With impersonation or query parameters, the driver withholds the text
    /// because it can contain identities or bound values.
    pub text: String,
    /// Where in the query text the problem is.
    pub location: Option<Location>,
    /// Whether the engine marked this as the main message.
    pub is_primary: bool,
}

impl fmt::Display for ServerMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)?;
        match self.code {
            Some(code) => write!(f, " ({code:#010x})"),
            None => Ok(()),
        }
    }
}

/// A span of query text. Lines and columns start at 1 and both ends are included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Location {
    /// Line of the first character.
    pub start_line: u32,
    /// Column of the first character.
    pub start_column: u32,
    /// Line of the last character.
    pub end_line: u32,
    /// Column of the last character.
    pub end_column: u32,
}
