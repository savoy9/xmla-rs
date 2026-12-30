use super::{execute, number, root, stored_blocks, sx_sample};
use crate::{
    ArrowEvent::{Batch, RowsetEnd, RowsetStart, Warning},
    ArrowResult, ArrowStream, Encoding, Error, ResultStream,
    transport::Body,
};
use arrow_array::{
    Array,
    cast::AsArray,
    types::{Decimal128Type, Float64Type, Int64Type, TimestampMillisecondType},
};
use arrow_schema::{DataType, TimeUnit, UnionMode};
use std::sync::Arc;

fn read(xml: &str) -> crate::Result<ArrowResult> {
    ArrowResult::read(xml.as_bytes().into(), false)
}

fn stream(xml: &str) -> ArrowStream<'_> {
    ArrowStream::new(ResultStream::new(xml.as_bytes(), false))
}

#[test]
fn review_float_rounds_declared_and_variant_values() {
    let result = read(&execute(&root(
        &[r#"name="f" type="xsd:float""#, r#"name="v""#],
        r#"<row><f>0.1</f><v xsi:type="xsd:float">0.1</v></row>
        <row><f>1e-46</f><v xsi:type="xsd:float">-1e-46</v></row>"#,
    )))
    .unwrap();
    let batch = &result.rowsets[0].batches[0];
    let expected = f64::from(0.1_f32);
    assert_eq!(
        batch
            .column(0)
            .as_primitive::<Float64Type>()
            .value(1)
            .to_bits(),
        0
    );
    assert_eq!(
        batch
            .column(1)
            .as_union()
            .value(1)
            .as_primitive::<Float64Type>()
            .value(0)
            .to_bits(),
        (-0.0_f64).to_bits()
    );
    assert!(
        read(&execute(&root(
            &[r#"name="d" type="xsd:double""#],
            "<row><d>1e-400</d></row>"
        )))
        .is_err()
    );
    assert_eq!(
        batch.column(0).as_primitive::<Float64Type>().value(0),
        expected
    );
    assert_eq!(
        batch
            .column(1)
            .as_union()
            .value(0)
            .as_primitive::<Float64Type>()
            .value(0),
        expected
    );
}

#[test]
fn review_wide_blank_rows_flush_without_text() {
    for ty in [r#" type="long""#, ""] {
        let columns = (0..1024)
            .map(|i| format!(r#"name="n{i}"{ty}"#))
            .collect::<Vec<_>>();
        let columns = columns.iter().map(String::as_str).collect::<Vec<_>>();
        let xml = execute(&root(&columns, &"<row/>".repeat(3300)));
        let result = read(&xml).unwrap();
        let batches = &result.rowsets[0].batches;
        assert!(batches.len() > 1);
        assert_eq!(batches.iter().map(|b| b.num_rows()).sum::<usize>(), 3300);
    }
}

#[test]
fn declared_scalars_keep_extremes_blanks_and_empty_strings() {
    let result = read(&execute(&root(
        &[
            r#"name="i" sql:field="[whole]" type="xsd:long""#,
            r#"name="f" type="xsd:double""#,
            r#"name="c" type="xsd:decimal""#,
            r#"name="b" type="xsd:boolean""#,
            r#"name="s" type="xsd:string""#,
            r#"name="n" type="xsd:long""#,
        ],
        r#"<row><s/><b>0</b><c>-922337203685477.5808</c><i>-9223372036854775808</i><f>-0</f></row>
           <row><i>9223372036854775807</i><f>5E-324</f><c>922337203685477.5807</c>
                <b>true</b><s> é &amp; &#x1f600; </s></row>
           <row><s xsi:nil="true"/></row>
           <row><f>NaN</f><c>1.25</c></row>
           <row><f>-INF</f><c>1E-4</c></row>"#,
    )))
    .unwrap();
    let set = &result.rowsets[0];
    assert_eq!(set.schema.field(0).name(), "[whole]");
    assert!(set.schema.fields().iter().all(|f| f.is_nullable()));
    let batch = &set.batches[0];
    assert!(Arc::ptr_eq(&batch.schema(), &set.schema));
    let i = batch.column(0).as_primitive::<Int64Type>();
    assert_eq!([i.value(0), i.value(1)], [i64::MIN, i64::MAX]);
    let f = batch.column(1).as_primitive::<Float64Type>();
    assert_eq!(f.value(0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(f.value(1).to_bits(), 1);
    assert!(f.value(3).is_nan());
    assert_eq!(f.value(4), f64::NEG_INFINITY);
    let c = batch.column(2).as_primitive::<Decimal128Type>();
    assert_eq!(c.data_type(), &DataType::Decimal128(19, 4));
    assert_eq!(c.value(0), i128::from(i64::MIN));
    assert_eq!(c.value(1), i128::from(i64::MAX));
    assert_eq!([c.value(3), c.value(4)], [12500, 1]);
    let b = batch.column(3).as_boolean();
    assert!(!b.value(0) && b.value(1));
    let s = batch.column(4).as_string::<i32>();
    assert!(s.is_valid(0) && s.value(0).is_empty());
    assert_eq!(s.value(1), " é & \u{1f600} ");
    assert!(batch.columns().iter().all(|a| a.is_null(2)));
    assert!(s.is_null(3));
    assert_eq!(batch.column(5).data_type(), &DataType::Int64);
    assert_eq!(batch.column(5).null_count(), 5);
}

#[test]
fn timestamps_round_calendar_values_including_negative_instants() {
    let result = read(&execute(&root(
        &[r#"name="t" type="xsd:dateTime""#],
        "<row><t>1899-12-23T18:00:00</t></row>
         <row><t>1969-12-31T23:59:59.996667</t></row>
         <row><t>1970-01-01T00:00:00.003333</t></row>
         <row><t>1970-01-01T12:34:56.006667</t></row>
         <row><t>9999-12-31T23:59:59.996667</t></row>
         <row><t>1969-12-31T23:59:59.9995</t></row><row/>",
    )))
    .unwrap();
    let t = result.rowsets[0].batches[0]
        .column(0)
        .as_primitive::<TimestampMillisecondType>();
    assert_eq!(
        t.data_type(),
        &DataType::Timestamp(TimeUnit::Millisecond, None)
    );
    assert_eq!(
        t.value_as_datetime(0).unwrap(),
        "1899-12-23T18:00:00".parse().unwrap()
    );
    assert_eq!(
        &t.values()[1..6],
        &[-3, 3, 45_296_007, 253_402_300_799_997, 0]
    );
    assert!(t.is_null(6));
}

#[test]
fn variant_uses_dense_offsets_and_a_null_child() {
    let result = read(&execute(&root(
        &[r#"name="v""#],
        r#"<row/><row><v xsi:type="xsd:string"/></row>
           <row><v xsi:type="xsd:long">9007199254740993</v></row>
           <row><v xsi:type="xsd:double">1.5</v></row>
           <row><v xsi:type="xsd:decimal">-0.0001</v></row>
           <row><v xsi:type="xsd:dateTime">1970-01-01T00:00:00.006667</v></row>
           <row><v xsi:type="xsd:boolean">true</v></row>
           <row><v>42</v></row><row><v xsi:nil="1"/></row>"#,
    )))
    .unwrap();
    let v = result.rowsets[0].batches[0].column(0).as_union();
    assert!(matches!(
        v.data_type(),
        DataType::Union(_, UnionMode::Dense)
    ));
    assert_eq!(v.type_ids().as_ref(), &[0, 6, 1, 2, 3, 4, 5, 6, 0]);
    assert_eq!(v.offsets().unwrap().as_ref(), &[0, 0, 0, 0, 0, 0, 0, 1, 1]);
    assert_eq!(v.value(0).data_type(), &DataType::Null);
    assert_eq!(v.value(1).as_string::<i32>().value(0), "");
    assert_eq!(
        v.value(2).as_primitive::<Int64Type>().value(0),
        9007199254740993
    );
    assert_eq!(v.value(3).as_primitive::<Float64Type>().value(0), 1.5);
    assert_eq!(v.value(4).as_primitive::<Decimal128Type>().value(0), -1);
    assert_eq!(
        v.value(5)
            .as_primitive::<TimestampMillisecondType>()
            .value(0),
        7
    );
    assert!(v.value(6).as_boolean().value(0));
    assert_eq!(v.value(7).as_string::<i32>().value(0), "42");
    assert!(v.logical_nulls().unwrap().is_null(8));
}

#[test]
fn batches_arrive_before_eof_and_never_infer_a_variant_from_the_first_batch() {
    let blanks = "<row/>".repeat(4096);
    let rows = format!(r#"{blanks}<row><v xsi:type="xsd:long">1</v></row>"#);
    let first = root(&[r#"name="v""#], &rows);
    let empty = root(&[r#"name="s" type="xsd:string""#], "");
    let xml = execute(&format!("<results>{first}{empty}{}</results>", number(42)));
    let partial = &xml[..xml.find("<row><v").unwrap()];
    let mut early = stream(partial);
    assert!(matches!(early.next(), Some(Ok(RowsetStart(_)))));
    assert!(matches!(early.next(), Some(Ok(Batch(b))) if b.num_rows() == 4096));
    assert!(matches!(early.next(), Some(Err(Error::Protocol(_)))));
    assert!(early.next().is_none());

    let result = read(&xml).unwrap();
    let [first, empty, last] = result.rowsets.as_slice() else {
        panic!()
    };
    let [a, b] = first.batches.as_slice() else {
        panic!()
    };
    assert!(Arc::ptr_eq(&a.schema(), &b.schema()));
    assert_eq!(a.column(0).as_union().child(0).len(), 4096);
    assert_eq!(b.column(0).as_union().type_ids().as_ref(), &[1]);
    assert!(empty.batches.is_empty());
    assert_eq!(empty.schema.field(0).data_type(), &DataType::Utf8);
    assert_eq!(
        last.batches[0]
            .column(0)
            .as_primitive::<Int64Type>()
            .value(0),
        42
    );
}

#[test]
fn late_errors_flush_good_rows_but_only_finished_sets_are_complete() {
    let failing = number(2).replace(
        "</root>",
        r#"<Messages><Warning Description="first"/></Messages>
           <row><C0>3</C0></row><Exception/>
           <Messages><Error ErrorCode="1" Description="late"/></Messages></root>"#,
    );
    let xml = execute(&format!("<results>{}{failing}</results>", number(1)));
    let mut events = stream(&xml);
    let pieces: Vec<_> = events.by_ref().collect();
    assert!(matches!(&pieces[..], [
        Ok(RowsetStart(_)), Ok(Batch(_)), Ok(RowsetEnd),
        Ok(RowsetStart(_)), Ok(Batch(_)), Ok(Warning(_)), Ok(Batch(b)),
        Err(Error::Server(e))
    ] if b.column(0).as_primitive::<Int64Type>().value(0) == 3
        && e.completed_arrow.is_empty() && e.primary().unwrap().text == "late"));
    assert!(events.next().is_none());
    let Err(Error::Server(e)) = read(&xml) else {
        panic!()
    };
    assert_eq!(e.completed_arrow.len(), 1);
    assert_eq!(
        e.completed_arrow[0].batches[0]
            .column(0)
            .as_primitive::<Int64Type>()
            .value(0),
        1
    );
    assert!(e.completed.is_empty());
    assert_eq!(e.messages.len(), 2);
    assert!(!format!("{e:?}").contains("[n]"));
    let Err(Error::Server(e)) = ArrowResult::read(xml.as_bytes().into(), true) else {
        panic!()
    };
    assert!(e.messages.iter().all(|m| m.text.contains("withheld")));
}

#[test]
fn a_failed_cell_never_leaks_a_partial_row_or_quotes_its_value() {
    let xml = execute(&root(
        &[r#"name="i" type="long""#, r#"name="v""#],
        r#"<row><i>1</i></row><row><i>2</i><v xsi:type="xsd:long">private</v></row>"#,
    ));
    let pieces: Vec<_> = stream(&xml).collect();
    assert!(matches!(&pieces[..], [
        Ok(RowsetStart(_)), Ok(Batch(b)), Err(Error::Protocol(why))
    ] if b.num_rows() == 1 && b.column(0).len() == 1 && !why.contains("private")));
    assert!(read(&xml).is_err());
}

#[test]
fn unsupported_declarations_and_lossy_values_are_errors() {
    for declaration in [
        r#"name="n" type="xsd:base64Binary""#,
        r#"name="n" type="xmlDocument""#,
        r#"name="n" type="unknown""#,
        r#"name="n" type="long" maxOccurs="unbounded""#,
        r#"<xsd:element name="n"><xsd:complexType/></xsd:element>"#,
    ] {
        assert!(matches!(
            read(&execute(&root(&[declaration], ""))),
            Err(Error::Protocol(_))
        ));
    }
    for (ty, text) in [
        ("unsignedLong", "9223372036854775808"),
        ("decimal", "0.00001"),
        ("decimal", "-922337203685477.5809"),
        ("decimal", "922337203685477.5808"),
        ("decimal", "1.0000000000000000000000000000001E0"),
        ("double", "1E400"),
        ("double", "-1E-400"),
        ("dateTime", "2024-01-01T00:00:00Z"),
        ("unknown", "42"),
    ] {
        for (declaration, cell) in [
            (format!(r#"name="n" type="{ty}""#), format!("<n>{text}</n>")),
            (
                r#"name="n""#.into(),
                format!(r#"<n xsi:type="{ty}">{text}</n>"#),
            ),
        ] {
            let xml = execute(&root(&[&declaration], &format!("<row>{cell}</row>")));
            assert!(
                matches!(read(&xml), Err(Error::Protocol(_))),
                "{ty}: {text}"
            );
        }
    }
    for cell in [
        r#"<n xsi:type="string">1</n>"#,
        r#"<n xsi:nil="1"/><n>1</n>"#,
    ] {
        assert!(
            read(&execute(&root(
                &[r#"name="n" type="long""#],
                &format!("<row>{cell}</row>")
            )))
            .is_err()
        );
    }
}

#[test]
fn compressed_binary_scalars_and_variant_atoms_agree_with_text() {
    let atom = |token, bytes: [u8; 8]| [&[token][..], &bytes].concat();
    let date =
        |days: i32, ticks: u32| [&[0x12][..], &days.to_le_bytes(), &ticks.to_le_bytes()].concat();
    for (ty, bytes, text) in [
        (
            "long",
            atom(8, i64::MAX.to_le_bytes()),
            "9223372036854775807",
        ),
        ("double", atom(4, 1.5_f64.to_le_bytes()), "1.5"),
        (
            "decimal",
            atom(5, i64::MIN.to_le_bytes()),
            "-922337203685477.5808",
        ),
        (
            "decimal",
            atom(5, i64::MAX.to_le_bytes()),
            "922337203685477.5807",
        ),
        ("dateTime", date(-9, 19440000), "1899-12-23T18:00:00"),
        (
            "dateTime",
            date(2958463, 25919999),
            "9999-12-31T23:59:59.996667",
        ),
        ("boolean", vec![0x86, 1], "true"),
        ("string", vec![0x11, 2, 0x3d, 0xd8, 0, 0xde], "&#x1f600;"),
        ("string", vec![0x11, 0], ""),
    ] {
        for declared in [ty, ""] {
            let sample = stored_blocks(&sx_sample(false, declared, &bytes));
            let body = Body::decode(Encoding::SxXpress, sample.as_slice());
            let got = ArrowResult::read(body, false).unwrap();
            let column = if declared.is_empty() {
                r#"name="n""#.into()
            } else {
                format!(r#"name="n" type="{ty}""#)
            };
            let row = format!(r#"<row><n xsi:type="xsd:{ty}">{text}</n></row>"#);
            let expected = read(&execute(&root(&[&column], &row))).unwrap();
            assert_eq!(got, expected);
        }
    }
    for (ty, atom) in [
        ("unsignedLong", atom(0x8b, u64::MAX.to_le_bytes())),
        ("", vec![0x0c, 1, 0]),
        ("decimal", atom(4, 1.5_f64.to_le_bytes())),
    ] {
        let bytes = sx_sample(false, ty, &atom);
        assert!(ArrowResult::read(Body::Binary(Box::new(bytes.as_slice())), false).is_err());
    }
}

#[test]
fn binary_late_error_does_not_complete_the_last_set() {
    let mut sample = sx_sample(false, "long", &[7, 1]);
    let root = sample
        .windows(4)
        .position(|w| w == [0xf8, 3, 0xf8, 4])
        .unwrap();
    // Repeat the root with a different value and a rowset Error before its end.
    let end = sample.len() - 3;
    let mut second = sample[root..end - 1].to_vec();
    let value = second.len() - 3;
    second[value] = 2;
    second.extend([0xf0, 5]);
    second.extend("Error".encode_utf16().flat_map(u16::to_le_bytes));
    second.extend([0xef, 3, 0, 17, 0xf8, 12, 0xf7, 0xf7]);
    sample.splice(end..end, second);
    let body = Body::decode(Encoding::Sx, sample.as_slice());
    let pieces: Vec<_> = ArrowStream::new(ResultStream::new(body, false)).collect();
    assert!(matches!(&pieces[..], [
        Ok(RowsetStart(_)), Ok(Batch(_)), Ok(RowsetEnd),
        Ok(RowsetStart(_)), Ok(Batch(b)), Err(Error::Server(e))
    ] if b.column(0).as_primitive::<Int64Type>().value(0) == 2 && e.primary().is_some()));
}
