//! Hand-written replies in the shapes the engines use.

mod sx_regressions;

use super::*;
use crate::ServerError;

#[cfg(feature = "arrow")]
mod arrow;

fn sx_sample(discover: bool, schema: &str, value: &[u8]) -> Vec<u8> {
    fn text(data: &mut Vec<u8>, token: u8, s: &str) {
        data.extend([token, s.encode_utf16().count() as u8]);
        data.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
    }
    let mut data = vec![0xdf, 0xff, 1, 0xb0, 4];
    for value in [
        crate::soap::SOAP,
        crate::soap::XMLA,
        "urn:schemas-microsoft-com:xml-analysis:rowset",
        "http://www.w3.org/2001/XMLSchema",
        "xsd",
    ] {
        text(&mut data, 0xf0, value);
    }
    for (i, name) in [
        "Envelope",
        if discover {
            "DiscoverResponse"
        } else {
            "ExecuteResponse"
        },
        "root",
        "schema",
        "complexType",
        "element",
        "name",
        "type",
        "row",
        "n",
        "Body",
    ]
    .iter()
    .enumerate()
    {
        text(&mut data, 0xf0, name);
        let (ns, prefix) = match i {
            0 | 10 => (1, 0),
            1 => (2, 0),
            3..=5 => (4, 5),
            6 | 7 => (0, 0),
            _ => (3, 0),
        };
        data.extend([0xef, ns, prefix, i as u8 + 6]);
    }
    data.extend([
        0xf8, 1, 0xf8, 11, 0xf8, 2, 0xf8, 3, 0xf8, 4, 0xf8, 5, 0xf6, 7,
    ]);
    text(&mut data, 0x0e, "row");
    data.extend([0xf5, 0xf8, 6, 0xf6, 7]);
    text(&mut data, 0x0e, "n");
    if !schema.is_empty() {
        data.extend([0xf6, 8]);
        text(&mut data, 0x0e, &format!("xsd:{schema}"));
    }
    data.extend([0xf5, 0xf7, 0xf7, 0xf7, 0xf8, 9, 0xf8, 10]);
    data.extend(value);
    data.extend([0xf7; 6]);
    data
}

fn sx_read(bytes: &[u8]) -> Result<Reply> {
    Reply::read(crate::transport::Body::Binary(Box::new(bytes)), false)
}

#[test]
fn sx_uses_declared_type_and_preserves_unsigned_metadata() {
    let whole = sx_sample(false, "long", &[0x01, 0xff, 0xff]);
    assert_eq!(
        sx_read(&whole).unwrap().rowsets[0].rows[0],
        [Value::Integer(-1)]
    );
    let mut bytes = vec![0x8b];
    bytes.extend(u64::MAX.to_le_bytes());
    let metadata = sx_sample(true, "unsignedLong", &bytes);
    assert_eq!(
        sx_read(&metadata).unwrap().rowsets[0].rows[0],
        [Value::Decimal(u64::MAX.into())]
    );
    assert!(sx_read(&sx_sample(false, "long", &bytes)).is_err());
    assert!(sx_read(&sx_sample(true, "int", &bytes)).is_err());
    assert!(sx_read(&sx_sample(false, "long", &[4, 0, 0, 0, 0, 0, 0, 0, 0])).is_err());
    assert!(sx_read(&sx_sample(false, "byte", &[1, 0, 1])).is_err());
}

#[test]
fn sx_requires_the_whole_reply_and_rejects_damaged_values() {
    let data = sx_sample(false, "string", &[0x11, 2, 0x3d, 0xd8, 0, 0xde]);
    assert_eq!(
        sx_read(&data).unwrap().rowsets[0].rows[0],
        [text("\u{1f600}")]
    );
    for cut in 0..data.len() {
        assert!(sx_read(&data[..cut]).is_err(), "cut at {cut}");
    }
    for (schema, bytes) in [
        ("boolean", &[0x86, 2][..]),
        ("dateTime", &[0x12, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]),
        ("string", &[0x11, 1, 0, 0xd8]),
        ("string", &[0x11, 0xff, 0xff, 0xff, 0xff, 0xff]),
        ("string", &[0x11, 0x81, 0x80, 0x80, 4]),
        ("base64Binary", &[0x0c, 0x81, 0x80, 0x80, 8]),
        ("dateTime", &[0x12, 0, 0, 0, 0x80, 0, 0, 0, 0]),
        ("dateTime", &[0x12, 0xff, 0xff, 0xff, 0x7f, 0, 0, 0, 0]),
        ("decimal", &[4, 0, 0, 0, 0, 0, 0, 0, 0]),
        ("float", &[4, 1, 0, 0, 0, 0, 0, 0, 0]),
        ("bogus", &[0x11, 0]),
        ("string", &[0xea, 0]),
        ("string", &[0x00]),
        ("long", &[0x01, 1, 0, 0x01, 2, 0]),
    ] {
        assert!(sx_read(&sx_sample(false, schema, bytes)).is_err());
    }
    let mut broken = data.clone();
    broken[2] = 3;
    assert!(sx_read(&broken).is_err());
    let mut broken = data.clone();
    let first = broken.iter().position(|&b| b == 0xf8).unwrap();
    broken[first + 1] = 0;
    assert!(sx_read(&broken).is_err());
    let mut trailing = data;
    trailing.push(0xf7);
    assert!(sx_read(&trailing).is_err());
}

