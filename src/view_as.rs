//! Session identity as reported by XMLA, without running a query against the model.

use crate::{Connection, DiscoverRequest, Error, Result, Rowset};
use std::fmt;

#[derive(Clone, Default)]
pub(crate) struct ViewAs {
    pub(crate) roles: Option<Vec<String>>,
    pub(crate) user: Option<String>,
}

impl fmt::Debug for ViewAs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ViewAs(..)")
    }
}

impl ViewAs {
    pub(crate) fn enabled(&self) -> bool {
        self.user.is_some() || self.roles.is_some()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        // Both the Roles property and the catalog's answer use commas without quoting.
        let invalid = |s: &str| {
            s.is_empty()
                || s.trim() != s
                || s.contains([',', '\u{fffe}', '\u{ffff}'])
                || s.chars().any(char::is_control)
        };
        if let Some(roles) = &self.roles
            && (roles.is_empty()
                || roles
                    .iter()
                    .any(|s| invalid(s) || s == "*" || s.eq_ignore_ascii_case("ActAsUsers")))
        {
            return Err(Error::InvalidInput(
                "expected one or more individual role names".into(),
            ));
        }
        if self.user.as_deref().is_some_and(invalid) {
            return Err(Error::InvalidInput("invalid effective user name".into()));
        }
        Ok(())
    }

    pub(crate) fn verify(&self, connection: &mut Connection, catalog: &str) -> Result<()> {
        let properties = connection.discover(
            &DiscoverRequest::new("DISCOVER_PROPERTIES").restrict("PropertyName", "UserName"),
        )?;
        let user = properties.single_text("Value").filter(|s| !s.is_empty());
        if properties.single_text("PropertyName") != Some("UserName")
            || user.is_none()
            || (self.user.is_some() && self.user.as_deref() != user)
        {
            return Err(Error::SignIn(
                "the engine did not confirm the requested user".into(),
            ));
        }
        if let Some(roles) = &self.roles {
            // DISCOVER_PROPERTIES.Roles echoes the request, including unknown roles.
            // DBSCHEMA_CATALOGS instead lists the roles the engine actually applied.
            let request =
                DiscoverRequest::new("DBSCHEMA_CATALOGS").restrict("CATALOG_NAME", catalog);
            let catalogs = connection.discover(&request)?;
            let mut actual = catalogs.single_text("ROLES");
            // ActAs and dynamic security can append the session user. Counting that
            // suffix as a role could hide the engine dropping an unknown role.
            if let Some(list) = actual
                && list.rsplit(',').next() == user
            {
                if same_roles(roles, list) {
                    return Err(Error::SignIn(
                        "ambiguous catalog roles: the last name matches the session user".into(),
                    ));
                }
                actual = list.rsplit_once(',').map(|(names, _)| names);
            }
            if catalogs.single_text("CATALOG_NAME") != Some(catalog)
                || !actual.is_some_and(|list| same_roles(roles, list))
            {
                return Err(Error::SignIn(
                    "the engine did not confirm the requested roles".into(),
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn desktop_catalog(rowsets: &[Rowset]) -> Result<String> {
    if let [catalogs] = rowsets
        && let Some(name) = catalogs.single_text("CATALOG_NAME")
        && !name.is_empty()
    {
        return Ok(name.to_owned());
    }
    Err(Error::SignIn("expected exactly one Desktop catalog".into()))
}

fn same_roles(roles: &[String], list: &str) -> bool {
    let mut expected: Vec<_> = roles.iter().map(String::as_str).collect();
    let mut actual: Vec<_> = list.split(',').collect();
    expected.sort_unstable();
    actual.sort_unstable();
    actual == expected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ConnectOptions,
        retry::Retrier,
        soap::Request,
        transport::{Body, Route, Transport},
    };
    use std::sync::Arc;

    #[derive(Clone)]
    struct Catalog {
        roles: &'static str,
        reply: String,
    }

    impl Route for Catalog {
        fn open(&self) -> Result<Box<dyn Transport>> {
            Ok(Box::new(self.clone()))
        }
    }

    impl Transport for Catalog {
        fn send(&mut self, request: &Request) -> Result<()> {
            let response = if request.envelope.contains("DISCOVER_PROPERTIES") {
                r#"<DiscoverResponse><return><root><schema><complexType name="row">
                <element name="PropertyName" type="string"/><element name="Value" type="string"/>
                </complexType></schema><row><PropertyName>UserName</PropertyName>
                <Value>caller@example.invalid</Value></row></root></return></DiscoverResponse>"#
                    .to_owned()
            } else if request.envelope.contains("DBSCHEMA_CATALOGS") {
                format!(
                    r#"<DiscoverResponse><return><root><schema><complexType name="row">
                <element name="CATALOG_NAME" type="string"/><element name="ROLES" type="string"/>
                </complexType></schema><row><CATALOG_NAME>Model</CATALOG_NAME>
                <ROLES>{}</ROLES></row></root></return></DiscoverResponse>"#,
                    self.roles
                )
            } else {
                "<ExecuteResponse><return><root/></return></ExecuteResponse>".to_owned()
            };
            self.reply = format!(
                r#"<Envelope><Header><Session SessionId="S"/></Header><Body>{response}</Body></Envelope>"#
            );
            Ok(())
        }

        fn reply(&mut self) -> Result<Body<'_>> {
            Ok(self.reply.as_bytes().into())
        }
    }

    #[test]
    fn a_username_suffix_alone_cannot_confirm_a_same_named_role() {
        let connect = |roles, options: &ConnectOptions| {
            let route = Arc::new(Catalog {
                roles,
                reply: String::new(),
            });
            Connection::open(route, Some("Model".into()), options, Retrier::new(options))
        };
        assert!(matches!(
            connect("caller@example.invalid", &ConnectOptions::default().roles(["caller@example.invalid"])),
            Err(Error::SignIn(why)) if why.contains("ambiguous")
        ));
        let options = ConnectOptions::default().roles(["Limited", "caller@example.invalid"]);
        assert!(matches!(
            connect("Limited,caller@example.invalid", &options),
            Err(Error::SignIn(why)) if why.contains("ambiguous")
        ));
        connect(
            "Limited,caller@example.invalid,caller@example.invalid",
            &options,
        )
        .unwrap();
        connect("caller@example.invalid,Limited", &options).unwrap();
    }
}
