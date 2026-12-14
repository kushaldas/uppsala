//! XSD 1.1 Part 1 regressions. Schema errors must be observable even if the
//! affected component is never selected by a particular instance document.

use uppsala::{parse, XsdValidator};

/// Wrap declarations in a no-namespace schema with `p` bound to `urn:p`.
/// Malformed fixture XML panics so only schema errors reach the caller.
fn build(declarations: &str) -> Result<XsdValidator, uppsala::XmlError> {
    let source = format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
        xmlns:p="urn:p">{declarations}</xs:schema>"#
    );
    XsdValidator::from_schema(&parse(&source).unwrap())
}

/// Build once and compare each well-formed instance with its expected validity.
fn check(declarations: &str, instances: &[(&str, bool)]) {
    let validator = build(declarations).unwrap();
    for (xml, valid) in instances {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), *valid, "{xml} {errors:?}");
    }
}

/// Reject conflicting declarations and reserved names before any instance is assessed.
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

/// An element, attribute and type can share a name. Only the unqualified
/// `type` attribute chooses the element's type.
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

/// Check the derivation and facet syntax even for unused types. Repeated
/// enumeration facets supply alternatives within one restriction.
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

/// Check defaults and fixed values against resolved types and schema namespace bindings.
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

/// Comments leave an element empty, but whitespace supplies content.
/// A default must also satisfy the type selected by `xsi:type`.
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

/// Compare fixed values after datatype conversion and QName expansion,
/// including attributes assessed through a wildcard.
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

/// Check how `##local` and an excluded URI affect child and attribute wildcards.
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

/// Overriding just one of a matching pair of defaulted ID and IDREF values breaks the link.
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

/// Select the first matching alternative before checking an `xsi:type` override.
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

/// A child test cannot select an alternative, even when the instance contains that child.
#[test]
fn alternative_does_not_see_children() {
    check(
        r#"<xs:element name="v"><xs:alternative test="child" type="xs:string"/>
        <xs:alternative><xs:complexType><xs:sequence><xs:element name="child"/>
        </xs:sequence></xs:complexType></xs:alternative></xs:element>"#,
        &[("<v><child/></v>", true), ("<v/>", false)],
    );
}

/// A member can substitute for either head and inherits its type through the first head.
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

/// Check `block` when matching a member in an instance and `final` when building the group.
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

/// Reject unknown markup, misplaced declarations and child sequences that violate the grammar.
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

/// A child may override an inherited value for type selection without changing its siblings.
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

/// Catch cycles and complex attribute types even when no element uses the declaration.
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

/// Require an explicit diagnostic for constraints the validator cannot enforce.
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

/// Allow foreign markup in documentation and application data while checking schema children.
#[test]
fn foreign_schema_children_are_only_allowed_in_annotation_payloads() {
    assert!(build(
        "<xs:complexType name='T'><xs:sequence><p:element/></xs:sequence></xs:complexType>"
    )
    .is_err());
    assert!(build("<xs:annotation><xs:appinfo><p:element/></xs:appinfo><xs:documentation><p:doc/></xs:documentation></xs:annotation>").is_ok());
}

/// An unused group's text default requires an inline type that admits text.
#[test]
fn unused_group_still_checks_the_inline_mixed_type_default() {
    let group = "<xs:group name='G'><xs:sequence><xs:element name='x' default='hello'>
        <xs:complexType mixed='true'/></xs:element></xs:sequence></xs:group>";
    build(group).unwrap();
    assert!(build(&group.replace("mixed='true'", "mixed='false'")).is_err());
}

/// Two group references reuse one anonymous type. Separate declarations create distinct types.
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

/// Build a deep tree without the parser so the validator must enforce its own depth limit.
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

/// Exercise URI and QName options on defaults and explicit instance values.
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

/// Two paths to the same attribute use are legal. Redeclaring it creates a conflict.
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

/// An empty `final` clears the schema default and permits derivation even with `block`.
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

/// An extension of `xs:anyType` accepts undeclared attributes and checks known ones.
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

/// Named and inline extensions may reuse the inherited group but cannot replace its uses.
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

/// Check the derivation of anonymous list and union alternatives against the declared type.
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

