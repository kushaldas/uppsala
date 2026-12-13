//! XSD schema builder — constructs an `XsdValidator` from a parsed XSD document.
//!
//! Entry points are `XsdValidator::from_schema` (simple) and
//! `from_schema_with_base_path` (supports external `schemaLocation` resolution).
//!
//! The build proceeds in multiple passes:
//!   0. Schema composition (`xs:include`, `xs:redefine`, `xs:import`)
//!   0.5. Global attribute declarations (needed by attributeGroup parsing)
//!   1. Attribute-group and model-group definitions
//!   2. All other top-level declarations (elements, complex/simple types)
//!   3. Named and anonymous simple-type resolution across composed modules
//!   4. Substitution groups, inheritance caches and component constraints

use std::collections::HashMap;
use std::path::Path;

use crate::dom::{Document, NodeKind};
use crate::error::{XmlError, XmlResult};

use super::composition::{insert_component, process_schema_composition, CompositionState};
use super::facet_resolution::{
    resolve_inline_simple_types_in_attributes, resolve_inline_simple_types_in_content_model,
    resolve_inline_simple_types_in_type_ref, resolve_named_simple_types,
};
use super::parser::{
    parse_attribute_decl, parse_complex_type, parse_element_decl, parse_simple_type,
};
use super::types::{TypeDef, XsdValidator};
use super::SchemaAttributes;
use super::{is_xs_element, XS_NAMESPACE};

/// Datatype rules used for schema literals and subsequent instance validation.
/// Pass these to [XsdValidator::from_schema_with_options] when defaults or
/// fixed values depend on the datatype settings.
#[derive(Clone, Copy, Debug)]
pub struct XsdOptions {
    /// Allow spaces in xs:anyURI, as in [XsdValidator::set_lenient].
    pub lenient: bool,
    /// Enforce length facets on QName and NOTATION values.
    pub enforce_qname_length_facets: bool,
}

impl Default for XsdOptions {
    fn default() -> Self {
        Self {
            lenient: false,
            enforce_qname_length_facets: true,
        }
    }
}

/// Keep the defaults and QName context of the document that owns each
/// component, even when its dependencies are declared in another module.
pub(super) struct SchemaSource<'a> {
    pub(super) doc: &'a Document<'a>,
    pub(super) root: crate::dom::NodeId,
    pub(super) target: Option<String>,
    pub(super) local: Option<String>,
    pub(super) block_extension: bool,
    pub(super) block_restriction: bool,
    pub(super) chameleon: bool,
}

impl<'a> SchemaSource<'a> {
    fn new(doc: &'a Document<'a>, inherited: Option<String>) -> Self {
        let root = doc.document_element().expect("checked schema root");
        let elem = doc.element(root).unwrap();
        let declared = elem.schema_attribute("targetNamespace");
        let target = declared.map(str::to_owned).or(inherited);
        let local = if elem.schema_attribute("elementFormDefault") == Some("qualified") {
            target.clone()
        } else {
            None
        };
        let blocks = |method| {
            elem.schema_attribute("blockDefault")
                .unwrap_or("")
                .split_ascii_whitespace()
                .any(|t| t == "#all" || t == method)
        };
        Self {
            doc,
            root,
            local,
            chameleon: declared.is_none() && target.is_some(),
            target,
            block_extension: blocks("extension"),
            block_restriction: blocks("restriction"),
        }
    }
}

