//! Hand-written replies in the shapes the engines use.

use super::*;
use crate::ServerError;

const SCHEMAS: &str = r#"xmlns:xsd="http://www.w3.org/2001/XMLSchema"
    xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
    xmlns:sql="urn:schemas-microsoft-com:xml-sql""#;

fn execute(content: &str) -> String {
    format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Header>
        <Session xmlns="urn:schemas-microsoft-com:xml-analysis" SessionId="S-1"/></soap:Header>
        <soap:Body><ExecuteResponse xmlns="urn:schemas-microsoft-com:xml-analysis"><return>
        {content}</return></ExecuteResponse></soap:Body></soap:Envelope>"#
    )
}

/// `columns` are the attributes of each column, or whole elements when they start with `<`.
fn root(columns: &[&str], rows: &str) -> String {
    let columns: String = columns
        .iter()
        .map(|c| {
            if c.starts_with('<') {
                (*c).to_owned()
            } else {
                format!("<xsd:element {c}/>")
            }
        })
        .collect();
    format!(
        r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:rowset" {SCHEMAS}><xsd:schema>
        <xsd:element name="root"><xsd:complexType><xsd:sequence><xsd:element name="row" type="row"/>
        </xsd:sequence></xsd:complexType></xsd:element>
        <xsd:complexType name="xmlDocument"><xsd:sequence><xsd:any/></xsd:sequence></xsd:complexType>
        <xsd:complexType name="row"><xsd:sequence>{columns}</xsd:sequence></xsd:complexType>
        </xsd:schema>{rows}</root>"#
    )
}

fn number(n: i64) -> String {
    root(
        &[r#"sql:field="[n]" name="C0" type="xsd:long""#],
        &format!("<row><C0>{n}</C0></row>"),
    )
}

fn fault(content: &str) -> String {
    format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body>
        <soap:Fault><faultcode>XMLAnalysisError.0xc10e0002</faultcode>
        <faultstring>Fault text</faultstring>{content}</soap:Fault></soap:Body></soap:Envelope>"#
    )
}

fn read(reply: &str) -> Result<Reply> {
    Reply::read(reply.as_bytes(), false)
}

fn server_error(reply: &str) -> ServerError {
    match read(reply) {
        Err(Error::Server(e)) => e,
        other => panic!("expected a server error, got {other:?}"),
    }
}

