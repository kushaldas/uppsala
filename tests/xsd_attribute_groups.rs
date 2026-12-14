//! XSD 1.1 §§3.6.2 and 3.6.6. Attribute uses are a set, and cycles
//! in attribute-group references are legal in this edition.

use uppsala::{parse, XsdValidator};

fn schema(body: &str) -> String {
    format!(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{body}</xs:schema>"#)
}

fn check(validator: &XsdValidator, source: &str, valid: bool) {
    let errors = validator.validate(&parse(source).unwrap());
    assert_eq!(errors.is_empty(), valid, "{source} {errors:?}");
}

#[test]
fn forward_and_circular_references_reach_all_attributes_once() {
    let source = schema(
        r#"
      <xs:group name="model"><xs:sequence>
        <xs:element name="item"><xs:complexType><xs:attributeGroup ref="both"/></xs:complexType></xs:element>
      </xs:sequence></xs:group>
      <xs:attributeGroup name="both">
        <xs:attributeGroup ref="left"/><xs:attributeGroup ref="right"/>
      </xs:attributeGroup>
      <xs:attributeGroup name="left">
        <xs:attribute name="a" use="required" type="xs:int"/>
        <xs:attributeGroup ref="right"/>
      </xs:attributeGroup>
      <xs:attributeGroup name="right">
        <xs:attribute name="b" use="required" type="xs:boolean"/>
        <xs:attributeGroup ref="left"/>
      </xs:attributeGroup>
      <xs:element name="root"><xs:complexType><xs:group ref="model"/></xs:complexType></xs:element>
      <xs:element name="l"><xs:complexType><xs:attributeGroup ref="left"/></xs:complexType></xs:element>
      <xs:element name="r"><xs:complexType><xs:attributeGroup ref="right"/></xs:complexType></xs:element>
    "#,
    );
    let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    check(&v, "<root><item a='1' b='true'/></root>", true);
    check(&v, "<root><item/></root>", false);
    for name in ["l", "r"] {
        check(&v, &format!("<{name} a='1' b='false'/>"), true);
        check(&v, &format!("<{name} b='true'/>"), false);
        check(&v, &format!("<{name} a='1'/>"), false);
        check(&v, &format!("<{name} a='1' b='bad'/>"), false);
    }
}

#[test]
fn wildcard_intersection_keeps_local_or_first_process_contents() {
    let source = schema(
        r#"
      <xs:attributeGroup name="local">
        <xs:attributeGroup ref="strict"/>
        <xs:anyAttribute namespace="urn:b urn:c" processContents="skip"/>
      </xs:attributeGroup>
      <xs:attributeGroup name="first">
        <xs:attributeGroup ref="local"/><xs:attributeGroup ref="strict"/>
      </xs:attributeGroup>
      <xs:attributeGroup name="strict">
        <xs:anyAttribute namespace="urn:a urn:b" processContents="strict"/>
      </xs:attributeGroup>
      <xs:element name="r"><xs:complexType><xs:attributeGroup ref="first"/></xs:complexType></xs:element>
    "#,
    );
    let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    for ns in ["urn:a", "urn:b", "urn:c"] {
        check(&v, &format!("<r xmlns:t='{ns}' t:x='1'/>"), ns == "urn:b");
    }
}

#[test]
fn duplicate_expanded_attribute_names_and_missing_groups_fail_compilation() {
    for group in [
        r#"<xs:attributeGroup ref="missing"/>"#,
        r#"<xs:attribute name="a"/><xs:attributeGroup ref="base"/>"#,
    ] {
        let source = schema(&format!(
            r#"
          <xs:attributeGroup name="base"><xs:attribute name="a"/></xs:attributeGroup>
          <xs:attributeGroup name="other">{group}</xs:attributeGroup>"#
        ));
        assert!(
            XsdValidator::from_schema(&parse(&source).unwrap()).is_err(),
            "{group}"
        );
    }
}

#[test]
fn cyclic_wildcard_order_depends_on_the_group_being_expanded() {
    let source = schema("<xs:attributeGroup name='a'><xs:attributeGroup ref='b'/><xs:attributeGroup ref='strict'/></xs:attributeGroup>
        <xs:attributeGroup name='b'><xs:attributeGroup ref='a'/><xs:attributeGroup ref='skip'/></xs:attributeGroup>
        <xs:attributeGroup name='strict'><xs:anyAttribute processContents='strict'/></xs:attributeGroup>
        <xs:attributeGroup name='skip'><xs:anyAttribute processContents='skip'/></xs:attributeGroup>
        <xs:element name='a'><xs:complexType><xs:attributeGroup ref='a'/></xs:complexType></xs:element>
        <xs:element name='b'><xs:complexType><xs:attributeGroup ref='b'/></xs:complexType></xs:element>");
    let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    check(&v, "<a extra='1'/>", true);
    check(&v, "<b extra='1'/>", false);
}

/// B finishes before C in one DFS order, but both members of the A/B
/// cycle need C's resolved attributes before expansion can start.
#[test]
fn an_entire_cycle_waits_for_its_external_dependencies() {
    let source = schema("<xs:attributeGroup name='A'>
        <xs:attributeGroup ref='C'/><xs:attributeGroup ref='B'/></xs:attributeGroup>
        <xs:attributeGroup name='B'><xs:attributeGroup ref='A'/></xs:attributeGroup>
        <xs:attributeGroup name='C'><xs:attribute name='code' use='required'/></xs:attributeGroup>
        <xs:element name='r'><xs:complexType><xs:attributeGroup ref='B'/></xs:complexType></xs:element>");
    let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    check(&v, "<r code='a'/>", true);
    check(&v, "<r/>", false);
}

// XSD 1.1 Part 1 sections 3.4.2.5 and 3.6.2.2
const GROUPS: &str = "<xs:attributeGroup name='A'><xs:anyAttribute namespace='urn:a' processContents='skip'/></xs:attributeGroup>
<xs:attributeGroup name='B'><xs:anyAttribute namespace='urn:b' processContents='skip'/></xs:attributeGroup>
<xs:attributeGroup name='C'><xs:anyAttribute namespace='##any' processContents='skip'/></xs:attributeGroup>
<xs:attributeGroup name='S'><xs:anyAttribute namespace='##any' processContents='strict'/></xs:attributeGroup>";

fn wildcard_type(body: &str) -> XsdValidator {
    let xml = schema(&format!(
        "{GROUPS}<xs:complexType name='Base'/>
        <xs:element name='r'><xs:complexType>{body}</xs:complexType></xs:element>"
    ));
    XsdValidator::from_schema(&parse(&xml).unwrap()).unwrap()
}

fn wild(body: &str, valid: bool) {
    check(&wildcard_type(body), "<r xmlns:b='urn:b' b:x='1'/>", valid);
}

#[test]
fn empty_intersection_stays_empty() {
    wild(
        "<xs:attributeGroup ref='A'/><xs:attributeGroup ref='B'/>",
        false,
    );
    wild(
        "<xs:attributeGroup ref='A'/><xs:attributeGroup ref='B'/><xs:attributeGroup ref='C'/>",
        false,
    );
}

#[test]
fn precedence_first_referenced_wildcard() {
    wild(
        "<xs:attributeGroup ref='S'/><xs:attributeGroup ref='C'/>",
        false,
    );
    wild(
        "<xs:attributeGroup ref='C'/><xs:attributeGroup ref='S'/>",
        true,
    );
}

#[test]
fn precedence_local_wildcard() {
    wild(
        "<xs:attributeGroup ref='C'/><xs:anyAttribute processContents='strict'/>",
        false,
    );
    wild(
        "<xs:attributeGroup ref='S'/><xs:anyAttribute processContents='skip'/>",
        true,
    );
}

#[test]
fn extension_intersects_group_and_local_wildcards() {
    let attrs = "<xs:attributeGroup ref='A'/><xs:anyAttribute processContents='skip'/>";
    wild(attrs, false);
    let derived = format!(
        "<xs:complexContent><xs:extension base='Base'>{attrs}</xs:extension></xs:complexContent>"
    );
    let v = wildcard_type(&derived);
    check(&v, "<r xmlns:a='urn:a' a:x='1'/>", true);
    check(&v, "<r xmlns:b='urn:b' b:x='1'/>", false);
}

#[test]
fn default_attributes_requires_one_qname_even_when_unused() {
    let build = |value: &str, body: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'
                defaultAttributes='{value}'>{body}</xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    for body in [
        "",
        "<xs:complexType name='T' defaultAttributesApply='false'/>",
        "<xs:complexType name='T'/>",
    ] {
        for value in ["A B", "", " &#x9; ", "A&#xA;B", "1A", "p:1A"] {
            let Err(uppsala::XmlError::Validation(err)) = build(value, body) else {
                panic!("expected a schema error for defaultAttributes='{value}' with {body}");
            };
            assert!(
                err.message.contains("invalid defaultAttributes value"),
                "{err:?}"
            );
        }
    }

    let v = build(
        " &#x9;A&#xD; ",
        "<xs:attributeGroup name='A'><xs:attribute name='code' use='required'/></xs:attributeGroup>
         <xs:element name='r'><xs:complexType/></xs:element>",
    )
    .unwrap();
    check(&v, "<r code='ok'/>", true);
    check(&v, "<r/>", false);
}

#[test]
fn default_group_and_local_wildcard_use_the_same_intersection_in_derivations() {
    for content in [
        "<xs:anyAttribute processContents='skip'/>",
        "<xs:complexContent><xs:restriction base='xs:anyType'>
           <xs:anyAttribute processContents='skip'/></xs:restriction></xs:complexContent>",
        "<xs:simpleContent><xs:extension base='xs:string'>
           <xs:anyAttribute processContents='skip'/></xs:extension></xs:simpleContent>",
    ] {
        let xml=format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' defaultAttributes='G'>
           <xs:attributeGroup name='G'><xs:anyAttribute namespace='urn:a' processContents='strict'/></xs:attributeGroup>
           <xs:element name='r'><xs:complexType>{content}</xs:complexType></xs:element></xs:schema>");
        let v = XsdValidator::from_schema(&parse(&xml).unwrap()).unwrap();
        check(&v, "<r xmlns:a='urn:a' a:x='1'/>", true);
        check(&v, "<r xmlns:b='urn:b' b:x='1'/>", false);
    }
}
