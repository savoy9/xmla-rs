//! XMLA over HTTPS.

use super::resolve::{Credential, Endpoint, Rest, RestCall, RestReply};
use crate::{
    Encoding, Error, Result, Retry,
    reply::Reply,
    retry::{Attempts, Repeat, Retrier},
    soap::{Request, XMLA},
    transport::{Body as ReplyBody, Interrupt, Route, Transport},
};
use chrono::DateTime;
use serde_json::Value as Json;
use std::{
    io::{self, Read},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use ureq::{
    Agent, Body,
    config::ConfigBuilder,
    http::{HeaderValue, Response},
    tls::{RootCerts, TlsConfig},
    typestate::AgentScope,
};

const USER_AGENT: &str = concat!("xmla-rs/", env!("CARGO_PKG_VERSION"));

/// `limit` applies to the wait for a reply, and again to reading all of it.
pub(super) fn agent(limit: Duration) -> Agent {
    config(limit).timeout_recv_body(Some(limit)).build().into()
}

/// `limit` applies to each wait for data. The time between them belongs to the caller, who can
/// take as long as it likes to use the rows of a stream.
pub(super) fn streaming_agent(limit: Duration) -> Agent {
    // One cached route can serve many concurrent sessions on the same cluster.
    config(limit)
        .max_idle_connections(32)
        .max_idle_connections_per_host(32)
        .timeout_per_read(Some(limit))
        .build()
        .into()
}

fn config(limit: Duration) -> ConfigBuilder<AgentScope> {
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        // Company networks often add their own certificates to the operating system's store.
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .user_agent(USER_AGENT)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_send_request(Some(limit))
        .timeout_send_body(Some(limit))
        .timeout_recv_response(Some(limit))
}

/// Makes the JSON calls that find an endpoint and get tokens for it.
pub(super) struct UreqRest<'a> {
    agent: &'a Agent,
    attempts: &'a Attempts<'a>,
}

impl<'a> UreqRest<'a> {
    pub(super) fn new(agent: &'a Agent, attempts: &'a Attempts<'a>) -> Self {
        Self { agent, attempts }
    }

    fn try_once(&self, call: &RestCall<'_>) -> Result<RestReply> {
        let network = |e| network(call.step, e);
        let mut request = ureq::http::Request::builder().uri(call.url);
        if let Some(value) = call.authorization {
            request = request.header("Authorization", value);
        }
        let mut reply = match call.body {
            Some(body) => request
                .method("POST")
                .header("Content-Type", "application/json")
                .body(body.to_string())
                .map_err(ureq::Error::from)
                .and_then(|r| self.agent.run(r)),
            None => request
                .body(())
                .map_err(ureq::Error::from)
                .and_then(|r| self.agent.run(r)),
        }
        .map_err(network)?;
        let next = header(&reply, "location").map(str::to_owned);
        match (reply.status().as_u16(), next) {
            (200..300, _) => {
                let body = reply.body_mut().with_config().limit(1 << 28);
                serde_json::from_str(&body.read_to_string().map_err(network)?)
                    .map(RestReply::Body)
                    .map_err(|_| Error::Protocol(format!("{}: the reply is not JSON", call.step)))
            }
            (307 | 308, Some(next)) => Ok(RestReply::Moved(next)),
            _ => {
                let mut body = vec![];
                // What arrived before a failure can still explain the refusal.
                let _ = reply
                    .body_mut()
                    .as_reader()
                    .take(MAX_REFUSAL)
                    .read_to_end(&mut body);
                Err(refusal(call.step, &reply, &body))
            }
        }
    }
}

impl Rest for UreqRest<'_> {
    fn call(&self, call: &RestCall<'_>) -> Result<RestReply> {
        let mut attempts = self.attempts.nested(self.attempts.repeat());
        loop {
            attempts.check_cancelled()?;
            match self.try_once(call) {
                Ok(reply) => return Ok(reply),
                Err(e) => attempts.after(e)?,
            }
        }
    }
}

/// How much of a refusal to read. The engine's own explanations are about 10 KB.
const MAX_REFUSAL: u64 = 1 << 20;

fn header<'a>(reply: &'a Response<Body>, name: &str) -> Option<&'a str> {
    reply.headers().get(name).and_then(|v| v.to_str().ok())
}

fn refusal(step: &'static str, reply: &Response<Body>, body: &[u8]) -> Error {
    let json: Json = serde_json::from_slice(body).unwrap_or_default();
    // Unrecognized values can be names, IDs or other private data.
    let code = [&json["code"], &json["error"]["code"]]
        .into_iter()
        .filter_map(Json::as_str)
        .find(|c| {
            matches!(
                *c,
                "Busy" | "TokenExpired" | "PowerBINotAuthorizedException"
            )
        });
    Error::Http {
        step,
        status: reply.status().as_u16(),
        code: code.map(str::to_owned),
        retry_after: header(reply, "retry-after")
            .and_then(|v| retry_after(v.trim(), SystemTime::now())),
    }
}

/// Reads a `Retry-After` header, which holds seconds or a date.
fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date: SystemTime = DateTime::parse_from_rfc2822(value).ok()?.into();
    Some(date.duration_since(now).unwrap_or_default())
}

fn network(step: &'static str, e: ureq::Error) -> Error {
    use ureq::{Error as E, Timeout};
    let never_sent = match &e {
        E::HostNotFound | E::ConnectionFailed | E::ConnectProxyFailed(_) | E::Tls(_) => true,
        E::Timeout(Timeout::Resolve | Timeout::Connect) => true,
        E::Io(e) => e.kind() == io::ErrorKind::ConnectionRefused,
        _ => false,
    };
    Error::Network {
        step,
        may_have_run: !never_sent,
        source: e.into(),
    }
}

const XMLA_STEP: &str = "XMLA request";
const ROUTING_HINT: &str = "x-ms-routing-hint";
/// How long before a token expires to replace it.
pub(super) const RENEW_EARLY: Duration = Duration::from_secs(120);
/// The shortest time between two early renewals.
const RENEW_PAUSE: Duration = Duration::from_secs(30);

