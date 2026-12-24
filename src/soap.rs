//! Request envelopes.

use crate::{ConnectOptions, DiscoverRequest, Encoding, Error, Result};
use std::fmt::Write as _;

pub(crate) const XMLA: &str = "urn:schemas-microsoft-com:xml-analysis";
pub(crate) const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
pub(crate) const ENGINE: &str = "http://schemas.microsoft.com/analysisservices/2003/engine";

/// The two XMLA methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Discover,
    Execute,
}

impl Method {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Discover => "Discover",
            Self::Execute => "Execute",
        }
    }
}

/// What the session header asks for.
#[derive(Clone, Copy)]
pub(crate) enum Session<'a> {
    Stateless,
    Begin,
    Use(&'a str),
    End(&'a str),
}

/// A request ready for any transport.
pub(crate) struct Request {
    pub(crate) method: Method,
    pub(crate) encoding: Encoding,
    pub(crate) envelope: String,
    pub(crate) impersonated: bool,
}

/// The settings every request on a connection repeats.
#[derive(Clone, Debug)]
pub(crate) struct Context {
    pub(crate) catalog: Option<String>,
    pub(crate) options: ConnectOptions,
    pub(crate) act_as: bool,
}

impl Context {
    pub(crate) fn begin(&self) -> Result<Request> {
        let identity = &self.options.view_as;
        if !self.act_as {
            return Ok(self.statement(Session::Begin, ""));
        }
        // Desktop's undocumented View As command takes a second XML document as text.
        // RestrictRoles alone does not filter rows: the session also needs Roles.
        let (Some(user), Some(catalog), Some(roles)) =
            (&identity.user, &self.catalog, &identity.roles)
        else {
            return Err(Error::InvalidInput("incomplete Desktop identity".into()));
        };
        let info = format!(
            "<Properties><UserName>{}</UserName><BypassAuthorization>true</BypassAuthorization>\
             <RestrictCatalog>{}</RestrictCatalog><RestrictRoles>{}</RestrictRoles></Properties>",
            escape(user),
            escape(catalog),
            escape(&roles.join(","))
        );
        let command = format!(
            "<ExtAuth xmlns=\"{ENGINE}\"><AuthenticationScheme>ActAs</AuthenticationScheme>\
             <ExtAuthInfo>{}</ExtAuthInfo></ExtAuth>",
            escape(&info)
        );
        Ok(self.execute(Session::Begin, &command))
    }

    pub(crate) fn statement(&self, session: Session<'_>, text: &str) -> Request {
        self.statement_with_activity(session, text, None)
    }

    pub(crate) fn statement_with_activity(
        &self,
        session: Session<'_>,
        text: &str,
        activity: Option<&str>,
    ) -> Request {
        self.execute_with_activity(
            session,
            &format!("<Statement>{}</Statement>", escape(text)),
            activity,
        )
    }

    /// Cancels whatever the session is running.
    pub(crate) fn cancel(&self, session: &str) -> Request {
        self.execute(
            Session::Use(session),
            &format!("<Cancel xmlns=\"{ENGINE}\"/>"),
        )
    }

    pub(crate) fn execute(&self, session: Session<'_>, command: &str) -> Request {
        self.execute_with_activity(session, command, None)
    }

    fn execute_with_activity(
        &self,
        session: Session<'_>,
        command: &str,
        activity: Option<&str>,
    ) -> Request {
        let properties = self.properties(session, activity);
        self.request(
            Method::Execute,
            session,
            &format!(
                "<Execute xmlns=\"{XMLA}\"><Command>{command}</Command>{properties}</Execute>"
            ),
        )
    }

    pub(crate) fn discover(
        &self,
        session: Session<'_>,
        request: &DiscoverRequest,
    ) -> Result<Request> {
        let mut restrictions = String::new();
        for (name, value) in &request.restrictions {
            if !is_plain_name(name) {
                return Err(Error::InvalidInput(format!(
                    "bad restriction name {name:?}"
                )));
            }
            let _ = write!(restrictions, "<{name}>{}</{name}>", escape(value));
        }
        let properties = self.properties(session, None);
        Ok(self.request(
            Method::Discover,
            session,
            &format!(
                "<Discover xmlns=\"{XMLA}\"><RequestType>{}</RequestType><Restrictions>\
                 <RestrictionList>{restrictions}</RestrictionList></Restrictions>{properties}\
                 </Discover>",
                escape(&request.request_type)
            ),
        ))
    }

    fn request(&self, method: Method, session: Session<'_>, body: &str) -> Request {
        let session = match session {
            Session::Stateless => String::new(),
            Session::Begin => {
                format!("<BeginSession xmlns=\"{XMLA}\" mustUnderstand=\"1\"/>")
            }
            Session::Use(id) => session_tag("Session", id),
            Session::End(id) => session_tag("EndSession", id),
        };
        let encoding = self.options.encoding;
        let caps = match encoding {
            Encoding::Plain => "",
            Encoding::Xpress => "<Capability>xpress</Capability>",
            Encoding::Sx => "<Capability>sx</Capability>",
            Encoding::SxXpress => "<Capability>sx</Capability><Capability>xpress</Capability>",
        };
        let capabilities = if caps.is_empty() {
            String::new()
        } else {
            format!("<ProtocolCapabilities xmlns=\"{ENGINE}\">{caps}</ProtocolCapabilities>")
        };
        let envelope = format!(
            "<Envelope xmlns=\"{SOAP}\"><Header>{session}{capabilities}</Header>\
             <Body>{body}</Body></Envelope>"
        );
        Request {
            method,
            encoding,
            envelope,
            impersonated: self.options.view_as.enabled(),
        }
    }

    fn properties(&self, session: Session<'_>, activity: Option<&str>) -> String {
        let mut list = String::new();
        let mut add = |name: &str, value: &str| {
            let _ = write!(list, "<{name}>{}</{name}>", escape(value));
        };
        if let Some(catalog) = &self.catalog {
            add("Catalog", catalog);
        }
        if matches!(session, Session::Begin)
            && let Some(roles) = &self.options.view_as.roles
        {
            add("Roles", &roles.join(","));
        }
        // Unlike Roles, the service needs this on every request to find the session.
        if !self.act_as
            && let Some(user) = &self.options.view_as.user
        {
            add("EffectiveUserName", user);
        }
        if let Some(name) = &self.options.application_name {
            add("SspropInitAppName", name);
        }
        if let Some(id) = activity {
            add("DbpropMsmdActivityID", id);
            // Desktop replaces both IDs unless the request ID is supplied too.
            if self.catalog.is_none() {
                add("DbpropMsmdRequestID", id);
            }
        }
        add("Timeout", &self.options.timeout_seconds().to_string());
        add("Format", "Tabular");
        add("Content", "SchemaData");
        format!("<Properties><PropertyList>{list}</PropertyList></Properties>")
    }
}

fn session_tag(name: &str, id: &str) -> String {
    format!(
        "<{name} xmlns=\"{XMLA}\" SessionId=\"{}\" mustUnderstand=\"1\"/>",
        escape(id)
    )
}

fn is_plain_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Escapes text for an element or a quoted attribute. A carriage return needs a reference, because
/// XML readers turn a literal one into a line feed.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::events::Event;
    use std::time::Duration;

    fn context() -> Context {
        let options = ConnectOptions::default()
            .timeout(Duration::from_millis(1500))
            .application_name("a & b");
        Context {
            catalog: Some("Sales <1>".into()),
            options,
            act_as: false,
        }
    }

    /// Checks that the envelope is well formed and returns the text of an element.
    fn text_of(request: &Request, element: &str) -> Option<String> {
        let mut xml = quick_xml::Reader::from_str(&request.envelope);
        let (mut found, mut inside) = (None, false);
        loop {
            match xml.read_event().expect("well-formed XML") {
                Event::Start(e) if e.local_name().as_ref() == element => {
                    (found, inside) = (Some(String::new()), true);
                }
                Event::End(_) => inside = false,
                Event::Text(t) if inside => found.as_mut()?.push_str(&t.xml10_content()),
                Event::GeneralRef(r) if inside => {
                    let text = quick_xml::escape::unescape(&format!("&{};", &*r))
                        .expect("a known reference")
                        .into_owned();
                    found.as_mut()?.push_str(&text);
                }
                Event::Eof => return found,
                _ => {}
            }
        }
    }

    #[test]
    fn query_text_survives() {
        let dax = "EVALUATE\r\n\tROW(\"a<b\", \"]]> &amp; é😀\")\n";
        let request = context().statement(Session::Use("id\"1"), dax);
        assert_eq!(text_of(&request, "Statement").as_deref(), Some(dax));
        assert_eq!(text_of(&request, "Catalog").as_deref(), Some("Sales <1>"));
        assert_eq!(
            text_of(&request, "SspropInitAppName").as_deref(),
            Some("a & b")
        );
        assert_eq!(
            text_of(&request, "Timeout").as_deref(),
            Some("2"),
            "rounds up"
        );
        assert!(request.envelope.contains("SessionId=\"id&quot;1\""));
    }

    #[test]
    fn restrictions_cannot_inject_xml() {
        let ask = |name: &str, value: &str| {
            let request = DiscoverRequest::new("A&B").restrict(name, value);
            context().discover(Session::Use("s"), &request)
        };
        let request = ask("TableID", "</TableID><x>").unwrap();
        assert_eq!(text_of(&request, "RequestType").as_deref(), Some("A&B"));
        assert_eq!(
            text_of(&request, "TableID").as_deref(),
            Some("</TableID><x>")
        );
        for name in ["", "a b", "a><b", "1a"] {
            assert!(
                matches!(ask(name, "1"), Err(Error::InvalidInput(_))),
                "{name:?}"
            );
        }
    }
}
