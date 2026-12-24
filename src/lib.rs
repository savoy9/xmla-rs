//! XMLA driver for Power BI semantic models and local Power BI Desktop.
//!
//! ```no_run
//! use xmla_rs::{AccessToken, ConnectOptions, Connection};
//!
//! # fn token() -> String { String::new() }
//! # fn main() -> xmla_rs::Result<()> {
//! let mut connection = Connection::service(
//!     "powerbi://api.powerbi.com/v1.0/myorg/My workspace",
//!     "My model",
//!     AccessToken::new(token()),
//!     &ConnectOptions::default(),
//! )?;
//! let result = connection.query("EVALUATE ROW(\"answer\", 42)")?;
//! println!("{:?}", result.rowsets[0].rows);
//! connection.close()?;
//! # Ok(())
//! # }
//! ```
//!
//! Calls block. A [`Connection`] runs one request at a time, and a [`Canceller`] can stop that
//! request from another thread.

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
