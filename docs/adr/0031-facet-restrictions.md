# ADR 0031 - Validate facet restrictions before assessing instances

## Status

Accepted. Extends [ADR 0030](0030-xsd-facets-and-temporal-values.md)
and [ADR 0027](0027-xsts-instance-expectations.md).

## Context

A legal facet name says nothing about whether the value denotes a member
of the base type. Flattening inline restrictions also lost the distinction
between a sibling and an ancestor and discarded the fixed flag. An unused
declaration could therefore hide an invalid schema.

## Decision

After composition, check the resolved variety and built-in datatype, then
check each restriction step against its base. Retain the step boundaries
and fixed flags when flattening anonymous bases. Visit named bases first
with an explicit worklist. Each temporary summary borrows the effective
bounds and holds a bounded number of single-valued facets. Release the
summaries after checking components. Enumeration values use the same
base validation as instance values, including the original schema QName
bindings, list items, union selection and earlier restriction steps.
Section 4.3.5.2 interprets each enumeration literal in the immediate
base. A sibling whiteSpace facet changes candidate normalization and
the mapping of later restrictions. It cannot change that literal.
Checking literals can still require walking their base chains. With one
enumeration per step this can take quadratic work during construction.

Follow [Datatypes section 4.3](https://www.w3.org/TR/xmlschema11-2/#rf-facets)
for compatible lengths, digits, whitespace and bounds. An equal typed
redeclaration retains an inherited fixed value. Track fixed separately
for each bound name. For example, a fixed minInclusive of 10 permits a
new minExclusive of 11. It still forbids changing minInclusive to 12 in
a later step. A repeated exclusive endpoint may lie outside its own
range. Sections 4.3.8.4 and 4.3.9.4 permit equal exclusive endpoints in
one step, producing an empty interval. An inherited opposite endpoint
must be cleared strictly. A boolean restriction cannot
use enumeration under [section 3.3.2.3](https://www.w3.org/TR/xmlschema11-2/#boolean).
An enumeration on a union can select a boolean member.

Use XML whitespace for lexical normalization. Apply the XML Name
character classes to scalar and list values. Datatypes sections
3.4.21 through 3.4.24 permit a minus sign on unsigned zero. Compare decimal digits
exactly and floating values at the declared precision. NaN is unordered.
For [duration](https://www.w3.org/TR/xmlschema11-2/#duration), require
the same ordering at all four reference dates in section 3.3.6.1.
Use complete 400-year cycles and the remaining months, preserving arbitrary
precision seconds and fractional digits. Work and scratch storage for a
comparison are linear in the combined spelling lengths.

The statement that equality implies identical components conflicts with
the specified four-date test for P400Y and P146097D. Follow the explicit
algorithm. Both durations yield the same endpoint at every reference.
Use all four signed displacements and the exact fraction for identity
keys, enumeration and fixed values. A tie at one date alone is insufficient.

For complex content restriction, compare whether the derived particle and
the effective base accept an empty sequence, including inherited extension
segments. [Structures sections 3.4.6.3 and 3.4.6.4](../../specs/xmlschema11-1.html#derivation-ok-restriction)
require containment. After resolving substitution groups, compare total
and per-name occurrence ranges as well as wildcard namespace coverage.
Sequence and all sum counts, choice takes the range across live arms,
and repetition scales the endpoints. Skip disabled arms. Distinguish a
required empty choice from a group admitting the empty word.

For a base sequence with a unique position for each name, reject a
reversed sequence or a group permitting both orders. These checks are
necessary conditions. They do not prove general language containment,
including gaps in occurrence ranges, correlations between alternatives,
or all default binding constraints. Saturating large counts can hide
differences beyond the representable range.

Each restriction temporarily summarizes its own model and the effective
base. It never unrolls repetition counts. Work includes merging name
ranges at each nesting level, enumerating substitution members and
checking wildcard coverage. Many restrictions of a shared large base can
still revisit its particles. No linear whole-schema bound is assumed.

## XSTS decisions

Keep all catalog files intact. Two Microsoft XSD 1.0 instance verdicts
change under [float section 3.3.4.2](https://www.w3.org/TR/xmlschema11-2/#float)
and [double section 3.3.5.2](https://www.w3.org/TR/xmlschema11-2/#double).
Both simple and complex values in `float018_1917/float018_1917.i` and
`double018_1956/double018_1956.i` must be `+INF` and validate under 1.1.

Six schemas marked valid violate the following constraints. Require each
original constructor diagnostic, then correct exactly one occurrence in
memory and check the same instance and catalog verdict. Report these six
separately. Never count them as unmodified passes or offline skips.

| Microsoft group and instance | Original schema defect | Additional instance check |
| --- | --- | --- |
| `base64Binary_enumeration003_1321/base64Binary_enumeration003_1321.i` | `M0SyLMT=` ends in a sextet with nonzero unused bits. The B16 production in [section 3.3.16](https://www.w3.org/TR/xmlschema11-2/#base64Binary) excludes T. | Clear those two bits with `M0SyLMQ=`. Empty content must fail enumeration. |
| `NMTOKENS_minLength001_1464/NMTOKENS_minLength001_1464.v` | A zero minimum weakens the inherited minimum of one. | Restore one. The single token passes. |
| `NMTOKENS_minLength004_1467/NMTOKENS_minLength004_1467.v` | Same zero minimum with a maximum of two. | Restore one and keep the maximum. The single token passes. |
| `NMTOKENS_maxLength001_1468/NMTOKENS_maxLength001_1468.i` | A zero maximum contradicts the inherited minimum. | Retain zero and restrict a fresh list of NMTOKEN. The single token must fail maxLength. |
| `positiveInteger_maxExclusive001_1834/positiveInteger_maxExclusive001_1834.i` | maxExclusive 1 equals the inherited minimum. Use nonNegativeInteger. | 1 must fail maxExclusive 1. |
| `positiveInteger_maxExclusive002_1835/positiveInteger_maxExclusive002_1835.i` | Same invalid endpoint and correction. | 5 must fail maxExclusive 1. |

[Datatypes section 3.4.25](https://www.w3.org/TR/xmlschema11-2/#positiveInteger)
gives positiveInteger a minimum of 1.
[Section 4.3.8.4](https://www.w3.org/TR/xmlschema11-2/#rf-maxExclusive)
clause 3 requires maxExclusive to exceed that inherited minimum.
Both original schemas must fail construction with an invalid maxExclusive
facet restriction. The in-memory correction preserves the endpoint and
admits zero, as checked by `review_r19_xsts_positive_integer_max_exclusive`.

The NMTOKENS decisions follow [section 3.4.5.1](https://www.w3.org/TR/xmlschema11-2/#NMTOKENS)
and [section 4.3.2.4](https://www.w3.org/TR/xmlschema11-2/#rf-minLength).
The same minimum applies to IDREFS and ENTITIES. The focused tests in
`tests/review_properties.rs` include valid siblings for each change.
