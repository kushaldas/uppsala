//! XSD schema parsing — converts a parsed DOM tree of an XSD document into
//! the internal type/element/attribute/group declarations used by the validator.
//!
//! ## Key functions
//!
//! | Function | Purpose |
//! |----------|---------|
//! | `parse_element_decl` | Top-level or local `<xs:element>` → `ElementDecl` |
//! | `parse_identity_constraints` | `<xs:key>`, `<xs:unique>`, `<xs:keyref>` on an element |
//! | `resolve_type_name` | QName → `TypeRef` (built-in or named) |
//! | `parse_builtin_type` | Local name → `BuiltInType` variant |
//! | `parse_complex_type` | `<xs:complexType>` → `TypeDef::Complex` |
//! | `parse_any_attribute` | `<xs:anyAttribute>` → `AttributeWildcard` |
//! | `parse_attribute_group_def` | `<xs:attributeGroup>` definition |
//! | `parse_model_group_def` | `<xs:group>` definition (sequence/choice/all) |
//! | `strip_prefix` | Removes namespace prefix from a QName string |
//! | `parse_particles` | Children of a compositor → `Vec<Particle>` |
//! | `parse_attribute_decl` | `<xs:attribute>` → `AttributeDecl` |
//! | `parse_simple_type` | `<xs:simpleType>` → `TypeDef::Simple` (with facets, list detection) |

use std::collections::HashMap;

use crate::dom::{Document, NodeId, NodeKind};
use crate::error::{XmlError, XmlResult};
use crate::namespace::build_resolver_for_node;

use super::types::{
    AttributeDecl, AttributeGroupDef, AttributeWildcard, BuiltInType, ComplexTypeDef, ContentModel,
    ElementDecl, Facet, IdentityConstraint, IdentityConstraintKind, IdentityUse, MaxOccurs,
    ModelGroupDef, ModelGroupRef, NamespaceConstraint, Particle, ParticleKind, ProcessContents,
    SimpleTypeDef, TypeDef, TypeRef, WhiteSpaceHandling,
};
use super::SchemaAttributes;
use super::{is_xs_element, XS_NAMESPACE};

fn is_true(value: &str) -> bool {
    matches!(
        value.trim_matches(crate::parser::is_xml_whitespace),
        "true" | "1"
    )
}

/// Retain the schema bindings even when the value's type is resolved later.
/// A QName prefix can denote a different namespace in the instance document.
fn parse_value_constraint(
    doc: &Document,
    node: NodeId,
    elem: &crate::dom::Element,
) -> Option<Box<super::types::ValueConstraint>> {
    let fixed = elem.schema_attribute("fixed");
    let value = fixed.or_else(|| elem.schema_attribute("default"))?;
    Some(Box::new(schema_value(doc, node, value, fixed.is_some())))
}

/// Each enumeration literal also has its own schema namespace context.
fn schema_value(
    doc: &Document,
    node: NodeId,
    value: &str,
    is_fixed: bool,
) -> super::types::ValueConstraint {
    super::types::ValueConstraint {
        is_fixed,
        text: value.to_string(),
        qnames: value
            .split(crate::parser::is_xml_whitespace)
            .filter(|token| !token.is_empty())
            .map(|token| resolve_qname(doc, node, token, "value constraint").ok())
            .collect(),
    }
}

/// Parse a top-level or local `<xs:element>` declaration into an `ElementDecl`.
///
/// Handles:
/// - `name`, `type`, `form`, `nillable`, `block`, `abstract`
/// - Inline `<xs:complexType>` or `<xs:simpleType>` children
/// - `substitutionGroup` attribute resolution
/// - Identity constraint children (`xs:key`, `xs:unique`, `xs:keyref`)
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_element_decl(
    doc: &Document,
    node: NodeId,
    target_ns: &Option<String>,
    local_elem_ns: &Option<String>,
    schema_target_ns: &Option<String>,
    attribute_groups: &HashMap<(Option<String>, String), AttributeGroupDef>,
    model_groups: &HashMap<(Option<String>, String), ModelGroupDef>,
    block_default_ext: bool,
    block_default_rst: bool,
) -> XmlResult<ElementDecl> {
    let elem = doc
        .element(node)
        .ok_or_else(|| XmlError::validation("Expected element node for element declaration"))?;

    let name = elem
        .schema_attribute("name")
        .ok_or_else(|| XmlError::validation("Element declaration missing 'name' attribute"))?
        .to_string();

    // Determine effective namespace based on form attribute
    let effective_ns = if let Some(ns) = elem.schema_attribute("targetNamespace") {
        Some(ns.to_string())
    } else {
        match elem.schema_attribute("form") {
            Some("qualified") => schema_target_ns.clone(),
            Some("unqualified") => None,
            _ => target_ns.clone(), // Use default (from elementFormDefault)
        }
    };

    if doc.parent(node) == doc.document_element() {
        forbid_occurrences(elem)?;
    }

    let nillable = elem.schema_attribute("nillable").is_some_and(is_true);
    // Parse block attribute (or use blockDefault)
    let (block_ext, block_rst) = if let Some(block) = elem.schema_attribute("block") {
        let mut ext = false;
        let mut rst = false;
        for token in block.split_whitespace() {
            match token {
                "extension" => ext = true,
                "restriction" => rst = true,
                "#all" => {
                    ext = true;
                    rst = true;
                }
                _ => {}
            }
        }
        (ext, rst)
    } else {
        (block_default_ext, block_default_rst)
    };

    let parse_type = |id| -> XmlResult<TypeRef> {
        let host = doc.element(id).unwrap();
        if let Some(type_name) = host.schema_attribute("type") {
            return resolve_type_name(doc, id, type_name, "type");
        }
        for child in doc.children_iter(id) {
            let Some(e) = doc.element(child).filter(|e| is_xs_element(e)) else {
                continue;
            };
            let td = match e.name.local_name.as_ref() {
                "complexType" => parse_complex_type(
                    doc,
                    child,
                    local_elem_ns,
                    schema_target_ns,
                    schema_target_ns,
                    attribute_groups,
                    model_groups,
                    block_default_ext,
                    block_default_rst,
                )?,
                "simpleType" => parse_simple_type(doc, child)?,
                _ => continue,
            };
            return Ok(TypeRef::Inline(std::sync::Arc::new(td)));
        }
        Ok(TypeRef::BuiltIn(BuiltInType::AnyType))
    };
    let type_ref = parse_type(node)?;
    let mut alternatives = Vec::new();
    for child in doc.children_iter(node) {
        let Some(alt) = doc
            .element(child)
            .filter(|e| e.matches_name_ns(XS_NAMESPACE, "alternative"))
        else {
            continue;
        };
        let test = alt
            .schema_attribute("test")
            .map(|_| super::assertion::XPathTest::parse(doc, child))
            .transpose()?;
        alternatives.push(super::types::TypeAlternative {
            test,
            ty: parse_type(child)?,
        });
    }

    let schema = doc.document_element().and_then(|id| doc.element(id));
    let blocks = |key, default, token| {
        elem.schema_attribute(key)
            .or_else(|| schema.and_then(|s| s.schema_attribute(default)))
            .is_some_and(|s| {
                s.split_ascii_whitespace()
                    .any(|t| t == "#all" || t == token)
            })
    };
    let substitution_heads = elem
        .schema_attribute("substitutionGroup")
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(|head| resolve_qname(doc, node, head, "substitutionGroup"))
        .collect::<XmlResult<Vec<_>>>()?;
    let inherit_head_type = !substitution_heads.is_empty()
        && elem.schema_attribute("type").is_none()
        && matches!(type_ref, TypeRef::BuiltIn(BuiltInType::AnyType));

    Ok(ElementDecl {
        origin: std::sync::Arc::new(()),
        name,
        namespace: effective_ns,
        type_ref,
        alternatives,
        nillable,
        block_extension: block_ext,
        block_restriction: block_rst,
        is_ref: false,
        substitution_heads,
        inherit_head_type,
        block_substitution: blocks("block", "blockDefault", "substitution"),
        final_extension: blocks("final", "finalDefault", "extension"),
        final_restriction: blocks("final", "finalDefault", "restriction"),
        is_abstract: elem.schema_attribute("abstract").is_some_and(is_true),
        value_constraint: parse_value_constraint(doc, node, elem),
        identity_constraints: parse_identity_constraints(doc, node, schema_target_ns)?,
    })
}

