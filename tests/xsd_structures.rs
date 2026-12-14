//! XSD 1.1 Part 1 regressions. Schema errors must be observable even if the
//! affected component is never selected by a particular instance document.

use uppsala::{parse, XsdValidator};

fn build(declarations: &str) -> Result<XsdValidator, uppsala::XmlError> {
    let source = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
        xmlns:p="urn:p">{declarations}</xs:schema>"#
    );
    XsdValidator::from_schema(&parse(&source).unwrap())
}

fn check(declarations: &str, instances: &[(&str, bool)]) {
    let validator = build(declarations).unwrap();
    for (xml, valid) in instances {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), *valid, "{xml} {errors:?}");
    }
}

#[test]
fn reject_conflicting_declarations_and_reserved_names() {
    for decl in [
        "<xs:attribute name='xmlns'/>",
        "<xs:attribute name='a' default='1' fixed='1'/>",
        "<xs:attribute name='a' type='xs:int'><xs:simpleType><xs:restriction base='xs:string'/></xs:simpleType></xs:attribute>",
        "<xs:element name='a' default='1' fixed='1'/>",
        "<xs:element name='a' type='xs:string'><xs:complexType/></xs:element>",
        "<xs:element name='a' nillable='yes'/>",
        "<xs:element name='a' form='qualified'/>",
        "<xs:element name='a' substitutionGroup='b'/><xs:element name='b' substitutionGroup='a'/>",
        "<xs:element name='bad:name'/>",
        "<xs:element name='x'/><xs:element name='x'/>",
        "<xs:attribute name='x'/><xs:attribute name='x'/>",
        "<xs:simpleType name='T'><xs:list itemType='xs:int'/></xs:simpleType><xs:complexType name='T'/>",
        "<xs:complexType name='C'><xs:attribute name='x' ref='x'/></xs:complexType>",
        "<xs:complexType name='C'><xs:attribute name='x' default='1' use='required'/></xs:complexType>",
        "<xs:complexType name='C'><xs:attribute name='x' fixed='1' use='prohibited'/></xs:complexType>",
        "<xs:complexType name='C'><xs:sequence><xs:element ref='a' type='xs:int'/></xs:sequence></xs:complexType>",
        "<xs:complexType name='C'><xs:sequence><xs:element name='a' ref='b'/></xs:sequence></xs:complexType>",
        "<xs:complexType name='C'><xs:sequence><xs:element name='a' targetNamespace='urn:other'/></xs:sequence></xs:complexType>",
        "<xs:complexType name='C' mixed='true'><xs:complexContent mixed='0'><xs:extension base='xs:anyType'/></xs:complexContent></xs:complexType>",
        "<xs:complexType name='C' mixed='1'><xs:simpleContent><xs:extension base='xs:string'/></xs:simpleContent></xs:complexType>",
        "<xs:complexType name='C'><xs:openContent/></xs:complexType>",
        "<xs:complexType name='C'><xs:openContent mode='none'><xs:any/></xs:openContent></xs:complexType>",
        "<xs:complexType name='C'><xs:anyAttribute namespace='##local' notNamespace='urn:a'/></xs:complexType>",
        "<xs:complexType name='C'><xs:anyAttribute processContents='ignore'/></xs:complexType>",
        "<xs:element name='x'><xs:alternative type='xs:int'/><xs:alternative type='xs:string'/></xs:element>",
        "<xs:element name='x'><xs:alternative test='true()'/></xs:element>",
        "<xs:import/>",
    ] {
        assert!(build(decl).is_err(), "{decl}");
    }
    let schema = parse(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
        targetNamespace="http://www.w3.org/2001/XMLSchema-instance">
        <xs:attribute name="custom"/></xs:schema>"#,
    )
    .unwrap();
    assert!(XsdValidator::from_schema(&schema).is_err());
}

#[test]
fn schema_markup_uses_unqualified_attributes_and_separate_symbol_spaces() {
    check(
        r#"
        <xs:annotation><xs:appinfo><xs:element name="x" type="a:"/></xs:appinfo></xs:annotation>
        <xs:attribute name="x" type="xs:string"/>
        <xs:element p:name="other" name="x" p:type="xs:string" type="xs:int" p:fixed="2"/>
        <xs:complexType name="x"/>"#,
        &[("<x>3</x>", true), ("<x>abc</x>", false)],
    );
}

