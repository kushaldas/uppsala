//! XML representation constraints that must run before building components.
//!
//! Once attributes have been defaulted and definitions put into hash maps,
//! conflicting alternatives and duplicate declarations can no longer be seen.
//! Check each source document, including composed modules, while its original
//! namespace bindings and parent relationships are available.

use std::collections::HashSet;

use crate::dom::{Document, Element, NodeId};
use crate::error::{XmlError, XmlResult};
use crate::parser::is_xml_whitespace;
use crate::writer::{is_valid_xml_ncname, is_valid_xml_qname};

use super::{is_xs_element, SchemaAttributes, XSI_NAMESPACE, XS_NAMESPACE};

/// Check the document in source order without recursing on schema depth.
///
/// Validate the spelling of component references in each source document
/// before resolving names against its namespace bindings and imports.
/// Annotation payloads are application data even when they contain XSD examples.
pub(super) fn check_document(
    doc: &Document,
    root: NodeId,
    inherited_target: Option<&str>,
) -> XmlResult<()> {
    let schema = doc.element(root).unwrap();
    // Chameleon inclusion assigns the effective namespace before
    // checking import and local declaration constraints (§4.2.3).
    let declared = schema.schema_attribute("targetNamespace");
    let target = declared.or(inherited_target);
    let chameleon = inherited_target.filter(|_| declared.is_none());
    // Section 3.17.6.2 checks the document *using* a component QName.
    // Other modules may supply locations, but cannot grant import scope.
    let imports: HashSet<_> = doc
        .children_iter(root)
        .filter_map(|id| doc.element(id))
        .filter(|e| is_xs_element(e) && e.name.local_name == "import")
        .map(|e| e.schema_attribute("namespace"))
        .collect();
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    let mut pending = vec![(root, "")];
    while let Some((node, parent)) = pending.pop() {
        let elem = doc.element(node).unwrap();
        let kind = elem.name.local_name.as_ref();
        let attr = |name| elem.schema_attribute(name);
        let global = matches!(parent, "schema" | "redefine" | "override");
        let error = |why: &str| {
            XmlError::validation(format!("xs:{kind} at line {}: {why}", doc.node_line(node)))
        };
        if let Some(id) = attr("id") {
            if !is_valid_xml_ncname(id) || !ids.insert(id) {
                return Err(error("invalid or duplicate schema ID"));
            }
        }
        for a in &elem.attributes {
            if let Some(ns) = a.name.namespace_uri.as_deref() {
                if ns == XS_NAMESPACE {
                    return Err(error("unexpected attribute in the schema namespace"));
                }
                continue;
            }
            let key = a.name.local_name.as_ref();
            if !allowed_attribute(kind, global, key) {
                return Err(error(&format!("attribute '{key}' is not allowed here")));
            }
            let value = a.value.trim_matches(is_xml_whitespace);
            let valid = match key {
                "abstract"
                | "mixed"
                | "nillable"
                | "inheritable"
                | "defaultAttributesApply"
                | "appliesToEmpty" => matches!(value, "true" | "false" | "0" | "1"),
                "form" | "elementFormDefault" | "attributeFormDefault" => {
                    matches!(value, "qualified" | "unqualified")
                }
                "use" => matches!(value, "optional" | "required" | "prohibited"),
                "processContents" => matches!(value, "strict" | "lax" | "skip"),
                // Check the whole value before the token loop shared with
                // QName lists. Group lookup can be skipped entirely when
                // every complex type sets defaultAttributesApply to false.
                "type" | "base" | "ref" | "refer" | "itemType" | "defaultAttributes" => {
                    is_valid_xml_qname(value)
                }
                "targetNamespace" => {
                    !value.is_empty() && value != crate::namespace::XMLNS_NAMESPACE
                }
                "namespace" if kind == "import" => {
                    !value.is_empty() && value != crate::namespace::XMLNS_NAMESPACE
                }
                "mode" => {
                    matches!(value, "interleave" | "suffix")
                        || (kind == "openContent" && value == "none")
                }
                "block" | "blockDefault" | "final" | "finalDefault" => {
                    value == "#all"
                        || crate::parser::xml_tokens(value).all(|token| match token {
                            "restriction" | "extension" => true,
                            "substitution" => {
                                key == "blockDefault" || key == "block" && kind == "element"
                            }
                            "list" | "union" => {
                                key == "finalDefault" || key == "final" && kind == "simpleType"
                            }
                            _ => false,
                        })
                }
                "namespace" | "notNamespace" if matches!(kind, "any" | "anyAttribute") => {
                    key == "namespace" && matches!(value, "##other" | "##any")
                        || crate::parser::xml_tokens(value).all(|ns| {
                            !ns.starts_with("##") || matches!(ns, "##targetNamespace" | "##local")
                        })
                }
                "fixed" if facet(kind) => matches!(value, "true" | "false" | "0" | "1"),
                _ => true,
            };
            if !valid {
                return Err(error(&format!("invalid {key} value '{value}'")));
            }
            if matches!(
                key,
                "type"
                    | "base"
                    | "ref"
                    | "refer"
                    | "itemType"
                    | "memberTypes"
                    | "substitutionGroup"
                    | "defaultAttributes"
            ) {
                for qname in crate::parser::xml_tokens(value) {
                    let (ns, _) = super::parser::resolve_qname(doc, node, qname, key)?;
                    // Unqualified component references in a chameleon source
                    // acquire the including namespace before resolution.
                    let ns = ns.as_deref().or(chameleon);
                    if ns != target
                        && !matches!(ns, Some(XS_NAMESPACE | XSI_NAMESPACE))
                        && !imports.contains(&ns)
                    {
                        return Err(error(&format!(
                            "reference '{qname}' requires an import in this schema document"
                        )));
                    }
                }
            }
        }

        if matches!(kind, "appinfo" | "documentation") {
            continue;
        }
        let mut children = Vec::new();
        let start = pending.len();
        for child in doc.children_iter(node) {
            if doc
                .text_content(child)
                .is_some_and(|s| !s.chars().all(is_xml_whitespace))
            {
                return Err(error("unexpected character content"));
            }
            if let Some(e) = doc.element(child) {
                // Appendix A permits arbitrary element payloads under
                // appinfo and documentation, handled above.
                if !is_xs_element(e) {
                    return Err(error("unexpected foreign element in schema content"));
                }
                pending.push((child, kind));
                children.push(e);
            }
        }
        pending[start..].reverse();
        let count = |name: &str| {
            children
                .iter()
                .filter(|e| e.name.local_name == name)
                .count()
        };
        let has = |name: &str| count(name) != 0;
        let mut rank = 0;
        for e in &children {
            let child = e.name.local_name.as_ref();
            if child == "annotation" && matches!(kind, "schema" | "redefine" | "override") {
                continue;
            }
            let next = child_rank(parent, kind, child, global)
                .ok_or_else(|| error(&format!("unexpected child xs:{child}")))?;
            if next < rank {
                return Err(error(&format!("out-of-order child xs:{child}")));
            }
            rank = next;
        }
        if !matches!(kind, "schema" | "redefine" | "override") && count("annotation") > 1
            || count("anyAttribute") > 1
            || count("openContent") > 1
            || count("defaultOpenContent") > 1
        {
            return Err(error("duplicate child component"));
        }
        if parent == "redefine" && matches!(kind, "group" | "attributeGroup") {
            check_self_references(doc, node, kind, target)?;
        }
        if matches!(kind, "group" | "attributeGroup") && !global && attr("ref").is_none() {
            return Err(error("missing group ref"));
        }
        if kind == "complexType"
            && (has("simpleContent") || has("complexContent"))
            && children.len() != 1 + count("annotation")
        {
            return Err(error("unexpected siblings of content derivation"));
        }
        if matches!(kind, "extension" | "restriction")
            && count("group") + count("choice") + count("sequence") + count("all") > 1
        {
            return Err(error("multiple derivation content models"));
        }
        let types =
            count("simpleType") + count("complexType") + usize::from(attr("type").is_some());
        let name = attr("name");
        let reference = attr("ref");
        let identity = matches!(kind, "key" | "unique" | "keyref");
        if name.is_some_and(|s| !is_valid_xml_ncname(s)) {
            return Err(error("name must be an NCName"));
        }
        if global
            && matches!(
                kind,
                "attribute"
                    | "element"
                    | "group"
                    | "attributeGroup"
                    | "complexType"
                    | "simpleType"
                    | "notation"
            )
            || identity && name.is_some()
        {
            let name = name.ok_or_else(|| error("missing required name"))?;
            // sch-props-correct 2. Simple and complex types share a symbol
            // space, as do the three categories of identity constraints.
            let space = match kind {
                "simpleType" | "complexType" => "type",
                "group" => "model group",
                "key" | "unique" | "keyref" => "identity constraint",
                _ => kind,
            };
            if !names.insert((space, name)) {
                return Err(error(&format!("Duplicate {space} definition: {name}")));
            }
        }

        match kind {
            "notation" if attr("public").is_none() && attr("system").is_none() => {
                return Err(error("notation requires public or system"));
            }
            "include" | "override" | "redefine" if attr("schemaLocation").is_none() => {
                return Err(error("missing schemaLocation"))
            }
            "import" if attr("namespace") == target => {
                return Err(error("cannot import the enclosing schema's own namespace"))
            }
            // src-attribute, src-element and src-identity-constraint
            "attribute" | "element" | "unique" | "key" | "keyref" => {
                if name.is_some() == reference.is_some() || global && reference.is_some() {
                    return Err(error("expected a name or a local ref, exclusively"));
                }
                if reference.is_some() {
                    let allowed: &[&str] = match kind {
                        "element" => &["ref", "minOccurs", "maxOccurs", "id"],
                        "attribute" => &["ref", "use", "default", "fixed", "id", "inheritable"],
                        _ => &["ref", "id"],
                    };
                    if elem.attributes.iter().any(|a| {
                        a.name.namespace_uri.is_none()
                            && !allowed.contains(&a.name.local_name.as_ref())
                    }) || children.iter().any(|e| e.name.local_name != "annotation")
                    {
                        return Err(error("declaration properties are not allowed with ref"));
                    }
                }
                if identity {
                    if name.is_some()
                        && (count("selector") != 1
                            || !has("field")
                            || kind == "keyref" && attr("refer").is_none())
                    {
                        return Err(error(
                            "expected one selector, one or more fields and a refer for keyref",
                        ));
                    }
                    continue;
                }
                if attr("fixed").is_some() && attr("default").is_some() {
                    return Err(error("fixed and default are mutually exclusive"));
                }
                if types > 1 || kind == "attribute" && has("complexType") {
                    return Err(error("conflicting type declarations"));
                }
                if global
                    && (attr("form").is_some()
                        || attr("targetNamespace").is_some()
                        || attr("use").is_some())
                {
                    return Err(error("form, targetNamespace and use are local properties"));
                }
                if let Some(ns) = attr("targetNamespace") {
                    if attr("form").is_some() || (Some(ns) != target && !in_restriction(doc, node)?)
                    {
                        return Err(error("invalid local targetNamespace"));
                    }
                }
                if kind == "attribute" {
                    if attr("default").is_some() && attr("use").unwrap_or("optional") != "optional"
                        || attr("fixed").is_some() && attr("use") == Some("prohibited")
                    {
                        return Err(error("value constraint conflicts with use"));
                    }
                    let qualified = global
                        || attr("form").or_else(|| schema.schema_attribute("attributeFormDefault"))
                            == Some("qualified");
                    let ns = attr("targetNamespace").or(if qualified { target } else { None });
                    if name == Some("xmlns") || name.is_some() && ns == Some(XSI_NAMESPACE) {
                        return Err(error("reserved attribute declaration (no-xmlns, no-xsi)"));
                    }
                } else {
                    if !global && attr("substitutionGroup").is_some() {
                        return Err(error("only global elements may join substitution groups"));
                    }
                    let mut fallback = false;
                    for alt in children
                        .iter()
                        .filter(|e| e.name.local_name == "alternative")
                    {
                        if fallback {
                            return Err(error("only the last alternative may omit test"));
                        }
                        fallback = alt.schema_attribute("test").is_none();
                    }
                }
            }
            "alternative" if types != 1 => return Err(error("expected exactly one type")),
            "selector" | "field" if attr("xpath").is_none_or(str::is_empty) => {
                return Err(error("missing xpath"))
            }
            "simpleType" if count("restriction") + count("list") + count("union") != 1 => {
                return Err(error("expected exactly one restriction, list or union"))
            }
            "restriction" | "list" if parent == "simpleType" => {
                let key = if kind == "list" { "itemType" } else { "base" };
                if usize::from(attr(key).is_some()) + count("simpleType") != 1 {
                    return Err(error(&format!(
                        "expected either {key} or one inline simpleType"
                    )));
                }
                if kind == "restriction" {
                    check_facets(&children)?;
                }
            }
            "union" if attr("memberTypes").is_none_or(str::is_empty) && !has("simpleType") => {
                return Err(error("union must have a member type"))
            }
            "complexType" => {
                let mixed = |v: &str| matches!(v, "1" | "true");
                if has("simpleContent") && attr("mixed").is_some_and(mixed) {
                    return Err(error("simpleContent cannot be mixed"));
                }
                if let Some(content) = children
                    .iter()
                    .find(|e| e.name.local_name == "complexContent")
                {
                    if let (Some(a), Some(b)) = (attr("mixed"), content.schema_attribute("mixed")) {
                        if mixed(a) != mixed(b) {
                            return Err(error("conflicting mixed values"));
                        }
                    }
                }
                if count("simpleContent")
                    + count("complexContent")
                    + count("all")
                    + count("sequence")
                    + count("choice")
                    + count("group")
                    > 1
                {
                    return Err(error("multiple content models"));
                }
            }
            "complexContent" | "simpleContent"
                if count("extension") + count("restriction") != 1 =>
            {
                return Err(error("expected one extension or restriction"))
            }
            "extension" | "restriction" => {
                if attr("base").is_none() {
                    return Err(error("missing base"));
                }
                if kind == "restriction" && parent == "simpleContent" {
                    if has("simpleType") {
                        return Err(error("unsupported inline simpleContent restriction type"));
                    }
                    check_facets(&children)?;
                }
            }
            "openContent" | "defaultOpenContent"
                if count("any") != usize::from(attr("mode") != Some("none")) =>
            {
                return Err(error("wildcard does not match open content mode"))
            }
            "any" | "anyAttribute" => {
                if attr("namespace").is_some() && attr("notNamespace").is_some() {
                    return Err(error("namespace and notNamespace are mutually exclusive"));
                }
                if attr("notNamespace") == Some("")
                    || kind == "anyAttribute"
                        && attr("notQName").is_some_and(|s| {
                            crate::parser::xml_tokens(s).any(|x| x == "##definedSibling")
                        })
                {
                    return Err(error("invalid wildcard exclusions"));
                }
            }
            "assert" | "assertion" if attr("test").is_none() => return Err(error("missing test")),
            _ => {}
        }
        // Passing the grammar check does not implement these semantics.
        // Ignoring them can admit invalid instances, e.g. a name excluded
        // by cvc-wildcard-name 2 or a failing simple-type assertion.
        if matches!(kind, "override" | "assertion" | "explicitTimezone")
            || matches!(kind, "openContent" | "defaultOpenContent") && attr("mode") != Some("none")
        {
            return Err(error("unsupported XSD feature"));
        }
        if matches!(kind, "any" | "anyAttribute") && attr("notQName").is_some() {
            return Err(error("unsupported notQName exclusions"));
        }
    }
    Ok(())
}

