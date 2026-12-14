//! Small independent oracles for recurring PR 83 failures. Keep confirmed
//! defects as strict, opt-in reproductions until the corresponding fix.
//! Run them with `just review-open`. Never assert a known wrong verdict.

mod common;

use common::parse;
use std::collections::BTreeSet;
use uppsala::{ValidationError, XmlResult, XmlWriteOptions, XsdValidator};

fn schema(body: &str) -> String {
    format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>")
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
    for op in ["=", "!="] {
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

// Open review findings. Each test states the target behavior. Remove the
// ignore when fixing the corresponding rule, keeping the passing controls.

#[test]
#[ignore = "PR 83 r4909865353: complexContent requires a complex base"]
fn review_open_complex_base_kind() {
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

#[test]
#[ignore = "PR 83 r4909865713: adding an attribute needs a compatible base wildcard"]
fn review_open_restriction_adds_attribute() {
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

#[test]
#[ignore = "PR 83 r4909865760: restrictions must preserve wildcard scope and assessment"]
fn review_open_restriction_widens_wildcard() {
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

#[test]
#[ignore = "PR 83 r4909865812: restrictions must preserve effective fixed values"]
fn review_open_restriction_changes_fixed_value() {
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

#[test]
#[ignore = "PR 83 r4909865866: an attribute-only extension must assess known children"]
fn review_open_any_type_extension_assesses_children() {
    let v = lax_children(true);
    let result = errors(&v, "<r code='1'><known>bad</known></r>");
    assert_eq!(result.len(), 1, "expected one child type error: {result:?}");
    assert!(result[0].message.contains("bad"), "{result:?}");
}

#[test]
#[ignore = "PR 83 r4909865906: selected IDREF members need bindings"]
fn review_open_selected_union_idref() {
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

#[test]
#[ignore = "PR 83 r4909865952: node-to-literal inequality is existential"]
fn review_open_literal_comparison_truth_table() {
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
    // Type alternatives use the XPath evaluator without the typed-node
    // callback. The empty attribute sequence must select the default.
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

#[test]
#[ignore = "PR 83 r4909865998: integer enumeration uses value equality"]
fn review_open_equivalent_integer_spellings() {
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
