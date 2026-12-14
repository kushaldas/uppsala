//! XSD 1.1 Part 1 particle mappings and the unordered language of all groups.

use uppsala::{parse, XsdValidator};

fn schema(declarations: &str) -> String {
    format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{declarations}</xs:schema>")
}

fn root(content: &str) -> String {
    format!("<xs:element name='r'><xs:complexType>{content}</xs:complexType></xs:element>")
}

fn reject(declarations: &str) {
    let source = schema(declarations);
    let doc = parse(&source).unwrap();
    assert!(XsdValidator::from_schema(&doc).is_err(), "{source}");
}

fn check(declarations: &str, cases: &[(&str, bool)]) {
    let source = schema(declarations);
    let validator = XsdValidator::from_schema(&parse(&source).unwrap()).unwrap();
    for (children, valid) in cases {
        let xml = format!("<r>{children}</r>");
        let errors = validator.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), *valid, "{xml} {source} {errors:?}");
    }
}

#[test]
fn particle_correct_checks_both_lexical_forms_and_effective_bounds() {
    for particle in [
        "<xs:element name='x' minOccurs='-1'/>",
        "<xs:element name='x' maxOccurs='1.0'/>",
        "<xs:element name='x' maxOccurs=''/>",
        "<xs:element name='x' minOccurs='unbounded'/>",
        "<xs:element name='x' minOccurs='2'/>",
        "<xs:element name='x' maxOccurs='0'/>",
        "<xs:element name='x' maxOccurs='&#xa0;2'/>",
        "<xs:element ref='x' maxOccurs='1 2'/>",
        "<xs:any maxOccurs='UNBOUNDED'/>",
        "<xs:choice minOccurs='3' maxOccurs='2'><xs:any/></xs:choice>",
        "<xs:sequence minOccurs='18446744073709551617' maxOccurs='18446744073709551616'><xs:any/></xs:sequence>",
    ] {
        reject(&format!("<xs:element name='x'/>{}", root(&format!("<xs:sequence>{particle}</xs:sequence>"))));
    }
    reject(&root("<xs:sequence maxOccurs='-2'><xs:any/></xs:sequence>"));
    reject("<xs:complexType name='T'><xs:complexContent><xs:extension base='xs:anyType'><xs:choice minOccurs='7' maxOccurs='6'><xs:any/></xs:choice></xs:extension></xs:complexContent></xs:complexType>");
    reject("<xs:group name='G'><xs:sequence><xs:any/></xs:sequence></xs:group><xs:complexType name='T'><xs:group ref='G' minOccurs='2'/></xs:complexType>");
}

#[test]
fn normalized_bounds_count_in_value_space() {
    check(
        &root("<xs:sequence><xs:element name='x' minOccurs=' +002 ' maxOccurs='  unbounded  '/><xs:element name='y' minOccurs='-00' maxOccurs='18446744073709551616'/></xs:sequence>"),
        &[("", false), ("<x/>", false), ("<x/><x/>", true), ("<x/><x/><x/><y/><y/>", true)],
    );
    check(
        &root("<xs:sequence><xs:element xmlns:z='urn:z' name='a' z:minOccurs='0' z:maxOccurs='bad'/></xs:sequence>"),
        &[("", false), ("<a/>", true), ("<a/><a/>", false)],
    );
}

#[test]
fn occurrences_belong_to_particles_not_definitions() {
    for attr in ["minOccurs='1'", "maxOccurs='1'"] {
        reject(&format!("<xs:element name='r' {attr}/>"));
        reject(&format!(
            "<xs:group name='G' {attr}><xs:sequence/></xs:group>"
        ));
        for kind in ["sequence", "choice", "all"] {
            reject(&format!(
                "<xs:group name='G'><xs:{kind} {attr}/></xs:group>"
            ));
        }
    }
}

#[test]
fn zero_bounds_map_to_no_component() {
    for model in [
        "<xs:all minOccurs='0' maxOccurs='0'><xs:element name='x'/></xs:all>",
        "<xs:all><xs:element name='x' minOccurs='0' maxOccurs='0'/></xs:all>",
        "<xs:group ref='G' minOccurs='0' maxOccurs='0'/>",
    ] {
        let declarations = format!(
            "<xs:group name='G'><xs:all><xs:element name='x'/></xs:all></xs:group>{}",
            root(model)
        );
        check(&declarations, &[("", true), ("<x/>", false)]);
    }
}