fn only_rowset(reply: &str) -> Rowset {
    let mut rowsets = read(reply).unwrap().rowsets;
    assert_eq!(rowsets.len(), 1);
    rowsets.remove(0)
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn typed_cells_blanks_and_order() {
    let rowset = only_rowset(&execute(&root(
        &[
            r#"sql:field="Sales[Amount]" name="Sales_x005B_Amount_x005D_" type="xsd:decimal""#,
            r#"sql:field="[t]" name="C1" type="xsd:string""#,
            r#"sql:field="[v]" name="C2""#,
        ],
        r#"<row><Sales_x005B_Amount_x005D_>1.5000</Sales_x005B_Amount_x005D_><C1/>
             <C2 xsi:type="xsd:long">7</C2></row>
           <row><C2 xsi:type="xsd:boolean">true</C2><C1>late</C1></row>
           <row/>
           <row><C1 xsi:nil="true"/></row>"#,
    )));
    let names: Vec<_> = rowset.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Sales[Amount]", "[t]", "[v]"]);
    assert_eq!(rowset.columns[2].data_type, ColumnType::Variant);
    let blank = || Value::Blank;
    assert_eq!(
        rowset.rows,
        [
            vec![
                Value::Decimal("1.5".parse().unwrap()),
                text(""),
                Value::Integer(7)
            ],
            vec![blank(), text("late"), Value::Boolean(true)],
            vec![blank(), blank(), blank()],
            vec![blank(), blank(), blank()],
        ]
    );
}

#[test]
fn text_is_kept_exactly() {
    let cell = "  a&lt;b&gt; &amp;amp; &quot;&apos;&#xD;\n\t&#x1F600;_x0041_<![CDATA[<c>]]> ";
    let rowset = only_rowset(&execute(&root(
        &[r#"name="t" type="xsd:string""#],
        &format!("<row><t>{cell}</t></row>"),
    )));
    assert_eq!(
        rowset.rows[0][0],
        text("  a<b> &amp; \"'\r\n\t\u{1f600}_x0041_<c> ")
    );
}

#[test]
fn several_results_and_none() {
    let several = format!(
        "<results>{}{}</results>",
        number(1),
        root(&[r#"name="x""#], "")
    );
    let reply = read(&execute(&several)).unwrap();
    assert_eq!(reply.rowsets.len(), 2);
    assert_eq!(reply.rowsets[1].columns.len(), 1);
    assert!(reply.rowsets[1].rows.is_empty());
    assert_eq!(reply.session_id.as_deref(), Some("S-1"));

    let empty = r#"<root xmlns="urn:schemas-microsoft-com:xml-analysis:empty"/>"#;
    assert_eq!(read(&execute(empty)).unwrap().rowsets, []);
}

#[test]
fn nested_tables_lists_and_xml() {
    let rowset = only_rowset(&execute(&root(
        &[
            r#"name="Name" type="xsd:string""#,
            r#"<xsd:element sql:field="Restrictions" name="Restrictions" minOccurs="0"
                maxOccurs="unbounded"><xsd:complexType><xsd:sequence>
                <xsd:element sql:field="Name" name="Name" type="xsd:string"/>
                <xsd:element sql:field="Size" name="Size" type="xsd:int"/>
                </xsd:sequence></xsd:complexType></xsd:element>"#,
            r#"name="Kind" type="xsd:string" minOccurs="0" maxOccurs="unbounded""#,
            r#"name="Doc" type="xmlDocument""#,
        ],
        r#"<row><Name>first</Name>
             <Restrictions><Name>r1</Name><Size>1</Size></Restrictions>
             <Restrictions><Name>r2</Name></Restrictions>
             <Kind>a</Kind><Kind>b</Kind>
             <p:Doc xmlns:p="urn:p" xmlns:q="urn:q"><q:x y="1">&lt;</q:x><z/></p:Doc></row>"#,
    )));
    let row = &rowset.rows[0];
    assert_eq!(row[0], text("first"));
    let Value::Table(restrictions) = &row[1] else {
        panic!("{:?}", row[1])
    };
    assert_eq!(restrictions.columns[1].name, "Size");
    assert_eq!(
        restrictions.rows,
        [[text("r1"), Value::Integer(1)], [text("r2"), Value::Blank]]
    );
    let Value::Table(kinds) = &row[2] else {
        panic!("{:?}", row[2])
    };
    assert_eq!(kinds.columns[0].name, "Kind");
    assert_eq!(kinds.rows, [[text("a")], [text("b")]]);
    let doc = r#"<Doc xmlns:p="urn:p" xmlns:q="urn:q"><q:x y="1">&lt;</q:x><z></z></Doc>"#;
    assert_eq!(row[3], Value::Xml(doc.into()));
}

#[test]
fn a_query_error_has_its_code_text_and_location() {
    let e = server_error(&fault(
        r#"<detail><Error ErrorCode="3241803821"
             Description="Query (2, 7) Failed to resolve name '&lt;ccon&gt;foo&lt;/ccon&gt;'.">
             <Location xmlns="http://schemas.microsoft.com/analysisservices/2003/engine">
             <Start><Line>2</Line><Column>7</Column></Start>
             <End><Line>3</Line><Column>9</Column></End>
             <LineOffset>4</LineOffset><TextLength>3</TextLength></Location></Error>
           <Error ErrorCode="-1055784777" Description="The main one"><x:isprimary
             xmlns:x="urn:x">true</x:isprimary></Error></detail>"#,
    ));
    let first = &e.messages[0];
    assert_eq!(first.text, "Query (2, 7) Failed to resolve name 'foo'.");
    assert_eq!(first.code, Some(3_241_803_821));
    let l = first.location.unwrap();
    assert_eq!(
        (l.start_line, l.start_column, l.end_line, l.end_column),
        (2, 7, 3, 9)
    );
    let primary = e.primary().unwrap();
    assert_eq!(primary.text, "The main one");
    assert_eq!(primary.code, Some(0xc112_00b7));
    assert_eq!(primary.location, None);
}

#[test]
fn a_fault_without_details_uses_its_own_text() {
    assert_eq!(
        server_error(&fault("")).to_string(),
        "Fault text (0xc10e0002)"
    );
}

#[test]
fn a_late_error_keeps_only_finished_results() {
    let failing = number(2).replace(
        "</root>",
        r#"<Exception xmlns="urn:schemas-microsoft-com:xml-analysis:exception"/><Messages>
           <Error ErrorCode="1" Description="boom"/></Messages></root>"#,
    );
    let e = server_error(&execute(&format!(
        "<results>{}{failing}</results>",
        number(1)
    )));
    assert_eq!(e.completed.len(), 1);
    assert_eq!(e.completed[0].rows, [[Value::Integer(1)]]);
    assert_eq!(e.primary().unwrap().text, "boom");
}

#[test]
fn a_late_error_ends_a_stream() {
    let failing = number(2).replace(
        "</root>",
        r#"<Messages><Warning WarningCode="5" Description="careful"/>
           <Error ErrorCode="1" Description="boom"/><Warning WarningCode="6" Description="late"/>
           </Messages></root>"#,
    );
    let reply = execute(&format!("<results>{}{failing}</results>", number(1)));
    let mut stream = ResultStream::new(reply.as_bytes(), false);
    let mut events = Vec::new();
    let error = loop {
        match stream.next().unwrap() {
            Ok(event) => events.push(event),
            Err(Error::Server(e)) => break e,
            Err(e) => panic!("{e}"),
        }
    };
    use ResultEvent::{Row, RowsetEnd, RowsetStart, Warning};
    assert!(
        matches!(
            &events[..],
            [
                RowsetStart(_),
                Row(_),
                RowsetEnd,
                RowsetStart(_),
                Row(_),
                Warning(_)
            ]
        ),
        "{events:?}"
    );
    let texts: Vec<_> = error.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["careful", "boom", "late"]);
    assert!(stream.next().is_none());
}

#[test]
fn warnings_do_not_fail_a_result() {
    let warned = number(1).replace(
        "</root>",
        r#"<Messages><Warning WarningCode="5" Description="careful"/></Messages></root>"#,
    );
    let reply = read(&execute(&warned)).unwrap();
    assert_eq!(reply.rowsets[0].rows.len(), 1);
    assert_eq!(reply.warnings[0].severity, Severity::Warning);
    assert_eq!(reply.warnings[0].code, Some(5));
}

#[test]
fn a_damaged_reply_is_never_mistaken_for_a_result() {
    let good = execute(&number(12345));
    for cut in 0..good.len() {
        assert!(read(&good[..cut]).is_err(), "cut at {cut}");
    }
    for bad in [
        good.replace("12345", "12x45"),
        good.replace("<C0>", "<C9>").replace("</C0>", "</C9>"),
        good.replace("</row>", "<C0>1</C0></row>"),
        "<html><body>Sign in</body></html>".to_owned(),
    ] {
        let e = read(&bad).unwrap_err();
        assert!(matches!(e, Error::Protocol(_)), "{e:?}");
        assert!(
            !e.to_string().contains("12x45"),
            "errors must not quote data"
        );
    }
}

#[test]
fn rows_are_available_before_the_reply_ends() {
    let reply = execute(&number(1));
    let arrived = &reply[..reply.find("</root>").unwrap()];
    let mut reader = ReplyReader::new(arrived.as_bytes());
    assert!(matches!(
        reader.next(),
        Ok(Some(ReplyEvent::RowsetStart(_)))
    ));
    assert_eq!(
        reader.next().unwrap(),
        Some(ReplyEvent::Row(vec![Value::Integer(1)]))
    );
    assert!(reader.next().is_err());
}