/// Gets a new credential.
pub(super) type Renew = Box<dyn Fn(&Attempts<'_>) -> Result<Credential> + Send + Sync>;

/// An engine behind an HTTPS address.
pub(crate) struct HttpRoute(Arc<Service>);

struct Service {
    agent: Agent,
    endpoint: Endpoint,
    /// Shared by every transport, so that one renewal serves them all. It isn't locked during a
    /// renewal, because that runs the caller's code.
    access: Mutex<Access>,
    renew: Renew,
    retrier: Arc<Retrier>,
    cached_open: AtomicBool,
}

#[derive(Clone)]
struct Access {
    authorization: String,
    renew_at: Option<SystemTime>,
}

impl Access {
    fn new(credential: Credential) -> Self {
        let soonest = SystemTime::now() + RENEW_PAUSE;
        Self {
            authorization: credential.authorization,
            renew_at: credential
                .expires
                .map(|t| t.checked_sub(RENEW_EARLY).unwrap_or(t).max(soonest)),
        }
    }
}

impl HttpRoute {
    pub(super) fn new(
        agent: Agent,
        endpoint: Endpoint,
        credential: Credential,
        renew: Renew,
        retrier: Arc<Retrier>,
    ) -> Self {
        Self(Arc::new(Service {
            agent,
            endpoint,
            access: Mutex::new(Access::new(credential)),
            renew,
            retrier,
            cached_open: AtomicBool::new(false),
        }))
    }

    pub(super) fn set_cached_open(&self, cached: bool) {
        self.0.cached_open.store(cached, Ordering::Relaxed);
    }
}

impl Route for HttpRoute {
    fn open(&self) -> Result<Box<dyn Transport>> {
        Ok(self.transport(self.0.agent.clone(), false))
    }

    fn open_subscription(
        &self,
        timeout: Duration,
        interrupt: &Interrupt,
    ) -> Result<Box<dyn Transport>> {
        // Agent::shutdown interrupts the whole pool, so don't share this one with queries.
        let agent = streaming_agent(timeout);
        let handle = agent.clone();
        interrupt.register(move || handle.shutdown())?;
        Ok(self.transport(agent, true))
    }
}

impl HttpRoute {
    fn transport(&self, agent: Agent, subscription: bool) -> Box<dyn Transport> {
        Box::new(HttpTransport {
            service: self.0.clone(),
            agent,
            subscription,
            reply: None,
            routing_hint: None,
        })
    }
}

impl Service {
    fn access(&self) -> MutexGuard<'_, Access> {
        self.access.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn renew(&self, attempts: &Attempts<'_>) -> Result<String> {
        let access = Access::new((self.renew)(attempts)?);
        *self.access() = access.clone();
        Ok(access.authorization)
    }

    /// Returns the current credential, replacing it first if it is about to expire.
    fn authorization(&self, attempts: &Attempts<'_>) -> String {
        let now = SystemTime::now();
        let current = {
            let mut access = self.access();
            let is_due = access.renew_at.is_some_and(|t| t <= now);
            if !is_due || attempts.repeat() == Repeat::Never {
                return access.authorization.clone();
            }
            access.renew_at = Some(now + RENEW_PAUSE);
            access.authorization.clone()
        };
        // The current one still works, so a failure matters only once the service refuses it.
        self.renew(&attempts.nested(Repeat::Never))
            .unwrap_or(current)
    }

    fn post(
        &self,
        agent: &Agent,
        request: &Request,
        authorization: &str,
        routing_hint: Option<HeaderValue>,
        streaming: bool,
    ) -> Result<Response<Body>> {
        let flags = match request.encoding {
            Encoding::Plain => "0,0,0,0,0",
            Encoding::Xpress => "1,0,0,0,1",
            Encoding::Sx => "1,0,0,1,0",
            Encoding::SxXpress => "1,0,0,1,1",
        };
        let mut post = agent
            .post(&self.endpoint.url)
            .header("Authorization", authorization)
            .header("Content-Type", "text/xml")
            .header(
                "SOAPAction",
                format!("\"{XMLA}:{}\"", request.method.name()),
            )
            .header("X-Transport-Caps-Negotiation-Flags", flags)
            .header("x-ms-xmlacaps-negotiation-flags", flags);
        for (name, value) in &self.endpoint.headers {
            post = post.header(*name, value);
        }
        if let Some(hint) = routing_hint {
            post = post.header(ROUTING_HINT, hint);
        }
        if !streaming {
            post = post
                .config()
                .timeout_recv_body(agent.config().timeout_per_read())
                .build();
        }
        let mut reply = post
            .send(&request.envelope)
            .map_err(|e| network(XMLA_STEP, e))?;
        let status = reply.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(reply);
        }
        let mut body = vec![];
        // An XMLA fault can explain a refusal better than the status alone.
        if let Ok(encoding) = reply_encoding(&reply) {
            let input = ReplyBody::decode(encoding, reply.body_mut().as_reader());
            let limited = match input {
                ReplyBody::Text(reader) => ReplyBody::from(reader.take(MAX_REFUSAL)),
                ReplyBody::Binary(reader) => ReplyBody::Binary(Box::new(reader.take(MAX_REFUSAL))),
            };
            let relocation = self.cached_open.load(Ordering::Relaxed)
                && matches!(status, 307 | 308 | 403 | 404 | 410);
            if let Err(Error::Server(e)) = Reply::read(limited, request.redact)
                && !matches!(status, 401 | 429 | 502..=504)
                && (!relocation || e.is_throttled())
            {
                return Err(Error::Server(e));
            }
        } else if !request.redact {
            // Even a short JSON error identifier could be private.
            let _ = reply
                .body_mut()
                .as_reader()
                .take(MAX_REFUSAL)
                .read_to_end(&mut body);
        }
        Err(refusal(XMLA_STEP, &reply, &body))
    }
}

struct HttpTransport {
    service: Arc<Service>,
    agent: Agent,
    subscription: bool,
    reply: Option<Response<Body>>,
    // ADOMD.NET echoes this opaque response header. Keep it off other sessions,
    // including the separate transports used for traces and cancellation.
    routing_hint: Option<HeaderValue>,
}

impl Transport for HttpTransport {
    fn send(&mut self, request: &Request) -> Result<()> {
        let retrier = self.service.retrier.clone();
        self.send_with(request, &retrier.start(Repeat::Never), false)
    }

    fn send_with(
        &mut self,
        request: &Request,
        attempts: &Attempts<'_>,
        streaming: bool,
    ) -> Result<()> {
        self.reply = None;
        let service = &*self.service;
        attempts.check_cancelled()?;
        // Create just authenticated. Subscribe must not block the worker on a
        // token callback or a REST request outside its interruptible agent.
        let used = if self.subscription {
            service.access().authorization.clone()
        } else {
            service.authorization(attempts)
        };
        attempts.check_cancelled()?;
        let post = |authorization: &str| {
            service.post(
                &self.agent,
                request,
                authorization,
                self.routing_hint.clone(),
                streaming,
            )
        };
        let reply = match post(&used) {
            Err(cause @ Error::Http { status: 401, .. })
                if !self.subscription
                    && attempts.repeat() != Repeat::Never
                    && !attempts.is_cancelled() =>
            {
                // Another transport may have renewed it in the meantime.
                let current = service.access().authorization.clone();
                let new = match current == used {
                    true => service.renew(&attempts.nested(Repeat::Always))?,
                    false => current,
                };
                if attempts.is_cancelled() {
                    return Err(cause);
                }
                let retry = Retry {
                    cause,
                    delay: Duration::ZERO,
                    may_have_run: false,
                };
                attempts.report(&retry);
                if attempts.is_cancelled() {
                    return Err(retry.cause);
                }
                post(&new)
            }
            other => other,
        };
        let reply = reply?;
        self.routing_hint = reply.headers().get(ROUTING_HINT).cloned();
        self.reply = Some(reply);
        Ok(())
    }

    fn reply(&mut self) -> Result<ReplyBody<'_>> {
        let reply = self.reply.take();
        let reply = reply.ok_or_else(|| Error::Protocol("there is no reply to read".into()))?;
        let encoding = reply_encoding(&reply)?;
        Ok(ReplyBody::decode(
            encoding,
            NetworkReader(reply.into_body().into_reader()),
        ))
    }
}

fn reply_encoding(reply: &Response<Body>) -> Result<Encoding> {
    Encoding::from_content_type(header(reply, "content-type").unwrap_or_default())
}

/// Tells failures of the network from other I/O errors.
struct NetworkReader<R>(R);

