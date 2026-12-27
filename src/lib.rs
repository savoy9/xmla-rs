//! Run DAX, read metadata and trace queries on Power BI semantic models over XMLA.
//!
//! This is a blocking, **alpha** driver. It needs no .NET runtime or Microsoft client
//! library. Microsoft doesn't support it. Service discovery uses undocumented calls
//! and has only been tested as a workspace admin. The API can change in any release.
//! Remote Analysis Services, MDX and model editing are out of scope.
//!
//! # Connect and query
//!
//! Open a [`Connection`] for one model. On Windows, `find_desktop_instances`
//! lists local engines for `Connection::desktop`, which uses your Windows identity.
//! For the service, pass [`Connection::service`] the workspace's XMLA address,
//! the model name and a [`TokenSource`] for `https://analysis.windows.net/powerbi/api`.
//! See the [quickstarts](https://github.com/savoy9/xmla-rs#install) for runnable
//! Desktop and Azure CLI examples.
//!
//! Once connected, the same code works on either target:
//!
//! ```no_run
//! use xmla_rs::{Connection, Result, Value};
//!
//! fn check_model(mut connection: Connection) -> Result<()> {
//!     let result = connection.query("EVALUATE {42}")?;
//!     assert_eq!(result.rowsets[0].rows, [[Value::Integer(42)]]);
//!     connection.close()
//! }
//! ```
//!
//! # Choose a result format
//!
//! - [`Connection::query`] buffers one [`Rowset`] per `EVALUATE` in a [`QueryResult`].
//!   On failure, [`ServerError::completed`] can contain earlier results.
//! - [`Connection::query_stream`] yields [`ResultEvent`]s as rows arrive. Wait for
//!   [`ResultEvent::RowsetEnd`] before treating a rowset as complete.
//! - [`Connection::metadata`] returns typed [`tmschema`] records. Use
//!   [`Connection::discover`] for other rowsets or to specify restrictions.
//!
//! Only pass statements you trust with your permissions. Results, metadata, engine
//! messages and [`trace`] events can contain private data. Traces create server
//! objects; [`Connection::clear_cache`] affects everyone using the model.

mod connection;
mod error;
mod options;
mod reply;
mod retry;
mod rowset;
mod service;
mod soap;
mod stream;
pub mod tmschema;
mod token;
pub mod trace;
mod transport;
mod value;
mod view_as;
mod xpress;

#[cfg(windows)]
mod desktop;

pub use connection::{Canceller, Connection, DiscoverRequest};
#[cfg(windows)]
pub use desktop::{DesktopInstance, find_desktop_instances};
pub use error::{Error, Location, Result, ServerError, ServerMessage, Severity};
pub use options::{ConnectOptions, Encoding};
pub use retry::Retry;
pub use rowset::{Column, QueryResult, Rowset};
pub use stream::{ResultEvent, ResultStream};
pub use token::{AccessToken, TokenSource};
pub use value::{ColumnType, Value};
