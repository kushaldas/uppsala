//! XSD 1.1 Part 1 §3.13 tests on the governing complex type.

use uppsala::{parse, XsdValidator};

fn check(schema: &str, cases: &[(&str, bool)]) {
    let v = XsdValidator::from_schema(&parse(schema).unwrap()).unwrap();
    for &(xml, valid) in cases {
        let doc = parse(xml).unwrap();
        let errors = v.validate(&doc);
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
        if !valid {
            assert!(
                errors.iter().any(|e| e.message.contains("Assertion")),
                "{xml} {errors:?}"
            );
        }
    }
}

#[test]
fn assertions_apply_after_defaults_even_when_nilled() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="range" nillable="true"><xs:complexType>
            <xs:attribute name="min" type="xs:int" use="required"/>
            <xs:attribute name="max" type="xs:int" default="10"/>
            <xs:assert test="@min &lt;= @max"/>
          </xs:complexType></xs:element>
        </xs:schema>"#,
        &[
            ("<range min='9'/>", true),
            ("<range min='11'/>", false),
            ("<range min='11' max='12'/>", true),
            (
                "<range min='11' xmlns:i='http://www.w3.org/2001/XMLSchema-instance' i:nil='1'/>",
                false,
            ),
        ],
    );
}

#[test]
fn restriction_and_extension_keep_base_assertions() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="Base">
            <xs:attribute name="n" type="xs:int"/>
            <xs:assert test="@n &gt; 0"/>
          </xs:complexType>
          <xs:complexType name="More"><xs:complexContent>
            <xs:extension base="Base"><xs:assert test="@n &lt; 10"/></xs:extension>
          </xs:complexContent></xs:complexType>
          <xs:complexType name="Less"><xs:complexContent>
            <xs:restriction base="More">
              <xs:attribute name="n" type="xs:int"/>
              <xs:assert test="@n != 5"/>
            </xs:restriction>
          </xs:complexContent></xs:complexType>
          <xs:element name="v" type="Less"/>
        </xs:schema>"#,
        &[
            ("<v n='1'/>", true),
            ("<v n='0'/>", false),
            ("<v n='5'/>", false),
            ("<v n='10'/>", false),
        ],
    );
}

#[test]
fn assertion_namespace_bindings_come_from_the_schema() {
    check(
        r###"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
            targetNamespace="urn:t" elementFormDefault="qualified"
            xpathDefaultNamespace="##targetNamespace">
          <xs:element name="r"><xs:complexType>
            <xs:sequence><xs:element name="item" maxOccurs="unbounded"/></xs:sequence>
            <xs:attribute name="size" type="xs:int"/>
            <xs:assert test="count(item) = @size"/>
            <xs:assert xmlns:p="urn:t" test="exists(p:item)"/>
            <xs:assert xpathDefaultNamespace="##local" test="empty(item)"/>
          </xs:complexType></xs:element>
        </xs:schema>"###,
        &[
            (
                "<r xmlns='urn:t' xmlns:p='urn:wrong' size='2'><item/><item/></r>",
                true,
            ),
            ("<r xmlns='urn:t' size='1'><item/><item/></r>", false),
        ],
    );
}

#[test]
fn assertion_context_excludes_ancestors_siblings_comments_and_processing_instructions() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="r"><xs:complexType><xs:sequence>
            <xs:element name="v" maxOccurs="unbounded"><xs:complexType>
              <xs:attribute name="ok"/>
              <xs:assert test="@ok and not(..) and not(following-sibling::*) and not(node())"/>
            </xs:complexType></xs:element>
          </xs:sequence></xs:complexType></xs:element>
        </xs:schema>"#,
        &[
            (
                "<r><v ok='1'><?pi data?><!--text--></v><v ok='2'/></r>",
                true,
            ),
            ("<r><v ok='1'/><v/></r>", false),
        ],
    );
}

#[test]
fn unsupported_or_invalid_assertions_are_schema_errors() {
    for test in [
        "true() or missing:child",
        "true() or unknown()",
        "$value gt 4",
        "$other",
        "count(",
        "true(1)",
        "doc('secret')",
        "1 div 0",
        "empty(1 | 2)",
        "name(42)",
    ] {
        let schema = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:complexType name="T"><xs:assert test="{test}"/></xs:complexType>
        </xs:schema>"#
        );
        let err = XsdValidator::from_schema(&parse(&schema).unwrap())
            .err()
            .expect(test);
        assert!(err.to_string().contains("xs:assert"), "{test} {err}");
    }
}

#[test]
fn simple_content_assertions_see_the_supplied_default() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="v" default="8"><xs:complexType>
            <xs:simpleContent><xs:extension base="xs:int">
              <xs:assert test="number(.) &gt; 5"/>
            </xs:extension></xs:simpleContent>
          </xs:complexType></xs:element>
        </xs:schema>"#,
        &[("<v/>", true), ("<v>9</v>", true), ("<v>1</v>", false)],
    );
}