#[test]
fn all_group_placement_and_reference_bounds_are_checked() {
    for model in [
        "<xs:all minOccurs='2' maxOccurs='2'/>",
        "<xs:all maxOccurs='unbounded'/>",
        "<xs:group ref='G' maxOccurs='2'/>",
        "<xs:all><xs:group ref='G' minOccurs='0'/></xs:all>",
        "<xs:all><xs:group ref='G' maxOccurs='2'/></xs:all>",
        "<xs:all><xs:group ref='S'/></xs:all>",
        "<xs:all><xs:choice/></xs:all>",
        "<xs:sequence><xs:all/></xs:sequence>",
        "<xs:choice><xs:group ref='G'/></xs:choice>",
    ] {
        reject(&format!("<xs:group name='G'><xs:all><xs:element name='x'/></xs:all></xs:group><xs:group name='S'><xs:sequence/></xs:group>{}",root(model)));
    }
}

#[test]
fn unordered_members_have_independent_occurrence_counts() {
    let declarations = format!(
        "<xs:group name='G'><xs:all><xs:element name='a' type='xs:int' minOccurs='2' maxOccurs='3'/></xs:all></xs:group>{}",
        root("<xs:all minOccurs='0'><xs:group ref='G'/><xs:element name='b'/></xs:all>")
    );
    check(
        &declarations,
        &[
            ("", true),
            ("<b/>", false),
            ("<a>1</a><b/>", false),
            ("<a>1</a><b/><a>2</a>", true),
            ("<a>1</a><b/><a>bad</a>", false),
            ("<b/><a>1</a><a>2</a><a>3</a>", true),
            ("<a>1</a><a>2</a><b/><a>3</a><a>4</a>", false),
        ],
    );
}

/// The element particle wins while available. A further matching child can
/// still be consumed by the wildcard (the example in §3.8.4.1.3).
#[test]
fn all_wildcard_competes_only_while_within_its_own_bounds() {
    check(
        &root("<xs:all><xs:any processContents='skip' minOccurs='1' maxOccurs='2'/><xs:element name='a' type='xs:int'/></xs:all>"),
        &[
            ("<a>1</a>", false),
            ("<a>1</a><a>skip</a>", true),
            ("<a>bad</a><a>1</a>", false),
            ("<x/><a>1</a><y/>", true),
            ("<x/><a>1</a><y/><z/>", false),
        ],
    );
}

/// XSD 1.1 §3.4.2 joins all-group members into one unordered particle,
/// including through an intervening extension which adds only attributes.
#[test]
fn extending_all_inherits_members_and_allows_interleaving() {
    check(
        "<xs:complexType name='Base'><xs:all minOccurs='0'>
           <xs:element name='a' type='xs:int' minOccurs='2' maxOccurs='2'/>
         </xs:all></xs:complexType>
         <xs:complexType name='Middle'><xs:complexContent><xs:extension base='Base'>
           <xs:attribute name='detail'/>
         </xs:extension></xs:complexContent></xs:complexType>
         <xs:element name='r'><xs:complexType><xs:complexContent><xs:extension base='Middle'>
           <xs:all minOccurs='0'><xs:element name='b'/></xs:all>
         </xs:extension></xs:complexContent></xs:complexType></xs:element>",
        &[
            ("", true),
            ("<b/>", false),
            ("<a>1</a><a>2</a>", false),
            ("<a>1</a><b/><a>2</a>", true),
            ("<b/><a>1</a><a>bad</a>", false),
        ],
    );
}

#[test]
fn extension_cannot_nest_an_all_group_or_change_its_minimum() {
    for (base, extension) in [
        (
            "<xs:all><xs:element name='a'/></xs:all>",
            "<xs:all minOccurs='0'><xs:element name='b'/></xs:all>",
        ),
        (
            "<xs:all><xs:element name='a'/></xs:all>",
            "<xs:sequence><xs:element name='b'/></xs:sequence>",
        ),
        (
            "<xs:choice><xs:element name='a'/></xs:choice>",
            "<xs:all><xs:element name='b'/></xs:all>",
        ),
    ] {
        let body = format!("<xs:complexContent><xs:extension base='Base'>{extension}</xs:extension></xs:complexContent>");
        let base = format!("<xs:complexType name='Base'>{base}</xs:complexType>");
        reject(&format!("{base}{}", root(&body)));
        reject(&format!(
            "{base}<xs:complexType name='T'>{body}</xs:complexType>"
        ));
    }
}