#[test]
fn sx_preserves_signed_limits_ticks_and_variant_types() {
    fn one(schema: &str, bytes: &[u8]) -> Value {
        sx_read(&sx_sample(false, schema, bytes))
            .unwrap()
            .rowsets
            .remove(0)
            .rows
            .remove(0)
            .remove(0)
    }
    for n in [i64::MIN, i64::MAX, 9_007_199_254_740_991_234] {
        let mut token = vec![8];
        token.extend(n.to_le_bytes());
        assert_eq!(one("long", &token), Value::Integer(n));
        token[0] = 5;
        let expected = Value::Decimal(rust_decimal::Decimal::from_i128_with_scale(n.into(), 4));
        assert_eq!(one("decimal", &token), expected);
        assert_eq!(one("", &token), expected);
    }
    for (days, ticks, expected) in [
        (-9_i32, 19440000_u32, "1899-12-23T18:00:00"),
        (-2, 6480000, "1899-12-30T06:00:00"),
        (0, 1, "1900-01-01T00:00:00.003333"),
        (0, 2, "1900-01-01T00:00:00.006667"),
        (2958463, 25919999, "9999-12-31T23:59:59.996667"),
    ] {
        let mut token = vec![0x12];
        token.extend(days.to_le_bytes());
        token.extend(ticks.to_le_bytes());
        assert_eq!(
            one("dateTime", &token),
            Value::DateTime(expected.parse().unwrap())
        );
    }
    let mut token = vec![4];
    token.extend((-0.0_f64).to_le_bytes());
    assert!(matches!(one("double",&token),Value::Double(x) if x.to_bits()==(-0.0_f64).to_bits()));
    assert_eq!(one("", &[0x86, 1]), Value::Boolean(true));
    assert_eq!(one("", &[0x11, 0]), text(""));
    assert_eq!(one("string", &[]), text(""));
    assert_eq!(one("long", &[7, 255]), Value::Integer(-1));
    assert_eq!(one("long", &[0x88, 255]), Value::Integer(255));
}

#[test]
fn sx_checks_expanded_names_and_depth() {
    let sample = sx_sample(false, "long", &[1, 1, 0]);
    for name in [[0xef, 1, 0, 6], [0xef, 4, 5, 9], [0xef, 3, 0, 15]] {
        let mut data = sample.clone();
        let at = data.windows(4).position(|s| s == name).unwrap();
        data[at + 1] = 2;
        assert!(matches!(sx_read(&data), Err(Error::Protocol(_))));
    }
    let mut data = sample.clone();
    let at = data
        .windows(4)
        .position(|s| s == [0xf8, 1, 0xf8, 11])
        .unwrap()
        + 2;
    // Bind the envelope's default namespace to a conflicting URI.
    let mut decl = vec![0xf0, 5];
    decl.extend("xmlns".encode_utf16().flat_map(u16::to_le_bytes));
    decl.extend([0xef, 0, 17, 0, 0xf6, 12, 0x11, 1, b'x', 0, 0xf5]);
    data.splice(at..at, decl);
    assert!(matches!(sx_read(&data), Err(Error::Protocol(_))));
    let mut data = sample;
    let at = data.windows(2).position(|s| s == [0xf8, 5]).unwrap();
    data.splice(at..at, [0xf8, 5].repeat(65));
    assert!(matches!(sx_read(&data), Err(Error::Protocol(_))));
}

