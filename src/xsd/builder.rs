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

use crate::dom::{Document, NodeId, NodeKind};
use crate::error::XmlResult;

use super::composition::{insert_component, process_schema_composition, CompositionState};
use super::facet_resolution::{
    resolve_inline_simple_types_in_attributes, resolve_inline_simple_types_in_content_model,
    resolve_inline_simple_types_in_type_ref, resolve_named_simple_types,
};
use super::is_xs_element;
use super::parser::{
    parse_attribute_decl, parse_complex_type, parse_element_decl, parse_simple_type,
};
use super::types::{TypeDef, XsdValidator};
use super::SchemaAttributes;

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
    pub(super) root: NodeId,
    pub(super) redefines: &'a [NodeId],
    pub(super) target: Option<String>,
    pub(super) local: Option<String>,
    pub(super) block_extension: bool,
    pub(super) block_restriction: bool,
    pub(super) chameleon: bool,
}

impl<'a> SchemaSource<'a> {
    pub(super) fn new(
        doc: &'a Document<'a>,
        inherited: Option<String>,
        redefines: &'a [NodeId],
    ) -> Self {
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
            crate::parser::xml_tokens(elem.schema_attribute("blockDefault").unwrap_or(""))
                .any(|t| t == "#all" || t == method)
        };
        Self {
            doc,
            root,
            redefines,
            local,
            chameleon: declared.is_none() && target.is_some(),
            target,
            block_extension: blocks("extension"),
            block_restriction: blocks("restriction"),
        }
    }

    /// Original declarations precede replacements, in dependency order.
    pub(super) fn groups(&self, kind: &'static str) -> impl Iterator<Item = (NodeId, bool)> + '_ {
        std::iter::once(self.root)
            .chain(self.redefines.iter().copied())
            .flat_map(move |parent| {
                self.doc.children_iter(parent).filter_map(move |id| {
                    let elem = self.doc.element(id)?;
                    (is_xs_element(elem) && elem.name.local_name == kind)
                        .then_some((id, parent != self.root))
                })
            })
    }
}

impl XsdValidator {
    /// Build a validator from a parsed XSD schema document.
    ///
    /// This entry point uses only the supplied document. For local includes,
    /// imports and redefinitions use [Self::from_schema_with_base_path].
    /// A nonempty `xs:redefine` needs a base path for checking its originals.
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
    ///
    /// The schema's `defaultAttributes` attribute must contain a single QName
    /// even when no complex type uses the attribute group (§3.17.2).
    ///
    /// ```
    /// use uppsala::{parse, XsdValidator};
    /// let schema = parse(r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
    ///     defaultAttributes="A B"/>"#).unwrap();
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
    /// Each document must import the foreign namespaces used by its
    /// component references. Another document can supply the location for
    /// an import. A namespace prefix alone does not grant access.
    ///
    /// # Errors
    ///
    /// In addition to [Self::from_schema] errors, a redefinition with
    /// replacement components fails if the source cannot be read or lacks
    /// an original of the same name and kind. Unavailable import locations
    /// remain optional hints.
    ///
    /// ```
    /// use uppsala::{parse, XsdValidator};
    /// let schema = parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'
    ///     xmlns:g='urn:groups'><xs:complexType name='T'>
    ///     <xs:group ref='g:Items'/></xs:complexType></xs:schema>").unwrap();
    /// let error = XsdValidator::from_schema_with_base_path(&schema, None).err().unwrap();
    /// assert!(error.to_string().contains("requires an import"));
    /// ```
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
        let mut validator = XsdValidator {
            elements: HashMap::new(),
            types: HashMap::new(),
            global_attributes: HashMap::new(),
            notations: Default::default(),
            attribute_groups: HashMap::new(),
            model_groups: HashMap::new(),
            identities: HashMap::new(),
            enforce_qname_length_facets: options.enforce_qname_length_facets,
            substitution_groups: HashMap::new(),
            lenient: options.lenient,
            elements_by_local: HashMap::new(),
            types_by_local: HashMap::new(),
            global_attrs_by_local: HashMap::new(),
            subst_by_local: HashMap::new(),
            inline_caches: Default::default(),
            validation_threads: 0,
            has_context_defaults: false,
        };