/// Part 1 §3.13.4.1 includes assessed descendant defaults in the assertion
/// context. The source DOM must remain unchanged, including across workers.
#[test]
fn parent_assertion_sees_descendant_defaults_and_explicit_overrides() {
    let source = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:attribute name="status" default="ready"/>
      <xs:element name="root"><xs:complexType><xs:sequence>
        <xs:element name="child" maxOccurs="unbounded"><xs:complexType>
          <xs:sequence><xs:element name="value" type="xs:int" default="7"/></xs:sequence>
          <xs:attribute ref="status"/>
        </xs:complexType></xs:element>
      </xs:sequence>
      <xs:assert test="count(child[@status = 'ready']) = count(child)"/>
      <xs:assert test="count(child[value = 7]) = count(child)"/>
      </xs:complexType></xs:element>
    </xs:schema>"#;
    let v = XsdValidator::from_schema(&parse(source).unwrap()).unwrap();
    let xml = format!("<root>{}</root>", "<child><value/></child>".repeat(128));
    let doc = parse(&xml).unwrap();
    let errors = v.validate(&doc);
    assert!(errors.is_empty(), "{errors:?}");
    let child = doc.first_child(doc.document_element().unwrap()).unwrap();
    assert_eq!(doc.get_attribute(child, "status"), None);
    assert!(doc.text_content_deep(child).is_empty());
    check(
        source,
        &[
            (
                "<root><child status='waiting'><value/></child></root>",
                false,
            ),
            ("<root><child><value>8</value></child></root>", false),
        ],
    );
}

/// Atomization changes equality, but string() must retain the lexical form.
#[test]
fn assertions_compare_assessed_attribute_and_descendant_values() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType>
        <xs:sequence><xs:element name="x" type="xs:int"/></xs:sequence>
        <xs:attribute name="a" type="xs:int"/>
        <xs:attribute name="b" type="xs:int" default="1"/>
        <xs:assert test="@a = @b and not(@a != @b) and x = @a and string(@a) = '01'"/>
      </xs:complexType></xs:element></xs:schema>"#,
        &[
            ("<r a='01' b='1'><x>+1</x></r>", true),
            ("<r a='01'><x>1</x></r>", true),
            ("<r a='01' b='2'><x>1</x></r>", false),
            ("<r a='1'><x>1</x></r>", false),
        ],
    );
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType>
        <xs:attribute name="a" type="xs:string"/><xs:attribute name="b" type="xs:string"/>
        <xs:assert test="@a = @b"/>
      </xs:complexType></xs:element></xs:schema>"#,
        &[("<r a='01' b='1'/>", false), ("<r a='01' b='01'/>", true)],
    );
}

#[test]
fn assertion_context_element_uses_its_assessed_simple_content() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="r"><xs:complexType><xs:simpleContent><xs:extension base="xs:decimal">
        <xs:attribute name="n" type="xs:int" default="1"/>
        <xs:assert test=". = @n"/>
      </xs:extension></xs:simpleContent></xs:complexType></xs:element>
    </xs:schema>"#,
        &[("<r>01.0</r>", true), ("<r n='2'>1.00</r>", false)],
    );
}

/// Skipped subtrees still contribute their full string value to XPath.
#[test]
fn assertions_read_deep_skipped_descendants_in_order() {
    use uppsala::{Document, QName};
    let schema = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:element name='r'><xs:complexType>
          <xs:sequence><xs:any processContents='skip' maxOccurs='unbounded'/></xs:sequence>
          <xs:assert test=\"string(x) = 'abc' and string(.) = 'abcd'\"/>
        </xs:complexType></xs:element></xs:schema>",
    )
    .unwrap();
    let v = XsdValidator::from_schema(&schema).unwrap();
    // Build bottom-up to keep the cost of checking for ancestor cycles linear.
    let mut doc = Document::new();
    let mut nested = doc.create_cdata("b");
    for _ in 0..8192 {
        let parent = doc.create_element(QName::local("n"));
        doc.append_child(parent, nested);
        nested = parent;
    }
    let root = doc.create_element(QName::local("r"));
    doc.append_child(doc.root(), root);
    let x = doc.create_element(QName::local("x"));
    doc.append_child(root, x);
    let a = doc.create_text("a");
    let c = doc.create_text("c");
    for child in [a, nested, c] {
        doc.append_child(x, child);
    }
    let y = doc.create_element(QName::local("y"));
    doc.append_child(root, y);
    let d = doc.create_text("d");
    doc.append_child(y, d);
    // Give the traversal a fixed stack budget independent of the test runner.
    let errors = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || v.validate(&doc))
        .unwrap()
        .join()
        .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn assertions_promote_numeric_pairs_without_rounding_decimal_pairs() {
    for (a, b, left, right, equal) in [
        ("int", "double", "1", "1.0", true),
        ("float", "decimal", "16777216", "16777217", true),
        ("double", "float", "16777217", "16777216", false),
        ("float", "double", "0.1", "0.1", false),
        ("float", "double", "INF", "INF", true),
        ("double", "double", "NaN", "NaN", false),
        (
            "decimal",
            "integer",
            "9007199254740993",
            "9007199254740992",
            false,
        ),
    ] {
        let schema = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
          <xs:element name='r'><xs:complexType>
            <xs:attribute name='a' type='xs:{a}'/><xs:attribute name='b' type='xs:{b}'/>
            <xs:assert test='@a = @b and not(@b != @a)'/>
          </xs:complexType></xs:element></xs:schema>"
        );
        let xml = format!("<r a='{left}' b='{right}'/>");
        check(&schema, &[(&xml, equal)]);
        check(
            &schema.replace("@a = @b and not(@b != @a)", "@a != @b and not(@b = @a)"),
            &[(&xml, !equal)],
        );
    }
}

