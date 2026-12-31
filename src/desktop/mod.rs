//! The engine inside a local Power BI Desktop.

#[cfg(windows)]
mod dime;
mod find;
#[cfg(windows)]
mod sspi;
#[cfg(windows)]
mod tcp;

pub use find::{DesktopInstance, find_desktop_instances};
#[cfg(windows)]
pub(crate) use tcp::route;