impl<R: Read> Read for NetworkReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|e| {
            let error = Error::Network {
                step: XMLA_STEP,
                // The engine has started to answer.
                may_have_run: true,
                source: ureq::Error::from(e).into(),
            };
            error.into()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AccessToken, ConnectOptions, Connection, DiscoverRequest, Query, ResultEvent, Value,
    };
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            OnceLock,
            mpsc::{Receiver, channel},
        },
        thread,
        time::Instant,
    };

    /// What the server does with one request.
    enum Act {
        /// Sends a status, header lines and a body.
        Reply(u16, &'static str, Vec<u8>),
        /// Closes the connection without a reply.
        HangUp,
        /// Closes the connection halfway through a good reply.
        CutOff,
        /// Sends a good reply, but waits for a signal after its first row.
        Pause(Receiver<()>),
    }
    use Act::{CutOff, HangUp, Pause, Reply};

    const XML: &str = "Content-Type: text/xml";
    const JSON: &str = "Content-Type: application/json";
    const EMPTY: &str = "<return><root/></return>";
    const ONE: &str = "<return><root><schema><complexType name=\"row\"><element name=\"n\" \
        type=\"long\"/></complexType></schema><row><n>1</n></row></root></return>";

    fn xml(body: &str) -> Act {
        Reply(200, XML, envelope(body))
    }

    fn envelope(body: &str) -> Vec<u8> {
        let body = if body.starts_with("<Fault>") {
            body.to_owned()
        } else {
            format!("<ExecuteResponse>{body}</ExecuteResponse>")
        };
        format!(
            "<Envelope><Header><Session SessionId=\"S1\"/></Header><Body>{body}</Body></Envelope>"
        )
        .into_bytes()
    }

    fn after_first_row() -> usize {
        let body = String::from_utf8(envelope(ONE)).unwrap();
        body.find("</row>").unwrap() + "</row>".len()
    }

    /// A connection to a server that handles one request per connection.
    struct Fake {
        route: HttpRoute,
        options: ConnectOptions,
        /// The headers, in lower case, and body of each request.
        received: Receiver<(String, String)>,
        retries: Receiver<Retry>,
    }

    impl Fake {
        fn new(acts: Vec<Act>) -> Self {
            Self::with(acts, ConnectOptions::default(), |_| {
                panic!("an unexpected renewal")
            })
        }

        fn with(
            acts: Vec<Act>,
            options: ConnectOptions,
            renew: impl Fn(&Attempts<'_>) -> Result<Credential> + Send + Sync + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/xmla", listener.local_addr().unwrap());
            let (sender, received) = channel();
            thread::spawn(move || {
                for act in acts {
                    let mut stream = BufReader::new(listener.accept().unwrap().0);
                    sender.send(read_request(&mut stream)).unwrap();
                    let mut resume = None;
                    let (status, headers, body, sent) = match act {
                        HangUp => continue,
                        CutOff => (200, XML, envelope(ONE), 150),
                        Pause(signal) => {
                            resume = Some(signal);
                            (200, XML, envelope(ONE), after_first_row())
                        }
                        Reply(status, headers, body) => (status, headers, body, usize::MAX),
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\n{headers}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );
                    let stream = stream.get_mut();
                    stream.write_all(head.as_bytes()).unwrap();
                    let (now, later) = body.split_at(sent.min(body.len()));
                    stream.write_all(now).unwrap();
                    if resume.is_some_and(|signal| signal.recv().is_ok()) {
                        stream.write_all(later).unwrap();
                    }
                }
            });
            let endpoint = Endpoint {
                url,
                headers: vec![("x-extra", "value".into())],
                token_request: Json::Null,
            };
            let (sender, retries) = channel();
            let options = options.on_retry(move |r| {
                let cause = match &r.cause {
                    Error::Http { status, .. } => status.to_string(),
                    Error::Server(_) => "server".into(),
                    _ => "network".into(),
                };
                let _ = sender.send(Retry {
                    cause: Error::Protocol(cause),
                    ..*r
                });
            });
            Self {
                route: HttpRoute::new(
                    streaming_agent(Duration::from_secs(60)),
                    endpoint,
                    credential("old"),
                    Box::new(renew),
                    Retrier::new(&options),
                ),
                options,
                received,
                retries,
            }
        }

        fn connect(&self) -> Result<Connection> {
            Connection::open(
                Arc::new(HttpRoute(self.route.0.clone())),
                Some("Model".into()),
                &self.options,
                self.route.0.retrier.clone(),
            )
        }

        /// The cause, the delay in seconds and whether the request may have run.
        fn retries(&self) -> Vec<(String, u64, bool)> {
            self.retries
                .try_iter()
                .map(|r| {
                    let Error::Protocol(cause) = r.cause else {
                        unreachable!()
                    };
                    (cause, r.delay.as_secs(), r.may_have_run)
                })
                .collect()
        }

        /// The `Authorization` header of each request.
        fn authorizations(&self) -> Vec<String> {
            self.received
                .try_iter()
                .map(|(head, _)| {
                    let (_, rest) = head.split_once("authorization: Scheme ").unwrap();
                    rest.lines().next().unwrap().to_owned()
                })
                .collect()
        }
    }

    fn read_request(stream: &mut impl BufRead) -> (String, String) {
        let (mut head, mut len) = (String::new(), 0);
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            let (name, rest) = line.split_once(':').unwrap_or((&line, ""));
            let name = name.to_lowercase();
            if name == "content-length" {
                len = rest.trim().parse().unwrap();
            }
            head.push_str(&format!("{name}:{rest}"));
        }
        let mut body = vec![0; len];
        stream.read_exact(&mut body).unwrap();
        (head, String::from_utf8(body).unwrap())
    }

    fn credential(name: &str) -> Credential {
        Credential {
            authorization: format!("Scheme {name}"),
            expires: None,
        }
    }

    #[test]
    fn service_identity_is_checked_before_queries() {
        let options = ConnectOptions::default()
            .roles(["North & South", "West"])
            .effective_user("a&b@example.invalid");
        let fake = Fake::with(
            vec![
                xml(EMPTY),
                user("a&amp;b@example.invalid"),
                roles("West,North &amp; South"),
                xml(ONE),
            ],
            options,
            |_| panic!("unexpected renewal"),
        );
        let mut connection = fake.connect().unwrap();
        connection
            .query(Query::new("q").bind("p", Value::Integer(42)))
            .unwrap();
        let (_, begin) = fake.received.recv().unwrap();
        assert!(begin.contains("<BeginSession"));
        assert!(begin.contains("<Roles>North &amp; South,West</Roles>"));
        assert!(begin.contains("<EffectiveUserName>a&amp;b@example.invalid</EffectiveUserName>"));
        assert!(!begin.contains("ExtAuth"));
        for expected in ["DISCOVER_PROPERTIES", "DBSCHEMA_CATALOGS", "<Statement>q"] {
            let (_, request) = fake.received.recv().unwrap();
            assert!(request.contains(expected));
            assert_eq!(request.contains("<Parameters "), expected == "<Statement>q");
            assert!(request.contains("SessionId=\"S1\""));
            assert!(!request.contains("<Roles>"));
            assert!(
                request.contains("<EffectiveUserName>a&amp;b@example.invalid</EffectiveUserName>")
            );
        }
    }

    fn user(name: &str) -> Act {
        xml(&format!(
            "<root><schema><complexType name=\"row\"><element name=\"PropertyName\" \
             type=\"string\"/><element name=\"Value\" type=\"string\"/></complexType></schema>\
             <row><PropertyName>UserName</PropertyName><Value>{name}</Value></row></root>"
        ))
    }

    fn roles(list: &str) -> Act {
        xml(&format!(
            "<root><schema><complexType name=\"row\"><element name=\"CATALOG_NAME\" \
             type=\"string\"/><element name=\"ROLES\" type=\"string\"/></complexType></schema>\
             <row><CATALOG_NAME>Model</CATALOG_NAME><ROLES>{list}</ROLES></row></root>"
        ))
    }

    fn catalogs(rows: &str) -> Act {
        xml(&format!(
            "<root><schema><complexType name=\"row\"><element name=\"DATABASE_ID\" \
             type=\"string\"/><element name=\"CATALOG_NAME\" type=\"string\"/></complexType></schema>\
             {rows}</root>"
        ))
    }

    const MODEL: &str =
        "<row><DATABASE_ID>a&amp;b</DATABASE_ID><CATALOG_NAME>Model</CATALOG_NAME></row>";

    #[test]
    fn clear_cache_targets_the_catalog_id_and_never_repeats_an_uncertain_clear() {
        let fake = Fake::with(
            vec![xml(EMPTY), catalogs(MODEL), HangUp],
            ConnectOptions::default().repeat_queries(true),
            |_| unreachable!(),
        );
        let error = fake.connect().unwrap().clear_cache().unwrap_err();
        assert!(matches!(
            error,
            Error::Network {
                may_have_run: true,
                ..
            }
        ));
        let requests: Vec<_> = fake.received.try_iter().map(|(_, body)| body).collect();
        assert!(requests[1].contains("DBSCHEMA_CATALOGS"));
        assert!(requests[1].contains("<CATALOG_NAME>Model</CATALOG_NAME>"));
        assert!(requests[2].contains("SessionId=\"S1\""));
        assert!(requests[2].contains(
            "<Command><ClearCache xmlns=\"http://schemas.microsoft.com/analysisservices/2003/engine\">\
             <Object><DatabaseID>a&amp;b</DatabaseID></Object></ClearCache></Command>"
        ));
        assert!(fake.retries().is_empty());
    }

    #[test]
    fn clear_cache_never_guesses_the_database() {
        for reply in [
            roles("Reader"),
            catalogs(""),
            catalogs("<row><CATALOG_NAME>Model</CATALOG_NAME></row>"),
            catalogs(&MODEL.replace("a&amp;b", "  ")),
            catalogs(&MODEL.replace("Model", "Other")),
            catalogs(&MODEL.repeat(2)),
        ] {
            let fake = Fake::new(vec![xml(EMPTY), reply, xml(EMPTY)]);
            assert!(matches!(
                fake.connect().unwrap().clear_cache(),
                Err(Error::Protocol(_))
            ));
            assert_eq!(fake.received.try_iter().count(), 2);
        }
    }

    #[test]
    fn clear_cache_returns_the_engine_refusal_in_the_impersonated_session() {
        let fake = Fake::with(
            vec![
                xml(EMPTY),
                user("reader@example.invalid"),
                roles("Reader"),
                catalogs(MODEL),
                xml(
                    "<root><Messages><Error ErrorCode=\"42\" Description=\"denied to reader@example.invalid\"/></Messages></root>",
                ),
            ],
            ConnectOptions::default()
                .roles(["Reader"])
                .effective_user("reader@example.invalid"),
            |_| unreachable!(),
        );
        let error = fake.connect().unwrap().clear_cache().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("ClearCache failed under the effective user or roles")
        );
        assert!(!error.to_string().contains("reader@example.invalid"));
        assert!(matches!(error, Error::Server(e) if e.primary().unwrap().code == Some(42)));
        let (_, request) = fake.received.try_iter().last().unwrap();
        assert!(request.contains("<ClearCache "));
        assert!(request.contains("SessionId=\"S1\""));
        assert!(request.contains("<EffectiveUserName>reader@example.invalid</EffectiveUserName>"));
    }

    #[test]
    fn a_dynamic_role_can_be_followed_by_the_confirmed_user_but_not_another_role() {
        for (list, success) in [
            ("Dynamic,caller@example.invalid", true),
            ("Dynamic,Other", false),
        ] {
            let fake = Fake::with(
                vec![
                    xml(EMPTY),
                    user("caller@example.invalid"),
                    roles(list),
                    xml(EMPTY),
                ],
                ConnectOptions::default().roles(["Dynamic"]),
                |_| unreachable!(),
            );
            match fake.connect() {
                Ok(connection) if success => connection.close().unwrap(),
                Err(Error::SignIn(_)) if !success => (),
                _ => panic!("incorrect decision for catalog roles"),
            }
        }
    }

    #[test]
    fn a_missing_or_different_identity_never_returns_a_connection() {
        for (options, reply) in [
            (ConnectOptions::default().roles(["A", "B"]), roles("A")),
            (ConnectOptions::default().roles(["A"]), roles("A,B")),
            (ConnectOptions::default().roles(["A"]), xml(ONE)),
            (
                ConnectOptions::default().effective_user("test@example.invalid"),
                user("someone else"),
            ),
        ] {
            let mut replies = vec![xml(EMPTY)];
            if options.view_as.roles.is_some() {
                replies.push(user("caller@example.invalid"));
            }
            replies.extend([reply, xml(EMPTY)]);
            let fake = Fake::with(replies, options, |_| unreachable!());
            assert!(matches!(fake.connect(), Err(Error::SignIn(_))));
            assert!(
                fake.received
                    .try_iter()
                    .last()
                    .unwrap()
                    .1
                    .contains("<EndSession")
            );
        }
    }

    #[test]
    fn bound_values_stay_out_of_diagnostics_and_subsequent_requests() {
        let fault = "<Fault><faultcode>X.0x1</faultcode><faultstring>secret</faultstring></Fault>";
        let fake = Fake::new(vec![
            xml(EMPTY),
            xml(fault),
            Reply(403, XML, envelope(fault)),
            Reply(403, JSON, br#"{"code":"secret"}"#.to_vec()),
            xml(EMPTY),
            xml(fault),
        ]);
        let mut connection = fake.connect().unwrap();
        let query = Query::new("EVALUATE {@p}").bind("p", Value::Text("secret".into()));
        assert!(!format!("{query:?}").contains("secret"));
        let streamed = connection
            .query_stream(query.clone())
            .unwrap()
            .next()
            .unwrap()
            .unwrap_err();
        for error in [streamed, connection.query(query.clone()).unwrap_err()] {
            assert!(!format!("{error} {error:?}").contains("secret"));
            assert!(matches!(error, Error::Server(e) if e.primary().unwrap().code == Some(1)));
        }
        assert!(matches!(
            connection.query(query),
            Err(Error::Http { code: None, .. })
        ));
        connection.canceller().cancel().unwrap();
        assert!(
            connection
                .query("q")
                .unwrap_err()
                .to_string()
                .contains("secret")
        );
        let requests: Vec<_> = fake.received.try_iter().map(|(_, body)| body).collect();
        assert!(requests[4].contains("<Cancel"));
        assert!(
            requests[4..]
                .iter()
                .all(|body| !body.contains("<Parameters"))
        );
    }

    #[test]
    fn retries_reuse_bindings_but_never_repeat_an_uncertain_traced_query() {
        let fake = Fake::with(
            vec![xml(EMPTY), HangUp, xml(ONE), HangUp],
            ConnectOptions::default().repeat_queries(true),
            |_| unreachable!(),
        );
        let mut connection = fake.connect().unwrap();
        let query = Query::new("EVALUATE {@p}").bind("p", Value::Integer(1));
        connection.query(query.clone()).unwrap();
        let id = crate::trace::ActivityId::new_v4();
        assert!(connection.query_with_activity(query, id).is_err());
        assert_eq!(fake.retries().len(), 1);
        let sent: Vec<_> = fake.received.try_iter().map(|(_, body)| body).collect();
        assert_eq!(sent[1], sent[2]);
        assert!(sent[1..].iter().all(|q| q.contains("<Name>p</Name>")));
        assert!(sent[3].contains(&format!(
            "<DbpropMsmdActivityID>{id}</DbpropMsmdActivityID>"
        )));
    }

    #[test]
    fn impersonation_diagnostics_keep_codes_but_not_names() {
        let fault = "<Fault><faultcode>X.0x1</faultcode><faultstring>PrivateRole or \
            private@example.invalid refused</faultstring></Fault>";
        let options = ConnectOptions::default().effective_user("private@example.invalid");
        let fake = Fake::with(
            vec![
                xml(EMPTY),
                user("private@example.invalid"),
                xml(fault),
                xml(fault),
                Reply(403, XML, envelope(fault)),
                Reply(403, JSON, br#"{"code":"PrivateRole"}"#.to_vec()),
            ],
            options,
            |_| unreachable!(),
        );
        let mut connection = fake.connect().unwrap();
        let streamed = connection
            .query_stream("q")
            .unwrap()
            .next()
            .unwrap()
            .unwrap_err();
        for error in [
            connection.query("q").unwrap_err(),
            streamed,
            connection.discover(&DiscoverRequest::new("r")).unwrap_err(),
        ] {
            let diagnostics = format!("{:?} {error} {error:?}", fake.options).to_lowercase();
            assert!(!diagnostics.contains("private"));
            assert!(matches!(error, Error::Server(e) if e.primary().unwrap().code == Some(1)));
        }
        let error = connection.query("q").unwrap_err();
        assert!(matches!(
            error,
            Error::Http {
                status: 403,
                code: None,
                ..
            }
        ));
    }

    #[test]
    fn invalid_view_as_options_do_not_even_request_a_token() {
        for options in [
            ConnectOptions::default().roles(Vec::<String>::new()),
            ConnectOptions::default().roles([""]),
            ConnectOptions::default().roles(["*", "private"]),
            ConnectOptions::default().roles(["private,other"]),
            ConnectOptions::default().roles(["private\0"]),
            ConnectOptions::default().effective_user(" "),
            ConnectOptions::default().effective_user("private\n"),
        ] {
            let result = Connection::service(
                "powerbi://api.powerbi.com/v1.0/myorg/Workspace",
                "Model",
                || -> Result<AccessToken> { panic!("invalid identity reached the token source") },
                &options,
            );
            let Err(Error::InvalidInput(why)) = result else {
                panic!("expected invalid input")
            };
            assert!(!format!("{options:?} {why}").contains("private"));
        }
    }

    #[test]
    fn binary_negotiation_accepts_a_downgrade_but_not_an_unknown_type() {
        let fake = Fake::with(
            vec![
                xml(EMPTY),
                xml(ONE),
                Reply(
                    200,
                    "Content-Type: application/unknown+xpress",
                    envelope(ONE),
                ),
            ],
            ConnectOptions::default().encoding(Encoding::SxXpress),
            |_| panic!("unexpected renewal"),
        );
        let mut connection = fake.connect().unwrap();
        assert_eq!(
            connection.query("q").unwrap().rowsets[0].rows,
            [[Value::Integer(1)]]
        );
        assert!(matches!(connection.query("q"), Err(Error::Protocol(_))));
        for _ in 0..3 {
            let (head, body) = fake.received.recv().unwrap();
            assert!(head.contains("x-transport-caps-negotiation-flags: 1,0,0,1,1"));
            assert!(head.contains("x-ms-xmlacaps-negotiation-flags: 1,0,0,1,1"));
            assert!(body.contains("<Capability>sx</Capability><Capability>xpress</Capability>"));
        }
        assert!(fake.retries.try_recv().is_err());
    }

    #[test]
    fn reopens_start_new_sessions_and_only_reuse_the_same_callers_location() {
        let started = |id| {
            Reply(200, XML, format!("<Envelope><Header><Session SessionId=\"{id}\"/></Header><Body><ExecuteResponse>{EMPTY}</ExecuteResponse></Body></Envelope>").into_bytes())
        };
        let fake = Fake::new(vec![
            started("a"),
            xml(EMPTY),
            started("b"),
            xml(EMPTY),
            started("c"),
            started("d"),
            started("e"),
            started("f"),
            started("g"),
        ]);
        let options = ConnectOptions::default();
        let mut resolutions = 0;
        let mut open = |workspace, model, token, expires| {
            crate::service::connect_with(
                workspace,
                model,
                Arc::new(AccessToken::new(token)),
                &options,
                |_, _, _, _| {
                    resolutions += 1;
                    let mut access = credential(token);
                    access.expires = expires;
                    Ok((fake.route.0.endpoint.clone(), access))
                },
            )
            .unwrap()
        };
        let valid = Some(SystemTime::now() + Duration::from_secs(3600));
        open("W", "M", "first", valid).close().unwrap();
        open("W", "M", "first", valid).close().unwrap();
        open("W", "M", "second", valid);
        open("Other", "M", "second", valid);
        open("Other", "Different", "second", Some(SystemTime::UNIX_EPOCH));
        open("Other", "Different", "second", None);
        open("Other", "Different", "second", valid);
        assert_eq!(resolutions, 6);
        let requests: Vec<_> = fake.received.try_iter().collect();
        assert!(requests[1].1.contains("SessionId=\"a\""));
        assert!(requests[3].1.contains("SessionId=\"b\""));
        assert!(requests[2].1.contains("<BeginSession"));
        assert!(requests[4].0.contains("authorization: Scheme second"));
        assert!(!format!("{options:?}").contains("second"));
    }

    fn open_on<'a>(
        servers: impl IntoIterator<Item = &'a Fake> + 'a,
    ) -> impl FnMut(&ConnectOptions) -> Result<Connection> + 'a {
        let mut endpoints = servers.into_iter();
        move |options| {
            crate::service::connect_with(
                "W",
                "Model",
                Arc::new(AccessToken::new("user")),
                options,
                |_, _, _, _| {
                    let mut access = credential("token");
                    access.expires = Some(SystemTime::now() + Duration::from_secs(3600));
                    Ok((endpoints.next().unwrap().route.0.endpoint.clone(), access))
                },
            )
        }
    }

    #[test]
    fn view_as_neither_uses_nor_replaces_a_cached_route() {
        let regular = Fake::new(vec![xml(EMPTY), xml(EMPTY)]);
        let restricted = Fake::new(vec![xml(EMPTY), user("u"), roles("Readers")]);
        let options = ConnectOptions::default();
        let mut open = open_on([&regular, &restricted]);
        open(&options).unwrap();
        open(&options.clone().roles(["Readers"])).unwrap();
        open(&options.clone()).unwrap();
        assert!(
            restricted
                .received
                .recv()
                .unwrap()
                .1
                .contains("<Roles>Readers</Roles>")
        );
        assert!(
            regular
                .received
                .try_iter()
                .all(|(_, body)| !body.contains("<Roles>"))
        );
    }

    #[test]
    fn a_moved_model_discards_the_cached_route_before_beginning_again() {
        let moved = xml(&format!(
            "<return><root><Exception/><Messages><Error ErrorCode=\"{}\" \
             Description=\"Moved\"/></Messages></root></return>",
            0xc11c_001f_u32
        ));
        for refusal in [
            Reply(403, JSON, vec![]),
            Reply(404, JSON, vec![]),
            Reply(410, JSON, vec![]),
            Reply(
                403,
                XML,
                envelope("<Fault><faultstring>moved</faultstring></Fault>"),
            ),
            moved,
        ] {
            let old = Fake::new(vec![xml(EMPTY), refusal]);
            let new = Fake::new(vec![xml(EMPTY), xml(ONE), xml(EMPTY)]);
            let mut open = open_on([&old, &new]);
            open(&old.options).unwrap();
            open(&old.options).unwrap().query("q").unwrap();
            open(&old.options).unwrap();
            assert_eq!(old.retries().len(), 1);
            assert_eq!(old.received.try_iter().count(), 2);
            assert_eq!(new.received.try_iter().count(), 3);
        }
    }

    #[test]
    fn a_throttled_reopen_does_not_try_again_on_a_new_route() {
        let busy = xml(
            "<return><root><Exception/><Messages><Error ErrorCode=\"3238068265\" \
            Description=\"Busy\"/></Messages></root></return>",
        );
        for refusal in [Reply(429, JSON, vec![]), busy] {
            let fake = Fake::new(vec![xml(EMPTY), refusal, xml(EMPTY)]);
            let options = ConnectOptions::default().retry_time(Duration::ZERO);
            let mut open = open_on([&fake]);
            open(&options).unwrap();
            match open(&options) {
                Err(Error::Http { status: 429, .. }) => (),
                Err(Error::Server(e)) if e.is_throttled() => (),
                _ => panic!("expected throttling"),
            }
            open(&options).unwrap();
        }
    }

    #[test]
    fn a_zero_budget_prevents_rediscovery() {
        let old = Fake::new(vec![xml(EMPTY), Reply(403, JSON, vec![])]);
        let new = Fake::new(vec![xml(EMPTY)]);
        let options = old.options.clone().retry_time(Duration::ZERO);
        let mut open = open_on([&old, &new]);
        open(&options).unwrap();
        assert!(matches!(
            open(&options),
            Err(Error::Http { status: 403, .. })
        ));
        assert!(old.retries().is_empty());
        open(&options).unwrap();
    }

    #[test]
    fn discovery_and_begin_session_share_the_open_budget() {
        let options = ConnectOptions::default().retry_time(Duration::from_secs(1));
        let fake = Fake::with(
            vec![
                Reply(429, JSON, vec![]),
                Reply(200, JSON, b"{}".to_vec()),
                Reply(429, JSON, vec![]),
            ],
            options,
            |_| unreachable!(),
        );
        let result = crate::service::connect_with(
            "W",
            "Model",
            Arc::new(AccessToken::new("user")),
            &fake.options,
            |rest, _, _, _| {
                let endpoint = fake.route.0.endpoint.clone();
                rest.call(&RestCall {
                    step: "resolve",
                    url: &endpoint.url,
                    authorization: None,
                    body: None,
                })?;
                Ok((endpoint, credential("token")))
            },
        );
        assert!(matches!(result, Err(Error::Http { status: 429, .. })));
        assert_eq!(fake.retries().len(), 1);
    }

    #[test]
    fn renewal_and_xmla_share_a_budget_but_the_next_query_gets_its_own() {
        let options = ConnectOptions::default().retry_time(Duration::from_secs(1));
        let tokens = Fake::new(vec![
            Reply(429, JSON, vec![]),
            Reply(200, JSON, b"{}".to_vec()),
        ]);
        let url = tokens.route.0.endpoint.url.clone();
        let fake = Fake::with(
            vec![
                xml(EMPTY),
                Reply(401, JSON, vec![]),
                Reply(429, JSON, vec![]),
                Reply(429, JSON, vec![]),
                xml(ONE),
            ],
            options,
            move |attempts| {
                let agent = agent(Duration::from_secs(10));
                let rest = UreqRest::new(&agent, attempts);
                rest.call(&RestCall {
                    step: "renew",
                    url: &url,
                    authorization: None,
                    body: None,
                })?;
                Ok(credential("new"))
            },
        );
        let mut connection = fake.connect().unwrap();
        assert!(matches!(
            connection.query("q"),
            Err(Error::Http { status: 429, .. })
        ));
        assert_eq!(fake.received.try_iter().count(), 3);
        connection.query("q").unwrap();
    }

    #[test]
    fn a_hint_survives_renewal_and_transient_failures() {
        let fake = Fake::with(
            vec![
                Reply(
                    200,
                    "Content-Type: text/xml\r\nX-MS-Routing-Hint: first",
                    envelope(EMPTY),
                ),
                Reply(401, JSON, vec![]),
                Reply(429, JSON, vec![]),
                xml(ONE),
            ],
            ConnectOptions::default(),
            |_| Ok(credential("new")),
        );
        fake.connect().unwrap().query("q").unwrap();
        let requests: Vec<_> = fake.received.try_iter().collect();
        assert_eq!(requests.len(), 4);
        assert!(
            requests[1..]
                .iter()
                .all(|(h, _)| h.contains("x-ms-routing-hint: first"))
        );
    }

    #[test]
    fn routing_hints_follow_only_the_transport_that_received_them() {
        let hinted = |hint| Reply(200, hint, envelope(ONE));
        let fake = Fake::new(vec![
            Reply(
                200,
                "Content-Type: text/xml\r\nX-MS-Routing-Hint: first",
                envelope(EMPTY),
            ),
            hinted("Content-Type: text/xml\r\nx-ms-routing-hint: next"),
            xml(EMPTY),
            xml(ONE),
            xml(EMPTY),
        ]);
        let mut connection = fake.connect().unwrap();
        connection.query("q").unwrap();
        connection.canceller().cancel().unwrap();
        connection.discover(&DiscoverRequest::new("r")).unwrap();
        connection.close().unwrap();

        let hints: Vec<_> = fake
            .received
            .try_iter()
            .map(|(head, _)| {
                head.lines()
                    .find_map(|s| s.strip_prefix("x-ms-routing-hint: ").map(str::to_owned))
            })
            .collect();
        assert_eq!(
            hints,
            [None, Some("first".into()), None, Some("next".into()), None]
        );
    }

    #[test]
    fn a_session_from_start_to_end() {
        let one = envelope(ONE);
        let size = (one.len() as u32).to_le_bytes();
        let stored = [&size[..], &size, &one].concat();
        let ended = "<Fault><detail><Error ErrorCode=\"3238789130\" Description=\"ended\"/></detail></Fault>";
        let fake = Fake::new(vec![
            xml(EMPTY),
            Reply(200, "Content-Type: application/xml+xpress", stored),
            xml(EMPTY),
            xml(ended),
        ]);
        let mut connection = fake.connect().unwrap();
        let result = connection.query("EVALUATE {1}").unwrap();
        assert_eq!(result.rowsets[0].rows, [[Value::Integer(1)]]);
        connection.canceller().cancel().unwrap();
        connection.close().unwrap();

        let (head, begin) = fake.received.recv().unwrap();
        for line in [
            "post /xmla http/1.1",
            "authorization: Scheme old\r\n",
            "x-extra: value\r\n",
            "soapaction: \"urn:schemas-microsoft-com:xml-analysis:Execute\"\r\n",
        ] {
            assert!(head.contains(line), "{line:?} is not in {head}");
        }
        assert!(begin.contains("<BeginSession "));
        assert!(!begin.contains("<Roles>") && !begin.contains("<EffectiveUserName>"));
        for expected in ["EVALUATE {1}", "<Cancel ", "<EndSession "] {
            let (_, request) = fake.received.recv().unwrap();
            assert!(request.contains(expected), "{expected}");
            assert!(request.contains("SessionId=\"S1\""), "{expected}");
        }
    }

    #[test]
    fn the_engines_explanation_wins_over_the_status() {
        let fault = "<Fault><faultcode>X.0x1</faultcode><faultstring>why</faultstring></Fault>";
        let fake = Fake::new(vec![Reply(500, XML, envelope(fault))]);
        assert!(matches!(fake.connect(), Err(Error::Server(e)) if e.messages[0].text == "why"));

        // Even a readable body can't turn a refusal into a success.
        for body in [b"Forbidden".to_vec(), envelope(EMPTY)] {
            let fake = Fake::new(vec![Reply(403, XML, body)]);
            assert!(matches!(
                fake.connect(),
                Err(Error::Http { status: 403, .. })
            ));
        }
    }

    #[test]
    fn unknown_json_codes_are_not_diagnostics() {
        for body in [
            r#"{"code":"aaaaaaaa-0000-0000-0000-000000000001"}"#,
            r#"{"error":{"code":"PrivateName"}}"#,
        ] {
            let fake = Fake::new(vec![Reply(403, JSON, body.as_bytes().to_vec())]);
            assert!(matches!(
                fake.connect(),
                Err(Error::Http { code: None, .. })
            ));
        }
    }

    #[test]
    fn an_incomplete_reply_is_an_error() {
        let mut reply = envelope(ONE);
        reply.truncate(reply.len() - 20);
        let fake = Fake::new(vec![Reply(200, XML, reply)]);
        assert!(matches!(fake.connect(), Err(Error::Protocol(_))));
    }

    #[test]
    fn a_stalled_upload_times_out_before_the_peer_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (done, signal) = channel::<()>();
        thread::spawn(move || {
            let _stream = listener.accept().unwrap().0;
            let _ = signal.recv_timeout(Duration::from_secs(3));
        });
        let limit = Duration::from_millis(250);
        let err = streaming_agent(limit)
            .post(url)
            .send(&vec![0u8; 16 << 20][..])
            .unwrap_err();
        drop(done);
        assert!(
            matches!(err, ureq::Error::Timeout(ureq::Timeout::SendBody)),
            "{err:?}"
        );
    }

    #[test]
    fn a_trickling_buffered_reply_reaches_its_total_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            read_request(&mut stream);
            let stream = stream.get_mut();
            let body = envelope(EMPTY);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n{XML}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            for part in body.chunks(body.len() / 8) {
                if stream.write_all(part).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let mut fake = Fake::new(vec![]);
        let service = Arc::get_mut(&mut fake.route.0).unwrap();
        service.endpoint.url = url;
        service.agent = streaming_agent(Duration::from_millis(400));
        let Err(Error::Network { source, .. }) = fake.connect() else {
            panic!("expected body timeout")
        };
        assert!(matches!(
            source.downcast_ref(),
            Some(ureq::Error::Timeout(ureq::Timeout::RecvBody))
        ));
    }

    #[test]
    fn four_parallel_replies_can_all_reuse_their_connections() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        thread::spawn(move || {
            for _ in 0..4 {
                let mut stream = BufReader::new(listener.accept().unwrap().0);
                thread::spawn(move || {
                    for _ in 0..2 {
                        if stream.fill_buf().unwrap().is_empty() {
                            break;
                        }
                        read_request(&mut stream);
                        stream
                            .get_mut()
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx")
                            .unwrap();
                    }
                });
            }
        });
        let agent = streaming_agent(Duration::from_secs(2));
        for _ in 0..2 {
            let replies: Vec<_> = (0..4).map(|_| agent.get(&url).call().unwrap()).collect();
            for mut reply in replies {
                assert_eq!(reply.body_mut().read_to_string().unwrap(), "x");
            }
        }
    }

    #[test]
    fn trace_startup_shares_one_retry_budget() {
        use crate::trace::EventClass::QueryBegin;
        let columns: String = [0, 39, 46, 47]
            .iter()
            .map(|id| format!("<EVENTCOLUMN><ID>{id}</ID></EVENTCOLUMN>"))
            .collect();
        let catalog = format!(
            r#"<root><schema><complexType name="row"><element name="events" type="string"/>
            </complexType></schema><row><events><![CDATA[<EVENT><ID>{}</ID>{columns}</EVENT>]]></events></row></root>"#,
            QueryBegin as u32
        );
        for throttle_create in [true, false] {
            let mut replies = vec![xml(EMPTY), Reply(429, JSON, vec![]), xml(&catalog)];
            if !throttle_create {
                replies.push(xml(EMPTY));
            }
            replies.extend([Reply(429, JSON, vec![]), xml(EMPTY)]);
            let fake = Fake::with(
                replies,
                ConnectOptions::default().retry_time(Duration::from_secs(1)),
                |_| unreachable!(),
            );
            let mut connection = fake.connect().unwrap();
            assert!(matches!(
                connection.start_trace(&[QueryBegin]),
                Err(Error::Http { status: 429, .. })
            ));
            assert_eq!(fake.retries().len(), 1);
            assert!(
                fake.received
                    .try_iter()
                    .last()
                    .unwrap()
                    .1
                    .contains("<Delete ")
            );
        }
    }

    #[test]
    fn subscribe_does_not_call_the_token_provider() {
        use crate::soap::{Context, Session};
        let fake = Fake::with(
            vec![Reply(401, JSON, vec![])],
            ConnectOptions::default(),
            |_| panic!("renewal can block the subscriber"),
        );
        fake.route.0.access().renew_at = Some(SystemTime::UNIX_EPOCH);
        let interrupt = Interrupt::default();
        let mut transport = fake
            .route
            .open_subscription(Duration::from_secs(3), &interrupt)
            .unwrap();
        let request = Context {
            catalog: None,
            options: fake.options.clone(),
            act_as: false,
        }
        .execute(Session::Stateless, "<Subscribe/>");
        let attempts = fake.route.0.retrier.start(Repeat::IfNotRun);
        assert!(matches!(
            transport.send_with(&request, &attempts, true),
            Err(Error::Http { status: 401, .. })
        ));
        assert_eq!(fake.authorizations(), ["old"]);
    }

    #[test]
    fn interrupting_subscribe_does_not_shut_down_the_query_pool() {
        use crate::soap::{Context, Session};

        let (stalled, never) = channel();
        let mut fake = Fake::new(vec![Pause(never), xml(EMPTY)]);
        let timeout = Duration::from_secs(3);
        Arc::get_mut(&mut fake.route.0).unwrap().agent = streaming_agent(timeout);
        let interrupt = Interrupt::default();
        let mut transport = fake.route.open_subscription(timeout, &interrupt).unwrap();
        let request = Context {
            catalog: None,
            options: fake.options.clone(),
            act_as: false,
        }
        .execute(Session::Stateless, "<Subscribe/>");
        let retrier = Retrier::new(&fake.options);
        let mut reply =
            crate::transport::stream(&mut *transport, &request, retrier.start(Repeat::Never))
                .unwrap();
        assert!(matches!(
            reply.next(),
            Some(Ok(ResultEvent::RowsetStart(_)))
        ));
        assert!(matches!(reply.next(), Some(Ok(ResultEvent::Row(_)))));
        let start = Instant::now();
        interrupt.stop();
        assert!(matches!(reply.next(), Some(Err(_))));
        assert!(start.elapsed() < timeout);
        drop(stalled);
        fake.connect().unwrap();
    }

    #[test]
    fn a_slow_caller_gets_rows_before_the_reply_ends() {
        let (resume, signal) = channel();
        let (_stalled, never) = channel();
        let mut fake = Fake::new(vec![xml(EMPTY), Pause(signal), Pause(never)]);
        let limit = Duration::from_secs(1);
        Arc::get_mut(&mut fake.route.0).unwrap().agent = streaming_agent(limit);
        let mut connection = fake.connect().unwrap();
        let mut stream = connection.query_stream("EVALUATE {1}").unwrap();
        assert!(matches!(stream.next(), Some(Ok(ResultEvent::RowsetStart(c))) if c.len() == 1));
        let row = ResultEvent::Row(vec![Value::Integer(1)]);
        assert_eq!(stream.next().unwrap().unwrap(), row);
        thread::sleep(limit + Duration::from_millis(300));
        resume.send(()).unwrap();
        assert_eq!(stream.next().unwrap().unwrap(), ResultEvent::RowsetEnd);
        assert!(stream.next().is_none());
        drop(stream);

        // A slow server is another matter.
        let last = connection.query_stream("EVALUATE {1}").unwrap().last();
        let Some(Err(Error::Network { source, .. })) = last else {
            panic!("{last:?}")
        };
        assert!(matches!(
            source.downcast_ref(),
            Some(ureq::Error::Timeout(ureq::Timeout::PerRead))
        ));
    }

    #[test]
    fn a_stream_is_repeated_only_before_it_starts() {
        let options = ConnectOptions::default().repeat_queries(true);
        let acts = vec![xml(EMPTY), HangUp, CutOff, xml(ONE)];
        let fake = Fake::with(acts, options, |_| unreachable!());
        let mut connection = fake.connect().unwrap();
        let mut stream = connection.query_stream("EVALUATE {1}").unwrap();
        assert_eq!(fake.retries().len(), 1);
        let error = stream.find_map(Result::err).unwrap();
        assert!(matches!(
            error,
            Error::Network {
                may_have_run: true,
                ..
            }
        ));
        assert!(stream.next().is_none());
        drop(stream);
        assert!(fake.retries().is_empty());
        assert!(connection.query("EVALUATE {1}").is_ok());
    }

    #[test]
    fn a_stream_can_be_dropped_early() {
        let (stalled, never) = channel();
        let fake = Fake::new(vec![xml(EMPTY), Pause(never), xml(ONE)]);
        let mut connection = fake.connect().unwrap();
        let request = DiscoverRequest::new("X");
        let mut stream = connection.discover_stream(&request).unwrap();
        assert!(stream.next().unwrap().is_ok());
        drop(stream);
        drop(stalled);
        assert_eq!(connection.discover(&request).unwrap().rows.len(), 1);
    }

    #[test]
    fn throttled_requests_are_sent_again() {
        let throttled = "Retry-After: 2";
        let fake = Fake::new(vec![
            xml(EMPTY),
            Reply(429, throttled, vec![]),
            xml(ONE),
            // More than the driver may wait.
            Reply(
                429,
                "Retry-After: 3600",
                br#"{"code":"Busy","message":"private"}"#.to_vec(),
            ),
        ]);
        let mut connection = fake.connect().unwrap();
        let start = Instant::now();
        assert!(connection.query("EVALUATE {1}").is_ok());
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert_eq!(fake.retries(), [("429".to_owned(), 2, false)]);

        let error = connection.query("EVALUATE {1}").unwrap_err();
        assert_eq!(error.to_string(), "XMLA request: HTTP 429 (Busy)");
        let hour = Duration::from_secs(3600);
        assert!(matches!(error, Error::Http { retry_after: Some(t), .. } if t == hour));
        assert!(fake.retries().is_empty());
    }

    #[test]
    fn a_request_the_engine_throttled_may_have_run() {
        let throttled = || {
            xml(
                "<return><root><Exception/><Messages><Error ErrorCode=\"3238068265\" \
                Description=\"Busy\"/></Messages></root></return>",
            )
        };
        let fake = Fake::new(vec![
            throttled(),
            xml(EMPTY),
            throttled(),
            throttled(),
            xml(ONE),
            throttled(),
        ]);
        let mut connection = fake.connect().unwrap();
        assert_eq!(fake.retries(), [("server".to_owned(), 1, true)]);
        assert!(connection.discover(&DiscoverRequest::new("X")).is_ok());
        assert_eq!(fake.retries().len(), 2);
        let error = connection.query("EVALUATE {1}").unwrap_err();
        assert!(matches!(error, Error::Server(e) if e.is_throttled()));
        assert!(fake.retries().is_empty());

        let options = ConnectOptions::default().repeat_queries(true);
        let acts = vec![xml(EMPTY), throttled(), xml(ONE)];
        let fake = Fake::with(acts, options, |_| unreachable!());
        assert!(fake.connect().unwrap().query("EVALUATE {1}").is_ok());
        assert_eq!(fake.retries(), [("server".to_owned(), 1, true)]);
    }

    #[test]
    fn a_dropped_query_is_repeated_only_on_request() {
        for broken in [|| HangUp, || CutOff, || Reply(503, XML, vec![])] {
            let fake = Fake::new(vec![xml(EMPTY), broken()]);
            let error = fake.connect().unwrap().query("EVALUATE {1}").unwrap_err();
            assert!(
                matches!(
                    error,
                    Error::Network {
                        may_have_run: true,
                        ..
                    } | Error::Http { status: 503, .. }
                ),
                "{error:?}"
            );
            assert_eq!(fake.received.try_iter().count(), 2);
            assert!(fake.retries().is_empty());

            let options = ConnectOptions::default().repeat_queries(true);
            let fake = Fake::with(
                vec![xml(EMPTY), broken(), xml(ONE)],
                options,
                |_| unreachable!(),
            );
            let result = fake.connect().unwrap().query("EVALUATE {1}").unwrap();
            assert_eq!(result.rowsets[0].rows, [[Value::Integer(1)]]);
            assert!(matches!(&fake.retries()[..], [(_, 1, true)]));
        }
    }

    #[test]
    fn requests_that_change_nothing_are_repeated() {
        let fake = Fake::new(vec![HangUp, xml(EMPTY), CutOff, xml(ONE), HangUp]);
        let mut connection = fake.connect().unwrap();
        let rowset = connection.discover(&DiscoverRequest::new("X")).unwrap();
        assert_eq!(rowset.rows.len(), 1);
        assert_eq!(fake.retries().len(), 2);
        // A late cancel could stop the next request.
        assert!(connection.canceller().cancel().is_err());
        assert!(fake.retries().is_empty());
    }

    #[test]
    fn a_query_that_never_left_is_sent_again() {
        let options = ConnectOptions::default().retry_time(Duration::from_secs(1));
        let fake = Fake::with(vec![xml(EMPTY)], options, |_| unreachable!());
        let mut connection = fake.connect().unwrap();
        // The server is gone once it has answered.
        thread::sleep(Duration::from_millis(100));
        let error = connection.query("EVALUATE {1}").unwrap_err();
        assert!(
            matches!(
                error,
                Error::Network {
                    may_have_run: false,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(fake.retries(), [("network".to_owned(), 1, false)]);
    }

    #[test]
    fn a_refused_token_is_replaced_once() {
        let refused = || {
            Reply(
                401,
                XML,
                envelope("<Fault><faultstring>refused</faultstring></Fault>"),
            )
        };
        // This is not a retry that `retry_time` can turn off.
        let options = ConnectOptions::default().retry_time(Duration::ZERO);
        let acts = vec![xml(EMPTY), refused(), xml(ONE), refused(), refused()];
        let fake = Fake::with(acts, options, |attempts| {
            assert_eq!(attempts.repeat(), Repeat::Always);
            Ok(credential("new"))
        });
        let mut connection = fake.connect().unwrap();
        assert!(connection.query("EVALUATE {1}").is_ok());
        assert_eq!(fake.authorizations(), ["old", "old", "new"]);
        assert_eq!(fake.retries(), [("401".to_owned(), 0, false)]);

        let error = connection.query("EVALUATE {1}").unwrap_err();
        assert!(matches!(error, Error::Http { status: 401, .. }));
    }

    #[test]
    fn a_failed_renewal_is_the_error() {
        let acts = vec![Reply(401, JSON, vec![])];
        let fake = Fake::with(acts, ConnectOptions::default(), |_| {
            crate::service::ask(&|| Err("signed out")).map(|_| credential("new"))
        });
        let error = fake.connect().err().unwrap();
        assert!(matches!(error, Error::Token(_)));
        assert!(!error.to_string().contains("signed out"));
        assert!(fake.retries().is_empty());
    }

    #[test]
    fn tokens_are_replaced_before_they_expire() {
        let renewals = Arc::new(Mutex::new(vec![Ok("new"), Err(())]));
        let acts = vec![xml(EMPTY), xml(ONE), xml(ONE), xml(ONE)];
        let fake = Fake::with(acts, ConnectOptions::default(), move |attempts| {
            assert_eq!(attempts.repeat(), Repeat::Never);
            match renewals.lock().unwrap().pop().expect("too many renewals") {
                Ok(name) => Ok(credential(name)),
                Err(()) => Err(Error::Token("not now".into())),
            }
        });
        let expire = || fake.route.0.access().renew_at = Some(SystemTime::UNIX_EPOCH);
        expire();
        let mut connection = fake.connect().unwrap();
        // The failed renewal isn't repeated at once.
        assert!(connection.query("EVALUATE {1}").is_ok());
        expire();
        assert!(connection.query("EVALUATE {1}").is_ok());
        assert!(connection.query("EVALUATE {1}").is_ok());
        assert_eq!(fake.authorizations(), ["old", "old", "new", "new"]);
    }

    #[test]
    fn cancel_and_close_use_the_cached_credential_once() {
        let fake = Fake::new(vec![
            xml(EMPTY),
            Reply(401, JSON, vec![]),
            Reply(401, JSON, vec![]),
        ]);
        let connection = fake.connect().unwrap();
        fake.route.0.access().renew_at = Some(SystemTime::UNIX_EPOCH);
        assert!(matches!(
            connection.canceller().cancel(),
            Err(Error::Http { status: 401, .. })
        ));
        assert!(matches!(
            connection.close(),
            Err(Error::Http { status: 401, .. })
        ));
        assert_eq!(fake.authorizations(), ["old", "old", "old"]);
    }

    #[test]
    fn cancelling_during_early_renewal_prevents_the_query() {
        let canceller: Arc<OnceLock<crate::Canceller>> = Arc::default();
        let cancel = canceller.clone();
        let fake = Fake::with(
            vec![xml(EMPTY), xml(EMPTY), xml(ONE)],
            ConnectOptions::default(),
            move |_| {
                cancel.get().unwrap().cancel().unwrap();
                Ok(credential("new"))
            },
        );
        let mut connection = fake.connect().unwrap();
        canceller.set(connection.canceller()).ok().unwrap();
        fake.route.0.access().renew_at = Some(SystemTime::UNIX_EPOCH);
        assert!(
            matches!(connection.query("q"), Err(Error::Io(e)) if e.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(fake.authorizations(), ["old", "old"]);
        connection.query("next").unwrap();
    }

    #[test]
    fn cancelling_in_the_401_callback_preserves_the_refusal() {
        let canceller: Arc<OnceLock<crate::Canceller>> = Arc::default();
        let cancel = canceller.clone();
        let mut fake = Fake::with(
            vec![xml(EMPTY), Reply(401, JSON, vec![]), xml(EMPTY), xml(ONE)],
            ConnectOptions::default(),
            |_| Ok(credential("new")),
        );
        fake.options = fake
            .options
            .clone()
            .on_retry(move |_| cancel.get().unwrap().cancel().unwrap());
        Arc::get_mut(&mut fake.route.0).unwrap().retrier = Retrier::new(&fake.options);
        let mut connection = fake.connect().unwrap();
        canceller.set(connection.canceller()).ok().unwrap();
        assert!(matches!(
            connection.query("q"),
            Err(Error::Http { status: 401, .. })
        ));
        assert_eq!(fake.authorizations(), ["old", "old", "new"]);
        connection.query("next").unwrap();
    }

    #[test]
    fn cancelling_stops_a_retry() {
        let canceller: Arc<OnceLock<crate::Canceller>> = Arc::default();
        let cancel = canceller.clone();
        let acts = vec![
            xml(EMPTY),
            Reply(429, "Retry-After: 30", vec![]),
            xml(EMPTY),
        ];
        let mut fake = Fake::new(acts);
        fake.options = fake
            .options
            .clone()
            .on_retry(move |_| cancel.get().unwrap().cancel().unwrap());
        let service = Arc::get_mut(&mut fake.route.0).unwrap();
        service.retrier = Retrier::new(&fake.options);
        let mut connection = fake.connect().unwrap();
        canceller.set(connection.canceller()).ok().unwrap();
        let start = Instant::now();
        let error = connection.query("EVALUATE {1}").unwrap_err();
        assert!(matches!(error, Error::Http { status: 429, .. }));
        assert!(start.elapsed() < Duration::from_secs(20));
        assert_eq!(fake.received.try_iter().count(), 3);
    }

    #[test]
    fn calls_for_tokens_are_repeated_too() {
        let fake = Fake::new(vec![
            Reply(429, JSON, vec![]),
            HangUp,
            Reply(200, JSON, br#"{"Token":"t"}"#.to_vec()),
            Reply(403, JSON, br#"{"error":{"code":"no \"quotes\""}}"#.to_vec()),
        ]);
        let agent = agent(Duration::from_secs(60));
        let attempts = fake.route.0.retrier.start(Repeat::Always);
        let rest = UreqRest::new(&agent, &attempts);
        let body = Json::Null;
        let call = RestCall {
            step: "a call",
            url: &fake.route.0.endpoint.url,
            authorization: None,
            body: Some(&body),
        };
        let RestReply::Body(reply) = rest.call(&call).unwrap() else {
            panic!("moved")
        };
        assert_eq!(reply["Token"], "t");
        assert_eq!(fake.retries().len(), 2);
        let error = rest.call(&call).err().unwrap();
        assert_eq!(error.to_string(), "a call: HTTP 403");
    }

    #[test]
    fn retry_after_can_be_a_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_445_412_470);
        let read = |value| retry_after(value, now).map(|d| d.as_secs());
        assert_eq!(read("Wed, 21 Oct 2015 07:28:00 GMT"), Some(10));
        assert_eq!(read("Wed, 21 Oct 2015 07:27:00 GMT"), Some(0));
        assert_eq!(read("120"), Some(120));
        assert_eq!(read("soon"), None);
    }

    #[test]
    fn debug_output_hides_the_token() {
        assert!(!format!("{:?}", AccessToken::new("secret")).contains("secret"));
    }
}
