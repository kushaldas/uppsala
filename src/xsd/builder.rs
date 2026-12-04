//! XSD schema builder — constructs an `XsdValidator` from a parsed XSD document.
//!
//! Entry points are `XsdValidator::from_schema` (simple) and
//! `from_schema_with_base_path` (supports external `schemaLocation` resolution).
//!
//! The build proceeds in multiple passes:
//!   0. Schema composition (`xs:include`, `xs:redefine`, `xs:import`)
//!   0.5. Global attribute declarations (needed by attributeGroup parsing)
//!   1. Attribute-group and model-group definitions
//!   2. All other top-level declarations (elements, complex/simple types, attributes)
//!   3. Substitution-group map construction (direct + transitive membership)
//!   4. List-type resolution passes (base-type propagation, item-type facets,
//!      inline list-type facets in elements and content-model particles)

use std::collections::HashMap;
use std::path::Path;

use crate::dom::{Document, NodeKind};
use crate::error::{XmlError, XmlResult};

use super::composition::{process_schema_composition, CompositionState};
use super::facet_resolution::{
    resolve_inline_simple_types_in_attributes, resolve_inline_simple_types_in_content_model,
    resolve_inline_simple_types_in_type_ref, resolve_named_simple_types, TypeKey,
};
use super::parser::{
    parse_attribute_group_def, parse_complex_type, parse_element_decl, parse_model_group_def,
    parse_simple_type, resolve_type_name,
};
use super::types::{AttributeDecl, BuiltInType, SimpleTypeDef, TypeDef, TypeRef, XsdValidator};
use super::{is_xs_element, XS_NAMESPACE};

impl XsdValidator {
    /// Build a validator from a parsed XSD schema document.
    ///
    /// Equivalent to `from_schema_with_base_path(schema_doc, None)`.
    pub fn from_schema(schema_doc: &Document) -> XmlResult<Self> {
        Self::from_schema_with_base_path(schema_doc, None)
    }

    /// Set whether length/minLength/maxLength facets on QName and NOTATION types
    /// are enforced. Default is `true` (enforce). Set to `false` to ignore them,
    /// which matches the NIST test suite interpretation of W3C Bug #4009.
    pub fn set_enforce_qname_length_facets(&mut self, enforce: bool) {
        self.enforce_qname_length_facets = enforce;
    }

