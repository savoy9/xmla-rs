//! XMLA over TCP: sign-in ([MS-SSAS] 3.1.4.1) and message encryption (2.1.3).

use super::{
    dime::{self, MessageReader},
    sspi::Sspi,
};
use crate::{
    ConnectOptions, Encoding, Error, Result,
    reply::{Reply, find_text},
    soap::Request,
    transport::{Body, Interrupt, Route, Transport},
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use std::{
    io::{self, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    time::Duration,
};

/// The most data that goes into one encrypted block.
const BLOCK: usize = 1 << 15;
/// Kerberos and NTLM both finish within a few.
const MAX_ROUND_TRIPS: usize = 10;

/// Signs in and then encrypts messages. Separated out so that tests can stand in for Windows.
pub(super) trait Security: Send {
    /// Takes the server's token and returns ours, and whether our side is finished.
    fn step(&mut self, server: &[u8]) -> Result<(Vec<u8>, bool)>;
    /// Whether the two sides agreed to encrypt.
    fn is_encrypted(&self) -> bool;
    /// Encrypts a block in place and returns its token.
    fn seal(&mut self, data: &mut Vec<u8>) -> Result<Vec<u8>>;
    /// Decrypts a block in place.
    fn open(&mut self, data: &mut Vec<u8>, token: &mut [u8]) -> Result<()>;
}

struct TcpRoute {
    port: u16,
    timeout: Duration,
    redact: bool,
}

/// The engine listening on a local port.
pub(crate) fn route(port: u16, options: &ConnectOptions) -> impl Route + 'static {
    TcpRoute {
        port,
        timeout: options.network_timeout(),
        redact: options.view_as.enabled(),
    }
}

impl Route for TcpRoute {
    fn open(&self) -> Result<Box<dyn Transport>> {
        self.connect(self.timeout, None)
    }

    fn open_subscription(
        &self,
        timeout: Duration,
        interrupt: &Interrupt,
    ) -> Result<Box<dyn Transport>> {
        self.connect(timeout, Some(interrupt))
    }
}

impl TcpRoute {
    fn connect(
        &self,
        timeout: Duration,
        interrupt: Option<&Interrupt>,
    ) -> Result<Box<dyn Transport>> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
        if let Some(interrupt) = interrupt {
            let socket = stream.try_clone()?;
            interrupt.register(move || {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            })?;
        }
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(Box::new(TcpTransport::sign_in(
            stream,
            Sspi::new()?,
            self.redact,
        )?))
    }
}

struct TcpTransport<S, C> {
    stream: BufReader<S>,
    security: C,
    /// Whether the last reply was read to its end. If not, what comes next is unknown.
    is_ready: bool,
}

impl<S: Read + Write, C: Security> TcpTransport<S, C> {
    fn sign_in(stream: S, security: C, redact: bool) -> Result<Self> {
        let mut this = Self {
            stream: BufReader::new(stream),
            security,
            is_ready: true,
        };
        let mut server = Vec::new();
        for round_trip in 0..MAX_ROUND_TRIPS {
            let (token, is_finished) = this.security.step(&server)?;
            if !(is_finished && token.is_empty()) {
                let options = if round_trip == 0 { 0 } else { dime::NEGOTIATED };
                server = this.authenticate(options, &token, redact)?;
                if !server.is_empty() {
                    continue;
                }
                if !is_finished {
                    return Err(Error::SignIn(
                        "the engine stopped before sign-in finished".into(),
                    ));
                }
            }
            // The protocol allows clear text, but every engine we support encrypts.
            return if this.security.is_encrypted() {
                Ok(this)
            } else {
                Err(Error::SignIn("the engine did not agree to encrypt".into()))
            };
        }
        Err(Error::SignIn("too many round trips".into()))
    }