/// Parse identity constraints (`xs:key`, `xs:unique`, `xs:keyref`) from an element declaration.
///
/// Each constraint has a `name`, a `selector` XPath, one or more `field` XPaths,
/// and an optional `refer` attribute (for `xs:keyref`).
fn parse_identity_constraints(
    doc: &Document,
    elem_node: NodeId,
    schema_target_ns: &Option<String>,
) -> XmlResult<Vec<IdentityUse>> {
    let mut constraints = Vec::new();
    for child in doc.children_iter(elem_node) {
        let Some(elem) = doc.element(child).filter(|e| is_xs_element(e)) else {
            continue;
        };
        let kind = match elem.name.local_name.as_ref() {
            "key" => IdentityConstraintKind::Key,
            "unique" => IdentityConstraintKind::Unique,
            "keyref" => IdentityConstraintKind::KeyRef,
            _ => continue,
        };
        if let Some(reference) = elem.schema_attribute("ref") {
            constraints.push(IdentityUse::Reference(
                resolve_qname(doc, child, reference, "ref")?,
                kind,
            ));
            continue;
        }
        let name = elem
            .schema_attribute("name")
            .ok_or_else(|| XmlError::validation("Identity constraint requires a name or ref"))?;
        let refer = elem
            .schema_attribute("refer")
            .map(|s| resolve_qname(doc, child, s, "refer"))
            .transpose()?;
        if refer.is_some() != (kind == IdentityConstraintKind::KeyRef) {
            return Err(XmlError::validation(
                "Only keyref requires a refer attribute",
            ));
        }
        let mut selector = None;
        let mut fields = Vec::new();
        let mut field_namespaces = Vec::new();
        for gc in doc.children_iter(child) {
            let Some(host) = doc.element(gc).filter(|e| is_xs_element(e)) else {
                continue;
            };
            let field = match host.name.local_name.as_ref() {
                "annotation" if selector.is_none() => continue,
                "selector" if selector.is_none() => false,
                "field" if selector.is_some() => true,
                _ => {
                    return Err(XmlError::validation(
                        "Expected a selector followed by fields",
                    ))
                }
            };
            let expression = host.schema_attribute("xpath").unwrap_or("");
            let ns = xpath_namespaces(doc, gc);
            super::identity::check_xpath(expression, &ns, field)?;
            if field {
                fields.push(expression.to_string());
                field_namespaces.push(ns);
            } else {
                selector = Some((expression.to_string(), ns));
            }
        }
        let (selector, selector_namespaces) =
            selector.ok_or_else(|| XmlError::validation("Identity constraint missing selector"))?;
        if fields.is_empty() {
            return Err(XmlError::validation("Identity constraint missing fields"));
        }
        constraints.push(IdentityUse::Definition(Box::new(IdentityConstraint {
            origin: std::sync::Arc::new(()),
            name: (schema_target_ns.clone(), name.to_string()),
            kind,
            selector,
            fields,
            refer,
            selector_namespaces,
            field_namespaces,
        })));
    }
    Ok(constraints)
}

pub(super) fn xpath_namespaces(doc: &Document, node: NodeId) -> HashMap<String, String> {
    let resolver = build_resolver_for_node(doc, node);
    let mut namespaces: HashMap<_, _> = resolver
        .in_scope_namespaces()
        .into_iter()
        .filter(|(prefix, _)| !prefix.is_empty())
        .map(|(prefix, uri)| (prefix.to_string(), uri.to_string()))
        .collect();
    // §3.13.2 gives the host selector/field precedence over the schema.
    // The empty key holds the XPath default for element name tests only.
    let schema = doc.document_element().and_then(|id| doc.element(id));
    let default = doc
        .element(node)
        .and_then(|e| e.schema_attribute("xpathDefaultNamespace"))
        .or_else(|| schema.and_then(|e| e.schema_attribute("xpathDefaultNamespace")));
    let uri = match default.map(str::trim) {
        Some("##defaultNamespace") => resolver.resolve_default().map(|uri| uri.as_ref()),
        Some("##targetNamespace") => schema.and_then(|e| e.schema_attribute("targetNamespace")),
        Some("##local") | None => None,
        uri => uri,
    };
    if let Some(uri) = uri.filter(|uri| !uri.is_empty()) {
        namespaces.insert(String::new(), uri.to_string());
    }
    namespaces
}

/// Resolve a QName attribute (`type`, `base`, or `itemType`) on an XSD
/// declaration or derivation element to an expanded `(namespace_uri, local_name)`
/// pair.
///
/// Strips surrounding XML whitespace (`#x20`, `#x9`, `#xD`, `#xA`) per QName
/// whitespace-collapse semantics. Prefixed QNames must resolve against
/// in-scope namespace declarations; undeclared prefixes fail closed with a
/// validation error. Unprefixed QNames resolve to the in-scope default
/// namespace, or `None` (no namespace) when no default namespace is bound
/// (chameleon includes requalify `None` references during composition).
pub(super) fn resolve_qname(
    doc: &Document,
    node: NodeId,
    qname: &str,
    attr_name: &str,
) -> XmlResult<(Option<String>, String)> {
    let trimmed = qname.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    if trimmed.is_empty() {
        return Err(XmlError::validation(format!(
            "Empty {} QName '{}'",
            attr_name, qname
        )));
    }
    let resolver = build_resolver_for_node(doc, node);
    if let Some(colon) = trimmed.find(':') {
        let prefix = &trimmed[..colon];
        let local = &trimmed[colon + 1..];
        if prefix.is_empty() || local.is_empty() || local.contains(':') {
            return Err(XmlError::validation(format!(
                "Invalid {} QName '{}'",
                attr_name, qname
            )));
        }
        let ns_uri = resolver.resolve(prefix).ok_or_else(|| {
            XmlError::validation(format!(
                "Undeclared namespace prefix '{}' in {} QName '{}'",
                prefix, attr_name, qname
            ))
        })?;
        Ok((Some(ns_uri.to_string()), local.to_string()))
    } else {
        let ns_uri = resolver
            .resolve_default()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        Ok((ns_uri, trimmed.to_string()))
    }
}

