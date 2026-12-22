//! The Power BI service.

mod http;
mod resolve;

use crate::{
    AccessToken, ConnectOptions, Error, Result, TokenSource,
    retry::{Repeat, Retrier},
};
use std::{sync::Arc, time::Duration};

const PREFIX: &str = "powerbi://api.powerbi.com/v1.0/myorg/";

/// Finds the engine that hosts a model.
pub(crate) fn route(
    address: &str,
    model: &str,
    tokens: Box<dyn TokenSource>,
    options: &ConnectOptions,
    retrier: &Arc<Retrier>,
) -> Result<http::HttpRoute> {
    let workspace = workspace_name(address)?;
    if model.trim().is_empty() {
        return Err(Error::InvalidInput("the model name is empty".into()));
    }
    let limit = options.network_timeout();
    let rest_agent = http::agent(limit.min(Duration::from_secs(60)));
    let rest = http::UreqRest::new(&rest_agent, retrier, Repeat::Always);
    let (endpoint, credential) = resolve::resolve(&rest, &workspace, model, &ask(&*tokens)?)?;

    let request = endpoint.token_request.clone();
    let renewing = retrier.clone();
    let renew = move |repeat| {
        let rest = http::UreqRest::new(&rest_agent, &renewing, repeat);
        resolve::capacity_token(&rest, &ask(&*tokens)?, &request)
    };
    Ok(http::HttpRoute::new(
        http::streaming_agent(limit),
        endpoint,
        credential,
        Box::new(renew),
        retrier.clone(),
    ))
}

fn ask(tokens: &dyn TokenSource) -> Result<AccessToken> {
    tokens.token().map_err(Error::Token)
}

fn workspace_name(address: &str) -> Result<String> {
    let bad = || {
        Error::InvalidInput(format!(
            "expected a workspace address like \"{PREFIX}My workspace\", got {address:?}"
        ))
    };
    let (prefix, name) = address
        .trim()
        .split_at_checked(PREFIX.len())
        .ok_or_else(bad)?;
    let name = name.strip_suffix('/').unwrap_or(name);
    if !prefix.eq_ignore_ascii_case(PREFIX) || name.is_empty() || name.contains(['/', '?', '#']) {
        return Err(bad());
    }
    percent_decode(name).ok_or_else(bad)
}

/// Decodes `%20` and the like. A `%` that starts no valid escape is kept, since names can hold one.
fn percent_decode(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let hex = |b: u8| char::from(b).to_digit(16);
        match (first, tail) {
            (b'%', [a, b, after @ ..]) if hex(*a).is_some() && hex(*b).is_some() => {
                out.push((hex(*a)? * 16 + hex(*b)?) as u8);
                rest = after;
            }
            _ => {
                out.push(*first);
                rest = tail;
            }
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_addresses() {
        let name = |rest: &str| workspace_name(&format!("{PREFIX}{rest}")).ok();
        assert_eq!(name("Sales team").as_deref(), Some("Sales team"));
        assert_eq!(name("Sales%20caf%C3%A9/").as_deref(), Some("Sales café"));
        assert_eq!(name("100% done").as_deref(), Some("100% done"));
        assert_eq!(name(""), None);
        assert_eq!(name("a?readonly"), None);
        assert!(workspace_name("powerbi://api.powerbi.com/v1.0/contoso.com/Sales").is_err());
        assert!(workspace_name("é").is_err());
    }
}
