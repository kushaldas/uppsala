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
            <xs:extension base="xs:decimal"/>
          </xs:simpleContent></xs:complexType>
          <xs:element name="r" type="A"/>
        </xs:schema>"#,
        )
        .unwrap();
        let mut validator = XsdValidator::from_schema(&schema).unwrap();
        let TypeDef::Complex(ct) = validator.types.get_mut(&(None, "A".into())).unwrap() else {
            panic!("expected complex type");
        };
        // ct-props-correct 3 rejects cycles during construction. Inject
        // only a value-reference cycle after building an acyclic schema.
        ct.base_type = None;
        ct.content = ContentModel::SimpleContent(Box::new(TypeRef::Named(None, "A".into())));
        if inline {
            // The copy must not carry over the cache (with its base-type
            // cycle flag) built for the original declaration.
            let mut inner = ct.clone();
            inner.cache = std::sync::OnceLock::new();
            ct.content = ContentModel::SimpleContent(Box::new(TypeRef::Inline(
                std::sync::Arc::new(TypeDef::Complex(inner)),
            )));
        }
        // Recompute the cache for the modified declaration.
        validator.finalize_validation_caches().unwrap();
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
            TypeDef::Simple(st) => {
                st.facets.len() + st.inline_item.as_ref().map_or(0, |item| item.facets.len())
            }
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
fn test_explicit_xsi_and_qualified_attribute_declarations_enforced() {
    let xsd = r#"
    <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
               xmlns:p="urn:p"
               xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
               targetNamespace="urn:p"
               attributeFormDefault="qualified">
      <xs:attribute name="count" type="xs:int"/>
      <xs:element name="root">
        <xs:complexType>
          <xs:attribute ref="p:count" use="required"/>
          <xs:attribute name="schemaLocation" type="xs:int" use="optional"/>
        </xs:complexType>
      </xs:element>
    </xs:schema>"#;
    let schema = parse(xsd).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();

    // Valid: required p:count present with valid xs:int
    let ok = parse(r#"<p:root xmlns:p="urn:p" p:count="7"/>"#).unwrap();
    assert!(validator.validate(&ok).is_empty());

    // Invalid: required p:count present with non-integer value must fail type check
    let bad_val = parse(r#"<p:root xmlns:p="urn:p" p:count="not-an-int"/>"#).unwrap();
    assert!(
        !validator.validate(&bad_val).is_empty(),
        "explicitly declared p:count must be type-validated"
    );

    // Invalid: required p:count missing must report missing required attribute
    let missing = parse(r#"<p:root xmlns:p="urn:p"/>"#).unwrap();
    assert!(
        !validator.validate(&missing).is_empty(),
        "missing required p:count must be reported"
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
            origin: std::sync::Arc::new(()),
            name: "schemaLocation".to_string(),
            namespace: Some(super::XSI_NAMESPACE.to_string()),
            type_ref: super::types::TypeRef::BuiltIn(super::types::BuiltInType::Int),
            required: false,
            inheritable: None,
            prohibited: false,
            value_constraint: None,
            qualified: true,
            is_ref: false,
        },
    );
    val_xsi.finalize_validation_caches().unwrap();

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

    let names = |list: &super::types::EffectiveAttrs| -> Vec<String> {
        let mut out = Vec::new();
        list.for_each_active(|a| out.push(a.name.clone()));
        out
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
                        ParticleKind::Choice(_) => "choice".to_string(),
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
    assert_eq!(particles("FromChoice").unwrap(), ["choice", "r"]);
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
    let batches_before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
    let collected_before = super::validation::BATCH_COLLECTED.with(|c| c.get());
    let serial = run(1);
    assert_eq!(
        super::validation::PARALLEL_BATCHES.with(|c| c.get()),
        batches_before,
        "a single worker must validate serially"
    );
    assert_eq!(
        super::validation::BATCH_COLLECTED.with(|c| c.get()),
        collected_before,
        "a single worker must skip child batching completely"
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
        let before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
        let threaded = run(threads);
        assert!(
            super::validation::PARALLEL_BATCHES.with(|c| c.get()) == before + 1,
            "threads={threads}: expected one worker team across all five runs"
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
        let mut names: Vec<String> = Vec::new();
        cache
            .effective_attributes
            .for_each_active(|a| names.push(a.name.clone()));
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

#[test]
fn test_long_extension_chain_shares_inherited_wildcard_unions() {
    // PR #83 review (#4901016391): each extension wildcard union used to copy
    // the entire inherited namespace list, retaining O(N^2) URI entries across
    // a chain of N extensions.
    const N: usize = 1_500;
    let mut xsd = String::from(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">"#);
    xsd.push_str(
        r#"<xs:complexType name="W0"><xs:anyAttribute namespace="urn:ns-0" processContents="skip"/></xs:complexType>"#,
    );
    for i in 1..N {
        let pc = if i + 1 == N { "lax" } else { "skip" };
        xsd.push_str(&format!(
            r#"<xs:complexType name="W{i}"><xs:complexContent><xs:extension base="W{}"><xs:anyAttribute namespace="urn:ns-{i}" processContents="{pc}"/></xs:extension></xs:complexContent></xs:complexType>"#,
            i - 1
        ));
    }
    xsd.push_str(&format!(
        r#"<xs:attribute name="checked" type="xs:int"/>
           <xs:element name="root" type="W{}"/>
           <xs:element name="mid" type="W{}"/>"#,
        N - 1,
        N / 2
    ));
    xsd.push_str("</xs:schema>");

    let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();

    let mut total_own_uris = 0usize;
    total_own_uris += complex_cache(&validator, "W0")
        .effective_wildcard
        .as_ref()
        .unwrap()
        .own_uri_count();
    for i in 1..N {
        let cache = complex_cache(&validator, &format!("W{i}"));
        let base = complex_cache(&validator, &format!("W{}", i - 1));
        let wc = cache.effective_wildcard.as_ref().unwrap();
        let base_wc = base.effective_wildcard.as_ref().unwrap();
        assert!(wc.shares_base(base_wc), "W{i} did not share base wildcard");
        total_own_uris += wc.own_uri_count();
    }
    assert_eq!(
        total_own_uris, N,
        "wildcard URIs were duplicated along chain"
    );

    // Inherited namespaces at start, middle, and tip are allowed; unknown is rejected.
    let ok = format!(
        r#"<root xmlns:a="urn:ns-0" xmlns:b="urn:ns-{}" xmlns:c="urn:ns-{}" a:x="1" b:y="2" c:z="3"/>"#,
        N / 2,
        N - 1
    );
    assert!(validator.validate(&parse(&ok).unwrap()).is_empty());
    let disallowed = r#"<root xmlns:bad="urn:nope" bad:x="1"/>"#;
    assert_eq!(validator.validate(&parse(disallowed).unwrap()).len(), 1);
    let too_new_for_mid = format!(r#"<mid xmlns:c="urn:ns-{}" c:z="3"/>"#, N - 1);
    assert_eq!(
        validator.validate(&parse(&too_new_for_mid).unwrap()).len(),
        1
    );
    drop(validator);
}

#[test]
fn test_extension_chain_finalization_dedups_expanded_names_linearly() {
    // PR #83 review (#4901016403): finalization used to scan every inherited
    // attribute linearly for each extension in a chain (O(N^2) time). Also
    // verify expanded-name deduplication: reusing an inherited attribute group
    // in a derived extension does not duplicate it, while same local name in a
    // different namespace is kept distinct.
    const N: usize = 2_000;
    let mut xsd = String::from(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                      targetNamespace="urn:t" xmlns:tns="urn:t"
                      attributeFormDefault="unqualified">"#,
    );
    xsd.push_str(r#"<xs:attribute name="dup" type="xs:int"/>"#);
    xsd.push_str(
        r#"<xs:attributeGroup name="Shared">
             <xs:attribute name="a0" type="xs:int" use="required"/>
           </xs:attributeGroup>
           <xs:complexType name="E0">
             <xs:attributeGroup ref="tns:Shared"/>
             <xs:attribute name="dup" type="xs:string"/>
           </xs:complexType>"#,
    );
    for i in 1..N {
        let extra = if i == N / 2 {
            // Reuses the original `a0` and adds `{urn:t}dup`
            // (different namespace from unqualified `dup`, so must be kept!).
            r#"<xs:attributeGroup ref="tns:Shared"/><xs:attribute ref="tns:dup"/>"#
        } else {
            ""
        };
        xsd.push_str(&format!(
            r#"<xs:complexType name="E{i}"><xs:complexContent><xs:extension base="tns:E{}">
                 <xs:attribute name="a{i}" type="xs:int"/>
                 {extra}
               </xs:extension></xs:complexContent></xs:complexType>"#,
            i - 1
        ));
    }
    xsd.push_str(&format!(
        r#"<xs:element name="root" type="tns:E{}"/></xs:schema>"#,
        N - 1
    ));

    let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();
    let tip = match validator
        .types
        .get(&(Some("urn:t".to_string()), format!("E{}", N - 1)))
    {
        Some(TypeDef::Complex(ct)) => ct.cache.get().expect("cache built at schema compile"),
        _ => panic!("complex type E{} not found", N - 1),
    };
    // N distinct `a0..a{N-1}` + unqualified `dup` + qualified `{urn:t}dup`.
    assert_eq!(tip.effective_attributes.len(), N + 2);

    // `a0` retains base's `xs:int` + `required`, unqualified `dup` is string,
    // qualified `tns:dup` is `xs:int`.
    let valid = format!(
        r#"<t:root xmlns:t="urn:t" a0="7" a{}="9" dup="text" t:dup="42"/>"#,
        N - 1
    );
    assert!(validator.validate(&parse(&valid).unwrap()).is_empty());
    let bad_qdup = r#"<t:root xmlns:t="urn:t" a0="7" dup="text" t:dup="not-int"/>"#;
    assert_eq!(validator.validate(&parse(bad_qdup).unwrap()).len(), 1);
    let bad_a0 = r#"<t:root xmlns:t="urn:t" a0="not-int"/>"#;
    assert_eq!(validator.validate(&parse(bad_a0).unwrap()).len(), 1);
    let missing_a0 = r#"<t:root xmlns:t="urn:t" dup="text"/>"#;
    let errs = validator.validate(&parse(missing_a0).unwrap());
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].message, "Required attribute 'a0' is missing");
}

#[test]
fn test_restriction_chain_shares_base_attributes_without_copying() {
    // PR #83 review (#4901016415): each restriction used to store a full copy
    // of all inherited attributes, retaining O(N^2) AttributeDecls for a base
    // with N attributes followed by N restrictions.
    const N: usize = 400;
    let mut xsd = String::from(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">"#);
    xsd.push_str(r#"<xs:complexType name="Base">"#);
    for i in 0..N {
        let req = if i == 0 || i == N - 1 {
            r#" use="required""#
        } else {
            ""
        };
        // The last attribute is narrowed to xs:int in R0. Other branches
        // retain the unrestricted simple value.
        let ty = if i == N - 1 {
            "anySimpleType"
        } else {
            "string"
        };
        xsd.push_str(&format!(
            r#"<xs:attribute name="a{i}" type="xs:{ty}"{req}/>"#
        ));
    }
    xsd.push_str("</xs:complexType>");

    // Chained restrictions: R0..R{N-2}, where R{i} prohibits `a{i + 1}` (leaving
    // `a0` and `a{N-1}` active) and R0 also tightens `a{N-1}` to `xs:int`.
    let chain_len = N - 2;
    for i in 0..chain_len {
        let base_name = if i == 0 {
            "Base".to_string()
        } else {
            format!("R{}", i - 1)
        };
        let extra = if i == 0 {
            format!(
                r#"<xs:attribute name="a{}" type="xs:int" use="required"/>"#,
                N - 1
            )
        } else {
            String::new()
        };
        xsd.push_str(&format!(
            r#"<xs:complexType name="R{i}"><xs:complexContent><xs:restriction base="{base_name}">
                 <xs:attribute name="a{}" use="prohibited"/>
                 {extra}
               </xs:restriction></xs:complexContent></xs:complexType>"#,
            i + 1
        ));
    }

    // Branching restrictions: B0..B199 all directly restrict Base by prohibiting one attr.
    for i in 0..200 {
        xsd.push_str(&format!(
            r#"<xs:complexType name="B{i}"><xs:complexContent><xs:restriction base="Base">
                 <xs:attribute name="a{}" use="prohibited"/>
               </xs:restriction></xs:complexContent></xs:complexType>"#,
            i + 1
        ));
    }

    // Extension of the deepest restriction re-introduces previously prohibited `a1`.
    xsd.push_str(&format!(
        r#"<xs:complexType name="ReExt"><xs:complexContent><xs:extension base="R{}">
             <xs:attribute name="a1" type="xs:int"/>
           </xs:extension></xs:complexContent></xs:complexType>
           <xs:element name="tip" type="R{}"/>
           <xs:element name="mid" type="R10"/>
           <xs:element name="reext" type="ReExt"/>
           <xs:element name="branch" type="B5"/>"#,
        chain_len - 1,
        chain_len - 1
    ));
    xsd.push_str("</xs:schema>");

    let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();

    // Every restriction shares its base and stores only its own delta.
    let base_cache = complex_cache(&validator, "Base");
    assert_eq!(base_cache.effective_attributes.len(), N);
    let mut total_chain_own = 0usize;
    for i in 0..chain_len {
        let c = complex_cache(&validator, &format!("R{i}"));
        let parent = if i == 0 {
            base_cache
        } else {
            complex_cache(&validator, &format!("R{}", i - 1))
        };
        assert!(
            c.effective_attributes
                .shares_base(&parent.effective_attributes),
            "R{i} copied instead of sharing base"
        );
        assert_eq!(c.effective_attributes.len(), N - (i + 1));
        total_chain_own += c.effective_attributes.own_len();
    }
    assert_eq!(total_chain_own, chain_len + 1);

    let mut total_branch_own = 0usize;
    for i in 0..200 {
        let c = complex_cache(&validator, &format!("B{i}"));
        assert!(
            c.effective_attributes
                .shares_base(&base_cache.effective_attributes),
            "B{i} copied instead of sharing Base"
        );
        assert_eq!(c.effective_attributes.len(), N - 1);
        total_branch_own += c.effective_attributes.own_len();
    }
    assert_eq!(total_branch_own, 200);

    // Validate semantics on tip, mid, branch, and ReExt.
    let tip_ok = format!(r#"<tip a0="ok" a{}="42"/>"#, N - 1);
    assert!(validator.validate(&parse(&tip_ok).unwrap()).is_empty());

    // Tightened type on `a{N-1}` enforced through the whole restriction chain.
    let tip_bad_type = format!(r#"<tip a0="ok" a{}="not-int"/>"#, N - 1);
    assert_eq!(validator.validate(&parse(&tip_bad_type).unwrap()).len(), 1);

    // Prohibited attribute rejected on tip, allowed on mid (not yet prohibited there).
    let tip_prohibited = format!(r#"<tip a0="ok" a50="x" a{}="1"/>"#, N - 1);
    assert_eq!(
        validator.validate(&parse(&tip_prohibited).unwrap()).len(),
        1
    );
    let mid_allowed = format!(r#"<mid a0="ok" a50="x" a{}="1"/>"#, N - 1);
    assert!(validator.validate(&parse(&mid_allowed).unwrap()).is_empty());
    let mid_prohibited = format!(r#"<mid a0="ok" a5="x" a{}="1"/>"#, N - 1);
    assert_eq!(
        validator.validate(&parse(&mid_prohibited).unwrap()).len(),
        1
    );

    // Missing required attributes reported in exact base order (`a0`, then `a{N-1}`).
    let tip_missing = validator.validate(&parse("<tip/>").unwrap());
    let msgs: Vec<&str> = tip_missing.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        msgs,
        vec![
            "Required attribute 'a0' is missing".to_string(),
            format!("Required attribute 'a{}' is missing", N - 1),
        ]
    );

    // Branch restriction rejects its prohibited attribute (`a6`) and allows others (`a5`).
    let branch_ok = format!(r#"<branch a0="ok" a5="yes" a{}="str"/>"#, N - 1);
    assert!(validator.validate(&parse(&branch_ok).unwrap()).is_empty());
    let branch_bad = format!(r#"<branch a0="ok" a6="no" a{}="str"/>"#, N - 1);
    assert_eq!(validator.validate(&parse(&branch_bad).unwrap()).len(), 1);

    // Re-adding prohibited `a1` via extension succeeds and validates its new `xs:int` type.
    let reext_ok = format!(r#"<reext a0="ok" a1="123" a{}="4"/>"#, N - 1);
    assert!(validator.validate(&parse(&reext_ok).unwrap()).is_empty());
    let reext_bad = format!(r#"<reext a0="ok" a1="nope" a{}="4"/>"#, N - 1);
    assert_eq!(validator.validate(&parse(&reext_bad).unwrap()).len(), 1);

    drop(validator);
}

#[test]
fn test_single_worker_skips_child_batching_for_sequence_and_choice() {
    // PR #83 review (#4901016427): when only 1 worker is available, both
    // sequence and choice validators must skip building matched-child batch
    // lists instead of allocating them only to fall back serially.
    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="seq"><xs:complexType><xs:sequence>
        <xs:element name="item" type="xs:int" maxOccurs="unbounded"/>
      </xs:sequence></xs:complexType></xs:element>
      <xs:element name="ch"><xs:complexType><xs:choice maxOccurs="unbounded">
        <xs:element name="a" type="xs:int"/>
        <xs:element name="b" type="xs:int"/>
      </xs:choice></xs:complexType></xs:element>
    </xs:schema>"#;
    let mut validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    let mut seq_xml = String::from("<seq>\n");
    let mut ch_xml = String::from("<ch>\n");
    for i in 0..200 {
        let v = if i % 29 == 0 {
            "bad".to_string()
        } else {
            i.to_string()
        };
        seq_xml.push_str(&format!("<item>{v}</item>\n"));
        let tag = if i % 2 == 0 { "a" } else { "b" };
        ch_xml.push_str(&format!("<{tag}>{v}</{tag}>\n"));
    }
    seq_xml.push_str("</seq>");
    ch_xml.push_str("</ch>");
    let seq_doc = parse(&seq_xml).unwrap();
    let ch_doc = parse(&ch_xml).unwrap();

    for doc in [&seq_doc, &ch_doc] {
        validator.validation_threads = 1;
        let collected_before = super::validation::BATCH_COLLECTED.with(|c| c.get());
        let batches_before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
        let serial_errs = validator.validate(doc);
        assert_eq!(
            super::validation::BATCH_COLLECTED.with(|c| c.get()),
            collected_before,
            "1-worker run must not collect child batches"
        );
        assert_eq!(
            super::validation::PARALLEL_BATCHES.with(|c| c.get()),
            batches_before
        );

        validator.validation_threads = 3;
        let collected_before_par = super::validation::BATCH_COLLECTED.with(|c| c.get());
        let batches_before_par = super::validation::PARALLEL_BATCHES.with(|c| c.get());
        let par_errs = validator.validate(doc);
        assert!(
            super::validation::BATCH_COLLECTED.with(|c| c.get()) > collected_before_par,
            "3-worker run should use batched matcher"
        );
        assert!(super::validation::PARALLEL_BATCHES.with(|c| c.get()) > batches_before_par);
        assert_eq!(par_errs, serial_errs);
    }
}

#[test]
fn test_validation_worker_spawn_failure_runs_unstarted_chunks_in_order() {
    // PR #83 review (#4901016440): if the OS refuses to create a validation
    // worker thread, validation must not panic and must run unstarted chunks on
    // the caller thread while keeping error positions identical to serial runs.
    struct XsdSpawnBudgetGuard;
    impl XsdSpawnBudgetGuard {
        fn new(budget: usize) -> Self {
            super::validation::TEST_XSD_SPAWN_BUDGET.with(|c| c.set(Some(budget)));
            Self
        }
    }
    impl Drop for XsdSpawnBudgetGuard {
        fn drop(&mut self) {
            super::validation::TEST_XSD_SPAWN_BUDGET.with(|c| c.set(None));
        }
    }

    let xsd = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="root"><xs:complexType><xs:sequence>
        <xs:element name="item" maxOccurs="unbounded"><xs:complexType>
          <xs:simpleContent><xs:extension base="xs:int">
            <xs:attribute name="id" type="xs:int" use="required"/>
          </xs:extension></xs:simpleContent>
        </xs:complexType></xs:element>
      </xs:sequence></xs:complexType></xs:element>
    </xs:schema>"#;
    let mut validator = XsdValidator::from_schema(&parse(xsd).unwrap()).unwrap();

    let mut xml = String::from("<root>\n");
    // Exercise both sides of the 16K batch boundary and every chunk
    // without computing line and column numbers for thousands of errors.
    for i in 0..17_000 {
        match i % 512 {
            0 => xml.push_str("<item id=\"bad\">1</item>\n"),
            5 => xml.push_str("<item>bad</item>\n"),
            _ => xml.push_str(&format!("<item id=\"{i}\">{i}</item>\n")),
        }
    }
    xml.push_str("</root>");
    let doc = parse(&xml).unwrap();

    validator.validation_threads = 1;
    let expected = validator.validate(&doc);
    assert!(expected.len() >= 40);

    validator.validation_threads = 4;
    for budget in [0usize, 1, 2, 3] {
        let batches_before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
        let spawned = super::validation::VALIDATION_SPAWNS.with(|c| c.get());
        let _guard = XsdSpawnBudgetGuard::new(budget);
        let got = validator.validate(&doc);
        assert_eq!(
            super::validation::PARALLEL_BATCHES.with(|c| c.get()) - batches_before,
            2,
            "budget={budget}: both batches must use the same team"
        );
        assert_eq!(
            super::validation::VALIDATION_SPAWNS.with(|c| c.get()) - spawned,
            budget
        );
        assert_eq!(
            got, expected,
            "budget={budget}: spawn-failure fallback changed errors or ordering"
        );
    }
}

#[test]
fn test_many_inline_extensions_over_deep_chain_compile_linearly() {
    // Fresh review: inline complex types extending a deep named chain are now
    // discovered iteratively and resolved during Phase 1 DFS while their base's
    // expanded-name index is active, avoiding O(inline_types * chain_depth).
    const CHAIN: usize = 600;
    const INLINES: usize = 400;
    let mut xsd = String::from(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">"#);
    xsd.push_str(
        r#"<xs:complexType name="C0"><xs:sequence><xs:element name="e0" type="xs:int" minOccurs="0"/></xs:sequence><xs:attribute name="a0" type="xs:int" use="required"/></xs:complexType>"#,
    );
    for i in 1..CHAIN {
        xsd.push_str(&format!(
            r#"<xs:complexType name="C{i}"><xs:complexContent><xs:extension base="C{}"><xs:sequence/><xs:attribute name="a{i}" type="xs:int"/></xs:extension></xs:complexContent></xs:complexType>"#,
            i - 1
        ));
    }
    for j in 0..INLINES {
        xsd.push_str(&format!(
            r#"<xs:element name="el{j}"><xs:complexType><xs:complexContent><xs:extension base="C{}">
                 <xs:sequence><xs:element name="x{j}" type="xs:int" minOccurs="0"/></xs:sequence>
                 <xs:attribute name="own{j}" type="xs:int" use="required"/>
               </xs:extension></xs:complexContent></xs:complexType></xs:element>"#,
            CHAIN - 1
        ));
    }
    xsd.push_str("</xs:schema>");

    let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();
    assert_eq!(validator.inline_caches.len(), INLINES);
    assert!(validator
        .validate(&parse(r#"<el0 a0="1" a599="2" own0="3"><e0>4</e0><x0>5</x0></el0>"#).unwrap())
        .is_empty());
    assert_eq!(
        validator
            .validate(&parse(r#"<el0 a0="1"><e0>4</e0><x0>5</x0></el0>"#).unwrap())
            .len(),
        1
    );
    assert_eq!(
        validator
            .validate(&parse(r#"<el0 own0="3"><e0>4</e0><x0>5</x0></el0>"#).unwrap())
            .len(),
        1
    );
}

#[test]
fn test_complex_content_mixed_agrees_with_complex_type() {
    for (outer, inner, allowed) in [
        ("1", "true", true),
        ("true", "1", true),
        ("0", "false", false),
        ("false", "0", false),
    ] {
        let xsd = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base" mixed="{inner}"><xs:sequence>
            <xs:element name="v" type="xs:int"/>
          </xs:sequence></xs:complexType>
          <xs:element name="root"><xs:complexType mixed="{outer}">
            <xs:complexContent mixed="{inner}"><xs:extension base="Base">
              <xs:sequence/>
            </xs:extension></xs:complexContent>
          </xs:complexType></xs:element>
        </xs:schema>"#
        );
        let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();
        let errors = validator.validate(&parse("<root>before<v>3</v>after</root>").unwrap());
        assert_eq!(errors.is_empty(), allowed, "{errors:?}");
        let nbsp = validator.validate(&parse("<root>&#xA0;<v>3</v></root>").unwrap());
        assert_eq!(nbsp.is_empty(), allowed, "{nbsp:?}");
        assert!(validator
            .validate(&parse("<root>\t<v>3</v>\n</root>").unwrap())
            .is_empty());
        assert!(!validator.validate(&parse("<root/>").unwrap()).is_empty());
    }
}

#[test]
fn test_nested_choice_allocates_jobs_for_matches_only() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="root"><xs:complexType><xs:sequence>
        <xs:choice>
          <xs:element name="head" minOccurs="0" maxOccurs="0" type="xs:int"/>
          <xs:element name="head" maxOccurs="4294967296" type="xs:int"/>
        </xs:choice>
        <xs:element name="tail" maxOccurs="unbounded" type="xs:string"/>
      </xs:sequence></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let xml = format!("<root><head>7</head>{}</root>", "<tail/>".repeat(256));
    let doc = parse(&xml).unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    for workers in [1, 2] {
        validator.validation_threads = workers;
        let errors = validator.validate(&doc);
        assert!(errors.is_empty(), "{errors:?}");
    }
    let capacity = super::validation::CHOICE_JOB_CAPACITY.with(|c| c.get());
    assert!(
        (1..256).contains(&capacity),
        "choice capacity was {capacity}"
    );
}

#[test]
fn test_invalid_child_still_counts_as_one_choice_occurrence() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="root"><xs:complexType><xs:choice maxOccurs="2">
        <xs:sequence><xs:element name="a" type="xs:int"/></xs:sequence>
        <xs:element name="b" type="xs:string"/>
      </xs:choice></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    let doc = parse("<root><a>bad</a><b>ok</b></root>").unwrap();
    let errors = validator.validate(&doc);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("bad"), "{errors:?}");
}

#[test]
fn base64_padding_requires_zero_unused_bits() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="v" type="xs:base64Binary"/>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (i, ch) in "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .chars()
        .enumerate()
    {
        for (ws, allowed) in [(" ", true), ("\u{a0}", false)] {
            for (value, valid) in [
                (format!("A{ch}{ws}=="), i % 16 == 0),
                (format!("AA{ch}{ws}="), i % 4 == 0),
                (format!("AAA{ws}{ch}"), true),
            ] {
                let xml = format!("<v>{value}</v>");
                assert_eq!(
                    validator.validate(&parse(&xml).unwrap()).is_empty(),
                    valid && allowed,
                    "{xml}"
                );
            }
        }
    }
}

#[test]
fn qualified_xmlns_is_an_ordinary_attribute() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="closed"><xs:complexType/></xs:element>
      <xs:element name="open"><xs:complexType>
        <xs:anyAttribute namespace="urn:p" processContents="skip"/>
      </xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (xml, valid) in [
        ("<closed xmlns:p='urn:p'/>", true),
        ("<closed xmlns:p='urn:p' p:xmlns='x'/>", false),
        ("<open xmlns:p='urn:p' p:xmlns='x'/>", true),
        ("<open xmlns:p='urn:q' p:xmlns='x'/>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn disabled_alternatives_cannot_satisfy_required_choices() {
    for (model, empty_ok) in [
        ("<xs:choice>PARTS</xs:choice>", false),
        ("<xs:choice><xs:choice>PARTS</xs:choice></xs:choice>", false),
        (
            "<xs:sequence><xs:choice>PARTS</xs:choice></xs:sequence>",
            false,
        ),
        ("<xs:choice minOccurs='0'>PARTS</xs:choice>", true),
        (
            "<xs:choice><xs:sequence>PARTS</xs:sequence></xs:choice>",
            false,
        ),
    ] {
        let model = model.replace(
            "PARTS",
            "<xs:element name='off' minOccurs='0' maxOccurs='0'/><xs:element name='on'/>",
        );
        let schema = format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:element name='r'><xs:complexType>{model}</xs:complexType></xs:element></xs:schema>");
        let validator = XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap();
        for (xml, valid) in [
            ("<r/>", empty_ok),
            ("<r><on/></r>", true),
            ("<r><off/></r>", false),
        ] {
            let errors = validator.validate(&parse(xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{model} {xml} {errors:?}");
        }
    }
}

#[test]
fn choice_minimum_is_checked_when_input_ends() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType><xs:choice minOccurs="65" maxOccurs="65">
        <xs:element name="v" type="xs:string"/>
      </xs:choice></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    for threads in [1, 4] {
        validator.validation_threads = threads;
        for count in [1, 64, 65] {
            let xml = format!("<r>{}</r>", "<v/>".repeat(count));
            assert_eq!(
                validator.validate(&parse(&xml).unwrap()).is_empty(),
                count == 65
            );
        }
    }
}

#[test]
fn repeated_sequences_share_one_worker_team_per_validation() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Runs"><xs:sequence maxOccurs="unbounded">
        <xs:element name="item" type="xs:int" maxOccurs="unbounded"/>
        <xs:element name="end" type="xs:string"/>
      </xs:sequence></xs:complexType>
      <xs:element name="r" type="Runs"/>
    </xs:schema>"#,
    )
    .unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    let key = &validator.types_by_local["Runs"][0];
    assert!(validator.types.contains_key(key));
    let run = format!("{}<item>bad</item><end/>", "<item>1</item>".repeat(63));
    let xml = format!("<r>{}</r>", run.repeat(24));
    let doc = parse(&xml).unwrap();
    validator.validation_threads = 1;
    let expected = validator.validate(&doc);
    assert_eq!(expected.len(), 24);
    validator.validation_threads = 4;
    for _ in 0..2 {
        let before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
        assert_eq!(validator.validate(&doc), expected);
        assert_eq!(
            super::validation::PARALLEL_BATCHES.with(|c| c.get()),
            before + 1
        );
    }
}

#[test]
fn xsi_type_uses_the_indexed_definition_and_exact_namespace() {
    let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Record"><xs:attribute name="id" type="xs:int" use="required"/></xs:complexType>
      <xs:element name="r" type="Record"/>
    </xs:schema>"#).unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    let key = (None, "Record".to_string());
    // Simulate an imported schema with a different type of the same name.
    let other = (Some("urn:other".to_string()), key.1.clone());
    validator.types.insert(other, validator.types[&key].clone());
    validator.finalize_validation_caches().unwrap();
    assert_eq!(validator.types_by_local["Record"].len(), 2);
    for (name, valid) in [
        ("Record", true),
        ("  Record ", true),
        ("p:Record", false),
        ("q:Record", false),
        ("unknown:Record", false),
    ] {
        let xml = format!(
            r#"<r xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:p="urn:other" xmlns:q="urn:missing" xsi:type="{name}" id="1"/>"#
        );
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn xsi_type_accepts_long_derivation_chains() {
    let mut schema = String::from(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:complexType name="T0"/><xs:element name="r" type="T0"/>"#,
    );
    for i in 1..=64 {
        schema.push_str(&format!(r#"<xs:complexType name="T{i}"><xs:complexContent><xs:extension base="T{}"/></xs:complexContent></xs:complexType>"#, i - 1));
    }
    schema.push_str("</xs:schema>");
    let validator = XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap();
    let doc = parse(r#"<r xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="T64"/>"#)
        .unwrap();
    let errors = validator.validate(&doc);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn extension_cache_preserves_choice_and_sequence_occurrences() {
    let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Base"><xs:choice>
        <xs:element name="off" minOccurs="0" maxOccurs="0"/>
        <xs:element name="a"/><xs:element name="b"/>
      </xs:choice></xs:complexType>
      <xs:complexType name="Ext"><xs:complexContent><xs:extension base="Base">
        <xs:sequence minOccurs="0" maxOccurs="2"><xs:element name="x"/><xs:element name="y"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType>
      <xs:element name="r"><xs:complexType><xs:complexContent><xs:extension base="Ext">
        <xs:choice><xs:element name="tail"/><xs:element name="end"/></xs:choice>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
    </xs:schema>"#).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (xml, valid) in [
        ("<r><a/><tail/></r>", true),
        ("<r><b/><x/><y/><x/><y/><end/></r>", true),
        ("<r><a/><x/><tail/></r>", false),
        ("<r><tail/></r>", false),
        ("<r><a/></r>", false),
        ("<r><b/><x/><y/><x/><y/><x/><y/><end/></r>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn nilled_and_simple_elements_check_attributes() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="v" type="xs:string" nillable="true"/>
        <xs:complexType name="Record">
          <xs:sequence><xs:element name="required"/></xs:sequence>
          <xs:attribute name="id" type="xs:int" use="required"/>
        </xs:complexType>
        <xs:element name="r" type="Record" nillable="true"/>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (instance, valid) in [
        ("v p:xmlns='x'", false),
        ("v i:nil='true'", true),
        ("v i:nil='invalid'", false),
        ("v i:nil='1' p:xmlns='x'", false),
        ("r i:nil='true' id='4'", true),
        ("r i:nil=' 1 ' i:type='Record' id='4'", true),
        ("r i:nil='true'", false),
        ("r i:nil='true' id='bad'", false),
        ("r i:nil='true' id='4' p:xmlns='x'", false),
    ] {
        let xml = format!(
            "<{instance} xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:p='urn:p'/>"
        );
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn binary_values_use_xml_whitespace_and_decoded_lengths() {
    let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="hex" type="xs:hexBinary"/>
      <xs:element name="h"><xs:simpleType><xs:restriction base="xs:hexBinary">
        <xs:length value="3"/>
      </xs:restriction></xs:simpleType></xs:element>
      <xs:element name="b"><xs:simpleType><xs:restriction base="xs:base64Binary">
        <xs:length value="1"/>
      </xs:restriction></xs:simpleType></xs:element>
      <xs:element name="list"><xs:simpleType><xs:list itemType="xs:hexBinary"/></xs:simpleType></xs:element>
    </xs:schema>"#).unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    for (xml, valid) in [
        ("<hex> \t\n</hex>", true),
        ("<hex>AB CD EF</hex>", false),
        ("<h>AB CD EF</h>", false),
        ("<hex>AB&#xD;CD</hex>", false),
        ("<hex>AB\u{a0}</hex>", false),
        ("<hex>ABC</hex>", false),
        ("<h> \tAbcdEF&#xD;\n</h>", true),
        ("<h>ABCD</h>", false),
        ("<b> A\tA\n=&#xD;= </b>", true),
        ("<b>AA\u{2003}==</b>", false),
        ("<b>AAA=</b>", false),
        ("<list>AB CD</list>", true),
        ("<list>AB\u{a0}CD</list>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml:?} {errors:?}");
    }
    validator.set_lenient(true);
    assert!(!validator
        .validate(&parse("<hex>ab cd</hex>").unwrap())
        .is_empty());
}

#[test]
fn fixed_values_apply_to_nilled_elements_and_type_overrides() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="empty" type="xs:string" nillable="true" fixed=""/>
      <xs:simpleType name="S"><xs:restriction base="xs:string"/></xs:simpleType>
      <xs:element name="v" type="S" nillable="true" fixed="yes"/>
      <xs:element name="free" type="xs:string" nillable="1"/>
      <xs:element name="abstract" type="xs:string" abstract="1" nillable="1"/>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (instance, valid) in [
        ("empty i:nil='true'/>", false),
        ("empty i:nil='1' i:type='xs:string'/>", false),
        ("empty i:nil='false'/>", true),
        ("v i:nil='1'/>", false),
        ("v i:nil='true' i:type='S'/>", false),
        ("v i:type='S'>no</v>", false),
        ("v i:type='S'>yes</v>", true),
        ("free i:nil='1'/>", true),
        ("abstract i:nil='1'/>", false),
    ] {
        let (name, rest) = instance.split_once(' ').unwrap();
        let xml = format!("<{name} xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:xs='http://www.w3.org/2001/XMLSchema' {rest}");
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn repeated_base_sequences_leave_the_extension_tail_unconsumed() {
    for group in [
        "<xs:choice><xs:element name='a' type='xs:int'/><xs:element name='b'/></xs:choice>",
        "<xs:sequence><xs:element name='a' type='xs:int'/></xs:sequence>",
    ] {
        let schema = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base"><xs:sequence maxOccurs="2">{group}</xs:sequence></xs:complexType>
          <xs:element name="r"><xs:complexType><xs:complexContent><xs:extension base="Base">
            <xs:sequence><xs:element name="tail"/></xs:sequence>
          </xs:extension></xs:complexContent></xs:complexType></xs:element>
        </xs:schema>"#
        );
        let validator = XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap();
        for (xml, valid) in [
            ("<r><a>1</a><tail/></r>", true),
            ("<r><a>1</a><a>2</a><tail/></r>", true),
            ("<r><a>1</a><a>bad</a><tail/></r>", false),
            ("<r><tail/></r>", false),
            ("<r><a>1</a></r>", false),
            ("<r><a>1</a><a>2</a><a>3</a><tail/></r>", false),
        ] {
            let errors = validator.validate(&parse(xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{group} {xml} {errors:?}");
        }
    }
}

#[test]
fn nullable_sequences_can_repeat_without_consuming_children() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Base"><xs:sequence minOccurs="2" maxOccurs="2">
        <xs:element name="a" minOccurs="0"/>
      </xs:sequence></xs:complexType>
      <xs:element name="base" type="Base"/>
      <xs:element name="r"><xs:complexType><xs:complexContent><xs:extension base="Base">
        <xs:sequence><xs:element name="b"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (xml, valid) in [
        ("<base/>", true),
        ("<base><a/></base>", true),
        ("<r><b/></r>", true),
        ("<r><a/><b/></r>", true),
        ("<r><a/><a/><b/></r>", true),
        ("<r><a/><a/><a/><b/></r>", false),
        ("<r/>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn choice_wildcard_requires_its_minimum_once_selected() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType><xs:choice>
        <xs:any namespace="urn:w" processContents="skip" minOccurs="2" maxOccurs="2"/>
        <xs:element name="a"/>
      </xs:choice></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (body, valid) in [("<a/>", true), ("<w:x/>", false), ("<w:x/><w:y/>", true)] {
        let xml = format!("<r xmlns:w='urn:w'>{body}</r>");
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn attribute_only_extensions_preserve_the_base_content_model() {
    for group in ["sequence", "choice", "all"] {
        let xsd = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base"><xs:{group}>
            <xs:element name="v" type="xs:int"/>
          </xs:{group}></xs:complexType>
          <xs:complexType name="Mid"><xs:complexContent><xs:extension base="Base">
            <xs:attribute name="id" type="xs:int" use="required"/>
          </xs:extension></xs:complexContent></xs:complexType>
          <xs:element name="r"><xs:complexType><xs:complexContent>
            <xs:extension base="Mid"/>
          </xs:complexContent></xs:complexType></xs:element>
        </xs:schema>"#
        );
        let validator = XsdValidator::from_schema(&parse(&xsd).unwrap()).unwrap();
        for (xml, valid) in [
            ("<r id='1'><v>2</v></r>", true),
            ("<r id='1'/>", false),
            ("<r id='1'><v>bad</v></r>", false),
            ("<r id='1'>text<v>2</v></r>", false),
            ("<r id='1'><x/></r>", false),
            ("<r><v>2</v></r>", false),
        ] {
            let errors = validator.validate(&parse(xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{group} {xml} {errors:?}");
        }
    }
}

#[test]
fn xsi_type_checks_the_declared_type_and_only_intervening_derivations() {
    let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Base"><xs:sequence><xs:element name="v"/></xs:sequence></xs:complexType>
      <xs:complexType name="Mid"><xs:complexContent><xs:extension base="Base"/></xs:complexContent></xs:complexType>
      <xs:complexType name="Leaf"><xs:complexContent><xs:extension base="Mid"/></xs:complexContent></xs:complexType>
      <xs:simpleType name="Small"><xs:restriction base="xs:int"><xs:maxInclusive value="5"/></xs:restriction></xs:simpleType>
      <xs:simpleType name="Tiny"><xs:restriction base="Small"><xs:maxInclusive value="2"/></xs:restriction></xs:simpleType>
      <xs:element name="r" type="Mid" block="extension"/>
      <xs:element name="n" type="xs:integer"/>
      <xs:element name="s" type="Small"/>
      <xs:element name="a"><xs:complexType/></xs:element>
      <xs:element name="blocked" type="xs:integer" block="restriction"/>
    </xs:schema>"#).unwrap();
    let validator = XsdValidator::from_schema(&schema).unwrap();
    for (name, ty, body, valid) in [
        ("r", "xs:anyType", "", false),
        ("r", "xs:string", "", false),
        ("r", "Mid", "<v/>", true),
        ("r", "Leaf", "<v/>", false),
        ("n", "xs:string", "abc", false),
        ("n", "xs:int", "1", true),
        ("n", "Small", "2", true),
        ("n", "Small", "6", false),
        ("s", "xs:int", "6", false),
        ("s", "Tiny", "1", true),
        ("s", "Tiny", "3", false),
        ("a", "Base", "<v/>", false),
        ("blocked", "xs:int", "1", false),
        ("blocked", "xs:integer", "1", true),
    ] {
        let xml = format!("<{name} xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:xs='http://www.w3.org/2001/XMLSchema' i:type='{ty}'>{body}</{name}>");
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

const XSI_ATTRS: &str = "xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:xs='http://www.w3.org/2001/XMLSchema'";

/// Validate `<name attrs>body</name>` cases against `schema`.
fn assert_instances(schema: &str, cases: &[(&str, &str, &str, bool)]) {
    let validator = XsdValidator::from_schema(&parse(schema).unwrap()).unwrap();
    for &(name, attrs, body, valid) in cases {
        let xml = format!("<{name} {XSI_ATTRS} {attrs}>{body}</{name}>");
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn xsi_type_restrictions_of_builtin_lists_keep_their_list_base() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:simpleType name="OneTok"><xs:restriction base="xs:NMTOKENS"><xs:length value="1"/></xs:restriction></xs:simpleType>
      <xs:simpleType name="OneRef"><xs:restriction base="xs:IDREFS"><xs:length value="1"/></xs:restriction></xs:simpleType>
      <xs:simpleType name="Ints"><xs:list itemType="xs:int"/></xs:simpleType>
      <xs:simpleType name="OneInt"><xs:restriction base="Ints"><xs:length value="1"/></xs:restriction></xs:simpleType>
      <xs:element name="toks" type="xs:NMTOKENS"/>
      <xs:element name="any" type="xs:anySimpleType"/>
      <xs:element name="str" type="xs:string"/>
      <xs:element name="ints" type="Ints"/>
    </xs:schema>"#,
        &[
            ("toks", "i:type='OneTok'", "a", true),
            ("toks", "i:type='OneTok'", "a b", false),
            ("toks", "i:type='OneRef'", "a", false),
            ("toks", "i:type='Ints'", "1", false),
            ("toks", "i:type='OneInt'", "1", false),
            ("any", "i:type='OneTok'", "a", true),
            ("any", "i:type='Ints'", "1 2", true),
            ("str", "i:type='OneTok'", "a", false),
            ("str", "i:type='Ints'", "1", false),
            ("ints", "i:type='OneInt'", "1", true),
            ("ints", "i:type='OneInt'", "1 2", false),
        ],
    );
}

#[test]
fn xsi_nil_is_rejected_on_non_nillable_elements_whatever_its_value() {
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="plain" type="xs:int"/>
      <xs:element name="nillable" type="xs:int" nillable="true"/>
    </xs:schema>"#;
    assert_instances(
        schema,
        &[
            ("plain", "", "1", true),
            ("plain", "i:nil='false'", "1", false),
            ("plain", "i:nil='0'", "1", false),
            ("plain", "i:nil=' false '", "1", false),
            ("plain", "i:nil='true'", "", false),
            ("plain", "i:nil='1'", "", false),
            ("nillable", "i:nil='false'", "1", true),
            ("nillable", "i:nil='0'", "1", true),
            ("nillable", "i:nil='true'", "", true),
        ],
    );
    // The content of a non-nilled element is still validated.
    let validator = XsdValidator::from_schema(&parse(schema).unwrap()).unwrap();
    let xml = format!("<plain {XSI_ATTRS} i:nil='false'>x</plain>");
    let errors = validator.validate(&parse(&xml).unwrap());
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors[0].message.contains("non-nillable"), "{errors:?}");
}

#[test]
fn fixed_values_are_compared_in_the_value_space() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:simpleType name="Tok"><xs:restriction base="xs:string"><xs:whiteSpace value="collapse"/></xs:restriction></xs:simpleType>
      <xs:complexType name="Attr"><xs:simpleContent><xs:extension base="xs:integer">
        <xs:attribute name="a"/>
      </xs:extension></xs:simpleContent></xs:complexType>
      <xs:complexType name="Mixed" mixed="true"><xs:sequence/></xs:complexType>
      <xs:element name="n" type="xs:integer" fixed="1"/>
      <xs:element name="d" type="xs:decimal" fixed="1.50"/>
      <xs:element name="f" type="xs:double" fixed="1.0E1"/>
      <xs:element name="b" type="xs:boolean" fixed="true"/>
      <xs:element name="s" type="xs:string" fixed="a b"/>
      <xs:element name="t" type="xs:token" fixed="a b"/>
      <xs:element name="l" type="xs:NMTOKENS" fixed="a b"/>
      <xs:element name="h" type="xs:hexBinary" fixed="0aFF"/>
      <xs:element name="dt" type="xs:dateTime" fixed="2001-01-01T12:00:00Z"/>
      <xs:element name="c" type="Attr" fixed="1"/>
      <xs:element name="m" type="Mixed" fixed="1"/>
    </xs:schema>"#,
        &[
            ("n", "i:type='xs:int'", "+1", true),
            ("n", "i:type='xs:int'", "2", false),
            ("n", "i:type='xs:int'", "1", true),
            ("n", "", "01", true),
            ("n", "", " 1 ", true),
            ("n", "", "2", false),
            ("d", "", "1.5", true),
            ("d", "", "1.51", false),
            ("f", "", "10", true),
            ("f", "", "11", false),
            ("b", "", "1", true),
            ("b", "", "false", false),
            ("s", "", "a b", true),
            ("s", "", " a b ", false),
            ("s", "i:type='Tok'", " a   b ", true),
            ("s", "i:type='Tok'", "a c", false),
            ("t", "", " a   b ", true),
            ("t", "", "a c", false),
            ("l", "", " a   b ", true),
            ("l", "", "a b c", false),
            ("l", "", "a", false),
            ("h", "", "0AFF", true),
            ("h", "", "0AFE", false),
            ("dt", "", "2001-01-01T13:00:00+01:00", true),
            ("dt", "", "2001-01-01T13:00:00Z", false),
            ("c", "a='x'", "+1", true),
            ("c", "a='x'", "2", false),
            // Mixed content has no typed value: only the text is compared.
            ("m", "", "1", true),
            ("m", "", "+1", false),
        ],
    );
}

#[test]
fn extensions_without_particles_inherit_mixed_content() {
    let ext = |name: &str, base: &str| {
        format!(
            r#"<xs:complexType name="{name}"><xs:complexContent><xs:extension base="{base}">
              <xs:attribute name="attr{name}"/>
            </xs:extension></xs:complexContent></xs:complexType>
            <xs:element name="{name}" type="{name}"/>"#
        )
    };
    let schema = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Seq" mixed="true"><xs:sequence><xs:element name="v"/></xs:sequence></xs:complexType>
      <xs:complexType name="All" mixed="true"><xs:all><xs:element name="v"/></xs:all></xs:complexType>
      <xs:complexType name="PlainSeq"><xs:sequence><xs:element name="v"/></xs:sequence></xs:complexType>
      <xs:complexType name="PlainAll"><xs:all><xs:element name="v"/></xs:all></xs:complexType>
      {}{}{}{}{}
      <xs:element name="inline"><xs:complexType><xs:complexContent><xs:extension base="Seq">
        <xs:attribute name="a"/>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
      <xs:element name="grown"><xs:complexType><xs:complexContent><xs:extension base="PlainSeq">
        <xs:sequence><xs:element name="w"/></xs:sequence>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
    </xs:schema>"#,
        ext("SeqExt", "Seq"),
        ext("SeqExt2", "SeqExt"),
        ext("AllExt", "All"),
        ext("PlainSeqExt", "PlainSeq"),
        ext("PlainAllExt", "PlainAll"),
    );
    assert_instances(
        &schema,
        &[
            ("SeqExt", "attrSeqExt='1'", "before<v/>after", true),
            ("SeqExt2", "", "before<v/>after", true),
            ("AllExt", "", "before<v/>after", true),
            ("inline", "", "before<v/>after", true),
            ("SeqExt", "", "before<w/>after", false),
            ("PlainSeqExt", "", "<v/>", true),
            ("PlainSeqExt", "", "before<v/>after", false),
            ("PlainAllExt", "", "<v/>", true),
            ("PlainAllExt", "", "before<v/>after", false),
            ("grown", "", "<v/><w/>", true),
            ("grown", "", "<v/>text<w/>", false),
        ],
    );
}

#[test]
fn complex_content_restrictions_without_a_model_group_are_empty() {
    let restriction = |name: &str, mixed: &str, base: &str, body: &str| {
        format!(
            r#"<xs:element name="{name}"><xs:complexType {mixed}><xs:complexContent>
              <xs:restriction base="{base}">{body}</xs:restriction>
            </xs:complexContent></xs:complexType></xs:element>"#
        )
    };
    let schema = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="AllBase"><xs:all><xs:element name="v" minOccurs="0"/></xs:all>
        <xs:attribute name="a" type="xs:int"/></xs:complexType>
      <xs:complexType name="SeqBase"><xs:sequence><xs:element name="v" minOccurs="0"/></xs:sequence>
        <xs:attribute name="a" type="xs:int"/></xs:complexType>
      {}{}{}{}{}{}
    </xs:schema>"#,
        restriction("all", "", "AllBase", ""),
        restriction("seq", "", "SeqBase", ""),
        restriction(
            "any",
            "",
            "xs:anyType",
            "<xs:attribute name='a' type='xs:int'/>"
        ),
        restriction("mixed", "mixed='true'", "xs:anyType", ""),
        restriction(
            "keptAll",
            "",
            "AllBase",
            "<xs:all><xs:element name='v' minOccurs='0'/></xs:all>"
        ),
        restriction(
            "keptSeq",
            "",
            "SeqBase",
            "<xs:sequence><xs:element name='v' minOccurs='0'/></xs:sequence>"
        ),
    );
    assert_instances(
        &schema,
        &[
            ("all", "", "", true),
            ("all", "a='1'", "", true),
            ("all", "a='x'", "", false),
            ("all", "", "<v/>", false),
            ("all", "", "text", false),
            ("seq", "a='1'", "", true),
            ("seq", "", "<v/>", false),
            ("any", "a='1'", "", true),
            ("any", "", "<v/>", false),
            ("any", "", "text", false),
            ("any", "b='1'", "", false),
            ("mixed", "", "text", true),
            ("mixed", "", "<v/>", false),
            ("keptAll", "a='1'", "<v/>", true),
            ("keptAll", "", "<w/>", false),
            ("keptSeq", "a='1'", "<v/>", true),
            ("keptSeq", "", "<v/><v/>", false),
        ],
    );
}

#[test]
fn repeated_choices_accept_splits_of_a_matching_run() {
    let choice = |name: &str, occurs: &str, body: &str| {
        format!(
            r#"<xs:element name="{name}"><xs:complexType>
              <xs:choice {occurs}>{body}</xs:choice>
            </xs:complexType></xs:element>"#
        )
    };
    let schema = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{}{}{}{}</xs:schema>"#,
        choice(
            "two",
            "minOccurs='2' maxOccurs='2'",
            "<xs:element name='a' maxOccurs='2'/><xs:element name='b'/>"
        ),
        choice(
            "pairs",
            "minOccurs='2' maxOccurs='2'",
            "<xs:element name='a' minOccurs='2' maxOccurs='4'/>"
        ),
        choice(
            "wild",
            "minOccurs='3' maxOccurs='3'",
            "<xs:any processContents='skip' maxOccurs='3'/>"
        ),
        choice(
            "nested",
            "",
            "<xs:choice minOccurs='2' maxOccurs='2'><xs:element name='a' maxOccurs='2'/></xs:choice>"
        ),
    );
    assert_instances(
        &schema,
        &[
            ("two", "", "<a/><a/>", true),
            ("two", "", "<a/><b/>", true),
            ("two", "", "<a/><a/><b/>", true),
            ("two", "", "<a/><a/><a/>", true),
            ("two", "", "<a/><a/><a/><a/>", true),
            ("two", "", "<a/>", false),
            ("two", "", "", false),
            ("two", "", "<a/><a/><a/><a/><a/>", false),
            ("two", "", "<a/><a/><c/>", false),
            ("pairs", "", "<a/><a/><a/><a/>", true),
            ("pairs", "", "<a/><a/>", false),
            ("pairs", "", "<a/><a/><a/>", false),
            ("wild", "", "<x/><y/><z/>", true),
            ("wild", "", "<x/><y/>", false),
            ("wild", "", "<x/><y/><z/><w/>", true),
            ("nested", "", "<a/><a/>", true),
            ("nested", "", "<a/>", false),
        ],
    );
}

#[test]
fn serial_parents_pass_the_worker_budget_to_their_children() {
    let item = r#"<xs:element name="container"><xs:complexType><xs:sequence>
        <xs:element name="item" type="xs:int" maxOccurs="unbounded"/>
      </xs:sequence></xs:complexType></xs:element>"#;
    for root in [
        "<xs:sequence><xs:element ref='container'/></xs:sequence>",
        "<xs:choice><xs:element ref='container'/><xs:element name='other'/></xs:choice>",
        "<xs:choice maxOccurs='2'><xs:sequence><xs:element ref='container'/></xs:sequence></xs:choice>",
        "<xs:all><xs:element ref='container'/></xs:all>",
        "<xs:sequence><xs:any processContents='strict'/></xs:sequence>",
        "<xs:choice><xs:any processContents='lax'/></xs:choice>",
    ] {
        let schema = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{item}
          <xs:element name="r"><xs:complexType>{root}</xs:complexType></xs:element>
          <xs:element name="open" type="xs:anyType"/>
        </xs:schema>"#
        );
        let mut validator = XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap();
        let items = format!("{}<item>bad</item>", "<item>1</item>".repeat(99));
        for name in ["r", "open"] {
            let xml = format!("<{name}><container>{items}</container></{name}>");
            let doc = parse(&xml).unwrap();
            validator.validation_threads = 1;
            let expected = validator.validate(&doc);
            assert_eq!(expected.len(), 1, "{root} {expected:?}");
            validator.validation_threads = 4;
            let before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
            assert_eq!(validator.validate(&doc), expected, "{root}");
            assert_eq!(
                super::validation::PARALLEL_BATCHES.with(|c| c.get()),
                before + 1,
                "{name} {root}: the container's children were validated serially"
            );
        }
    }
}

#[test]
fn derivations_use_their_own_all_and_group_models() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:group name="OnlyA"><xs:sequence><xs:element name="a" minOccurs="0"/></xs:sequence></xs:group>
      <xs:group name="Tail"><xs:sequence><xs:element name="c"/></xs:sequence></xs:group>
      <xs:complexType name="AllBase"><xs:all>
        <xs:element name="a" minOccurs="0"/><xs:element name="b" minOccurs="0"/>
      </xs:all></xs:complexType>
      <xs:complexType name="SeqBase"><xs:sequence>
        <xs:element name="a" minOccurs="0"/><xs:element name="b" minOccurs="0"/>
      </xs:sequence></xs:complexType>
      <xs:element name="all"><xs:complexType><xs:complexContent><xs:restriction base="AllBase">
        <xs:all><xs:element name="a" minOccurs="0"/></xs:all>
      </xs:restriction></xs:complexContent></xs:complexType></xs:element>
      <xs:element name="grp"><xs:complexType><xs:complexContent><xs:restriction base="SeqBase">
        <xs:group ref="OnlyA"/>
      </xs:restriction></xs:complexContent></xs:complexType></xs:element>
      <xs:element name="ext"><xs:complexType><xs:complexContent><xs:extension base="SeqBase">
        <xs:group ref="Tail"/>
      </xs:extension></xs:complexContent></xs:complexType></xs:element>
    </xs:schema>"#,
        &[
            ("all", "", "", true),
            ("all", "", "<a/>", true),
            ("all", "", "<b/>", false),
            ("all", "", "<a/><b/>", false),
            ("grp", "", "<a/>", true),
            ("grp", "", "<b/>", false),
            ("ext", "", "<a/><b/><c/>", true),
            ("ext", "", "<c/>", true),
            ("ext", "", "<a/><b/>", false),
        ],
    );
}

#[test]
fn empty_elements_take_the_fixed_value() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:simpleType name="Small"><xs:restriction base="xs:int"><xs:maxInclusive value="5"/></xs:restriction></xs:simpleType>
      <xs:complexType name="Attr"><xs:simpleContent><xs:extension base="xs:integer">
        <xs:attribute name="a"/>
      </xs:extension></xs:simpleContent></xs:complexType>
      <xs:element name="s" type="xs:string" fixed="yes"/>
      <xs:element name="n" type="xs:integer" fixed="300"/>
      <xs:element name="r" type="Small" fixed="3"/>
      <xs:element name="c" type="Attr" fixed="1"/>
    </xs:schema>"#,
        &[
            ("s", "", "", true),
            ("s", "i:type='xs:string'", "", true),
            ("s", "", "<!--c--><?p d?>", true),
            ("s", "", " ", false),
            ("s", "", "<![CDATA[no]]>", false),
            ("n", "", "", true),
            ("n", "i:type='xs:int'", "", true),
            // The supplied value is validated against the overriding type.
            ("n", "i:type='xs:byte'", "", false),
            ("r", "", "", true),
            ("c", "a='x'", "", true),
        ],
    );
}

#[test]
fn fixed_values_normalize_whitespace_and_resolve_qnames() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:p="urn:a">
      <xs:simpleType name="Names"><xs:list itemType="xs:QName"/></xs:simpleType>
      <xs:element name="s" type="xs:string" fixed=" a "/>
      <xs:element name="b" type="xs:base64Binary" fixed="AAEC"/>
      <xs:element name="q" type="xs:QName" fixed="p:item"/>
      <xs:element name="u" type="xs:QName" fixed="item"/>
      <xs:element name="l" type="Names" fixed="p:a p:b"/>
    </xs:schema>"#,
        &[
            ("s", "", " a ", true),
            // Identical text, but xs:token collapses the content to "a".
            ("s", "i:type='xs:token'", " a ", false),
            ("s", "i:type='xs:token'", "a", false),
            ("b", "", "AA EC", true),
            ("b", "", "AAED", false),
            ("q", "xmlns:p='urn:a'", "p:item", true),
            ("q", "xmlns:q='urn:a'", "q:item", true),
            ("q", "xmlns:p='urn:b'", "p:item", false),
            ("q", "xmlns:p='urn:a'", "p:other", false),
            ("u", "", "item", true),
            ("u", "xmlns:p='urn:a'", "p:item", false),
            ("q", "", "item", false),
            ("l", "xmlns:z='urn:a'", "z:a   z:b", true),
            ("l", "xmlns:z='urn:b'", "z:a z:b", false),
            ("l", "xmlns:z='urn:a'", "z:a", false),
            ("l", "xmlns:z='urn:a'", "z:a z:b z:b", false),
        ],
    );
}

#[test]
fn empty_content_rejects_whitespace_text() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Base"><xs:sequence><xs:element name="v" minOccurs="0"/></xs:sequence></xs:complexType>
      <xs:element name="e"><xs:complexType><xs:attribute name="a"/></xs:complexType></xs:element>
      <xs:element name="m"><xs:complexType mixed="true"/></xs:element>
      <xs:element name="r"><xs:complexType><xs:complexContent>
        <xs:restriction base="Base"/>
      </xs:complexContent></xs:complexType></xs:element>
      <xs:element name="b" type="Base"/>
    </xs:schema>"#,
        &[
            ("e", "", "", true),
            ("e", "a='1'", "<!--c--><?p d?>", true),
            ("e", "", " ", false),
            ("e", "", "\n", false),
            ("e", "", "<![CDATA[ ]]>", false),
            ("r", "", "", true),
            ("r", "", " ", false),
            ("m", "", " text ", true),
            // Element-only content still allows whitespace between children.
            ("b", "", " <v/> ", true),
            ("b", "", " ", true),
        ],
    );
}

#[test]
fn repeated_choices_split_a_run_over_feasible_repetitions() {
    let choice = |name: &str, occurs: &str, body: &str| {
        format!(
            r#"<xs:element name="{name}"><xs:complexType>
              <xs:choice {occurs}>{body}</xs:choice>
            </xs:complexType></xs:element>"#
        )
    };
    let schema = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{}{}{}{}</xs:schema>"#,
        choice(
            "two",
            "minOccurs='2' maxOccurs='2'",
            "<xs:element name='a' minOccurs='2' maxOccurs='3'/>"
        ),
        choice(
            "wild",
            "minOccurs='2' maxOccurs='2'",
            "<xs:any processContents='skip' minOccurs='2' maxOccurs='3'/>"
        ),
        choice(
            "many",
            "maxOccurs='unbounded'",
            "<xs:element name='a' minOccurs='2' maxOccurs='3'/><xs:element name='b'/>"
        ),
        choice(
            "exact",
            "minOccurs='3' maxOccurs='3'",
            "<xs:element name='a' minOccurs='2' maxOccurs='2'/><xs:element name='b'/>"
        ),
    );
    let a = |n: usize| "<a/>".repeat(n);
    let cases: Vec<(&str, String, bool)> = vec![
        ("two", a(2), false),
        ("two", a(3), false),
        ("two", a(4), true),
        ("two", a(5), true),
        ("two", a(6), true),
        ("two", a(7), false),
        ("wild", a(3), false),
        ("wild", a(4), true),
        ("wild", a(6), true),
        ("wild", a(7), false),
        ("many", a(1), false),
        ("many", a(4), true),
        ("many", format!("{}<b/>{}", a(4), a(7)), true),
        ("many", format!("{}<b/>{}", a(4), a(1)), false),
        ("exact", a(6), true),
        ("exact", format!("{}<b/>", a(4)), true),
        ("exact", a(5), false),
        ("exact", a(4), false),
        ("exact", a(8), false),
    ];
    let cases: Vec<_> = cases
        .iter()
        .map(|(name, body, valid)| (*name, "", body.as_str(), *valid))
        .collect();
    assert_instances(&schema, &cases);
}

#[test]
fn long_sequence_runs_are_dispatched_in_bounded_batches() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType><xs:sequence>
        <xs:element name="item" type="xs:int" maxOccurs="unbounded"/>
        <xs:element name="tail" type="xs:int" minOccurs="0" maxOccurs="unbounded"/>
      </xs:sequence></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    let mut xml = String::from("<r>");
    for i in 0..40_000 {
        xml.push_str(if i % 4_001 == 0 {
            "<item>bad</item>"
        } else {
            "<item>1</item>"
        });
    }
    xml.push_str(&"<tail>bad</tail>".repeat(100));
    xml.push_str("</r>");
    let doc = parse(&xml).unwrap();
    validator.validation_threads = 1;
    let expected = validator.validate(&doc);
    assert_eq!(expected.len(), 110);
    validator.validation_threads = 4;
    let spawned = super::validation::VALIDATION_SPAWNS.with(|c| c.get());
    let before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
    assert_eq!(validator.validate(&doc), expected);
    // 40 000 items in batches of 16 384; the later run starts no team.
    assert_eq!(
        super::validation::PARALLEL_BATCHES.with(|c| c.get()),
        before + 3
    );
    // Three batches share one team. Counting successful spawns catches
    // thread churn even when the validation output is identical.
    assert_eq!(
        super::validation::VALIDATION_SPAWNS.with(|c| c.get()),
        spawned + 4
    );
}

#[test]
fn fixed_durations_compare_months_and_seconds_exactly() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="minute" type="xs:duration" fixed="PT60S"/>
          <xs:element name="month" type="xs:duration" fixed="P1M"/>
          <xs:element name="zero" type="xs:duration" fixed="-PT0.00S"/>
          <xs:element name="neg" type="xs:duration" fixed="-P1Y2M1DT1H1M0.123456789012345678900S"/>
          <xs:element name="huge" type="xs:duration" fixed="PT10000000000000000000000000000000000000000M"/>
        </xs:schema>"#,
        &[
            ("minute", "", "PT1M", true),
            ("minute", "", "-PT1M", false),
            ("minute", "", "P1M", false),
            ("minute", "", "PT1M0.S", false),
            ("minute", "", "PT1M0.0.0S", false),
            ("minute", "", "PT1M0H", false),
            ("month", "", "P30D", false),
            ("zero", "", "P0Y", true),
            ("neg", "", "-P14MT90060.1234567890123456789S", true),
            ("neg", "", "-P14MT90060.12345678901234567891S", false),
            (
                "huge",
                "",
                "PT600000000000000000000000000000000000000000S",
                true,
            ),
        ],
    );
}

#[test]
fn optional_all_requires_members_only_when_present() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base"><xs:all minOccurs="0">
            <xs:element name="v"/><xs:element name="w" minOccurs="0"/>
          </xs:all></xs:complexType>
          <xs:element name="b" type="Base"/>
          <xs:element name="r"><xs:complexType><xs:complexContent><xs:restriction base="Base">
            <xs:all minOccurs="0"><xs:element name="v"/><xs:element name="w" minOccurs="0"/></xs:all>
          </xs:restriction></xs:complexContent></xs:complexType></xs:element>
          <xs:element name="e"><xs:complexType><xs:complexContent><xs:extension base="Base">
            <xs:attribute name="a"/>
          </xs:extension></xs:complexContent></xs:complexType></xs:element>
        </xs:schema>"#,
        &[
            ("r", "", "", true),
            ("r", "", "<w/>", false),
            ("r", "", "<w/><v/>", true),
            ("r", "", "<v/><v/>", false),
            ("b", "", "", true),
            ("e", "a='1'", "", true),
            ("e", "", "<w/>", false),
        ],
    );
}

#[test]
fn model_group_references_keep_their_own_bounds() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:group name="Tail"><xs:sequence><xs:element name="t"/></xs:sequence></xs:group>
          <xs:group name="Either"><xs:choice><xs:element name="a"/><xs:element name="b"/></xs:choice></xs:group>
          <xs:group name="Both"><xs:all><xs:element name="a"/><xs:element name="b"/></xs:all></xs:group>
          <xs:complexType name="Base"><xs:sequence><xs:element name="v"/></xs:sequence></xs:complexType>
          <xs:element name="r"><xs:complexType><xs:complexContent><xs:extension base="Base">
            <xs:group ref="Tail" minOccurs="0" maxOccurs="2"/>
          </xs:extension></xs:complexContent></xs:complexType></xs:element>
          <xs:element name="c"><xs:complexType><xs:group ref="Either" minOccurs="2" maxOccurs="unbounded"/></xs:complexType></xs:element>
          <xs:element name="all"><xs:complexType><xs:group ref="Both" minOccurs="0"/></xs:complexType></xs:element>
        </xs:schema>"#,
        &[
            ("r", "", "<v/>", true),
            ("r", "", "<v/><t/>", true),
            ("r", "", "<v/><t/><t/>", true),
            ("r", "", "<v/><t/><t/><t/>", false),
            ("c", "", "<a/>", false),
            ("c", "", "<a/><b/><a/>", true),
            ("all", "", "", true),
            ("all", "", "<a/>", false),
            ("all", "", "<b/><a/>", true),
        ],
    );
}

#[test]
fn supplied_fixed_qnames_use_schema_bindings_for_values_and_facets() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:p="urn:p">
          <xs:simpleType name="Name"><xs:restriction base="xs:QName"><xs:length value="9"/></xs:restriction></xs:simpleType>
          <xs:simpleType name="Names"><xs:list itemType="Name"/></xs:simpleType>
          <xs:complexType name="Attr"><xs:simpleContent><xs:extension base="Name">
            <xs:attribute name="a"/>
          </xs:extension></xs:simpleContent></xs:complexType>
          <xs:element name="q" type="xs:QName" fixed="p:item"/>
          <xs:element name="c" type="Attr" fixed="p:item"/>
          <xs:element name="d" xmlns="urn:d" fixed="item">
            <xs:simpleType><xs:restriction base="xs:QName"><xs:length value="9"/></xs:restriction></xs:simpleType>
          </xs:element>
          <xs:element name="l" type="Names" xmlns:s="urn:s" fixed="p:item  s:name"/>
        </xs:schema>"#,
        &[
            ("q", "", "", true),
            ("q", "", "p:item", false),
            ("q", "i:type='Name' xmlns:p='other-binding'", "", true),
            ("c", "a='x'", "<!--ok-->", true),
            ("d", "", "", true),
            ("d", "xmlns:q='urn:d'", "q:item", true),
            ("l", "", "", true),
            ("l", "xmlns:p='other-binding'", "", true),
            ("l", "xmlns:p='urn:p'", "p:item s:name", false),
        ],
    );
}

#[test]
fn fixed_mixed_content_disallows_element_children() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Mixed" mixed="true"><xs:sequence>
            <xs:element name="v" minOccurs="0"/>
          </xs:sequence></xs:complexType>
          <xs:element name="r" type="Mixed" fixed="yes"/>
          <xs:element name="e" type="Mixed" fixed=""/>
        </xs:schema>"#,
        &[
            ("r", "", "yes<v/>", false),
            ("r", "", "<v>yes</v>", false),
            ("e", "", "<v/>", false),
            ("r", "", "y<!--ok-->es", true),
            ("r", "", "", true),
        ],
    );
}

#[test]
fn attribute_only_extensions_inherit_empty_content() {
    assert_instances(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base"/>
          <xs:complexType name="Ext"><xs:complexContent><xs:extension base="Base">
            <xs:attribute name="a"/>
          </xs:extension></xs:complexContent></xs:complexType>
          <xs:element name="r" type="Ext"/>
          <xs:element name="s"><xs:complexType><xs:complexContent><xs:extension base="Ext">
            <xs:attribute name="b"/>
          </xs:extension></xs:complexContent></xs:complexType></xs:element>
          <xs:element name="t"><xs:complexType><xs:complexContent><xs:extension base="Ext">
            <xs:sequence><xs:element name="v" minOccurs="0"/></xs:sequence>
          </xs:extension></xs:complexContent></xs:complexType></xs:element>
        </xs:schema>"#,
        &[
            ("r", "", " ", false),
            ("s", "", "<![CDATA[ ]]>", false),
            ("s", "a='1' b='2'", "<!--ok--><?pi ok?>", true),
            ("s", "", "<v/>", false),
            ("t", "", " <v/> ", true),
        ],
    );
}

#[test]
fn long_choices_bound_jobs_and_preserve_error_order_and_worker_budget() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="r"><xs:complexType><xs:sequence>
            <xs:choice maxOccurs="unbounded">
              <xs:element name="a" type="xs:int"/>
              <xs:element name="b" type="xs:int" minOccurs="2" maxOccurs="2"/>
            </xs:choice>
            <xs:element name="tail" type="xs:int" maxOccurs="unbounded"/>
          </xs:sequence></xs:complexType></xs:element>
        </xs:schema>"#,
    )
    .unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    let xml = format!(
        "<r>{}<a>x</a><a>y</a>{}<b>z</b>{}{}</r>",
        "<a>1</a>".repeat(16_383),
        "<a>2</a>".repeat(17_000),
        "<a>3</a>".repeat(100),
        "<tail>bad</tail>".repeat(100)
    );
    let doc = parse(&xml).unwrap();
    validator.validation_threads = 1;
    let expected = validator.validate(&doc);
    assert_eq!(expected.len(), 104);
    validator.validation_threads = 4;
    let spawned = super::validation::VALIDATION_SPAWNS.with(|c| c.get());
    let before = super::validation::PARALLEL_BATCHES.with(|c| c.get());
    assert_eq!(validator.validate(&doc), expected);
    let capacity = super::validation::CHOICE_JOB_CAPACITY.with(|c| c.get());
    assert!(capacity <= 16_384, "choice capacity was {capacity}");
    assert_eq!(
        super::validation::PARALLEL_BATCHES.with(|c| c.get()),
        before + 3
    );
    // Three batches share one team. Counting successful spawns catches
    // thread churn even when the validation output is identical.
    assert_eq!(
        super::validation::VALIDATION_SPAWNS.with(|c| c.get()),
        spawned + 4
    );
}

/// cvc-id is a validation-root check. The first and last siblings may be
/// assessed by different workers, and a later batch may supply the owner.
#[test]
fn id_table_spans_sibling_workers() {
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType><xs:sequence>
        <xs:element name="row" maxOccurs="unbounded"><xs:complexType>
          <xs:attribute name="id" type="xs:ID"/>
          <xs:attribute name="ref" type="xs:IDREF"/>
        </xs:complexType></xs:element>
      </xs:sequence></xs:complexType></xs:element>
    </xs:schema>"#,
    )
    .unwrap();
    let mut validator = XsdValidator::from_schema(&schema).unwrap();
    for workers in [1, 4] {
        validator.validation_threads = workers;
        for (first, valid) in [("ref='x'", true), ("id='x'", false), ("ref='y'", false)] {
            let xml = format!("<r><row {first}/>{}<row id='x'/></r>", "<row/>".repeat(256));
            let errors = validator.validate(&parse(&xml).unwrap());
            assert_eq!(
                errors.is_empty(),
                valid,
                "{workers} workers, {first}: {errors:?}"
            );
        }
    }
}

mod review_scaling;
