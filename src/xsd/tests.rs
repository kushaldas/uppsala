//! Unit tests for the XSD validator.

use crate::parse;
use crate::xsd::types::XsdValidator;

#[test]
fn test_validate_string_element() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="root" type="xs:string"/>
    </xs:schema>
    "#;
    let doc_xml = "<root>hello</root>";

    let schema = parse(schema_xml).unwrap();
    let doc = parse(doc_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let errors = validator.validate(&doc);
    assert!(errors.is_empty(), "Errors: {:?}", errors);
}

#[test]
fn test_validate_integer_valid() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="count" type="xs:integer"/>
    </xs:schema>
    "#;
    let doc_xml = "<count>42</count>";

    let schema = parse(schema_xml).unwrap();
    let doc = parse(doc_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let errors = validator.validate(&doc);
    assert!(errors.is_empty(), "Errors: {:?}", errors);
}

#[test]
fn test_validate_integer_invalid() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="count" type="xs:integer"/>
    </xs:schema>
    "#;
    let doc_xml = "<count>not-a-number</count>";

    let schema = parse(schema_xml).unwrap();
    let doc = parse(doc_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let errors = validator.validate(&doc);
    assert!(!errors.is_empty());
}

#[test]
fn test_validate_boolean() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="flag" type="xs:boolean"/>
    </xs:schema>
    "#;

    let schema = parse(schema_xml).unwrap();

    for val in &["true", "false", "1", "0"] {
        let input = format!("<flag>{}</flag>", val);
        let doc = parse(&input).unwrap();
        let validator = XsdValidator::from_schema(&schema).unwrap();
        assert!(validator.validate(&doc).is_empty(), "Failed for {}", val);
    }

    let doc = parse("<flag>yes</flag>").unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    assert!(!validator.validate(&doc).is_empty());
}

#[test]
fn test_validate_complex_type_sequence() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="person">
            <xs:complexType>
                <xs:sequence>
                    <xs:element name="name" type="xs:string"/>
                    <xs:element name="age" type="xs:integer"/>
                </xs:sequence>
            </xs:complexType>
        </xs:element>
    </xs:schema>
    "#;

    let doc_xml = "<person><name>Alice</name><age>30</age></person>";
    let schema = parse(schema_xml).unwrap();
    let doc = parse(doc_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let errors = validator.validate(&doc);
    assert!(errors.is_empty(), "Errors: {:?}", errors);
}

#[test]
fn test_validate_required_attribute() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="item">
            <xs:complexType>
                <xs:sequence/>
                <xs:attribute name="id" type="xs:string" use="required"/>
            </xs:complexType>
        </xs:element>
    </xs:schema>
    "#;

    let schema = parse(schema_xml).unwrap();

    // Missing required attribute
    let doc = parse("<item/>").unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let errors = validator.validate(&doc);
    assert!(!errors.is_empty());

    // With required attribute
    let doc = parse(r#"<item id="123"/>"#).unwrap();
    let errors = validator.validate(&doc);
    assert!(errors.is_empty(), "Errors: {:?}", errors);
}

#[test]
fn test_validate_min_max_inclusive() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="score">
            <xs:simpleType>
                <xs:restriction base="xs:integer">
                    <xs:minInclusive value="0"/>
                    <xs:maxInclusive value="100"/>
                </xs:restriction>
            </xs:simpleType>
        </xs:element>
    </xs:schema>
    "#;

    let schema = parse(schema_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    let doc = parse("<score>50</score>").unwrap();
    assert!(validator.validate(&doc).is_empty());

    let doc = parse("<score>150</score>").unwrap();
    assert!(!validator.validate(&doc).is_empty());

    let doc = parse("<score>-1</score>").unwrap();
    assert!(!validator.validate(&doc).is_empty());
}