#[test]
fn simple_type_requires_one_derivation_and_valid_facet_values() {
    for body in [
        "", "<xs:list/>", "<xs:union/>", "<xs:restriction/>",
        "<xs:restriction base='xs:string'><xs:simpleType><xs:list itemType='xs:int'/></xs:simpleType></xs:restriction>",
        "<xs:list itemType='xs:int'><xs:simpleType><xs:restriction base='xs:int'/></xs:simpleType></xs:list>",
        "<xs:restriction base='xs:string'><xs:length value='-1'/></xs:restriction>",
        "<xs:restriction base='xs:string'><xs:minLength value='2'/><xs:minLength value='3'/></xs:restriction>",
        "<xs:restriction base='xs:int'><xs:totalDigits value='0'/></xs:restriction>",
        "<xs:restriction base='xs:string'><xs:whiteSpace value='trim'/></xs:restriction>",
    ] {
        assert!(build(&format!("<xs:simpleType name='T'>{body}</xs:simpleType>")).is_err(), "{body}");
    }
    check(
        "<xs:element name='a'><xs:simpleType><xs:restriction base='xs:string'>
        <xs:length value=' 1 '/><xs:enumeration value='a'/><xs:enumeration value='b'/>
        </xs:restriction></xs:simpleType></xs:element>",
        &[("<a>b</a>", true), ("<a>bb</a>", false)],
    );
}

#[test]
fn schema_value_constraints_use_resolved_types_and_bindings() {
    for decl in [
        "<xs:element name='x' type='xs:int' default='bad'/>",
        "<xs:attribute name='x' type='xs:boolean' fixed='2'/>",
        "<xs:element name='x' type='Names' fixed='p:item missing:name'/><xs:simpleType name='Names'><xs:list itemType='xs:QName'/></xs:simpleType>",
        "<xs:complexType name='T'><xs:attribute name='a' default='12'><xs:simpleType><xs:restriction base='xs:int'><xs:maxInclusive value='10'/></xs:restriction></xs:simpleType></xs:attribute></xs:complexType>",
        "<xs:element name='x' default='hi'><xs:complexType/></xs:element>",
        "<xs:element name='x' default='hi'><xs:complexType mixed='1'><xs:sequence><xs:element name='y'/></xs:sequence></xs:complexType></xs:element>",
        "<xs:attribute name='a' fixed='1' type='xs:int'/><xs:complexType name='C'><xs:attribute ref='a' fixed='2'/></xs:complexType>",
    ] {
        assert!(build(decl).is_err(), "{decl}");
    }
}

#[test]
fn default_supplies_only_empty_non_nilled_elements() {
    check("<xs:element name='x' type='xs:integer' nillable='true' default='300'/>
        <xs:element name='y' type='xs:QName' default='p:name'/>",
        &[("<x/>", true), ("<x><!--empty--></x>", true), ("<x> </x>", false),
          ("<x>5</x>", true), ("<y/>", true),
          ("<x xmlns:i='http://www.w3.org/2001/XMLSchema-instance' i:nil='true'/>", true),
          ("<x xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:s='http://www.w3.org/2001/XMLSchema' i:type='s:byte'/>", false)]);
    check(
        "<xs:element name='x' fixed='1'><xs:complexType><xs:simpleContent>
        <xs:extension base='xs:int'/></xs:simpleContent></xs:complexType></xs:element>",
        &[("<x/>", true), ("<x>01</x>", true), ("<x>2</x>", false)],
    );
}

#[test]
fn fixed_attribute_uses_and_wildcards_compare_actual_values() {
    check(
        "<xs:attribute name='a' type='xs:int' fixed='1'/>
        <xs:attributeGroup name='G'><xs:attribute ref='a' fixed='01'/></xs:attributeGroup>
        <xs:element name='r'><xs:complexType><xs:attributeGroup ref='G'/>
        <xs:attribute name='q' type='xs:QName' fixed='p:one'/>
        <xs:attribute name='flag' type='xs:boolean' fixed='true'/></xs:complexType></xs:element>
        <xs:element name='w'><xs:complexType><xs:anyAttribute/></xs:complexType></xs:element>",
        &[
            ("<r/>", true),
            ("<r a='+1' flag='1' xmlns:n='urn:p' q='n:one'/>", true),
            ("<r a='2'/>", false),
            ("<r flag='0'/>", false),
            ("<r xmlns:p='urn:q' q='p:one'/>", false),
            ("<w a='1'/>", true),
            ("<w a='2'/>", false),
        ],
    );
}

#[test]
fn wildcard_exclusions_cover_no_namespace_and_explicit_namespaces() {
    check(
        "<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:any notNamespace='##local urn:deny' processContents='skip'/>
        </xs:sequence><xs:anyAttribute notNamespace='urn:deny' processContents='skip'/>
        </xs:complexType></xs:element>",
        &[
            ("<r a='x'><c xmlns='urn:ok'/></r>", true),
            ("<r><c xmlns='urn:deny'/></r>", false),
            ("<r><c/></r>", false),
            (
                "<r xmlns:d='urn:deny' d:a='x'><c xmlns='urn:ok'/></r>",
                false,
            ),
        ],
    );
}