fn stored_blocks(sample: &[u8]) -> Vec<u8> {
    let mut packed = Vec::new();
    for chunk in sample.chunks(7) {
        let size = (chunk.len() as u32).to_le_bytes();
        packed.extend(size);
        packed.extend(size);
        packed.extend(chunk);
    }
    packed
}

#[test]
fn sx_xpress_reads_across_block_boundaries() {
    let sample = sx_sample(false, "long", &[0x02, 42, 0, 0, 0]);
    let mut packed = stored_blocks(&sample);
    let encoding =
        crate::Encoding::from_content_type("Application/Sx+Xpress; charset=utf-8").unwrap();
    let read = |bytes: &[u8]| Reply::read(crate::transport::Body::decode(encoding, bytes), false);
    assert_eq!(
        read(&packed).unwrap().rowsets[0].rows,
        [[Value::Integer(42)]]
    );
    packed.pop();
    assert!(read(&packed).is_err());
}

#[test]
fn sx_discover_keeps_metadata_lexical_forms_and_embedded_xml() {
    let integer = [0x02, 42, 0, 0, 0];
    assert!(sx_read(&sx_sample(false, "string", &integer)).is_err());
    let property = sx_read(&sx_sample(true, "string", &integer)).unwrap();
    assert_eq!(property.rowsets[0].rows, [[text("42")]]);
    let literal = sx_read(&sx_sample(true, "int", &[0x11, 2, b'4', 0, b'2', 0])).unwrap();
    assert_eq!(literal.rowsets[0].rows, [[Value::Integer(42)]]);

    // A prefixed child with an implicit binding must still be standalone XML.
    let mut doc = vec![0xf8, 6, 0x11, 2, b'&', 0, b'\r', 0, 0xf7];
    let reply = sx_read(&sx_sample(true, "xmlDocument", &doc)).unwrap();
    assert_eq!(reply.rowsets[0].rows, [[Value::Xml(
        r#"<n xmlns="urn:schemas-microsoft-com:xml-analysis:rowset"><xsd:element xmlns:xsd="http://www.w3.org/2001/XMLSchema">&amp;&#13;</xsd:element></n>"#.into()
    )]]);
    doc[2] = 0xee;
    assert!(sx_read(&sx_sample(true, "xmlDocument", &doc)).is_err());
}

#[test]
#[ignore = "deterministic binary XML mutation fuzzing"]
fn sx_mutations() {
    // Some mutations are well-formed. They must still terminate without panicking.
    let mut seed = 0xb1_4d_58_4cu32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    for (schema, atom) in [
        ("dateTime", &[0x12, 0, 0, 0, 0, 1, 0, 0, 0][..]),
        ("string", &[0x11, 1, 65, 0]),
        ("", &[5, 0, 0, 0, 0, 0, 0, 0, 0]),
        ("unsignedLong", &[0x8b, 0, 0, 0, 0, 0, 0, 0, 0]),
    ] {
        let sample = sx_sample(schema == "unsignedLong", schema, atom);
        for _ in 0..25_000 {
            let mut data = sample.clone();
            for _ in 0..=next() % 4 {
                let i = next() % data.len();
                match next() % 4 {
                    0 => data[i] ^= 1 << (next() % 8),
                    1 => data[i] = next() as u8,
                    2 => {
                        data.remove(i);
                    }
                    _ => data.insert(i, next() as u8),
                }
            }
            let _ = sx_read(&data);
        }
    }
}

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
fn review_discover_requires_one_rowset_without_masking_faults() {
    for (content, count) in [
        (String::new(), 0),
        (number(1), 1),
        (format!("{}{}", number(1), number(2)), 2),
    ] {
        let xml = execute(&content).replace("ExecuteResponse", "DiscoverResponse");
        let mut stream = ResultStream::new(xml.as_bytes(), false).discover();
        let result = stream.by_ref().collect::<Result<Vec<_>>>();
        assert_eq!(result.is_ok(), count == 1);
        assert!(stream.next().is_none());
    }
    let xml = fault("");
    let mut stream = ResultStream::new(xml.as_bytes(), false).discover();
    assert!(matches!(stream.next(), Some(Err(Error::Server(_)))));
}

#[test]
fn review_float_rounds_before_widening() {
    let xml = execute(&root(
        &[
            r#"name="f" type="xsd:float""#,
            r#"name="v""#,
            r#"name="d" type="xsd:double""#,
        ],
        r#"<row><f>0.1</f><v xsi:type="xsd:float">0.1</v><d>0.1</d></row>"#,
    ));
    let mut atom = vec![3];
    atom.extend(0.1_f32.to_le_bytes());
    let binary = sx_read(&sx_sample(false, "float", &atom)).unwrap();
    let f = &binary.rowsets[0].rows[0][0];
    assert_eq!(
        only_rowset(&xml).rows[0],
        [f.clone(), f.clone(), Value::Double(0.1)]
    );
}