#[test]
fn review_r19_list_comparisons_atomize_both_operands() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:simpleType name="L"><xs:list itemType="xs:int"/></xs:simpleType>
        <xs:element name="r"><xs:complexType>
        <xs:attribute name="a" type="L"/><xs:attribute name="b" type="L"/>
        <xs:assert test="@a > @b and @b &lt; @a and @a >= 10 and 10 &lt;= @a and @a = 1 and 1 != @a"/>
        </xs:complexType></xs:element></xs:schema>"#,
        &[
            ("<r a='01 10' b='12 2'/>", true),
            ("<r a='' b='2'/>", false),
            ("<r a='01 10' b='10'/>", false),
        ],
    );
}

#[test]
fn review_r19_incomparable_ordering_survives_negation() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="r"><xs:complexType>
        <xs:attribute name="a" type="xs:string"/><xs:attribute name="b" type="xs:int"/>
        <xs:assert test="not(@a > @b)"/>
        </xs:complexType></xs:element></xs:schema>"#,
        &[("<r a='1' b='2'/>", false), ("<r b='2'/>", true)],
    );
}

#[test]
fn review_r19_list_against_untyped_text() {
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:simpleType name="L"><xs:list itemType="xs:int"/></xs:simpleType>
        <xs:element name="r"><xs:complexType mixed="true">
        <xs:attribute name="a" type="L"/>
        <xs:assert test="@a > text() and text() &lt; @a"/>
        </xs:complexType></xs:element></xs:schema>"#,
        &[("<r a='0 10'>2</r>", true), ("<r a='0 10'>10</r>", false)],
    );
}

fn expression_schema(content: &str, test: &str) -> String {
    format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:element name="r"><xs:complexType>{content}<xs:assert test="{test}"/>
        </xs:complexType></xs:element></xs:schema>"#
    )
}

fn assertion_error(content: &str, test: &str, xml: &str, diagnostic: &str) {
    let schema = expression_schema(content, test);
    let validator = XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap();
    let errors = validator.validate(&parse(xml).unwrap());
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("Assertion") && e.message.contains(diagnostic)),
        "{test} {errors:?}"
    );
}

#[test]
fn xsd_exact_literals_and_decimal_results() {
    let attr = "<xs:attribute name='n' type='xs:integer'/>";
    check(
        &expression_schema(attr, "@n = 9007199254740993"),
        &[
            ("<r n='9007199254740992'/>", false),
            ("<r n='9007199254740993'/>", true),
        ],
    );
    check(
        &expression_schema(attr, "9007199254740993 != @n and @n + 1 = 9007199254740993"),
        &[("<r n='9007199254740992'/>", true)],
    );
    check(&expression_schema("", "1 != 1.0000000000000001 and 0.1 + .2 = .3 and -1.25 * .02 = -.025 and 0.3 - .1 = .2 and round(-1.5) = -1 and floor(9007199254740993.9) = 9007199254740993 and ceiling(-1.1) = -1"),
        &[("<r/>",true)]);
    for (ty, value, literal) in [
        ("float", "16777216", "16777217"),
        ("double", "9007199254740992", "9007199254740993"),
    ] {
        check(
            &expression_schema(&attr.replace("integer", ty), &format!("@n = {literal}")),
            &[(&format!("<r n='{value}'/>"), true)],
        );
    }
}