/// src-element 4.3 and src-attribute 6.3 allow a different namespace
/// only in a restriction of a complex type other than xs:anyType.
fn in_restriction(doc: &Document, mut node: NodeId) -> XmlResult<bool> {
    let mut restricted = false;
    while let Some(parent) = doc.parent(node) {
        node = parent;
        let Some(e) = doc.element(node) else { break };
        if e.name.local_name == "complexType" {
            return Ok(restricted);
        }
        if e.name.local_name == "restriction" {
            if let Some(base) = e.schema_attribute("base") {
                let (ns, name) = super::parser::resolve_qname(doc, node, base, "base")?;
                restricted = ns.as_deref() != Some(XS_NAMESPACE) || name != "anyType";
            }
        }
    }
    Ok(false)
}

/// src-simple-type 1 and src-ct 2 apply to one derivation step at a time.
fn check_facets(children: &[&Element]) -> XmlResult<()> {
    let mut seen = HashSet::new();
    for e in children {
        let name = e.name.local_name.as_ref();
        if matches!(
            name,
            "annotation"
                | "simpleType"
                | "attribute"
                | "attributeGroup"
                | "anyAttribute"
                | "assert"
                | "assertion"
        ) {
            continue;
        }
        if !matches!(name, "enumeration" | "pattern") && !seen.insert(name) {
            return Err(XmlError::validation(format!("Duplicate xs:{name} facet")));
        }
        let Some(value) = e.schema_attribute("value") else {
            return Err(XmlError::validation(format!("Missing xs:{name} value")));
        };
        super::parser::numeric_facet(name, value)?;
        let value = value.trim_matches(is_xml_whitespace);
        if name == "whiteSpace" && !matches!(value, "preserve" | "replace" | "collapse") {
            return Err(XmlError::validation(format!(
                "Invalid xs:{name} value '{value}'"
            )));
        }
    }
    Ok(())
}

