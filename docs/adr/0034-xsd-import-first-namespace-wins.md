# ADR 0034: Ignore subsequent `xs:import` location hints for an already-imported namespace

## Status

Accepted

## Context

Enforcing [XSD 1.1 Part 1 §3.17.6.1 (`sch-props-correct` clause 2)](../../specs/xmlschema11-1.html#sch-props-correct)
in `insert_component` rejects any duplicate global schema component name in the
same symbol space across distinct schema documents. Previously, external modules
were deduplicated only by `(canonical_path, target_namespace)`.

Real-world composite schemas such as pyFF's `schema.xsd` import the same foreign
namespace through two distinct filenames:

1. `schema.xsd` imports `ws-federation.xsd`, which imports
   `urn:oasis:names:tc:SAML:2.0:metadata` from `saml-schema-metadata-2.0.xsd`.
2. `schema.xsd` then imports `urn:oasis:names:tc:SAML:2.0:metadata` from
   `sstc-saml-schema-metadata-2.0.xsd` (an earlier OASIS copy differing only in
   `<xs:annotation><xs:documentation>`).

Because the two files have different canonical paths, Uppsala loaded both and
failed schema construction with `Duplicate schema component 'entityIDType'`,
even though libxml2, lxml, and Xerces all accept the schema.

[XSD 1.1 Part 1 §4.2.6.2 (`src-import`)](../../specs/xmlschema11-1.html#src-import)
explicitly anticipates this pattern in its normative note:

> Given that the `schemaLocation` `[attribute]` is only a hint, it is open to
> applications to ignore all but the first `<import>` for a given namespace,
> regardless of the actual value of `schemaLocation`, but such a strategy risks
> missing useful information when new `schemaLocation`s are offered.

This extends [ADR 0011](0011-xsd-import-schemalocation-hint.md), which already
treats `xs:import/@schemaLocation` as a hint while keeping `xs:include` and
`xs:redefine` strict.

## Decision

During schema composition (`process_schema_composition`), track each target
namespace (including the absent / no-target namespace) that has already been
supplied by a resolved `xs:import`.

- Once a resolved `xs:import` succeeds for a namespace (parses as a well-formed
  `<xs:schema>` with matching `targetNamespace`), record that namespace on
  `CompositionState` before descending into its directives.
- Ignore `schemaLocation` on any subsequent `xs:import` for that same namespace.
- Do **not** record a namespace when an `xs:import` omits `schemaLocation` or
  its location hint is skipped as unresolvable under
  [ADR 0011](0011-xsd-import-schemalocation-hint.md); a later resolvable
  `xs:import` for that namespace still loads.
- Do **not** pre-seed the entry schema's own `targetNamespace`, and never apply
  this rule to `xs:include` or `xs:redefine`.

All other schema representation and component constraints remain unchanged:

- Per-document import licensing ([ADR 0024](0024-xsd-document-scope-and-redefinition.md),
  §3.17.6.2), self-import rejection (`src-import` clause 1), and forbidden
  namespace URI rejection ([ADR 0033](0033-xsd-import-namespace-policy.md)) still
  run in `representation::check_document` on every document before composition.
- The first resolvable `xs:import` for a namespace must still be well-formed
  and match the declared `targetNamespace`.
- `xs:include` and `xs:redefine` within an imported module still load all
  included files and enforce `sch-props-correct` clause 2 strictly.

## Consequences

- Composite schemas like pyFF's `schema.xsd` build and validate out of the box,
  matching libxml2, lxml, and Xerces default behavior without requiring an
  opt-in flag or maintaining brittle component-by-component structural equality.
- Known §4.2.6.2 trade-off: a schema that splits a single foreign namespace
  across two disjoint files imported via separate `xs:import` directives without
  a unifying `xs:include` (such as MS Structures `schG5` and `schG12`) will only
  load the first resolved file. If that pattern is ever required, an opt-in
  `XsdOptions` flag (analogous to Xerces's `honour-all-schemaLocations`,
  defaulting to `false`) can be added later without changing default behavior.
- W3C XSTS conformance (`NIST`, `MS DataTypes`, `Sun Combined`) is unaffected.

## Verification

Regression tests in [tests/xsd_composition.rs](../../tests/xsd_composition.rs):

- `subsequent_import_for_already_imported_namespace_uses_first_document`
- `no_namespace_import_deduplicates_by_first_resolved_document`
- `unloaded_import_hints_do_not_suppress_later_resolvable_import`
- `first_resolvable_import_still_validates_target_and_well_formedness`
- `imported_module_includes_remain_loaded_and_strict`
- `cached_import_records_namespace_for_named_and_no_namespace_imports`
