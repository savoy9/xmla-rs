//! XMLA over HTTPS.

use super::resolve::{Endpoint, Rest, RestCall, RestReply};
use crate::{
    ConnectOptions, Encoding, Error, Result,
    soap::{Request, XMLA},
    transport::{RawReply, Route, Transport},
    xpress::XpressReader,
};
use std::{io::Read, sync::Arc, time::Duration};
use ureq::{Agent, tls::RootCerts, tls::TlsConfig};

const USER_AGENT: &str = concat!("xmla-rs/", env!("CARGO_PKG_VERSION"));

pub(super) fn agent(options: &ConnectOptions) -> Agent {
    let limit = Some(options.network_timeout());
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
        .timeout_recv_response(limit)
        .timeout_recv_body(limit)
        .build()
        .into()
}

/// Makes the JSON calls that find an endpoint.
pub(super) struct UreqRest<'a>(pub(super) &'a Agent);

impl Rest for UreqRest<'_> {
    fn call(&self, call: &RestCall<'_>) -> Result<RestReply> {
        let network = |e: ureq::Error| Error::Network {
            step: call.step,
            source: e.into(),
        };
        let mut reply = match call.body {
            Some(body) => {
                let mut request = self
                    .0
                    .post(call.url)
                    .header("Content-Type", "application/json");
                if let Some(value) = call.authorization {
                    request = request.header("Authorization", value);
                }
                request.send(body.to_string())
            }
            None => {
                let mut request = self.0.get(call.url);
                if let Some(value) = call.authorization {
                    request = request.header("Authorization", value);
                }
                request.call()
            }
        }
        .map_err(network)?;
        let status = reply.status().as_u16();
        let location = reply
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok());
        let location = location.map(str::to_owned);
        let mut body = serde_json::Value::Null;
        if reply.status().is_success() {
            let text = reply
                .body_mut()
                .with_config()
                .limit(1 << 28)
                .read_to_string();
            body = serde_json::from_str(&text.map_err(network)?)
                .map_err(|_| Error::Protocol(format!("{}: the reply is not JSON", call.step)))?;
        }
        Ok(RestReply {
            status,
            location,
            body,
        })
    }
}

/// An engine behind an HTTPS address.
#[derive(Clone)]
pub(crate) struct HttpRoute {
    agent: Agent,
    endpoint: Arc<Endpoint>,
}

impl HttpRoute {
    pub(super) fn new(agent: Agent, endpoint: Endpoint) -> Self {
        Self {
            agent,
            endpoint: Arc::new(endpoint),
        }
    }
}

impl Route for HttpRoute {
    fn open(&self) -> Result<Box<dyn Transport>> {
        Ok(Box::new(self.clone()))
    }
}