/// Appendix A. Attribute names depend on the element's role, e.g. a
/// top-level declaration has a name, while a local group has a reference.
fn allowed_attribute(kind: &str, global: bool, key: &str) -> bool {
    if matches!(kind, "appinfo" | "documentation") {
        return key == "source";
    }
    if key == "id" {
        return true;
    }
    match kind {
        "schema" => matches!(
            key,
            "targetNamespace"
                | "version"
                | "finalDefault"
                | "blockDefault"
                | "attributeFormDefault"
                | "elementFormDefault"
                | "defaultAttributes"
                | "xpathDefaultNamespace"
        ),
        "annotation" | "simpleContent" => false,
        "complexContent" => key == "mixed",
        "include" | "redefine" | "override" => key == "schemaLocation",
        "import" => matches!(key, "namespace" | "schemaLocation"),
        "attribute" => {
            matches!(key, "name" | "type" | "default" | "fixed" | "inheritable")
                || !global && matches!(key, "ref" | "form" | "targetNamespace" | "use")
        }
        "element" => {
            matches!(
                key,
                "name" | "type" | "default" | "fixed" | "nillable" | "block"
            ) || if global {
                matches!(key, "abstract" | "final" | "substitutionGroup")
            } else {
                matches!(
                    key,
                    "ref" | "form" | "targetNamespace" | "minOccurs" | "maxOccurs"
                )
            }
        }
        "simpleType" => global && matches!(key, "name" | "final"),
        "complexType" => {
            matches!(key, "mixed" | "defaultAttributesApply")
                || global && matches!(key, "name" | "abstract" | "final" | "block")
        }
        "group" | "attributeGroup" if global => key == "name",
        "attributeGroup" => key == "ref",
        "group" => matches!(key, "ref" | "minOccurs" | "maxOccurs"),
        "choice" | "sequence" | "all" => matches!(key, "minOccurs" | "maxOccurs"),
        "any" | "anyAttribute" => {
            matches!(
                key,
                "namespace" | "notNamespace" | "notQName" | "processContents"
            ) || kind == "any" && matches!(key, "minOccurs" | "maxOccurs")
        }
        "openContent" => key == "mode",
        "defaultOpenContent" => matches!(key, "mode" | "appliesToEmpty"),
        "restriction" | "extension" => key == "base",
        "list" => key == "itemType",
        "union" => key == "memberTypes",
        "alternative" => matches!(key, "type" | "test" | "xpathDefaultNamespace"),
        "assert" | "assertion" => matches!(key, "test" | "xpathDefaultNamespace"),
        "key" | "keyref" | "unique" => {
            matches!(key, "name" | "ref") || kind == "keyref" && key == "refer"
        }
        "field" | "selector" => matches!(key, "xpath" | "xpathDefaultNamespace"),
        "notation" => matches!(key, "name" | "system" | "public"),
        "pattern" | "enumeration" => key == "value",
        _ => matches!(key, "value" | "fixed"),
    }
}