impl XsdValidator {
    /// Build a validator from a parsed XSD schema document.
    ///
    /// This entry point uses only the supplied document. For local includes,
    /// imports and redefinitions use [Self::from_schema_with_base_path].
    ///
    /// # Errors
    ///
    /// Returns an error for detected schema violations, including conflicting
    /// declarations and invalid defaults, and for unsupported constructs such
    /// as XPath tests outside the supported subset. Successful construction
    /// does not certify full XSD 1.1 conformance.
    ///
    /// ```
    /// use uppsala::{parse, XsdValidator};
    /// let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
    ///   <xs:element name="count" type="xs:positiveInteger" default="0"/>
    /// </xs:schema>"#).unwrap();
    /// // A default must be valid even when no instance uses it (§3.3.6.2).
    /// assert!(XsdValidator::from_schema(&schema).is_err());
    /// ```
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
    /// accept. Leave it **off** for the default strict URI checks.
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
    /// for resolving local `schemaLocation` attributes in `xs:include`,
    /// `xs:import` and `xs:redefine`. Pass the schema file or its directory.
    /// The loader confines reads to the schema directory and does not fetch
    /// remote resources or follow instance-supplied location hints.
    ///
    /// # Passes
    ///
    /// 1. **Pass 0** — schema composition: `xs:include` / `xs:redefine` / `xs:import`
    /// 2. **Pass 0.5** — global attribute declarations (needed before attributeGroup parsing)
    /// 3. **Pass 1** — attribute-group and model-group definitions
    /// 4. **Pass 2** — top-level elements, complex types, simple types
    /// 5. Resolve simple types, including list items and union members.
    /// 6. Resolve affiliations and type inheritance, then check component
    ///    constraints that need the complete schema (§§3.2–3.17).
    pub fn from_schema_with_base_path(
        schema_doc: &Document,
        base_path: Option<&Path>,
    ) -> XmlResult<Self> {
        Self::from_schema_with_options(schema_doc, base_path, XsdOptions::default())
    }

