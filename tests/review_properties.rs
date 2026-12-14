//! Independent oracles and regression tests for PR 83.

mod common;

use common::parse;
use std::collections::BTreeSet;
use uppsala::{ValidationError, XmlError, XmlResult, XmlWriteOptions, XsdValidator, XSI_NAMESPACE};

fn schema(body: &str) -> String {
    format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' xmlns:xsi='{XSI_NAMESPACE}'>{body}</xs:schema>")
}

fn build(body: &str) -> XmlResult<XsdValidator> {
    let source = schema(body);
    let doc = parse(&source).expect("fixture must be XML");
    XsdValidator::from_schema(&doc)
}

fn errors(v: &XsdValidator, xml: &str) -> Vec<ValidationError> {
    v.validate(&parse(xml).expect("instance must reach assessment"))
}

fn accepts(v: &XsdValidator, xml: &str) -> bool {
    errors(v, xml).is_empty()
}

// Enumerate words directly, independently of the validator's occurrence
// arithmetic. A word can have more than one successful partition.
fn words(alphabet: &[char], max: usize) -> Vec<String> {
    let mut result = vec![String::new()];
    let mut start = 0;
    for _ in 0..max {
        let end = result.len();
        for index in start..end {
            for c in alphabet {
                let mut word = result[index].clone();
                word.push(*c);
                result.push(word);
            }
        }
        start = end;
    }
    result
}

#[test]
fn repeated_sequence_matches_an_enumerated_language() {
    // All words through one past the longest possible run, including
    // impossible suffix positions and gaps between exact repetitions.
    for (min, max) in [(1, 2), (2, 2)] {
        let runs: Vec<_> = (min..=max)
            .flat_map(|count| ["", "y"].map(|suffix| "x".repeat(count) + suffix))
            .collect();
        let mut language = BTreeSet::new();
        for left in &runs {
            for right in &runs {
                language.insert(format!("{left}{right}"));
            }
        }
        let term = format!("<xs:element name='x' minOccurs='{min}' maxOccurs='{max}'/>");
        for particle in [term.clone(), format!("<xs:sequence>{term}</xs:sequence>")] {
            let v = build(&format!(
                "<xs:element name='r'><xs:complexType>
                 <xs:sequence minOccurs='2' maxOccurs='2'>{particle}
                  <xs:element name='y' minOccurs='0'/>
                 </xs:sequence></xs:complexType></xs:element>"
            ))
            .unwrap();
            for word in words(&['x', 'y'], 2 * (max + 1) + 1) {
                let children: String = word.chars().map(|c| format!("<{c}/>")).collect();
                let xml = format!("<r>{children}</r>");
                let result = errors(&v, &xml);
                assert_eq!(
                    result.is_empty(),
                    language.contains(&word),
                    "{particle} {xml} {result:?}"
                );
            }
        }
    }
}

fn restriction(base: &str, derived: &str) -> XmlResult<XsdValidator> {
    build(&format!(
        "<xs:complexType name='B'>{base}</xs:complexType>
         <xs:complexType name='D'><xs:complexContent>
          <xs:restriction base='B'>{derived}</xs:restriction>
         </xs:complexContent></xs:complexType>
         <xs:element name='b' type='B'/><xs:element name='d' type='D'/>"
    ))
}

#[test]
fn narrowing_attribute_uses_preserves_base_acceptance() {
    for base_required in [false, true] {
        for derived_required in [false, true] {
            for (ty, lo, hi) in [
                ("byte", i8::MIN as i64, i8::MAX as i64),
                ("short", i16::MIN as i64, i16::MAX as i64),
                ("int", i32::MIN as i64, i32::MAX as i64),
            ] {
                let attr = |name: &str, required| {
                    let usage = if required { "required" } else { "optional" };
                    format!("<xs:attribute name='code' type='xs:{name}' use='{usage}'/>")
                };
                let result = restriction(&attr("int", base_required), &attr(ty, derived_required));
                if base_required && !derived_required {
                    let error = result.err().expect("required use was weakened");
                    assert!(error.to_string().contains("required"), "{error}");
                    continue;
                }
                let v = result.unwrap();
                assert_eq!(accepts(&v, "<b/>"), !base_required);
                assert_eq!(accepts(&v, "<d/>"), !derived_required);
                for value in [lo - 1, lo, -1, 0, 1, hi, hi + 1] {
                    let base = accepts(&v, &format!("<b code='{value}'/>"));
                    let derived = accepts(&v, &format!("<d code='{value}'/>"));
                    assert_eq!(base, i32::try_from(value).is_ok(), "base {value}");
                    assert_eq!(derived, (lo..=hi).contains(&value), "{ty} {value}");
                    assert!(!derived || base, "{ty} widened the base at {value}");
                }
            }
        }
    }
}

#[test]
fn restricted_wildcard_accepts_exactly_the_narrower_namespace_set() {
    let wildcard =
        |set: &str| format!("<xs:anyAttribute namespace='{set}' processContents='skip'/>");
    let names = ["urn:a", "urn:b", "urn:c"];
    for mask in 1..8 {
        let allowed: Vec<_> = names
            .iter()
            .enumerate()
            .filter_map(|(i, name)| (mask & (1 << i) != 0).then_some(*name))
            .collect();
        let v = restriction(&wildcard(&names.join(" ")), &wildcard(&allowed.join(" "))).unwrap();
        for ns in names.into_iter().chain(["urn:d"]) {
            let xml = |root| format!("<{root} xmlns:p='{ns}' p:code='1'/>");
            assert_eq!(accepts(&v, &xml("b")), names.contains(&ns), "{ns}");
            assert_eq!(accepts(&v, &xml("d")), allowed.contains(&ns), "{mask} {ns}");
        }
    }
    let v = restriction(&wildcard("##local"), "<xs:attribute name='code'/>").unwrap();
    assert!(accepts(&v, "<d code='1'/>"));
    assert!(!accepts(&v, "<d extra='1'/>"));
}

fn fixed_restriction(global: bool, fixed: &str) -> XmlResult<XsdValidator> {
    let declaration = "<xs:attribute name='code' type='xs:int' fixed='1'/>";
    let (top, base) = if global {
        (declaration, "<xs:attribute ref='code'/>")
    } else {
        ("", declaration)
    };
    build(&format!(
        "{top}<xs:complexType name='B'>{base}</xs:complexType>
        <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>
        <xs:attribute name='code' type='xs:int' {fixed}/>
        </xs:restriction></xs:complexContent></xs:complexType>
        <xs:element name='b' type='B'/><xs:element name='d' type='D'/>"
    ))
}

#[test]
fn fixed_attribute_restriction_compares_typed_values() {
    for global in [false, true] {
        let v = fixed_restriction(global, "fixed='01'").unwrap();
        for root in ["b", "d"] {
            for value in ["1", "01", "+1", "2"] {
                let xml = format!("<{root} code='{value}'/>");
                assert_eq!(accepts(&v, &xml), value != "2", "{xml}, global={global}");
            }
        }
    }
}

fn assertion(expression: &str) -> XsdValidator {
    build(&format!(
        "<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='a' type='xs:string' minOccurs='0' maxOccurs='unbounded'/>
        <xs:element name='b' type='xs:string' minOccurs='0' maxOccurs='unbounded'/>
        </xs:sequence><xs:assert test=\"{expression}\"/></xs:complexType></xs:element>"
    ))
    .unwrap()
}

fn items(name: &str, values: &str) -> String {
    values
        .chars()
        .map(|c| format!("<{name}>{c}</{name}>"))
        .collect()
}

fn compare_pairs(left: &str, right: &str, op: &str) -> bool {
    left.chars().any(|a| {
        right.chars().any(|b| match op {
            "=" => a == b,
            "!=" => a != b,
            "&lt;" => a < b,
            "&lt;=" => a <= b,
            ">" => a > b,
            ">=" => a >= b,
            _ => unreachable!(),
        })
    })
}

fn check_assertion(v: &XsdValidator, expr: &str, xml: &str, expected: bool) {
    let result = errors(v, xml);
    assert_eq!(result.is_empty(), expected, "{expr} {xml} {result:?}");
    if !expected {
        assert_eq!(result.len(), 1);
        assert!(result[0].message.contains("Assertion"), "{result:?}");
    }
}

#[test]
fn xsd_node_comparisons_quantify_over_pairs() {
    let sequences = words(&['x', 'y'], 2);
    for op in ["=", "!=", "&lt;", "&lt;=", ">", ">="] {
        let expr = format!("a {op} b");
        let v = assertion(&expr);
        for left in &sequences {
            for right in &sequences {
                let xml = format!("<r>{}{}</r>", items("a", left), items("b", right));
                check_assertion(&v, &expr, &xml, compare_pairs(left, right, op));
            }
        }
    }
}

#[test]
fn compact_edits_survive_both_standalone_writers_and_reparse() {
    let opts = XmlWriteOptions::compact();
    let mut doc = parse("<root xmlns:p='urn:p'><p:item>c<![CDATA[d]]></p:item></root>").unwrap();
    let node = doc
        .first_child_element_by_name_ns(doc.document_element().unwrap(), "urn:p", "item")
        .unwrap();
    let mut previous = None;
    for _ in 0..8 {
        for value in [Some(""), Some("a&<b"), Some("é"), None, None] {
            let old = match value {
                Some(s) => doc.set_attribute_compact(node, "a", None, None, s),
                None => doc.remove_attribute_compact(node, "a", None),
            }
            .unwrap();
            assert_eq!(old.as_deref(), previous);
            previous = value;
            assert!(doc.is_compact());
            for ascii in [false, true] {
                let mut bytes = vec![];
                let mut stream = vec![];
                doc.write_node_standalone_bytes(node, &opts, ascii, &mut bytes);
                doc.write_node_standalone_to_writer(node, &opts, ascii, &mut stream)
                    .unwrap();
                assert_eq!(bytes, stream);
                let result = parse(std::str::from_utf8(&stream).unwrap()).unwrap();
                let root = result.document_element().unwrap();
                assert_eq!(
                    result.element_qname_parts(root),
                    Some((Some("urn:p"), Some("p"), "item"))
                );
                assert_eq!(result.get_attribute(root, "a"), value);
                assert_eq!(result.text_content_deep(root), "cd");
            }
        }
    }
}

fn lax_children(extended: bool) -> XsdValidator {
    let root = if extended {
        "<xs:element name='r'><xs:complexType><xs:complexContent>
          <xs:extension base='xs:anyType'><xs:attribute name='code' type='xs:int'/></xs:extension>
         </xs:complexContent></xs:complexType></xs:element>"
    } else {
        "<xs:element name='r' type='xs:anyType'/>"
    };
    build(&format!("<xs:element name='known' type='xs:int'/>{root}")).unwrap()
}

fn union_ref(members: &str) -> XsdValidator {
    build(&format!(
        "<xs:simpleType name='U'><xs:union memberTypes='{members}'/></xs:simpleType>
        <xs:element name='r'><xs:complexType>
        <xs:attribute name='key' type='xs:ID'/>
        <xs:attribute name='to' type='U' default='ghost'/>
        </xs:complexType></xs:element>"
    ))
    .unwrap()
}

fn enumeration(default: &str) -> XmlResult<XsdValidator> {
    build(&format!(
        "<xs:simpleType name='T'><xs:restriction base='xs:int'>
        <xs:enumeration value='1'/></xs:restriction></xs:simpleType>
        <xs:element name='r' type='T' default='{default}'/>"
    ))
}

#[test]
fn lax_assessment_distinguishes_known_children_and_unknown_children() {
    for extended in [false, true] {
        let v = lax_children(extended);
        assert!(accepts(&v, "<r><known>7</known><unknown/></r>"));
        if extended {
            let result = errors(&v, "<r code='bad'><known>7</known></r>");
            assert_eq!(result.len(), 1, "{result:?}");
            assert!(result[0].message.contains("bad"), "{result:?}");
        } else {
            assert!(!accepts(&v, "<r><known>bad</known></r>"));
        }
    }
}

#[test]
fn union_member_order_and_resolved_reference_controls() {
    let string = union_ref("xs:string xs:IDREF");
    let reference = union_ref("xs:IDREF xs:string");
    for attr in ["", " to='ghost'"] {
        assert!(accepts(&string, &format!("<r{attr}/>")));
        assert!(accepts(&reference, &format!("<r key='ghost'{attr}/>")));
    }
    // A name cannot contain a space. The second member must be selected.
    assert!(accepts(&reference, "<r to='two words'/>"));
}

#[test]
fn integer_enumeration_checks_schema_and_instance_values() {
    let v = enumeration("1").unwrap();
    assert!(accepts(&v, "<r/>"));
    assert!(accepts(&v, "<r>1</r>"));
    let e = enumeration("2").err().expect("invalid default");
    assert!(
        e.to_string().contains("not one of the allowed values"),
        "{e}"
    );
    let result = errors(&v, "<r>2</r>");
    assert_eq!(result.len(), 1);
    assert!(
        result[0].message.contains("not one of the allowed values"),
        "{result:?}"
    );
}

// Keep negative witnesses alongside the positive controls above.

// PR 83 r4909865353
#[test]
fn review_complex_base_kind() {
    let mut accepted = vec![];
    for base in ["xs:int", "I", "B"] {
        let result = build(&format!(
            "<xs:complexType name='D'><xs:complexContent>
             <xs:restriction base='{base}'/></xs:complexContent></xs:complexType>
             <xs:simpleType name='I'><xs:restriction base='xs:int'/></xs:simpleType>
             <xs:complexType name='B'/><xs:element name='r' type='D'/>"
        ));
        if base == "B" {
            assert!(accepts(&result.unwrap(), "<r/>"));
        } else if result.is_ok() {
            accepted.push(base);
        }
    }
    assert!(accepted.is_empty(), "simple bases accepted: {accepted:?}");
}

