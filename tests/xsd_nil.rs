//! XSD 1.1 Part 1 §§3.3.4 and 3.4.4.2. Nilling suppresses value and
//! content-model checks, while attributes, types and keys still apply.

use uppsala::{parse, XsdValidator};

const XSI: &str = "xmlns:i='http://www.w3.org/2001/XMLSchema-instance' xmlns:xs='http://www.w3.org/2001/XMLSchema'";

fn validator(declarations: &str) -> XsdValidator {
    let schema = format!(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{declarations}</xs:schema>"
    );
    XsdValidator::from_schema(&parse(&schema).unwrap()).unwrap()
}

#[test]
fn nilled_content_distinguishes_characters_from_markup() {
    let v = validator(
        r#"<xs:element name="v" type="xs:int" nillable="true"/>
           <xs:element name="r"><xs:complexType>
             <xs:sequence><xs:element ref="v"/></xs:sequence>
           </xs:complexType></xs:element>"#,
    );
    for (body, valid) in [
        ("<!--comment--><?proc data?>", true),
        ("<![CDATA[]]>", true),
        ("<![CDATA[ ]]>", false),
        ("&#xA;", false),
        ("<child/>", false),
        ("1", false),
    ] {
        let xml = format!("<r {XSI}><v i:nil='1'>{body}</v></r>");
        let errors = v.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn xsi_exemption_applies_only_to_the_four_builtin_attributes() {
    let v = validator(
        r#"<xs:element name="v" type="xs:string" nillable="true"/>
           <xs:element name="r" nillable="true"><xs:complexType/></xs:element>
           <xs:element name="w" nillable="true"><xs:complexType>
             <xs:anyAttribute processContents="skip"/>
           </xs:complexType></xs:element>"#,
    );
    for (name, attr, valid) in [
        ("v", "i:extra='1'", false),
        ("r", "i:extra='1'", false),
        ("w", "i:extra='1'", true),
        (
            "v",
            "i:type='xs:string' i:noNamespaceSchemaLocation='a.xsd'",
            true,
        ),
        ("r", "i:schemaLocation='urn:test a.xsd'", true),
    ] {
        for nil in ["false", "true"] {
            let xml = format!("<{name} {XSI} i:nil='{nil}' {attr}/>");
            let errors = v.validate(&parse(&xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
        }
    }
}

#[test]
fn simple_nilled_elements_still_check_identity_constraints() {
    let v = validator(
        r#"<xs:simpleType name="S"><xs:restriction base="xs:string"/></xs:simpleType>
           <xs:element name="v" type="xs:string" nillable="true">
             <xs:key name="needId"><xs:selector xpath="."/><xs:field xpath="@id"/></xs:key>
           </xs:element>"#,
    );
    for ty in ["xs:string", "S"] {
        let xml = format!("<v {XSI} i:nil='true' i:type='{ty}'/>");
        let errors = v.validate(&parse(&xml).unwrap());
        assert!(
            errors.iter().any(|e| e.message.contains("needId")),
            "{xml} {errors:?}"
        );
    }
}

#[test]
fn abstract_governing_types_require_a_concrete_override() {
    let v = validator(
        r#"<xs:complexType name="Base" abstract=" 1 "/>
           <xs:complexType name="Child"><xs:complexContent>
             <xs:extension base="Base"/>
           </xs:complexContent></xs:complexType>
           <xs:element name="r" type="Base" nillable="true"/>
           <xs:element name="any" nillable="true"/>"#,
    );
    for (name, attr, valid) in [
        ("r", "", false),
        ("r", "i:type='Base'", false),
        ("r", "i:type='Child'", true),
        ("any", "i:type='Base'", false),
        ("any", "i:type='Child'", true),
    ] {
        for nil in ["true", "false"] {
            let xml = format!("<{name} {XSI} i:nil='{nil}' {attr}/>");
            let errors = v.validate(&parse(&xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
        }
    }
}

#[test]
fn invalid_overrides_still_check_the_declared_type() {
    let v = validator(
        r#"<xs:complexType name="Base" block="extension">
             <xs:attribute name="id" type="xs:int" use="required"/>
           </xs:complexType>
           <xs:complexType name="Derived"><xs:complexContent>
             <xs:extension base="Base"/>
           </xs:complexContent></xs:complexType>
           <xs:element name="r" type="Base" nillable="true"/>"#,
    );
    for ty in [
        "xs:int",
        "Derived",
        "undefined",
        "p:unknown",
        "bad:name:",
        ":Base",
        "",
    ] {
        let xml = format!("<r {XSI} i:nil='true' i:type='{ty}'/>");
        let errors = v.validate(&parse(&xml).unwrap());
        assert_eq!(errors.len(), 2, "{xml} {errors:?}");
        assert!(
            errors[1].message.contains("Required attribute 'id'"),
            "{xml} {errors:?}"
        );
    }
}

/// XSD §3.3.4.6 allows an instance-specified type to govern an otherwise
/// undeclared element. Without a declaration xsi:nil cannot make it nilled.
#[test]
fn undeclared_root_needs_a_governing_type() {
    let v = validator(
        r#"<xs:complexType name="Record">
             <xs:attribute name="id" type="xs:int" use="required"/>
           </xs:complexType>"#,
    );
    for (attr, body, valid) in [
        ("", "", false),
        ("i:type='xs:int'", "2", true),
        ("i:type='xs:int'", "bad", false),
        ("i:type='xs:int' i:nil='true'", "", false),
        ("i:type='Record' id='4'", "", true),
        ("i:type='Record'", "", false),
        ("i:type='Missing'", "", false),
    ] {
        let xml = format!("<r {XSI} {attr}>{body}</r>");
        let errors = v.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

#[test]
fn wildcard_checks_known_types_and_lax_descendants_unless_skipped() {
    for group in ["sequence", "choice", "all"] {
        for mode in ["strict", "lax", "skip"] {
            let v = validator(&format!(
                r#"<xs:attribute name="id" type="xs:int"/>
                   <xs:element name="known" type="xs:int"/>
                   <xs:element name="r"><xs:complexType>
                     <xs:{group}><xs:any processContents="{mode}"/></xs:{group}>
                   </xs:complexType></xs:element>"#
            ));
            for (child, valid) in [
                ("<n/>", mode != "strict"),
                ("<n i:type='xs:int'>2</n>", true),
                ("<n i:type='xs:int'>bad</n>", mode == "skip"),
                ("<n i:type='missing'/>", mode == "skip"),
                ("<n i:nil='bad'/>", mode == "skip"),
                ("<n><known>bad</known></n>", mode == "skip"),
                ("<n id='bad'/>", mode == "skip"),
                ("<n i:type='xs:anyType' id='bad'/>", mode == "skip"),
            ] {
                let xml = format!("<r {XSI}>{child}</r>");
                let errors = v.validate(&parse(&xml).unwrap());
                assert_eq!(errors.is_empty(), valid, "{group} {mode} {xml} {errors:?}");
            }
        }
    }
}