    /// Sends one sign-in token and returns the engine's.
    fn authenticate(&mut self, options: u8, token: &[u8], redact: bool) -> Result<Vec<u8>> {
        let envelope = format!(
            "<Envelope xmlns=\"http://schemas.xmlsoap.org/soap/envelope/\"><Body>\
             <Authenticate xmlns=\"http://schemas.microsoft.com/analysisservices/2003/ext\">\
             <SspiHandshake>{}</SspiHandshake></Authenticate></Body></Envelope>",
            BASE64_STANDARD.encode(token)
        );
        self.write(&dime::frame(options, envelope.as_bytes())?)?;
        let mut reply = String::new();
        MessageReader::new(&mut self.stream, &mut self.is_ready)?
            .take(1 << 20)
            .read_to_string(&mut reply)?;
        match find_text(reply.as_bytes(), "SspiHandshake")? {
            Some(text) => BASE64_STANDARD
                .decode(text.split_ascii_whitespace().collect::<String>())
                .map_err(|_| Error::Protocol("a sign-in token that is not base64".into())),
            None => {
                // A refusal arrives as an ordinary error reply.
                Reply::read(reply.as_bytes(), redact)?;
                Err(Error::Protocol("a sign-in reply without a token".into()))
            }
        }
    }

    /// Writes a framed message, after which only its reply can be read.
    fn write(&mut self, message: &[u8]) -> Result<()> {
        if !self.is_ready {
            return Err(Error::Protocol("the last reply was not read".into()));
        }
        self.is_ready = false;
        self.stream.get_mut().write_all(message)?;
        Ok(())
    }
}

impl<S: Read + Write + Send, C: Security> Transport for TcpTransport<S, C> {
    fn send(&mut self, request: &Request) -> Result<()> {
        let options = match request.encoding {
            Encoding::Plain => dime::NEGOTIATED,
            Encoding::Xpress => dime::NEGOTIATED | dime::XPRESS_REPLY,
            Encoding::Sx => dime::NEGOTIATED | dime::SX_REPLY,
            Encoding::SxXpress => dime::NEGOTIATED | dime::SX_REPLY | dime::XPRESS_REPLY,
        };
        let mut sealed = Vec::with_capacity(request.envelope.len() + 1024);
        for chunk in request.envelope.as_bytes().chunks(BLOCK) {
            let mut data = chunk.to_vec();
            let token = self.security.seal(&mut data)?;
            for part in [&data, &token] {
                let len = u16::try_from(part.len())
                    .map_err(|_| Error::SignIn("an encrypted block is too large".into()))?;
                sealed.extend(len.to_le_bytes());
            }
            sealed.extend(data);
            sealed.extend(token);
        }
        self.write(&dime::frame(options, &sealed)?)
    }

    fn is_ready(&self) -> bool {
        self.is_ready
    }

    fn reply(&mut self) -> Result<Body<'_>> {
        let message = MessageReader::new(&mut self.stream, &mut self.is_ready)?;
        let encoding = Encoding::from_content_type(message.kind())?;
        let body = Decrypt {
            inner: message,
            security: &mut self.security,
            data: vec![],
            pos: 0,
        };
        Ok(Body::decode(encoding, body))
    }
}

/// Decrypts one block at a time.
struct Decrypt<'a, R> {
    inner: R,
    security: &'a mut dyn Security,
    data: Vec<u8>,
    pos: usize,
}

