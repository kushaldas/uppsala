# ADR 0028 - Preserve value context through XSD assessment

## Status

Accepted. Extends [ADR 0025](0025-xsd-attribute-restrictions-and-wildcards.md).

## Context

The same QName spelling can identify different names in a facet and in an
instance. Different integer spellings can identify the same value. A union
can accept the same token through either an IDREF or a string member.
Comparing lexical strings or checking only the outer type loses these
distinctions. A boolean comparison also loses the distinction between an
unequal pair and an XPath type error.

## Decision

Use the schema literal's own namespace bindings and whitespace rules when
forming its typed value. Compare enumerations in value space for atomic,
list and union values. Keep a restriction's sibling patterns together as
alternatives and require a match at every inherited step. See [XSD 1.1
Datatypes, sections 4.3.4 and 4.3.5](https://www.w3.org/TR/xmlschema11-2/).

Validate supplied text under the governing type, including type alternatives
and instance overrides. Preserve other attribute and particle diagnostics.
Resolve explicit references to the four built-in XSI attributes during
construction and assessment. In particular, schemaLocation has a list of
anyURI values. See [Structures, sections 3.2.7 and 3.3.4.3](../../specs/xmlschema11-1.html).

Select union members in declaration order, separately per list item.
Use the winning type to register IDs and references. Attribute IDs bind
their owner, element IDs bind the containing element and a validation-root
ID has no containing element. Failed candidate trials have no side effects.

For XPath general comparisons, test the requested relation on each pair.
A recorded empty typed value yields no pairs even when its peer is
unassessed. Propagate incomparable assessed types as an evaluation error
so negation cannot turn the error into a successful assertion. Preserve
XPath 1.0 whole-set conversion for public boolean comparisons. See [XPath 2.0
general comparisons](https://www.w3.org/TR/xpath20/#id-general-comparisons)
and [XPath 1.0 section 3.4](https://www.w3.org/TR/1999/REC-xpath-19991116/#booleans).

## Consequences

The validator can repeat member selection when recording IDs. Keeping
selection independent of side effects prevents rejected alternatives from
leaking bindings. Each schema literal retains its text and a shared snapshot
of its in-scope namespaces. Resolve names when the selected datatype requires
them, including individual union members. The space for bindings depends on
the number and lengths of in-scope prefixes and URIs. Adding words to a
string does not add bindings.

Assertions and type alternatives use a subset of XPath 2.0. They share the
public path engine, with typed evaluation for predicates and scalar
expressions. Type alternatives see unassessed attributes. Keep integer and
decimal literals exact through comparison, addition, subtraction and
multiplication. Promote for float or double operands and explicit conversions.
Compare two strings by Unicode code point. Public XPath and XSLT keep their
XPath 1.0 number conversions. See [XPath 2.0 sections 3.1.1 and
3.4](https://www.w3.org/TR/xpath20/#id-arithmetic).

An empty or nilled element contributes no atomic items. Element-only
content raises FOTY0012 when atomized. Node selection, effective boolean
value and explicit string access remain available. Mixed and unassessed
elements supply untyped atomic text. See [XPath 2.0 section
2.5.2](https://www.w3.org/TR/xpath20/#id-typed-value).

Run `cargo test --test review_properties --test xpath_conformance --test xsd_union --test xsd_assertions --test xsd_identity`.