/// Recognize facet elements so the grammar can check their position and
/// interpret `fixed` as a boolean flag instead of a declaration's value.
fn facet(kind: &str) -> bool {
    matches!(
        kind,
        "length"
            | "minLength"
            | "maxLength"
            | "pattern"
            | "enumeration"
            | "whiteSpace"
            | "minInclusive"
            | "maxInclusive"
            | "minExclusive"
            | "maxExclusive"
            | "totalDigits"
            | "fractionDigits"
            | "assertion"
            | "explicitTimezone"
    )
}

/// Ordered child classes in the XML representation. Items with the same
/// rank can be interleaved, e.g. elements and choices inside a sequence.
fn child_rank(parent: &str, kind: &str, child: &str, global: bool) -> Option<u8> {
    if child == "annotation" && kind != "annotation" {
        return Some(0);
    }
    let model = matches!(child, "group" | "sequence" | "choice" | "all");
    let attribute = matches!(child, "attribute" | "attributeGroup");
    let inline = matches!(child, "simpleType" | "complexType");
    let component = inline || matches!(child, "group" | "attributeGroup");
    match kind {
        "schema" if matches!(child, "import" | "include" | "redefine" | "override") => Some(1),
        "schema" if child == "defaultOpenContent" => Some(2),
        "schema" | "override"
            if component || matches!(child, "attribute" | "element" | "notation") =>
        {
            Some(3)
        }
        "redefine" if component => Some(1),
        "annotation" if matches!(child, "documentation" | "appinfo") => Some(1),
        "element" | "alternative" if inline => Some(1),
        "element" if child == "alternative" => Some(2),
        "element" if matches!(child, "key" | "keyref" | "unique") => Some(3),
        "attribute" | "union" | "list" if child == "simpleType" => Some(1),
        "simpleType" if matches!(child, "restriction" | "list" | "union") => Some(1),
        "complexType" if matches!(child, "simpleContent" | "complexContent") => Some(1),
        "simpleContent" | "complexContent" if matches!(child, "extension" | "restriction") => {
            Some(1)
        }
        "restriction" if parent != "complexContent" && child == "simpleType" => Some(1),
        "restriction" if parent != "complexContent" && facet(child) => Some(2),
        "attributeGroup" if global && attribute => Some(1),
        "attributeGroup" if global && child == "anyAttribute" => Some(2),
        "restriction" | "extension" | "complexType" if parent != "simpleType" => match child {
            "openContent" if parent != "simpleContent" => Some(1),
            _ if model && parent != "simpleContent" => Some(2),
            _ if attribute => Some(3),
            "anyAttribute" => Some(4),
            "assert" => Some(5),
            _ => None,
        },
        "group" if global && model && child != "group" => Some(1),
        "sequence" | "choice"
            if matches!(child, "element" | "group" | "sequence" | "choice" | "any") =>
        {
            Some(1)
        }
        "all" if matches!(child, "element" | "group" | "any") => Some(1),
        "openContent" | "defaultOpenContent" if child == "any" => Some(1),
        "keyref" | "key" | "unique" if child == "selector" => Some(1),
        "keyref" | "key" | "unique" if child == "field" => Some(2),
        _ => None,
    }
}