    /// Enable libxml2-compatible **lenient** datatype validation. Default is
    /// `false` (strict, spec-faithful).
    ///
    /// # What it does
    ///
    /// Most of the XSD ecosystem — lxml, pyFF, and virtually every Python/C XML
    /// stack — is built on **libxml2**, which validates a few datatypes slightly
    /// more permissively than the letter of XSD 1.0 Part 2 / RFC 3987. Documents
    /// that libxml2 (and therefore every tool downstream of it) treats as valid
    /// can otherwise produce *spurious* errors under a strict validator. Calling
    /// `set_lenient(true)` relaxes exactly those checks so uppsala agrees with
    /// libxml2 on such documents.
    ///
    /// # Scope — one rule today
    ///
    /// Lenient mode currently affects a **single** check:
    ///
    /// - **`xs:anyURI`**: a value containing a space is **accepted**. uppsala's
    ///   only `anyURI` lexical check is "reject if the (whitespace-normalized)
    ///   value contains a space" — a space is invalid per RFC 3987. Strict mode
    ///   keeps that check; lenient mode drops it, matching libxml2. This applies
    ///   to an `anyURI` in **element content and in an attribute value** alike.
    ///
    /// Everything else is unchanged. `set_lenient(true)` does **not** weaken any
    /// other datatype, facet, or structural check: a malformed `xs:int` is still
    /// rejected, `xs:pattern`/`enumeration`/length facets still apply, required
    /// attributes and content models are still enforced. It only ever *accepts*
    /// `anyURI` values that strict mode would reject — it never rejects more.
    ///
    /// # The values that failed before (real SAML metadata)
    ///
    /// Both motivating failures (from pyFF's `swamid-2.0-test.xml`, see ADR 0012)
    /// are the **same** rule — a single `anyURI` value containing a space:
    ///
    /// 1. **`mdui:GeolocationHint` element** (`anyURI` content) with a
    ///    space after the comma:
    ///    ```text
    ///    <mdui:GeolocationHint>geo:40.6308255004333, 22.959268014038116</mdui:GeolocationHint>
    ///    ```
    ///
    /// 2. **`idpdisc:DiscoveryResponse/@Location`** (a *single* `anyURI`
    ///    attribute) with three space-separated tokens crammed into it —
    ///    malformed metadata (a `Location` is one URI), but libxml2 accepts it:
    ///    ```text
    ///    Location="urn:oasis:names:tc:SAML:2.0:protocol urn:oasis:names:tc:SAML:1.1:protocol http://docs.oasis-open.org/wsfed/federation/200706/secext"
    ///    ```
    ///
    /// # Not a list-typing bug
    ///
    /// Case 2 *looks* like SAML's `protocolSupportEnumeration` (a `list` of
    /// `anyURI`), which first suggested list typing was being lost across the
    /// cross-import `xsi:type` chain. It is not: `protocolSupportEnumeration`
    /// validates correctly **per item** everywhere — including when a
    /// `RoleDescriptor` is substituted via `xsi:type` to a WS-Fed type that
    /// extends the SAML base across a *different* imported schema. The failing
    /// value above is a `Location` (a lone `anyURI`), not the list attribute.
    /// (Pinned by
    /// `tests/xsd_conformance.rs::cross_import_xsi_type_list_attribute_validates_per_item`.)
    ///
    /// # When to enable
    ///
    /// Turn this on when validating documents authored for libxml2/Xerces (e.g.
    /// SAML metadata) where strict mode reports datatype errors those processors
    /// accept. Leave it **off** for spec-conformant validation — the default
    /// keeps uppsala at 100% on the W3C XML Schema Test Suite (NIST/MS/Sun).
    ///
    /// # Example
    ///
    /// ```
    /// use uppsala::{parse, XsdValidator};
    ///
    /// let schema = parse(
    ///     r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
    ///          <xs:element name="loc" type="xs:anyURI"/>
    ///        </xs:schema>"#,
    /// )
    /// .unwrap();
    ///
    /// // A real mdui:GeolocationHint value: a "geo:" URI with a space.
    /// let doc = parse("<loc>geo:40.6308255004333, 22.959268014038116</loc>").unwrap();
    ///
    /// // Strict (default): the space makes it an invalid anyURI (RFC 3987).
    /// let strict = XsdValidator::from_schema(&schema).unwrap();
    /// assert!(!strict.validate(&doc).is_empty());
    ///
    /// // Lenient: accepted, matching libxml2 / lxml / pyFF.
    /// let mut lenient = XsdValidator::from_schema(&schema).unwrap();
    /// lenient.set_lenient(true);
    /// assert!(lenient.validate(&doc).is_empty());
    ///
    /// // Leniency is scoped: a malformed int is still rejected.
    /// let int_schema = parse(
    ///     r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
    ///          <xs:element name="n" type="xs:int"/>
    ///        </xs:schema>"#,
    /// )
    /// .unwrap();
    /// let mut v = XsdValidator::from_schema(&int_schema).unwrap();
    /// v.set_lenient(true);
    /// assert!(!v.validate(&parse("<n>not-an-int</n>").unwrap()).is_empty());
    /// ```
    ///
    /// See ADR 0012 (`docs/adr/0012-libxml2-lenient-datatype-mode.md`) for the
    /// full rationale and regression tests (`anyuri_space_strict_rejected_lenient_accepted`,
    /// `anyuri_multitoken_value_lenient`, `lenient_mode_keeps_other_datatype_checks`).
    pub fn set_lenient(&mut self, lenient: bool) {
        self.lenient = lenient;
    }

    /// Build a validator from a parsed XSD schema document, with a base path
    /// for resolving `schemaLocation` attributes in `xs:include` and `xs:redefine`.
    ///
    /// # Passes
    ///
    /// 1. **Pass 0** — schema composition: `xs:include` / `xs:redefine` / `xs:import`
    /// 2. **Pass 0.5** — global attribute declarations (needed before attributeGroup parsing)
    /// 3. **Pass 1** — attribute-group and model-group definitions
    /// 4. **Pass 2** — top-level elements, complex types, simple types, remaining attributes
    /// 5. **Substitution-group construction** — direct + transitive membership map
    /// 6. **List-type resolution** — three sub-passes to propagate `is_list`, `item_type`,
    ///    and `item_facets` through the type graph and into inline declarations
    pub fn from_schema_with_base_path(
        schema_doc: &Document,
        base_path: Option<&Path>,
    ) -> XmlResult<Self> {
        // Public entry creates fresh composition state (visited paths +
        // depth counter) and delegates to the internal variant. The
        // state is what lets `xs:include` / `xs:import` chains detect
        // cycles and enforce a nesting cap.
        let mut state = CompositionState::new(base_path);
        Self::from_schema_with_composition_state(schema_doc, base_path, &mut state)
    }

