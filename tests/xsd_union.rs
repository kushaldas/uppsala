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

/// A list of a restriction of B has two edges, restriction then list.
/// The restriction base B controls only the first edge (§3.16.6.2).
#[test]
fn inline_list_item_checks_final_on_the_correct_edge() {
    let source = "<xs:simpleType name='B' final='list'><xs:restriction base='xs:int'>
        <xs:minInclusive value='1'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='L'><xs:list><xs:simpleType><xs:restriction base='B'>
        <xs:maxInclusive value='4'/></xs:restriction></xs:simpleType></xs:list></xs:simpleType>
        <xs:element name='r' type='L'/>";
    let v = build(source).unwrap();
    check(
        &v,
        &[
            ("<r>1 4</r>", true),
            ("<r>0</r>", false),
            ("<r>5</r>", false),
        ],
    );
    assert!(build(&source.replace("final='list'", "final='restriction'")).is_err());
    assert!(build(&format!(
        "{source}<xs:simpleType name='Direct'><xs:list itemType='B'/></xs:simpleType>"
    ))
    .is_err());
}

#[test]
fn fixed_and_enumerated_union_values_use_the_selected_member_per_item() {
    let v = build(r#"
      <xs:simpleType name="U"><xs:union memberTypes="xs:int xs:boolean"/></xs:simpleType>
      <xs:simpleType name="Seven"><xs:restriction base="U"><xs:enumeration value="7"/></xs:restriction></xs:simpleType>
      <xs:simpleType name="Nested"><xs:union memberTypes="Seven xs:date"/></xs:simpleType>
      <xs:simpleType name="L"><xs:list itemType="U"/></xs:simpleType>
      <xs:simpleType name="Pair"><xs:restriction base="L"><xs:enumeration value="7 true"/></xs:restriction></xs:simpleType>
      <xs:element name="u" type="U" fixed="1"/>
      <xs:element name="l" type="L" fixed="1 true"/>
      <xs:element name="s" type="Seven"/>
      <xs:element name="n" type="Nested"/>
      <xs:element name="p" type="Pair"/>
      <xs:element name="items"><xs:simpleType><xs:list itemType="Seven"/></xs:simpleType></xs:element>
      <xs:element name="r"><xs:complexType><xs:attribute name="a" type="U" fixed="1"/></xs:complexType></xs:element>
      "#).unwrap();
    check(
        &v,
        &[
            ("<u>01</u>", true),
            ("<u>true</u>", false),
            ("<u>2</u>", false),
            ("<l>01 true</l>", true),
            ("<l>01 1</l>", false),
            ("<s>07</s>", true),
            ("<s>8</s>", false),
            ("<n>07</n>", true),
            ("<n>8</n>", false),
            ("<p>07 true</p>", true),
            ("<p>07 false</p>", false),
            ("<items>07 7</items>", true),
            ("<items>07 8</items>", false),
            ("<r a='01'/>", true),
            ("<r a='true'/>", false),
        ],
    );
}

/// The first matching member controls equality. With xs:int first, "1"
/// is an integer and "true" a boolean, even though both are boolean lexemes.
#[test]
fn union_keys_distinguish_primitive_spaces_and_normalize_lists() {
    let v = build("<xs:simpleType name='U'><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType>
        <xs:simpleType name='L'><xs:list itemType='U'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='x' type='U' minOccurs='0' maxOccurs='unbounded'/>
        <xs:element name='y' type='L' minOccurs='0' maxOccurs='unbounded'/>
        </xs:sequence></xs:complexType><xs:unique name='k'><xs:selector xpath='x|y'/><xs:field xpath='.'/></xs:unique></xs:element>").unwrap();
    check(
        &v,
        &[
            ("<r><x>1</x><x>01</x></r>", false),
            ("<r><x>1</x><x>true</x></r>", true),
            ("<r><y>1 true</y><y>01 true</y></r>", false),
            ("<r><y>1 true</y><y>01 1</y></r>", true),
        ],
    );
}

#[test]
fn union_derivation_requires_a_facet_free_member_path() {
    let source = "<xs:simpleType name='U'><xs:union memberTypes='xs:integer xs:boolean'/></xs:simpleType>
        <xs:simpleType name='Nested'><xs:union memberTypes='U xs:date'/></xs:simpleType>
        <xs:simpleType name='Limited'><xs:restriction base='U'><xs:enumeration value='7'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='Outer'><xs:union memberTypes='Limited xs:date'/></xs:simpleType>
        <xs:element name='r' type='Nested'/>
        <xs:element name='direct' type='U'/>
        <xs:element name='blocked' type='U' block='restriction'/>
        <xs:element name='limited' type='Limited'/>
        <xs:element name='outer' type='Outer'/>
        <xs:element name='a' type='U'><xs:alternative type='xs:int'/></xs:element>";
    let v = build(source).unwrap();
    for (name, ty, valid) in [
        ("direct", "integer", true),
        ("direct", "int", true),
        ("direct", "string", false),
        ("r", "int", true),
        ("r", "boolean", true),
        ("r", "string", false),
        ("blocked", "int", false),
        ("limited", "int", false),
        ("outer", "int", false),
    ] {
        let xml = format!("<{name} xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:s='http://www.w3.org/2001/XMLSchema' i:type='s:{ty}'>1</{name}>");
        check(&v, &[(&xml, valid)]);
    }
    check(&v, &[("<a>1</a>", true), ("<a>true</a>", false)]);
    assert!(build(&source.replace("name='a' type='U'", "name='a' type='Limited'")).is_err());
}

/// Resolve schema literals in their own namespace context, including
/// the second token of a list whose first member is numeric.
#[test]
fn union_qnames_use_the_schema_bindings_for_enumerations_and_fixed_lists() {
    let v = build(
        "<xs:simpleType name='U'><xs:union memberTypes='xs:int xs:QName'/></xs:simpleType>
        <xs:simpleType name='E'><xs:restriction base='U'>
          <xs:enumeration xmlns:p='urn:a' value='p:x'/>
        </xs:restriction></xs:simpleType>
        <xs:simpleType name='L'><xs:list itemType='U'/></xs:simpleType>
        <xs:simpleType name='F'><xs:restriction base='U'>
          <xs:enumeration xmlns:p='urn:b' value='p:x'/>
        </xs:restriction></xs:simpleType>
        <xs:element name='either'><xs:simpleType><xs:union memberTypes='E F'/></xs:simpleType></xs:element>
        <xs:element name='e' type='E'/>
        <xs:element name='l' type='L' xmlns:p='urn:a' fixed='01 p:x'/>",
    )
    .unwrap();
    check(
        &v,
        &[
            ("<e xmlns:q='urn:a'>q:x</e>", true),
            ("<e xmlns:p='urn:b'>p:x</e>", false),
            // Two restrictions share the same member list and spelling,
            // but each schema literal has its own prefix binding.
            ("<either xmlns:q='urn:b'>q:x</either>", true),
            ("<either xmlns:q='urn:c'>q:x</either>", false),
            ("<l xmlns:q='urn:a'>1 q:x</l>", true),
            ("<l xmlns:p='urn:b'>01 p:x</l>", false),
        ],
    );
}

/// Shared edges plus enumeration literals used to cause repeated member
/// selection. Each layer has the same two typed inputs, 07 and 7.
#[test]
fn deeply_nested_union_enumerations_share_member_trials() {
    use std::fmt::Write;
    let mut body = String::from(
        "<xs:simpleType name='U0'><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType>",
    );
    for n in 1..=128 {
        write!(
            body,
            "<xs:simpleType name='R{n}'><xs:restriction base='U{}'>
            <xs:enumeration value='7'/></xs:restriction></xs:simpleType>
            <xs:simpleType name='U{n}'><xs:union memberTypes='R{n} R{n}'/></xs:simpleType>",
            n - 1
        )
        .unwrap();
    }
    body.push_str("<xs:element name='r' type='U128'/>");
    check(
        &build(&body).unwrap(),
        &[("<r>07</r>", true), ("<r>8</r>", false)],
    );
}

/// A scalar union delegates whitespace to its selected member. A list
/// splits the lexical form into tokens before testing union membership.
#[test]
fn string_union_enumeration_preserves_internal_and_outer_spaces() {
    let v=build("<xs:simpleType name='U'><xs:union memberTypes='xs:string'/></xs:simpleType>
        <xs:simpleType name='E'><xs:restriction base='U'><xs:enumeration value='a b'/></xs:restriction></xs:simpleType>
        <xs:element name='s' type='E'/><xs:element name='u' type='U' fixed='a b'/>
        <xs:element name='l' fixed='a b'><xs:simpleType><xs:list itemType='U'/></xs:simpleType></xs:element>").unwrap();
    check(
        &v,
        &[
            ("<s>a b</s>", true),
            ("<s>a  b</s>", false),
            ("<s> a b </s>", false),
            ("<u>a  b</u>", false),
            ("<l>a  b</l>", true),
        ],
    );
}

#[test]
fn temporal_union_members_compare_by_instant_and_timezone_presence() {
    let v=build("<xs:simpleType name='U'><xs:union memberTypes='xs:dateTime xs:int'/></xs:simpleType>
        <xs:simpleType name='E'><xs:restriction base='U'><xs:enumeration value='2000-01-01T00:00:00Z'/></xs:restriction></xs:simpleType>
        <xs:element name='e' type='E'/><xs:element name='f' type='U' fixed='2000-01-01T00:00:00Z'/>").unwrap();
    for tag in ["e", "f"] {
        for (value, ok) in [
            ("1999-12-31T19:00:00.00-05:00", true),
            ("2000-01-01T00:00:00", false),
            ("2000-01-01T00:00:00.00001Z", false),
        ] {
            check(&v, &[(&format!("<{tag}>{value}</{tag}>"), ok)]);
        }
    }
}

#[test]
fn review_r19_notation_union_falls_through_to_string() {
    let v = build("<xs:notation name='gif' public='image/gif'/>
        <xs:simpleType name='T'><xs:restriction base='xs:NOTATION'>
        <xs:enumeration value='gif'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='U'><xs:union memberTypes='T xs:string'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='fmt' type='U' fixed='png'/></xs:complexType></xs:element>").unwrap();
    check(&v, &[("<r fmt='png'/>", true), ("<r fmt='gif'/>", false)]);
}