#[test]
fn empty_explicit_content_inherits_the_all_group() {
    for model in [
        "<xs:sequence/>",
        "<xs:all><xs:annotation/></xs:all>",
        "<xs:choice minOccurs='0'/>",
    ] {
        let base =
            "<xs:complexType name='Base'><xs:all><xs:element name='a'/></xs:all></xs:complexType>";
        let body = root(&format!("<xs:complexContent><xs:extension base='Base'>{model}</xs:extension></xs:complexContent>"));
        check(
            &format!("{base}{body}"),
            &[("", false), ("<a/>", true), ("<a/><a/>", false)],
        );
    }
}

/// §§3.8.6.3–4 distinguish consistent declaration types from unambiguous
/// attribution. Even two declarations of the same type can compete.
#[test]
fn competition_depends_on_position_and_expanded_names() {
    for model in [
        "<xs:choice><xs:element name='x'/><xs:element name='x'/></xs:choice>",
        "<xs:all><xs:any namespace='##local'/><xs:any/></xs:all>",
        "<xs:sequence><xs:element name='x' minOccurs='0'/><xs:element name='y' minOccurs='0'/><xs:element name='x'/></xs:sequence>",
        "<xs:sequence><xs:element name='x' maxOccurs='2'/><xs:element name='x'/></xs:sequence>",
        "<xs:sequence><xs:element name='x' type='xs:int'/><xs:choice><xs:element name='x' type='xs:string'/></xs:choice></xs:sequence>",
        "<xs:choice><xs:any notNamespace='urn:a'/><xs:any notNamespace='urn:b'/></xs:choice>",
    ] {
        reject(&root(model));
    }
    check(
        &root("<xs:sequence><xs:element name='x'/><xs:element name='x'/></xs:sequence>"),
        &[("<x/><x/>", true), ("<x/>", false)],
    );
    check(&root("<xs:choice><xs:any namespace='##local' processContents='skip'/><xs:any namespace='urn:a' processContents='skip'/></xs:choice>"),
        &[("<x/>", true), ("<x xmlns='urn:a'/>", true)]);
}

#[test]
fn direct_choice_prefers_element_to_earlier_wildcard() {
    check(&root("<xs:choice maxOccurs='unbounded'><xs:any processContents='skip'/><xs:element name='x' type='xs:int'/></xs:choice>"),
        &[("<y/><x>2</x>", true), ("<y/><x>bad</x>", false), ("<x>bad</x>", false)]);
    reject(&format!(
        "<xs:element name='h'/><xs:element name='m' substitutionGroup='h'/>{}",
        root("<xs:choice><xs:element ref='h'/><xs:element ref='m'/></xs:choice>")
    ));
}

#[test]
fn disabled_particles_leave_no_explicit_extension_content() {
    let schema = "<xs:complexType name='A'><xs:all><xs:element name='a'/></xs:all></xs:complexType>
        <xs:complexType name='B'><xs:complexContent><xs:extension base='A'><xs:sequence>
        <xs:element name='x' minOccurs='0' maxOccurs='0'/></xs:sequence></xs:extension></xs:complexContent></xs:complexType>
        <xs:element name='r' type='B'/>";
    check(schema, &[("<a/>", true), ("", false), ("<a/><x/>", false)]);
    check(
        &root("<xs:choice><xs:element name='x' minOccurs='0' maxOccurs='0'/></xs:choice>"),
        &[("", false)],
    );
}

#[test]
fn nested_first_terms_compete_through_nullable_prefixes_only() {
    for prefix in [
        "",
        "<xs:element name='opt' minOccurs='0'/>",
        "<xs:choice minOccurs='0'><xs:element name='opt'/></xs:choice>",
    ] {
        reject(&root(&format!(
            "<xs:choice>
          <xs:sequence>{prefix}<xs:element name='x'/><xs:element name='a'/></xs:sequence>
          <xs:sequence><xs:element name='x'/><xs:element name='b'/></xs:sequence>
        </xs:choice>"
        )));
    }
    reject(&root(
        "<xs:choice><xs:sequence><xs:any/></xs:sequence><xs:any namespace='##local'/></xs:choice>",
    ));
    check(
        &root(
            "<xs:choice><xs:sequence><xs:element name='a'/><xs:element name='x'/></xs:sequence>
        <xs:sequence><xs:element name='b'/><xs:element name='x'/></xs:sequence></xs:choice>",
        ),
        &[("<a/><x/>", true), ("<b/><x/>", true)],
    );
}