/// An unprefixed reference in a chameleon document acquires the
/// including namespace together with the group declaration (§4.2.3).
pub(super) fn resolve_group_name(
    doc: &Document,
    node: NodeId,
    name: &str,
    target: &Option<String>,
) -> XmlResult<(Option<String>, String)> {
    let mut key = resolve_qname(doc, node, name, "ref")?;
    if key.0.is_none()
        && doc
            .document_element()
            .and_then(|id| doc.element(id))
            .and_then(|e| e.schema_attribute("targetNamespace"))
            .is_none()
    {
        key.0 = target.clone();
    }
    Ok(key)
}

/// Resolve a type QName attribute (`type` or `base`) to a `TypeRef`.
///
/// Resolves the expanded QName against in-scope namespace declarations first
/// and recognizes built-in XSD types only when the resolved namespace is
/// `XS_NAMESPACE`. Otherwise returns `TypeRef::Named(ns_uri, local)`.
pub(super) fn resolve_type_name(
    doc: &Document,
    node: NodeId,
    type_name: &str,
    attr_name: &str,
) -> XmlResult<TypeRef> {
    let (ns_uri, local) = resolve_qname(doc, node, type_name, attr_name)?;
    if ns_uri.as_deref() == Some(XS_NAMESPACE) {
        if let Some(bt) = parse_builtin_type(&local) {
            return Ok(TypeRef::BuiltIn(bt));
        }
    }
    Ok(TypeRef::Named(ns_uri, local))
}

/// Map a local type name to the corresponding `BuiltInType` variant.
///
/// Returns `None` if the name does not match any XSD built-in type.
pub(super) fn parse_builtin_type(name: &str) -> Option<BuiltInType> {
    match name {
        "string" => Some(BuiltInType::String),
        "boolean" => Some(BuiltInType::Boolean),
        "decimal" => Some(BuiltInType::Decimal),
        "float" => Some(BuiltInType::Float),
        "double" => Some(BuiltInType::Double),
        "integer" => Some(BuiltInType::Integer),
        "long" => Some(BuiltInType::Long),
        "int" => Some(BuiltInType::Int),
        "short" => Some(BuiltInType::Short),
        "byte" => Some(BuiltInType::Byte),
        "nonNegativeInteger" => Some(BuiltInType::NonNegativeInteger),
        "positiveInteger" => Some(BuiltInType::PositiveInteger),
        "nonPositiveInteger" => Some(BuiltInType::NonPositiveInteger),
        "negativeInteger" => Some(BuiltInType::NegativeInteger),
        "unsignedLong" => Some(BuiltInType::UnsignedLong),
        "unsignedInt" => Some(BuiltInType::UnsignedInt),
        "unsignedShort" => Some(BuiltInType::UnsignedShort),
        "unsignedByte" => Some(BuiltInType::UnsignedByte),
        "dateTime" => Some(BuiltInType::DateTime),
        "date" => Some(BuiltInType::Date),
        "time" => Some(BuiltInType::Time),
        "duration" => Some(BuiltInType::Duration),
        "gYear" => Some(BuiltInType::GYear),
        "gYearMonth" => Some(BuiltInType::GYearMonth),
        "gMonth" => Some(BuiltInType::GMonth),
        "gMonthDay" => Some(BuiltInType::GMonthDay),
        "gDay" => Some(BuiltInType::GDay),
        "hexBinary" => Some(BuiltInType::HexBinary),
        "base64Binary" => Some(BuiltInType::Base64Binary),
        "anyURI" => Some(BuiltInType::AnyURI),
        "QName" => Some(BuiltInType::QName),
        "normalizedString" => Some(BuiltInType::NormalizedString),
        "token" => Some(BuiltInType::Token),
        "language" => Some(BuiltInType::Language),
        "Name" => Some(BuiltInType::Name),
        "NCName" => Some(BuiltInType::NCName),
        "ID" => Some(BuiltInType::ID),
        "IDREF" => Some(BuiltInType::IDREF),
        "IDREFS" => Some(BuiltInType::IDREFS),
        "NMTOKEN" => Some(BuiltInType::NMTOKEN),
        "NMTOKENS" => Some(BuiltInType::NMTOKENS),
        "NOTATION" => Some(BuiltInType::NOTATION),
        "ENTITY" => Some(BuiltInType::ENTITY),
        "ENTITIES" => Some(BuiltInType::ENTITIES),
        "anyType" => Some(BuiltInType::AnyType),
        "anySimpleType" => Some(BuiltInType::AnySimpleType),
        _ => None,
    }
}

/// Occurrences belong to the referencing particle, never to a global
/// declaration or a named group's compositor (XSD 1.1 Part 1, Appendix A).
fn forbid_occurrences(elem: &crate::dom::Element) -> XmlResult<()> {
    for name in ["minOccurs", "maxOccurs"] {
        if elem.schema_attribute(name).is_some() {
            return Err(XmlError::validation(format!(
                "{name} is prohibited on xs:{} in this context",
                elem.name.local_name
            )));
        }
    }
    Ok(())
}

/// Canonical digits of an xs:nonNegativeInteger, including signed zero.
fn occurrence_digits<'a>(name: &str, value: &'a str) -> XmlResult<&'a str> {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || (value.starts_with('-') && !digits.bytes().all(|b| b == b'0'))
    {
        return Err(XmlError::validation(format!(
            "Invalid {name} value '{value}'"
        )));
    }
    let digits = digits.trim_start_matches('0');
    Ok(if digits.is_empty() { "0" } else { digits })
}

/// Compare the full integer values before capping counts at u64::MAX. No
/// document can have that many children, but schema bounds can be larger
/// and must still satisfy Particle Correct (§3.9.6.1).
pub(super) fn occurrence_bounds(elem: &crate::dom::Element) -> XmlResult<(u64, MaxOccurs)> {
    let bound = |name| elem.schema_attribute(name).unwrap_or("1");
    let min = occurrence_digits("minOccurs", bound("minOccurs"))?;
    let max = match bound("maxOccurs") {
        "unbounded" => MaxOccurs::Unbounded,
        value => {
            let max = occurrence_digits("maxOccurs", value)?;
            if (min.len(), min) > (max.len(), max) {
                return Err(XmlError::validation("minOccurs exceeds maxOccurs"));
            }
            MaxOccurs::Bounded(max.parse().unwrap_or(u64::MAX))
        }
    };
    if elem.name.local_name == "all" && !matches!(max, MaxOccurs::Bounded(0 | 1)) {
        return Err(XmlError::validation("xs:all maxOccurs must be 0 or 1"));
    }
    Ok((min.parse().unwrap_or(u64::MAX), max))
}

/// Build a compositor from its child particles and occurrence attributes.
fn compositor(
    elem: &crate::dom::Element,
    min: u64,
    max: MaxOccurs,
    particles: Vec<Particle>,
) -> ContentModel {
    match elem.name.local_name.as_ref() {
        "sequence" => ContentModel::Sequence(particles, min, max),
        "choice" => ContentModel::Choice(particles, min, max),
        "all" => ContentModel::All(particles, min),
        _ => unreachable!("expected a compositor"),
    }
}