/// The ID owner is the element containing the typed attribute or child.
/// A binding is a set, so two occurrences on one owner still identify one node.
#[test]
fn ids_and_references_are_checked_at_the_validation_root() {
    check(
        "<xs:simpleType name='Key'><xs:restriction base='xs:ID'/></xs:simpleType>
        <xs:element name='id' type='Key'/>
        <xs:element name='r'><xs:complexType><xs:sequence>
         <xs:element name='item' minOccurs='0' maxOccurs='unbounded'><xs:complexType>
          <xs:sequence><xs:element ref='id' minOccurs='0'/></xs:sequence>
          <xs:attribute name='key' type='Key'/>
          <xs:attribute name='refs' type='xs:IDREFS'/>
         </xs:complexType></xs:element>
        </xs:sequence></xs:complexType></xs:element>",
        &[
            ("<id>x</id>", false),
            (
                "<r><item refs='x y'/><item key='x'><id>x</id></item><item><id> y </id></item></r>",
                true,
            ),
            ("<r><item key='x'/><item><id>x</id></item></r>", false),
            ("<r><item refs='x y'/><item key='x'/></r>", false),
            ("<r><item refs='x'/></r>", false),
            ("<r/>", true),
        ],
    );
}

/// XSD 1.1 Part 1 §§3.3.4.5 and 3.17.5.2. The same ID content
/// identifies a parent element only when that parent is in scope.
#[test]
fn root_id_and_list_items_need_an_owner_in_the_validation_scope() {
    for (ty, value) in [("xs:ID", "a"), ("Keys", "a b")] {
        let validator = build(&format!(
            "<xs:simpleType name='Keys'><xs:list itemType='xs:ID'/></xs:simpleType>
             <xs:element name='key' type='{ty}'/>
             <xs:element name='owner'><xs:complexType><xs:sequence>
               <xs:element ref='key'/>
             </xs:sequence></xs:complexType></xs:element>"
        ))
        .unwrap();
        let key = format!("<key>{value}</key>");
        let errors = validator.validate(&parse(&key).unwrap());
        let messages: Vec<_> = errors.into_iter().map(|e| e.message).collect();
        let expected: Vec<_> = value
            .split_whitespace()
            .map(|v| format!("ID/IDREF '{v}' has no matching ID binding"))
            .collect();
        assert_eq!(messages, expected);
        let owner = format!("<owner>{key}</owner>");
        let errors = validator.validate(&parse(&owner).unwrap());
        assert!(errors.is_empty(), "{owner}: {errors:?}");
    }
}

#[test]
fn supplied_ids_and_references_participate_in_the_table() {
    check(
        "<xs:element name='r'><xs:complexType>
        <xs:attribute name='id' type='xs:ID' default='x'/>
        <xs:attribute name='ref' type='xs:IDREF' default='x'/>
        </xs:complexType></xs:element>",
        &[
            ("<r/>", true),
            ("<r id='y'/>", false),
            ("<r ref='y'/>", false),
            ("<r id='y' ref='y'/>", true),
        ],
    );
}

#[test]
fn first_matching_alternative_supplies_the_type_before_xsi_type() {
    check(r#"
        <xs:complexType name="N"><xs:simpleContent><xs:extension base="xs:int">
          <xs:attribute name="kind"/></xs:extension></xs:simpleContent></xs:complexType>
        <xs:element name="v">
          <xs:alternative test="@kind = 'n'" type="N"/>
          <xs:alternative test="@kind"><xs:complexType mixed="true">
            <xs:attribute name="kind"/></xs:complexType></xs:alternative>
          <xs:alternative type="xs:boolean"/>
        </xs:element>"#,
        &[("<v kind='n'>5</v>", true), ("<v kind='n'>text</v>", false),
          ("<v kind='other'>text</v>", true), ("<v>1</v>", true), ("<v>5</v>", false),
          ("<v xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:s='http://www.w3.org/2001/XMLSchema' i:type='s:int'>5</v>", false)]);
}

#[test]
fn alternative_does_not_see_children() {
    check(
        r#"<xs:element name="v"><xs:alternative test="child" type="xs:string"/>
        <xs:alternative><xs:complexType><xs:sequence><xs:element name="child"/>
        </xs:sequence></xs:complexType></xs:alternative></xs:element>"#,
        &[("<v><child/></v>", true), ("<v/>", false)],
    );
}

#[test]
fn substitution_groups_resolve_multiple_heads_and_inherit_the_first_type() {
    check(
        r#"
        <xs:element name="member" substitutionGroup="middle other"/>
        <xs:element name="middle" substitutionGroup="head"/>
        <xs:element name="head" type="xs:int" abstract="true"/>
        <xs:element name="other" type="xs:integer"/>
        <xs:element name="r"><xs:complexType><xs:sequence>
            <xs:element ref="head"/><xs:element ref="other"/>
        </xs:sequence></xs:complexType></xs:element>"#,
        &[
            ("<r><member>1</member><member>2</member></r>", true),
            ("<r><member>bad</member><other>2</other></r>", false),
            ("<r><head>1</head><other>2</other></r>", false),
            ("<member>not-an-integer</member>", false),
        ],
    );
}