/// §3.9.4.3 gives an element priority even when a group intervenes.
/// A skip wildcard would otherwise hide the invalid integer.
#[test]
fn nested_element_takes_precedence_over_a_skip_wildcard() {
    check(
        &root(
            "<xs:choice><xs:any processContents='skip'/>
            <xs:sequence><xs:element name='x' type='xs:int'/></xs:sequence>
        </xs:choice>",
        ),
        &[("<x>bad</x>", false), ("<x>5</x>", true), ("<y/>", true)],
    );
}

#[test]
fn wildcard_precedence_applies_only_at_reachable_choice_boundaries() {
    check(&root("<xs:choice maxOccurs='unbounded'>
        <xs:any processContents='skip' minOccurs='2' maxOccurs='3'/>
        <xs:sequence><xs:element name='opt' minOccurs='0'/><xs:element name='x' type='xs:int'/></xs:sequence>
    </xs:choice>"), &[
        ("<x>bad</x>", false), ("<x>5</x>", true),
        ("<y/><x/>", true), ("<y/><z/><x/>", false), ("<y/><z/><x>5</x>", true),
    ]);
    check(&root("<xs:choice><xs:any processContents='skip' maxOccurs='2'/><xs:element name='x' type='xs:int'/></xs:choice>"),
        &[("<y/><x/>", true), ("<x/>", false)]);
}

