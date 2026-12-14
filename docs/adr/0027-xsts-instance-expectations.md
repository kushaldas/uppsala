# ADR 0027 - Check W3C XSD instance results by case

## Status

Accepted. Updates the test reporting in [ADR 0003](0003-ms-datatypes-anyuri-test-skip.md).

## Context

The bundled W3C XML Schema Test Suite predates XSD 1.1. A pass rate can
hide a new regression even when the total number of disagreements stays
constant. The previous runner also treated unreadable fixtures and schema
compilation errors as skips. A missing catalog could yield a passing test
with no instances assessed.

## Decision

Run the entire [XSTS target](../../tests/w3c_xsts.rs) in PR and release CI.
Identify each instance by suite, group name and instance name. Sun reuses
instance names across groups. Read the metadata as XML and check the number
of groups, distinct instance keys and distinct referenced files in each
suite. The two parser implementations must agree on every referenced file.

| Suite | Groups | Instances | Distinct files | Catalog matches | Corrected schemas | XSD 1.1 differences | Offline skips |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| NIST Datatypes | 3,953 | 19,217 | 23,170 | 18,957 | 0 | 260 | 0 |
| Microsoft DataTypes | 2,247 | 1,213 | 3,118 | 1,204 | 4 | 4 | 1 |
| Sun Combined | 52 | 199 | 251 | 199 | 0 | 0 | 0 |

Require successful XML parsing even when the instance is expected to fail
schema validation. Check the catalog verdict for every ordinary case. Keep
the [suite-specific QName settings](0001-configurable-qname-length-facet-enforcement.md)
and the [hexBinary metadata correction](0023-hex-binary-whitespace-and-w3c-4052.md).

### NIST root IDs

The [exact case list](../../tests/data/xsts-nist-root-ids.txt) names 130
atomic and 130 list instances marked valid. Under XSD 1.1 Part 1
[section 3.3.4.5](../../specs/xmlschema11-1.html#cvc-id) and
[section 3.17.5.2](../../specs/xmlschema11-1.html#sic-id), an ID in element
content identifies the parent element. These validation roots have no such
parent. Require exactly one missing binding error per token in input order.
The regression test `root_id_and_list_items_need_an_owner_in_the_validation_scope`
also checks the same content under an owner.

### Microsoft fixed ID

The catalog marks `dtZ107447_a_2245/dtZ107447_a_2245.i` invalid.
[W3C issue 4054](https://www.w3.org/Bugs/Public/show_bug.cgi?id=4054)
records the XSD 1.0 restriction on a fixed ID. XSD 1.1 Part 1
[section 3.3.6.1](../../specs/xmlschema11-1.html#e-props-correct) permits it.
The fixed values and instance values agree after whitespace collapse under
[section 3.3.4](../../specs/xmlschema11-1.html#cvc-elt). Require successful
validation. The regression test
`fixed_token_and_id_values_collapse_schema_and_instance_whitespace` also
checks unequal values.

### Microsoft year zero

The XSD 1.0 catalog marks `dateTime011_2008/dateTime011_2008.i` invalid.
Both the simple and complex content values are `0000-01-01T00:00:00`.
[XSD 1.1 Datatypes section 3.3.7.1](https://www.w3.org/TR/xmlschema11-2/#dateTime-value-space)
assigns year zero to 1 BCE. Require both witnesses and successful validation.
The regression tests `review_r16_date_lexical_space` and
`review_r16_year_rollovers` cover adjacent years and reject extra leading
zeros. See [ADR 0030](0030-xsd-facets-and-temporal-values.md).

### Microsoft positive infinity and invalid facet declarations

[ADR 0031](0031-facet-restrictions.md) lists the two positive infinity
instances accepted under XSD 1.1 and the four schema corrections. A
corrected case must first fail schema construction for the specified
reason, then match the original instance verdict with the correction.

### Microsoft offline include

Only `anyURI_a004_1339/anyURI_a004_1339.i` may skip instance validation.
The runner must read the files and observe the specific FTP include
rejection in [ADR 0003](0003-ms-datatypes-anyuri-test-skip.md). A different
error or successful compilation requires review.

## Consequences

Run `cargo test --test w3c_xsts --test xsd_structures` in a checkout with
the bundled corpus. Use `cargo test --test w3c_xsts xsts_ -- --nocapture`
to see the three suite summaries. Schema-only groups contribute to parser
coverage. Microsoft Structures remains an opt-in XSD 1.0 diagnostic.

Each exception must be used exactly once and must still disagree with the
catalog in the documented way. When updating fixtures, inspect each changed
case, remove obsolete exceptions and review coverage counts. Document any
new difference with a specification reference and a focused regression.
Changes to the checked diagnostic text also require review. Keep production
validation independent of the catalog.
