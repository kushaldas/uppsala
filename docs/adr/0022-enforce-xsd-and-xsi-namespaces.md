# ADR 0022: Enforce XSD and XSI namespaces instead of prefix fallbacks

## Status

Accepted

## Context

An issue report showed that `XsdValidator::from_schema` silently accepted a
document whose root element was not in the W3C XML Schema namespace:

```rust
let doc = parse(r#"<xs:schema xmlns:xs="http://example.com"/>"#).unwrap();
let _ = XsdValidator::from_schema(&doc).unwrap(); // succeeded with no error
```

Per W3C XML Schema Definition Language (XSD) Part 1 §3.1.2 (*XML
Representations of Components*):

> A document in this form (i.e. a `<schema>` element information item) is a
> schema document. ... The key element information items in the XML
> representation of a schema are in the XSD namespace, that is their
> `[namespace name]` is `http://www.w3.org/2001/XMLSchema`.

An audit of `src/xsd/` uncovered three related namespace-checking gaps:

1. **Missing root-element check (`src/xsd/builder.rs`).**
   `XsdValidator::from_schema_with_composition_state` fetched
   `schema_doc.document_element()` and read `targetNamespace` /
   `elementFormDefault` / `blockDefault` without verifying that the root
   element's expanded name was `{http://www.w3.org/2001/XMLSchema}schema`. As a
   result, `<xs:schema xmlns:xs="http://example.com"/>`, `<schema/>`, and
   arbitrary XML documents like `<root/>` all constructed an empty validator
   without error (both directly and through `xs:include`/`xs:redefine`/`xs:import`).

2. **Prefix-based `xs`/`xsd` fallbacks (`src/xsd/builder.rs`,
   `src/xsd/parser.rs`, `src/xsd/composition.rs`).**
   Schema element matching checked
   `namespace_uri == Some(XS_NAMESPACE) || prefix == Some("xs") || prefix == Some("xsd")`,
   and several nested checks (`simpleType`, `list`, `restriction`, facet
   elements, and ancestor `schema` lookup in `local_attribute_is_qualified`)
   matched `local_name` without verifying the XSD namespace. Similarly,
   `resolve_type_name` and `parse_simple_type` (`restriction/@base`,
   `list/@itemType`) treated `xs:`/`xsd:` prefixes as XSD built-ins before
   resolving the prefix against in-scope namespace declarations — both
   misclassifying a foreign namespace bound to `xs:` as XSD and failing to
   recognize built-in `restriction/@base` types referenced through a custom
   prefix (such as `xmlns:s="http://www.w3.org/2001/XMLSchema"`).

3. **Prefix-based `xsi` fallbacks (`src/xsd/validation.rs`).**
   Instance validation fell back to `prefix == Some("xsi")` when looking up
   `xsi:type` and `xsi:nil` and when skipping `xsi:*` attributes during
   attribute/wildcard validation. An instance element declaring
   `xmlns:xsi="http://example.com"` therefore had foreign `xsi:*` attributes
   treated as XSI directives or silently ignored instead of rejected as
   undeclared attributes.

## Decision

Identify XSD schema elements and XSI instance attributes strictly by their
expanded namespace URIs, not by lexical prefix names:

- **Shared helpers (`src/xsd/mod.rs`):** introduce `is_xs_element`
  (`elem.name.namespace_uri.as_deref() == Some(XS_NAMESPACE)`) and
  `is_xsi_attribute` (`attr.name.namespace_uri.as_deref() == Some(XSI_NAMESPACE)`).
- **Schema root validation (`src/xsd/builder.rs`):** at the start of
  `XsdValidator::from_schema_with_composition_state`, require the document
  element to satisfy `is_xs_element(root_elem) && root_elem.name.local_name == "schema"`,
  returning `XmlError::validation(...)` otherwise. Because `xs:include`,
  `xs:redefine`, and resolvable `xs:import` targets build sub-validators
  through the same entry point, composed schema documents get the same check
  automatically.
- **Schema element & QName resolution (`src/xsd/builder.rs`,
  `src/xsd/composition.rs`, `src/xsd/parser.rs`, `src/xsd/facet_resolution.rs`,
  `src/xsd/types.rs`):** replace all `xs`/`xsd` prefix fallbacks with
  `is_xs_element`, gate inline `simpleType`, `list`, `restriction`, facet
  elements, and ancestor `schema` lookups with `is_xs_element`, and resolve
  prefixed type QNames in `resolve_type_name`, `list/@itemType`, and
  `restriction/@base` via `build_resolver_for_node` against `XS_NAMESPACE`.
  Preserve expanded `(namespace_uri, local_name)` QNames on `SimpleTypeDef`
  (`base_type_ref`, `item_type_ref`) across named and inline simple types,
  inherit resolved base types, facets, and list metadata through derivation
  chains (including cross-namespace imports and chameleon includes), and fail
  closed on unbound prefixes, unresolved references, or cycles instead of
  retaining a `String` fallback.
- **Instance `xsi:*` handling (`src/xsd/validation.rs`):** remove the
  `prefix == Some("xsi")` fallbacks in `resolve_xsi_type`, `xsi:nil` handling,
  and attribute/wildcard filtering so only attributes in
  `http://www.w3.org/2001/XMLSchema-instance` are recognized as XSI attributes.

## Consequences

- Invalid schema documents whose root element is not
  `{http://www.w3.org/2001/XMLSchema}schema` — including
  `<xs:schema xmlns:xs="http://example.com"/>`, `<schema/>`, and arbitrary
  non-schema XML — now fail fast with `XmlError::Validation` in both
  `XsdValidator::from_schema` and `XsdValidator::from_schema_with_base_path`
  (as well as `xs:include`/`xs:redefine`/`xs:import` targets).
- Valid schemas using the default namespace (`xmlns="http://www.w3.org/2001/XMLSchema"`)
  or any custom prefix (`xmlns:s="http://www.w3.org/2001/XMLSchema"`) work
  consistently across elements, facets, `restriction/@base`, and `list/@itemType`.
- Foreign elements or attributes that merely happen to use the `xs:`, `xsd:`,
  or `xsi:` prefix bound to a non-W3C URI are no longer misinterpreted as XSD
  or XSI constructs.
- W3C XML Schema Test Suite conformance (NIST, MS, and Sun suites plus pull
  differential checks) remains at 100%.
- Regression coverage in `tests/xsd_conformance.rs`:
  `xsd_schema_root_must_be_xs_schema`,
  `xsd_ignores_non_xs_children_with_xs_or_xsd_prefix`,
  `xsi_attributes_require_xsi_namespace`,
  `xsd_include_and_import_reject_invalid_schema_root`,
  `xsd_simple_type_base_and_list_item_preserve_qnames_and_inherit_facets`, and
  `xsd_simple_type_rejects_unbound_unresolved_and_cyclic_references`.
