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
    use super::types::{ContentModel, TypeRef};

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
            // The copy must not carry over the cache (with its base-type
            // cycle flag) built for the original declaration.
            let mut inner = ct.clone();
            inner.cache = std::sync::OnceLock::new();
            ct.content = ContentModel::SimpleContent(Box::new(TypeRef::Inline(
                std::sync::Arc::new(TypeDef::Complex(inner)),
            )));
        }
        // `from_schema` indexed and cached the original declaration; without a
        // refresh validation would still use it and stop at the base-type
        // cycle it already detected, never reaching the value-reference guard.
        validator.finalize_validation_caches();
        assert!(
            !complex_cache(&validator, "A").has_cycle,
            "inline={inline}: the base-type cycle check must not fire first"
        );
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

/// Build `<xs:complexType name="T{i}">` for `i in 0..n`, each extending the
/// previous one with one more element and one more attribute.
fn extension_chain_schema(n: usize) -> String {
    let mut xsd = String::from(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="T0">
            <xs:sequence><xs:element name="e0" type="xs:int"/></xs:sequence>
            <xs:attribute name="a0" type="xs:int" use="required"/>
          </xs:complexType>"#,
    );
    for i in 1..n {
        xsd.push_str(&format!(
            r#"<xs:complexType name="T{i}"><xs:complexContent><xs:extension base="T{p}">
                 <xs:sequence><xs:element name="e{i}" type="xs:int" minOccurs="0"/></xs:sequence>
                 <xs:attribute name="a{i}" type="xs:int"/>
               </xs:extension></xs:complexContent></xs:complexType>"#,
            p = i - 1
        ));
    }
    xsd.push_str(&format!(
        r#"<xs:element name="root" type="T{}"/><xs:element name="mid" type="T{}"/></xs:schema>"#,
        n - 1,
        n / 2
    ));
    xsd
}

use super::types::{ParticleKind, TypeDef};

fn complex_cache<'v>(
    validator: &'v XsdValidator,
    name: &str,
) -> &'v super::types::ComplexTypeCache {
    match validator.types.get(&(None, name.to_string())) {
        Some(TypeDef::Complex(ct)) => ct.cache.get().expect("cache built at schema compile"),
        _ => panic!("complex type {name} not found"),
    }
}

#[test]
fn test_long_extension_chain_compiles_iteratively_and_shares_inherited_segments() {
    // PR #83: caches were resolved by recursing along the whole derivation
    // chain for every type (stack overflow on a long chain, here on the 2 MiB
    // test thread) and each type kept a flattened copy of everything it
    // inherits (O(N^2) particles and attributes for a chain of N).
    const N: usize = 3_000;
    let xsd = extension_chain_schema(N);
    let schema = parse(&xsd).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    // Every type stores only what it adds and shares the rest with its base.
    let mut own_particles = 0usize;
    let mut own_attrs = 0usize;
    for i in 1..N {
        let cache = complex_cache(&validator, &format!("T{i}"));
        let base = complex_cache(&validator, &format!("T{}", i - 1));
        let particles = cache.effective_particles.as_ref().unwrap();
        assert_eq!(particles.len(), i + 1);
        assert_eq!(cache.effective_attributes.len(), i + 1);
        assert!(cache.has_required_attr);
        assert!(cache
            .effective_attributes
            .shares_base(&base.effective_attributes));
        if i > 1 {
            assert!(particles.shares_base(base.effective_particles.as_ref().unwrap()));
        }
        own_particles += particles.own_len();
        own_attrs += cache.effective_attributes.own_len();
    }
    assert_eq!(own_particles, N - 1);
    assert_eq!(own_attrs, N - 1);

    // Validation walks the shared segments in base-first order.
    let mut ok = String::from("<root a0=\"1\"");
    ok.push_str(&format!(" a{}=\"7\" a{}=\"9\"><e0>1</e0>", N / 3, N - 1));
    for i in (1..N).step_by(7) {
        ok.push_str(&format!("<e{i}>{i}</e{i}>"));
    }
    ok.push_str("</root>");
    assert_eq!(validator.validate(&parse(&ok).unwrap()), Vec::new());

    // Inherited required attribute, inherited attribute type, element order
    // and an inherited element's type are all still enforced.
    let missing = parse("<root><e0>1</e0></root>").unwrap();
    let errors = validator.validate(&missing);
    assert!(
        errors
            .iter()
            .any(|e| e.message == "Required attribute 'a0' is missing"),
        "{errors:?}"
    );
    let bad_attr = format!("<root a0=\"1\" a{}=\"x\"><e0>1</e0></root>", N / 2);
    assert_eq!(validator.validate(&parse(&bad_attr).unwrap()).len(), 1);
    let unknown_attr = format!("<mid a0=\"1\" a{}=\"1\"><e0>1</e0></mid>", N - 1);
    assert_eq!(
        validator.validate(&parse(&unknown_attr).unwrap()).len(),
        1,
        "attribute of a derived type"
    );
    let out_of_order = parse("<root a0=\"1\"><e0>1</e0><e9>1</e9><e3>1</e3></root>").unwrap();
    let errors = validator.validate(&out_of_order);
    assert!(
        errors
            .iter()
            .any(|e| e.message == "Unexpected element 'e3' in sequence"),
        "{errors:?}"
    );
    let bad_child = parse("<root a0=\"1\"><e0>1</e0><e5>nope</e5></root>").unwrap();
    assert_eq!(validator.validate(&bad_child).len(), 1);

    // Dropping the validator unlinks the shared chain without recursion.
    drop(validator);
}

