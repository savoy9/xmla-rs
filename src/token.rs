//! Access tokens and where they come from.

use std::{error::Error as StdError, fmt};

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

    pub(crate) fn same_token(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(..)")
    }
}

/// Supplies access tokens for as long as a connection lives.
///
/// Implemented for closures that return a `Result<AccessToken, E>`, and for a single
/// [`AccessToken`], with which the connection stops working when that token expires.
pub trait TokenSource: Send + Sync {
    /// Returns a token that is valid now. It may return the same one as before.
    ///
    /// The driver calls this when it connects and then about once per token lifetime, from
    /// whichever thread is using the connection or cancelling.
    fn token(&self) -> Result<AccessToken, Box<dyn StdError + Send + Sync>>;
}

impl TokenSource for AccessToken {
    fn token(&self) -> Result<AccessToken, Box<dyn StdError + Send + Sync>> {
        Ok(self.clone())
    }
}

impl<F, E> TokenSource for F
where
    F: Fn() -> Result<AccessToken, E> + Send + Sync,
    E: Into<Box<dyn StdError + Send + Sync>>,
{
    fn token(&self) -> Result<AccessToken, Box<dyn StdError + Send + Sync>> {
        self().map_err(Into::into)
    }
}