// PR 83 r4909865713
#[test]
fn review_restriction_adds_attribute() {
    let attr = "<xs:attribute name='code'/>";
    let control = restriction(
        "<xs:anyAttribute namespace='##local' processContents='skip'/>",
        attr,
    )
    .unwrap();
    assert!(accepts(&control, "<d code='1'/>"));
    if let Ok(v) = restriction("", attr) {
        assert!(!accepts(&v, "<b code='1'/>"));
        panic!(
            "illegal restriction built, derived accepts code: {}",
            accepts(&v, "<d code='1'/>")
        );
    }
}

// PR 83 r4909865760
#[test]
fn review_restriction_widens_wildcard() {
    let wildcard =
        |ns, mode| format!("<xs:anyAttribute namespace='{ns}' processContents='{mode}'/>");
    let mut accepted = vec![];
    for (before, ns, after) in [
        ("skip", "##any", "skip"),
        ("strict", "urn:a", "lax"),
        ("strict", "urn:a", "skip"),
        ("lax", "urn:a", "skip"),
    ] {
        if restriction(&wildcard("urn:a", before), &wildcard(ns, after)).is_ok() {
            accepted.push((before, ns, after));
        }
    }
    assert!(
        accepted.is_empty(),
        "wildcard widenings accepted: {accepted:?}"
    );
}