/// Insert an attribute use into a restriction of a type that requires an integer `code`.
fn restrict_attribute(declaration: &str) -> String {
    format!("<xs:complexType name='B'><xs:attribute name='code' type='xs:int' use='required'/></xs:complexType>
    <xs:complexType name='D'><xs:complexContent><xs:restriction base='B'>{declaration}</xs:restriction></xs:complexContent></xs:complexType>
    <xs:element name='r' type='D'/>")
}

/// A restriction may narrow the type of `code` while keeping the attribute required.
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

/// Accept a narrower integer type and reject both a wider type and an unrelated type.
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

/// Resolve the global reference on either side before comparing the attribute types.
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

/// A permissive base type still requires the restricted attribute reference to resolve.
#[test]
fn restriction_cannot_use_an_unresolved_attribute_as_a_type() {
    let schema = restrict_attribute("<xs:attribute ref='code' use='required'/>")
        .replace("type='xs:int'", "type='xs:anySimpleType'");
    let global = "<xs:attribute name='code' type='xs:int'/>";
    check(&format!("{global}{schema}"), &[("<r code='42'/>", true)]);
    assert!(build(&schema).is_err());
}

/// Reject `xs:anyType` as a simple restriction base and allow a forward reference to a simple type.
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

/// Nonbreaking and em spaces stay inside one URI in inclusion and exclusion lists.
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

/// Resolve each NOTATION enumeration against declarations, including later ones.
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

/// A declared notation alone cannot validate a value of unrestricted `xs:NOTATION`.
#[test]
fn review_r19_notation_requires_enumeration_for_assessment() {
    check("<xs:notation name='gif' public='image/gif'/>
        <xs:element name='r'><xs:complexType><xs:attribute name='fmt' type='xs:NOTATION'/></xs:complexType></xs:element>",
        &[("<r/>", true), ("<r fmt='gif'/>", false)]);
}

/// Resolve each notation in the list independently, including a prefixed second item.
#[test]
fn review_r19_enumerated_notation_list_uses_item_bindings() {
    check("<xs:notation name='gif' public='image/gif'/>
        <xs:simpleType name='T'><xs:restriction base='xs:NOTATION'><xs:enumeration value='gif'/></xs:restriction></xs:simpleType>
        <xs:simpleType name='L'><xs:list itemType='T'/></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='a' type='L' fixed='gif gif'/></xs:complexType></xs:element>",
        &[("<r a='gif gif'/>", true), ("<r xmlns:p='urn:p' a='gif p:gif'/>", false)]);
}

/// Resolve fixed and default QNames where they were written before comparing expanded names.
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

// ── WS-1: Schema representation, root attributes, and annotations ────────────

/// Build a schema with caller-supplied root attributes and child markup.
/// Parse separately so malformed XML cannot satisfy a schema rejection test.
fn build_schema(root_attrs: &str, body: &str) -> Result<XsdValidator, uppsala::XmlError> {
    let src = format!(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' {root_attrs}>{body}</xs:schema>"
    );
    XsdValidator::from_schema(&parse(&src).unwrap())
}

/// Place local declarations in a restriction that permits a different target namespace.
/// Lax base wildcards keep unrelated declaration lookup errors out of these cases.
fn local_target_ns_restriction(local_decl: &str) -> Result<XsdValidator, uppsala::XmlError> {
    build_schema(
        "targetNamespace='urn:test:catalog' xmlns:tns='urn:test:catalog'",
        &format!(
            "<xs:complexType name='Base'>\
                <xs:sequence><xs:any namespace='##any' processContents='lax' minOccurs='0'/></xs:sequence>\
                <xs:anyAttribute namespace='##any' processContents='lax'/>\
            </xs:complexType>\
            <xs:complexType name='Derived'><xs:complexContent>\
                <xs:restriction base='tns:Base'>{local_decl}</xs:restriction>\
            </xs:complexContent></xs:complexType>"
        ),
    )
}

/// SR-01 checks how Uppsala handles empty target and import namespaces
/// (XSD 1.1 Part 1 §§3.17.2, 4.2.6). Omitted attributes and empty wildcard
/// lists have separate meanings.
#[test]
fn schema_representation_rejects_empty_target_and_import_namespaces() {
    let validator = build_schema(
        "",
        "<xs:element name='catalog'><xs:complexType><xs:sequence>\
         <xs:element name='sku' type='xs:string'/></xs:sequence></xs:complexType></xs:element>",
    )
    .unwrap();
    assert!(validator
        .validate(&parse("<catalog><sku>A-100</sku></catalog>").unwrap())
        .is_empty());
    assert!(!validator
        .validate(&parse("<catalog><other>A-100</other></catalog>").unwrap())
        .is_empty());

    assert!(build_schema(
        "targetNamespace='urn:test:catalog'",
        "<xs:import/><xs:complexType name='Closed'>\
         <xs:sequence><xs:any namespace='' minOccurs='0'/></xs:sequence>\
         <xs:anyAttribute namespace=''/></xs:complexType>",
    )
    .is_ok());
    assert!(local_target_ns_restriction(
        "<xs:sequence><xs:element name='note' targetNamespace='urn:test:other' type='xs:string'/></xs:sequence>\
         <xs:attribute name='code' targetNamespace='urn:test:other' type='xs:string'/>"
    )
    .is_ok());

    for (result, expected_diag, label) in [
        (
            build_schema(
                "targetNamespace=''",
                "<xs:element name='catalog' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "empty targetNamespace",
        ),
        (
            build_schema(
                "targetNamespace='   '",
                "<xs:element name='catalog' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "whitespace targetNamespace",
        ),
        (
            build_schema("targetNamespace='urn:test:catalog'", "<xs:import namespace=''/>"),
            "invalid namespace value",
            "empty import namespace",
        ),
        (
            build_schema(
                "targetNamespace='urn:test:catalog'",
                "<xs:import namespace=' &#x9; '/>",
            ),
            "invalid namespace value",
            "whitespace import namespace",
        ),
        (
            build_schema("", "<xs:import namespace=''/>"),
            "invalid namespace value",
            "empty import namespace in no-ns schema",
        ),
        (
            local_target_ns_restriction(
                "<xs:sequence><xs:element name='note' targetNamespace='' type='xs:string'/></xs:sequence>",
            ),
            "invalid targetNamespace value",
            "empty local element targetNamespace",
        ),
        (
            local_target_ns_restriction(
                "<xs:attribute name='code' targetNamespace='' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "empty local attribute targetNamespace",
        ),
    ] {
        let err = result
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {label}"))
            .to_string();
        assert!(err.contains(expected_diag), "{label}: {err}");
    }
}

/// SR-02 checks the reserved `xmlns` target namespace (XSD 1.1 Part 1 §1.3.2).
/// Uppsala also checks import namespace values in the main and included schemas.
/// The separate `xml` namespace remains usable as a target.
#[test]
fn schema_representation_rejects_reserved_xmlns_target_namespace() {
    for good_ns in ["urn:test:catalog", "http://www.w3.org/XML/1998/namespace"] {
        assert!(
            build_schema(
                &format!("targetNamespace='{good_ns}'"),
                "<xs:attribute name='tag' type='xs:string'/>"
            )
            .is_ok(),
            "expected valid targetNamespace '{good_ns}'"
        );
    }

    for (result, expected_diag, label) in [
        (
            build_schema(
                "targetNamespace='http://www.w3.org/2000/xmlns/'",
                "<xs:element name='entry' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "root xmlns targetNamespace",
        ),
        (
            build_schema(
                "targetNamespace=' http://www.w3.org/2000/xmlns/ '",
                "<xs:element name='entry' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "padded root xmlns targetNamespace",
        ),
        (
            build_schema(
                "targetNamespace='urn:test:catalog'",
                "<xs:import namespace='http://www.w3.org/2000/xmlns/'/>",
            ),
            "invalid namespace value",
            "import xmlns namespace",
        ),
        (
            local_target_ns_restriction(
                "<xs:sequence><xs:element name='entry' targetNamespace='http://www.w3.org/2000/xmlns/' type='xs:string'/></xs:sequence>",
            ),
            "invalid targetNamespace value",
            "local element xmlns targetNamespace",
        ),
        (
            local_target_ns_restriction(
                "<xs:attribute name='flag' targetNamespace='http://www.w3.org/2000/xmlns/' type='xs:string'/>",
            ),
            "invalid targetNamespace value",
            "local attribute xmlns targetNamespace",
        ),
    ] {
        let err = result
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {label}"))
            .to_string();
        assert!(err.contains(expected_diag), "{label}: {err}");
    }

    // Composed-module path: a chameleon include containing an illegal import
    // of the reserved xmlns namespace or empty namespace must also be rejected.
    let dir = std::env::temp_dir().join(format!("uppsala_sr02_composed_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let child_path = dir.join("child.xsd");
    let main_doc = parse(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:test:catalog'>\
         <xs:include schemaLocation='child.xsd'/></xs:schema>",
    )
    .unwrap();
    for bad_child in [
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:import namespace='http://www.w3.org/2000/xmlns/'/></xs:schema>",
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:import namespace=''/></xs:schema>",
    ] {
        std::fs::write(&child_path, bad_child).unwrap();
        let err = XsdValidator::from_schema_with_base_path(&main_doc, Some(&dir))
            .err()
            .unwrap_or_else(|| panic!("expected composed rejection for: {bad_child}"))
            .to_string();
        assert!(err.contains("invalid namespace value"), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// SR-03 (XSD 1.1 Part 1 Appendix A `blockSet` / `fullDerivationSet`):
/// validate `blockDefault` and `finalDefault` token grammar and enforcement.
#[test]
fn schema_representation_block_default_and_final_default_grammar_and_enforcement() {
    for attrs in [
        "blockDefault='extension restriction '",
        "blockDefault='#all'",
        "blockDefault=' #all '",
        "blockDefault=''",
        "finalDefault='extension restriction list union '",
        "finalDefault='#all'",
        "finalDefault=' #all '",
        "finalDefault=''",
    ] {
        assert!(
            build_schema(attrs, "<xs:element name='item' type='xs:string'/>").is_ok(),
            "expected valid root defaults: {attrs}"
        );
    }

    for bad_attrs in [
        "blockDefault='all'",
        "blockDefault='#all restriction'",
        "blockDefault='list'",
        "blockDefault='extension\u{00A0}restriction'",
        "finalDefault='all'",
        "finalDefault='#all restriction'",
        "finalDefault='substitution'",
        "finalDefault='extension\u{00A0}union'",
    ] {
        assert!(
            build_schema(bad_attrs, "<xs:element name='item' type='xs:string'/>").is_err(),
            "expected invalid root defaults rejection: {bad_attrs}"
        );
    }

    let v = build_schema(
        "blockDefault='extension '",
        "<xs:complexType name='Base'><xs:sequence>\
            <xs:element name='a' type='xs:string'/>\
            <xs:element name='b' type='xs:string' minOccurs='0'/>\
        </xs:sequence></xs:complexType>\
        <xs:complexType name='Ext'><xs:complexContent><xs:extension base='Base'>\
            <xs:sequence><xs:element name='c' type='xs:string'/></xs:sequence>\
        </xs:extension></xs:complexContent></xs:complexType>\
        <xs:complexType name='Rst'><xs:complexContent><xs:restriction base='Base'>\
            <xs:sequence><xs:element name='a' type='xs:string'/></xs:sequence>\
        </xs:restriction></xs:complexContent></xs:complexType>\
        <xs:element name='record' type='Base'/>",
    )
    .unwrap();
    assert!(v
        .validate(
            &parse("<record xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xsi:type='Rst'><a>ok</a></record>").unwrap()
        )
        .is_empty());
    assert!(!v
        .validate(
            &parse("<record xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xsi:type='Ext'><a>ok</a><c>extra</c></record>").unwrap()
        )
        .is_empty());

    let base_seq = "<xs:complexType name='Base'><xs:sequence>\
        <xs:element name='a' type='xs:string'/>\
        <xs:element name='b' type='xs:string' minOccurs='0'/></xs:sequence></xs:complexType>";
    assert!(build_schema(
        "finalDefault='restriction '",
        &format!(
            "{base_seq}<xs:complexType name='Ext'><xs:complexContent><xs:extension base='Base'>\
             <xs:sequence><xs:element name='c' type='xs:string'/></xs:sequence></xs:extension></xs:complexContent></xs:complexType>"
        ),
    )
    .is_ok());
    assert!(build_schema(
        "finalDefault='restriction '",
        &format!(
            "{base_seq}<xs:complexType name='Rst'><xs:complexContent><xs:restriction base='Base'>\
             <xs:sequence><xs:element name='a' type='xs:string'/></xs:sequence></xs:restriction></xs:complexContent></xs:complexType>"
        ),
    )
    .is_err());
}

/// SR-04 (XSD 1.1 Part 1 §3.4.2): `<xs:element>` cannot appear directly inside
/// `<xs:complexType>` without a model-group compositor.
#[test]
fn schema_representation_rejects_direct_element_under_complex_type() {
    check(
        "<xs:element name='parcel'><xs:complexType><xs:sequence>\
         <xs:element name='weight' type='xs:int'/></xs:sequence></xs:complexType></xs:element>",
        &[
            ("<parcel><weight>12</weight></parcel>", true),
            ("<parcel><weight>heavy</weight></parcel>", false),
        ],
    );
    for bad in [
        "<xs:complexType name='BadGlobal'><xs:element name='weight' type='xs:int'/></xs:complexType>",
        "<xs:element name='parcel'><xs:complexType><xs:element name='weight' type='xs:int'/></xs:complexType></xs:element>",
    ] {
        assert!(build(bad).is_err(), "{bad}");
    }
}

/// SR-05 (XSD 1.1 Part 1 §§3.4.2, 3.16.2): local inline `<xs:complexType>` and
/// `<xs:simpleType>` must be anonymous (forbidding `name`, `abstract`, `final`, `block`).
#[test]
fn schema_representation_rejects_named_or_top_level_attrs_on_local_types() {
    check(
        "<xs:element name='shelf'><xs:complexType><xs:sequence><xs:element name='code'>\
         <xs:simpleType><xs:restriction base='xs:string'><xs:minLength value='2'/></xs:restriction></xs:simpleType>\
         </xs:element></xs:sequence></xs:complexType></xs:element>",
        &[
            ("<shelf><code>AB</code></shelf>", true),
            ("<shelf><code>A</code></shelf>", false),
        ],
    );
    for bad in [
        "<xs:element name='shelf'><xs:complexType name='InlineShelf'/></xs:element>",
        "<xs:element name='shelf'><xs:complexType abstract='true'/></xs:element>",
        "<xs:element name='shelf'><xs:complexType final='restriction'/></xs:element>",
        "<xs:element name='shelf'><xs:complexType block='extension'/></xs:element>",
        "<xs:element name='code'><xs:simpleType name='InlineCode'><xs:restriction base='xs:string'/></xs:simpleType></xs:element>",
        "<xs:element name='code'><xs:simpleType final='restriction'><xs:restriction base='xs:string'/></xs:simpleType></xs:element>",
        "<xs:element name='item' type='xs:anyType'><xs:alternative test=\"@k = 'a'\"><xs:complexType name='InlineAlt'/></xs:alternative></xs:element>",
    ] {
        assert!(build(bad).is_err(), "{bad}");
    }
}

/// SR-06 (XSD 1.1 Part 1 §3.15.2 & Appendix A): multiple `<xs:annotation>`
/// children may appear between top-level declarations. The types, element and
/// attribute group tested here permit at most one leading `<xs:annotation>`.
#[test]
fn schema_representation_enforces_annotation_cardinality_and_position() {
    check(
        "<xs:annotation><xs:documentation>Header</xs:documentation></xs:annotation>\
         <xs:simpleType name='SkuCode'><xs:annotation/><xs:restriction base='xs:string'><xs:minLength value='3'/></xs:restriction></xs:simpleType>\
         <xs:annotation><xs:documentation>Middle</xs:documentation></xs:annotation>\
         <xs:attributeGroup name='AuditAttrs'><xs:annotation/><xs:attribute name='rev' type='xs:int'/></xs:attributeGroup>\
         <xs:element name='sku'><xs:annotation/><xs:complexType><xs:annotation/>\
           <xs:simpleContent><xs:extension base='SkuCode'><xs:attributeGroup ref='AuditAttrs'/></xs:extension></xs:simpleContent>\
         </xs:complexType></xs:element>\
         <xs:annotation><xs:documentation>Footer</xs:documentation></xs:annotation>",
        &[("<sku rev='1'>ABC</sku>", true), ("<sku rev='1'>AB</sku>", false)],
    );
    for bad in [
        "<xs:simpleType name='T'><xs:annotation/><xs:annotation/><xs:restriction base='xs:string'/></xs:simpleType>",
        "<xs:element name='e' type='xs:string'><xs:annotation/><xs:annotation/></xs:element>",
        "<xs:attributeGroup name='G'><xs:annotation/><xs:annotation/><xs:attribute name='a' type='xs:string'/></xs:attributeGroup>",
        "<xs:complexType name='C'><xs:annotation/><xs:annotation/><xs:sequence/></xs:complexType>",
        "<xs:simpleType name='T'><xs:restriction base='xs:string'/><xs:annotation/></xs:simpleType>",
        "<xs:annotation><xs:annotation/></xs:annotation>",
    ] {
        assert!(build(bad).is_err(), "{bad}");
    }
}

/// SR-07 (XSD 1.1 Part 1 §3.15.2 & Appendix A): allowed attributes, foreign
/// namespace attributes, and child constraints on annotation elements.
#[test]
fn schema_representation_validates_annotation_attributes_and_children() {
    check(
        "<xs:annotation id='ann-root' p:meta='v1'>\
           <xs:documentation xml:lang='en' source='urn:docs:catalog' p:role='summary'>Notes</xs:documentation>\
           <xs:appinfo source='urn:app:catalog' p:engine='indexer'><p:hint>fast</p:hint></xs:appinfo>\
         </xs:annotation><xs:element name='book' type='xs:string'/>",
        &[("<book>Dune</book>", true)],
    );
    for bad in [
        "<xs:annotation foo='1'/>",
        "<xs:annotation xs:foo='1'/>",
        "<xs:annotation><xs:documentation foo='1'>hi</xs:documentation></xs:annotation>",
        "<xs:annotation><xs:documentation id='d1'>hi</xs:documentation></xs:annotation>",
        "<xs:annotation><xs:documentation xs:source='urn:x'>hi</xs:documentation></xs:annotation>",
        "<xs:annotation><xs:appinfo foo='1'>hi</xs:appinfo></xs:annotation>",
        "<xs:annotation><xs:appinfo id='a1'>hi</xs:appinfo></xs:annotation>",
        "<xs:annotation><xs:element name='x' type='xs:string'/></xs:annotation>",
        "<xs:annotation><p:note>disallowed</p:note></xs:annotation>",
        "<xs:annotation>stray text</xs:annotation>",
    ] {
        assert!(build(bad).is_err(), "{bad}");
    }
}

/// SR-08 (XSD 1.1 Part 1 §§3.15.2, 3.17.6.2): default-namespace XHTML inside
/// `<xs:documentation>` must not pollute schema QName lookup or import scope.
#[test]
fn schema_representation_xhtml_in_documentation_does_not_pollute_qnames() {
    let docs = "<xs:annotation>\
        <xs:documentation><div xmlns='http://www.w3.org/1999/xhtml'><p>Library notes</p></div></xs:documentation>\
        <xs:documentation xmlns='http://www.w3.org/1999/xhtml'><p>Second block</p></xs:documentation>\
    </xs:annotation>";
    let v = build_schema(
        "targetNamespace='urn:test:library' xmlns='urn:test:library' elementFormDefault='qualified'",
        &format!(
            "{docs}<xs:element name='isbn' type='xs:string'/>\
             <xs:element name='catalog'><xs:complexType><xs:sequence><xs:element ref='isbn'/></xs:sequence></xs:complexType></xs:element>"
        ),
    )
    .unwrap();
    assert!(v
        .validate(&parse("<catalog xmlns='urn:test:library'><isbn>978-0</isbn></catalog>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<catalog xmlns='urn:test:library'><other/></catalog>").unwrap())
        .is_empty());

    // Negative control: same documentation with an unimported default-ns ref still fails.
    assert!(build_schema(
        "targetNamespace='urn:test:library' xmlns='urn:test:other'",
        &format!(
            "{docs}<xs:element name='catalog'><xs:complexType><xs:sequence><xs:element ref='isbn'/></xs:sequence></xs:complexType></xs:element>"
        ),
    )
    .is_err());
}

/// SR-09 checks that only the unqualified `type` attribute declares the
/// element's type. On the instance, `xsi:type` selects a type for validation.
#[test]
fn schema_representation_ignores_xsi_type_attribute_on_schema_element_decl() {
    let v = build_schema(
        "xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'",
        "<xs:simpleType name='NonEmptyCode'><xs:restriction base='xs:string'><xs:minLength value='1'/></xs:restriction></xs:simpleType>\
         <xs:element name='item' xsi:type='NonEmptyCode'/>",
    )
    .unwrap();
    assert!(v.validate(&parse("<item/>").unwrap()).is_empty());
    assert!(!v
        .validate(
            &parse("<item xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xsi:type='NonEmptyCode'/>").unwrap()
        )
        .is_empty());
    assert!(v
        .validate(
            &parse("<item xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance' xsi:type='NonEmptyCode'>ok</item>").unwrap()
        )
        .is_empty());
}

/// SR-10 (XSD 1.1 Part 1 §3.1.2, ADR 0022): local rebinding of the default
/// namespace to `XS_NAMESPACE` inside a compositor resolves unprefixed built-in
/// type names (and unprefixed XSD elements) within that scope only.
#[test]
fn schema_representation_local_default_namespace_rebind_to_xsd() {
    let v = build_schema(
        "",
        "<xs:element name='invoice'><xs:complexType>\
           <xs:sequence xmlns='http://www.w3.org/2001/XMLSchema'>\
             <xs:element name='customer' type='string'/>\
             <element name='issued' type='date'/>\
           </xs:sequence></xs:complexType></xs:element>",
    )
    .unwrap();
    assert!(v
        .validate(
            &parse("<invoice><customer>Ada</customer><issued>2025-01-15</issued></invoice>")
                .unwrap()
        )
        .is_empty());
    assert!(!v
        .validate(
            &parse("<invoice><customer>Ada</customer><issued>not-a-date</issued></invoice>")
                .unwrap()
        )
        .is_empty());

    // Outside the rebound compositor, unprefixed type='date' must NOT resolve to xs:date.
    let v_out = build_schema("", "<xs:element name='issued' type='date'/>").unwrap();
    let errs = v_out.validate(&parse("<issued>2025-01-15</issued>").unwrap());
    assert!(
        errs.iter()
            .any(|e| e.message.contains("Type 'date' not found")),
        "expected unresolved type error outside rebound sequence, got {errs:?}"
    );
}

/// SR-11 (XSD 1.1 Part 2 §3.3.2): schema boolean attributes normalize XML
/// whitespace around `true`/`false`/`0`/`1`, apply normalized semantics at
/// validation time, and reject non-lexical spellings.
#[test]
fn schema_representation_normalizes_boolean_attributes() {
    let v = build_schema(
        "defaultAttributes='DefaultMeta'",
        "<xs:attributeGroup name='DefaultMeta'><xs:attribute name='req' type='xs:string' use='required'/></xs:attributeGroup>\
         <xs:complexType name='MixedBase' mixed=' 1 ' defaultAttributesApply=' 0 '>\
           <xs:sequence><xs:element name='tag' type='xs:string' minOccurs='0'/></xs:sequence>\
         </xs:complexType>\
         <xs:element name='abstractItem' type='xs:string' abstract=' true '/>\
         <xs:element name='envelope' abstract='&#x9;false&#xA;'>\
           <xs:complexType defaultAttributesApply=' 0 '><xs:sequence>\
             <xs:element name='note' type='xs:int' nillable=' true '/>\
             <xs:element name='summary'><xs:complexType mixed=' true ' defaultAttributesApply='&#xA;0&#x9;'>\
               <xs:complexContent mixed=' 1 '><xs:extension base='MixedBase'>\
                 <xs:attribute name='lang' type='xs:string' inheritable=' 1 '/>\
               </xs:extension></xs:complexContent>\
             </xs:complexType></xs:element>\
           </xs:sequence></xs:complexType>\
         </xs:element>\
         <xs:simpleType name='BoundedCode'><xs:restriction base='xs:string'><xs:maxLength value='4' fixed=' true '/></xs:restriction></xs:simpleType>",
    )
    .unwrap();
    assert!(v
        .validate(
            &parse("<envelope xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><note xsi:nil='true'/><summary lang='en'>free text <tag>ok</tag> tail</summary></envelope>").unwrap()
        )
        .is_empty());
    assert!(!v
        .validate(&parse("<envelope><note>NaN</note><summary>hi</summary></envelope>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<abstractItem>x</abstractItem>").unwrap())
        .is_empty());

    for bad in [
        "<xs:element name='e' type='xs:int' nillable='True'/>",
        "<xs:element name='e' type='xs:int' nillable='yes'/>",
        "<xs:element name='e' type='xs:int' abstract='FALSE'/>",
        "<xs:complexType name='C' mixed='2'/>",
        "<xs:element name='e' type='xs:int' nillable='\u{00A0}true'/>",
        "<xs:complexType name='C' mixed=' 1 '><xs:complexContent mixed=' 0 '><xs:extension base='xs:anyType'/></xs:complexContent></xs:complexType>",
        "<xs:simpleType name='Base'><xs:restriction base='xs:string'><xs:maxLength value='4' fixed=' true '/></xs:restriction></xs:simpleType>\
         <xs:simpleType name='Tight'><xs:restriction base='Base'><xs:maxLength value='2'/></xs:restriction></xs:simpleType>",
    ] {
        assert!(build(bad).is_err(), "{bad}");
    }
}

/// SR-12 (XSD 1.1 Part 1 Appendix A): optional `id` and `version` attributes on
/// `<xs:schema>` are accepted, schema `id` values are unique NCNames per schema
/// document (after XML whitespace trimming), and foreign documentation IDs do
/// not collide with schema IDs.
#[test]
fn schema_representation_schema_id_and_version_uniqueness() {
    let v = build_schema(
        "id='catalog-v1' version='1.0'",
        "<xs:annotation id='ann-1'><xs:documentation>\
           <div xmlns='http://www.w3.org/1999/xhtml' id='catalog-v1'>Notes</div>\
         </xs:documentation></xs:annotation>\
         <xs:element id='el-1' name='entry' type='xs:string'/>",
    )
    .unwrap();
    assert!(v.validate(&parse("<entry>ok</entry>").unwrap()).is_empty());

    for (root_attrs, body) in [
        (
            "id='s1'",
            "<xs:element id='s1' name='entry' type='xs:string'/>",
        ),
        (
            "id='s1'",
            "<xs:element id=' s1 ' name='entry' type='xs:string'/>",
        ),
        ("id='s1'", "<xs:annotation id='s1'/>"),
        ("id='1invalid'", ""),
        ("id='bad:id'", ""),
        ("id=''", ""),
    ] {
        assert!(
            build_schema(root_attrs, body).is_err(),
            "{root_attrs} {body}"
        );
    }
}

/// SR-13 (XML 1.0 §2.3, XSD 1.1 Part 1 §3.3.2): non-ASCII Unicode element names
/// in UTF-8 text via `parse` and in BOM-prefixed UTF-8 and UTF-16 bytes via `parse_bytes`.
#[test]
fn schema_representation_unicode_element_names_and_declared_encodings() {
    let utf8_schema = "<?xml version='1.0' encoding='UTF-8'?>\
        <xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>\
        <xs:element name='résumé'><xs:complexType><xs:sequence>\
          <xs:element name='entrée' type='xs:string'/>\
          <xs:element name='データ' type='xs:int'/>\
        </xs:sequence></xs:complexType></xs:element></xs:schema>";
    let v = XsdValidator::from_schema(&parse(utf8_schema).unwrap()).unwrap();
    assert!(v
        .validate(&parse("<résumé><entrée>café</entrée><データ>42</データ></résumé>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<résume><entrée>café</entrée><データ>42</データ></résume>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<résumé><entree>café</entree><データ>42</データ></résumé>").unwrap())
        .is_empty());

    let mut utf8_bom = vec![0xEFu8, 0xBBu8, 0xBFu8];
    utf8_bom.extend_from_slice(utf8_schema.as_bytes());
    let v_bom = XsdValidator::from_schema(&uppsala::parse_bytes(&utf8_bom).unwrap()).unwrap();
    assert!(v_bom
        .validate(&parse("<résumé><entrée>café</entrée><データ>42</データ></résumé>").unwrap())
        .is_empty());

    let u16_schema = "<?xml version='1.0' encoding='UTF-16'?><xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:element name='résumé' type='xs:string'/></xs:schema>";
    for (le, bom) in [(true, [0xFFu8, 0xFEu8]), (false, [0xFEu8, 0xFFu8])] {
        let enc = |s: &str| {
            let mut out = bom.to_vec();
            for u in s.encode_utf16() {
                out.extend_from_slice(&if le { u.to_le_bytes() } else { u.to_be_bytes() });
            }
            out
        };
        let v16 =
            XsdValidator::from_schema(&uppsala::parse_bytes(&enc(u16_schema)).unwrap()).unwrap();
        assert!(v16
            .validate(
                &uppsala::parse_bytes(&enc(
                    "<?xml version='1.0' encoding='UTF-16'?><résumé>ok</résumé>"
                ))
                .unwrap()
            )
            .is_empty());
        assert!(!v16
            .validate(
                &uppsala::parse_bytes(&enc(
                    "<?xml version='1.0' encoding='UTF-16'?><résume>ok</résume>"
                ))
                .unwrap()
            )
            .is_empty());
    }

    let latin1_raw = b"<?xml version='1.0' encoding='ISO-8859-1'?>\
        <xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>\
        <xs:element name='entr\xe9e' type='xs:string'/></xs:schema>";
    assert!(matches!(
        uppsala::parse_bytes(latin1_raw),
        Err(uppsala::XmlError::WellFormedness(_))
    ));
}

/// SR-14 (XML 1.0 §2.8, ADRs 0004 & 0007): benign `<!DOCTYPE xs:schema ...>`
/// internal subsets build and validate normally, while malformed XML, external
/// entities, and entity-expansion bombs fail at the `schema-xml` parse stage.
#[test]
fn schema_representation_doctype_policy_and_schema_xml_stage() {
    let with_doctype = "<?xml version='1.0' encoding='UTF-8'?>\
        <!DOCTYPE xs:schema [ <!ENTITY catalogNs 'urn:test:catalog'> ]>\
        <xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='&catalogNs;' elementFormDefault='qualified'>\
          <xs:element name='item' type='xs:int'/>\
        </xs:schema>";
    let v = XsdValidator::from_schema(&parse(with_doctype).unwrap()).unwrap();
    assert!(v
        .validate(&parse("<item xmlns='urn:test:catalog'>7</item>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<item xmlns='urn:test:catalog'>bad</item>").unwrap())
        .is_empty());

    assert!(matches!(
        parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:element name='a'>"),
        Err(uppsala::XmlError::WellFormedness(_) | uppsala::XmlError::UnexpectedEof)
    ));
    assert!(parse(
        "<!DOCTYPE xs:schema [ <!ENTITY ext SYSTEM 'file:///etc/passwd'> ]>\
         <xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:annotation><xs:documentation>&ext;</xs:documentation></xs:annotation></xs:schema>"
    )
    .is_err());
    assert!(parse(
        "<!DOCTYPE xs:schema [\
           <!ENTITY a '01234567890123456789012345678901234567890123456789'>\
           <!ENTITY b '&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;'>\
           <!ENTITY c '&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;'>\
           <!ENTITY d '&c;&c;&c;&c;&c;&c;&c;&c;&c;&c;'>\
           <!ENTITY e '&d;&d;&d;&d;&d;&d;&d;&d;&d;&d;'>\
           <!ENTITY f '&e;&e;&e;&e;&e;&e;&e;&e;&e;&e;'>\
         ]><xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:annotation><xs:documentation>&f;</xs:documentation></xs:annotation></xs:schema>"
    )
    .is_err());
}

/// SR-15 (XSD 1.1 Part 1 §5.2): malformed XML instances fail at `instance-xml`
/// (`uppsala::parse`) before `XsdValidator::validate`, whereas well-formed
/// schema-invalid instances reach `XsdValidator::validate`.
#[test]
fn schema_representation_separates_malformed_instance_from_validation_errors() {
    let v = build("<xs:element name='count' type='xs:int'/>").unwrap();
    assert!(v.validate(&parse("<count>42</count>").unwrap()).is_empty());
    assert!(!v
        .validate(&parse("<count>forty-two</count>").unwrap())
        .is_empty());

    for malformed in [
        "<count>42",
        "<count>42</wrong>",
        "<count a='1' a='2'>42</count>",
    ] {
        let err = parse(malformed).expect_err(malformed);
        assert!(
            matches!(
                err,
                uppsala::XmlError::WellFormedness(_)
                    | uppsala::XmlError::UnexpectedEof
                    | uppsala::XmlError::Parse(_)
            ),
            "expected parse-stage error for {malformed}, got {err:?}"
        );
    }
}
