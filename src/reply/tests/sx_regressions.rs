use super::*;

fn string(data: &mut Vec<u8>, token: u8, value: &str) {
    let mut len = value.encode_utf16().count();
    data.push(token);
    while len >= 128 {
        data.push(len as u8 | 0x80);
        len >>= 7;
    }
    data.push(len as u8);
    data.extend(value.encode_utf16().flat_map(u16::to_le_bytes));
}

// sx_sample has already defined 16 names and 11 QNames at the start of a cell.
#[test]
fn xml_cell_inherits_the_namespace_of_a_type_value() {
    let mut data = sx_sample(true, "", &[]);
    let cell = data.len() - 8;
    let mut attrs = Vec::new();
    for name in [
        "http://www.w3.org/2000/xmlns/",
        "xmlns:rs",
        "http://www.w3.org/2001/XMLSchema-instance",
        "xsi",
    ] {
        string(&mut attrs, 0xf0, name);
    }
    attrs.extend([0xef, 17, 18, 0, 0xef, 19, 20, 13, 0xf6, 12]);
    let rowset = "urn:schemas-microsoft-com:xml-analysis:rowset";
    string(&mut attrs, 0x11, rowset);
    attrs.extend([0xf5, 0xf8, 10, 0xf6, 13]);
    string(&mut attrs, 0x11, "rs:xmlDocument");
    attrs.push(0xf5);
    data.splice(cell..cell + 2, attrs);
    let reply = sx_read(&data).unwrap();
    let Value::Xml(doc) = &reply.rowsets[0].rows[0][0] else {
        panic!()
    };
    assert!(doc.contains(r#"xsi:type="rs:xmlDocument""#));
    assert!(doc.contains(&format!(r#"xmlns:rs="{rowset}""#)));
}

#[test]
fn xml_cell_root_keeps_implicit_attribute_bindings() {
    let mut value = Vec::new();
    for name in ["http://www.w3.org/2001/XMLSchema-instance", "xsi", "nil"] {
        string(&mut value, 0xf0, name);
    }
    value.extend([0xef, 17, 18, 19, 0xf6, 12, 0x86, 0, 0xf5]);
    let reply = sx_read(&sx_sample(true, "xmlDocument", &value)).unwrap();
    assert_eq!(
        reply.rowsets[0].rows,
        [[Value::Xml(
            r#"<n xsi:nil="false" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns="urn:schemas-microsoft-com:xml-analysis:rowset"></n>"#
                .into()
        )]]
    );
}

#[test]
fn embedded_names_use_xml_name_ranges() {
    let doc = |name| {
        let mut value = Vec::new();
        string(&mut value, 0xf0, name);
        value.extend([0xef, 4, 5, 17, 0xf8, 12, 0xf7]);
        sx_read(&sx_sample(true, "xmlDocument", &value))
    };
    for name in ["\u{200c}x\u{203f}", "\u{200d}\u{2040}", "\u{10000}"] {
        doc(name).unwrap();
    }
    for name in ["\u{203f}x", "x:y", "x\u{37e}", "\u{f0000}"] {
        assert!(matches!(doc(name), Err(Error::Protocol(_))));
    }
}

#[test]
fn child_namespace_declaration_can_be_defined_before_embedded_mode() {
    let mut value = Vec::new();
    string(&mut value, 0xf0, "http://www.w3.org/2000/xmlns/");
    string(&mut value, 0xf0, "xmlns:p");
    let declaration = value.len();
    value.extend([0xef, 17, 18, 0, 0xf8, 6, 0xf6, 12]);
    string(&mut value, 0x11, "urn:p");
    value.extend([0xf5, 0xf7]);
    let reply = sx_read(&sx_sample(true, "xmlDocument", &value)).unwrap();
    assert_eq!(reply.rowsets[0].rows, [[Value::Xml(
        r#"<n xmlns="urn:schemas-microsoft-com:xml-analysis:rowset"><xsd:element xmlns:p="urn:p" xmlns:xsd="http://www.w3.org/2001/XMLSchema"></xsd:element></n>"#.into()
    )]]);
    value[declaration + 1] = 4; // XSD is not a namespace declaration URI.
    assert!(matches!(
        sx_read(&sx_sample(true, "xmlDocument", &value)),
        Err(Error::Protocol(_))
    ));
}

fn binary_fault(qualified: bool, message: &str, detail: bool) -> Vec<u8> {
    let mut data = vec![0xdf, 0xff, 1, 0xb0, 4];
    string(&mut data, 0xf0, crate::soap::SOAP);
    string(&mut data, 0xf0, "soap");
    for (i, name) in [
        "Envelope",
        "Body",
        "Fault",
        "faultcode",
        "faultstring",
        "detail",
        "Error",
        "ErrorCode",
    ]
    .iter()
    .enumerate()
    {
        string(&mut data, 0xf0, name);
        let (ns, prefix) = if i < 3 || (qualified && i < 7) {
            (1, 2)
        } else {
            (0, 0)
        };
        data.extend([0xef, ns, prefix, i as u8 + 3]);
    }
    data.extend([0xf8, 1, 0xf8, 2, 0xf8, 3, 0xf8, 4]);
    string(&mut data, 0x11, "XMLAnalysisError.0xc10e0002");
    data.extend([0xf7, 0xf8, 5]);
    string(&mut data, 0x11, message);
    data.push(0xf7);
    if detail {
        data.extend([0xf8, 6, 0xf8, 7, 0xf6, 8]);
        string(&mut data, 0x11, "3241803821");
        data.extend([0xf5, 0xf7, 0xf7]);
    }
    data.extend([0xf7; 3]);
    data
}

#[test]
fn prefixed_soap_fault_accepts_unqualified_members() {
    for (detail, code) in [(false, 0xc10e0002), (true, 3_241_803_821)] {
        let Err(Error::Server(e)) = sx_read(&binary_fault(false, "Fault text", detail)) else {
            panic!("expected a SOAP fault");
        };
        assert_eq!(e.primary().unwrap().code, Some(code));
        if !detail {
            assert_eq!(e.primary().unwrap().text, "Fault text");
        }
    }

    // Without the detail wrapper an unqualified Error is not a fault member.
    let mut misplaced = binary_fault(false, "Fault text", true);
    let at = misplaced.windows(2).position(|s| s == [0xf8, 6]).unwrap();
    misplaced.drain(at..at + 2);
    misplaced.pop();
    assert!(matches!(sx_read(&misplaced), Err(Error::Protocol(_))));
}

#[test]
fn direct_fault_text_counts_towards_the_envelope_budget() {
    let data = binary_fault(true, &"x".repeat(1024), false);
    assert!(matches!(sx_read(&data), Err(Error::Server(_))));
    let mut reader = sx::Reader::new(data.as_slice());
    reader.charge((64 << 20) - 1024).unwrap();
    let mut reply = ReplyReader::with_xml(Xml::Binary(Box::new(reader)));
    assert!(matches!(reply.next(&mut Rows), Err(Error::Protocol(_))));
}

#[test]
fn empty_variant_without_type_is_an_empty_string() {
    let reply = sx_read(&sx_sample(false, "", &[])).unwrap();
    assert_eq!(reply.rowsets[0].rows, [[text("")]]);
    assert!(matches!(
        sx_read(&sx_sample(false, "long", &[])),
        Err(Error::Protocol(_))
    ));
}
