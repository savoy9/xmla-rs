//! Query Power BI from Rust without a .NET runtime or Microsoft client library.
//!
//! Use the same XMLA driver to run DAX, stream typed rows, read metadata and trace
//! queries in the Power BI service or in Power BI Desktop on Windows.
//!
//! **Alpha.** The API can change in any release. Microsoft doesn't support this
//! driver. Service connections rely on undocumented discovery calls that can change
//! without notice. We've tested the service only as a workspace admin.
//! Remote Analysis Services, MDX and model editing are out of scope.
//!
//! # Connect and query
//!
//! Open a [`Connection`] for one model. On Windows, [`find_desktop_instances`]
//! lists local engines for [`Connection::desktop`], which uses your Windows identity.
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
//! Calls are synchronous: the calling thread waits for the reply. Use one
//! connection per query if you run queries in parallel. In async code, run
//! driver calls on a separate thread.
//!
//! Pass a [`Query`] instead of a string to supply typed XMLA parameters.
//!
//! # Choose a result format
//!
//! - [`Connection::query`] buffers one [`Rowset`] per `EVALUATE` in a [`QueryResult`].
//!   On failure, [`ServerError::completed`] can contain earlier results.
//! - [`Connection::query_stream`] yields [`ResultEvent`]s as rows arrive. Wait for
//!   [`ResultEvent::RowsetEnd`] before treating a rowset as complete.
//! - Enable the optional `arrow` feature for `Connection::query_arrow` and
//!   `Connection::query_arrow_stream`. Both build record batches directly from XMLA.
//! - [`Connection::metadata`] returns typed [`tmschema`] records. Use
//!   [`Connection::discover`] for other rowsets or to specify restrictions.
//!
//! Only pass statements you trust with your permissions. Results, metadata, engine
//! messages and [`trace`] events can contain private data. Traces create server
//! objects; [`Connection::clear_cache`] affects everyone using the model.

#[cfg(feature = "arrow")]
mod arrow;
mod connection;
mod error;
mod options;
mod query;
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

#[cfg(any(windows, doc))]
mod desktop;

#[cfg(feature = "arrow")]
pub use arrow::{ArrowEvent, ArrowResult, ArrowRowset, ArrowStream};
pub use connection::{Canceller, Connection, DiscoverRequest, PendingActivity};
#[cfg(any(windows, doc))]
pub use desktop::{DesktopInstance, find_desktop_instances};
pub use error::{Error, Location, Result, ServerError, ServerMessage, Severity};
pub use options::{ConnectOptions, Encoding};
pub use query::Query;
pub use retry::Retry;
pub use rowset::{Column, QueryResult, Rowset};
pub use stream::{ResultEvent, ResultStream};
pub use token::{AccessToken, TokenSource};
pub use value::{ColumnType, Value};
