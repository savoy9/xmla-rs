//! Connection settings.

use std::{fmt, time::Duration};

/// How replies are encoded on the wire. Results are the same either way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Encoding {
    /// Plain XML.
    Plain,
    /// XML compressed by the engine.
    #[default]
    Xpress,
}

/// Settings for a [`Connection`](crate::Connection).
#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub(crate) encoding: Encoding,
    pub(crate) timeout: Duration,
    pub(crate) application_name: Option<String>,
}

impl Default for ConnectOptions {
    /// Compressed replies, a 10 minute timeout and no application name.
    fn default() -> Self {
        Self {
            encoding: Encoding::default(),
            timeout: Duration::from_secs(600),
            application_name: None,
        }
    }
}

impl ConnectOptions {
    /// Sets how replies are encoded.
    #[must_use]
    pub fn encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// Sets how long the engine may work on one request, rounded up to a whole second. The engine
    /// enforces it; the driver gives up a minute later if no reply has come.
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

/// A Microsoft Entra access token for `https://analysis.windows.net/powerbi/api`.
///
/// Its `Debug` output hides the token.
#[derive(Clone)]
pub struct AccessToken(String);

impl AccessToken {
    /// Wraps a token, without the `Bearer` prefix.
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The value of an `Authorization` header.
    pub(crate) fn header(&self, scheme: &str) -> String {
        format!("{scheme} {}", self.0.trim())
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(..)")
    }
}