impl Transport for HttpRoute {
    fn send(&mut self, request: &Request) -> Result<RawReply<'_>> {
        let flags = match request.encoding {
            Encoding::Plain => "0,0,0,0,0",
            Encoding::Xpress => "1,0,0,0,1",
        };
        let mut post = self
            .agent
            .post(&self.endpoint.url)
            .header("Authorization", &self.endpoint.authorization)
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
        let reply = post.send(&request.envelope).map_err(|e| Error::Network {
            step: "XMLA request",
            source: e.into(),
        })?;
        let status = Some(reply.status().as_u16());
        let content_type = reply
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok());
        let is_compressed = content_type.is_some_and(|t| t.contains("xpress"));
        let body = reply.into_body().into_reader();
        let body: Box<dyn Read> = if is_compressed {
            Box::new(XpressReader::new(body))
        } else {
            Box::new(body)
        };
        Ok(RawReply { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccessToken, Connection, Value};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::mpsc::{Receiver, channel},
        thread,
    };

    /// One canned HTTP reply.
    struct Canned(u16, &'static str, Vec<u8>);

    fn xml(body: &str) -> Canned {
        Canned(200, "text/xml", envelope(body))
    }

    fn envelope(body: &str) -> Vec<u8> {
        format!(
            "<Envelope><Header><Session SessionId=\"S1\"/></Header><Body>{body}</Body></Envelope>"
        )
        .into_bytes()
    }

    const EMPTY: &str = "<return><root/></return>";
    const ONE: &str = "<return><root><schema><complexType name=\"row\"><element name=\"n\" \
        type=\"long\"/></complexType></schema><row><n>1</n></row></root></return>";

    /// Answers one request per connection and passes on what it received, headers in lower case.
    fn serve(replies: Vec<Canned>) -> (HttpRoute, Receiver<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/xmla", listener.local_addr().unwrap());
        let (sender, received) = channel();
        thread::spawn(move || {
            for Canned(status, kind, body) in replies {
                let mut stream = BufReader::new(listener.accept().unwrap().0);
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
                let mut request = vec![0; len];
                stream.read_exact(&mut request).unwrap();
                sender
                    .send((head, String::from_utf8(request).unwrap()))
                    .unwrap();
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let stream = stream.get_mut();
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let endpoint = Endpoint {
            url,
            authorization: "Scheme secret".into(),
            headers: vec![("x-extra", "value".into())],
        };
        let route = HttpRoute::new(agent(&ConnectOptions::default()), endpoint);
        (route, received)
    }

    fn connect(route: HttpRoute) -> Result<Connection> {
        Connection::open(
            Arc::new(route),
            Some("Model".into()),
            &ConnectOptions::default(),
        )
    }

    #[test]
    fn a_session_from_start_to_end() {
        let one = envelope(ONE);
        let size = (one.len() as u32).to_le_bytes();
        let stored = [&size[..], &size, &one].concat();
        let ended = "<Fault><detail><Error ErrorCode=\"3238789130\" Description=\"ended\"/></detail></Fault>";
        let (route, received) = serve(vec![
            xml(EMPTY),
            Canned(200, "application/xml+xpress", stored),
            xml(EMPTY),
            xml(ended),
        ]);
        let mut connection = connect(route).unwrap();
        let result = connection.query("EVALUATE {1}").unwrap();
        assert_eq!(result.rowsets[0].rows, [[Value::Integer(1)]]);
        connection.canceller().cancel().unwrap();
        connection.close().unwrap();

        let (head, begin) = received.recv().unwrap();
        for line in [
            "post /xmla http/1.1",
            "authorization: Scheme secret\r\n",
            "x-extra: value\r\n",
            "soapaction: \"urn:schemas-microsoft-com:xml-analysis:Execute\"\r\n",
        ] {
            assert!(head.contains(line), "{line:?} is not in {head}");
        }
        assert!(begin.contains("<BeginSession "));
        for expected in ["EVALUATE {1}", "<Cancel ", "<EndSession "] {
            let (_, request) = received.recv().unwrap();
            assert!(request.contains(expected), "{expected}");
            assert!(request.contains("SessionId=\"S1\""), "{expected}");
        }
    }

    #[test]
    fn the_engines_explanation_wins_over_the_status() {
        let fault = "<Fault><faultcode>X.0x1</faultcode><faultstring>why</faultstring></Fault>";
        let (route, _received) = serve(vec![Canned(500, "text/xml", envelope(fault))]);
        assert!(matches!(connect(route), Err(Error::Server(e)) if e.messages[0].text == "why"));

        // Even a readable body can't turn a refusal into a success.
        for body in [b"Unauthorized".to_vec(), envelope(EMPTY)] {
            let (route, _received) = serve(vec![Canned(401, "text/html", body)]);
            assert!(matches!(
                connect(route),
                Err(Error::Http { status: 401, .. })
            ));
        }
    }

    #[test]
    fn a_broken_connection_is_an_error() {
        let mut reply = envelope(ONE);
        reply.truncate(reply.len() - 20);
        let (route, _received) = serve(vec![Canned(200, "text/xml", reply)]);
        assert!(matches!(connect(route), Err(Error::Protocol(_))));
    }

    #[test]
    fn debug_output_hides_the_token() {
        assert!(!format!("{:?}", AccessToken::new("secret")).contains("secret"));
    }
}