#[test]
fn block_limits_substitution_while_final_limits_affiliation() {
    for block in ["substitution", "restriction", "#all"] {
        check(
            &format!(
                r#"
            <xs:element name="head" type="xs:integer" block="{block}"/>
            <xs:element name="m" type="xs:int" substitutionGroup="head"/>
            <xs:element name="r"><xs:complexType><xs:sequence>
                <xs:element ref="head"/>
            </xs:sequence></xs:complexType></xs:element>"#
            ),
            &[
                ("<r><head>1</head></r>", true),
                ("<r><m>1</m></r>", false),
                ("<m>1</m>", true),
            ],
        );
    }
    assert!(build(
        "<xs:element name='h' type='xs:integer' final='restriction'/>
        <xs:element name='m' type='xs:int' substitutionGroup='h'/>"
    )
    .is_err());
    assert!(build(
        "<xs:element name='h' type='xs:string'/>
        <xs:element name='m' type='xs:int' substitutionGroup='h'/>"
    )
    .is_err());
}

#[test]
fn schema_for_schemas_rejects_misplaced_markup() {
    for body in [
        "<xs:unknown/>",
        "<xs:element name='x' bogus='1'/>",
        "<xs:element name='x' block='#All'/>",
        "<xs:element name='x' final='list'/>",
        "<xs:element name='x'><xs:sequence/></xs:element>",
        "<xs:element name='x'><xs:complexType name='local'/></xs:element>",
        "<xs:element name='x'><xs:annotation/><xs:annotation/></xs:element>",
        "<xs:complexType name='C'><xs:attribute name='a'/><xs:sequence/></xs:complexType>",
        "<xs:complexType name='C'><xs:sequence>stray text</xs:sequence></xs:complexType>",
        "<xs:complexType name='C'><xs:sequence><xs:element name='v' abstract='true'/></xs:sequence></xs:complexType>",
        "<xs:complexType name='C'><xs:anyAttribute namespace='##other ##local'/></xs:complexType>",
        "<xs:annotation><xs:attribute name='a'/></xs:annotation>",
    ] {
        assert!(build(body).is_err(), "{body}");
    }
}