/// Parse a `<xs:complexType>` element into a `TypeDef::Complex`.
///
/// Handles direct compositor children (`sequence`, `choice`, `all`),
/// `group` references, `attribute`/`attributeGroup`/`anyAttribute`,
/// and `simpleContent`/`complexContent` with `extension`/`restriction`.
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_complex_type(
    doc: &Document,
    node: NodeId,
    local_elem_ns: &Option<String>,
    target_ns: &Option<String>,
    schema_target_ns: &Option<String>,
    attribute_groups: &HashMap<(Option<String>, String), AttributeGroupDef>,
    model_groups: &HashMap<(Option<String>, String), ModelGroupDef>,
    block_default_ext: bool,
    block_default_rst: bool,
) -> XmlResult<TypeDef> {
    let elem = doc
        .element(node)
        .ok_or_else(|| XmlError::validation("Expected element node for complexType"))?;

    let name = elem.schema_attribute("name").map(|s| s.to_string());
    let mut mixed = elem.schema_attribute("mixed").is_some_and(is_true);
    let mut assertions = Vec::new();

    // Parse block attribute on complexType (or use blockDefault)
    let (block_ext, block_rst) = if let Some(block) = elem.schema_attribute("block") {
        let mut ext = false;
        let mut rst = false;
        for token in block.split_whitespace() {
            match token {
                "extension" => ext = true,
                "restriction" => rst = true,
                "#all" => {
                    ext = true;
                    rst = true;
                }
                _ => {}
            }
        }
        (ext, rst)
    } else {
        (block_default_ext, block_default_rst)
    };

    let mut content = ContentModel::Empty;
    let mut attributes = Vec::new();
    let mut attribute_wildcard: Option<AttributeWildcard> = None;
    let mut base_type: Option<(Option<String>, String)> = None;
    let mut derived_by_extension: Option<bool> = None;
    let mut extends_any_type = false;
    let mut simple_facets = Vec::new();
    let mut group_ref = None;
    let mut attribute_group_refs: Vec<(Option<String>, String)> = Vec::new();

    // Both direct models and derivations use the same reference bounds.
    let mut parse_model =
        |id, elem: &crate::dom::Element, content: &mut ContentModel| -> XmlResult<()> {
            let (min_occurs, max_occurs) = occurrence_bounds(elem)?;
            // Zero/zero contributes no particle (§§3.7.2, 3.8.2). In an
            // extension this leaves the inherited content unchanged.
            if matches!(max_occurs, MaxOccurs::Bounded(0)) {
                return Ok(());
            }
            if elem.name.local_name == "group" {
                if let Some(name) = elem.schema_attribute("ref") {
                    let reference = ModelGroupRef {
                        key: resolve_group_name(doc, id, name, schema_target_ns)?,
                        min_occurs,
                        max_occurs,
                    };
                    let group = model_groups.get(&reference.key).ok_or_else(|| {
                        XmlError::validation(format!("Unresolved model group '{name}'"))
                    })?;
                    *content = reference.instantiate(group)?;
                    group_ref = Some(reference);
                }
            } else {
                let particles = parse_particles(
                    doc,
                    id,
                    local_elem_ns,
                    schema_target_ns,
                    attribute_groups,
                    model_groups,
                    block_default_ext,
                    block_default_rst,
                )?;
                // §3.4.2 clauses 2.1.2–3 apply after zero/zero particles
                // have been omitted. A required empty choice accepts nothing.
                if particles.is_empty() && (elem.name.local_name != "choice" || min_occurs == 0) {
                    return Ok(());
                }
                *content = compositor(elem, min_occurs, max_occurs, particles);
            }
            Ok(())
        };

    for child in doc.children(node) {
        if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
            if !is_xs_element(child_elem) {
                continue;
            }

            match child_elem.name.local_name.as_ref() {
                "sequence" | "choice" | "all" | "group" => {
                    parse_model(child, child_elem, &mut content)?
                }
                "assert" => assertions.push(super::assertion::XPathTest::parse(doc, child)?),
                "attribute" => {
                    attributes.push(parse_attribute_decl(doc, child, target_ns)?);
                }
                "anyAttribute" => {
                    let new_wc = parse_any_attribute(child_elem, target_ns);
                    // Intersect with existing wildcard if present
                    attribute_wildcard = match attribute_wildcard {
                        Some(existing_wc) => existing_wc.intersect(&new_wc),
                        None => Some(new_wc),
                    };
                }
                "attributeGroup" => {
                    // Resolve attributeGroup ref
                    if let Some(ref_name) = child_elem.schema_attribute("ref") {
                        let local_name = strip_prefix(ref_name);
                        let ref_ns = resolve_ref_namespace(doc, child, ref_name, target_ns);
                        let key = (ref_ns, local_name.to_string());
                        // Track the unresolved reference for potential re-resolution after redefine
                        attribute_group_refs.push(key.clone());
                        if let Some(ag) = attribute_groups.get(&key) {
                            attributes.extend(ag.attributes.iter().cloned());
                            // Merge wildcard: intersect if both have one
                            if let Some(ref ag_wc) = ag.wildcard {
                                attribute_wildcard = match attribute_wildcard {
                                    Some(existing_wc) => existing_wc.intersect(ag_wc),
                                    None => Some(ag_wc.clone()),
                                };
                            }
                        }
                    }
                }
                "simpleContent" | "complexContent" => {
                    if child_elem.name.local_name == "complexContent" {
                        if let Some(value) = child_elem.schema_attribute("mixed") {
                            mixed = is_true(value);
                        }
                    }
                    // Handle extension/restriction
                    for grandchild in doc.children(child) {
                        if let Some(NodeKind::Element(gc_elem)) = doc.node_kind(grandchild) {
                            if !is_xs_element(gc_elem) {
                                continue;
                            }
                            match gc_elem.name.local_name.as_ref() {
                                "extension" | "restriction" => {
                                    let is_extension = gc_elem.name.local_name == "extension";
                                    derived_by_extension = Some(is_extension);
                                    if let Some(base) = gc_elem.schema_attribute("base") {
                                        // Track base type for block checking
                                        let base_ref =
                                            resolve_type_name(doc, grandchild, base, "base")?;
                                        if let TypeRef::Named(ns, ln) = &base_ref {
                                            base_type = Some((ns.clone(), ln.clone()));
                                        }
                                        extends_any_type = is_extension
                                            && matches!(
                                                base_ref,
                                                TypeRef::BuiltIn(BuiltInType::AnyType)
                                            );
                                        content = ContentModel::SimpleContent(Box::new(base_ref));
                                    }
                                    // A complexContent restriction replaces the base
                                    // content model, so one with no model group is
                                    // empty. The base link above still drives
                                    // attribute derivation.
                                    let restricts_complex = !is_extension
                                        && child_elem.name.local_name == "complexContent";
                                    if restricts_complex {
                                        content = ContentModel::Empty;
                                    } else if !is_extension {
                                        // §3.4.2 maps the restriction's facets to
                                        // the simple value, separately from its attributes.
                                        if let TypeDef::Simple(value) =
                                            parse_simple_type(doc, child)?
                                        {
                                            simple_facets = value.facets;
                                        }
                                    }
                                    // Parse attributes and anyAttribute within extension/restriction
                                    let mut local_wildcard: Option<AttributeWildcard> = None;
                                    for gc_child in doc.children(grandchild) {
                                        if let Some(NodeKind::Element(gc_child_elem)) =
                                            doc.node_kind(gc_child)
                                        {
                                            if !is_xs_element(gc_child_elem) {
                                                continue;
                                            }
                                            match gc_child_elem.name.local_name.as_ref() {
                                                "assert" => assertions.push(
                                                    super::assertion::XPathTest::parse(
                                                        doc, gc_child,
                                                    )?,
                                                ),
                                                "attribute" => {
                                                    attributes.push(parse_attribute_decl(
                                                        doc, gc_child, target_ns,
                                                    )?);
                                                }
                                                "anyAttribute" => {
                                                    local_wildcard = Some(parse_any_attribute(
                                                        gc_child_elem,
                                                        target_ns,
                                                    ));
                                                }
                                                "sequence" | "choice" | "all" | "group" => {
                                                    parse_model(
                                                        gc_child,
                                                        gc_child_elem,
                                                        &mut content,
                                                    )?;
                                                }
                                                "attributeGroup" => {
                                                    if let Some(ref_name) =
                                                        gc_child_elem.schema_attribute("ref")
                                                    {
                                                        let ag_local = strip_prefix(ref_name);
                                                        let ag_ns = resolve_ref_namespace(
                                                            doc, gc_child, ref_name, target_ns,
                                                        );
                                                        let key = (ag_ns, ag_local.to_string());
                                                        if let Some(ag) = attribute_groups.get(&key)
                                                        {
                                                            attributes.extend(
                                                                ag.attributes.iter().cloned(),
                                                            );
                                                            if let Some(ref ag_wc) = ag.wildcard {
                                                                local_wildcard =
                                                                    match local_wildcard {
                                                                        Some(existing_wc) => {
                                                                            existing_wc
                                                                                .intersect(ag_wc)
                                                                        }
                                                                        None => Some(ag_wc.clone()),
                                                                    };
                                                            }
                                                        }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    // For extension: wildcard is union of base + derived
                                    // For restriction: wildcard from derived overrides base
                                    // (Base wildcard will be resolved during validation
                                    //  since we don't have access to all types yet)
                                    if is_extension {
                                        // Store the derived wildcard; base wildcard merge
                                        // happens during validation via type resolution
                                        attribute_wildcard = local_wildcard;
                                    } else {
                                        // Restriction: derived wildcard (if present) replaces base
                                        // If no wildcard in restriction, it means no wildcard
                                        attribute_wildcard = local_wildcard;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Section 3.4.2 inserts the default group after all explicit
    // attribute groups. Its QName belongs to the schema root's context.
    if elem
        .schema_attribute("defaultAttributesApply")
        .is_none_or(is_true)
    {
        if let Some(root) = doc.document_element() {
            if let Some(name) = doc
                .element(root)
                .and_then(|e| e.schema_attribute("defaultAttributes"))
            {
                let key = resolve_qname(doc, root, name, "defaultAttributes")?;
                let group = attribute_groups.get(&key).ok_or_else(|| {
                    XmlError::validation(format!("Unknown default attribute group '{name}'"))
                })?;
                if !attribute_group_refs.contains(&key) {
                    attribute_group_refs.push(key);
                    attributes.extend(group.attributes.iter().cloned());
                    if let Some(wc) = &group.wildcard {
                        attribute_wildcard = match attribute_wildcard {
                            Some(current) => current.intersect(wc),
                            None => Some(wc.clone()),
                        };
                    }
                }
            }
        }
    }

    let final_set = elem
        .schema_attribute("final")
        .or_else(|| {
            doc.document_element()
                .and_then(|id| doc.element(id))?
                .schema_attribute("finalDefault")
        })
        .unwrap_or("");
    let prohibits = |method| {
        final_set
            .split_ascii_whitespace()
            .any(|t| t == "#all" || t == method)
    };
    Ok(TypeDef::Complex(ComplexTypeDef {
        final_extension: prohibits("extension"),
        final_restriction: prohibits("restriction"),
        extends_any_type,
        simple_facets,
        name,
        assertions,
        is_abstract: elem.schema_attribute("abstract").is_some_and(is_true),
        content,
        attributes,
        mixed,
        attribute_wildcard,
        base_type,
        derived_by_extension,
        block_extension: block_ext,
        block_restriction: block_rst,
        group_ref,
        attribute_group_refs,
        cache: std::sync::OnceLock::new(),
    }))
}

/// Parse an `xs:anyAttribute` element into an `AttributeWildcard`.
///
/// Handles `processContents` (skip/lax/strict) and `namespace` constraints
/// (`##any`, `##other`, `##local`, `##targetNamespace`, or space-separated URI list).
pub(super) fn parse_any_attribute(
    elem: &crate::dom::Element,
    target_ns: &Option<String>,
) -> AttributeWildcard {
    let process_contents = match elem.schema_attribute("processContents") {
        Some("skip") => ProcessContents::Skip,
        Some("lax") => ProcessContents::Lax,
        Some("strict") => ProcessContents::Strict,
        _ => ProcessContents::Strict, // default per spec
    };

    let namespace_constraint = if let Some(list) = elem.schema_attribute("notNamespace") {
        // Not excludes absent names. AnyExcept allows absent names.
        let mut exclude_local = false;
        let mut excluded = Vec::new();
        for token in list.split_ascii_whitespace() {
            match token {
                "##local" => exclude_local = true,
                "##targetNamespace" => match target_ns {
                    Some(ns) => excluded.push(ns.clone()),
                    None => exclude_local = true,
                },
                ns => excluded.push(ns.to_owned()),
            }
        }
        if exclude_local {
            NamespaceConstraint::Not(excluded)
        } else {
            NamespaceConstraint::AnyExcept(excluded)
        }
    } else {
        match elem.schema_attribute("namespace") {
            None | Some("##any") => NamespaceConstraint::Any,
            Some("##other") => NamespaceConstraint::Other(target_ns.clone()),
            Some("##local") => NamespaceConstraint::Local,
            Some("##targetNamespace") => NamespaceConstraint::TargetNamespace(target_ns.clone()),
            Some(ns_list) => {
                // Space-separated list of URIs, possibly with ##local and ##targetNamespace
                let mut uris = Vec::new();
                for part in ns_list.split_whitespace() {
                    match part {
                        "##local" => uris.push("##local".to_string()),
                        "##targetNamespace" => {
                            uris.push(target_ns.clone().unwrap_or_else(|| "##local".into()));
                        }
                        uri => uris.push(uri.to_string()),
                    }
                }
                NamespaceConstraint::List(uris)
            }
        }
    };

    AttributeWildcard {
        namespace_constraint,
        process_contents,
    }
}

/// Parse a top-level `<xs:attributeGroup>` definition.
///
/// Collects attribute declarations, nested attributeGroup references, and
/// an optional `anyAttribute` wildcard.
pub(super) fn parse_attribute_group_def(
    doc: &Document,
    node: NodeId,
    target_ns: &Option<String>,
    global_attributes: &HashMap<(Option<String>, String), AttributeDecl>,
    attribute_groups: &HashMap<(Option<String>, String), AttributeGroupDef>,
) -> XmlResult<AttributeGroupDef> {
    let mut attributes = Vec::new();
    let mut wildcard: Option<AttributeWildcard> = None;

    for child in doc.children(node) {
        if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
            if !is_xs_element(child_elem) {
                continue;
            }
            match child_elem.name.local_name.as_ref() {
                "attribute" => {
                    let mut attr = parse_attribute_decl(doc, child, target_ns)?;
                    if attr.is_ref {
                        if let Some(global) =
                            global_attributes.get(&(attr.namespace.clone(), attr.name.clone()))
                        {
                            attr.type_ref = global.type_ref.clone();
                        }
                    }
                    attributes.push(attr);
                }
                "attributeGroup" => {
                    // Resolve attributeGroup ref (used in redefine self-references)
                    if let Some(ref_name) = child_elem.schema_attribute("ref") {
                        let local_name = strip_prefix(ref_name);
                        let ref_ns = resolve_ref_namespace(doc, child, ref_name, target_ns);
                        let key = (ref_ns, local_name.to_string());
                        if let Some(ag) = attribute_groups.get(&key) {
                            attributes.extend(ag.attributes.iter().cloned());
                            if let Some(ref ag_wc) = ag.wildcard {
                                wildcard = match wildcard {
                                    Some(existing_wc) => existing_wc.intersect(ag_wc),
                                    None => Some(ag_wc.clone()),
                                };
                            }
                        }
                    }
                }
                "anyAttribute" => {
                    wildcard = Some(parse_any_attribute(child_elem, target_ns));
                }
                _ => {}
            }
        }
    }

    Ok(AttributeGroupDef {
        attributes,
        wildcard,
    })
}

/// Parse a top-level `<xs:group>` definition (model group definition).
///
/// A model group contains exactly one compositor child: `sequence`, `choice`, or `all`.
#[allow(clippy::too_many_arguments)]
pub(super) fn parse_model_group_def(
    doc: &Document,
    node: NodeId,
    local_elem_ns: &Option<String>,
    schema_target_ns: &Option<String>,
    attribute_groups: &HashMap<(Option<String>, String), AttributeGroupDef>,
    model_groups: &HashMap<(Option<String>, String), ModelGroupDef>,
    block_default_ext: bool,
    block_default_rst: bool,
) -> XmlResult<ModelGroupDef> {
    let group = doc
        .element(node)
        .ok_or_else(|| XmlError::validation("Expected xs:group"))?;
    forbid_occurrences(group)?;
    let mut content = None;

    for child in doc.children(node) {
        if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
            if !is_xs_element(child_elem) {
                continue;
            }
            if matches!(
                child_elem.name.local_name.as_ref(),
                "sequence" | "choice" | "all"
            ) {
                if content.is_some() {
                    return Err(XmlError::validation(
                        "Named xs:group requires one compositor",
                    ));
                }
                forbid_occurrences(child_elem)?;
                content = Some(compositor(
                    child_elem,
                    1,
                    MaxOccurs::Bounded(1),
                    parse_particles(
                        doc,
                        child,
                        local_elem_ns,
                        schema_target_ns,
                        attribute_groups,
                        model_groups,
                        block_default_ext,
                        block_default_rst,
                    )?,
                ));
            }
        }
    }

    let content =
        content.ok_or_else(|| XmlError::validation("Named xs:group requires one compositor"))?;
    Ok(ModelGroupDef { content })
}

/// Strip namespace prefix from a QName (e.g., `"xs:string"` → `"string"`).
pub(super) fn strip_prefix(qname: &str) -> &str {
    match qname.find(':') {
        Some(pos) => &qname[pos + 1..],
        None => qname,
    }
}

/// Resolve the namespace URI for a QName `ref=` attribute at an XSD node.
///
/// For prefixed refs (e.g. `"b:foo"`) the prefix is resolved against the
/// in-scope namespace declarations on the `ref`-bearing node — typically the
/// foreign namespace introduced via `xs:import`. For unprefixed refs the
/// fallback namespace (usually the schema's `targetNamespace`) is returned.
///
/// Used by element references. Attribute and model group references are resolved
/// as QNames by `resolve_qname`, including their in-scope default namespace.
pub(super) fn resolve_ref_namespace(
    doc: &Document,
    node: NodeId,
    ref_name: &str,
    fallback_ns: &Option<String>,
) -> Option<String> {
    match ref_name.find(':') {
        Some(colon_idx) => {
            let prefix = &ref_name[..colon_idx];
            build_resolver_for_node(doc, node)
                .resolve(prefix)
                .map(|uri| uri.to_string())
        }
        None => fallback_ns.clone(),
    }
}

/// Parse the children of a compositor (`sequence`, `choice`, `all`) into a
/// vector of `Particle` values.
///
/// Handles nested `element`, `sequence`, `choice`, `group` references, and `any` wildcards.
#[allow(clippy::too_many_arguments)]
fn parse_particles(
    doc: &Document,
    node: NodeId,
    local_elem_ns: &Option<String>,
    schema_target_ns: &Option<String>,
    attribute_groups: &HashMap<(Option<String>, String), AttributeGroupDef>,
    model_groups: &HashMap<(Option<String>, String), ModelGroupDef>,
    block_default_ext: bool,
    block_default_rst: bool,
) -> XmlResult<Vec<Particle>> {
    let mut particles = Vec::new();
    let in_all = doc
        .element(node)
        .is_some_and(|e| e.name.local_name == "all");

    for child in doc.children(node) {
        if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
            if !is_xs_element(child_elem) {
                continue;
            }

            let kind = child_elem.name.local_name.as_ref();
            if kind == "annotation" {
                continue;
            }
            if kind == "all" || (in_all && matches!(kind, "choice" | "sequence")) {
                return Err(XmlError::validation(
                    "Invalid nested compositor involving xs:all",
                ));
            }
            let (min_occurs, max_occurs) = occurrence_bounds(child_elem)?;
            if in_all
                && kind == "group"
                && (min_occurs != 1 || !matches!(max_occurs, MaxOccurs::Bounded(1)))
            {
                return Err(XmlError::validation(
                    "A group reference inside xs:all must occur exactly once",
                ));
            }
            if matches!(max_occurs, MaxOccurs::Bounded(0)) {
                continue;
            }

            match kind {
                "element" => {
                    // Check if this is an element reference (<element ref="..."/>)
                    if let Some(ref_name) = child_elem.schema_attribute("ref") {
                        let local_name = strip_prefix(ref_name);
                        // Prefixed refs resolve via the in-scope namespace
                        // declarations on the `<xs:element>` node (typically
                        // a foreign namespace introduced via xs:import);
                        // unprefixed refs fall back to the schema's target
                        // namespace. Routed through the same helper as every
                        // other `ref=` site in this module.
                        let ref_ns = resolve_ref_namespace(doc, child, ref_name, schema_target_ns);
                        particles.push(Particle {
                            kind: ParticleKind::Element(ElementDecl {
                                origin: std::sync::Arc::new(()),
                                name: local_name.to_string(),
                                namespace: ref_ns,
                                type_ref: TypeRef::BuiltIn(BuiltInType::AnyType),
                                alternatives: Vec::new(),
                                nillable: false,
                                block_extension: block_default_ext,
                                block_restriction: block_default_rst,
                                is_ref: true,
                                substitution_heads: Vec::new(),
                                inherit_head_type: false,
                                block_substitution: false,
                                final_extension: false,
                                final_restriction: false,
                                is_abstract: false,
                                value_constraint: None,
                                identity_constraints: Vec::new(),
                            }),
                            min_occurs,
                            max_occurs,
                        });
                    } else {
                        let decl = parse_element_decl(
                            doc,
                            child,
                            local_elem_ns,
                            local_elem_ns,
                            schema_target_ns,
                            attribute_groups,
                            model_groups,
                            block_default_ext,
                            block_default_rst,
                        )?;
                        particles.push(Particle {
                            kind: ParticleKind::Element(decl),
                            min_occurs,
                            max_occurs,
                        });
                    }
                }
                "sequence" => {
                    let sub = parse_particles(
                        doc,
                        child,
                        local_elem_ns,
                        schema_target_ns,
                        attribute_groups,
                        model_groups,
                        block_default_ext,
                        block_default_rst,
                    )?;
                    particles.push(Particle {
                        kind: ParticleKind::Sequence(sub),
                        min_occurs,
                        max_occurs,
                    });
                }
                "choice" => {
                    let sub = parse_particles(
                        doc,
                        child,
                        local_elem_ns,
                        schema_target_ns,
                        attribute_groups,
                        model_groups,
                        block_default_ext,
                        block_default_rst,
                    )?;
                    particles.push(Particle {
                        kind: ParticleKind::Choice(sub),
                        min_occurs,
                        max_occurs,
                    });
                }
                "group" => {
                    if let Some(ref_name) = child_elem.schema_attribute("ref") {
                        let key = resolve_group_name(doc, child, ref_name, schema_target_ns)?;
                        let mg = model_groups.get(&key).ok_or_else(|| {
                            XmlError::validation(format!("Unresolved model group '{ref_name}'"))
                        })?;
                        // All Group Limited (§3.8.6.2) allows only all
                        // groups within all groups. The required 1..1
                        // reference lets their members interleave freely.
                        if in_all != matches!(mg.content, ContentModel::All(..)) {
                            return Err(XmlError::validation(
                                "Incompatible xs:all group reference",
                            ));
                        }
                        match &mg.content {
                            ContentModel::Sequence(ps, _, _) => {
                                particles.push(Particle {
                                    kind: ParticleKind::Sequence(ps.clone()),
                                    min_occurs,
                                    max_occurs,
                                });
                            }
                            ContentModel::Choice(ps, _, _) => {
                                particles.push(Particle {
                                    kind: ParticleKind::Choice(ps.clone()),
                                    min_occurs,
                                    max_occurs,
                                });
                            }
                            ContentModel::All(ps, _) => particles.extend(ps.iter().cloned()),
                            _ => {}
                        }
                    }
                }
                "any" => {
                    // Parse xs:any element wildcard — reuse same namespace/processContents
                    // parsing logic as xs:anyAttribute
                    let wc = parse_any_attribute(child_elem, schema_target_ns);
                    particles.push(Particle {
                        kind: ParticleKind::Any {
                            namespace_constraint: wc.namespace_constraint,
                            process_contents: wc.process_contents,
                        },
                        min_occurs,
                        max_occurs,
                    });
                }
                _ => {}
            }
        }
    }

    Ok(particles)
}

/// Whether a local `name=` attribute declaration is namespace-qualified.
///
/// Per XSD Part 1 §3.2.2, a local attribute use takes the schema target
/// namespace when its `form` attribute is `qualified`, or when `form` is
/// absent and the enclosing `xs:schema` sets `attributeFormDefault="qualified"`.
fn local_attribute_is_qualified(doc: &Document, node: NodeId) -> bool {
    if let Some(NodeKind::Element(elem)) = doc.node_kind(node) {
        // Match parse_element_decl: only an explicit qualified/unqualified
        // overrides the schema default; unknown form values fall through.
        match elem.schema_attribute("form") {
            Some("qualified") => return true,
            Some("unqualified") => return false,
            _ => {}
        }
    }
    let mut current = doc.parent(node);
    while let Some(ancestor) = current {
        if let Some(NodeKind::Element(e)) = doc.node_kind(ancestor) {
            if is_xs_element(e) && e.name.local_name == "schema" {
                return e.schema_attribute("attributeFormDefault") == Some("qualified");
            }
        }
        current = doc.parent(ancestor);
    }
    false
}

/// Parse an `<xs:attribute>` declaration into an `AttributeDecl`.
///
/// Handles both `name` and `ref` attributes, inline `<xs:simpleType>` children,
/// `use` (required/prohibited), and `default` or `fixed` value constraints.
pub(super) fn parse_attribute_decl(
    doc: &Document,
    node: NodeId,
    schema_target_ns: &Option<String>,
) -> XmlResult<AttributeDecl> {
    let elem = doc
        .element(node)
        .ok_or_else(|| XmlError::validation("Expected element node for attribute declaration"))?;

    // Handle <attribute ref="..."/> — create a placeholder decl with the ref name
    let (name, namespace, is_ref, qualified) = if let Some(n) = elem.schema_attribute("name") {
        let qualified = local_attribute_is_qualified(doc, node);
        let namespace = if let Some(ns) = elem.schema_attribute("targetNamespace") {
            Some(ns.to_string())
        } else if qualified {
            schema_target_ns.clone()
        } else {
            None
        };
        (n.to_string(), namespace, false, qualified)
    } else if let Some(ref_name) = elem.schema_attribute("ref") {
        let (ns, name) = resolve_qname(doc, node, ref_name, "ref")?;
        (name, ns, true, false)
    } else {
        return Err(XmlError::validation(
            "Attribute declaration missing 'name' or 'ref' attribute",
        ));
    };

    let type_ref = if let Some(type_name) = elem.schema_attribute("type") {
        resolve_type_name(doc, node, type_name, "type")?
    } else {
        // Check for inline simpleType child
        let mut found_inline = None;
        for child in doc.children(node) {
            if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
                if is_xs_element(child_elem) && child_elem.name.local_name == "simpleType" {
                    found_inline = Some(TypeRef::Inline(std::sync::Arc::new(parse_simple_type(
                        doc, child,
                    )?)));
                    break;
                }
            }
        }
        found_inline.unwrap_or(TypeRef::BuiltIn(BuiltInType::String))
    };

    let required = elem.schema_attribute("use") == Some("required");
    let prohibited = elem.schema_attribute("use") == Some("prohibited");

    Ok(AttributeDecl {
        origin: std::sync::Arc::new(()),
        name,
        namespace,
        type_ref,
        required,
        inheritable: elem.schema_attribute("inheritable").map(is_true),
        value_constraint: parse_value_constraint(doc, node, elem),
        prohibited,
        is_ref,
        qualified,
    })
}

/// Parse an `<xs:simpleType>` declaration into a `TypeDef::Simple`.
///
/// Handles:
/// - `<xs:union>` with named members followed by inline simple types
/// - `<xs:list itemType="...">` or inline `<xs:list><xs:simpleType>`
/// - `<xs:restriction base="...">` — resolves built-in or user-defined base types
/// - Inline `<xs:simpleType>` base within restriction (no `base` attribute)
/// - All facets: length, minLength, maxLength, pattern, enumeration, min/maxInclusive,
///   min/maxExclusive, totalDigits, fractionDigits, whiteSpace
/// - Derived list types: NMTOKENS, IDREFS, ENTITIES
pub(super) fn parse_simple_type(doc: &Document, node: NodeId) -> XmlResult<TypeDef> {
    let elem = doc
        .element(node)
        .ok_or_else(|| XmlError::validation("Expected element node for simpleType"))?;

    let name = elem.schema_attribute("name").map(|s| s.to_string());
    let mut base = BuiltInType::String;
    let mut facets = Vec::new();
    let mut is_list = false;
    let mut union_members = None;
    let final_set = elem
        .schema_attribute("final")
        .or_else(|| {
            doc.document_element()
                .and_then(|id| doc.element(id))?
                .schema_attribute("finalDefault")
        })
        .unwrap_or("");
    let blocks = |method| {
        final_set
            .split_ascii_whitespace()
            .any(|token| token == "#all" || token == method)
    };
    let mut item_type = None;
    let mut inline_item = None;
    let mut item_type_ref: Option<(Option<String>, String)> = None;
    // Store non-builtin base type expanded QName for post-build resolution.
    let mut base_type_ref: Option<(Option<String>, String)> = None;

    for child in doc.children(node) {
        if let Some(NodeKind::Element(child_elem)) = doc.node_kind(child) {
            if !is_xs_element(child_elem) {
                continue;
            }
            if child_elem.name.local_name == "union" {
                let mut members = Vec::new();
                if let Some(names) = child_elem.schema_attribute("memberTypes") {
                    for qname in names.split_ascii_whitespace() {
                        members.push(resolve_type_name(doc, child, qname, "memberTypes")?);
                    }
                }
                for id in doc.children_iter(child) {
                    if doc
                        .element(id)
                        .is_some_and(|e| is_xs_element(e) && e.name.local_name == "simpleType")
                    {
                        members.push(TypeRef::Inline(std::sync::Arc::new(parse_simple_type(
                            doc, id,
                        )?)));
                    }
                }
                union_members = Some(Box::new(super::types::UnionMembers::Local(
                    std::sync::Arc::new(members),
                )));
            } else if child_elem.name.local_name == "list" {
                // This is a list type
                is_list = true;
                if let Some(item_type_name) = child_elem.schema_attribute("itemType") {
                    let (item_ns, local) = resolve_qname(doc, child, item_type_name, "itemType")?;
                    if item_ns.as_deref() == Some(XS_NAMESPACE) {
                        if let Some(bt) = parse_builtin_type(&local) {
                            item_type = Some(bt);
                        } else {
                            item_type = None;
                            item_type_ref = Some((item_ns, local));
                        }
                    } else {
                        // User-defined item type — preserve expanded QName and
                        // do not install a String fallback.
                        item_type = None;
                        item_type_ref = Some((item_ns, local));
                    }
                } else {
                    // Check for inline <simpleType> child as list item type
                    for inner_child in doc.children(child) {
                        if let Some(NodeKind::Element(inner_elem)) = doc.node_kind(inner_child) {
                            if is_xs_element(inner_elem)
                                && inner_elem.name.local_name == "simpleType"
                            {
                                if let TypeDef::Simple(inner_st) =
                                    parse_simple_type(doc, inner_child)?
                                {
                                    inline_item = Some(Box::new(inner_st));
                                }
                                break;
                            }
                        }
                    }
                }
            } else if child_elem.name.local_name == "restriction" {
                if let Some(base_name) = child_elem.schema_attribute("base") {
                    let (base_ns, local) = resolve_qname(doc, child, base_name, "base")?;
                    if base_ns.as_deref() == Some(XS_NAMESPACE) {
                        if let Some(bt) = parse_builtin_type(&local) {
                            if matches!(local.as_str(), "NMTOKENS" | "IDREFS" | "ENTITIES") {
                                is_list = true;
                                item_type = match local.as_str() {
                                    "NMTOKENS" => Some(BuiltInType::NMTOKEN),
                                    "IDREFS" => Some(BuiltInType::IDREF),
                                    "ENTITIES" => Some(BuiltInType::ENTITY),
                                    _ => None,
                                };
                            }
                            base = bt;
                        } else {
                            base_type_ref = Some((base_ns, local));
                        }
                    } else {
                        // User-defined base type — preserve expanded QName for resolution.
                        base_type_ref = Some((base_ns, local));
                    }
                } else {
                    // No base attribute — check for inline <simpleType> child as base type
                    for inner_child in doc.children(child) {
                        if let Some(NodeKind::Element(inner_elem)) = doc.node_kind(inner_child) {
                            if is_xs_element(inner_elem)
                                && inner_elem.name.local_name == "simpleType"
                            {
                                if let TypeDef::Simple(inner_st) =
                                    parse_simple_type(doc, inner_child)?
                                {
                                    base = inner_st.base;
                                    is_list = inner_st.is_list;
                                    union_members = inner_st.union_members;
                                    item_type = inner_st.item_type;
                                    inline_item = inner_st.inline_item;
                                    base_type_ref = inner_st.base_type_ref;
                                    item_type_ref = inner_st.item_type_ref;
                                    facets.extend(inner_st.facets);
                                }
                                break;
                            }
                        }
                    }
                }

                // Parse this restriction's own facets separately before
                // combining with any inherited inline-base facets so sibling
                // `<enumeration>` elements merge with each other without
                // merging into an inherited `Facet::Enumeration`.
                let mut own_facets = Vec::new();
                for facet_child in doc.children(child) {
                    if let Some(NodeKind::Element(facet_elem)) = doc.node_kind(facet_child) {
                        if !is_xs_element(facet_elem) {
                            continue;
                        }
                        let value = facet_elem.schema_attribute("value").unwrap_or("");
                        let value = match facet_elem.name.local_name.as_ref() {
                            "minLength" | "maxLength" | "length" | "totalDigits"
                            | "fractionDigits" | "whiteSpace" => {
                                value.trim_matches(crate::parser::is_xml_whitespace)
                            }
                            _ => value,
                        }
                        .to_string();

                        match facet_elem.name.local_name.as_ref() {
                            "minLength" => {
                                if let Ok(n) = value.parse() {
                                    own_facets.push(Facet::MinLength(n));
                                }
                            }
                            "maxLength" => {
                                if let Ok(n) = value.parse() {
                                    own_facets.push(Facet::MaxLength(n));
                                }
                            }
                            "length" => {
                                if let Ok(n) = value.parse() {
                                    own_facets.push(Facet::Length(n));
                                }
                            }
                            "pattern" => {
                                own_facets.push(Facet::Pattern(value));
                            }
                            "enumeration" => {
                                let value = schema_value(doc, facet_child, &value, false);
                                // Collect all sibling enumerations in this restriction step
                                if let Some(Facet::Enumeration(ref mut vals)) = own_facets
                                    .iter_mut()
                                    .find(|f| matches!(f, Facet::Enumeration(_)))
                                {
                                    vals.push(value);
                                } else {
                                    own_facets.push(Facet::Enumeration(vec![value]));
                                }
                            }
                            "minInclusive" => own_facets.push(Facet::MinInclusive(value)),
                            "maxInclusive" => own_facets.push(Facet::MaxInclusive(value)),
                            "minExclusive" => own_facets.push(Facet::MinExclusive(value)),
                            "maxExclusive" => own_facets.push(Facet::MaxExclusive(value)),
                            "totalDigits" => {
                                if let Ok(n) = value.parse() {
                                    own_facets.push(Facet::TotalDigits(n));
                                }
                            }
                            "fractionDigits" => {
                                if let Ok(n) = value.parse() {
                                    own_facets.push(Facet::FractionDigits(n));
                                }
                            }
                            "whiteSpace" => {
                                own_facets.push(Facet::WhiteSpace(match value.as_str() {
                                    "preserve" => WhiteSpaceHandling::Preserve,
                                    "replace" => WhiteSpaceHandling::Replace,
                                    "collapse" => WhiteSpaceHandling::Collapse,
                                    _ => WhiteSpaceHandling::Preserve,
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                facets.extend(own_facets);
            }
        }
    }

    Ok(TypeDef::Simple(SimpleTypeDef {
        name,
        base,
        facets,
        is_list,
        union_members,
        contains_list: is_list,
        final_union: blocks("union"),
        final_list: blocks("list"),
        final_restriction: blocks("restriction"),
        item_type,
        inline_item,
        base_type_ref,
        item_type_ref,
    }))
}
