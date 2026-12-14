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