/// Count references before dropping disabled particles or deduplicating
/// attribute uses. Local element types start a different scope (§4.2.4).
fn check_self_references(
    doc: &Document,
    node: NodeId,
    kind: &str,
    target: Option<&str>,
) -> XmlResult<()> {
    let Some(name) = doc.element(node).and_then(|e| e.schema_attribute("name")) else {
        return Err(XmlError::validation("Missing redefined group name"));
    };
    let target = target.map(str::to_owned);
    let mut pending = vec![node];
    let mut found = false;
    while let Some(parent) = pending.pop() {
        for child in doc.children_iter(parent) {
            let Some(e) = doc.element(child).filter(|e| is_xs_element(e)) else {
                continue;
            };
            if matches!(e.name.local_name.as_ref(), "sequence" | "choice" | "all") {
                pending.push(child);
            }
            if e.name.local_name != kind {
                continue;
            }
            let Some(reference) = e.schema_attribute("ref") else {
                continue;
            };
            let (ns, local) = super::parser::resolve_component_ref(doc, child, reference, &target)?;
            if ns != target || local != name {
                continue;
            }
            if found
                || !matches!(
                    super::parser::occurrence_bounds(e)?,
                    (1, super::types::MaxOccurs::Bounded(1))
                )
            {
                return Err(XmlError::validation(format!(
                    "Redefined {kind} '{name}' permits only one self-reference with occurrence bounds 1..1"
                )));
            }
            found = true;
        }
    }
    Ok(())
}