    /// Internal entry used by `from_schema_with_base_path` and by
    /// recursive composition. Threads the `CompositionState` so visited
    /// paths and depth survive across nested `xs:include` / `xs:import`
    /// calls.
    pub(super) fn from_schema_with_composition_state(
        schema_doc: &Document,
        base_path: Option<&Path>,
        state: &mut CompositionState,
    ) -> XmlResult<Self> {
        let mut validator = XsdValidator {
            elements: HashMap::new(),
            types: HashMap::new(),
            global_attributes: HashMap::new(),
            attribute_groups: HashMap::new(),
            model_groups: HashMap::new(),
            target_namespace: None,
            block_default_extension: false,
            block_default_restriction: false,
            enforce_qname_length_facets: true,
            substitution_groups: HashMap::new(),
            lenient: false,
        };

        let schema_elem = schema_doc
            .document_element()
            .ok_or_else(|| XmlError::validation("Schema document has no root element"))?;

        let root_elem = schema_doc
            .element(schema_elem)
            .ok_or_else(|| XmlError::validation("Schema document root is not an element"))?;

        // W3C XSD Part 1 §3.1.2: a schema document's document element must be
        // `{http://www.w3.org/2001/XMLSchema}schema`.
        if !is_xs_element(root_elem) || root_elem.name.local_name != "schema" {
            return Err(XmlError::validation(format!(
                "Schema document element must be {{{XS_NAMESPACE}}}schema, found {{{}}}{}",
                root_elem.name.namespace_uri.as_deref().unwrap_or(""),
                root_elem.name.local_name
            )));
        }

        // Get target namespace and elementFormDefault
        validator.target_namespace = root_elem
            .get_attribute("targetNamespace")
            .map(|s| s.to_string());
        let element_form_qualified =
            root_elem.get_attribute("elementFormDefault") == Some("qualified");
        // Parse blockDefault
        if let Some(block_default) = root_elem.get_attribute("blockDefault") {
            for token in block_default.split_whitespace() {
                match token {
                    "extension" => validator.block_default_extension = true,
                    "restriction" => validator.block_default_restriction = true,
                    "#all" => {
                        validator.block_default_extension = true;
                        validator.block_default_restriction = true;
                    }
                    _ => {}
                }
            }
        }

        // Determine the effective namespace for local element declarations:
        // If elementFormDefault="qualified", local elements inherit the target namespace.
        let local_elem_ns = if element_form_qualified {
            validator.target_namespace.clone()
        } else {
            None
        };

        // Pass 0: Process xs:include and xs:redefine to merge external schema declarations
        if base_path.is_some() {
            process_schema_composition(schema_doc, schema_elem, &mut validator, base_path, state)?;
        }

        // Pass 0.5: Parse global attribute declarations first, since attributeGroup
        // definitions may reference them via <attribute ref="..."/>.
        for child in schema_doc.children(schema_elem) {
            if let Some(NodeKind::Element(elem)) = schema_doc.node_kind(child) {
                if !is_xs_element(elem) {
                    continue;
                }
                if elem.name.local_name == "attribute" {
                    if let Some(attr_elem) = schema_doc.element(child) {
                        if let Some(name) = attr_elem.get_attribute("name") {
                            let type_ref = if let Some(type_attr) = attr_elem.get_attribute("type")
                            {
                                resolve_type_name(
                                    schema_doc,
                                    child,
                                    type_attr,
                                    &validator.target_namespace,
                                )?
                            } else {
                                // Check for inline simpleType child
                                let mut inline_type = None;
                                for gc in schema_doc.children(child) {
                                    if let Some(NodeKind::Element(ge)) = schema_doc.node_kind(gc) {
                                        if is_xs_element(ge) && ge.name.local_name == "simpleType" {
                                            let td = parse_simple_type(
                                                schema_doc,
                                                gc,
                                                &validator.target_namespace,
                                            )?;
                                            inline_type = Some(TypeRef::Inline(Box::new(td)));
                                        }
                                    }
                                }
                                inline_type.unwrap_or(TypeRef::BuiltIn(BuiltInType::String))
                            };
                            let required = attr_elem.get_attribute("use") == Some("required");
                            let default = attr_elem.get_attribute("default").map(|s| s.to_string());
                            let decl = AttributeDecl {
                                name: name.to_string(),
                                namespace: validator.target_namespace.clone(),
                                type_ref,
                                required,
                                default,
                                prohibited: false,
                                is_ref: false,
                                qualified: true,
                            };
                            let key = (validator.target_namespace.clone(), name.to_string());
                            validator.global_attributes.insert(key, decl);
                        }
                    }
                }
            }
        }

        // Pass 1: Parse attribute group and model group definitions
        // (both needed by complexType parsing in Pass 2)
        for child in schema_doc.children(schema_elem) {
            if let Some(NodeKind::Element(elem)) = schema_doc.node_kind(child) {
                if !is_xs_element(elem) {
                    continue;
                }
                if elem.name.local_name == "attributeGroup" {
                    if let Some(ag_elem) = schema_doc.element(child) {
                        if let Some(name) = ag_elem.get_attribute("name") {
                            let key = (validator.target_namespace.clone(), name.to_string());
                            // Top-level attribute-group names are unique within
                            // a schema namespace. Reject duplicates before
                            // parsing the replacement body so a later duplicate
                            // cannot clone or expand the earlier definition.
                            if validator.attribute_groups.contains_key(&key) {
                                return Err(XmlError::validation(format!(
                                    "Duplicate attributeGroup definition: {}",
                                    name
                                )));
                            }
                            let ag_def = parse_attribute_group_def(
                                schema_doc,
                                child,
                                &validator.target_namespace,
                                &validator.global_attributes,
                                &validator.attribute_groups,
                            )?;
                            validator.attribute_groups.insert(key, ag_def);
                        }
                    }
                }
                if elem.name.local_name == "group" {
                    if let Some(g_elem) = schema_doc.element(child) {
                        if let Some(name) = g_elem.get_attribute("name") {
                            let key = (validator.target_namespace.clone(), name.to_string());
                            // Top-level model-group names are unique within a
                            // schema namespace. Fuzzing found that overwriting a
                            // group after parsing refs to the previous version
                            // could amplify Particle clones before the final map
                            // insert. Fail closed before parsing the duplicate.
                            if validator.model_groups.contains_key(&key) {
                                return Err(XmlError::validation(format!(
                                    "Duplicate model group definition: {}",
                                    name
                                )));
                            }
                            let mg_def = parse_model_group_def(
                                schema_doc,
                                child,
                                &local_elem_ns,
                                &validator.target_namespace,
                                &validator.attribute_groups,
                                &validator.model_groups,
                                validator.block_default_extension,
                                validator.block_default_restriction,
                            )?;
                            validator.model_groups.insert(key, mg_def);
                        }
                    }
                }
            }
        }

        // Pass 2: Process all other top-level children
        for child in schema_doc.children(schema_elem) {
            if let Some(NodeKind::Element(elem)) = schema_doc.node_kind(child) {
                if !is_xs_element(elem) {
                    continue;
                }
                let local = &elem.name.local_name;

                match &**local {
                    "element" => {
                        let decl = parse_element_decl(
                            schema_doc,
                            child,
                            &validator.target_namespace,
                            &local_elem_ns,
                            &validator.target_namespace,
                            &validator.attribute_groups,
                            &validator.model_groups,
                            validator.block_default_extension,
                            validator.block_default_restriction,
                        )?;
                        let key = (validator.target_namespace.clone(), decl.name.clone());
                        validator.elements.insert(key, decl);
                    }
                    "complexType" => {
                        let type_def = parse_complex_type(
                            schema_doc,
                            child,
                            &local_elem_ns,
                            &validator.target_namespace,
                            &validator.target_namespace,
                            &validator.attribute_groups,
                            &validator.model_groups,
                            validator.block_default_extension,
                            validator.block_default_restriction,
                        )?;
                        if let TypeDef::Complex(ref ct) = type_def {
                            if let Some(name) = &ct.name {
                                let key = (validator.target_namespace.clone(), name.clone());
                                validator.types.insert(key, type_def);
                            }
                        }
                    }
                    "simpleType" => {
                        let type_def =
                            parse_simple_type(schema_doc, child, &validator.target_namespace)?;
                        if let TypeDef::Simple(ref st) = type_def {
                            if let Some(name) = &st.name {
                                let key = (validator.target_namespace.clone(), name.clone());
                                validator.types.insert(key, type_def);
                            }
                        }
                    }
                    "attribute" => {
                        // Parse global attribute declarations
                        if let Some(attr_elem) = schema_doc.element(child) {
                            if let Some(name) = attr_elem.get_attribute("name") {
                                let type_ref = if let Some(type_attr) =
                                    attr_elem.get_attribute("type")
                                {
                                    resolve_type_name(
                                        schema_doc,
                                        child,
                                        type_attr,
                                        &validator.target_namespace,
                                    )?
                                } else {
                                    // Check for inline simpleType child
                                    let mut inline_type = None;
                                    for gc in schema_doc.children(child) {
                                        if let Some(NodeKind::Element(ge)) =
                                            schema_doc.node_kind(gc)
                                        {
                                            if is_xs_element(ge)
                                                && ge.name.local_name == "simpleType"
                                            {
                                                let td = parse_simple_type(
                                                    schema_doc,
                                                    gc,
                                                    &validator.target_namespace,
                                                )?;
                                                inline_type = Some(TypeRef::Inline(Box::new(td)));
                                            }
                                        }
                                    }
                                    inline_type.unwrap_or(TypeRef::BuiltIn(BuiltInType::String))
                                };
                                let required = attr_elem.get_attribute("use") == Some("required");
                                let default =
                                    attr_elem.get_attribute("default").map(|s| s.to_string());
                                let decl = AttributeDecl {
                                    name: name.to_string(),
                                    namespace: validator.target_namespace.clone(),
                                    type_ref,
                                    required,
                                    default,
                                    prohibited: false,
                                    is_ref: false,
                                    qualified: true,
                                };
                                let key = (validator.target_namespace.clone(), name.to_string());
                                validator.global_attributes.insert(key, decl);
                            }
                        }
                    }
                    _ => {
                        // Ignore other top-level declarations for now
                    }
                }
            }
        }

        // Build substitution group map from element declarations.
        // First, collect direct memberships: member -> head.
        let mut direct_head: HashMap<(Option<String>, String), (Option<String>, String)> =
            HashMap::new();
        for (key, decl) in &validator.elements {
            if let Some(ref sg_head) = decl.substitution_group {
                direct_head.insert(key.clone(), sg_head.clone());
            }
        }
        // Build transitive map: for each element that is a substitution group head,
        // collect all (direct and transitive) members.
        // An element E is a member of head H if:
        //   - E.substitutionGroup == H (direct), or
        //   - E.substitutionGroup == M where M is a member of H (transitive)
        for member_key in direct_head.keys() {
            // Walk up the chain from member to find all heads
            let mut current = member_key.clone();
            let mut chain = vec![member_key.clone()];
            while let Some(head) = direct_head.get(&current) {
                // Add member_key as a member of head
                validator
                    .substitution_groups
                    .entry(head.clone())
                    .or_default()
                    .push(member_key.clone());
                current = head.clone();
                // Prevent infinite loops
                if chain.contains(&current) {
                    break;
                }
                chain.push(current.clone());
            }
        }
        // Deduplicate members
        for members in validator.substitution_groups.values_mut() {
            members.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            members.dedup();
        }
        debug_log!("substitution_groups: {:?}", validator.substitution_groups);

        // Simple-type resolution (run once on the fully composed top-level
        // schema so partial included/redefined modules can reference parent
        // or sibling types and chameleon fixups run first):
        //   1. Resolve all named simpleType `base_type_ref` and `item_type_ref`
        //      chains across namespaces, inheriting base types, facets, and
        //      list metadata, and rejecting cycles or unresolved references.
        //   2. Resolve all inline simpleTypes in global elements, global
        //      attributes, attribute groups, model groups, and complex types.
        if state.depth == 0 {
            resolve_named_simple_types(&mut validator.types)?;

            let named_simple_types: HashMap<TypeKey, SimpleTypeDef> = validator
                .types
                .iter()
                .filter_map(|(k, td)| match td {
                    TypeDef::Simple(st) => Some((k.clone(), st.clone())),
                    TypeDef::Complex(_) => None,
                })
                .collect();

            for elem_decl in validator.elements.values_mut() {
                resolve_inline_simple_types_in_type_ref(
                    &mut elem_decl.type_ref,
                    &named_simple_types,
                )?;
            }

            for attr_decl in validator.global_attributes.values_mut() {
                resolve_inline_simple_types_in_type_ref(
                    &mut attr_decl.type_ref,
                    &named_simple_types,
                )?;
            }

            for ag in validator.attribute_groups.values_mut() {
                resolve_inline_simple_types_in_attributes(&mut ag.attributes, &named_simple_types)?;
            }

            for mg in validator.model_groups.values_mut() {
                resolve_inline_simple_types_in_content_model(&mut mg.content, &named_simple_types)?;
            }

            for td in validator.types.values_mut() {
                if let TypeDef::Complex(ct) = td {
                    resolve_inline_simple_types_in_attributes(
                        &mut ct.attributes,
                        &named_simple_types,
                    )?;
                    resolve_inline_simple_types_in_content_model(
                        &mut ct.content,
                        &named_simple_types,
                    )?;
                }
            }
        }

        Ok(validator)
    }
}
