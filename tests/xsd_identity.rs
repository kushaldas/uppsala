//! XSD 1.1 Structures §3.11.4 and §§3.11.6.2–3.
//! XPath unions select distinct nodes, then each field contributes at
//! most one actual value to its row's key-sequence.

use uppsala::{parse, XsdValidator};

fn schema(body: &str) -> XsdValidator {
    let source =
        format!(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">{body}</xs:schema>"#);
    XsdValidator::from_schema(&parse(&source).unwrap()).unwrap()
}

fn check(validator: &XsdValidator, source: &str, expected: Option<&str>) {
    let errors = validator.validate(&parse(source).unwrap());
    let ok = match expected {
        Some(fragment) => errors.iter().any(|e| e.message.contains(fragment)),
        None => errors.is_empty(),
    };
    assert!(ok, "expected {expected:?} for {source}, got {errors:?}");
}

#[test]
fn self_selector_and_attribute_union_count_distinct_nodes() {
    let validator = schema(
        r#"
      <xs:element name="root">
        <xs:complexType>
          <xs:attribute name="a" type="xs:string"/>
          <xs:attribute name="b" type="xs:string"/>
        </xs:complexType>
        <xs:key name="key">
          <xs:selector xpath=". | ./."/>
          <xs:field xpath="@a | @b | ./attribute::b"/>
        </xs:key>
      </xs:element>"#,
    );
    check(&validator, r#"<root b=""/>"#, None);
    check(&validator, "<root/>", Some("field value missing"));
    check(
        &validator,
        r#"<root a="x" b="x"/>"#,
        Some("must select at most one"),
    );
}

#[test]
fn nested_attribute_and_descendant_paths_contribute_to_keyref() {
    let validator = schema(
        r#"
      <xs:element name="root">
        <xs:complexType>
          <xs:sequence>
            <xs:element name="item" type="xs:string"/>
            <xs:element name="ref">
              <xs:complexType>
                <xs:sequence>
                  <xs:element name="link">
                    <xs:complexType><xs:attribute name="id" type="xs:string"/></xs:complexType>
                  </xs:element>
                </xs:sequence>
                <xs:attribute name="id" type="xs:string"/>
              </xs:complexType>
            </xs:element>
          </xs:sequence>
        </xs:complexType>
        <xs:key name="k">
          <xs:selector xpath="child::item/."/>
          <xs:field xpath="."/>
        </xs:key>
        <xs:keyref name="r" refer="k">
          <xs:selector xpath="ref"/>
          <xs:field xpath="link/@* | . // @ id"/>
        </xs:keyref>
      </xs:element>"#,
    );
    check(
        &validator,
        r#"<root><item/><ref><link id=""/></ref></root>"#,
        None,
    );
    check(
        &validator,
        r#"<root><item>x</item><ref><link/></ref></root>"#,
        None,
    );
    check(
        &validator,
        r#"<root><item>x</item><ref><link id="y"/></ref></root>"#,
        Some("no matching key value"),
    );
    check(
        &validator,
        r#"<root><item>x</item><ref id="x"><link id="x"/></ref></root>"#,
        Some("must select at most one"),
    );
}

#[test]
fn nilled_children_have_no_actual_value_for_unique() {
    let validator = schema(
        r#"
      <xs:element name="root">
        <xs:complexType>
          <xs:sequence>
            <xs:element name="row" maxOccurs="unbounded">
              <xs:complexType>
                <xs:sequence>
                  <xs:element name="value" type="xs:string" nillable="true"/>
                </xs:sequence>
              </xs:complexType>
            </xs:element>
          </xs:sequence>
        </xs:complexType>
        <xs:unique name="u">
          <xs:selector xpath="row"/>
          <xs:field xpath="value | .//value"/>
        </xs:unique>
      </xs:element>"#,
    );
    check(
        &validator,
        r#"<root xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
        <row><value xsi:nil=" 1 "/></row><row><value xsi:nil="true"/></row><row><value/></row>
      </root>"#,
        None,
    );
    check(
        &validator,
        "<root><row><value/></row><row><value/></row></root>",
        Some("duplicate value"),
    );
}

#[test]
fn xpath_default_namespace_and_prefix_wildcards() {
    let source = r###"
      <xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:items"
                 elementFormDefault="qualified" xpathDefaultNamespace="##targetNamespace">
        <xs:element name="root">
          <xs:complexType>
            <xs:sequence>
              <xs:element name="row" maxOccurs="unbounded">
                <xs:complexType>
                  <xs:sequence>
                    <xs:element name="value" type="xs:string"/>
                  </xs:sequence>
                  <xs:attribute name="id" type="xs:string"/>
                </xs:complexType>
              </xs:element>
            </xs:sequence>
          </xs:complexType>
          <xs:key name="k">
            <xs:selector xpath="row"/>
            <xs:field xpath="@id"/>
            <xs:field xmlns:f="urn:items" xpath="f:*"/>
          </xs:key>
        </xs:element>
      </xs:schema>"###;
    let validator = XsdValidator::from_schema(&parse(source).unwrap()).unwrap();
    check(
        &validator,
        r#"<root xmlns="urn:items"><row id="a"><value>x</value></row></root>"#,
        None,
    );
    check(
        &validator,
        r#"<root xmlns="urn:items"><row id="a"><value>x</value></row><row id="a"><value>x</value></row></root>"#,
        Some("duplicate value"),
    );
}

#[test]
fn string_keys_preserve_whitespace_and_numeric_spelling() {
    let v = schema(
        r#"
      <xs:element name="root">
        <xs:complexType><xs:sequence>
          <xs:element name="item" type="xs:string" maxOccurs="unbounded" default="same"/>
        </xs:sequence></xs:complexType>
        <xs:key name="k"><xs:selector xpath="item"/><xs:field xpath="."/></xs:key>
      </xs:element>"#,
    );
    check(
        &v,
        "<root><item>1</item><item>01</item><item> 1 </item></root>",
        None,
    );
    check(
        &v,
        "<root><item/><item>same</item></root>",
        Some("duplicate value"),
    );
}

#[test]
fn key_fields_must_have_simple_non_nillable_types() {
    for (ty, message) in [
        (
            r#"<xs:element name="item" nillable="true" type="xs:string"/>"#,
            "nillable element",
        ),
        (
            r#"<xs:element name="item"><xs:complexType/></xs:element>"#,
            "simple value",
        ),
    ] {
        let v = schema(&format!(
            r#"
          <xs:element name="root">
            <xs:complexType><xs:sequence>{ty}</xs:sequence></xs:complexType>
            <xs:key name="k"><xs:selector xpath="item"/><xs:field xpath="."/></xs:key>
          </xs:element>"#
        ));
        check(&v, "<root><item/></root>", Some(message));
    }
}

#[test]
fn keyrefs_see_only_unambiguous_descendant_entries() {
    let v = schema(
        r#"
      <xs:element name="root">
        <xs:complexType><xs:sequence>
          <xs:element name="item" maxOccurs="unbounded">
            <xs:complexType><xs:attribute name="id" type="xs:decimal" default="1.00"/></xs:complexType>
            <xs:key name="k"><xs:selector xpath="."/><xs:field xpath="@id"/></xs:key>
          </xs:element>
          <xs:element name="ref" type="xs:int"/>
        </xs:sequence></xs:complexType>
        <xs:keyref name="r" refer="k"><xs:selector xpath="ref"/><xs:field xpath="."/></xs:keyref>
      </xs:element>"#,
    );
    check(&v, "<root><item/><ref>1</ref></root>", None);
    check(
        &v,
        "<root><item/><ref>2</ref></root>",
        Some("no matching key value"),
    );
    let items = (2..150)
        .map(|id| format!(r#"<item id="{id}"/>"#))
        .collect::<String>();
    check(
        &v,
        &format!("<root><item/>{items}<ref>1</ref></root>"),
        None,
    );
    check(
        &v,
        &format!("<root><item/>{items}<item/><ref>1</ref></root>"),
        Some("no matching key value"),
    );
}

#[test]
fn invalid_constraint_expressions_fail_during_schema_construction() {
    for (selector, field) in [
        ("@attr", "."),
        ("p:item", "."),
        ("item", "@id/name"),
        ("item", "a||b"),
        ("item", "child::"),
    ] {
        let source = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="root">
            <xs:unique name="u"><xs:selector xpath="{selector}"/><xs:field xpath="{field}"/></xs:unique>
          </xs:element>
        </xs:schema>"#
        );
        assert!(
            XsdValidator::from_schema(&parse(&source).unwrap()).is_err(),
            "{source}"
        );
    }
}

#[test]
fn duration_keys_use_exact_calendar_months_and_elapsed_seconds() {
    let v = schema("<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='d' type='xs:duration' maxOccurs='unbounded'/>
        </xs:sequence></xs:complexType><xs:unique name='k'><xs:selector xpath='d'/><xs:field xpath='.'/></xs:unique></xs:element>");
    for (a, b, duplicate) in [
        ("PT60S", "PT1M", true),
        ("P1Y", "P12M", true),
        ("P1M", "P30D", false),
        ("-PT60.500S", "-PT1M0.5S", true),
        ("-PT0S", "P0D", true),
        ("PT1.000000000000000000001S", "PT1S", false),
    ] {
        check(
            &v,
            &format!("<r><d>{a}</d><d>{b}</d></r>"),
            duplicate.then_some("duplicate value"),
        );
    }
}

#[test]
fn temporal_keys_normalize_offsets_and_keep_local_values_distinct() {
    for (ty, a, b, local) in [
        (
            "dateTime",
            "2000-01-01T00:00:00Z",
            "1999-12-31T19:00:00.000-05:00",
            "2000-01-01T00:00:00",
        ),
        ("time", "12:00:00.1Z", "13:00:00.10+01:00", "12:00:00.1"),
        ("date", "2000-01-01+12:00", "1999-12-31-12:00", "2000-01-01"),
    ] {
        let v = schema(&format!("<xs:element name='r'><xs:complexType><xs:sequence>
            <xs:element name='d' type='xs:{ty}' maxOccurs='unbounded'/>
            </xs:sequence></xs:complexType><xs:unique name='k'><xs:selector xpath='d'/><xs:field xpath='.'/></xs:unique></xs:element>"));
        check(
            &v,
            &format!("<r><d>{a}</d><d>{b}</d></r>"),
            Some("duplicate value"),
        );
        check(&v, &format!("<r><d>{a}</d><d>{local}</d></r>"), None);
    }
}

/// XPath promotes these numbers for equality. The identity table must
/// continue to distinguish their primitive value spaces.
#[test]
fn numeric_assertion_promotion_does_not_change_uniqueness_keys() {
    let v = schema("<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='i' type='xs:int'/><xs:element name='d' type='xs:double' maxOccurs='2'/>
        </xs:sequence><xs:assert test='i = d'/></xs:complexType>
        <xs:unique name='k'><xs:selector xpath='i | d'/><xs:field xpath='.'/></xs:unique></xs:element>");
    check(&v, "<r><i>1</i><d>1.0</d></r>", None);
    check(
        &v,
        "<r><i>1</i><d>1.0</d><d>1E0</d></r>",
        Some("duplicate value"),
    );
}

#[test]
fn review_r19_wide_integer_supplied_key_and_adjacent_reference() {
    let a = "170141183460469231731687303715884105728";
    let b = "170141183460469231731687303715884105729";
    let v = schema(&format!("<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='n' type='xs:integer' fixed='{a}'/><xs:element name='ref' type='xs:integer'/>
        </xs:sequence></xs:complexType>
        <xs:key name='k'><xs:selector xpath='n'/><xs:field xpath='.'/></xs:key>
        <xs:keyref name='kr' refer='k'><xs:selector xpath='ref'/><xs:field xpath='.'/></xs:keyref></xs:element>"));
    check(&v, &format!("<r><n/><ref>+0{a}</ref></r>"), None);
    check(
        &v,
        &format!("<r><n>{a}</n><ref>{b}</ref></r>"),
        Some("no matching key value"),
    );
}