    /// Build a schema with datatype rules in effect before checking defaults.
    /// The optional base path has the same meaning as in [Self::from_schema_with_base_path].
    ///
    /// ```
    /// use uppsala::{parse, XsdOptions, XsdValidator};
    /// let schema = parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
    ///     <xs:element name='url' type='xs:anyURI' default='a b'/></xs:schema>").unwrap();
    /// let options = XsdOptions { lenient: true, ..Default::default() };
    /// let validator = XsdValidator::from_schema_with_options(&schema, None, options).unwrap();
    /// assert!(validator.validate(&parse("<url/>").unwrap()).is_empty());
    /// ```
    pub fn from_schema_with_options(
        schema_doc: &Document,
        base_path: Option<&Path>,
        options: XsdOptions,
    ) -> XmlResult<Self> {
        let mut state = CompositionState::new(options);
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
            identities: HashMap::new(),
            target_namespace: None,
            block_default_extension: false,
            block_default_restriction: false,
            enforce_qname_length_facets: state.options.enforce_qname_length_facets,
            substitution_groups: HashMap::new(),
            lenient: state.options.lenient,
            elements_by_local: HashMap::new(),
            types_by_local: HashMap::new(),
            global_attrs_by_local: HashMap::new(),
            subst_by_local: HashMap::new(),
            inline_caches: Default::default(),
            validation_threads: 0,
            has_context_defaults: false,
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

        let has_groups = super::representation::check_document(
            schema_doc,
            schema_elem,
            state.inherited_target.as_deref(),
        )?;

        let source = SchemaSource::new(schema_doc, None);
        validator.target_namespace = source.target.clone();
        validator.block_default_extension = source.block_extension;
        validator.block_default_restriction = source.block_restriction;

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
                    let mut decl =
                        parse_attribute_decl(schema_doc, child, &validator.target_namespace)?;
                    decl.namespace = validator.target_namespace.clone();
                    decl.qualified = true;
                    let key = (decl.namespace.clone(), decl.name.clone());
                    insert_component(&mut validator.global_attributes, key, decl)?;
                }
            }
        }

        // Pass 1: Parse attribute group and model group definitions
        // (both needed by complexType parsing in Pass 2)
        super::attribute_groups::build_attribute_groups(schema_doc, schema_elem, &mut validator)?;
        if state.depth == state.group_boundary {
            // §3.7.2. Group dependencies may point back into the including
            // document or forward to another include. Resolve one graph.
            let documents = std::mem::take(&mut state.group_documents);
            let mut sources: Vec<_> = documents
                .iter()
                .map(|(doc, target)| SchemaSource::new(doc, target.clone()))
                .collect();
            sources.push(source);
            super::model_groups::build_model_groups(&sources, &mut validator)?;
            for module in &sources {
                validator.parse_declarations(module)?;
            }
        } else if has_groups
            || (validator.target_namespace.is_none() && state.inherited_target.is_some())
        {
            // Chameleon local elements also need their source form defaults
            // when the effective target is assigned.
            state
                .group_documents
                .push((schema_doc.clone_as_static(), state.inherited_target.clone()));
        } else {
            validator.parse_declarations(&source)?;
        }

        // Simple-type resolution (run once on the fully composed top-level
        // schema so partial included/redefined modules can reference parent
        // or sibling types and chameleon fixups run first):
        //   1. Resolve all named simpleType `base_type_ref` and `item_type_ref`
        //      chains across namespaces, inheriting base types, facets, and
        //      list metadata, and rejecting cycles or unresolved references.
        //   2. Resolve all inline simpleTypes in global elements, global
        //      attributes, attribute groups, model groups, and complex types.
        if state.depth == 0 {
            let named_simple_meta = resolve_named_simple_types(&mut validator.types)?;

            for elem_decl in validator.elements.values_mut() {
                resolve_inline_simple_types_in_type_ref(
                    &mut elem_decl.type_ref,
                    &named_simple_meta,
                )?;
                for alt in &mut elem_decl.alternatives {
                    resolve_inline_simple_types_in_type_ref(&mut alt.ty, &named_simple_meta)?;
                }
            }

            for attr_decl in validator.global_attributes.values_mut() {
                resolve_inline_simple_types_in_type_ref(
                    &mut attr_decl.type_ref,
                    &named_simple_meta,
                )?;
            }

            for ag in validator.attribute_groups.values_mut() {
                resolve_inline_simple_types_in_attributes(&mut ag.attributes, &named_simple_meta)?;
            }

            for mg in validator.model_groups.values_mut() {
                resolve_inline_simple_types_in_content_model(&mut mg.content, &named_simple_meta)?;
            }

            for td in validator.types.values_mut() {
                if let TypeDef::Complex(ct) = td {
                    resolve_inline_simple_types_in_attributes(
                        &mut ct.attributes,
                        &named_simple_meta,
                    )?;
                    resolve_inline_simple_types_in_content_model(
                        &mut ct.content,
                        &named_simple_meta,
                    )?;
                }
            }

            // Precompute per-complex-type inheritance caches and zero-alloc
            // local-name lookup indices once for the compiled schema.
            validator.resolve_substitution_groups()?;
            validator.finalize_validation_caches()?;
            validator.check_substitutions()?;
            validator.check_components(schema_doc, schema_elem)?;
        }

        Ok(validator)
    }

    fn parse_declarations(&mut self, source: &SchemaSource<'_>) -> XmlResult<()> {
        let schema_doc = source.doc;
        // Pass 2: Process all other top-level children
        for child in schema_doc.children(source.root) {
            if let Some(NodeKind::Element(elem)) = schema_doc.node_kind(child) {
                if !is_xs_element(elem) {
                    continue;
                }
                let local = &elem.name.local_name;

                match &**local {
                    "element" => {
                        let mut decl = parse_element_decl(
                            schema_doc,
                            child,
                            &source.target,
                            &source.local,
                            &source.target,
                            &self.attribute_groups,
                            &self.model_groups,
                            source.block_extension,
                            source.block_restriction,
                        )?;
                        if source.chameleon {
                            super::composition::chameleon_fixup_element_decl(
                                &mut decl,
                                &source.target,
                            );
                        }
                        let key = (source.target.clone(), decl.name.clone());
                        insert_component(&mut self.elements, key, decl)?;
                    }
                    "complexType" => {
                        let mut type_def = parse_complex_type(
                            schema_doc,
                            child,
                            &source.local,
                            &source.target,
                            &source.target,
                            &self.attribute_groups,
                            &self.model_groups,
                            source.block_extension,
                            source.block_restriction,
                        )?;
                        if source.chameleon {
                            super::composition::chameleon_fixup_type_def(
                                &mut type_def,
                                &source.target,
                            );
                        }
                        if let TypeDef::Complex(ref ct) = type_def {
                            if let Some(name) = &ct.name {
                                let key = (source.target.clone(), name.clone());
                                insert_component(&mut self.types, key, type_def)?;
                            }
                        }
                    }
                    "simpleType" => {
                        let mut type_def = parse_simple_type(schema_doc, child)?;
                        if source.chameleon {
                            super::composition::chameleon_fixup_type_def(
                                &mut type_def,
                                &source.target,
                            );
                        }
                        if let TypeDef::Simple(ref st) = type_def {
                            if let Some(name) = &st.name {
                                let key = (source.target.clone(), name.clone());
                                insert_component(&mut self.types, key, type_def)?;
                            }
                        }
                    }
                    _ => {
                        // Ignore other top-level declarations for now
                    }
                }
            }
        }

        Ok(())
    }
}