        let schema_elem = super::composition::schema_root(schema_doc)?;
        super::representation::check_document(schema_doc, schema_elem, None)?;
        let mut state = CompositionState::default();
        let mut root = SchemaSource::new(schema_doc, None, &[]);
        let redefines = match base_path {
            Some(path) => process_schema_composition(&root, path, &mut state, 0)?,
            None => {
                if schema_doc.children_iter(schema_elem).any(|id| {
                    schema_doc
                        .element(id)
                        .is_some_and(|e| is_xs_element(e) && e.name.local_name == "redefine")
                        && super::composition::has_replacements(schema_doc, id)
                }) {
                    return Err(crate::error::XmlError::validation(
                        "A nonempty xs:redefine requires a schema base path",
                    ));
                }
                Vec::new()
            }
        };
        state.check_originals(schema_doc)?;
        root.redefines = &redefines;
        let mut sources: Vec<_> = state
            .documents
            .iter()
            .map(|module| SchemaSource::new(&module.doc, module.target.clone(), &module.redefines))
            .collect();
        sources.push(root);

        // A group can depend on globals in the including document or a
        // later sibling. Complete each pass across the whole composition.
        for source in &sources {
            for child in source.doc.children_iter(source.root) {
                if source
                    .doc
                    .element(child)
                    .is_some_and(|e| is_xs_element(e) && e.name.local_name == "attribute")
                {
                    let mut decl = parse_attribute_decl(source.doc, child, &source.target)?;
                    decl.namespace = source.target.clone();
                    decl.qualified = true;
                    if source.chameleon {
                        super::composition::chameleon_fixup_attribute_decls(
                            std::slice::from_mut(&mut decl),
                            &source.target,
                        );
                    }
                    let key = (decl.namespace.clone(), decl.name.clone());
                    insert_component(&mut validator.global_attributes, key, decl)?;
                }
            }
        }
        super::attribute_groups::build_attribute_groups(&sources, &mut validator)?;
        super::model_groups::build_model_groups(&sources, &mut validator)?;
        let mut next_id = 0;
        for module in &sources {
            validator.parse_declarations(module)?;
            super::composition::redefine_types(module, &mut validator, &mut next_id)?;
        }
        drop(sources);
        drop(state);

        // Simple-type resolution (run once on the fully composed top-level
        // schema so partial included/redefined modules can reference parent
        // or sibling types and chameleon fixups run first):
        //   1. Resolve all named simpleType `base_type_ref` and `item_type_ref`
        //      chains across namespaces, inheriting base types, facets, and
        //      list metadata, and rejecting cycles or unresolved references.
        //   2. Resolve all inline simpleTypes in global elements, global
        //      attributes, attribute groups, model groups, and complex types.
        let named_simple_meta = resolve_named_simple_types(&mut validator.types)?;

        for elem_decl in validator.elements.values_mut() {
            resolve_inline_simple_types_in_type_ref(&mut elem_decl.type_ref, &named_simple_meta)?;
            for alt in &mut elem_decl.alternatives {
                resolve_inline_simple_types_in_type_ref(&mut alt.ty, &named_simple_meta)?;
            }
        }

        for attr_decl in validator.global_attributes.values_mut() {
            resolve_inline_simple_types_in_type_ref(&mut attr_decl.type_ref, &named_simple_meta)?;
        }

        for ag in validator.attribute_groups.values_mut() {
            resolve_inline_simple_types_in_attributes(&mut ag.attributes, &named_simple_meta)?;
        }

        for mg in validator.model_groups.values_mut() {
            resolve_inline_simple_types_in_content_model(&mut mg.content, &named_simple_meta)?;
        }

        for td in validator.types.values_mut() {
            if let TypeDef::Complex(ct) = td {
                resolve_inline_simple_types_in_attributes(&mut ct.attributes, &named_simple_meta)?;
                resolve_inline_simple_types_in_content_model(&mut ct.content, &named_simple_meta)?;
            }
        }

        // Precompute per-complex-type inheritance caches and zero-alloc
        // local-name lookup indices once for the compiled schema.
        validator.resolve_substitution_groups()?;
        validator.finalize_validation_caches(schema_doc)?;
        validator.check_substitutions()?;
        validator.check_components(schema_doc, schema_elem)?;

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
                    "notation" => {
                        let name = elem
                            .schema_attribute("name")
                            .expect("checked notation name");
                        if !self
                            .notations
                            .insert((source.target.clone(), name.to_owned()))
                        {
                            return Err(crate::error::XmlError::validation(format!(
                                "Duplicate notation declaration '{name}'"
                            )));
                        }
                    }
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
