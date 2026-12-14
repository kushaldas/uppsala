//! XSD 1.1 §§3.7.2 and 3.8.6.1. Named groups can be used before their
//! declarations. Expanding one must retain every referring particle's bounds.

use uppsala::{parse, XsdValidator};

fn build(body: &str) -> uppsala::XmlResult<XsdValidator> {
    let source =
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>");
    XsdValidator::from_schema(&parse(&source).unwrap())
}

/// The two declaration orders must accept exactly the same sequences.
/// This also covers MS XSTS groupI004's sequence followed by a group ref.
#[test]
fn forward_and_backward_group_references_preserve_bounds() {
    let first = "<xs:group name='Outer'><xs:sequence>
        <xs:element name='a'/><xs:group ref='Inner' minOccurs='1' maxOccurs='2'/>
      </xs:sequence></xs:group>";
    let second = "<xs:group name='Inner'><xs:choice><xs:element name='b' type='xs:int'/><xs:element name='c'/></xs:choice></xs:group>";
    for order in [format!("{first}{second}"), format!("{second}{first}")] {
        let v = build(&format!("<xs:element name='r'><xs:complexType><xs:group ref='Outer'/></xs:complexType></xs:element>{order}")).unwrap();
        for (xml, valid) in [
            ("<r><a/></r>", false),
            ("<r><a/><c/></r>", true),
            ("<r><a/><b>2</b><c/></r>", true),
            ("<r><a/><b>bad</b></r>", false),
            ("<r><a/><c/><c/><c/></r>", false),
        ] {
            let errors = v.validate(&parse(xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
        }
    }
}

#[test]
fn transitive_group_references_use_qname_bindings_and_all_semantics() {
    let doc = parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' xmlns:t='urn:g' targetNamespace='urn:g'>
      <xs:element name='r'><xs:complexType><xs:group ref='t:O'/></xs:complexType></xs:element>
      <xs:group name='O'><xs:all><xs:group ref='t:M'/><xs:element name='a'/></xs:all></xs:group>
      <xs:group name='M'><xs:all><xs:group ref='t:I'/></xs:all></xs:group>
      <xs:group name='I'><xs:all><xs:element name='b'/></xs:all></xs:group>
    </xs:schema>").unwrap();
    let v = XsdValidator::from_schema(&doc).unwrap();
    let valid = parse("<t:r xmlns:t='urn:g'><b/><a/></t:r>").unwrap();
    let missing = parse("<t:r xmlns:t='urn:g'><a/></t:r>").unwrap();
    assert!(v.validate(&valid).is_empty());
    assert!(!v.validate(&missing).is_empty());
}

#[test]
fn missing_and_circular_group_refs_fail_but_disabled_refs_are_omitted() {
    let body = "<xs:group name='A'><xs:choice><xs:group ref='B'/></xs:choice></xs:group>";
    assert!(build(body).is_err());
    let prefix = format!("{body}<xs:group name='B'><xs:sequence>");
    let suffix = "</xs:sequence></xs:group>";
    assert!(build(&format!("{prefix}<xs:group ref='A'/>{suffix}")).is_err());
    assert!(build(&format!(
        "{prefix}<xs:group ref='A' minOccurs='0' maxOccurs='0'/>{suffix}"
    ))
    .is_ok());
    assert!(build("<xs:complexType name='T'><xs:group ref='Missing'/></xs:complexType>").is_err());
}

#[test]
fn exponential_group_expansion_is_stopped_before_materialization() {
    use std::fmt::Write;
    let mut body = String::new();
    for n in 0..32 {
        write!(body, "<xs:group name='G{n}'><xs:sequence><xs:group ref='G{0}'/><xs:group ref='G{0}'/></xs:sequence></xs:group>", n+1).unwrap();
    }
    body.push_str(
        "<xs:group name='G32'><xs:sequence><xs:element name='x'/></xs:sequence></xs:group>",
    );
    assert!(build(&body)
        .err()
        .unwrap()
        .to_string()
        .contains("expansion"));
}