#[test]
fn sequence_wildcard_yields_only_to_reachable_elements_after_its_minimum() {
    check(&root("<xs:sequence><xs:any processContents='skip' minOccurs='0' maxOccurs='unbounded'/>
        <xs:sequence><xs:element name='opt' minOccurs='0'/><xs:element name='x' type='xs:int'/></xs:sequence></xs:sequence>"),
        &[("<x>1</x>",true),("<y/><x>2</x>",true),("<x>bad</x><x>2</x>",false)]);
    check(&root("<xs:sequence><xs:any processContents='skip' maxOccurs='2'/><xs:element name='x' type='xs:int'/></xs:sequence>"),
        &[("<x/><x>1</x>",true),("<x>1</x>",false)]);
    check(&root("<xs:sequence><xs:any processContents='skip' minOccurs='0'/><xs:element name='a'/><xs:element name='x'/></xs:sequence>"),
        &[("<x/><a/><x/>",true)]);
}

#[test]
fn effective_extension_particles_compete_across_segment_boundaries() {
    for (model, first, second) in [
        ("all", "name='x'", "name='x'"),
        ("sequence", "name='x' minOccurs='0'", "name='x'"),
        (
            "sequence",
            "name='x' type='xs:int'",
            "name='x' type='xs:string'",
        ),
    ] {
        let schema = format!("<xs:complexType name='A'><xs:{model}><xs:element {first}/></xs:{model}></xs:complexType>
            <xs:complexType name='B'><xs:complexContent><xs:extension base='A'/></xs:complexContent></xs:complexType>
            <xs:complexType name='C'><xs:complexContent><xs:extension base='B'>
            <xs:{model}><xs:element {second}/></xs:{model}></xs:extension></xs:complexContent></xs:complexType>");
        reject(&schema);
    }
}

#[test]
fn trailing_competitors_survive_nested_group_boundaries() {
    for tail in [
        "<xs:element name='b' minOccurs='0'/>",
        "<xs:sequence minOccurs='0'><xs:element name='b'/></xs:sequence>",
        "<xs:choice><xs:element name='b' maxOccurs='2'/><xs:element name='c'/></xs:choice>",
    ] {
        reject(&root(&format!(
            "<xs:sequence><xs:sequence><xs:element name='a'/>{tail}</xs:sequence>
            <xs:element name='c' minOccurs='0'/><xs:element name='b'/></xs:sequence>"
        )));
    }
    reject(&root(
        "<xs:sequence><xs:sequence><xs:element name='a'/><xs:any minOccurs='0'/></xs:sequence>
        <xs:any/></xs:sequence>",
    ));
    // The branch ending in c cannot expose its required, single b.
    check(&root("<xs:sequence><xs:sequence><xs:element name='b'/><xs:element name='c' minOccurs='0'/></xs:sequence>
        <xs:element name='b'/></xs:sequence>"), &[("<b/><b/>", true), ("<b/><c/><b/>", true)]);
}

#[test]
fn nested_wildcards_yield_to_reachable_outer_elements() {
    for group in ["sequence", "choice"] {
        let content = format!("<xs:sequence><xs:{group}>
            <xs:sequence><xs:element name='a'/><xs:any minOccurs='0' maxOccurs='unbounded' processContents='skip'/></xs:sequence>
            </xs:{group}><xs:element name='gap' minOccurs='0'/><xs:element name='x' type='xs:int'/></xs:sequence>");
        check(
            &root(&content),
            &[
                ("<a/><x>1</x>", true),
                ("<a/><other/><gap/><x>2</x>", true),
                ("<a/><x>bad</x><x>2</x>", false),
                ("<a/><other/>", false),
            ],
        );
        let required = content.replace("any minOccurs='0'", "any minOccurs='1'");
        check(
            &root(&required),
            &[("<a/><x/><x>2</x>", true), ("<a/><x>1</x>", false)],
        );
    }
}

#[test]
fn optional_and_repeating_groups_yield_only_at_legal_boundaries() {
    for kind in ["sequence", "choice"] {
        let model = format!("<xs:sequence><xs:{kind} minOccurs='0' maxOccurs='unbounded'>
            <xs:any processContents='skip'/></xs:{kind}><xs:element name='x' type='xs:int'/></xs:sequence>");
        check(
            &root(&model),
            &[
                ("<x>1</x>", true),
                ("<a/><b/><x>2</x>", true),
                ("<x>bad</x><x>2</x>", false),
            ],
        );
    }
    // A non-nullable suffix prevents the outer x from competing.
    check(
        &root(
            "<xs:sequence><xs:sequence><xs:any minOccurs='0' processContents='skip'/>
        <xs:element name='y'/></xs:sequence><xs:element name='x' type='xs:int'/></xs:sequence>",
        ),
        &[
            ("<x/><y/><x>1</x>", true),
            ("<y/><x>1</x>", true),
            ("<x/>", false),
        ],
    );
}

#[test]
fn nested_choice_wildcard_preserves_its_minimum_before_outer_element() {
    check(&root("<xs:sequence><xs:choice><xs:any minOccurs='1' maxOccurs='unbounded' processContents='skip'/>
        <xs:element name='y'/></xs:choice><xs:element name='x' type='xs:int'/></xs:sequence>"),
        &[("<x/><x>1</x>", true), ("<a/><b/><x>2</x>", true), ("<x>2</x>", false), ("<y/><x>1</x>", true)]);
}

/// A run of two wildcard matches can satisfy two choice repetitions, even
/// when both children would also fit within one repetition.
#[test]
fn nested_choice_can_split_a_wildcard_run_before_yielding() {
    check(
        &root(
            "<xs:sequence><xs:choice minOccurs='2' maxOccurs='2'>
            <xs:any maxOccurs='unbounded' processContents='skip'/>
            </xs:choice><xs:element name='x' type='xs:int'/></xs:sequence>",
        ),
        &[
            ("<a/><b/><x>3</x>", true),
            ("<a/><x>1</x>", false),
            ("<a/><x/><x>3</x>", true),
        ],
    );
}

fn repeated_pair(pair: &str) {
    check(&root(&format!("<xs:sequence>{pair}</xs:sequence>")), &[]);
    for range in ["minOccurs='2' maxOccurs='2'", "maxOccurs='unbounded'"] {
        let declarations = root(&format!("<xs:sequence {range}>{pair}</xs:sequence>"));
        let error = XsdValidator::from_schema(&parse(&schema(&declarations)).unwrap())
            .err()
            .expect("ambiguous repetition");
        assert!(error.to_string().contains("Competing"), "{error}");
    }
}

#[test]
fn repeat_boundary_competition() {
    repeated_pair("<xs:element name='a'/><xs:element name='a' minOccurs='0'/>");
}

#[test]
fn repeat_boundary_wildcards() {
    repeated_pair("<xs:any namespace='urn:a'/><xs:any namespace='urn:a' minOccurs='0'/>");
}

/// §3.8.6.4. After x the choice may start or the enclosing sequence may
/// finish, even when the choice has a fixed positive occurrence count.
#[test]
fn nullable_choice_competes_across_sequence_boundaries() {
    let a = "<xs:element name='a'/>";
    for (inner, outer, declarations, diagnostic) in [
        (a, a, "", "Competing particles for element 'a'"),
        (
            "<xs:element ref='h'/>",
            "<xs:element ref='a'/>",
            "<xs:element name='h'/><xs:element name='a' substitutionGroup='h'/>",
            "Competing particles for element 'a'",
        ),
        (
            "<xs:any/>",
            "<xs:any namespace='##local'/>",
            "",
            "Competing wildcard particles",
        ),
    ] {
        for choice in [
            format!("<xs:choice>{inner}<xs:sequence/></xs:choice>"),
            format!("<xs:choice minOccurs='2' maxOccurs='2'><xs:element name='b' minOccurs='0'/>{inner}</xs:choice>"),
        ] {
            let group = format!("<xs:sequence><xs:element name='x'/>{choice}</xs:sequence>");
            for model in [
                format!("<xs:sequence>{group}{outer}</xs:sequence>"),
                format!("<xs:sequence maxOccurs='unbounded'>{outer}{group}</xs:sequence>"),
            ] {
                let source = schema(&format!("{declarations}{}", root(&model)));
                let error = XsdValidator::from_schema(&parse(&source).unwrap())
                    .err().unwrap_or_else(|| panic!("accepted ambiguous model {source}"));
                assert!(error.to_string().contains(diagnostic), "{source} {error}");
            }
        }
    }
}

#[test]
fn nullable_choice_only_exposes_reachable_competitors() {
    let model = |branch: &str, other: &str, suffix: &str| {
        root(&format!(
            "<xs:sequence><xs:sequence><xs:element name='x'/>
            <xs:choice>{branch}{other}</xs:choice>{suffix}
            </xs:sequence><xs:element name='a'/></xs:sequence>"
        ))
    };
    let a = "<xs:element name='a'/>";
    let empty = "<xs:sequence/>";
    check(
        &model(a, "<xs:element name='b' minOccurs='0' maxOccurs='0'/>", ""),
        &[("<x/><a/><a/>", true), ("<x/><a/>", false)],
    );
    check(
        &model(a, empty, "<xs:element name='b'/>"),
        &[
            ("<x/><b/><a/>", true),
            ("<x/><a/><b/><a/>", true),
            ("<x/><a/>", false),
        ],
    );
    check(
        &model(
            "<xs:sequence><xs:element name='b'/><xs:element name='a'/></xs:sequence>",
            empty,
            "",
        ),
        &[("<x/><a/>", true), ("<x/><b/><a/><a/>", true)],
    );
    check(
        &model("<xs:any processContents='skip'/>", empty, ""),
        &[("<x/><a/>", true), ("<x/><b/><a/>", true)],
    );
}

#[test]
fn repeated_sequence_can_split_run() {
    for kind in ["choice", "sequence"] {
        for (min, max) in [(1, 2), (2, 3), (2, 2)] {
            let body = root(&format!(
                "<xs:{kind} minOccurs='2' maxOccurs='2'>
                <xs:element name='x' minOccurs='{min}' maxOccurs='{max}'/></xs:{kind}>"
            ));
            for n in 0..=2 * max + 1 {
                check(
                    &body,
                    &[(&"<x/>".repeat(n), (2 * min..=2 * max).contains(&n))],
                );
            }
        }
    }
}

#[test]
fn repeated_choice_with_single_use_wrapper() {
    let body = root(
        "<xs:choice minOccurs='2' maxOccurs='2'><xs:sequence>
        <xs:element name='x' maxOccurs='2'/></xs:sequence><xs:element name='y'/></xs:choice>",
    );
    check(
        &body,
        &[
            ("<x/>", false),
            ("<x/><x/>", true),
            ("<x/><x/><y/>", true),
            ("<x/><y/><x/>", false),
        ],
    );
}

#[test]
fn same_name_requires_consistent_type_tables() {
    let x = "<xs:element name='x' type='xs:anyType'/>";
    let y = "<xs:element name='x' type='xs:anyType'>
        <xs:alternative test='true()' type='xs:int'/></xs:element>";
    for item in [x, y] {
        check(
            &root(&format!("<xs:sequence>{item}{item}</xs:sequence>")),
            &[("<x>1</x><x>2</x>", true)],
        );
    }
    for other in [
        x.to_owned(),
        y.replace("true()", "false()"),
        y.replace("xs:int", "xs:string"),
    ] {
        reject(&root(&format!("<xs:sequence>{other}{y}</xs:sequence>")));
    }

    // The same XPath text can select different attributes. An explicit
    // default equal to the declared type preserves the implicit default.
    let implicit = y.replace("test='true()'", "xmlns:p='urn:a' test='@p:flag'");
    let explicit = implicit.replace(
        "</xs:element>",
        "<xs:alternative type='xs:anyType'/></xs:element>",
    );
    let pair = |second: &str| root(&format!("<xs:sequence>{implicit}{second}</xs:sequence>"));
    check(&pair(&explicit), &[("<x/><x/>", true)]);
    reject(&pair(&explicit.replace("urn:a", "urn:b")));
    reject(&pair(&explicit.replace(
        "<xs:alternative type='xs:anyType'",
        "<xs:alternative type='xs:string'",
    )));
}

#[test]
fn repeat_boundaries_in_named_groups_preserve_explicit_precedence() {
    let body = "<xs:group name='G'><xs:sequence><xs:element name='x' type='xs:int'/>
        <xs:any minOccurs='0' processContents='skip'/></xs:sequence></xs:group>
        <xs:element name='r'><xs:complexType><xs:group ref='G' minOccurs='2' maxOccurs='2'/>
        </xs:complexType></xs:element>";
    check(
        body,
        &[
            ("<x>1</x><x>2</x>", true),
            ("<x>1</x><x>bad</x><x>2</x>", false),
        ],
    );
    reject(&body.replace(
        "<xs:any minOccurs='0' processContents='skip'/>",
        "<xs:element name='x' type='xs:int' minOccurs='0'/>",
    ));
}

#[test]
fn repeated_sequences_split_single_runs_with_an_optional_suffix() {
    let body = root(
        "<xs:sequence minOccurs='2' maxOccurs='2'>
        <xs:element name='x' minOccurs='2' maxOccurs='3'/>
        <xs:element name='y' minOccurs='0'/></xs:sequence>",
    );
    check(
        &body,
        &[
            ("<x/><x/><x/>", false),
            ("<x/><x/><x/><x/>", true),
            ("<x/><x/><x/><x/><y/>", true),
            ("<x/><y/><x/><x/><x/>", false),
        ],
    );
}

#[test]
fn repeated_wildcards_split_before_optional_or_enclosing_elements() {
    let model = root(
        "<xs:sequence><xs:sequence minOccurs='2' maxOccurs='2'>
        <xs:any minOccurs='2' maxOccurs='3' processContents='skip'/>
        <xs:element name='y' minOccurs='0' type='xs:int'/></xs:sequence>
        <xs:element name='end'/></xs:sequence>",
    );
    check(
        &model,
        &[
            ("<a/><b/><c/><d/><end/>", true),
            ("<a/><b/><c/><d/><y>2</y><end/>", true),
            ("<a/><b/><c/><d/><y>bad</y><end/>", false),
            ("<a/><b/><c/><end/>", false),
        ],
    );
}

/// §3.4.2.3.3(2.1) examines literal children. A non-disabled group
/// reference supplies a particle even when its model has no members.
/// Joining all to a sequence would violate §3.8.6.2.
#[test]
fn empty_group_reference_preserves_its_compositor_and_bounds() {
    for min in [0, 1] {
        let base=format!("<xs:complexType name='B'><xs:all minOccurs='{min}'><xs:element name='a'/></xs:all></xs:complexType>
        <xs:group name='S'><xs:sequence/></xs:group><xs:group name='A'><xs:all/></xs:group>");
        let extend = |body: &str| {
            format!("{base}{}", root(&format!("<xs:complexContent><xs:extension base='B'>{body}</xs:extension></xs:complexContent>")))
        };
        let cases = [("", min == 0), ("<a/>", true), ("<a/><a/>", false)];
        check(&extend("<xs:sequence/>"), &cases);
        check(
            &extend("<xs:group ref='S' minOccurs='0' maxOccurs='0'/>"),
            &cases,
        );
        reject(&extend("<xs:group ref='S'/>"));
        check(
            &extend(&format!("<xs:group ref='A' minOccurs='{min}'/>")),
            &cases,
        );
        reject(&extend(&format!(
            "<xs:group ref='A' minOccurs='{}'/>",
            1 - min
        )));
    }
}
