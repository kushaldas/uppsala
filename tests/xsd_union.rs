//! XSD 1.1 Part 1 §§3.16.2.4 and 3.16.6.2. Union members are alternatives,
//! and list items can independently select different atomic members.

use uppsala::{parse, XsdValidator};

fn build(body: &str) -> Result<XsdValidator, uppsala::XmlError> {
    let source =
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>");
    XsdValidator::from_schema(&parse(&source).unwrap())
}

fn check(v: &XsdValidator, cases: &[(&str, bool)]) {
    for &(xml, valid) in cases {
        let errors = v.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn ordered_named_and_inline_members_retain_their_facets() {
    let v = build("<xs:simpleType name='U'><xs:union memberTypes='Small xs:boolean'>
        <xs:simpleType><xs:restriction base='xs:string'><xs:enumeration value='NA'/></xs:restriction></xs:simpleType>
        </xs:union></xs:simpleType>
        <xs:simpleType name='Small'><xs:restriction base='xs:int'><xs:maxInclusive value='10'/></xs:restriction></xs:simpleType>
        <xs:element name='r' type='U'/>
        <xs:element name='a'><xs:complexType><xs:attribute name='code' type='U'/></xs:complexType></xs:element>
        <xs:element name='b'><xs:complexType><xs:simpleContent><xs:extension base='U'/></xs:simpleContent></xs:complexType></xs:element>").unwrap();
    check(
        &v,
        &[
            ("<r>10</r>", true),
            ("<r>11</r>", false),
            ("<r>true</r>", true),
            ("<r>NA</r>", true),
            ("<r>other</r>", false),
            ("<r/>", false),
            ("<a code='NA'/>", true),
            ("<a code='11'/>", false),
            ("<b>false</b>", true),
            ("<b>bad</b>", false),
        ],
    );
}

#[test]
fn nested_unions_inherit_restrictions_and_support_lists() {
    let v = build("<xs:simpleType name='U'><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType>
        <xs:simpleType name='Limited'><xs:restriction base='U'><xs:enumeration value='7'/></xs:restriction></xs:simpleType>
        <xs:element name='r'><xs:simpleType><xs:union memberTypes='Limited xs:date'/></xs:simpleType></xs:element>
        <xs:simpleType name='L'><xs:list itemType='U'/></xs:simpleType>
        <xs:element name='l' type='L'/>
        <xs:element name='i'><xs:simpleType><xs:list><xs:simpleType><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType></xs:list></xs:simpleType></xs:element>
        <xs:element name='v'><xs:simpleType><xs:union memberTypes='L xs:date'/></xs:simpleType></xs:element>").unwrap();
    check(
        &v,
        &[
            ("<r>7</r>", true),
            ("<r>8</r>", false),
            ("<r>2026-02-01</r>", true),
            ("<l>1 true 2</l>", true),
            ("<l>1 x 2</l>", false),
            ("<i>1 true 2</i>", true),
            ("<i>bad</i>", false),
            ("<v>true 2</v>", true),
            ("<v>bad</v>", false),
        ],
    );
}

#[test]
fn unresolved_cyclic_or_illegal_members_fail_schema_construction() {
    for body in [
        "<xs:union memberTypes='U'/>",
        "<xs:union memberTypes='Missing'/>",
        "<xs:union memberTypes='bad:name'/>",
        "<xs:union memberTypes='xs:anyType'/>",
        "<xs:union memberTypes='xs:anySimpleType'/>",
        "<xs:union><xs:simpleType><xs:restriction base='U'/></xs:simpleType></xs:union>",
    ] {
        assert!(
            build(&format!("<xs:simpleType name='U'>{body}</xs:simpleType>")).is_err(),
            "{body}"
        );
    }
    for body in [
        "<xs:complexType name='M'/>",
        "<xs:simpleType name='M'><xs:union memberTypes='U'/></xs:simpleType>",
        "<xs:simpleType name='M' final='union'><xs:restriction base='xs:int'/></xs:simpleType>",
        "<xs:simpleType name='M'><xs:list itemType='xs:string'/></xs:simpleType><xs:simpleType name='L'><xs:list itemType='U'/></xs:simpleType>",
    ] {
        assert!(build(&format!("{body}<xs:simpleType name='U'><xs:union memberTypes='M'/></xs:simpleType>")).is_err(),"{body}");
    }
    assert!(build("<xs:element name='r' default='bad'><xs:simpleType><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType></xs:element>").is_err());
}

/// A repeated edge in each level must not multiply the number of trials.
#[test]
fn deeply_shared_union_graph_is_walked_iteratively() {
    use std::fmt::Write;
    let mut body =
        String::from("<xs:simpleType name='U0'><xs:union memberTypes='xs:int'/></xs:simpleType>");
    for n in 1..=2048 {
        write!(
            body,
            "<xs:simpleType name='U{n}'><xs:union memberTypes='U{0} U{0}'/></xs:simpleType>",
            n - 1
        )
        .unwrap();
    }
    body.push_str("<xs:element name='r' type='U2048'/>");
    check(
        &build(&body).unwrap(),
        &[("<r>5</r>", true), ("<r>bad</r>", false)],
    );
}