#[test]
fn xsd_numeric_operands_and_predicates() {
    let child = "<xs:sequence><xs:element name='n' type='xs:double' maxOccurs='2'/></xs:sequence>";
    check(&expression_schema(child, "n + 1 = 101 and n - 1 = 99 and n * 2 = 200 and -n = -100 and sum(n) = 100 and number(n) = 100 and exists(n[. + 1 = 101]) and empty(n[1.0000000000000001])"),
        &[("<r><n>1E2</n></r>",true),("<r><n>99</n></r>",false)]);
    assertion_error(
        child,
        "not(n + 1 = 4)",
        "<r><n>1</n><n>2</n></r>",
        "XPTY0004",
    );
    let list = "<xs:attribute name='n'><xs:simpleType><xs:list itemType='xs:int'/></xs:simpleType></xs:attribute>";
    check(
        &expression_schema(list, "sum(@n) = 3"),
        &[("<r n='1 2'/>", true), ("<r n=''/>", false)],
    );
    for expr in ["@n + 1 = 2", "number(@n) = 1", "round(@n) = 1"] {
        assertion_error(list, expr, "<r n='1 2'/>", "XPTY0004");
    }
    assertion_error(
        "<xs:attribute name='n' type='xs:string'/>",
        "@n + 1 = 2",
        "<r n='1'/>",
        "XPTY0004",
    );
}

#[test]
fn xsd_scalar_strings_and_alternatives() {
    check(
        &expression_schema(
            "",
            "'a' &lt; 'b' and '10' &lt; '2' and 'b' >= 'a' and not('ä' &lt; 'z')",
        ),
        &[("<r/>", true)],
    );
    assertion_error("", "not('1' != 1)", "<r/>", "XPTY0004");
    check(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"><xs:element name="r">
        <xs:alternative test="'a' &lt; 'b' and 9007199254740993 != 9007199254740992" type="xs:string"/>
        <xs:alternative type="xs:int"/></xs:element></xs:schema>"#,
        &[("<r>word</r>", true)],
    );
}

#[test]
fn xsd_atomization_is_lazy_and_distinguishes_content_kinds() {
    let model = "<xs:sequence><xs:element name='child' nillable='true'><xs:complexType>
        <xs:sequence><xs:element name='leaf' type='xs:string'/></xs:sequence>
        </xs:complexType></xs:element></xs:sequence>";
    let xml = "<r><child><leaf>ok</leaf></child></r>";
    for expr in [
        "child = 'ok'",
        "not(child = 'no')",
        "child = child",
        "child + 1 = 3",
        "number(child) = 3",
        "sum(child) = 3",
    ] {
        assertion_error(model, expr, xml, "FOTY0012");
    }
    check(
        &expression_schema(
            model,
            "exists(child) and string(child) = 'ok' and (true() or child = 'ok')",
        ),
        &[(xml, true)],
    );
    check(
        &expression_schema(
            &model.replace("<xs:complexType>", "<xs:complexType mixed='true'>"),
            "child = 'ok'",
        ),
        &[(xml, true)],
    );
    check(
        &expression_schema(model, "not(child = '') and string(child) = ''"),
        &[(
            "<r><child xmlns:i='http://www.w3.org/2001/XMLSchema-instance' i:nil='true'/></r>",
            true,
        )],
    );
    check(
        &expression_schema(
            "<xs:sequence><xs:element name='child'><xs:complexType/></xs:element></xs:sequence>",
            "not(child = '') and string(child) = ''",
        ),
        &[("<r><child/></r>", true)],
    );
}

#[test]
fn xsd_decimal_work_shares_the_expression_budget() {
    let literal = "9".repeat(300);
    let product = format!("{literal} * {literal} > 0");
    check(&expression_schema("", &product), &[("<r/>", true)]);
    assertion_error("", &format!("{product} and {product}"), "<r/>", "budget");
    check(
        &expression_schema("", &format!("{product} or {product}")),
        &[("<r/>", true)],
    );
}

#[test]
fn xsd_arithmetic_matches_scaled_integers() {
    fn scaled(value: i64, places: u32) -> String {
        let d = 10i64.pow(places);
        let sign = if value < 0 { "-" } else { "" };
        format!(
            "{sign}{}.{:0width$}",
            value.abs() / d,
            value.abs() % d,
            width = places as usize
        )
    }
    for a in [-1234, -10, -1, 0, 7, 100, 9999] {
        for b in [-999, -5, 0, 1, 10, 1234] {
            let (x, y) = (scaled(a, 2), scaled(b, 1));
            let test = format!(
                "{x} + {y} = {} and {x} - {y} = {} and {x} * {y} = {}",
                scaled(a + b * 10, 2),
                scaled(a - b * 10, 2),
                scaled(a * b, 3)
            );
            check(&expression_schema("", &test), &[("<r/>", true)]);
        }
    }
}