impl<R: Read> Read for Decrypt<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos == self.data.len() {
            let mut header = [0; 4];
            if self.inner.read(&mut header[..1])? == 0 {
                return Ok(0);
            }
            self.inner.read_exact(&mut header[1..])?;
            let len = |at: usize| usize::from(u16::from_le_bytes([header[at], header[at + 1]]));
            let mut data = vec![0; len(0)];
            let mut token = vec![0; len(2)];
            self.inner.read_exact(&mut data)?;
            self.inner.read_exact(&mut token)?;
            self.security.open(&mut data, &mut token)?;
            (self.data, self.pos) = (data, 0);
        }
        let n = (&self.data[self.pos..]).read(buf)?;
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Value,
        reply::Reply,
        soap::{Context, Session},
    };
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };

    /// Finishes after two steps and "encrypts" by flipping bits.
    struct Fake {
        steps: usize,
        encrypted: bool,
    }

    impl Security for Fake {
        fn step(&mut self, server: &[u8]) -> Result<(Vec<u8>, bool)> {
            self.steps += 1;
            match self.steps {
                1 => Ok((b"hello".to_vec(), false)),
                _ => {
                    assert_eq!(server, b"challenge");
                    Ok((b"answer".to_vec(), true))
                }
            }
        }

        fn is_encrypted(&self) -> bool {
            self.encrypted
        }

        fn seal(&mut self, data: &mut Vec<u8>) -> Result<Vec<u8>> {
            flip(data);
            Ok(b"tag".to_vec())
        }

        fn open(&mut self, data: &mut Vec<u8>, token: &mut [u8]) -> Result<()> {
            if token != b"tag" {
                return Err(Error::Protocol("bad tag".into()));
            }
            flip(data);
            Ok(())
        }
    }

    fn flip(data: &mut [u8]) {
        data.iter_mut().for_each(|b| *b ^= 0x55);
    }

    /// Hands over the next canned reply after each write, and keeps what was written.
    struct Wire {
        replies: VecDeque<Vec<u8>>,
        incoming: VecDeque<u8>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.incoming.read(buf)
        }
    }

    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.sent.lock().unwrap().push(buf.to_vec());
            self.incoming
                .extend(self.replies.pop_front().unwrap_or_default());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn handshake(token: &str) -> Vec<u8> {
        let token = BASE64_STANDARD.encode(token);
        let reply = format!("<E><SspiHandshake>{token}</SspiHandshake></E>");
        dime::frame(0, reply.as_bytes()).unwrap()
    }

    fn sealed(text: &str, block: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in text.as_bytes().chunks(block) {
            let mut data = chunk.to_vec();
            flip(&mut data);
            out.extend((data.len() as u16).to_le_bytes());
            out.extend(3_u16.to_le_bytes());
            out.extend(data);
            out.extend(b"tag");
        }
        dime::frame(1, &out).unwrap()
    }

    type Sent = Arc<Mutex<Vec<Vec<u8>>>>;

    fn sign_in(replies: Vec<Vec<u8>>, encrypted: bool) -> Result<(TcpTransport<Wire, Fake>, Sent)> {
        sign_in_with_redaction(replies, encrypted, false)
    }

    fn sign_in_with_redaction(
        replies: Vec<Vec<u8>>,
        encrypted: bool,
        redact: bool,
    ) -> Result<(TcpTransport<Wire, Fake>, Sent)> {
        let sent = Sent::default();
        let wire = Wire {
            replies: replies.into(),
            incoming: VecDeque::new(),
            sent: sent.clone(),
        };
        let fake = Fake {
            steps: 0,
            encrypted,
        };
        Ok((TcpTransport::sign_in(wire, fake, redact)?, sent))
    }

    fn request(text: &str) -> Request {
        let context = Context {
            catalog: None,
            options: ConnectOptions::default(),
            act_as: false,
        };
        context.statement(Session::Use("S"), text)
    }

    fn exchange(transport: &mut dyn Transport, text: &str) -> Result<Reply> {
        transport.send(&request(text))?;
        Reply::read(transport.reply()?, false)
    }

    const REPLY: &str = "<Envelope><Body><ExecuteResponse><return><root><schema>\
        <complexType name=\"row\"><element name=\"n\" type=\"long\"/></complexType></schema>\
        <row><n>1</n></row><row><n>2</n></row></root></return></ExecuteResponse></Body></Envelope>";

    #[test]
    fn actual_reply_type_wins_without_resending() {
        let replies = vec![handshake("challenge"), handshake(""), sealed(REPLY, 9)];
        let (mut tcp, sent) = sign_in(replies, true).unwrap();
        let mut req = request("q");
        req.encoding = Encoding::SxXpress;
        tcp.send(&req).unwrap();
        let reply = Reply::read(tcp.reply().unwrap(), false).unwrap();
        assert_eq!(reply.rowsets[0].rows.len(), 2);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2][12], 0x19);
        for kind in [b"bad/type", b"fake/sxx"] {
            let mut wrong = sealed(REPLY, 9);
            wrong[16..24].copy_from_slice(kind);
            let (mut tcp, _) =
                sign_in(vec![handshake("challenge"), handshake(""), wrong], true).unwrap();
            tcp.send(&req).unwrap();
            assert!(matches!(tcp.reply(), Err(Error::Protocol(_))));
        }
    }

    #[test]
    fn requests_and_replies_span_blocks() {
        let replies = vec![
            handshake("challenge"),
            handshake(""),
            sealed(REPLY, 7),
            sealed(REPLY, 1000),
        ];
        let (mut transport, sent) = sign_in(replies, true).unwrap();
        for text in ["x".repeat(2 * BLOCK), "short".into()] {
            let reply = exchange(&mut transport, &text).unwrap();
            assert_eq!(
                reply.rowsets[0].rows,
                [[Value::Integer(1)], [Value::Integer(2)]]
            );
        }
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 4);
        let text = String::from_utf8_lossy(&sent[1]);
        assert!(text.contains(&BASE64_STANDARD.encode("answer")));

        let mut finished = false;
        let mut wire = &sent[2][..];
        let mut opened = String::new();
        Decrypt {
            inner: MessageReader::new(&mut wire, &mut finished).unwrap(),
            security: &mut Fake {
                steps: 0,
                encrypted: true,
            },
            data: vec![],
            pos: 0,
        }
        .read_to_string(&mut opened)
        .unwrap();
        assert_eq!(opened, request(&"x".repeat(2 * BLOCK)).envelope);
    }

    #[test]
    fn a_half_read_reply_makes_the_transport_unusable() {
        let replies = vec![
            handshake("challenge"),
            handshake(""),
            sealed(REPLY, 40),
            sealed(REPLY, 40),
        ];
        let (mut transport, _) = sign_in(replies, true).unwrap();
        exchange(&mut transport, "whole").unwrap();
        assert!(transport.is_ready());
        transport.send(&request("first")).unwrap();
        let Body::Text(mut body) = transport.reply().unwrap() else {
            panic!()
        };
        body.read_exact(&mut [0; 100]).unwrap();
        drop(body);
        assert!(!transport.is_ready());
        assert!(transport.send(&request("second")).is_err());
    }

    #[test]
    fn a_damaged_block_is_an_error() {
        let mut damaged = sealed(REPLY, 1000);
        let tag = damaged.windows(3).position(|w| w == b"tag").unwrap();
        damaged[tag] ^= 1;
        let replies = vec![handshake("challenge"), handshake(""), damaged];
        let (mut transport, _) = sign_in(replies, true).unwrap();
        let result = exchange(&mut transport, "q");
        assert!(matches!(result, Err(Error::Protocol(why)) if why == "bad tag"));
    }

    #[test]
    fn view_as_withholds_the_windows_user_in_sign_in_faults() {
        let refusal = "<Envelope><Body><Fault><faultcode>X.0x1</faultcode>\
            <faultstring>caller@example.invalid refused</faultstring></Fault></Body></Envelope>";
        let refusal = dime::frame(0, refusal.as_bytes()).unwrap();
        for redact in [true, false] {
            let replies = vec![handshake("challenge"), refusal.clone()];
            let error = sign_in_with_redaction(replies, true, redact).err().unwrap();
            assert_eq!(
                format!("{error} {error:?}").contains("caller@example.invalid"),
                !redact
            );
            assert!(matches!(error, Error::Server(e) if e.primary().unwrap().code == Some(1)));
        }
    }

    #[test]
    fn sign_in_failures() {
        let error = |replies, encrypted| sign_in(replies, encrypted).err().unwrap();
        let all = || vec![handshake("challenge"), handshake("")];
        assert!(
            matches!(error(all(), false), Error::SignIn(_)),
            "clear text"
        );
        assert!(
            matches!(error(vec![handshake("")], true), Error::SignIn(_)),
            "stopped early"
        );
        let refusal =
            "<Envelope><Body><Fault><faultstring>no</faultstring></Fault></Body></Envelope>";
        let refusal = dime::frame(0, refusal.as_bytes()).unwrap();
        assert!(matches!(error(vec![refusal], true), Error::Server(_)));
        assert!(matches!(error(vec![], true), Error::Io(_)), "hung up");
    }
}
