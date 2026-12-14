# ADR 0023 - Reject embedded whitespace in xs:hexBinary

## Status

Accepted

## Context

The bundled W3C XML Schema Test Suite predates the resolution of
[W3C issue 4052](https://www.w3.org/Bugs/Public/show_bug.cgi?id=4052).
Microsoft instance `hexBinary003_2069.v` contains `ab cd` in both simple
and complex content. The original metadata marks it valid and records a
query about that expectation. The W3C resolved the issue in 2008 and
agreed that the instance is invalid.

[XML Schema Part 2, section 3.2.15](https://www.w3.org/TR/xmlschema-2/#hexBinary)
defines an octet as a pair of hex digits. Whitespace collapse removes
leading and trailing XML whitespace but leaves a space between the pairs
in `ab cd`. That space is outside the lexical grammar.

## Decision

Apply the W3C correction to the instance expectation in
[`msMeta/DataTypes_w3c.xml`](../../test-data/xsts/xmlschema2006-11-06/msMeta/DataTypes_w3c.xml).
Keep the input XML, schema and test runner unchanged. The instance stays
in the conformance count and must fail validation. When refreshing the
suite, check the upstream expectation before carrying the correction forward.

Use the same scanner for lexical validation and decoded length. For example,
` abCD ` has length two and `ab cd` has no decoded length. A list of
`xs:hexBinary` can still contain two items separated by XML whitespace.
The separate `xs:base64Binary` grammar also allows XML whitespace within
a value. Neither grammar treats a nonbreaking space as XML whitespace.

## Consequences

- Documents relying on embedded spaces in an atomic hex value now fail
  validation, including in [lenient mode](0012-libxml2-lenient-datatype-mode.md).
- Run `cargo test --lib binary_values_use_xml_whitespace_and_decoded_lengths`
  for the lexical and facet cases. Run
  `cargo test --test w3c_xsts xsts_ms_datatypes -- --nocapture` to check
  the per-instance results. The aggregate pass threshold alone would allow
  this case to regress.
- The [QName length setting](0001-configurable-qname-length-facet-enforcement.md)
  and the [offline schema skip](0003-ms-datatypes-anyuri-test-skip.md)
  remain separate decisions.