#[test]
fn test_extension_caches_match_flattened_inheritance_semantics() {
    // Extension, restriction (override / prohibit / inherit), wildcard union,
    // a non-sequence base and an extension of an empty base.
    let xsd = r###"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Base">
        <xs:sequence><xs:element name="a" type="xs:int"/></xs:sequence>
        <xs:attribute name="x" type="xs:int"/>
        <xs:attribute name="y" type="xs:int" use="required"/>
        <xs:anyAttribute namespace="urn:one" processContents="skip"/>
      </xs:complexType>
      <xs:complexType name="Ext"><xs:complexContent><xs:extension base="Base">
        <xs:sequence><xs:element name="b" type="xs:int" maxOccurs="2"/></xs:sequence>
        <xs:attribute name="z" type="xs:int"/>
        <xs:anyAttribute namespace="urn:two" processContents="skip"/>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:complexType name="Ext2"><xs:complexContent><xs:extension base="Ext"><xs:sequence/></xs:extension></xs:complexContent></xs:complexType>
      <xs:complexType name="Ext3"><xs:complexContent><xs:extension base="Ext2">
        <xs:sequence><xs:element name="c" type="xs:int" minOccurs="0"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:complexType name="Restr"><xs:complexContent><xs:restriction base="Ext">
        <xs:sequence><xs:element name="a" type="xs:int"/><xs:element name="b" type="xs:int"/></xs:sequence>
        <xs:attribute name="x" type="xs:int" use="prohibited"/>
        <xs:attribute name="z" type="xs:int" use="required"/>
      </xs:restriction></xs:complexContent></xs:complexType>
      <xs:complexType name="Empty"/>
      <xs:complexType name="FromEmpty"><xs:complexContent><xs:extension base="Empty">
        <xs:sequence><xs:element name="only" type="xs:int"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:complexType name="ChoiceBase"><xs:choice><xs:element name="p"/><xs:element name="q"/></xs:choice></xs:complexType>
      <xs:complexType name="FromChoice"><xs:complexContent><xs:extension base="ChoiceBase">
        <xs:sequence><xs:element name="r" type="xs:int"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:element name="ext" type="Ext"/>
      <xs:element name="ext3" type="Ext3"/>
      <xs:element name="restr" type="Restr"/>
      <xs:element name="fromEmpty" type="FromEmpty"/>
      <xs:element name="inline"><xs:complexType><xs:complexContent><xs:extension base="Ext">
        <xs:sequence><xs:element name="d"><xs:complexType><xs:complexContent>
          <xs:extension base="Base"><xs:attribute name="deep" type="xs:int" use="required"/></xs:extension>
        </xs:complexContent></xs:complexType></xs:element></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
    </xs:schema>"###;
    let validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    let names = |list: &super::types::SegList<super::types::AttributeDecl>| -> Vec<String> {
        list.segments().iter().map(|a| a.name.clone()).collect()
    };
    let particles = |name: &str| -> Option<Vec<String>> {
        complex_cache(&validator, name)
            .effective_particles
            .as_ref()
            .map(|list| {
                list.segments()
                    .iter()
                    .map(|p| match &p.kind {
                        ParticleKind::Element(decl) => decl.name.clone(),
                        _ => "?".to_string(),
                    })
                    .collect()
            })
    };
    assert_eq!(
        names(&complex_cache(&validator, "Ext").effective_attributes),
        ["x", "y", "z"]
    );
    assert_eq!(
        names(&complex_cache(&validator, "Restr").effective_attributes),
        ["y", "z"]
    );
    assert_eq!(particles("Base"), None);
    assert_eq!(particles("Ext").unwrap(), ["a", "b"]);
    assert_eq!(particles("Ext2").unwrap(), ["a", "b"]);
    assert_eq!(particles("Ext3").unwrap(), ["a", "b", "c"]);
    assert_eq!(particles("Restr"), None);
    assert_eq!(particles("FromEmpty").unwrap(), ["only"]);
    assert_eq!(particles("FromChoice"), None);
    // An extension that adds nothing shares its base's lists outright.
    let (ext, ext2) = (
        complex_cache(&validator, "Ext"),
        complex_cache(&validator, "Ext2"),
    );
    assert!(std::sync::Arc::ptr_eq(
        ext.effective_particles.as_ref().unwrap(),
        ext2.effective_particles.as_ref().unwrap()
    ));
    assert!(std::sync::Arc::ptr_eq(
        &ext.effective_attributes,
        &ext2.effective_attributes
    ));

    let check = |xml: &str, valid: bool| {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml}: {errors:?}");
    };
    check(r#"<ext y="1"><a>1</a><b>2</b><b>3</b></ext>"#, true);
    check(
        r#"<ext y="1" z="2" x="3" xmlns:o="urn:one" o:k="v" xmlns:t="urn:two" t:k="v"><a>1</a><b>2</b></ext>"#,
        true,
    );
    check(
        r#"<ext y="1" xmlns:n="urn:three" n:k="v"><a>1</a><b>2</b></ext>"#,
        false,
    );
    check(r#"<ext><a>1</a><b>2</b></ext>"#, false); // required y missing
    check(r#"<ext y="1"><b>2</b></ext>"#, false); // inherited a missing, b unexpected
    check(r#"<ext3 y="1"><a>1</a><b>2</b><c>3</c></ext3>"#, true);
    check(r#"<ext3 y="1"><a>1</a><c>3</c><b>2</b></ext3>"#, false);
    check(r#"<restr y="1" z="2"><a>1</a><b>2</b></restr>"#, true);
    check(
        r#"<restr y="1" z="2" x="3"><a>1</a><b>2</b></restr>"#,
        false,
    ); // x prohibited
    check(r#"<restr y="1"><a>1</a><b>2</b></restr>"#, false); // z required
    check(r#"<fromEmpty><only>1</only></fromEmpty>"#, true);
    check(r#"<fromEmpty/>"#, false);
    check(
        r#"<inline y="1"><a>1</a><b>2</b><d y="1" deep="2"><a>1</a></d></inline>"#,
        true,
    );
    check(
        r#"<inline y="1"><a>1</a><b>2</b><d y="1"><a>1</a></d></inline>"#,
        false,
    ); // deep required
    check(
        r#"<inline y="1"><a>1</a><b>2</b><d y="x" deep="2"><a>1</a></d></inline>"#,
        false,
    ); // inherited attribute type
}

#[test]
fn test_derivation_cycles_are_detected_without_recursion() {
    // A long cycle plus a long chain leading into it.
    const N: usize = 3_000;
    let mut xsd = String::from(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">"#);
    for i in 0..N {
        xsd.push_str(&format!(
            r#"<xs:complexType name="C{i}"><xs:complexContent><xs:extension base="C{}"/></xs:complexContent></xs:complexType>"#,
            (i + 1) % N
        ));
        xsd.push_str(&format!(
            r#"<xs:complexType name="L{i}"><xs:complexContent><xs:extension base="{}"/></xs:complexContent></xs:complexType>"#,
            if i == 0 { "C7".to_string() } else { format!("L{}", i - 1) }
        ));
    }
    xsd.push_str(r#"<xs:complexType name="Ok"><xs:sequence/></xs:complexType>"#);
    xsd.push_str(r#"<xs:element name="c" type="C0"/><xs:element name="l" type="L2999"/><xs:element name="ok" type="Ok"/></xs:schema>"#);
    let validator = match XsdValidator::from_schema(&parse(&xsd).unwrap()) {
        Ok(v) => v,
        // Rejecting a cyclic schema at compile time is equally fine.
        Err(_) => return,
    };
    for name in ["C0", "C1500", "L0", "L2999"] {
        assert!(complex_cache(&validator, name).has_cycle, "{name}");
    }
    assert!(!complex_cache(&validator, "Ok").has_cycle);
    for xml in ["<c/>", "<l/>"] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert!(
            errors
                .iter()
                .any(|e| e.message == "Complex type derivation cycle detected"),
            "{xml}: {errors:?}"
        );
    }
    assert!(validator.validate(&parse("<ok/>").unwrap()).is_empty());
}

#[test]
fn test_batched_choice_reports_errors_in_document_order() {
    // PR #83: the batched (parallel) choice path appended occurrence errors
    // after all child errors, while serial validation reports each one before
    // validating the next alternative's children.
    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="root"><xs:complexType>
        <xs:choice maxOccurs="unbounded">
          <xs:element name="pair" type="xs:int" minOccurs="2" maxOccurs="2"/>
          <xs:element name="one" type="xs:int"/>
        </xs:choice>
      </xs:complexType></xs:element>
    </xs:schema>"#;
    let validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    // One child per line, so document order is line order.
    let build = |children: usize| {
        let mut xml = String::from("<root>\n");
        for i in 0..children {
            match i % 10 {
                // A lone <pair> (occurrence error) with an invalid value.
                3 => xml.push_str("<pair>bad</pair>\n"),
                // A complete, valid run of two.
                6 => xml.push_str("<pair>1</pair><pair>2</pair>\n"),
                // An invalid <one>.
                8 => xml.push_str("<one>bad</one>\n"),
                _ => xml.push_str(&format!("<one>{i}</one>\n")),
            }
        }
        xml.push_str("</root>");
        xml
    };
    let summarize = |xml: &str| -> Vec<(usize, bool)> {
        validator
            .validate(&parse(xml).unwrap())
            .iter()
            .map(|e| {
                (
                    e.line.unwrap(),
                    e.message.starts_with("Expected at least 2"),
                )
            })
            .collect()
    };

    // Below the batching threshold validation is serial: the reference order.
    let serial = summarize(&build(40));
    assert_eq!(serial.len(), 4 * 3);
    assert!(serial.windows(2).all(|w| w[0].0 <= w[1].0), "{serial:?}");
    // Within a short run: the child's own error first, then the occurrence error.
    assert_eq!(&serial[..3], &[(5, false), (5, true), (10, false)]);

    // Above it the batched path must report the very same sequence.
    for children in [64, 200, 1_000] {
        let batched = summarize(&build(children));
        let lone_pairs = (0..children).filter(|i| i % 10 == 3).count();
        let bad_ones = (0..children).filter(|i| i % 10 == 8).count();
        assert_eq!(batched.len(), lone_pairs * 2 + bad_ones);
        assert!(
            batched.windows(2).all(|w| w[0].0 <= w[1].0),
            "errors out of document order for {children} children: {:?}",
            &batched[..batched.len().min(12)]
        );
        assert_eq!(&batched[..serial.len()], &serial[..], "{children} children");
    }
}

#[test]
fn test_parallel_batch_errors_match_serial_validation_exactly() {
    // PR #83 review: the error-order test above never reaches the worker
    // threads, because an occurrence error splits the matched jobs every ~11
    // children, below the 64-job spawn threshold. Here every run of matches
    // between two structural errors is far longer than the threshold, child
    // errors land in every worker chunk, and the worker count is injected so
    // the threaded path also runs on single-core CI.
    use std::sync::atomic::Ordering;

    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="root"><xs:complexType>
        <xs:choice maxOccurs="unbounded">
          <xs:element name="pair" type="xs:int" minOccurs="2" maxOccurs="2"/>
          <xs:element name="one" maxOccurs="unbounded"><xs:complexType>
            <xs:sequence><xs:element name="v" type="xs:int" maxOccurs="unbounded"/></xs:sequence>
            <xs:attribute name="id" type="xs:int" use="required"/>
          </xs:complexType></xs:element>
        </xs:choice>
      </xs:complexType></xs:element>
    </xs:schema>"#;
    let mut validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    let mut xml = String::from("<root>\n");
    let mut expected_child_errors = 0usize;
    for block in 0..5 {
        for i in 0..300 {
            match (i + block) % 13 {
                // Invalid attribute value.
                2 => {
                    xml.push_str("<one id=\"x\"><v>1</v></one>\n");
                    expected_child_errors += 1;
                }
                // Missing required attribute and an invalid nested value.
                7 => {
                    xml.push_str("<one><v>1</v><v>bad</v></one>\n");
                    expected_child_errors += 2;
                }
                _ => xml.push_str(&format!("<one id=\"{i}\"><v>{i}</v></one>\n")),
            }
        }
        // A structural (occurrence) error between two long runs, whose own
        // child is invalid too.
        xml.push_str("<pair>bad</pair>\n");
        expected_child_errors += 1;
    }
    xml.push_str("</root>");
    let doc = parse(&xml).unwrap();

    let mut run = |threads: usize| -> Vec<(String, Option<usize>, Option<usize>)> {
        validator.validation_threads = threads;
        validator
            .validate(&doc)
            .into_iter()
            .map(|e| (e.message, e.line, e.column))
            .collect()
    };
    let batches_before = super::validation::PARALLEL_BATCHES.load(Ordering::Relaxed);
    let serial = run(1);
    assert_eq!(
        super::validation::PARALLEL_BATCHES.load(Ordering::Relaxed),
        batches_before,
        "a single worker must validate serially"
    );
    assert_eq!(serial.len(), expected_child_errors + 5);
    assert_eq!(
        serial
            .iter()
            .filter(|e| e.0.starts_with("Expected at least 2"))
            .count(),
        5
    );
    let lines: Vec<usize> = serial.iter().map(|e| e.1.unwrap()).collect();
    assert!(lines.windows(2).all(|w| w[0] <= w[1]), "serial order");
    // Errors are spread over the whole of each 300-child run, so each of the
    // (up to 4) worker chunks of a run reports some.
    for quarter in 0..4 {
        let (lo, hi) = (2 + quarter * 75, 2 + (quarter + 1) * 75);
        assert!(lines.iter().any(|&l| l >= lo && l < hi), "chunk {quarter}");
    }

    for threads in [2, 3, 4] {
        let before = super::validation::PARALLEL_BATCHES.load(Ordering::Relaxed);
        let threaded = run(threads);
        assert!(
            super::validation::PARALLEL_BATCHES.load(Ordering::Relaxed) >= before + 5,
            "threads={threads}: the worker path was not taken for every run"
        );
        assert_eq!(threaded, serial, "threads={threads}");
    }
}

#[test]
fn test_duplicate_attribute_uses_from_attribute_groups_are_cached_once() {
    // PR #83 review: two attribute groups contributing the same required
    // attribute left two uses in the type's cache; validation marked only the
    // first one present and reported the attribute missing on a valid document.
    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:attributeGroup name="g1">
        <xs:attribute name="id" type="xs:int" use="required"/>
        <xs:attribute name="a" type="xs:string"/>
      </xs:attributeGroup>
      <xs:attributeGroup name="g2">
        <xs:attribute name="id" type="xs:int" use="required"/>
        <xs:attribute name="b" type="xs:string"/>
      </xs:attributeGroup>
      <xs:complexType name="Plain">
        <xs:attributeGroup ref="g1"/>
        <xs:attributeGroup ref="g2"/>
      </xs:complexType>
      <xs:complexType name="Base">
        <xs:sequence/>
        <xs:attribute name="base" type="xs:string"/>
      </xs:complexType>
      <xs:complexType name="Derived"><xs:complexContent><xs:extension base="Base">
        <xs:attributeGroup ref="g1"/>
        <xs:attributeGroup ref="g2"/>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:element name="plain" type="Plain"/>
      <xs:element name="derived" type="Derived"/>
      <xs:element name="inline"><xs:complexType>
        <xs:attributeGroup ref="g1"/>
        <xs:attributeGroup ref="g2"/>
      </xs:complexType></xs:element>
    </xs:schema>"#;
    let validator = match XsdValidator::from_schema(&parse(xsd).unwrap()) {
        Ok(v) => v,
        // Rejecting the duplicate use at schema compile time is fine too.
        Err(_) => return,
    };
    for name in ["Plain", "Derived"] {
        let cache = complex_cache(&validator, name);
        let segs = cache.effective_attributes.segments();
        let mut names: Vec<&str> = segs.iter().map(|a| a.name.as_str()).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(
            names.len(),
            total,
            "{name} caches a duplicate attribute use"
        );
        assert_eq!(cache.effective_attributes.len(), total);
    }
    for elem in ["plain", "derived", "inline"] {
        let errors =
            |attrs: &str| validator.validate(&parse(&format!("<{elem}{attrs}/>")).unwrap());
        assert!(
            errors(r#" id="1""#).is_empty(),
            "{elem}: {:?}",
            errors(r#" id="1""#)
        );
        assert!(errors(r#" id="1" a="x" b="y""#).is_empty(), "{elem}");
        let missing = errors(r#" a="x""#);
        assert_eq!(missing.len(), 1, "{elem}: {missing:?}");
        assert_eq!(missing[0].message, "Required attribute 'id' is missing");
        assert_eq!(errors("").len(), 1, "{elem}");
        assert_eq!(errors(r#" id="x""#).len(), 1, "{elem}");
    }
}

#[test]
fn test_inline_type_extending_its_container_does_not_leak_the_schema() {
    // PR #83 review: a named type containing a child whose inline type extends
    // that same named type formed a reference cycle (base particles own the
    // inline type, whose cache owned the base particles), so nothing was freed
    // when the validator was dropped.
    use super::types::{ContentModel, TypeRef};

    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="T">
        <xs:sequence>
          <xs:element name="c" minOccurs="0"><xs:complexType><xs:complexContent>
            <xs:extension base="T"><xs:sequence>
              <xs:element name="d" type="xs:int" minOccurs="0"/>
              <xs:element name="deep" minOccurs="0"><xs:complexType><xs:complexContent>
                <xs:extension base="T">
                  <xs:sequence><xs:element name="e" type="xs:int" minOccurs="0"/></xs:sequence>
                  <xs:attribute name="k" type="xs:int" use="required"/>
                </xs:extension>
              </xs:complexContent></xs:complexType></xs:element>
            </xs:sequence></xs:extension>
          </xs:complexContent></xs:complexType></xs:element>
        </xs:sequence>
      </xs:complexType>
      <xs:element name="t" type="T"/>
    </xs:schema>"#;
    let validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    let inline = match validator.types.get(&(None, "T".to_string())) {
        Some(TypeDef::Complex(ct)) => match &ct.content {
            ContentModel::Sequence(particles, _, _) => match &particles[0].kind {
                ParticleKind::Element(decl) => match &decl.type_ref {
                    TypeRef::Inline(td) => std::sync::Arc::clone(td),
                    other => panic!("expected an inline type, got {other:?}"),
                },
                other => panic!("expected an element particle, got {other:?}"),
            },
            other => panic!("expected a sequence, got {other:?}"),
        },
        _ => panic!("complex type T not found"),
    };
    let TypeDef::Complex(inline_ct) = &*inline else {
        panic!("expected an inline complex type");
    };
    // Caches holding particles live in the validator, not on the inline type.
    assert!(inline_ct.cache.get().is_none());
    assert!(validator
        .inline_caches
        .contains_key(&XsdValidator::inline_cache_key(inline_ct)));
    assert_eq!(validator.inline_caches.len(), 2);
    let weak = std::sync::Arc::downgrade(&inline);
    drop(inline);

    // The table-backed caches validate like any other.
    let check = |xml: &str, valid: bool| {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml}: {errors:?}");
    };
    check("<t/>", true);
    check("<t><c/></t>", true);
    check(
        "<t><c><c><c/><d>3</d></c><d>1</d><deep k=\"2\"><c/><e>4</e></deep></c></t>",
        true,
    );
    check("<t><c><deep k=\"2\"><e>x</e></deep></c></t>", false);
    check("<t><c><d>x</d></c></t>", false);
    check("<t><c><d>1</d><c/></c></t>", false); // inherited particles come first
    check("<t><c><deep/></c></t>", false); // required attribute of the nested type
    check("<t><d>1</d></t>", false);

    assert!(weak.upgrade().is_some());
    drop(validator);
    assert!(
        weak.upgrade().is_none(),
        "the inline type outlived its validator: reference cycle"
    );
}
