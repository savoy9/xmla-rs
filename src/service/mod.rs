//! The Power BI service.

mod http;
mod resolve;

use crate::{
    AccessToken, ConnectOptions, Connection, Error, Result, Retry, TokenSource,
    retry::{Repeat, Retrier},
};
use std::{
    fmt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use ureq::Agent;

const PREFIX: &str = "powerbi://api.powerbi.com/v1.0/myorg/";

/// One recent resolution per set of options. Never cache a session, token
/// supplier, retry state or impersonation settings.
#[derive(Clone, Default)]
pub(crate) struct LastRoute(Arc<Mutex<Option<Arc<Resolved>>>>);

impl fmt::Debug for LastRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LastRoute(..)")
    }
}

impl LastRoute {
    fn get(
        &self,
        workspace: &str,
        model: &str,
        token: &AccessToken,
        limit: Duration,
    ) -> Option<Arc<Resolved>> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let target = slot.as_ref()?;
        if target.workspace == workspace
            && target.model == model
            && target.limit == limit
            && target.token.same_token(token)
            && target.current()
        {
            return Some(target.clone());
        }
        *slot = None;
        None
    }

    fn remember(&self, target: Resolved) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(target));
    }
}

struct Resolved {
    workspace: String,
    model: String,
    token: AccessToken,
    limit: Duration,
    endpoint: resolve::Endpoint,
    credential: resolve::Credential,
    agent: Agent,
    rest_agent: Agent,
    found: Instant,
    invalid: Arc<AtomicBool>,
}

impl Resolved {
    fn current(&self) -> bool {
        !self.invalid.load(Ordering::Relaxed)
            && self.found.elapsed() < Duration::from_secs(60)
            && self
                .credential
                .expires
                .is_some_and(|t| t > SystemTime::now() + http::RENEW_EARLY)
    }

    fn open(
        &self,
        tokens: Arc<dyn TokenSource>,
        options: &ConnectOptions,
        retrier: Arc<Retrier>,
    ) -> Result<Connection> {
        let request = self.endpoint.token_request.clone();
        let renewing = retrier.clone();
        let agent = self.rest_agent.clone();
        let invalid = self.invalid.clone();
        let renew = move |repeat| {
            invalid.store(true, Ordering::Relaxed);
            let rest = http::UreqRest::new(&agent, &renewing, repeat);
            resolve::capacity_token(&rest, &ask(&*tokens)?, &request)
        };
        let route = http::HttpRoute::new(
            self.agent.clone(),
            self.endpoint.clone(),
            self.credential.clone(),
            Box::new(renew),
            retrier.clone(),
        );
        Connection::open(Arc::new(route), Some(self.model.clone()), options, retrier)
    }
}

pub(crate) fn connect(
    address: &str,
    model: &str,
    tokens: Arc<dyn TokenSource>,
    options: &ConnectOptions,
) -> Result<Connection> {
    let workspace = workspace_name(address)?;
    if model.trim().is_empty() {
        return Err(Error::InvalidInput("the model name is empty".into()));
    }
    connect_with(&workspace, model, tokens, options, resolve::resolve)
}

fn connect_with(
    workspace: &str,
    model: &str,
    tokens: Arc<dyn TokenSource>,
    options: &ConnectOptions,
    resolve: impl FnOnce(
        &dyn resolve::Rest,
        &str,
        &str,
        &AccessToken,
    ) -> Result<(resolve::Endpoint, resolve::Credential)>,
) -> Result<Connection> {
    let retrier = Retrier::new(options);
    let limit = options.network_timeout();
    let mut token = ask(&*tokens)?;
    let cache = (!options.view_as.enabled()).then_some(&options.last_route);
    if let Some(target) = cache.and_then(|c| c.get(workspace, model, &token, limit)) {
        let error = match target.open(tokens.clone(), options, retrier.clone()) {
            Ok(connection) => return Ok(connection),
            Err(error) => error,
        };
        target.invalid.store(true, Ordering::Relaxed);
        // Only BeginSession can have run. Rediscover a moved capacity
        // once, never replay a query or bypass throttling.
        let may_have_run = match &error {
            Error::Http {
                status: 307 | 308 | 401 | 403 | 404 | 410,
                ..
            } => false,
            Error::Server(e) if e.is_session_lost() && !e.is_throttled() => true,
            _ => return Err(error),
        };
        retrier.report(&Retry {
            cause: error,
            delay: Duration::ZERO,
            may_have_run,
        });
        // The failed open may itself have requested a replacement token.
        token = ask(&*tokens)?;
    }
    let rest_agent = http::agent(limit.min(Duration::from_secs(60)));
    let rest = http::UreqRest::new(&rest_agent, &retrier, Repeat::Always);
    let (endpoint, credential) = resolve(&rest, workspace, model, &token)?;
    let target = Resolved {
        workspace: workspace.into(),
        model: model.into(),
        token,
        limit,
        endpoint,
        credential,
        agent: http::streaming_agent(limit),
        rest_agent,
        found: Instant::now(),
        invalid: Arc::default(),
    };
    let connection = target.open(tokens, options, retrier)?;
    if let Some(cache) = cache
        && target.current()
    {
        cache.remember(target);
    }
    Ok(connection)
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