#[test]
fn review_xml_inherits_bindings_and_respects_shadowing() {
    let xml = execute(&root(
        &[r#"name="Doc" type="xmlDocument""#],
        r#"<row xmlns:q="urn:first"><Doc><q:x/><y/></Doc></row>
        <row xmlns:q="urn:second"><Doc xmlns:q="urn:local" xmlns=""><q:z/></Doc></row>"#,
    ));
    let rows = only_rowset(&xml).rows;
    let Value::Xml(a) = &rows[0][0] else { panic!() };
    let Value::Xml(b) = &rows[1][0] else { panic!() };
    assert!(a.contains(r#"xmlns:q="urn:first""#));
    assert!(a.contains(r#"xmlns="urn:schemas-microsoft-com:xml-analysis:rowset""#));
    assert_eq!(b.matches("xmlns:q=").count(), 1);
    assert!(b.contains(r#"xmlns:q="urn:local""#) && !b.contains("rowset"));
}

#[test]
fn review_requires_a_soap_response() {
    for inner in [
        "",
        "<Body/>",
        "<Body><Other/></Body>",
        "<Header><ExecuteResponse/></Header><Body/>",
        "<Body><Other><ExecuteResponse/></Other></Body>",
        "<Body><ExecuteResponse/></Body><Body/>",
    ] {
        assert!(
            matches!(
                read(&format!("<Envelope>{inner}</Envelope>")),
                Err(Error::Protocol(_))
            ),
            "{inner}"
        );
    }
}

#[test]
fn review_sx_between_cells_accepts_only_xml_whitespace() {
    for ch in [' ', '\t', '\r', '\n', 'x', '\u{a0}'] {
        let mut bytes = sx_sample(true, "long", &[1, 1, 0]);
        let at = bytes.len() - 5;
        bytes.splice(at..at, [0x11, 1, ch as u8, 0]);
        assert_eq!(
            sx_read(&bytes).is_ok(),
            matches!(ch, ' ' | '\t' | '\r' | '\n'),
            "{ch:?}"
        );
    }
}

#[test]
fn review_sx_xml_override_checks_namespace_and_declaration() {
    let sample = |schema, uri: &str| {
        let mut value = Vec::new();
        for s in [uri, "xsi"] {
            value.extend([0xf0, s.len() as u8]);
            value.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        }
        value.extend([0xef, 17, 18, 13, 0xf6, 12, 0x11, 11]);
        value.extend("xmlDocument".encode_utf16().flat_map(u16::to_le_bytes));
        value.extend([0xf5, 0xf8, 6, 0xf7]);
        sx_sample(true, schema, &value)
    };
    let xsi = "http://www.w3.org/2001/XMLSchema-instance";
    for schema in ["", "xmlDocument"] {
        let reply = sx_read(&sample(schema, xsi)).unwrap();
        assert!(
            matches!(&reply.rowsets[0].rows[0][0], Value::Xml(doc) if doc.contains("<xsd:element"))
        );
    }
    assert!(sx_read(&sample("long", xsi)).is_err());
    assert!(sx_read(&sample("", "urn:wrong")).is_err());
}

#[test]
fn review_nil_still_counts_as_a_cell_out_of_order() {
    let columns = [r#"name="a""#, r#"name="b""#];
    let rows = r#"<row><b xsi:nil="true"/><a/><b/></row>"#;
    assert!(matches!(
        read(&execute(&root(&columns, rows))),
        Err(Error::Protocol(_))
    ));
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
    let Value::Xml(doc) = &row[3] else { panic!() };
    assert!(doc.starts_with(r#"<p:Doc xmlns:p="urn:p" xmlns:q="urn:q""#));
    assert!(doc.ends_with(r#"><q:x y="1">&lt;</q:x><z></z></p:Doc>"#));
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
        reader.next(&mut Rows),
        Ok(Some(ReplyEvent::RowsetStart(_)))
    ));
    assert_eq!(
        reader.next(&mut Rows).unwrap(),
        Some(ReplyEvent::Row(vec![Value::Integer(1)]))
    );
    assert!(reader.next(&mut Rows).is_err());
}
