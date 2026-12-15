//! Count component visits, resolver builds and retained entries separately.
//! Timing and peak memory are outside these deterministic checks.

use super::{complex_cache, extension_chain_schema, parse, XsdValidator};
use std::fmt::Write;

const SIZES: [usize; 3] = [32, 64, 128];

#[test]
fn extension_chains_own_only_local_deltas() {
    for n in SIZES {
        let source = extension_chain_schema(n);
        let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
        let mut attributes = 0;
        let mut particles = 0;
        for i in 1..n {
            let cache = complex_cache(&v, &format!("T{i}"));
            let model = cache.effective_particles.as_ref().unwrap();
            assert_eq!(model.len(), i + 1);
            assert_eq!(cache.effective_attributes.len(), i + 1);
            attributes += cache.effective_attributes.own_len();
            particles += model.own_len();
        }
        // Each non-root declaration contributes one attribute and particle.
        assert_eq!((attributes, particles), (n - 1, n - 1));
        println!("extensions n={n}, owned attributes={attributes}, owned particles={particles}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Star,
    Diamonds,
    Chain,
}

fn affiliations(shape: Shape, n: usize, query: bool) -> (usize, usize) {
    let mut source = String::from(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
         <xs:element name='e0' type='xs:int'/>",
    );
    // Diamonds share a root and two arms. Every later leaf has two paths
    // to the same root. The chain has one path of increasing length.
    for i in 1..n {
        let heads = match shape {
            Shape::Star => "e0".to_owned(),
            Shape::Diamonds if i <= 2 => "e0".to_owned(),
            Shape::Diamonds => "e1 e2".to_owned(),
            Shape::Chain => format!("e{}", i - 1),
        };
        write!(
            source,
            "<xs:element name='e{i}' substitutionGroup='{heads}'/>"
        )
        .unwrap();
    }
    if query {
        source.push_str(
            "<xs:element name='r'><xs:complexType><xs:sequence>
            <xs:element ref='e0'/></xs:sequence></xs:complexType></xs:element>",
        );
    }
    source.push_str("</xs:schema>");
    let v = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    let direct = v
        .elements
        .values()
        .map(|d| d.substitution_heads.len())
        .sum::<usize>();
    let expected_edges = match shape {
        Shape::Diamonds => 2 + 2 * (n - 3),
        _ => n - 1,
    };
    assert_eq!(direct, expected_edges, "fixture did not create its edges");
    let stored = v.substitution_groups.values().map(Vec::len).sum::<usize>();
    println!("{shape:?} n={n}, queried={query}, direct={direct}, retained memberships={stored}");
    if query {
        let last = n - 1;
        for (text, valid) in [("42", true), ("bad", false)] {
            let xml = format!("<r><e{last}>{text}</e{last}></r>");
            let errors = v.validate(&parse(&xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
            if !valid {
                assert_eq!(errors.len(), 1);
                assert!(errors[0].message.contains("bad"), "{errors:?}");
            }
        }
    }
    (direct, stored)
}

#[test]
fn bounded_depth_substitutions_do_not_duplicate_diamond_paths() {
    for n in SIZES {
        for query in [false, true] {
            for shape in [Shape::Star, Shape::Diamonds] {
                let (direct, stored) = affiliations(shape, n, query);
                // One extra ancestor per diamond leaf, irrespective of how
                // many paths lead to it. A lazy index may store fewer.
                let extra = if matches!(shape, Shape::Diamonds) {
                    n - 3
                } else {
                    0
                };
                assert!(
                    stored <= direct + extra,
                    "{shape:?} n={n}, retained {stored}"
                );
            }
        }
    }
}

#[test]
fn substitution_chain_still_reaches_a_distant_member() {
    // Separate from the unused case. A reference forces lookup of the head.
    affiliations(Shape::Chain, 32, true);
}

// PR 83 r4909866034
#[test]
fn review_unused_substitution_chains_have_linear_storage() {
    let samples = SIZES.map(|n| affiliations(Shape::Chain, n, false));
    // With no consumer, storing one direct adjacency per edge is sufficient.
    // Allow a second entry per edge for a reverse index.
    assert!(
        samples.iter().all(|(direct, stored)| *stored <= 2 * direct),
        "unused chain (direct edges, retained memberships): {samples:?}"
    );
}

fn build(body: &str) -> XsdValidator {
    let source = format!(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' xmlns:p='urn:q'>{body}</xs:schema>"
    );
    XsdValidator::from_schema(&parse(&source).unwrap()).unwrap()
}

#[test]
fn review_r19_queue_once_per_distinct_model() {
    use crate::xsd::constraints::MODEL_WORK;
    for n in [8, 16, 32] {
        let members: String = (0..n)
            .map(|i| format!("<xs:element name='m{i}' substitutionGroup='h'/>"))
            .collect();
        for width in [0, n] {
            let children: String = (0..width)
                .map(|i| format!("<xs:element name='a{i}' type='xs:int' minOccurs='0'/>"))
                .collect();
            let model = format!("<xs:sequence>{children}</xs:sequence>");
            let named = format!(
                "<xs:complexType name='T'>{model}</xs:complexType><xs:element name='h' type='T'/>"
            );
            let inline = format!(
                "<xs:element name='h'><xs:complexType>{model}</xs:complexType></xs:element>"
            );
            for head in [named, inline] {
                MODEL_WORK.set((0, 0));
                let v = build(&format!("{head}{members}"));
                assert_eq!(v.elements.len(), n + 1);
                assert!(v.substitution_groups.is_empty());
                assert_eq!(MODEL_WORK.get(), (1, width), "n={n} {head}");
                if width > 0 {
                    for _ in 0..2 {
                        assert!(v
                            .validate(&parse("<m0><a0>7</a0></m0>").unwrap())
                            .is_empty());
                        assert!(!v
                            .validate(&parse("<m0><a0>bad</a0></m0>").unwrap())
                            .is_empty());
                    }
                }
            }
        }
        let distinct: String = (0..n)
            .map(|i| format!("<xs:element name='r{i}'><xs:complexType/></xs:element>"))
            .collect();
        MODEL_WORK.set((0, 0));
        let _v = build(&distinct);
        assert_eq!(MODEL_WORK.get(), (n, 0));
    }
}

#[test]
fn review_r19_one_environment_per_schema_literal() {
    use crate::namespace::RESOLVER_BUILDS;
    for n in [8, 16, 32] {
        let templates = ["<xs:element name='r' type='xs:string' default='WORDS'/>",
            "<xs:element name='r' type='xs:string' fixed='WORDS'/>",
            "<xs:simpleType name='T'><xs:restriction><xs:simpleType><xs:restriction base='xs:string'>
            <xs:enumeration value='WORDS'/></xs:restriction></xs:simpleType></xs:restriction></xs:simpleType>"];
        for template in templates {
            let cost = |words: &str| {
                RESOLVER_BUILDS.set(0);
                let _v = build(&template.replace("WORDS", words));
                RESOLVER_BUILDS.get()
            };
            assert!(cost(&"word ".repeat(n)) <= cost("") + 1, "{template} n={n}");
        }
    }
}

#[test]
fn review_r19_list_resolvers_across_assessments() {
    use crate::namespace::RESOLVER_BUILDS;
    for n in [8, 16, 32] {
        let words = "p:x ".repeat(n);
        for (assertion, key, phases) in [
            ("", "", 1),
            ("<xs:assert test='@a = @a'/>", "", 2),
            (
                "",
                "<xs:key name='k'><xs:selector xpath='.'/><xs:field xpath='@a'/></xs:key>",
                2,
            ),
        ] {
            let v = build(&format!("<xs:simpleType name='L'><xs:list itemType='xs:QName'/></xs:simpleType>
                <xs:element name='r'><xs:complexType><xs:attribute name='a' type='L' default='{words}'/>
                {assertion}</xs:complexType>{key}</xs:element>"));
            for (attr, bound) in [(String::new(), 0), (format!("a='{words}'"), phases)] {
                let xml = format!("<r xmlns:p='urn:shadow' {attr}/>");
                let doc = parse(&xml).unwrap();
                for _ in 0..2 {
                    RESOLVER_BUILDS.set(0);
                    let errors = v.validate(&doc);
                    assert!(errors.is_empty(), "{errors:?}");
                    assert_eq!(RESOLVER_BUILDS.get(), bound, "{xml} {assertion} {key}");
                }
            }
        }
    }
}

#[test]
fn schema_literal_storage_depends_on_bindings_not_words() {
    for n in SIZES {
        let words = "word ".repeat(n);
        for kind in ["default", "fixed"] {
            let v = build(&format!(
                "<xs:element name='r' type='xs:string' {kind}='{words}'/>"
            ));
            let value = v
                .elements
                .values()
                .next()
                .unwrap()
                .value_constraint
                .as_ref()
                .unwrap();
            assert_eq!(value.bindings.len(), 4);
            assert!(std::sync::Arc::ptr_eq(
                &value.bindings,
                &value.clone().bindings
            ));
        }
        let v = build(&format!(
            "<xs:simpleType name='T'><xs:restriction base='xs:string'>
            <xs:enumeration value='{words}'/></xs:restriction></xs:simpleType>"
        ));
        let super::super::types::TypeDef::Simple(st) = v.types.values().next().unwrap() else {
            panic!()
        };
        let super::super::types::Facet::Enumeration(values) = &st.facets[0] else {
            panic!()
        };
        assert_eq!(values[0].bindings.len(), 4);
    }
}

// perf1.md: quadratic schema construction for enumeration chains.
#[test]
fn review_perf1_enumeration_chain_construction_is_linear() {
    use super::super::identity::TYPED_VALUE_CALLS;
    use super::super::validation::{ENUM_CHECKS, SIMPLE_ANCESTOR_VISITS};

    for shape in ["star", "chain"] {
        for n in [64usize, 128, 256] {
            let mut s = String::from("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>");
            for i in 0..n {
                let base = if i == 0 {
                    "xs:int".into()
                } else if shape == "star" {
                    "A0".into()
                } else {
                    format!("A{}", i - 1)
                };
                write!(
                    s,
                    "<xs:simpleType name='A{i}'><xs:restriction base='{base}'><xs:enumeration value='1'/></xs:restriction></xs:simpleType>"
                )
                .unwrap();
            }
            write!(s, "<xs:element name='r' type='A{}'/></xs:schema>", n - 1).unwrap();
            let doc = parse(&s).unwrap();
            ENUM_CHECKS.set(0);
            TYPED_VALUE_CALLS.set(0);
            SIMPLE_ANCESTOR_VISITS.set(0);
            let v = XsdValidator::from_schema(&doc).unwrap();
            let checks = ENUM_CHECKS.get();
            let keys = TYPED_VALUE_CALLS.get();
            let visits = SIMPLE_ANCESTOR_VISITS.get();
            assert_eq!(checks, 0, "{shape} n={n}: checks={checks}");
            assert_eq!(keys, n, "{shape} n={n}: keys={keys}");
            assert_eq!(visits, 0, "{shape} n={n}: visits={visits}");
            // Positive and negative instance controls.
            assert!(v.validate(&parse("<r>01</r>").unwrap()).is_empty());
            assert!(!v.validate(&parse("<r>2</r>").unwrap()).is_empty());
        }
    }

    // Wider enumerations (K=8) remain linear in N * K rather than N^2 * K^2.
    for n in [32usize, 64, 128] {
        let mut s = String::from("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>");
        for i in 0..n {
            let base = if i == 0 {
                "xs:int".into()
            } else {
                format!("A{}", i - 1)
            };
            write!(
                s,
                "<xs:simpleType name='A{i}'><xs:restriction base='{base}'>"
            )
            .unwrap();
            for k in 1..=8 {
                write!(s, "<xs:enumeration value='{k}'/>").unwrap();
            }
            s.push_str("</xs:restriction></xs:simpleType>");
        }
        write!(s, "<xs:element name='r' type='A{}'/></xs:schema>", n - 1).unwrap();
        let doc = parse(&s).unwrap();
        TYPED_VALUE_CALLS.set(0);
        SIMPLE_ANCESTOR_VISITS.set(0);
        let v = XsdValidator::from_schema(&doc).unwrap();
        assert_eq!(TYPED_VALUE_CALLS.get(), n * 8, "wide n={n}");
        assert_eq!(SIMPLE_ANCESTOR_VISITS.get(), 0, "wide n={n}");
        assert!(v.validate(&parse("<r>08</r>").unwrap()).is_empty());
        assert!(!v.validate(&parse("<r>9</r>").unwrap()).is_empty());
    }

    // Pattern on A0 admitting "01" and rejecting "1" stays enforced at the end
    // of a long enumeration chain (even on an unused derived type), with linear
    // construction cost.
    let mut pat_chain = String::from(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>\
         <xs:simpleType name='A0'><xs:restriction base='xs:int'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>",
    );
    for i in 1..=64 {
        write!(
            pat_chain,
            "<xs:simpleType name='A{i}'><xs:restriction base='A{}'><xs:enumeration value='01'/></xs:restriction></xs:simpleType>",
            i - 1
        )
        .unwrap();
    }
    let valid_pat = format!("{pat_chain}<xs:element name='r' type='A64'/></xs:schema>");
    TYPED_VALUE_CALLS.set(0);
    SIMPLE_ANCESTOR_VISITS.set(0);
    let v = XsdValidator::from_schema(&parse(&valid_pat).unwrap()).unwrap();
    assert_eq!(TYPED_VALUE_CALLS.get(), 64);
    assert_eq!(SIMPLE_ANCESTOR_VISITS.get(), 1);
    assert!(v.validate(&parse("<r>01</r>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<r>1</r>").unwrap()).is_empty());

    // Unused derived types with bad lexical form ("1") or bad value ("02") fail construction.
    for bad in ["1", "02"] {
        let invalid = format!(
            "{pat_chain}<xs:simpleType name='Unused'><xs:restriction base='A64'><xs:enumeration value='{bad}'/></xs:restriction></xs:simpleType></xs:schema>"
        );
        let err = XsdValidator::from_schema(&parse(&invalid).unwrap())
            .err()
            .expect("expected invalid enumeration schema");
        assert!(
            err.to_string().contains("enumeration"),
            "unexpected diagnostic for '{bad}': {err}"
        );
    }

    // Mid-chain whitespace tightening invalidates the summary so base whitespace rules hold.
    let ws_ok = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
           <xs:simpleType name='A0'><xs:restriction base='xs:string'><xs:enumeration value='a'/></xs:restriction></xs:simpleType>
           <xs:simpleType name='A1'><xs:restriction base='A0'><xs:whiteSpace value='collapse'/></xs:restriction></xs:simpleType>
           <xs:simpleType name='A2'><xs:restriction base='A1'><xs:enumeration value=' a '/></xs:restriction></xs:simpleType>
           <xs:element name='r' type='A2'/>
         </xs:schema>",
    )
    .unwrap();
    let v = XsdValidator::from_schema(&ws_ok).unwrap();
    assert!(v.validate(&parse("<r> a </r>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<r>b</r>").unwrap()).is_empty());

    let ws_bad = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
           <xs:simpleType name='A0'><xs:restriction base='xs:string'><xs:enumeration value=' a '/></xs:restriction></xs:simpleType>
           <xs:simpleType name='A1'><xs:restriction base='A0'><xs:whiteSpace value='collapse'/></xs:restriction></xs:simpleType>
           <xs:simpleType name='A2'><xs:restriction base='A1'><xs:enumeration value='a'/></xs:restriction></xs:simpleType>
         </xs:schema>",
    )
    .unwrap();
    assert!(XsdValidator::from_schema(&ws_bad).is_err());

    // Union member order must be preserved across enumeration chains.
    for (members, same_valid) in [("xs:int xs:string", true), ("xs:string xs:int", false)] {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='U'><xs:union memberTypes='{members}'/></xs:simpleType>
               <xs:simpleType name='A0'><xs:restriction base='U'><xs:enumeration value='1'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='A0'><xs:enumeration value='01'/></xs:restriction></xs:simpleType>
               <xs:element name='r' type='A1'/>
             </xs:schema>"
        );
        let schema = parse(&xml).unwrap();
        assert_eq!(
            XsdValidator::from_schema(&schema).is_ok(),
            same_valid,
            "members={members}"
        );
    }

    // QName, NOTATION with pattern, list, and simpleContent chains.
    let qname_chain = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
           <xs:simpleType name='A0' xmlns:p='urn:a'><xs:restriction base='xs:QName'><xs:enumeration value='p:x'/></xs:restriction></xs:simpleType>
           <xs:simpleType name='A1' xmlns:q='urn:a'><xs:restriction base='A0'><xs:enumeration value='q:x'/></xs:restriction></xs:simpleType>
           <xs:element name='r' type='A1'/>
         </xs:schema>",
    )
    .unwrap();
    let v = XsdValidator::from_schema(&qname_chain).unwrap();
    assert!(v
        .validate(&parse("<r xmlns:z='urn:a'>z:x</r>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<r xmlns:z='urn:b'>z:x</r>").unwrap())
        .is_empty());

    let notation_pat = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:n' xmlns:t='urn:n' xmlns:u='urn:n'>
               <xs:notation name='gif' public='gif'/>
               <xs:simpleType name='A0'><xs:restriction base='xs:NOTATION'><xs:pattern value='t:.*'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='t:A0'><xs:enumeration value='t:gif'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A2'><xs:restriction base='t:A1'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleType>
               <xs:element name='r' type='t:A2'/>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    assert!(notation_pat("t:gif").is_ok());
    assert!(notation_pat("u:gif").is_err());
    assert!(notation_pat("t:missing").is_err());

    // List and simpleContent chains over enumeration restrictions.
    let list_sc = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='L'><xs:list itemType='xs:int'/></xs:simpleType>
               <xs:simpleType name='A0'><xs:restriction base='L'><xs:enumeration value='01 2'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='A0'><xs:enumeration value='1 02'/></xs:restriction></xs:simpleType>
               <xs:complexType name='B'><xs:simpleContent><xs:extension base='A1'/></xs:simpleContent></xs:complexType>
               <xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleContent></xs:complexType>
               <xs:element name='r' type='D'/>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    let v = list_sc("001 002").unwrap();
    assert!(v.validate(&parse("<r>1 2</r>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<r>1 3</r>").unwrap()).is_empty());
    assert!(list_sc("1 3").is_err());

    // Inline list bases with item_type_ref, inline_item, simpleContent, or a
    // restricted union item must keep enforcing item-type lexical facets.
    let inline_named_item = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='Item'><xs:restriction base='xs:int'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A0'>
                 <xs:restriction>
                   <xs:simpleType><xs:list itemType='Item'/></xs:simpleType>
                   <xs:enumeration value='01 02'/>
                 </xs:restriction>
               </xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='A0'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleType>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    assert!(inline_named_item("01 02").is_ok());
    assert!(inline_named_item("1 2").is_err());

    let inline_anon_item = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='A0'>
                 <xs:restriction>
                   <xs:simpleType>
                     <xs:list>
                       <xs:simpleType><xs:restriction base='xs:int'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>
                     </xs:list>
                   </xs:simpleType>
                   <xs:enumeration value='01 02'/>
                 </xs:restriction>
               </xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='A0'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleType>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    assert!(inline_anon_item("01 02").is_ok());
    assert!(inline_anon_item("1 2").is_err());

    let inline_item_sc = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='Item'><xs:restriction base='xs:int'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A0'>
                 <xs:restriction>
                   <xs:simpleType><xs:list itemType='Item'/></xs:simpleType>
                   <xs:enumeration value='01 02'/>
                 </xs:restriction>
               </xs:simpleType>
               <xs:complexType name='B'><xs:simpleContent><xs:extension base='A0'/></xs:simpleContent></xs:complexType>
               <xs:complexType name='D'><xs:simpleContent><xs:restriction base='B'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleContent></xs:complexType>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    assert!(inline_item_sc("01 02").is_ok());
    assert!(inline_item_sc("1 2").is_err());

    let inline_union_item = |leaf: &str| {
        let xml = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
               <xs:simpleType name='U'><xs:union memberTypes='xs:int xs:string'/></xs:simpleType>
               <xs:simpleType name='UItem'><xs:restriction base='U'><xs:pattern value='0[0-9]'/></xs:restriction></xs:simpleType>
               <xs:simpleType name='A0'>
                 <xs:restriction>
                   <xs:simpleType><xs:list itemType='UItem'/></xs:simpleType>
                   <xs:enumeration value='01'/>
                 </xs:restriction>
               </xs:simpleType>
               <xs:simpleType name='A1'><xs:restriction base='A0'><xs:enumeration value='{leaf}'/></xs:restriction></xs:simpleType>
             </xs:schema>"
        );
        XsdValidator::from_schema(&parse(&xml).unwrap())
    };
    assert!(inline_union_item("01").is_ok());
    assert!(inline_union_item("1").is_err());
}

#[test]
fn review_union_id_detection_and_string_enumeration_whitespace() {
    // Unions without ID/IDREF members (like xml:lang) still validate all
    // branches, while unions with direct, restricted, nested, or list-of-IDREF
    // members still enforce ID uniqueness and dangling IDREF checks.
    let schema = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
           <xs:simpleType name='LangOrEmpty'>
             <xs:union memberTypes='xs:language'>
               <xs:simpleType><xs:restriction base='xs:string'><xs:enumeration value=''/></xs:restriction></xs:simpleType>
             </xs:union>
           </xs:simpleType>
           <xs:simpleType name='MyId'><xs:restriction base='xs:ID'/></xs:simpleType>
           <xs:simpleType name='NestedIdUnion'><xs:union memberTypes='xs:int MyId'/></xs:simpleType>
           <xs:simpleType name='OuterIdUnion'><xs:union memberTypes='xs:boolean NestedIdUnion'/></xs:simpleType>
           <xs:simpleType name='RefList'><xs:list itemType='xs:IDREF'/></xs:simpleType>
           <xs:simpleType name='UnionRefList'><xs:union memberTypes='xs:int RefList'/></xs:simpleType>
           <xs:simpleType name='CollapsedStr'>
             <xs:restriction base='xs:string'>
               <xs:whiteSpace value='collapse'/>
               <xs:enumeration value='a b'/>
             </xs:restriction>
           </xs:simpleType>
           <xs:simpleType name='PreservedStr'>
             <xs:restriction base='xs:string'>
               <xs:enumeration value='a b'/>
             </xs:restriction>
           </xs:simpleType>
           <xs:element name='r'>
             <xs:complexType>
               <xs:sequence>
                 <xs:element name='item' maxOccurs='unbounded'>
                   <xs:complexType>
                     <xs:attribute name='lang' type='LangOrEmpty'/>
                     <xs:attribute name='id' type='OuterIdUnion'/>
                     <xs:attribute name='refs' type='UnionRefList'/>
                     <xs:attribute name='cs' type='CollapsedStr'/>
                     <xs:attribute name='ps' type='PreservedStr'/>
                   </xs:complexType>
                 </xs:element>
               </xs:sequence>
             </xs:complexType>
           </xs:element>
         </xs:schema>",
    )
    .unwrap();
    let v = XsdValidator::from_schema(&schema).unwrap();

    // Valid: xml:lang both branches, distinct IDs, valid IDREF list, whitespace handling.
    let ok = parse(
        "<r>
           <item lang='en' id='x1' refs='x2' cs='  a   b  ' ps='a b'/>
           <item lang='' id='x2' refs='x1 x2'/>
         </r>",
    )
    .unwrap();
    assert!(v.validate(&ok).is_empty(), "{:?}", v.validate(&ok));

    // Invalid language fails flat-union fast path.
    assert!(!v
        .validate(&parse("<r><item lang='123_bad'/></r>").unwrap())
        .is_empty());
    // Duplicate ID via nested union must still be caught.
    assert!(!v
        .validate(&parse("<r><item id='dup'/><item id='dup'/></r>").unwrap())
        .is_empty());
    // Dangling IDREF inside list-member of union must still be caught.
    assert!(!v
        .validate(&parse("<r><item id='x1' refs='missing'/></r>").unwrap())
        .is_empty());
    // Preserved string enumeration rejects uncollapsed spaces, collapsed accepts.
    assert!(!v
        .validate(&parse("<r><item ps='  a   b  '/></r>").unwrap())
        .is_empty());
}