// PR 83 r4909865812
#[test]
fn review_restriction_changes_fixed_value() {
    let mut accepted = vec![];
    for global in [false, true] {
        for fixed in ["fixed='2'", ""] {
            if let Ok(v) = fixed_restriction(global, fixed) {
                assert!(!accepts(&v, "<b code='2'/>"));
                accepted.push((global, fixed, accepts(&v, "<d code='2'/>")));
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "illegal restrictions (global, constraint, accepts 2): {accepted:?}"
    );
}

// PR 83 r4909865866
#[test]
fn review_any_type_extension_assesses_children() {
    let v = lax_children(true);
    let result = errors(&v, "<r code='1'><known>bad</known></r>");
    assert_eq!(result.len(), 1, "expected one child type error: {result:?}");
    assert!(result[0].message.contains("bad"), "{result:?}");
}

// PR 83 r4909865906
#[test]
fn review_selected_union_idref() {
    let v = union_ref("xs:IDREF xs:string");
    let mut missed = vec![];
    for xml in ["<r/>", "<r to='ghost'/>"] {
        let result = errors(&v, xml);
        if result.is_empty() {
            missed.push(xml);
        } else {
            assert_eq!(result.len(), 1, "{result:?}");
            assert_eq!(
                result[0].message,
                "ID/IDREF 'ghost' has no matching ID binding"
            );
        }
    }
    // Element content and a list whose first item selects string and
    // second selects IDREF. The numeric spelling cannot be an NCName.
    let members = build(
        "<xs:simpleType name='U'><xs:union memberTypes='xs:IDREF xs:string'/></xs:simpleType>
        <xs:simpleType name='Refs'><xs:list itemType='U'/></xs:simpleType>
        <xs:element name='value' type='U'/><xs:element name='list' type='Refs'/>",
    )
    .unwrap();
    assert!(accepts(&members, "<list>1 2</list>"));
    for xml in ["<value>ghost</value>", "<list>1 ghost</list>"] {
        let result = errors(&members, xml);
        if result.is_empty() {
            missed.push(xml);
        } else {
            assert_eq!(result.len(), 1, "{result:?}");
            assert_eq!(
                result[0].message,
                "ID/IDREF 'ghost' has no matching ID binding"
            );
        }
    }
    let owner = build(
        "<xs:simpleType name='U'><xs:union memberTypes='xs:ID xs:string'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='key' type='U'/>
        <xs:attribute name='to' type='xs:IDREF'/></xs:complexType></xs:element>",
    )
    .unwrap();
    let unresolved = errors(&owner, "<r key='target' to='target'/>");
    assert!(
        missed.is_empty() && unresolved.is_empty(),
        "missing IDREF diagnostics for {missed:?}, selected ID failed to bind: {unresolved:?}"
    );
}

// PR 83 r4909865952
#[test]
fn review_literal_comparison_truth_table() {
    let mut wrong = vec![];
    for op in ["=", "!="] {
        for expr in [format!("a {op} 'x'"), format!("'x' {op} a")] {
            let v = assertion(&expr);
            for word in words(&['x', 'y'], 2) {
                let xml = format!("<r>{}</r>", items("a", &word));
                let result = errors(&v, &xml);
                assert!(
                    result.iter().all(|e| e.message.contains("Assertion")),
                    "{result:?}"
                );
                if result.is_empty() != compare_pairs(&word, "x", op) {
                    wrong.push((expr.clone(), word));
                }
            }
        }
    }
    // Type alternatives see unassessed attributes. An empty attribute
    // sequence must select the default.
    let v = build(
        r#"<xs:complexType name="N"><xs:simpleContent><xs:extension base="xs:int">
        <xs:attribute name="kind"/></xs:extension></xs:simpleContent></xs:complexType>
        <xs:element name="r"><xs:alternative test="@kind != 'x'" type="N"/>
        <xs:alternative type="xs:anyType"/></xs:element>"#,
    )
    .unwrap();
    for (attr, expected) in [("", true), (" kind='x'", true), (" kind='y'", false)] {
        let xml = format!("<r{attr}>bad</r>");
        if accepts(&v, &xml) != expected {
            wrong.push(("@kind != 'x'".into(), xml));
        }
    }
    assert!(wrong.is_empty(), "wrong literal comparisons: {wrong:?}");
}

// PR 83 r4909865998
#[test]
fn review_equivalent_integer_spellings() {
    let control = enumeration("1").unwrap();
    let mut rejected = vec![];
    for spelling in ["01", "+1", "001"] {
        if let Err(e) = enumeration(spelling) {
            assert!(
                e.to_string().contains("not one of the allowed values"),
                "{e}"
            );
            rejected.push(("schema", spelling));
        }
        let result = errors(&control, &format!("<r>{spelling}</r>"));
        if !result.is_empty() {
            assert!(
                result[0].message.contains("not one of the allowed values"),
                "{result:?}"
            );
            rejected.push(("instance", spelling));
        }
    }
    assert!(rejected.is_empty(), "integer 1 rejected: {rejected:?}");
}

fn instance(v: &XsdValidator, xml: &str, expected_error: Option<&str>) {
    let errors = v.validate(&parse(xml).expect("well-formed instance fixture"));
    let ok = match expected_error {
        None => errors.is_empty(),
        Some(token) => errors
            .iter()
            .any(|e| e.message.to_lowercase().contains(token)),
    };
    assert!(ok, "{xml} expected {expected_error:?}, got {errors:?}");
}

fn invalid_schema(body: &str, tokens: &[&str]) {
    match build(body) {
        Err(XmlError::Validation(e)) => assert!(
            tokens.iter().any(|t| e.message.to_lowercase().contains(t)),
            "check diagnostic {e:?}"
        ),
        Err(e) => panic!("unexpected error {e:?}"),
        Ok(_) => panic!("incorrectly compiled {body}"),
    }
}

// PR 83 r4910658480
#[test]
fn review_incomparable() {
    for expr in ["@a != @b", "not(@b = @a)"] {
        let schema = |ty: &str| {
            format!(
                "<xs:element name='r'><xs:complexType>
        <xs:attribute name='a' type='xs:boolean'/><xs:attribute name='b' type='xs:{ty}'/>
        <xs:assert test='{expr}'/></xs:complexType></xs:element>"
            )
        };
        let v = build(&schema("boolean")).unwrap();
        instance(&v, "<r a='true' b='false'/>", None);
        instance(&v, "<r a='true' b='1'/>", Some("assert"));
        instance(
            &build(&schema("string")).unwrap(),
            "<r a='true' b='hi'/>",
            Some("xpty0004"),
        );
    }
}

// PR 83 r4910658533
#[test]
fn review_nilled() {
    for expr in ["a = b", "b = a", "a != b", "b != a"] {
        for ty in ["string", "anyType"] {
            let v = build(&format!("<xs:element name='r'><xs:complexType><xs:sequence>
            <xs:element name='a' type='xs:string' nillable='true'/><xs:element name='b' type='xs:{ty}'/>
            </xs:sequence><xs:assert test='{expr}'/></xs:complexType></xs:element>")).unwrap();
            instance(
                &v,
                "<r><a/><b/></r>",
                expr.contains('!').then_some("assert"),
            );
            instance(
                &v,
                &format!("<r xmlns:xsi='{XSI_NAMESPACE}'><a xsi:nil='true'/><b/></r>"),
                Some("assert"),
            );
        }
    }
}

// PR 83 r4910658646
#[test]
fn review_qname() {
    let v = build(
        "<xs:simpleType name='T'><xs:restriction base='xs:QName'>
        <xs:enumeration xmlns:p='urn:a' value='p:x'/></xs:restriction></xs:simpleType>
        <xs:element name='r' type='T'/>",
    )
    .unwrap();
    instance(&v, "<r xmlns:p='urn:a'>p:x</r>", None);
    instance(&v, "<r xmlns:p='urn:b'>p:x</r>", Some("allowed"));
    instance(&v, "<r xmlns:q='urn:a'>q:x</r>", None);
}

// PR 83 r4910658706
#[test]
fn review_duration() {
    for (fixed, valid) in [("PT0.5S", "PT.5S"), ("PT1S", "PT1.S"), ("PT60S", "PT1M0.S")] {
        let v = build(&format!(
            "<xs:element name='r' type='xs:duration' fixed='{fixed}'/>"
        ))
        .unwrap();
        instance(&v, &format!("<r>{fixed}</r>"), None);
        instance(&v, "<r>PT.S</r>", Some("duration"));
        instance(&v, &format!("<r>{valid}</r>"), None);
    }
}

// PR 83 r4910658767
#[test]
fn review_empty_restriction() {
    for min in [0, 1] {
        let base = format!(
            "<xs:complexType name='B'><xs:sequence><xs:element name='x' minOccurs='{min}'/>
        </xs:sequence></xs:complexType><xs:element name='b' type='B'/>"
        );
        instance(
            &build(&base).unwrap(),
            "<b/>",
            (min == 1).then_some("occurrence"),
        );
        let both = format!(
            "{base}<xs:element name='d'><xs:complexType><xs:complexContent>
        <xs:restriction base='B'/></xs:complexContent></xs:complexType></xs:element>"
        );
        if min == 0 {
            instance(&build(&both).unwrap(), "<d/>", None);
        } else {
            invalid_schema(&both, &["empt", "restrict"]);
        }
    }
}

// PR 83 r4910658836
#[test]
fn review_extension_kind() {
    let schema = |kind: &str| {
        format!("<xs:complexType name='B'><xs:sequence><xs:element name='x'/>
        </xs:sequence></xs:complexType><xs:element name='d'><xs:complexType><xs:{kind}>
        <xs:extension base='B'><xs:attribute name='c'/></xs:extension></xs:{kind}></xs:complexType></xs:element>")
    };
    instance(
        &build(&schema("complexContent")).unwrap(),
        "<d c='ok'><x/></d>",
        None,
    );
    invalid_schema(&schema("simpleContent"), &["simple", "extension"]);
}

// PR 83 r4910658892
#[test]
fn review_supplied_text() {
    for vc in ["default", "fixed"] {
        for alternative in [false, true] {
            let (select, attr) = if alternative {
                (
                    "<xs:alternative test='true()' type='Empty'/>",
                    String::new(),
                )
            } else {
                ("", format!("xmlns:xsi='{XSI_NAMESPACE}' xsi:type='Empty'"))
            };
            let v = build(&format!("<xs:complexType name='Empty'/><xs:element name='r' type='xs:anyType' {vc}='abc'>{select}</xs:element>")).unwrap();
            instance(&v, &format!("<r {attr}>abc</r>"), Some("empty"));
            instance(&v, &format!("<r {attr}/>"), Some("empty"));
        }
    }
}

// PR 83 r4910658936
#[test]
fn review_pattern_steps() {
    for ty in ["T", "V"] {
        let v = build(&format!(
            "<xs:simpleType name='T'><xs:restriction base='xs:string'>
        <xs:pattern value='red'/><xs:pattern value='blue'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='U'><xs:union memberTypes='T xs:int'/></xs:simpleType>
        <xs:simpleType name='V'><xs:union memberTypes='U xs:boolean'/></xs:simpleType>
        <xs:element name='r' type='{ty}'/>"
        ))
        .unwrap();
        instance(
            &v,
            "<r>green</r>",
            Some(if ty == "T" { "pattern" } else { "union" }),
        );
        instance(&v, "<r>red</r>", None);
        instance(&v, "<r>blue</r>", None);
    }
    let v = build("<xs:simpleType name='A'><xs:restriction base='xs:string'><xs:pattern value='r.*'/></xs:restriction></xs:simpleType>
    <xs:simpleType name='B'><xs:restriction base='A'><xs:pattern value='.*d'/></xs:restriction></xs:simpleType>
    <xs:element name='r' type='B'/>").unwrap();
    instance(&v, "<r>red</r>", None);
    for xml in ["<r>rug</r>", "<r>bed</r>"] {
        instance(&v, xml, Some("pattern"));
    }
}

// PR 83 r4910658973
#[test]
fn review_builtin_xsi() {
    let v = build(
        "<xs:element name='r'><xs:complexType>
        <xs:attribute ref='xsi:schemaLocation' fixed='urn:a a.xsd'/></xs:complexType></xs:element>",
    )
    .unwrap();
    let xml = |pair: &str| format!("<r xmlns:xsi='{XSI_NAMESPACE}' xsi:schemaLocation='{pair}'/>");
    instance(&v, &xml("urn:a a.xsd"), None);
    instance(&v, &xml("urn:a b.xsd"), Some("fixed"));
    instance(&v, &xml("urn:a   a.xsd"), None);
}

#[test]
fn review_inherited_empty_restriction() {
    for min in [0, 1] {
        let schema = format!("<xs:group name='G'><xs:choice><xs:element name='x'/></xs:choice></xs:group>
          <xs:complexType name='A'><xs:group ref='G' minOccurs='{min}'/></xs:complexType>
          <xs:complexType name='B'><xs:complexContent><xs:extension base='A'/></xs:complexContent></xs:complexType>
          <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'/></xs:complexContent></xs:complexType>
          <xs:element name='r' type='D'/>");
        if min == 0 {
            instance(&build(&schema).unwrap(), "<r/>", None);
        } else {
            invalid_schema(&schema, &["emptiable"]);
        }
    }
}

#[test]
fn review_restricted_exclusions_and_processing() {
    let wc = |constraint: &str| format!("<xs:anyAttribute {constraint} processContents='skip'/>");
    let base = wc("notNamespace='urn:a ##local'");
    for (constraint, valid) in [
        ("notNamespace='urn:a urn:b ##local'", true),
        ("notNamespace='urn:a'", false),
        ("notNamespace='##local'", false),
        ("namespace='urn:a'", false),
        ("namespace='urn:b'", true),
    ] {
        assert_eq!(
            restriction(&base, &wc(constraint)).is_ok(),
            valid,
            "{constraint}"
        );
    }
    let schema = |extra: &str| {
        format!("<xs:complexType name='A'>{base}</xs:complexType>
      <xs:complexType name='B'><xs:complexContent><xs:extension base='A'>{extra}</xs:extension></xs:complexContent></xs:complexType>
      <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>{}</xs:restriction></xs:complexContent></xs:complexType>
      <xs:element name='d' type='D'/>",wc("namespace='##any'"))
    };
    invalid_schema(&schema(&wc("namespace='urn:a'")), &["wildcard"]);
    let v = build(&schema(&wc("namespace='urn:a ##local'"))).unwrap();
    instance(&v, "<d xmlns:p='urn:a' p:x='1' y='2'/>", None);
    let attr = "<xs:attribute name='code' type='xs:int'/>";
    assert!(restriction("<xs:anyAttribute processContents='strict'/>", attr).is_err());
    assert!(restriction("<xs:anyAttribute processContents='lax'/>", attr).is_ok());
}

#[test]
fn review_fixed_qnames_keep_each_declarations_bindings() {
    for (uri, valid) in [("urn:a", true), ("urn:b", false)] {
        let schema = format!(
            "<xs:complexType name='B'>
          <xs:attribute xmlns:p='urn:a' name='k' type='xs:QName' fixed='p:x'/></xs:complexType>
          <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>
          <xs:attribute xmlns:q='{uri}' name='k' type='xs:QName' fixed='q:x'/>
          </xs:restriction></xs:complexContent></xs:complexType><xs:element name='d' type='D'/>"
        );
        if valid {
            let v = build(&schema).unwrap();
            instance(&v, "<d xmlns:z='urn:a' k='z:x'/>", None);
            instance(&v, "<d xmlns:z='urn:b' k='z:x'/>", Some("fixed"));
        } else {
            invalid_schema(&schema, &["fixed"]);
        }
    }
}

#[test]
fn review_supplied_text_retains_other_errors() {
    let v = build(
        "<xs:complexType name='T'><xs:sequence><xs:element name='x'/></xs:sequence>
        <xs:attribute name='code' use='required'/></xs:complexType>
        <xs:element name='r' type='xs:anyType' default='abc'/>",
    )
    .unwrap();
    let xml = format!("<r xmlns:xsi='{XSI_NAMESPACE}' xsi:type='T'/>");
    let result = errors(&v, &xml);
    for expected in ["code", "element-only", "occurrence"] {
        assert!(
            result.iter().any(|e| e.message.contains(expected)),
            "{result:?}"
        );
    }
    instance(&v, "<r/>", None);
}

#[test]
fn review_list_enumeration_compares_items_and_preserves_string_spaces() {
    let v = build("<xs:simpleType name='Numbers'><xs:list itemType='xs:int'/></xs:simpleType>
        <xs:simpleType name='Pair'><xs:restriction base='Numbers'><xs:enumeration value='01 2'/></xs:restriction></xs:simpleType>
        <xs:element name='r' type='Pair' default='1 02'/>
        <xs:element name='s'><xs:simpleType><xs:restriction base='xs:string'>
        <xs:enumeration value=' x '/></xs:restriction></xs:simpleType></xs:element>").unwrap();
    instance(&v, "<r>+1   002</r>", None);
    instance(&v, "<r>2 1</r>", Some("allowed"));
    instance(&v, "<s> x </s>", None);
    instance(&v, "<s>x</s>", Some("allowed"));
}

#[test]
fn review_restricted_union_patterns_inside_another_union() {
    let v = build(
        "<xs:simpleType name='U'><xs:union memberTypes='xs:string xs:int'/></xs:simpleType>
        <xs:simpleType name='Colors'><xs:restriction base='U'>
          <xs:pattern value='red'/><xs:pattern value='blue'/>
        </xs:restriction></xs:simpleType>
        <xs:simpleType name='T'><xs:union memberTypes='Colors xs:boolean'/></xs:simpleType>
        <xs:element name='r' type='T'/>",
    )
    .unwrap();
    for value in ["red", "blue", "true"] {
        instance(&v, &format!("<r>{value}</r>"), None);
    }
    instance(&v, "<r>green</r>", Some("union"));
}

#[test]
fn review_union_selection_discards_failed_id_candidates() {
    let v = build("<xs:simpleType name='K'><xs:restriction base='xs:ID'><xs:pattern value='key'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='U'><xs:union memberTypes='K xs:string'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='code' type='U'/>
        <xs:attribute name='to' type='xs:IDREF'/></xs:complexType></xs:element>").unwrap();
    instance(&v, "<r code='key' to='key'/>", None);
    instance(&v, "<r code='other' to='other'/>", Some("no matching id"));
}

#[test]
fn review_inherited_enumerations_preserve_the_base_value_space() {
    let v = build("<xs:simpleType name='B'><xs:restriction base='xs:string'>
          <xs:enumeration value=' x '/><xs:enumeration value='y'/>
        </xs:restriction></xs:simpleType>
        <xs:simpleType name='D'><xs:restriction base='B'><xs:whiteSpace value='collapse'/></xs:restriction></xs:simpleType>
        <xs:element name='r' type='D'/>").unwrap();
    instance(&v, "<r> y </r>", None);
    instance(&v, "<r> x </r>", Some("allowed"));
}

#[test]
fn review_restricting_an_extension_of_any_type_to_empty() {
    let v = build("<xs:complexType name='B'><xs:complexContent><xs:extension base='xs:anyType'>
          <xs:attribute name='code'/></xs:extension></xs:complexContent></xs:complexType>
        <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'/></xs:complexContent></xs:complexType>
        <xs:element name='r' type='D'/>").unwrap();
    instance(&v, "<r/>", None);
    instance(&v, "<r><x/></r>", Some("empty"));
}

#[test]
fn review_rejected_union_element_cannot_supply_an_id() {
    let v = build("<xs:simpleType name='U'><xs:union memberTypes='xs:ID xs:string'/></xs:simpleType>
        <xs:simpleType name='K'><xs:restriction base='U'><xs:pattern value='key'/></xs:restriction></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:sequence><xs:element name='k' type='K'/></xs:sequence>
        <xs:attribute name='to' type='xs:IDREF'/></xs:complexType></xs:element>").unwrap();
    instance(&v, "<r to='key'><k>key</k></r>", None);
    let result = errors(&v, "<r to='other'><k>other</k></r>");
    for expected in ["pattern", "no matching ID binding"] {
        assert!(
            result.iter().any(|e| e.message.contains(expected)),
            "{result:?}"
        );
    }
}

#[test]
fn review_explicit_xsi_references_use_builtin_types_at_construction() {
    for (name, valid, invalid) in [
        ("nil", "true", "maybe"),
        ("type", "xs:int", "unbound:int"),
        ("noNamespaceSchemaLocation", "file.xsd", "bad uri"),
    ] {
        let body = |value: &str| {
            format!(
                "<xs:element name='r'><xs:complexType>
            <xs:attribute ref='xsi:{name}' fixed='{value}'/></xs:complexType></xs:element>"
            )
        };
        build(&body(valid)).unwrap();
        invalid_schema(&body(invalid), &["constraint"]);
    }
}

fn review_restriction(base: &str, facets: &str) -> String {
    format!("<xs:element name='r'><xs:simpleType><xs:restriction base='{base}'>{facets}</xs:restriction></xs:simpleType></xs:element>")
}

#[test]
fn review_r16_lengths_and_digits_measure_values() {
    for base in ["xs:string", "xs:token"] {
        let v = build(&review_restriction(base, "<xs:length value='1'/>")).unwrap();
        for ch in ["a", "é", "😀"] {
            instance(&v, &format!("<r>{ch}</r>"), None);
        }
        instance(&v, "<r>e\u{301}</r>", Some("length"));
    }
    for base in ["xs:integer", "xs:decimal"] {
        let v = build(&review_restriction(base, "<xs:totalDigits value='1'/>")).unwrap();
        for value in ["0001", "+01", "-01", "0"] {
            instance(&v, &format!("<r>{value}</r>"), None);
        }
        instance(&v, "<r>10</r>", Some("totaldigits"));
        if base == "xs:decimal" {
            for value in ["1.00", "0.1", "0.00", ".10"] {
                instance(&v, &format!("<r>{value}</r>"), None);
            }
            instance(&v, "<r>0.01</r>", Some("totaldigits"));
        }
    }
}

#[test]
fn review_r16_date_lexical_space() {
    for (ty, tail) in [
        ("gYear", ""),
        ("gYearMonth", "-01"),
        ("date", "-01-01"),
        ("dateTime", "-01-01T00:00:00"),
    ] {
        let v = build(&format!("<xs:element name='r' type='xs:{ty}'/>")).unwrap();
        for (year, valid) in [
            ("0000", true),
            ("-0001", true),
            ("4294967296", true),
            ("00001", false),
            ("-00001", false),
            ("111", false),
        ] {
            instance(
                &v,
                &format!("<r>{year}{tail}Z</r>"),
                (!valid).then_some(&ty.to_lowercase()),
            );
        }
    }
    let v = build("<xs:element name='r' type='xs:dateTime'/>").unwrap();
    for date in [
        "2000-01-01Z",
        "2000-01-01+01:00",
        "-2000-+1-01",
        "10000000000000100-02-29",
    ] {
        instance(&v, &format!("<r>{date}T00:00:00Z</r>"), Some("datetime"));
    }
    instance(&v, "<r>10000000000000400-02-29T00:00:00Z</r>", None);
}

#[test]
fn review_r16_temporal_value_consumers() {
    let huge = "9".repeat(42);
    for (ty, first, alias, later) in [
        ("time", "00:00:00Z", "24:00:00.0Z", "00:00:00.1Z"),
        (
            "gYear",
            &format!("{huge}Z"),
            &format!("{huge}+00:00"),
            &format!("1{}Z", "0".repeat(42)),
        ),
        (
            "gYearMonth",
            &format!("-{huge}-02Z"),
            &format!("-{huge}-02+00:00"),
            &format!("-{huge}-03Z"),
        ),
    ] {
        for facet in ["enumeration", "maxInclusive", "minExclusive"] {
            let v = build(&review_restriction(
                &format!("xs:{ty}"),
                &format!("<xs:{facet} value='{first}'/>"),
            ))
            .unwrap();
            let message = match facet {
                "enumeration" => "allowed values",
                "minExclusive" => "not greater than minexclusive",
                _ => "exceeds maxinclusive",
            };
            instance(
                &v,
                &format!("<r>{alias}</r>"),
                (facet == "minExclusive").then_some(message),
            );
            instance(
                &v,
                &format!("<r>{later}</r>"),
                (facet != "minExclusive").then_some(message),
            );
        }
        let v = build(&format!(
            "<xs:element name='r' type='xs:{ty}' fixed='{first}'/>"
        ))
        .unwrap();
        instance(&v, &format!("<r>{alias}</r>"), None);
        instance(&v, &format!("<r>{later}</r>"), Some("fixed"));
        let v = build(&format!(
            "<xs:element name='r'><xs:complexType><xs:sequence>
            <xs:element name='v' type='xs:{ty}' maxOccurs='2'/>
            <xs:element name='ref' type='xs:{ty}' minOccurs='0'/>
            </xs:sequence></xs:complexType>
            <xs:unique name='u'><xs:selector xpath='v'/><xs:field xpath='.'/></xs:unique>
            <xs:keyref name='link' refer='u'><xs:selector xpath='ref'/><xs:field xpath='.'/></xs:keyref>
            </xs:element>"
        ))
        .unwrap();
        instance(
            &v,
            &format!("<r><v>{first}</v><v>{alias}</v></r>"),
            Some("duplicate"),
        );
        instance(&v, &format!("<r><v>{first}</v><v>{later}</v></r>"), None);
        instance(
            &v,
            &format!("<r><v>{first}</v><ref>{alias}</ref></r>"),
            None,
        );
        instance(
            &v,
            &format!("<r><v>{first}</v><ref>{later}</ref></r>"),
            Some("no matching key"),
        );
    }
}

#[test]
fn review_r16_year_rollovers() {
    for (a, b) in [
        ("-0001", "0000"),
        ("0000", "0001"),
        ("9999", "10000"),
        ("-10000", "-9999"),
        (
            "999999999999999999999999999999999999999999",
            "1000000000000000000000000000000000000000000",
        ),
    ] {
        let v = build(&format!(
            "<xs:element name='r' type='xs:dateTime' fixed='{b}-01-01T00:00:00Z'/>"
        ))
        .unwrap();
        instance(&v, &format!("<r>{a}-12-31T24:00:00Z</r>"), None);
        instance(&v, &format!("<r>{b}-01-01T01:00:00+01:00</r>"), None);
        instance(&v, &format!("<r>{a}-12-31T23:00:00-01:00</r>"), None);
        instance(&v, &format!("<r>{a}-12-31T23:00:00Z</r>"), Some("fixed"));
    }
}

#[test]
fn review_r16_simple_content_whitespace() {
    let types = "<xs:simpleType name='T'><xs:restriction base='xs:string'><xs:pattern value='a b'/></xs:restriction></xs:simpleType>
        <xs:complexType name='B'><xs:simpleContent><xs:extension base='T'/></xs:simpleContent></xs:complexType>
        <xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'><xs:whiteSpace value='collapse'/></xs:restriction></xs:simpleContent></xs:complexType>";
    for source in ["default", "fixed"] {
        let v = build(&format!(
            "{types}<xs:element name='r' type='D' {source}='a  b'/>"
        ))
        .unwrap();
        instance(&v, "<r/>", None);
        instance(&v, "<r> a   b </r>", None);
        instance(&v, "<r>ab</r>", Some("pattern"));
        invalid_schema(
            &format!("{types}<xs:element name='r' type='D' {source}='ab'/>"),
            &["pattern"],
        );
    }
    let types = types.replace(
        "<xs:pattern value='a b'/>",
        "<xs:enumeration value=' x '/><xs:enumeration value='y'/>",
    );
    let v = build(&format!("{types}<xs:element name='r' type='D'/>")).unwrap();
    instance(&v, "<r> y </r>", None);
    instance(&v, "<r> x </r>", Some("allowed values"));
}

#[test]
fn review_r16_qname_facet_binding() {
    let list = "<xs:simpleType name='L'><xs:list itemType='xs:QName'/></xs:simpleType>";
    for value in ["", "x y"] {
        let facet = format!("<xs:enumeration value='{value}'/>");
        invalid_schema(&review_restriction("xs:QName", &facet), &["qname"]);
        let v = build(&format!("{list}{}", review_restriction("L", &facet))).unwrap();
        instance(&v, &format!("<r>{value}</r>"), None);
    }
    invalid_schema(
        &review_restriction("xs:QName", "<xs:enumeration value='1'/>"),
        &["qname"],
    );
    let unicode = review_restriction("xs:QName", "<xs:length value='6'/>");
    let v = build(&unicode.replace("name='r'", "name='r' xmlns:p='urn:a' default='p:é'")).unwrap();
    instance(&v, "<r/>", None);
    instance(&v, "<r xmlns:q='urn:a'>q:é</r>", None);
    instance(&v, "<r xmlns:q='urn:a'>q:éx</r>", Some("length"));

    for (decl, ty) in [("", "xs:QName"), (list, "L")] {
        let body = format!(
            "{decl}{}",
            review_restriction(ty, "<xs:enumeration value='p:x'/>")
        );
        invalid_schema(&body, &["p:x"]);
        let v = build(&body.replace("value=", "xmlns:p='urn:a' value=")).unwrap();
        instance(&v, "<r xmlns:q='urn:a'>q:x</r>", None);
        instance(&v, "<r xmlns:p='urn:b'>p:x</r>", Some("allowed values"));
    }
}

#[test]
fn review_r16_derivation_base_and_final() {
    let derive = |method: &str, base: &str| {
        format!("<xs:complexType name='D'><xs:simpleContent><xs:{method} base='{base}'/></xs:simpleContent></xs:complexType>")
    };
    let simple = "<xs:simpleType name='S'><xs:restriction base='xs:int'/></xs:simpleType>";
    for base in ["xs:int", "S", "E"] {
        let element_only = "<xs:complexType name='E'><xs:sequence>
            <xs:element name='x'/></xs:sequence></xs:complexType>";
        let restriction = derive("restriction", base);
        invalid_schema(&format!("{simple}{element_only}{restriction}"), &["base"]);
    }
    // Structures §3.16.2.1 allows the token. The prohibited operation
    // is the subsequent extension (§3.4.6.2).
    for (default, local, blocked) in [
        ("", "final='extension'", true),
        ("", "final='#all'", true),
        ("extension", "", true),
        ("extension", "final='restriction'", false),
        ("extension", "final=''", false),
    ] {
        let header = format!("<xs:schema finalDefault='{default}'");
        let base = simple.replace("name='S'", &format!("name='S' {local}"));
        let construct = |body: &str| {
            let xml = schema(body).replacen("<xs:schema", &header, 1);
            XsdValidator::from_schema(&parse(&xml).unwrap())
        };
        construct(&base).unwrap();
        let result = construct(&format!("{base}{}", derive("extension", "S")));
        if blocked {
            assert!(
                matches!(result, Err(XmlError::Validation(ref e)) if e.message.contains("final"))
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn review_r16_schema_facet_applicability() {
    let types =
        "<xs:simpleType name='U'><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType>
        <xs:simpleType name='L'><xs:list itemType='U'/></xs:simpleType>";
    for (base, facet) in [
        ("U", "maxLength"),
        ("xs:int", "maxLength"),
        ("L", "minInclusive"),
    ] {
        invalid_schema(
            &format!(
                "{types}{}",
                review_restriction(base, &format!("<xs:{facet} value='1'/>"))
            ),
            &[&facet.to_lowercase()],
        );
    }
    let complex=format!("{types}
        <xs:complexType name='B'><xs:simpleContent><xs:extension base='U'/></xs:simpleContent></xs:complexType>
        <xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'>
        <xs:maxLength value='1'/></xs:restriction></xs:simpleContent></xs:complexType>
        <xs:element name='r' type='D'/>");
    assert!(matches!(build(&complex), Err(XmlError::Validation(ref e))
        if e.message.contains("maxLength") && e.message.contains("union")));
    let v = build(&complex.replace("maxLength", "pattern")).unwrap();
    instance(&v, "<r>1</r>", None);
    instance(&v, "<r>12</r>", Some("pattern"));
    let v = build(&format!(
        "{types}{}",
        review_restriction("L", "<xs:maxLength value='1'/>")
    ))
    .unwrap();
    instance(&v, "<r>123</r>", None);
    instance(&v, "<r>1 2</r>", Some("maxlength"));
}

#[test]
fn review_r16_compile_unused_patterns() {
    for facets in [
        "<xs:pattern value='['/><xs:pattern value='ok'/>",
        "<xs:pattern value='ok'/><xs:pattern value='['/>",
    ] {
        let body = format!(
            "<xs:simpleType name='T'><xs:restriction base='xs:string'>
            {facets}</xs:restriction></xs:simpleType>"
        );
        invalid_schema(&body, &["pattern"]);
    }
}

#[test]
fn review_r16_group_depth_before_expansion() {
    for (depth, used) in [(128, false), (129, false), (127, true), (128, true)] {
        let body = format!(
            "<xs:group name='G'>{}<xs:element name='x'/>{}</xs:group>{}",
            "<xs:sequence>".repeat(depth - 1),
            "</xs:sequence>".repeat(depth - 1),
            if used {
                "<xs:complexType name='T'><xs:group ref='G'/></xs:complexType>"
            } else {
                ""
            }
        );
        let source = schema(&body);
        let doc = uppsala::Parser::new()
            .with_max_depth(256)
            .parse(&source)
            .unwrap();
        let result = XsdValidator::from_schema(&doc);
        if depth + usize::from(used) > 128 {
            assert!(
                matches!(result,Err(XmlError::Validation(ref e)) if e.message.contains("depth"))
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn review_r16_partial_order_at_year_boundary() {
    let a = "9".repeat(42);
    let b = format!("1{}", "0".repeat(42));
    let bound = format!("{b}-01-01T14:00:00Z");
    let v = build(&review_restriction(
        "xs:dateTime",
        &format!("<xs:maxInclusive value='{bound}'/>"),
    ))
    .unwrap();
    instance(&v, &format!("<r>{a}-12-31T23:59:59.999</r>"), None);
    // At exactly 14 hours the possible UTC interval still touches the bound.
    instance(
        &v,
        &format!("<r>{b}-01-01T00:00:00</r>"),
        Some("cannot compare"),
    );
    instance(&v, &format!("<r>{b}-01-01T00:00:00Z</r>"), None);
}

// PR 83 round 17. Facets are schema components even on unused types.
#[test]
fn review_facet_literals_require_the_resolved_base() {
    let types = "<xs:simpleType name='L'><xs:list itemType='xs:int'/></xs:simpleType>
        <xs:simpleType name='U'><xs:union memberTypes='xs:int xs:boolean'/></xs:simpleType>
        <xs:simpleType name='A'><xs:restriction base='xs:int'><xs:minInclusive value='10'/></xs:restriction></xs:simpleType>";
    for (base, facet, value) in [
        ("xs:boolean", "enumeration", "true"),
        ("xs:boolean", "enumeration", "bogus"),
        ("xs:int", "maxInclusive", "abc"),
        ("xs:byte", "enumeration", "128"),
        ("xs:date", "minInclusive", "2023-02-29"),
        ("L", "enumeration", "1 bad"),
        ("U", "enumeration", "bad"),
        ("A", "enumeration", "9"),
        ("A", "minInclusive", "8"),
    ] {
        let f = format!("<xs:{facet} value='{value}'/>");
        let bodies=[
            review_restriction(base,&f),
            format!("<xs:simpleType name='T'><xs:restriction base='{base}'>{f}</xs:restriction></xs:simpleType>"),
            format!("<xs:complexType name='B'><xs:simpleContent><xs:extension base='{base}'/></xs:simpleContent></xs:complexType>
                <xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'>{f}</xs:restriction></xs:simpleContent></xs:complexType>"),
        ];
        for body in bodies {
            invalid_schema(&format!("{types}{body}"), &[&facet.to_lowercase()]);
        }
    }
    let v = build(&format!(
        "{types}{}",
        review_restriction("U", "<xs:enumeration value='true'/>")
    ))
    .unwrap();
    instance(&v, "<r>true</r>", None);
    instance(&v, "<r>false</r>", Some("allowed values"));
}

#[test]
fn review_fixed_and_monotone_facets() {
    for flag in ["true", "1", "false"] {
        let base = format!(
            "<xs:simpleType name='A'><xs:restriction base='xs:string'>
            <xs:maxLength value='10' fixed='{flag}'/></xs:restriction></xs:simpleType>
            <xs:simpleType name='B'><xs:restriction base='A'/></xs:simpleType>"
        );
        for n in ["5", "010", "12"] {
            let body = format!(
                "{base}{}",
                review_restriction("B", &format!("<xs:maxLength value='{n}'/>"))
            );
            if n == "12" || n == "5" && flag != "false" {
                invalid_schema(&body, &["maxlength"]);
            } else {
                build(&body).unwrap();
            }
        }
    }
    for facets in [
        "<xs:minLength value='3'/><xs:maxLength value='2'/>",
        "<xs:length value='2'/><xs:minLength value='3'/>",
    ] {
        invalid_schema(&review_restriction("xs:string", facets), &["length"]);
    }
    invalid_schema(
        &review_restriction(
            "xs:int",
            "<xs:minInclusive value='3'/><xs:maxExclusive value='3'/>",
        ),
        &["exclusive", "inclusive"],
    );
}

#[test]
fn review_ordered_numeric_and_duration_facets() {
    for (ty, lower, below, equal, above) in [
        ("float", "1E1", "2E0", "10", "11"),
        ("double", "1E1", "2E0", "10", "11"),
        ("duration", "P2D", "P1D", "PT48H", "P10D"),
        ("duration", "-P2D", "-P10D", "-PT48H", "-P1D"),
        ("duration", "P1Y", "P11M", "P12M", "P13M"),
        ("duration", "PT0.01S", "PT.009S", "PT.010S", "PT.011S"),
    ] {
        for facet in [
            "minInclusive",
            "minExclusive",
            "maxInclusive",
            "maxExclusive",
        ] {
            let v = build(&review_restriction(
                &format!("xs:{ty}"),
                &format!("<xs:{facet} value='{lower}'/>"),
            ))
            .unwrap();
            for (value, ok) in [
                (below, facet.starts_with("max")),
                (equal, facet.ends_with("Inclusive")),
                (above, facet.starts_with("min")),
            ] {
                instance(
                    &v,
                    &format!("<r>{value}</r>"),
                    (!ok).then_some(&facet.to_lowercase()),
                );
            }
            if ty != "duration" {
                instance(&v, "<r>NaN</r>", Some("cannot compare"));
            }
        }
    }
    for ty in ["float", "double"] {
        let v = build(&review_restriction(
            &format!("xs:{ty}"),
            "<xs:maxInclusive value='16777216'/>",
        ))
        .unwrap();
        instance(
            &v,
            "<r>16777217</r>",
            (ty == "double").then_some("maxinclusive"),
        );
    }
    let v = build(&review_restriction(
        "xs:duration",
        "<xs:maxInclusive value='P30D'/>",
    ))
    .unwrap();
    instance(&v, "<r>P1M</r>", Some("cannot compare"));
    instance(&v, "<r>P29D</r>", None);
}

#[test]
fn review_typed_item_budget() {
    for (op, full, early) in [("=", "b", "a"), ("!=", "a", "b"), ("&lt;", "a", "b")] {
        let v=build(&format!("<xs:simpleType name='L'><xs:list itemType='xs:string'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='a' type='L'/><xs:attribute name='b' type='L'/>
        <xs:assert test='@a {op} @b'/></xs:complexType></xs:element>")).unwrap();
        for n in [128, 256, 512] {
            let xml = |x: &str| {
                format!(
                    "<r a='{}' b='{}'/>",
                    "a ".repeat(n),
                    format!("{x} ").repeat(n)
                )
            };
            instance(&v, &xml(early), None);
            let e = errors(&v, &xml(full));
            assert_eq!(e.len(), 1);
            assert!(e[0].message.contains("Assertion"));
            assert_eq!(e[0].message.contains("budget"), n * n > 100_000, "{e:?}");
        }
    }
}

#[test]
fn review_nullable_restrictions_preserve_required_content() {
    for min in [0, 1] {
        let base=format!("<xs:group name='G'><xs:sequence/></xs:group>
          <xs:complexType name='A'><xs:sequence><xs:element name='x' minOccurs='{min}'/></xs:sequence></xs:complexType>
          <xs:complexType name='B'><xs:complexContent><xs:extension base='A'/></xs:complexContent></xs:complexType>");
        for model in [
            "<xs:group ref='G'/>",
            "<xs:sequence><xs:element name='x' minOccurs='0'/></xs:sequence>",
            "<xs:sequence minOccurs='0'><xs:element name='x'/></xs:sequence>",
            "<xs:choice minOccurs='0'><xs:element name='x'/></xs:choice>",
        ] {
            let body=format!("{base}<xs:element name='r'><xs:complexType><xs:complexContent>
                <xs:restriction base='B'>{model}</xs:restriction></xs:complexContent></xs:complexType></xs:element>");
            if min == 1 {
                invalid_schema(&body, &["emptiable"]);
            } else {
                instance(&build(&body).unwrap(), "<r/>", None);
            }
        }
    }
}

#[test]
fn review_production_wildcard_union() {
    for (a, b) in [("##other", "##local"), ("##local", "##other")] {
        let source=format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' xmlns:t='urn:t' targetNamespace='urn:t'>
            <xs:complexType name='B'><xs:anyAttribute namespace='{a}' processContents='skip'/></xs:complexType>
            <xs:complexType name='D'><xs:complexContent><xs:extension base='t:B'><xs:anyAttribute namespace='{b}' processContents='skip'/>
            </xs:extension></xs:complexContent></xs:complexType><xs:element name='r' type='t:D'/></xs:schema>");
        let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
        instance(
            &v,
            "<t:r xmlns:t='urn:t' xmlns:f='urn:f' x='y' f:x='y'/>",
            None,
        );
        instance(&v, "<t:r xmlns:t='urn:t' t:x='y'/>", Some("wildcard"));
    }
}

#[test]
fn review_floating_lexical_space() {
    for ty in ["xs:float", "xs:double"] {
        let v = build(&review_restriction(ty, "<xs:maxInclusive value='+INF'/>")).unwrap();
        for n in ["INF", "+INF", "-INF", "1.2E-3"] {
            instance(&v, &format!("<r>{n}</r>"), None);
        }
        for n in ["-inf", "-Infinity", "+Infinity", "-NaN", "nan"] {
            invalid_schema(
                &review_restriction(ty, &format!("<xs:maxInclusive value='{n}'/>")),
                &["maxinclusive"],
            );
            assert!(!accepts(&v, &format!("<r>{n}</r>")));
        }
    }
}

#[test]
fn review_duration_cycles_and_partial_order() {
    for zeros in [0, 45] {
        let suffix = "0".repeat(zeros);
        for sign in ["", "-"] {
            let days = format!("{sign}P146097{suffix}D");
            let years = format!("{sign}P400{suffix}Y");
            let v = build(&review_restriction(
                "xs:duration",
                &format!("<xs:minInclusive value='{days}'/><xs:maxInclusive value='{days}'/>"),
            ))
            .unwrap();
            instance(&v, &format!("<r>{years}</r>"), None);
            assert!(!accepts(
                &v,
                &format!("<r>{years}T0.000000000000000001S</r>")
            ));
        }
    }
    let v = build(&review_restriction(
        "xs:duration",
        "<xs:minInclusive value='P1M'/>",
    ))
    .unwrap();
    // Equal at July 1 but longer at February 1.
    instance(&v, "<r>P31D</r>", Some("cannot compare"));
    instance(&v, "<r>P32D</r>", None);
}

#[test]
fn review_facet_inheritance_across_component_boundaries() {
    let a="<xs:simpleType name='A'><xs:restriction base='xs:double'><xs:minExclusive value='1E1' fixed='1'/></xs:restriction></xs:simpleType>
        <xs:complexType name='B'><xs:simpleContent><xs:extension base='A'/></xs:simpleContent></xs:complexType>";
    for value in ["10", "11", "9"] {
        let source=format!("{a}<xs:complexType name='C'><xs:simpleContent><xs:restriction base='B'><xs:minExclusive value='{value}'/></xs:restriction></xs:simpleContent></xs:complexType><xs:element name='r' type='C'/>");
        if value == "10" {
            let v = build(&source).unwrap();
            instance(&v, "<r>10</r>", Some("minexclusive"));
            instance(&v, "<r>11</r>", None);
        } else {
            invalid_schema(&source, &["minexclusive"]);
        }
    }
    for body in [
        "<xs:attribute name='a'><xs:simpleType><xs:restriction base='xs:int'><xs:enumeration value='bad'/></xs:restriction></xs:simpleType></xs:attribute>",
        "<xs:simpleType name='U'><xs:union><xs:simpleType><xs:restriction base='xs:byte'><xs:enumeration value='128'/></xs:restriction></xs:simpleType></xs:union></xs:simpleType>",
        "<xs:simpleType name='L'><xs:list><xs:simpleType><xs:restriction base='xs:int'><xs:enumeration value='bad'/></xs:restriction></xs:simpleType></xs:list></xs:simpleType>",
        "<xs:simpleType name='Binary'><xs:restriction base='xs:base64Binary'><xs:enumeration value='M0SyLMT='/></xs:restriction></xs:simpleType>"
    ]{invalid_schema(body,&["enumeration"]);}
    let base="<xs:simpleType name='A'><xs:restriction base='xs:int'><xs:enumeration value='5'/><xs:enumeration value='7'/></xs:restriction></xs:simpleType>";
    invalid_schema(
        &format!(
            "{base}{}",
            review_restriction("A", "<xs:minInclusive value='6'/>")
        ),
        &["mininclusive"],
    );
    build(&format!(
        "{base}{}",
        review_restriction("A", "<xs:minInclusive value='5'/>")
    ))
    .unwrap();
}

#[test]
fn review_deep_writer_fallback() {
    use uppsala::{Document, Parser, QName};
    // A small stack exercises the fallback even when parser limits are
    // raised or bypassed. The deepest text exceeds the stream flush limit.
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            let n = 512;
            let text = "a".repeat(90_000);
            let xml = format!("{}{}{}", "<x>".repeat(n), text, "</x>".repeat(n));
            let compact = Parser::new()
                .with_max_depth(n as u32 + 1)
                .parse(&xml)
                .unwrap();
            let mut doc = Document::new();
            let mut parent = doc.root();
            for _ in 0..n {
                let child = doc.create_element(QName::local("x"));
                doc.append_child(parent, child);
                parent = child;
            }
            let child = doc.create_text(text);
            doc.append_child(parent, child);
            for d in [&doc, &compact] {
                for opts in [XmlWriteOptions::compact(), XmlWriteOptions::pretty("")] {
                    let root = d.document_element().unwrap();
                    let mut stream = Vec::new();
                    d.write_node_standalone_to_writer(root, &opts, false, &mut stream)
                        .unwrap();
                    let mut bytes = Vec::new();
                    d.write_node_standalone_bytes(root, &opts, false, &mut bytes);
                    assert_eq!(stream, bytes);
                    let mut formatted = String::new();
                    d.write_node_to_with_options(d.root(), &mut formatted, &opts)
                        .unwrap();
                    assert_eq!(stream, formatted.as_bytes());
                    assert_eq!(formatted.replace('\n', ""), xml);
                }
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn review_builtin_list_minimum_survives_restriction() {
    for base in ["xs:NMTOKENS", "xs:IDREFS", "xs:ENTITIES"] {
        for (facet, value) in [
            ("enumeration", ""),
            ("minLength", "0"),
            ("maxLength", "0"),
            ("length", "0"),
        ] {
            invalid_schema(
                &review_restriction(base, &format!("<xs:{facet} value='{value}'/>")),
                &[&facet.to_lowercase()],
            );
        }
        let v = build(&review_restriction(base, "<xs:maxLength value='2'/>")).unwrap();
        instance(&v, "<r/>", Some("at least one"));
    }
    let body = "<xs:simpleType name='L'><xs:list itemType='xs:NMTOKEN'/></xs:simpleType>";
    let v = build(&format!(
        "{body}{}",
        review_restriction("L", "<xs:enumeration value=''/>")
    ))
    .unwrap();
    instance(&v, "<r/>", None);
}

#[test]
fn review_numeric_facet_lexical_space() {
    for token in [".", "&#xA0;1", "1&#xA0;"] {
        invalid_schema(
            &review_restriction("xs:decimal", &format!("<xs:maxInclusive value='{token}'/>")),
            &["maxinclusive"],
        );
    }
    let v = build(&review_restriction(
        "xs:decimal",
        "<xs:maxInclusive value='&#x9;1. '/>",
    ))
    .unwrap();
    instance(&v, "<r>1.</r>", None);
    instance(&v, "<r>1.1</r>", Some("maxinclusive"));
    instance(&v, "<r>&#xA0;1</r>", Some("decimal"));
}

#[test]
fn review_typed_comparisons_share_one_expression_budget() {
    // Each search fits on its own. Only the second search can exhaust
    // the expression's remaining visits.
    let v = build(
        "<xs:simpleType name='L'><xs:list itemType='xs:string'/></xs:simpleType>
         <xs:element name='r'><xs:complexType>
           <xs:attribute name='a' type='L'/><xs:attribute name='b' type='L'/>
           <xs:attribute name='c' type='L'/>
           <xs:assert test='@a = @b or @a = @c'/>
         </xs:complexType></xs:element>",
    )
    .unwrap();
    let xml = |c: &str| {
        format!(
            "<r a='{}' b='{}' c='{c}'/>",
            "a ".repeat(256),
            "b ".repeat(256)
        )
    };
    instance(&v, &xml("a"), None);
    let within = errors(&v, &xml(&"c ".repeat(128)));
    assert_eq!(within.len(), 1);
    assert_eq!(within[0].message, "Assertion '@a = @b or @a = @c' failed");
    instance(&v, &xml(&"c ".repeat(256)), Some("budget"));
}

#[test]
fn review_writer_restores_shadowed_bindings_at_fragment_boundaries() {
    use uppsala::{Document, QName};
    let mut doc = Document::new();
    let root = doc.create_element(QName::full("p", "urn:a", "root"));
    doc.append_child(doc.root(), root);
    let branch = doc.create_element(QName::full("p", "urn:b", "branch"));
    doc.append_child(root, branch);
    let leaf = doc.create_element(QName::full("p", "urn:b", "leaf"));
    doc.append_child(branch, leaf);
    let sibling = doc.create_element(QName::full("p", "urn:a", "next"));
    doc.append_child(root, sibling);
    let expected = r#"<p:root xmlns:p="urn:a"><p:branch xmlns:p="urn:b"><p:leaf/></p:branch><p:next/></p:root>"#;
    for opts in [XmlWriteOptions::compact(), XmlWriteOptions::pretty("")] {
        let mut out = Vec::new();
        doc.write_node_standalone_to_writer(root, &opts, false, &mut out)
            .unwrap();
        let xml = String::from_utf8(out).unwrap().replace('\n', "");
        assert_eq!(xml, expected);
        parse(&xml).unwrap();
        let fragment = doc.node_to_xml_with_options(branch, &opts);
        assert_eq!(
            fragment.replace('\n', ""),
            r#"<p:branch xmlns:p="urn:b"><p:leaf/></p:branch>"#
        );
    }
}

#[test]
fn review_recheck_unsigned_zero() {
    for ty in [
        "unsignedByte",
        "unsignedShort",
        "unsignedInt",
        "unsignedLong",
    ] {
        let v = build(&format!(
            "<xs:element name='r' type='xs:{ty}' fixed='-00'/>"
        ))
        .unwrap();
        for n in ["-00", "+0", "0"] {
            instance(&v, &format!("<r>{n}</r>"), None);
        }
        let v = build(&review_restriction(
            &format!("xs:{ty}"),
            "<xs:minInclusive value='-00'/><xs:enumeration value='-0'/>",
        ))
        .unwrap();
        instance(&v, "<r>0</r>", None);
        for n in ["-1", "--0", "-"] {
            instance(&v, &format!("<r>{n}</r>"), Some("not a valid unsigned"));
        }
    }
}

#[test]
fn review_recheck_xml_name_classes() {
    for ty in ["Name", "NCName", "NMTOKEN", "NMTOKENS"] {
        let v = build(&review_restriction(
            &format!("xs:{ty}"),
            "<xs:enumeration value='é'/>",
        ))
        .unwrap();
        instance(&v, "<r>é</r>", None);
        let v = build(&format!("<xs:element name='r' type='xs:{ty}'/>")).unwrap();
        for (text, ok) in [
            ("名\u{301}", true),
            ("\u{301}", ty.starts_with("NMTOKEN")),
            ("a:b", ty != "NCName"),
            ("名 é", ty == "NMTOKENS"),
            ("?", false),
        ] {
            assert_eq!(accepts(&v, &format!("<r>{text}</r>")), ok, "{ty} {text}");
        }
    }
}

#[test]
fn review_recheck_bounds_by_kind() {
    for (side, next, last) in [("min", 11, 12), ("max", 9, 8)] {
        for (old, new) in [("Inclusive", "Exclusive"), ("Exclusive", "Inclusive")] {
            let pre = format!("<xs:simpleType name='A'><xs:restriction base='xs:int'><xs:{side}{old} fixed='true' value='10'/></xs:restriction></xs:simpleType>
                <xs:simpleType name='B'><xs:restriction base='A'><xs:{side}{new} value='{next}'/></xs:restriction></xs:simpleType>");
            build(&pre).unwrap();
            invalid_schema(
                &format!(
                    "{pre}{}",
                    review_restriction("B", &format!("<xs:{side}{old} value='{last}'/>"))
                ),
                &[side],
            );
        }
    }
}

#[test]
fn review_recheck_exclusive_empty_interval() {
    let v = build(&review_restriction(
        "xs:int",
        "<xs:minExclusive value='2'/><xs:maxExclusive value='2'/>",
    ))
    .unwrap();
    for n in [1, 2, 3] {
        instance(&v, &format!("<r>{n}</r>"), Some("exclusive"));
    }
    invalid_schema(&format!("<xs:simpleType name='B'><xs:restriction base='xs:int'><xs:minExclusive value='2'/></xs:restriction></xs:simpleType>{}",review_restriction("B","<xs:maxExclusive value='2'/>")), &["max"]);
}

#[test]
fn review_recheck_enumeration_base_whitespace() {
    let ws = "<xs:whiteSpace value='collapse'/>";
    let en = "<xs:enumeration value=' a '/>";
    for f in [format!("{ws}{en}"), format!("{en}{ws}")] {
        for body in [review_restriction("xs:string",&f),format!("<xs:complexType name='B'><xs:simpleContent><xs:extension base='xs:string'/></xs:simpleContent></xs:complexType><xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'>{f}</xs:restriction></xs:simpleContent></xs:complexType><xs:element name='r' type='D'/>")] {
            let v=build(&body).unwrap();
            for text in ["a"," a "] {
                instance(&v,&format!("<r>{text}</r>"),Some("allowed values"));
            }
        }
    }
    let v=build(&format!("<xs:element name='r'><xs:simpleType><xs:restriction><xs:simpleType><xs:restriction base='xs:string'>{ws}</xs:restriction></xs:simpleType>{en}</xs:restriction></xs:simpleType></xs:element>")).unwrap();
    instance(&v, "<r>a</r>", None);
}

#[test]
fn review_recheck_duration_cycles() {
    for sign in ["", "-"] {
        let a = format!("{sign}P400YT0.25S");
        let b = format!("{sign}P146097DT0.250S");
        for body in [
            format!("<xs:element name='r' type='xs:duration' fixed='{a}'/>"),
            review_restriction(
                "xs:duration",
                &format!("<xs:enumeration value='{a}'/><xs:maxInclusive value='{a}'/>"),
            ),
        ] {
            let v = build(&body).unwrap();
            instance(&v, &format!("<r>{b}</r>"), None);
            assert!(!accepts(&v, &format!("<r>{sign}P146097DT0.251S</r>")));
        }
        let v=build("<xs:element name='r'><xs:complexType><xs:sequence><xs:element name='v' type='xs:duration' maxOccurs='2'/></xs:sequence></xs:complexType><xs:unique name='U'><xs:selector xpath='v'/><xs:field xpath='.'/></xs:unique></xs:element>").unwrap();
        instance(
            &v,
            &format!("<r><v>{a}</v><v>{b}</v></r>"),
            Some("duplicate"),
        );
        instance(&v, "<r><v>P1M</v><v>P30D</v></r>", None);
    }
}

#[test]
fn review_recheck_nonempty_particles() {
    for group in ["sequence", "choice", "all"] {
        let schema = |child: &str| {
            format!("<xs:complexType name='B'><xs:{group}><xs:element name='x'/></xs:{group}></xs:complexType><xs:complexType name='D'><xs:complexContent><xs:restriction base='B'><xs:sequence>{child}</xs:sequence></xs:restriction></xs:complexContent></xs:complexType><xs:element name='r' type='D'/>")
        };
        for child in [
            "<xs:element name='y'/>",
            "<xs:element name='x' maxOccurs='2'/>",
            "<xs:sequence maxOccurs='unbounded'><xs:element name='x'/></xs:sequence>",
        ] {
            invalid_schema(&schema(child), &["restriction"]);
        }
        let v = build(&schema(
            "<xs:element name='x'/><xs:element name='y' minOccurs='0' maxOccurs='0'/>",
        ))
        .unwrap();
        instance(&v, "<r><x/></r>", None);
    }
}

#[test]
fn review_recheck_enumeration_chain() {
    let mut body=String::from("<xs:simpleType name='A0'><xs:restriction base='xs:int'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>");
    for i in 1..=128 {
        body.push_str(&format!("<xs:simpleType name='A{i}'><xs:restriction base='A{}'><xs:enumeration value='01'/></xs:restriction></xs:simpleType>",i-1));
    }
    let v = build(&format!("{body}<xs:element name='r' type='A128'/>")).unwrap();
    instance(&v, "<r>01</r>", None);
    for value in ["1", "02"] {
        invalid_schema(
            &format!(
                "{body}{}",
                review_restriction("A128", &format!("<xs:enumeration value='{value}'/>"))
            ),
            &["enumeration"],
        );
    }
}

fn restricted_particles(base: &str, derived: &str) -> String {
    format!(
        "{base}<xs:complexType name='D'><xs:complexContent>
        <xs:restriction base='B'>{derived}</xs:restriction>
        </xs:complexContent></xs:complexType><xs:element name='r' type='D'/>"
    )
}

#[test]
fn review_recheck_inherited_particle_order() {
    let base = "<xs:complexType name='A'><xs:sequence><xs:element name='x'/></xs:sequence></xs:complexType>
        <xs:complexType name='B'><xs:complexContent><xs:extension base='A'><xs:sequence>
        <xs:element name='y'/></xs:sequence></xs:extension></xs:complexContent></xs:complexType>";
    let xy = "<xs:sequence><xs:element name='x'/><xs:element name='y'/></xs:sequence>";
    let yx = "<xs:sequence><xs:element name='y'/><xs:element name='x'/></xs:sequence>";
    let all = xy.replace("sequence", "all");
    let v = build(&restricted_particles(base, xy)).unwrap();
    instance(&v, "<r><x/><y/></r>", None);
    for wider in [
        yx,
        &all,
        "<xs:sequence><xs:element name='x' maxOccurs='2'/></xs:sequence>",
    ] {
        invalid_schema(&restricted_particles(base, wider), &["restriction"]);
    }
    let base = format!("<xs:complexType name='B'>{all}</xs:complexType>");
    let v = build(&restricted_particles(&base, yx)).unwrap();
    instance(&v, "<r><y/><x/></r>", None);
}

#[test]
fn review_recheck_particle_choices_and_wildcards() {
    let base = "<xs:complexType name='B'><xs:choice><xs:element name='x'/><xs:element name='y'/></xs:choice></xs:complexType>";
    let x = "<xs:sequence><xs:element name='x'/></xs:sequence>";
    let v = build(&restricted_particles(base, x)).unwrap();
    instance(&v, "<r><x/></r>", None);
    invalid_schema(
        &restricted_particles(
            base,
            "<xs:sequence><xs:element name='x'/><xs:element name='y'/></xs:sequence>",
        ),
        &["restriction"],
    );
    let local = "<xs:complexType name='B'><xs:sequence><xs:any namespace='##local' processContents='lax'/></xs:sequence></xs:complexType>";
    let v = build(&restricted_particles(local, x)).unwrap();
    instance(&v, "<r><x/></r>", None);
    invalid_schema(
        &restricted_particles(&local.replace("##local", "##other"), x),
        &["restriction"],
    );
    invalid_schema(
        &restricted_particles(
            local,
            "<xs:sequence><xs:any namespace='##any'/></xs:sequence>",
        ),
        &["restriction"],
    );
    let head = "<xs:element name='h'/><xs:element name='m' substitutionGroup='h'/><xs:complexType name='B'><xs:sequence><xs:element ref='h'/></xs:sequence></xs:complexType>";
    let member = "<xs:sequence><xs:element ref='m'/></xs:sequence>";
    let v = build(&restricted_particles(head, member)).unwrap();
    instance(&v, "<r><m/></r>", None);
    invalid_schema(
        &restricted_particles(
            &head.replace("name='h'", "name='h' block='substitution'"),
            member,
        ),
        &["restriction"],
    );
}

#[test]
fn review_recheck_enumeration_subset_preserves_types() {
    for (pre, base, first, same, other) in [
        ("", "xs:int", "01", "1", "2"),
        ("", "xs:QName", "p:a", "q:a", "s:a"),
        (
            "<xs:simpleType name='L'><xs:list itemType='xs:int'/></xs:simpleType>",
            "L",
            "01 2",
            "1 02",
            "1 3",
        ),
        (
            "<xs:simpleType name='U'><xs:union memberTypes='xs:int xs:string'/></xs:simpleType>",
            "U",
            "01",
            "1",
            "x",
        ),
    ] {
        let schema = |value: &str| {
            format!("{pre}<xs:simpleType name='A' xmlns:p='urn:a'><xs:restriction base='{base}'><xs:enumeration value='{first}'/></xs:restriction></xs:simpleType>
          <xs:complexType name='B'><xs:simpleContent><xs:extension base='A'/></xs:simpleContent></xs:complexType>
          <xs:complexType name='D' xmlns:q='urn:a' xmlns:s='urn:b'><xs:simpleContent><xs:restriction base='B'><xs:enumeration value='{value}'/></xs:restriction></xs:simpleContent></xs:complexType><xs:element name='r' type='D'/>")
        };
        let v = build(&schema(same)).unwrap();
        instance(&v, &format!("<r xmlns:q='urn:a'>{same}</r>"), None);
        invalid_schema(&schema(other), &["enumeration"]);
    }
}

// Structures §3.4.6.4. Keep the name and occurrence range unchanged.
fn child_restriction(base: &str, derived: &str) -> String {
    restricted_particles(
        &format!("<xs:complexType name='B'><xs:sequence>{base}</xs:sequence></xs:complexType>"),
        &format!("<xs:sequence>{derived}</xs:sequence>"),
    )
}

#[test]
fn review_child_binding_preserves_declaration() {
    let int = "<xs:element name='x' type='xs:int'/>";
    let string = "<xs:element name='x' type='xs:string'/>";
    let short = "<xs:element name='x' type='xs:short'/>";
    for (base, child, xml, error) in [
        (int, string, "<r><x>bad</x></r>", "not a valid int"),
        (
            "<xs:element name='x' type='xs:IDREF'/>",
            string,
            "<r><x>missing</x></r>",
            "no matching id",
        ),
        (
            int,
            "<xs:element name='x' type='xs:int' nillable='true'/>",
            "<r xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><x xsi:nil='true'/></r>",
            "nillable",
        ),
        (
            "<xs:element name='x' type='xs:int' fixed='1'/>",
            int,
            "<r><x>2</x></r>",
            "fixed",
        ),
    ] {
        let control = build(&format!(
            "<xs:element name='r'><xs:complexType>
                <xs:sequence>{base}</xs:sequence>
            </xs:complexType></xs:element>"
        ))
        .unwrap();
        instance(&control, xml, Some(error));
        invalid_schema(&child_restriction(base, child), &["restriction"]);
    }
    let v = build(&child_restriction(int, short)).unwrap();
    instance(&v, "<r><x>32767</x></r>", None);
    instance(&v, "<r><x>32768</x></r>", Some("short"));
}

#[test]
fn review_child_binding_preserves_typed_fixed_values_and_positions() {
    let fixed = "<xs:element name='x' type='xs:int' fixed='01'/>";
    let free = "<xs:element name='x' type='xs:int'/>";
    let base = format!("{fixed}{free}");
    build(&child_restriction(&base, &base.replace("01", "+1"))).unwrap();
    for changed in [
        format!("{free}{fixed}"),
        base.replace("01", "2"),
        base.replace("fixed", "default"),
    ] {
        invalid_schema(&child_restriction(&base, &changed), &["restriction"]);
    }
    let qname = "<xs:element xmlns:p='urn:a' name='x' type='xs:QName' fixed='p:v'/>";
    build(&child_restriction(
        qname,
        "<xs:element xmlns:q='urn:a' name='x' type='xs:QName' fixed='q:v'/>",
    ))
    .unwrap();
    invalid_schema(
        &child_restriction(qname, &qname.replace("urn:a", "urn:b")),
        &["restriction"],
    );
}

#[test]
fn review_child_binding_preserves_keys_blocks_and_alternatives() {
    let key = "<xs:key name='k'><xs:selector xpath='.'/><xs:field xpath='@id'/></xs:key>";
    let alt = "<xs:alternative test='true()' type='xs:int'/>";
    let plain = "<xs:element name='x'/>";
    for (base, kept, xml, diagnostic) in [
        (
            format!("<xs:element name='x'>{key}</xs:element>"),
            "<xs:element name='x'><xs:key ref='k'/></xs:element>".to_owned(),
            "<r><x/></r>",
            "field value missing",
        ),
        (
            format!("<xs:element name='x'>{alt}</xs:element>"),
            format!("<xs:element name='x'>{alt}<xs:alternative type='xs:anyType'/></xs:element>"),
            "<r><x>bad</x></r>",
            "not a valid int",
        ),
    ] {
        let v = build(&child_restriction(&base, &kept)).unwrap();
        instance(&v, xml, Some(diagnostic));
        invalid_schema(&child_restriction(&base, plain), &["restriction"]);
    }
    for method in ["extension", "restriction", "substitution"] {
        let base = format!("<xs:element name='x' block='{method}'/>");
        build(&child_restriction(
            &base,
            "<xs:element name='x' block='#all'/>",
        ))
        .unwrap();
        invalid_schema(&child_restriction(&base, plain), &["restriction"]);
    }
}

#[test]
fn review_child_binding_uses_effective_declarations() {
    let pre = "<xs:element name='h' abstract='true'/><xs:element name='x' substitutionGroup='h' type='xs:int'/>";
    let bad = "<xs:element name='x' type='xs:string'/>";
    let good = "<xs:element name='x'><xs:simpleType><xs:restriction base='xs:int'/></xs:simpleType></xs:element>";
    for base in [
        "<xs:element ref='h'/>",
        "<xs:element ref='x'/>",
        "<xs:any/>",
        "<xs:any processContents='lax'/>",
        "<xs:choice><xs:element ref='x'/><xs:any processContents='skip'/></xs:choice>",
    ] {
        build(&format!("{pre}{}", child_restriction(base, good))).unwrap();
        invalid_schema(
            &format!("{pre}{}", child_restriction(base, bad)),
            &["restriction"],
        );
    }
    invalid_schema(&child_restriction("<xs:any/>", bad), &["restriction"]);
    build(&child_restriction("<xs:any processContents='lax'/>", bad)).unwrap();
    let competing = "<xs:choice>
        <xs:element name='x' type='xs:int'/><xs:any processContents='skip'/></xs:choice>";
    build(&child_restriction(competing, competing)).unwrap();
    invalid_schema(
        &child_restriction(competing, "<xs:any processContents='skip'/>"),
        &["restriction"],
    );
}

#[test]
fn review_child_binding_wildcard_strength() {
    let any = |mode| format!("<xs:any processContents='{mode}'/>");
    for (old, allowed) in [("strict", 1), ("lax", 2), ("skip", 3)] {
        for (i, new) in ["strict", "lax", "skip"].into_iter().enumerate() {
            let body = child_restriction(&any(old), &any(new));
            if i < allowed {
                let v = build(&body).unwrap();
                instance(
                    &v,
                    "<r><x/></r>",
                    (new == "strict").then_some("no element declaration"),
                );
            } else {
                invalid_schema(&body, &["restriction"]);
            }
        }
    }
    let base = "<xs:complexType name='A'><xs:sequence><xs:any/></xs:sequence></xs:complexType>
        <xs:complexType name='B'><xs:complexContent><xs:extension base='A'><xs:sequence>
        <xs:any processContents='skip'/></xs:sequence></xs:extension></xs:complexContent></xs:complexType>";
    let ok = "<xs:sequence><xs:any/><xs:any processContents='skip'/></xs:sequence>";
    build(&restricted_particles(base, ok)).unwrap();
    invalid_schema(
        &restricted_particles(
            base,
            &ok.replace("<xs:any/>", "<xs:any processContents='lax'/>"),
        ),
        &["restriction"],
    );
    let choice = "<xs:choice>
        <xs:any namespace='urn:a'/><xs:any namespace='urn:b' processContents='skip'/></xs:choice>";
    let skip = "<xs:any namespace='urn:b' processContents='skip'/>";
    build(&child_restriction(choice, skip)).unwrap();
    invalid_schema(
        &child_restriction(choice, &skip.replace("urn:b", "urn:a")),
        &["restriction"],
    );
}

#[test]
fn review_assertion_text_runs() {
    let v = build(
        r#"<xs:element name='r'><xs:complexType mixed='true'>
        <xs:sequence><xs:element name='x' type='xs:string' default=''/></xs:sequence>
        <xs:assert test="count(text()) = 2 and text()[1] = 'ab' and text()[2] = ' c' and count(x/text()) = 0"/>
        </xs:complexType></xs:element>"#,
    ).unwrap();
    for xml in [
        "<r>ab<x/> c</r>",
        "<r>a<![CDATA[b]]><x/> <!--i--><?p i?>c</r>",
        "<r>a<!--i-->b<x><![CDATA[]]></x> <![CDATA[c]]></r>",
    ] {
        let mut doc = parse(xml).unwrap();
        let root = doc.document_element().unwrap();
        for compact in [true, false] {
            if !compact {
                doc.element_mut(root).unwrap();
            }
            assert_eq!(doc.is_compact(), compact);
            let before = doc.to_xml();
            let children = doc.children(root);
            let errors = v.validate(&doc);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(doc.to_xml(), before);
            assert_eq!(doc.children(root), children);
        }
    }
    instance(&v, "<r>ba<x/> c</r>", Some("assertion"));

    let wrong = build(
        r#"<xs:element name='r'><xs:complexType mixed='true'>
        <xs:assert test="count(text()) = 2"/>
    </xs:complexType></xs:element>"#,
    )
    .unwrap();
    instance(&wrong, "<r>a<!--gap-->b</r>", Some("assertion"));
}

#[test]
fn review_assertion_adjacent_constructed_text() {
    let v = build(
        r#"<xs:element name='r'><xs:complexType mixed='true'>
        <xs:assert test="count(text()) = 1 and string-length(text()) = 4096"/>
        </xs:complexType></xs:element>"#,
    )
    .unwrap();
    let mut doc = parse("<r/>").unwrap();
    let root = doc.document_element().unwrap();
    for _ in 0..4096 {
        let child = doc.create_text("x");
        doc.append_child(root, child);
    }
    let errors = v.validate(&doc);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(doc.children_count(root), 4096);
}

#[test]
fn review_signed_zero_facets() {
    for name in [
        "length",
        "maxLength",
        "minLength",
        "fractionDigits",
        "totalDigits",
    ] {
        let base = if name.ends_with("Digits") {
            "xs:decimal"
        } else {
            "xs:string"
        };
        for value in ["-0", " -00 ", "+0", "-1", "-", "+-0", "+1"] {
            let facet = format!("<xs:{name} value='{value}'/>");
            let complex = format!(
                "<xs:complexType name='B'><xs:simpleContent>
                    <xs:extension base='{base}'/>
                </xs:simpleContent></xs:complexType>
                <xs:complexType name='D'><xs:simpleContent>
                    <xs:restriction base='B'>{facet}</xs:restriction>
                </xs:simpleContent></xs:complexType>
                <xs:element name='r' type='D'/>"
            );
            for body in [review_restriction(base, &facet), complex] {
                if matches!(value, "-1" | "-" | "+-0") || (name == "totalDigits" && value != "+1") {
                    invalid_schema(&body, &[&name.to_lowercase()]);
                    continue;
                }
                let v = build(&body).unwrap();
                if value != "+1" && name != "minLength" {
                    instance(
                        &v,
                        if name == "fractionDigits" {
                            "<r>1.0</r>"
                        } else {
                            "<r/>"
                        },
                        None,
                    );
                    instance(&v, "<r>1.5</r>", Some(&name.to_lowercase()));
                }
            }
        }
    }
}

#[test]
fn review_signed_zero_fixed_minimum() {
    let body = "<xs:simpleType name='B'><xs:restriction base='xs:string'>
        <xs:minLength fixed='true' value='-00'/>
    </xs:restriction></xs:simpleType>";
    let restrict = |n| {
        format!(
            "{body}{}",
            review_restriction("B", &format!("<xs:minLength value='{n}'/>"))
        )
    };
    build(&restrict(0)).unwrap();
    build(&restrict(1).replace("fixed='true'", "fixed='false'")).unwrap();
    invalid_schema(&restrict(1), &["invalid minlength facet restriction"]);
}

#[test]
fn review_child_binding_after_prefix() {
    let prefix = "<xs:element name='z'/>";
    let x = "<xs:element name='x' type='xs:int'/>";
    let skip = "<xs:any processContents='skip'/>";
    let base = format!("{prefix}<xs:choice>{x}{skip}</xs:choice>");
    build(&child_restriction(&base, &base)).unwrap();
    for child in [skip.to_string(), x.replace("xs:int", "xs:string")] {
        invalid_schema(
            &child_restriction(&base, &format!("{prefix}{child}")),
            &["restriction"],
        );
    }

    // Only the y branch reaches the wildcard. The x declaration after
    // z cannot compete with it at this position.
    let branch = format!("<xs:element name='y'/>{skip}");
    let base = format!(
        "<xs:choice><xs:sequence>{prefix}{x}</xs:sequence>
        <xs:sequence>{branch}</xs:sequence></xs:choice>"
    );
    build(&child_restriction(&base, &branch)).unwrap();
}

#[test]
fn review_child_binding_repetition_boundaries() {
    let any = "<xs:any processContents='skip'/>";
    let repeated = "<xs:any processContents='skip' minOccurs='3' maxOccurs='3'/>";
    build(&child_restriction(&any.repeat(3), repeated)).unwrap();
    invalid_schema(
        &child_restriction(&format!("{any}<xs:any/>{any}"), repeated),
        &["restriction"],
    );

    let base = "<xs:complexType name='B'><xs:all><xs:element name='x' type='xs:int'
        maxOccurs='unbounded'/></xs:all></xs:complexType>";
    let child = "<xs:sequence><xs:element name='x' type='xs:short'
        maxOccurs='unbounded'/></xs:sequence>";
    build(&restricted_particles(base, child)).unwrap();
    invalid_schema(
        &restricted_particles(base, &child.replace("short", "string")),
        &["restriction"],
    );
}

#[test]
fn review_child_binding_mixed_fixed_uses_string_type() {
    let base = "<xs:element name='x' fixed='1'/>";
    let child = "<xs:element name='x' type='xs:token' fixed=' 1 '/>";
    build(&child_restriction(base, child)).unwrap();
    invalid_schema(
        &child_restriction(base, "<xs:element name='x' type='xs:int' fixed='1'/>"),
        &["restriction"],
    );
}

#[test]
fn review_child_binding_optional_prefix() {
    let tail = "<xs:element name='y'/><xs:any processContents='skip'/>";
    let prefix = "<xs:element name='z'/><xs:element name='x' type='xs:int'/>";
    let base = format!("<xs:sequence minOccurs='0'>{prefix}</xs:sequence>{tail}");
    build(&child_restriction(&base, tail)).unwrap();
    invalid_schema(
        &child_restriction(&base, &format!("{}{tail}", prefix.replace("int", "string"))),
        &["restriction"],
    );
}

#[test]
fn review_child_binding_contiguous_and_strided_positions() {
    // Contiguous variable-length prefix reaches intermediate offset 1.
    let base_wc = "<xs:any processContents='skip'/><xs:any processContents='strict'/>
        <xs:any processContents='skip'/><xs:any processContents='skip' minOccurs='0' maxOccurs='2'/>";
    let deriv_wc = "<xs:element ref='a' minOccurs='0' maxOccurs='2'/>
        <xs:any processContents='skip'/><xs:element ref='a' minOccurs='2' maxOccurs='2'/>";
    let wc_schema = format!(
        "<xs:element name='a'/>{}",
        child_restriction(base_wc, deriv_wc)
    );
    let wc_base = build(&format!(
        "<xs:element name='a'/><xs:complexType name='B'><xs:sequence>{base_wc}</xs:sequence></xs:complexType>
         <xs:element name='r' type='B'/>"
    ))
    .unwrap();
    instance(
        &wc_base,
        "<r><a/><undeclared/><a/><a/></r>",
        Some("no element declaration"),
    );
    invalid_schema(&wc_schema, &["restriction"]);

    // Same contiguous shift exposes an intermediate fixed element binding.
    let base_el =
        "<xs:choice><xs:element name='a'/><xs:element name='x' type='xs:int'/></xs:choice>
        <xs:choice><xs:element name='a'/><xs:element name='x' type='xs:int' fixed='1'/></xs:choice>
        <xs:choice><xs:element name='a'/><xs:element name='x' type='xs:int'/></xs:choice>
        <xs:element name='a' minOccurs='0' maxOccurs='2'/>";
    let deriv_el = "<xs:element name='a' minOccurs='0' maxOccurs='2'/>
        <xs:element name='x' type='xs:int'/><xs:element name='a' minOccurs='2' maxOccurs='2'/>";
    invalid_schema(&child_restriction(base_el, deriv_el), &["restriction"]);

    // Fixed-width repetition checks exact strided offsets without false
    // rejection on valid unrolled bases.
    let ab = "<xs:element name='a' type='xs:int'/><xs:element name='b'/>";
    let ab_fixed = "<xs:element name='a' type='xs:int' fixed='1'/><xs:element name='b'/>";
    let rep_short = "<xs:sequence minOccurs='3' maxOccurs='3'>
        <xs:element name='a' type='xs:short'/><xs:element name='b'/></xs:sequence>";
    let valid_rep = restricted_particles(
        &format!(
            "<xs:complexType name='B'><xs:sequence>{ab}{ab}{ab}</xs:sequence></xs:complexType>"
        ),
        rep_short,
    );
    let v = build(&valid_rep).unwrap();
    instance(&v, "<r><a>1</a><b/><a>2</a><b/><a>3</a><b/></r>", None);
    let bad_rep = restricted_particles(
        &format!(
            "<xs:complexType name='B'><xs:sequence>{ab}{ab_fixed}{ab}</xs:sequence></xs:complexType>"
        ),
        rep_short,
    );
    invalid_schema(&bad_rep, &["restriction"]);
}

// PR 83 r4917664475
#[test]
fn review_child_binding_repeated_base_positions() {
    let a = "<xs:element name='a'/>";
    let b = "<xs:element name='b'/>";
    let ab = format!("{a}{b}");
    let base = |n| format!("<xs:sequence minOccurs='{n}' maxOccurs='{n}'>{ab}</xs:sequence>");
    let v = build(&child_restriction(&base(2), &ab.repeat(2))).unwrap();
    instance(&v, "<r><a/><b/><a/><b/></r>", None);
    let error = ["weakens an element or wildcard binding"];
    invalid_schema(
        &child_restriction(&base(2), &format!("{a}{a}{b}{b}")),
        &error,
    );

    // Both endpoints of each run are legal. Only their interiors expose the gap.
    let runs = "<xs:element name='a' minOccurs='3' maxOccurs='3'/>
                <xs:element name='b' minOccurs='3' maxOccurs='3'/>";
    invalid_schema(&child_restriction(&base(3), runs), &error);

    let nested = format!(
        "<xs:sequence minOccurs='2' maxOccurs='2'>{}</xs:sequence>",
        base(2)
    );
    build(&child_restriction(&nested, &base(4))).unwrap();
    invalid_schema(&child_restriction(&nested, &format!("{runs}{ab}")), &error);

    // A larger derived stride can visit a subset of the base positions.
    let unbounded = format!("<xs:sequence maxOccurs='unbounded'>{ab}</xs:sequence>");
    let four = "<xs:sequence maxOccurs='18446744073709551615'>";
    build(&child_restriction(
        &unbounded,
        &format!("{four}{ab}{ab}</xs:sequence>"),
    ))
    .unwrap();
    invalid_schema(
        &child_restriction(&unbounded, &format!("{four}{a}{a}{b}{b}</xs:sequence>")),
        &error,
    );
}

#[test]
fn review_child_binding_repeated_base_wildcards() {
    let skip = "<xs:any processContents='skip'/>";
    let run = "<xs:any processContents='skip' minOccurs='6' maxOccurs='6'/>";
    let base = |middle: &str| {
        format!("<xs:sequence minOccurs='2' maxOccurs='2'>{skip}{middle}{skip}</xs:sequence>")
    };
    // Three different base particles together cover every offset.
    build(&child_restriction(&base(skip), run)).unwrap();
    for middle in [
        "<xs:any processContents='strict'/>",
        "<xs:choice><xs:element name='x'/><xs:any processContents='skip'/></xs:choice>",
    ] {
        let model = base(middle);
        build(&child_restriction(&model, &model)).unwrap();
        invalid_schema(
            &child_restriction(&model, run),
            &["weakens an element or wildcard binding"],
        );
    }
}

#[test]
fn review_child_binding_shadowed_wildcards_across_prefixes_and_repeats() {
    let skip = "<xs:any processContents='skip'/>";
    let z = "<xs:element name='z' minOccurs='1' maxOccurs='2'/>";
    let x_int = "<xs:element name='x' type='xs:int'/>";
    let x_fixed = "<xs:element name='x' type='xs:int' fixed='1'/>";

    // Variable-length prefix must not disable explicit-vs-wildcard shadowing.
    let var_base = format!("{z}<xs:choice>{x_int}{skip}</xs:choice>");
    build(&child_restriction(&var_base, &var_base)).unwrap();
    invalid_schema(
        &child_restriction(&var_base, &format!("{z}{skip}")),
        &["restriction"],
    );
    invalid_schema(
        &child_restriction(
            &var_base,
            &format!("{z}<xs:choice><xs:element name='x' type='xs:int' nillable='true'/>{skip}</xs:choice>"),
        ),
        &["restriction"],
    );
    let var_fixed_base = format!("{z}<xs:choice>{x_fixed}{skip}</xs:choice>");
    invalid_schema(
        &child_restriction(&var_fixed_base, &var_base),
        &["restriction"],
    );

    // Repeated choice and xs:all keep explicit shadowing at later offsets.
    let rep_choice = format!(
        "<xs:complexType name='B'><xs:choice minOccurs='2' maxOccurs='2'>{x_int}{skip}</xs:choice></xs:complexType>"
    );
    let seq_bypass = format!("<xs:sequence>{x_int}{skip}</xs:sequence>");
    invalid_schema(
        &restricted_particles(&rep_choice, &seq_bypass),
        &["restriction"],
    );
    build(&restricted_particles(
        &rep_choice,
        &format!("<xs:choice minOccurs='2' maxOccurs='2'><xs:element name='x' type='xs:short'/>{skip}</xs:choice>"),
    ))
    .unwrap();

    let all_base = "<xs:complexType name='B'><xs:all>
        <xs:element name='x' type='xs:int' minOccurs='0' maxOccurs='unbounded'/>
        <xs:any processContents='skip' minOccurs='0' maxOccurs='unbounded'/>
    </xs:all></xs:complexType>";
    invalid_schema(
        &restricted_particles(all_base, &seq_bypass),
        &["restriction"],
    );

    // Repeatable element before a wildcard shadows it at offset 1, whereas
    // an exhausted optional element leaves offset 1 unshadowed.
    let rep_x_base =
        format!("<xs:element name='x' type='xs:int' minOccurs='1' maxOccurs='2'/>{skip}");
    invalid_schema(
        &child_restriction(&rep_x_base, &format!("{x_int}{skip}")),
        &["restriction"],
    );

    let opt_x_base = "<xs:element name='x' type='xs:int' minOccurs='0'/>
        <xs:any processContents='skip' minOccurs='0' maxOccurs='2'/>";
    let ok = build(&child_restriction(
        opt_x_base,
        &format!("<xs:element name='y'/>{skip}"),
    ))
    .unwrap();
    instance(&ok, "<r><y/><x>oops</x></r>", None);
    let ok2 = build(&child_restriction(opt_x_base, &format!("{x_int}{skip}"))).unwrap();
    instance(&ok2, "<r><x>1</x><x>oops</x></r>", None);
    invalid_schema(&child_restriction(opt_x_base, skip), &["restriction"]);
}

#[test]
fn review_complex_restriction_requires_mixed_base_for_mixed_content() {
    // Structures §3.4.6.3 clause 2.4.1.2: element-only or empty base cannot
    // be restricted to mixed content.
    let elem_only_base = "<xs:complexType name='B'><xs:sequence>
        <xs:element name='x' type='xs:int'/>
    </xs:sequence></xs:complexType>";
    let base_v = build(&format!("{elem_only_base}<xs:element name='r' type='B'/>")).unwrap();
    instance(&base_v, "<r>text<x>1</x></r>", Some("element-only"));

    invalid_schema(
        &format!(
            "{elem_only_base}
             <xs:complexType name='D' mixed='true'><xs:complexContent><xs:restriction base='B'>
                <xs:sequence><xs:element name='x' type='xs:int'/></xs:sequence>
             </xs:restriction></xs:complexContent></xs:complexType>
             <xs:element name='r' type='D'/>"
        ),
        &["mixed"],
    );
    invalid_schema(
        &format!(
            "{elem_only_base}
             <xs:element name='r'><xs:complexType mixed='true'><xs:complexContent>
                <xs:restriction base='B'><xs:sequence><xs:element name='x' type='xs:int'/></xs:sequence></xs:restriction>
             </xs:complexContent></xs:complexType></xs:element>"
        ),
        &["mixed"],
    );
    invalid_schema(
        "<xs:complexType name='B'/>
         <xs:complexType name='D' mixed='true'><xs:complexContent><xs:restriction base='B'/></xs:complexContent></xs:complexType>
         <xs:element name='r' type='D'/>",
        &["mixed"],
    );

    // Controls: mixed -> element-only and mixed -> mixed are valid.
    let mixed_base = "<xs:complexType name='B' mixed='true'><xs:sequence>
        <xs:element name='x' type='xs:int'/>
    </xs:sequence></xs:complexType>";
    let narrow = build(&format!(
        "{mixed_base}
         <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>
            <xs:sequence><xs:element name='x' type='xs:short'/></xs:sequence>
         </xs:restriction></xs:complexContent></xs:complexType>
         <xs:element name='r' type='D'/>"
    ))
    .unwrap();
    instance(&narrow, "<r><x>1</x></r>", None);
    instance(&narrow, "<r>text<x>1</x></r>", Some("element-only"));

    let keep_mixed = build(&format!(
        "{mixed_base}
         <xs:complexType name='D' mixed='true'><xs:complexContent><xs:restriction base='B'>
            <xs:sequence><xs:element name='x' type='xs:short'/></xs:sequence>
         </xs:restriction></xs:complexContent></xs:complexType>
         <xs:element name='r' type='D'/>"
    ))
    .unwrap();
    instance(&keep_mixed, "<r>text<x>1</x></r>", None);
}

#[test]
fn review_r19_alternative_uses_later_attribute() {
    let v = build("<xs:complexType name='N'><xs:simpleContent><xs:extension base='xs:int'>
        <xs:attribute name='a'/><xs:attribute name='b'/></xs:extension></xs:simpleContent></xs:complexType>
        <xs:element name='r'><xs:alternative test='(@a | @b) > 1' type='N'/>
        <xs:alternative type='xs:anyType'/></xs:element>").unwrap();
    instance(&v, "<r a='0' b='2'>bad</r>", Some("int"));
    instance(&v, "<r a='0' b='1'>bad</r>", None);
    instance(&v, "<r a='0' b='2'>7</r>", None);
}

#[test]
fn review_r19_integer_endpoints() {
    for (ty, facet, end) in [
        ("byte", "minExclusive", "127"),
        ("unsignedLong", "maxExclusive", "-0"),
        ("negativeInteger", "minExclusive", "-1"),
        ("positiveInteger", "maxExclusive", "1"),
    ] {
        invalid_schema(&format!("<xs:simpleType name='T'><xs:restriction base='xs:{ty}'><xs:{facet} value='{end}'/></xs:restriction></xs:simpleType>"), &[&facet.to_lowercase()]);
    }
}

#[test]
fn review_r19_exact_wide_integer_bounds() {
    for (ty, sign, facet) in [
        ("positiveInteger", "", "minExclusive"),
        ("negativeInteger", "-", "maxExclusive"),
    ] {
        let bound = format!("{sign}170141183460469231731687303715884105729");
        let v = build(&format!(
            "<xs:element name='r'><xs:simpleType><xs:restriction base='xs:{ty}'>
            <xs:{facet} value='{bound}'/></xs:restriction></xs:simpleType></xs:element>"
        ))
        .unwrap();
        instance(&v, &format!("<r>{bound}</r>"), Some(&facet.to_lowercase()));
        instance(
            &v,
            &format!("<r>{sign}170141183460469231731687303715884105730</r>"),
            None,
        );
        for bad in ["0", "-00", "+", "--2", "1.0"] {
            instance(&v, &format!("<r>{bad}</r>"), Some("not a valid"));
        }
    }
}

#[test]
fn review_r19_alternative_converts_untyped_attributes_per_pair() {
    for (test, attrs, selected) in [
        ("@a > 1", "a='+2'", true),
        ("1 &lt; @a", "a='2E0'", true),
        ("not(@a > 1)", "a='bad'", false),
        ("@a &lt; @b", "a='10' b='2'", true),
        ("@a = false()", "a='false'", true),
        ("@a = false()", "", false),
    ] {
        let v = build(&format!("<xs:complexType name='N'><xs:simpleContent><xs:extension base='xs:int'>
            <xs:attribute name='a'/><xs:attribute name='b'/></xs:extension></xs:simpleContent></xs:complexType>
            <xs:element name='r'><xs:alternative test='{test}' type='N'/>
            <xs:alternative type='xs:anyType'/></xs:element>")).unwrap();
        instance(
            &v,
            &format!("<r {attrs}>bad</r>"),
            selected.then_some("int"),
        );
    }
}

#[test]
fn review_r19_inherited_model_keeps_member_constraints() {
    invalid_schema("<xs:element name='h'><xs:complexType/></xs:element>
        <xs:element name='a' substitutionGroup='h'/>
        <xs:element name='b' substitutionGroup='h'>
        <xs:keyref name='broken' refer='absent'><xs:selector xpath='.'/><xs:field xpath='@id'/></xs:keyref>
        </xs:element>", &["keyref"]);
}

#[test]
fn review_r19_xsts_positive_integer_max_exclusive() {
    // Datatypes §§3.4.25 and 4.3.8.4 clause 3. Preserve the two MS
    // instance witnesses and check the new base admits zero.
    let body = "<xs:element name='foo'><xs:simpleType>
        <xs:restriction base='xs:positiveInteger'><xs:maxExclusive value='1'/></xs:restriction>
        </xs:simpleType></xs:element>";
    let v = build(&body.replace("xs:positiveInteger", "xs:nonNegativeInteger")).unwrap();
    instance(&v, "<foo>0</foo>", None);
    for value in [1, 5] {
        instance(&v, &format!("<foo>{value}</foo>"), Some("maxexclusive 1"));
    }
    invalid_schema(body, &["invalid maxexclusive facet restriction"]);
}