#[test]
fn test_validate_enumeration() {
    let schema_xml = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="color">
            <xs:simpleType>
                <xs:restriction base="xs:string">
                    <xs:enumeration value="red"/>
                    <xs:enumeration value="green"/>
                    <xs:enumeration value="blue"/>
                </xs:restriction>
            </xs:simpleType>
        </xs:element>
    </xs:schema>
    "#;

    let schema = parse(schema_xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    let doc = parse("<color>red</color>").unwrap();
    assert!(validator.validate(&doc).is_empty());

    let doc = parse("<color>yellow</color>").unwrap();
    assert!(!validator.validate(&doc).is_empty());
}

#[test]
fn test_simple_content_value_cycle_guard_handles_independent_and_inline_links() {
    use super::types::{ContentModel, TypeDef, TypeRef};

    // The value traversal follows the content reference, which is a separate
    // field from base_type. Exercise its termination backstop directly, with the
    // base_type chain cleared so the earlier cycle check cannot fire first.
    for inline in [false, true] {
        let schema = parse(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="A"><xs:simpleContent>
            <xs:extension base="A"/>
          </xs:simpleContent></xs:complexType>
          <xs:element name="r" type="A"/>
        </xs:schema>"#,
        )
        .unwrap();
        let mut validator = XsdValidator::from_schema(&schema).unwrap();
        let TypeDef::Complex(ct) = validator.types.get_mut(&(None, "A".into())).unwrap() else {
            panic!("expected complex type");
        };
        ct.base_type = None;
        if inline {
            ct.content = ContentModel::SimpleContent(Box::new(TypeRef::Inline(
                std::sync::Arc::new(TypeDef::Complex(ct.clone())),
            )));
        }
        let errors = validator.validate(&parse("<r>12.50</r>").unwrap());
        assert!(
            errors
                .iter()
                .any(|e| e.message == "Complex type derivation cycle detected"),
            "inline={inline}: {errors:?}"
        );
    }
}

#[test]
fn test_simple_type_chain_shares_inherited_facets_without_quadratic_copying() {
    use super::types::TypeDef;

    // Regression (PR #79 review): a chain of N restrictions adding one facet
    // each must retain O(N) total facets (via base_type_ref links) rather than
    // flattening O(N^2) copies of ancestor facets into every derived type.
    const N: usize = 200;
    let mut xml = String::from(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">"#);
    xml.push_str(
        r#"<xs:simpleType name="T0"><xs:restriction base="xs:integer"><xs:minInclusive value="1"/></xs:restriction></xs:simpleType>"#,
    );
    for i in 1..N {
        xml.push_str(&format!(
            r#"<xs:simpleType name="T{i}"><xs:restriction base="T{prev}"><xs:minInclusive value="{min}"/></xs:restriction></xs:simpleType>"#,
            prev = i - 1,
            min = i + 1
        ));
    }
    xml.push_str(&format!(
        r#"<xs:simpleType name="L"><xs:list itemType="T{last}"/></xs:simpleType>"#,
        last = N - 1
    ));
    xml.push_str(&format!(
        r#"<xs:element name="val" type="T{last}"/>"#,
        last = N - 1
    ));
    xml.push_str(r#"<xs:element name="list" type="L"/>"#);
    xml.push_str("</xs:schema>");

    let schema = parse(&xml).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    let total_facets: usize = validator
        .types
        .values()
        .map(|td| match td {
            TypeDef::Simple(st) => st.facets.len() + st.item_facets.len(),
            TypeDef::Complex(_) => 0,
        })
        .sum();
    // Each T0..T_{N-1} holds only its own single facet; L holds 0 copied item facets.
    assert_eq!(
        total_facets, N,
        "expected linear O(N) facet storage ({N}), got {total_facets}"
    );

    assert!(validator
        .validate(&parse(&format!("<val>{N}</val>")).unwrap())
        .is_empty());
    assert!(!validator
        .validate(&parse(&format!("<val>{}</val>", N - 1)).unwrap())
        .is_empty());
    assert!(validator
        .validate(&parse(&format!("<list>{N} {}</list>", N + 5)).unwrap())
        .is_empty());
    assert!(!validator
        .validate(&parse(&format!("<list>{N} {}</list>", N - 1)).unwrap())
        .is_empty());
}

#[test]
fn test_nested_inline_complex_type_extensions_stay_linear() {
    // 28 nested inline complex types each extending a base sequence would
    // require 2^28 (~268M) particle clones without Arc-shared inline types.
    const DEPTH: usize = 28;
    let mut xsd = String::from(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base">
            <xs:sequence><xs:element name="b" type="xs:string" minOccurs="0"/></xs:sequence>
          </xs:complexType>
          <xs:element name="root">"#,
    );
    for d in 0..DEPTH {
        xsd.push_str(&format!(
            r#"<xs:complexType><xs:complexContent><xs:extension base="Base"><xs:sequence><xs:element name="n{d}">"#
        ));
    }
    xsd.push_str(r#"<xs:simpleType><xs:restriction base="xs:int"/></xs:simpleType>"#);
    for _ in 0..DEPTH {
        xsd.push_str(
            r#"</xs:element></xs:sequence></xs:extension></xs:complexContent></xs:complexType>"#,
        );
    }
    xsd.push_str(r#"</xs:element></xs:schema>"#);

    let schema = crate::Parser::new()
        .with_max_depth(256)
        .parse(&xsd)
        .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    let mut xml = String::from("<root>");
    for d in 0..DEPTH {
        xml.push_str(&format!("<b/><n{d}>"));
    }
    xml.push_str("42");
    for d in (0..DEPTH).rev() {
        xml.push_str(&format!("</n{d}>"));
    }
    xml.push_str("</root>");
    assert!(validator.validate(&parse(&xml).unwrap()).is_empty());
}

#[test]
fn test_explicit_xsi_and_qualified_xmlns_attribute_declarations_enforced() {
    let xsd = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
               xmlns:p="urn:p"
               xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
               targetNamespace="urn:p"
               attributeFormDefault="qualified">
      <xs:attribute name="xmlns" type="xs:int"/>
      <xs:element name="root">
        <xs:complexType>
          <xs:attribute ref="p:xmlns" use="required"/>
          <xs:attribute name="schemaLocation" type="xs:int" use="optional"/>
        </xs:complexType>
      </xs:element>
    </xs:schema>"#;
    let schema = parse(xsd).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    // Valid: required p:xmlns present with valid xs:int
    let ok = parse(r#"<p:root xmlns:p="urn:p" p:xmlns="7"/>"#).unwrap();
    assert!(validator.validate(&ok).is_empty());

    // Invalid: required p:xmlns present with non-integer value must fail type check
    let bad_val = parse(r#"<p:root xmlns:p="urn:p" p:xmlns="not-an-int"/>"#).unwrap();
    assert!(
        !validator.validate(&bad_val).is_empty(),
        "explicitly declared p:xmlns must be type-validated"
    );

    // Invalid: required p:xmlns missing must report missing required attribute
    let missing = parse(r#"<p:root xmlns:p="urn:p"/>"#).unwrap();
    assert!(
        !validator.validate(&missing).is_empty(),
        "missing required p:xmlns must be reported"
    );

    // Explicit xsi:schemaLocation ref: must be matched & validated when declared.
    let xsd_xsi = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
               xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
      <xs:element name="root">
        <xs:complexType>
          <xs:attribute ref="xsi:schemaLocation" use="required"/>
        </xs:complexType>
      </xs:element>
    </xs:schema>"#;
    let schema_xsi = parse(xsd_xsi).unwrap();
    let mut val_xsi = XsdValidator::from_schema(&schema_xsi).unwrap();
    // Register global xsi:schemaLocation as xs:int to prove explicit ref is validated.
    val_xsi.global_attributes.insert(
        (
            Some(super::XSI_NAMESPACE.to_string()),
            "schemaLocation".to_string(),
        ),
        super::types::AttributeDecl {
            name: "schemaLocation".to_string(),
            namespace: Some(super::XSI_NAMESPACE.to_string()),
            type_ref: super::types::TypeRef::BuiltIn(super::types::BuiltInType::Int),
            required: false,
            prohibited: false,
            default: None,
            qualified: true,
            is_ref: false,
        },
    );
    val_xsi.finalize_validation_caches();

    let ok_xsi = parse(
        r#"<root xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="123"/>"#,
    )
    .unwrap();
    assert!(
        val_xsi.validate(&ok_xsi).is_empty(),
        "present required xsi:schemaLocation must satisfy use='required'"
    );
    let bad_xsi =
        parse(r#"<root xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="nope"/>"#)
            .unwrap();
    assert!(
        !val_xsi.validate(&bad_xsi).is_empty(),
        "invalid value on explicitly declared xsi:schemaLocation must fail validation"
    );
}
