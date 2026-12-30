//! Finds a model's XMLA address with three calls that Microsoft does not document. See ADR 3.
//!
//! Everything the driver knows about these calls is in this file. The sequence and field names
//! follow `pbi_scanner` (MIT, <https://github.com/crazy-treyn/pbi_scanner>); see
//! `THIRD-PARTY-NOTICES.md`.

use crate::{AccessToken, Error, Result};
use chrono::DateTime;
use serde_json::{Value as Json, json};
use std::time::SystemTime;

const WORKSPACES: &str =
    "https://api.powerbi.com/powerbi/databases/v201606/workspaces?includeMyWorkspace=true";
const CAPACITY_TOKEN: &str =
    "https://api.powerbi.com/metadata/v201606/generateastoken?PreferClientRouting=true";

/// Replies name the hosts to call next. Only these domains may receive a request.
const TRUSTED: [&str; 3] = [
    ".powerbi.com",
    ".analysis.windows.net",
    ".pbidedicated.windows.net",
];

/// Where to send XMLA requests for one model, and what to send with them.
#[derive(Clone)]
pub(super) struct Endpoint {
    pub(super) url: String,
    pub(super) headers: Vec<(&'static str, String)>,
    /// What to ask [`capacity_token`] for.
    pub(super) token_request: Json,
}

/// Proof to the capacity that the caller may use the model. Never print it.
#[derive(Clone)]
pub(super) struct Credential {
    /// The value of the `Authorization` header.
    pub(super) authorization: String,
    pub(super) expires: Option<SystemTime>,
}

/// JSON calls, separated out so that tests can answer them.
pub(super) trait Rest {
    /// Makes one call without following redirects. No body means GET. A refusal is an error.
    fn call(&self, call: &RestCall<'_>) -> Result<RestReply>;
}

pub(super) struct RestCall<'a> {
    pub(super) step: &'static str,
    pub(super) url: &'a str,
    pub(super) authorization: Option<&'a str>,
    pub(super) body: Option<&'a Json>,
}

pub(super) enum RestReply {
    Body(Json),
    /// The same request belongs at this URL.
    Moved(String),
}

pub(super) fn resolve(
    rest: &dyn Rest,
    workspace: &str,
    model: &str,
    token: &AccessToken,
) -> Result<(Endpoint, Credential)> {
    let bearer = token.header("Bearer");

    let step = "listing workspaces";
    let list = call(rest, step, WORKSPACES, Some(&bearer), None)?;
    let list = list.as_array().ok_or_else(|| missing(step, "list"))?;
    // Power BI disambiguates duplicate names with "Name - <object GUID>".
    let (name, id) = match workspace.rsplit_once(" - ") {
        Some((name, id)) if id.len() == 36 && uuid::Uuid::try_parse(id).is_ok() => (name, Some(id)),
        _ => (workspace, None),
    };
    let mut matches = list.iter().filter(|w| {
        text(w, "name").is_some_and(|n| {
            same_name(n, workspace)
                || (same_name(n, name)
                    && id.is_some_and(|id| {
                        text(w, "id").is_some_and(|s| s.eq_ignore_ascii_case(id))
                    }))
        })
    });
    let found = matches
        .next()
        .ok_or_else(|| Error::WorkspaceNotFound(workspace.to_owned()))?;
    if matches.next().is_some() {
        return Err(Error::InvalidInput(
            "ambiguous workspace name; append \" - <workspace object ID>\" to the address".into(),
        ));
    }
    let no_capacity = || Error::NoCapacity(workspace.to_owned());
    let capacity = text(found, "capacityObjectId").ok_or_else(no_capacity)?;
    let capacity_uri = text(found, "capacityUri").ok_or_else(no_capacity)?;
    let workspace_id = text(found, "id").ok_or_else(|| missing(step, "id"))?;

    let token_request = json!({
        "capacityObjectId": capacity,
        "workspaceObjectId": workspace_id,
        "datasetName": model,
        "applyAuxiliaryPermission": false,
        "bypassBuildPermission": false,
        "intendedUsage": 0,
    });
    let credential = capacity_token(rest, token, &token_request)?;

    let step = "resolving the cluster";
    // The address looks like `pbidedicated://host/server`.
    let (_, rest_of_uri) = capacity_uri.split_once("://").ok_or_else(no_capacity)?;
    let (host, path) = rest_of_uri.split_once('/').unwrap_or((rest_of_uri, ""));
    let server = path
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(capacity);
    let request = json!({
        "serverName": server,
        "databaseName": null,
        "premiumPublicXmlaEndpoint": true,
    });
    let url = format!("https://{host}/webapi/clusterResolve");
    let reply = call(rest, step, &url, None, Some(&request))?;
    let cluster = text(&reply, "clusterFQDN").ok_or_else(|| missing(step, "clusterFQDN"))?;
    let core = text(&reply, "coreServerName").ok_or_else(|| missing(step, "coreServerName"))?;

    let url = format!("https://{cluster}/webapi/xmla");
    check_host(&url)?;
    let endpoint = Endpoint {
        url,
        headers: vec![
            ("x-ms-xmlaserver", core.to_owned()),
            ("x-ms-xmladatabase", model.to_owned()),
        ],
        token_request,
    };
    Ok((endpoint, credential))
}

/// Exchanges the caller's token for one that the capacity accepts. It expires with the caller's.
pub(super) fn capacity_token(
    rest: &dyn Rest,
    token: &AccessToken,
    request: &Json,
) -> Result<Credential> {
    let step = "getting a capacity token";
    let bearer = token.header("Bearer");
    let reply = call(rest, step, CAPACITY_TOKEN, Some(&bearer), Some(request))?;
    let token = text(&reply, "Token").ok_or_else(|| missing(step, "Token"))?;
    Ok(Credential {
        authorization: format!("MwcToken {token}"),
        // Without a time, the token is replaced once the capacity refuses it.
        expires: text(&reply, "Expiration")
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(Into::into),
    })
}

/// Makes a call, resending it when the service names a regional host to use instead.
fn call(
    rest: &dyn Rest,
    step: &'static str,
    url: &str,
    authorization: Option<&str>,
    body: Option<&Json>,
) -> Result<Json> {
    let mut url = url.to_owned();
    for _ in 0..4 {
        check_host(&url)?;
        let reply = rest.call(&RestCall {
            step,
            url: &url,
            authorization,
            body,
        })?;
        match reply {
            RestReply::Body(body) => return Ok(body),
            RestReply::Moved(next) => url = next,
        }
    }
    Err(Error::Protocol(format!("{step}: too many redirects")))
}

fn check_host(url: &str) -> Result<()> {
    let host = url
        .strip_prefix("https://")
        .and_then(|r| r.split('/').next())
        .unwrap_or(url);
    let is_plain = host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    let lower = host.to_ascii_lowercase();
    if is_plain && TRUSTED.iter().any(|t| lower.ends_with(t)) {
        Ok(())
    } else {
        Err(Error::UntrustedHost(host.to_owned()))
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn text<'a>(json: &'a Json, key: &str) -> Option<&'a str> {
    json[key].as_str().filter(|s| !s.is_empty())
}

fn missing(step: &str, field: &str) -> Error {
    Error::Protocol(format!("{step}: the reply has no {field}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, time::Duration};

    /// URL, authorization and body.
    type Sent = (String, Option<String>, Option<Json>);

    /// Answers each call in turn and records what was sent.
    struct Script {
        replies: RefCell<Vec<RestReply>>,
        sent: RefCell<Vec<Sent>>,
    }

    impl Script {
        fn new(replies: Vec<RestReply>) -> Self {
            let mut replies = replies;
            replies.reverse();
            Self {
                replies: RefCell::new(replies),
                sent: RefCell::default(),
            }
        }

        fn resolve(&self) -> Result<(Endpoint, Credential)> {
            resolve(
                self,
                "Sales Team",
                "Model é",
                &AccessToken::new("user-token"),
            )
        }
    }

    impl Rest for Script {
        fn call(&self, call: &RestCall<'_>) -> Result<RestReply> {
            self.sent.borrow_mut().push((
                call.url.to_owned(),
                call.authorization.map(str::to_owned),
                call.body.cloned(),
            ));
            Ok(self.replies.borrow_mut().pop().expect("an unexpected call"))
        }
    }

    fn ok(body: Json) -> RestReply {
        RestReply::Body(body)
    }

    fn redirect(to: &str) -> RestReply {
        RestReply::Moved(to.into())
    }

    fn workspaces() -> RestReply {
        ok(json!([
            { "name": "Other", "id": "w0" },
            { "name": "sales team", "id": "w1", "capacityObjectId": "c1",
              "capacityUri": "pbidedicated://region.pbidedicated.windows.net/server1" },
        ]))
    }

    fn cluster(fqdn: &str) -> RestReply {
        ok(json!({ "clusterFQDN": fqdn, "coreServerName": "core1" }))
    }

    #[test]
    fn duplicate_workspace_names_require_the_object_id() {
        let id = "aaaaaaaa-0000-0000-0000-000000000002";
        let list = || {
            ok(json!([
                {"name":"Sales Team", "id":"aaaaaaaa-0000-0000-0000-000000000001"},
                {"name":"sales team", "id":id, "capacityObjectId":"c",
                 "capacityUri":"pbidedicated://region.pbidedicated.windows.net/server"}
            ]))
        };
        let ambiguous = Script::new(vec![list()]);
        assert!(matches!(ambiguous.resolve(), Err(Error::InvalidInput(_))));
        let script = Script::new(vec![
            list(),
            ok(json!({"Token":"t"})),
            cluster("node.pbidedicated.windows.net"),
        ]);
        let token = AccessToken::new("user");
        let address = format!("Sales Team - {}", id.to_uppercase());
        let (endpoint, _) = resolve(&script, &address, "Model", &token).unwrap();
        assert_eq!(endpoint.token_request["workspaceObjectId"], id);
        let literal = json!({"name":address,"id":"literal","capacityObjectId":"c",
            "capacityUri":"pbidedicated://region.pbidedicated.windows.net/server"});
        let script = Script::new(vec![
            ok(json!([literal])),
            ok(json!({"Token":"t"})),
            cluster("node.pbidedicated.windows.net"),
        ]);
        let (endpoint, _) = resolve(&script, &address, "Model", &token).unwrap();
        assert_eq!(endpoint.token_request["workspaceObjectId"], "literal");
        let both = Script::new(vec![ok(json!([literal, {"name":"Sales Team","id":id}]))]);
        assert!(matches!(
            resolve(&both, &address, "Model", &token),
            Err(Error::InvalidInput(_))
        ));
        let wrong_id = format!("Sales Team - {}", uuid::Uuid::nil());
        assert!(matches!(
            resolve(&Script::new(vec![list()]), &wrong_id, "Model", &token),
            Err(Error::WorkspaceNotFound(_))
        ));
    }

    #[test]
    fn follows_the_three_calls() {
        let moved = "https://region.analysis.windows.net/metadata/v201606/generateastoken";
        let script = Script::new(vec![
            workspaces(),
            redirect(moved),
            ok(json!({ "Token": "capacity-token", "Expiration": "2030-01-01T00:00:00+00:00" })),
            cluster("node.pbidedicated.windows.net"),
        ]);
        let (endpoint, credential) = script.resolve().unwrap();
        assert_eq!(
            endpoint.url,
            "https://node.pbidedicated.windows.net/webapi/xmla"
        );
        assert_eq!(credential.authorization, "MwcToken capacity-token");
        let expires = SystemTime::UNIX_EPOCH + Duration::from_secs(1_893_456_000);
        assert_eq!(credential.expires, Some(expires));
        assert_eq!(endpoint.headers[0], ("x-ms-xmlaserver", "core1".to_owned()));

        let sent = script.sent.borrow();
        let bearer = Some("Bearer user-token".to_owned());
        assert_eq!((&sent[2].0[..], &sent[2].1), (moved, &bearer));
        assert_eq!(sent[1].2.as_ref(), Some(&endpoint.token_request));
        assert_eq!(sent[1].2, sent[2].2, "the redirected call repeats its body");
        assert_eq!(sent[2].2.as_ref().unwrap()["datasetName"], "Model é");
        assert_eq!(
            sent[3].0,
            "https://region.pbidedicated.windows.net/webapi/clusterResolve"
        );
        assert_eq!(sent[3].1, None, "the cluster call needs no token");
        assert_eq!(sent[3].2.as_ref().unwrap()["serverName"], "server1");
    }

    #[test]
    fn tokens_never_reach_an_untrusted_host() {
        for host in [
            "https://evil.example/x",
            "http://a.powerbi.com/x",
            "https://a.powerbi.com@evil.example/x",
            "https://evil.example?.powerbi.com",
            "https://evil.example\\.powerbi.com",
            "https://evilpowerbi.com/x",
            "/relative",
        ] {
            let script = Script::new(vec![workspaces(), redirect(host)]);
            assert!(
                matches!(script.resolve(), Err(Error::UntrustedHost(_))),
                "{host}"
            );
            assert_eq!(script.sent.borrow().len(), 2, "{host}");
        }
        let token = ok(json!({ "Token": "t" }));
        let script = Script::new(vec![workspaces(), token, cluster("node.example")]);
        assert!(matches!(script.resolve(), Err(Error::UntrustedHost(_))));
    }

    #[test]
    fn failures_say_what_went_wrong() {
        let script = Script::new(vec![ok(json!([]))]);
        assert!(matches!(script.resolve(), Err(Error::WorkspaceNotFound(_))));

        let shared = json!([{ "name": "Sales Team", "id": "w", "capacityObjectId": null }]);
        let script = Script::new(vec![ok(shared)]);
        assert!(matches!(script.resolve(), Err(Error::NoCapacity(_))));

        let script = Script::new(vec![workspaces(), ok(json!({}))]);
        assert!(matches!(script.resolve(), Err(Error::Protocol(_))));
    }
}
