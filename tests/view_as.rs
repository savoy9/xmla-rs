//! Only for the synthetic Desktop fixture described in the README, never a shared model.

#![cfg(windows)]

use xmla_rs::{ConnectOptions, Connection, DiscoverRequest, Encoding, Error, Result, Value};

fn open(options: &ConnectOptions) -> Result<Connection> {
    let port = std::env::var("XMLA_RS_VIEW_AS_PORT")
        .expect("fixture port")
        .parse()
        .unwrap();
    Connection::desktop(port, options)
}

fn ids(connection: &mut Connection) -> Result<Vec<i64>> {
    let result = connection.query("EVALUATE VALUES(Orders[Id]) ORDER BY Orders[Id]")?;
    Ok(result.rowsets[0]
        .rows
        .iter()
        .map(|row| match row[..] {
            [Value::Integer(id)] => id,
            _ => panic!("expected one integer"),
        })
        .collect())
}

#[test]
#[ignore = "requires the synthetic View As model"]
fn role_filters_and_object_permissions() -> Result<()> {
    for encoding in [Encoding::Xpress, Encoding::SxXpress] {
        check_roles(ConnectOptions::default().encoding(encoding))?;
    }
    Ok(())
}

fn check_roles(options: ConnectOptions) -> Result<()> {
    let mut admin = open(&options)?;
    assert_eq!(ids(&mut admin)?, [1, 2, 3, 4]);
    for (roles, expected) in [
        (vec!["Odd"], vec![1, 3]),
        (vec!["Two"], vec![2]),
        (vec!["Two", "Odd"], vec![1, 2, 3]),
    ] {
        let mut restricted = open(&options.clone().roles(roles))?;
        assert_eq!(ids(&mut restricted)?, expected);
        restricted.close()?;
    }
    let mut limited = open(&options.roles(["Limited"]))?;
    assert!(matches!(
        limited.query("EVALUATE Vault"),
        Err(Error::Server(_))
    ));
    assert_eq!(
        admin.query("EVALUATE Vault")?.rowsets[0].rows,
        [[Value::Integer(42)]]
    );
    limited.close()?;
    admin.close()
}

#[test]
#[ignore = "requires the synthetic View As model"]
fn dynamic_role_survives_transport_and_session_replacement() -> Result<()> {
    for encoding in [Encoding::Xpress, Encoding::SxXpress] {
        check_dynamic_role(encoding)?;
    }
    Ok(())
}

fn check_dynamic_role(encoding: Encoding) -> Result<()> {
    let user = "viewer@example.invalid";
    let options = ConnectOptions::default()
        .encoding(encoding)
        .roles(["Mine"])
        .effective_user(user);
    for _ in 0..2 {
        let mut connection = open(&options)?;
        for _ in 0..2 {
            assert_eq!(ids(&mut connection)?, [1, 3]);
            let result = connection.query("EVALUATE { USERPRINCIPALNAME() }")?;
            assert!(result.rowsets[0].rows == [[Value::Text(user.into())]]);
            // An unread reply forces a new TCP connection for the next request.
            drop(connection.query_stream("EVALUATE GENERATESERIES(1, 100000)")?);
        }
        for name in [
            "TMSCHEMA_TABLES",
            "TMSCHEMA_COLUMNS",
            "TMSCHEMA_ROLES",
            "TMSCHEMA_MEASURES",
        ] {
            assert!(
                matches!(
                    connection
                        .discover_stream(&DiscoverRequest::new(name))?
                        .next(),
                    Some(Err(Error::Server(_)))
                ),
                "{name}"
            );
        }
        connection.close()?;
    }
    let mut union = open(&options.clone().roles(["Mine", "Two"]))?;
    assert_eq!(ids(&mut union)?, [1, 2, 3]);
    union.close()?;
    let mut other = open(&options.effective_user("a&b@example.invalid"))?;
    assert!(ids(&mut other)?.is_empty());
    other.close()
}

#[test]
#[ignore = "requires the synthetic View As model"]
fn invalid_roles_do_not_return_a_connection() {
    for encoding in [Encoding::Xpress, Encoding::SxXpress] {
        check_invalid_roles(ConnectOptions::default().encoding(encoding));
    }
}

fn check_invalid_roles(options: ConnectOptions) {
    assert!(matches!(
        open(&options.clone().roles(["Missing"])),
        Err(Error::Server(_))
    ));
    assert!(matches!(
        open(&options.clone().roles(["Odd", "Missing"])),
        Err(Error::SignIn(_))
    ));
    let result = open(
        &options
            .roles(["Missing"])
            .effective_user("viewer@example.invalid"),
    );
    assert!(matches!(result, Err(Error::Server(_))));
}

#[test]
fn desktop_will_not_simulate_a_user_without_roles() {
    let options = ConnectOptions::default().effective_user("viewer@example.invalid");
    assert!(
        matches!(Connection::desktop(0, &options), Err(Error::InvalidInput(why)) if why.contains("at least one role"))
    );
}
