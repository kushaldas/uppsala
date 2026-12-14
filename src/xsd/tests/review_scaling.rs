//! Count retained entries after schema construction. Timing is deliberately
//! absent from the assertions. These checks cover storage, not peak memory.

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

#[test]
#[ignore = "PR 83 r4909866034: unused substitution chains materialize transitive memberships"]
fn review_open_unused_substitution_chains_have_linear_storage() {
    let samples = SIZES.map(|n| affiliations(Shape::Chain, n, false));
    // With no consumer, storing one direct adjacency per edge is sufficient.
    // Allow a second entry per edge for a reverse index.
    assert!(
        samples.iter().all(|(direct, stored)| *stored <= 2 * direct),
        "unused chain (direct edges, retained memberships): {samples:?}"
    );
}
