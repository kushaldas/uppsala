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