#[test]
fn default_attribute_group_and_inherited_values_affect_type_selection() {
    let source = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" defaultAttributes="defaults">
        <xs:attributeGroup name="defaults">
          <xs:attribute name="kind" default="number" inheritable="true"/>
          <xs:attribute name="required" use="required"/>
        </xs:attributeGroup>
        <xs:element name="root"><xs:complexType><xs:sequence>
          <xs:element name="v" maxOccurs="unbounded">
            <xs:alternative test="@kind = 'number'" type="xs:int"/>
            <xs:alternative><xs:complexType mixed="true" defaultAttributesApply="false">
              <xs:attribute name="kind"/></xs:complexType></xs:alternative>
          </xs:element>
        </xs:sequence></xs:complexType></xs:element>
        </xs:schema>"#;
    let v = XsdValidator::from_schema(&parse(source).unwrap()).unwrap();
    for (xml, valid) in [
        ("<root required='yes'><v>2</v></root>", true),
        ("<root required='yes'><v>bad</v></root>", false),
        ("<root required='yes' kind='text'><v>ok</v></root>", true),
        (
            "<root required='yes'><v kind='text'>ok</v><v>3</v></root>",
            true,
        ),
        (
            "<root required='yes'><v kind='text'>ok</v><v>bad</v></root>",
            false,
        ),
        ("<root><v>3</v></root>", false),
    ] {
        let errors = v.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

/// Part 1 §3.3.6.3 clause 2.3 adds intermediate prohibitions only when
/// matching a member against the head, after affiliation has succeeded.
#[test]
fn substitution_applies_intermediate_type_prohibitions() {
    let schema = r#"
        <xs:complexType name="A"/>
        <xs:complexType name="B" block="extension"><xs:complexContent>
          <xs:extension base="A"/>
        </xs:complexContent></xs:complexType>
        <xs:complexType name="D"><xs:complexContent>
          <xs:extension base="B"/>
        </xs:complexContent></xs:complexType>
        <xs:element name="H" type="A"/>
        <xs:element name="M" type="D" substitutionGroup="H"/>
        <xs:element name="r"><xs:complexType><xs:sequence>
          <xs:element ref="H"/>
        </xs:sequence></xs:complexType></xs:element>"#;
    check(
        schema,
        &[
            ("<M/>", true),
            ("<r><H/></r>", true),
            ("<r><M/></r>", false),
            (
                r#"<H xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="D"/>"#,
                true,
            ),
        ],
    );
    // The target type's own prohibitions also apply to affiliation (§3.3.4.2).
    assert!(build(&schema.replace("name=\"A\"/>", "name=\"A\" block=\"extension\"/>")).is_err());
}

#[test]
fn unused_components_must_have_valid_types() {
    for decl in [
        "<xs:complexType name='A'><xs:complexContent><xs:extension base='A'/></xs:complexContent></xs:complexType>",
        "<xs:complexType name='A'/><xs:attribute name='a' type='A'/>",
        "<xs:attribute name='a' type='xs:anyType'/>",
    ] {
        assert!(build(decl).is_err(), "{decl}");
    }
}

/// §3.11.3 checks the category of ref. §3.11.6.1 checks the number of
/// fields of a keyref even when the target belongs to another element.
#[test]
fn identity_constraints_can_be_reused_across_elements() {
    let source = r#"
        <xs:element name="root" type="T"><xs:key ref="k"/></xs:element>
        <xs:complexType name="T"><xs:sequence>
            <xs:element name="n" type="xs:int" maxOccurs="unbounded"/>
        </xs:sequence></xs:complexType>
        <xs:element name="other" type="T">
            <xs:key name="k"><xs:selector xpath="n"/><xs:field xpath="."/></xs:key>
        </xs:element>"#;
    check(
        source,
        &[
            ("<root><n>1</n><n>2</n></root>", true),
            ("<root><n>1</n><n>01</n></root>", false),
        ],
    );
    for bad in [
        r#"<xs:unique ref="k"/>"#,
        r#"<xs:key ref="unknown"/>"#,
        r#"<xs:keyref name="r" refer="missing"><xs:selector xpath="n"/><xs:field xpath="."/></xs:keyref>"#,
        r#"<xs:keyref name="r" refer="k"><xs:selector xpath="n"/><xs:field xpath="."/><xs:field xpath="@a"/></xs:keyref>"#,
    ] {
        assert!(
            build(&source.replace(r#"<xs:key ref="k"/>"#, bad)).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn unsupported_constraints_are_reported_instead_of_ignored() {
    for decl in [
        "<xs:complexType name='C'><xs:openContent><xs:any/></xs:openContent></xs:complexType>",
        "<xs:complexType name='C'><xs:anyAttribute notQName='foo'/></xs:complexType>",
        "<xs:override schemaLocation='other.xsd'/>",
        "<xs:simpleType name='T'><xs:restriction base='xs:int'><xs:assertion test='false()'/></xs:restriction></xs:simpleType>",
        "<xs:simpleType name='T'><xs:restriction base='xs:date'><xs:explicitTimezone value='required'/></xs:restriction></xs:simpleType>",
    ] {
        let Some(error) = build(decl).err() else { panic!("ignored {decl}") };
        assert!(error.to_string().contains("unsupported"), "{decl} {error}");
    }
}

#[test]
fn foreign_schema_children_are_only_allowed_in_annotation_payloads() {
    assert!(build(
        "<xs:complexType name='T'><xs:sequence><p:element/></xs:sequence></xs:complexType>"
    )
    .is_err());
    assert!(build("<xs:annotation><xs:appinfo><p:element/></xs:appinfo><xs:documentation><p:doc/></xs:documentation></xs:annotation>").is_ok());
}

#[test]
fn unused_group_still_checks_the_inline_mixed_type_default() {
    let group = "<xs:group name='G'><xs:sequence><xs:element name='x' default='hello'>
        <xs:complexType mixed='true'/></xs:element></xs:sequence></xs:group>";
    build(group).unwrap();
    assert!(build(&group.replace("mixed='true'", "mixed='false'")).is_err());
}

#[test]
fn model_group_copies_retain_declaration_identity() {
    let group = "<xs:group name='G'><xs:sequence><xs:element name='x' default='hello'>
        <xs:complexType mixed='true'/><xs:unique name='u'><xs:selector xpath='.'/><xs:field xpath='@id'/></xs:unique>
        </xs:element></xs:sequence></xs:group>";
    check(
        &format!(
            "{group}<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:group ref='G'/><xs:group ref='G'/></xs:sequence></xs:complexType></xs:element>"
        ),
        &[("<r><x/><x/></r>", true), ("<r><x/></r>", false)],
    );
    assert!(build("<xs:complexType name='T'><xs:sequence><xs:element name='x'><xs:complexType/></xs:element><xs:element name='x'><xs:complexType/></xs:element></xs:sequence></xs:complexType>").is_err());
}

/// The simple value and attributes of a simpleContent restriction both apply
/// to further extensions, including when a schema supplies the element value.
#[test]
fn simple_content_restriction_facets_survive_extension() {
    let source = "<xs:complexType name='Amount'><xs:simpleContent><xs:extension base='xs:decimal'/></xs:simpleContent></xs:complexType>
        <xs:complexType name='Minimum'><xs:simpleContent><xs:restriction base='Amount'>
            <xs:minInclusive value='10'/><xs:maxExclusive value='20'/>
        </xs:restriction></xs:simpleContent></xs:complexType>
        <xs:complexType name='Price'><xs:simpleContent><xs:extension base='Minimum'>
            <xs:attribute name='code' use='required'/>
        </xs:extension></xs:simpleContent></xs:complexType>
        <xs:element name='r' type='Price'/>";
    check(
        source,
        &[
            ("<r code='a'>10</r>", true),
            ("<r code='a'>5</r>", false),
            ("<r code='a'>20</r>", false),
            ("<r>11</r>", false),
        ],
    );
    assert!(build(&source.replace("type='Price'", "type='Price' default='5'")).is_err());
}

#[test]
fn lax_assessment_bounds_the_depth_of_programmatic_documents() {
    for (declaration, child_name) in [
        ("<xs:element name='r'/>", "x"),
        (
            "<xs:element name='r'><xs:complexType><xs:sequence>
          <xs:element ref='r' minOccurs='0'/></xs:sequence></xs:complexType></xs:element>",
            "r",
        ),
    ] {
        let validator = build(declaration).unwrap();
        let mut doc = uppsala::Document::new();
        let mut parent = doc.root();
        for i in 0..2048 {
            let child =
                doc.create_element(uppsala::QName::local(if i == 0 { "r" } else { child_name }));
            doc.append_child(parent, child);
            parent = child;
        }
        let errors = validator.validate(&doc);
        assert!(
            errors.iter().any(|e| e.message.contains("depth limit")),
            "{errors:?}"
        );
        assert!(validator.validate(&parse("<r/>").unwrap()).is_empty());
    }
}

#[test]
fn datatype_options_apply_to_schema_literals_and_instance_values() {
    use uppsala::XsdOptions;
    let schema = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:element name='url' type='xs:anyURI' default='a b'/>
        <xs:element name='q' default='long'><xs:simpleType><xs:restriction base='xs:QName'>
          <xs:maxLength value='1'/></xs:restriction></xs:simpleType></xs:element></xs:schema>",
    )
    .unwrap();
    for (lenient, enforce_qname_length_facets) in
        [(false, false), (true, true), (false, true), (true, false)]
    {
        let options = XsdOptions {
            lenient,
            enforce_qname_length_facets,
        };
        let result = XsdValidator::from_schema_with_options(&schema, None, options);
        if !lenient || enforce_qname_length_facets {
            assert!(result.is_err());
            continue;
        }
        let v = result.unwrap();
        for xml in ["<url/>", "<url>two words</url>", "<q/>", "<q>longer</q>"] {
            assert!(v.validate(&parse(xml).unwrap()).is_empty(), "{xml}");
        }
    }
}

#[test]
fn complex_type_requires_distinct_attribute_uses_except_for_diamonds() {
    let shared = "<xs:attributeGroup name='A'><xs:attribute name='a' type='xs:int'/></xs:attributeGroup>
        <xs:attributeGroup name='B'><xs:attributeGroup ref='A'/></xs:attributeGroup>
        <xs:element name='r'><xs:complexType><xs:attributeGroup ref='B'/><xs:attributeGroup ref='A'/></xs:complexType></xs:element>";
    check(shared, &[("<r a='2'/>", true), ("<r a='bad'/>", false)]);
    for ty in ["xs:int", "xs:string"] {
        let conflict = shared.replacen(
            "<xs:attributeGroup ref='A'/>",
            &format!("<xs:attribute name='a' type='{ty}'/>"),
            1,
        );
        assert!(build(&conflict).is_err());
    }
}

#[test]
fn complex_type_final_and_block_control_different_operations() {
    for method in ["extension", "restriction"] {
        let source = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' finalDefault='{method}'>
            <xs:complexType name='A'/><xs:complexType name='B'><xs:complexContent>
              <xs:{method} base='A'/></xs:complexContent></xs:complexType></xs:schema>"
        );
        for (attr, ok) in [
            ("", false),
            ("final='#all'", false),
            ("final=''", true),
            ("block='#all' final=''", true),
        ] {
            let xml = source.replace("name='A'", &format!("name='A' {attr}"));
            assert_eq!(
                XsdValidator::from_schema(&parse(&xml).unwrap()).is_ok(),
                ok,
                "{xml}"
            );
        }
    }
}

#[test]
fn extending_any_type_keeps_the_lax_attribute_wildcard() {
    let source = "<xs:attribute name='n' type='xs:int'/>
        <xs:element name='r'><xs:complexType><xs:complexContent>
        <xs:extension base='xs:anyType'><xs:attribute name='a'/></xs:extension>
        </xs:complexContent></xs:complexType></xs:element>";
    for wildcard in [
        "",
        "<xs:anyAttribute namespace='urn:other' processContents='lax'/>",
    ] {
        check(
            &source.replace("</xs:extension>", &format!("{wildcard}</xs:extension>")),
            &[
                ("<r a='a' extra='y'/>", true),
                ("<r n='2'/>", true),
                ("<r n='bad'/>", false),
            ],
        );
    }
}

/// MS DataTypes dtZ107447_a_2245.i expects invalid. Fixed constraints
/// compare the collapsed typed values, including those of ID and IDREF.
#[test]
fn fixed_token_and_id_values_collapse_schema_and_instance_whitespace() {
    check(
        "<xs:element name='r'><xs:complexType><xs:sequence>
        <xs:element name='token' type='xs:token' fixed=' John    '/>
        <xs:element name='id' type='xs:ID' fixed=' John    '/>
        <xs:element name='ref' type='xs:IDREF' fixed=' John    '/>
        </xs:sequence></xs:complexType></xs:element>",
        &[
            (
                "<r><token> John </token><id> John </id><ref>John</ref></r>",
                true,
            ),
            (
                "<r><token>Jo hn</token><id>John</id><ref>John</ref></r>",
                false,
            ),
            // The ID and reference agree, but violate their fixed values.
            (
                "<r><token>John</token><id>Jane</id><ref>Jane</ref></r>",
                false,
            ),
        ],
    );
}

#[test]
fn extensions_cannot_replace_inherited_attribute_uses() {
    let base = "<xs:attributeGroup name='A'><xs:attribute name='x' type='xs:int' use='required'/></xs:attributeGroup>
        <xs:complexType name='Base'><xs:attributeGroup ref='A'/></xs:complexType>
        <xs:complexType name='Mid'><xs:complexContent><xs:extension base='Base'/></xs:complexContent></xs:complexType>";
    for inline in [false, true] {
        let schema = |usage: &str| {
            let name = if inline { "" } else { "name='Derived'" };
            let ty = format!(
                "<xs:complexType {name}><xs:complexContent><xs:extension base='Mid'>
                {usage}</xs:extension></xs:complexContent></xs:complexType>"
            );
            if inline {
                format!("{base}<xs:element name='r'>{ty}</xs:element>")
            } else {
                format!("{base}{ty}<xs:element name='r' type='Derived'/>")
            }
        };
        check(
            &schema("<xs:attributeGroup ref='A'/>"),
            &[
                ("<r x='2'/>", true),
                ("<r/>", false),
                ("<r x='text'/>", false),
            ],
        );
        for usage in [
            "<xs:attribute name='x' type='xs:string'/>",
            "<xs:attribute name='x' type='xs:int' use='required'/>",
        ] {
            assert!(build(&schema(usage)).is_err(), "inline={inline}, {usage}");
        }
    }
}

#[test]
fn anonymous_list_and_union_alternatives_use_their_derivation_base() {
    let alternative = |base: &str, body: &str| {
        format!(
            "<xs:element name='r' type='xs:{base}'>
                <xs:alternative><xs:simpleType>{body}</xs:simpleType></xs:alternative>
            </xs:element>"
        )
    };
    for body in [
        "<xs:list itemType='xs:int'/>",
        "<xs:union memberTypes='xs:int xs:boolean'/>",
    ] {
        assert!(build(&alternative("string", body)).is_err(), "{body}");
        check(
            &alternative("anySimpleType", body),
            &[("<r>1</r>", true), ("<r>bad</r>", false)],
        );
    }
    check(
        &alternative(
            "NMTOKENS",
            "<xs:restriction base='xs:NMTOKENS'><xs:length value='2'/></xs:restriction>",
        ),
        &[("<r>a b</r>", true), ("<r>a</r>", false)],
    );
}

fn restrict_attribute(declaration: &str) -> String {
    format!("<xs:complexType name='B'><xs:attribute name='code' type='xs:int' use='required'/></xs:complexType>
    <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>{declaration}</xs:restriction></xs:complexContent></xs:complexType>
    <xs:element name='r' type='D'/>")
}

#[test]
fn restriction_preserves_required_attribute() {
    let control = restrict_attribute("<xs:attribute name='code' type='xs:short' use='required'/>");
    check(&control, &[("<r code='1'/>", true), ("<r/>", false)]);
    for usage in ["prohibited", "optional"] {
        let illegal = restrict_attribute(&format!(
            "<xs:attribute name='code' type='xs:int' use='{usage}'/>"
        ));
        assert!(build(&illegal).is_err(), "{illegal}");
    }
}

#[test]
fn restriction_cannot_broaden_type() {
    let control = restrict_attribute("<xs:attribute name='code' type='xs:short' use='required'/>");
    check(&control, &[("<r code='abc'/>", false)]);
    for ty in ["xs:string", "xs:integer"] {
        let illegal = restrict_attribute(&format!(
            "<xs:attribute name='code' type='{ty}' use='required'/>"
        ));
        assert!(build(&illegal).is_err(), "{illegal}");
    }
}

#[test]
fn inline_restrictions_use_global_attribute_types_and_named_bases() {
    let schema = "<xs:attribute name='code' type='xs:int'/>
        <xs:attributeGroup name='G'><xs:attribute ref='code' use='required'/></xs:attributeGroup>
        <xs:complexType name='B'><xs:attributeGroup ref='G'/></xs:complexType>
        <xs:simpleType name='Small'><xs:restriction base='xs:short'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:complexContent><xs:restriction base='B'>
          <xs:attribute name='code' type='Small' use='required'/>
        </xs:restriction></xs:complexContent></xs:complexType></xs:element>";
    check(
        schema,
        &[("<r code='42'/>", true), ("<r code='40000'/>", false)],
    );
    assert!(build(&schema.replace("xs:short", "xs:string")).is_err());
    let reverse = schema
        .replace("ref='code'", "BASE_USE")
        .replace("name='code' type='Small'", "ref='code'")
        .replace("BASE_USE", "name='code' type='Small'");
    assert!(build(&reverse).is_err());
}

#[test]
fn restriction_cannot_use_an_unresolved_attribute_as_a_type() {
    let schema = restrict_attribute("<xs:attribute ref='code' use='required'/>")
        .replace("type='xs:int'", "type='xs:anySimpleType'");
    let global = "<xs:attribute name='code' type='xs:int'/>";
    check(&format!("{global}{schema}"), &[("<r code='42'/>", true)]);
    assert!(build(&schema).is_err());
}

#[test]
fn review_r19_complex_base_is_never_a_simple_restriction() {
    for (open, close) in [
        ("<xs:simpleType name='T'>", "</xs:simpleType>"),
        (
            "<xs:element name='r'><xs:simpleType>",
            "</xs:simpleType></xs:element>",
        ),
    ] {
        let schema = format!("{open}<xs:restriction base='xs:anyType'/>{close}");
        let err = build(&schema).err().expect("complex base").to_string();
        assert!(
            err.contains("anyType") && err.contains("simpleType"),
            "{err}"
        );
    }
    check("<xs:element name='r'><xs:simpleType><xs:restriction base='T'/></xs:simpleType></xs:element>
           <xs:simpleType name='T'><xs:restriction base='xs:int'/></xs:simpleType>",
          &[("<r>7</r>", true), ("<r>bad</r>", false)]);
}

#[test]
fn review_r19_wildcard_namespace_tokens() {
    for sep in ["\u{a0}", "\u{2003}"] {
        let whole = format!("urn:a{sep}urn:b");
        for (attr, include) in [("namespace", true), ("notNamespace", false)] {
            for (model, content) in [
                (format!("<xs:sequence><xs:any {attr}='{whole}' processContents='skip'/></xs:sequence>"), "><p:x/></r>"),
                (format!("<xs:anyAttribute {attr}='{whole}' processContents='skip'/>"), " p:x='1'/>")] {
                let v = build(&format!("<xs:element name='r'><xs:complexType>{model}</xs:complexType></xs:element>")).unwrap();
                for uri in [&whole[..], "urn:a", "urn:b"] {
                    let xml = format!("<r xmlns:p='{uri}'{content}");
                    let errors = v.validate(&parse(&xml).unwrap());
                    assert_eq!(errors.is_empty(), (uri == whole) == include, "{model} {xml} {errors:?}");
                }
            }
        }
    }
}

#[test]
fn review_r19_notation_requires_a_declaration() {
    let restriction = "<xs:simpleType name='T'><xs:restriction base='xs:NOTATION'>
        <xs:enumeration value='gif'/></xs:restriction></xs:simpleType>";
    let err = build(restriction)
        .err()
        .expect("undeclared notation")
        .to_string();
    assert!(err.contains("NOTATION") && err.contains("gif"), "{err}");
    check(&format!("{restriction}<xs:notation name='gif' public='image/gif'/>
        <xs:element name='r'><xs:complexType><xs:attribute name='fmt' type='T'/></xs:complexType></xs:element>"),
        &[("<r fmt='gif'/>", true), ("<r fmt='png'/>", false)]);
}

#[test]
fn review_r19_notation_requires_enumeration_for_assessment() {
    check("<xs:notation name='gif' public='image/gif'/>
        <xs:element name='r'><xs:complexType><xs:attribute name='fmt' type='xs:NOTATION'/></xs:complexType></xs:element>",
        &[("<r/>", true), ("<r fmt='gif'/>", false)]);
}

#[test]
fn review_r19_enumerated_notation_list_uses_item_bindings() {
    check("<xs:notation name='gif' public='image/gif'/>
        <xs:simpleType name='T'><xs:restriction base='xs:NOTATION'><xs:enumeration value='gif'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='L'><xs:list itemType='T'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='a' type='L' fixed='gif gif'/></xs:complexType></xs:element>",
        &[("<r a='gif gif'/>", true), ("<r xmlns:p='urn:p' a='gif p:gif'/>", false)]);
}

#[test]
fn literal_bindings_follow_the_declaration_through_fixed_and_supplied_values() {
    let schema = "<xs:attribute name='code' type='xs:QName' fixed='p:x'/>
        <xs:element name='r'><xs:complexType>
        <xs:attribute ref='code' xmlns:q='urn:p' fixed='q:x'/>
        <xs:attribute name='other' xmlns='urn:p' type='xs:QName' default='x'/>
        <xs:assert test='@code = @other'/>
        </xs:complexType></xs:element>";
    check(
        schema,
        &[
            ("<r xmlns:q='urn:shadow'/>", true),
            ("<r xmlns:a='urn:p' code='a:x' other='a:x'/>", true),
            ("<r xmlns:p='urn:wrong' code='p:x'/>", false),
            ("<r other='x'/>", false),
        ],
    );
    let error = build(&schema.replace("xmlns:q='urn:p'", "xmlns:q='urn:other'"))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("Conflicting fixed constraint"),
        "{error}"
    );
}
