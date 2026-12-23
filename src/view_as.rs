//! Session identity as reported by XMLA, without running a query against the model.

use crate::{Connection, DiscoverRequest, Error, Result, Rowset, Value};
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
        let user = text(&properties, "Value").filter(|s| !s.is_empty());
        if text(&properties, "PropertyName") != Some("UserName")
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
            // Desktop ActAs and dynamic roles on the service append the user.
            // Only remove a suffix confirmed independently by the session.
            let actual = text(&catalogs, "ROLES").map(|list| match list.rsplit_once(',') {
                Some((names, suffix)) if Some(suffix) == user => names,
                _ => list,
            });
            if text(&catalogs, "CATALOG_NAME") != Some(catalog)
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
        && let Some(name) = text(catalogs, "CATALOG_NAME")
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

fn text<'a>(result: &'a Rowset, column: &str) -> Option<&'a str> {
    let [row] = result.rows.as_slice() else {
        return None;
    };
    match row.get(result.column_index(column)?)? {
        Value::Text(s) => Some(s),
        _ => None,
    }
}
