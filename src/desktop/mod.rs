//! The engine inside a local Power BI Desktop.

mod dime;
mod find;
mod sspi;
mod tcp;

pub use find::{DesktopInstance, find_desktop_instances};
pub(crate) use tcp::route;
