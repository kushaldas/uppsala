# ADR 0033 - Reject empty and reserved namespace values on XSD imports

## Status

Proposed. The implementation is under review.

## Context

An `xs:import` lets a schema document refer to components in another
namespace. It can do so without loading another document. For example,
this schema has no external references and supplies no location hint.

```xml
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:m">
  <xs:import namespace="http://www.w3.org/2000/xmlns/"/>
</xs:schema>
```

[XSD 1.1 Structures section 1.3.2](https://www.w3.org/TR/xmlschema11-1/#sec-nss-special)
forbids components and source declarations from using the reserved
`xmlns` URI as their target namespace.
[Section 3.17.2](https://www.w3.org/TR/xmlschema11-1/#declare-schema)
explains why a schema with no target namespace omits `targetNamespace`
instead of supplying an empty string.

The distinction matters because an import declares no target namespace
of its own. [The import grammar](https://www.w3.org/TR/xmlschema11-1/#element-import)
types `namespace` as [`xs:anyURI`](https://www.w3.org/TR/xmlschema11-2/#anyURI),
which permits an empty string after whitespace normalization.
[Section 4.2.6.2](https://www.w3.org/TR/xmlschema11-1/#src-import)
clause 1 forbids self-import. Clauses 2 and 3 require a conforming schema
with a matching target namespace when resolution succeeds. They do not
explicitly require rejection of the example above when nothing resolves.

## Decision

Apply an additional Uppsala rule at schema construction. Reject an
explicit `xs:import/@namespace` that is empty or equals
`http://www.w3.org/2000/xmlns/` after XML character reference expansion
and removal of surrounding XML whitespace. Report `invalid namespace value`
in the document containing the import, including composed modules.

Neither value can identify a legal target namespace. Checking the import
before following its location hint gives the same diagnostic whether the
import is unused, the file is unavailable, or a resolver can load it.
This intentionally rejects some schemas that previously built successfully.

## Consequences

- To reference components with no target namespace from a namespaced
  schema, omit `namespace` on `xs:import`. A schema with no effective
  target namespace cannot use that form because it would import itself.
  [ADR 0024](0024-xsd-document-scope-and-redefinition.md) describes how
  chameleon includes acquire their effective namespace.
- Remove unused imports of the reserved `xmlns` URI. The distinct
  `http://www.w3.org/XML/1998/namespace` URI remains available.
- [ADR 0011](0011-xsd-import-schemalocation-hint.md) still allows an
  unavailable location hint to be skipped for an otherwise valid import.
- Empty `namespace=""` lists on `xs:any` and `xs:anyAttribute` remain
  legal under the [wildcard rules](https://www.w3.org/TR/xmlschema11-1/#declare-openness).

## Verification

The review found 15 cases where this one policy changed the result.
To reproduce them, vary the example above using each of the five attribute
spellings in each of the three schema contexts.

| Import attribute | Value after normalization |
| --- | --- |
| `namespace=""` | Empty string |
| `namespace=" &#x9;&#xA;&#xD;"` | Empty string |
| `namespace="http://www.w3.org/2000/xmlns/"` | Reserved URI |
| `namespace="&#xD;http://www.w3.org/2000/xmlns/&#x9;"` | Reserved URI |
| `namespace="http://www.w3.org/2000/xmlns&#x2f;"` | Reserved URI |

1. Keep `targetNamespace="urn:m"` and omit `schemaLocation`.
2. Omit both `targetNamespace` and `schemaLocation`.
3. Keep `targetNamespace="urn:m"` and add `schemaLocation="missing.xsd"`
   to the import.

Parse each document and call `XsdValidator::from_schema` without a base
path. No external document is loaded. Revision `1ba825d4` built all 15
schemas. With this policy, XML parsing succeeds and schema construction
rejects all 15. Changing the import namespace to `urn:q` succeeds in
all three contexts.

Run the focused regressions in [xsd_structures.rs](../../tests/xsd_structures.rs)
with `cargo test --test xsd_structures schema_representation_rejects_`.
They cover representative cases, including an import in a chameleon include.
