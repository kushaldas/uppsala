# ADR 0030 - Resolve XSD facets and compare temporal values consistently

## Status

Accepted. Extends [ADR 0028](0028-xsd-value-assessment.md) and
[ADR 0029](0029-xsd-group-storage-and-derivation.md).

## Context

An unused type could hide an invalid pattern. Checking facets before
resolving a base could also confuse a union with a list of union members.
At assessment time a fixed value, a bound and an identity constraint could
give different answers about the same midnight or long year.

## Decision

Compile all pattern alternatives during schema construction and share the
compiled set when a declaration is cloned. Check the supported facets
against the resolved variety, including restrictions through simple content.
For example, a list of union members permits a length constraint on its item
count. A scalar union only permits pattern and enumeration among the facets
we implement. See [Datatypes sections 2.4.1.2 and 2.4.1.3](https://www.w3.org/TR/xmlschema11-2/#dt-union).

For simple content, use the governing whitespace rule for explicit text,
defaults and fixed values before checking inherited facets. Each enumeration
literal retains the bindings and whitespace mode at its own declaration.
An atomic QName requires one bound name. A list checks each token, while a
union can select a string member for a token with an unbound prefix.
See [Datatypes sections 4.3.4 to 4.3.6](https://www.w3.org/TR/xmlschema11-2/#rf-pattern).

Measure string length in XML characters. Keep the existing units for
binary values, lists and the [QName option](0001-configurable-qname-length-facet-enforcement.md).
For [totalDigits](https://www.w3.org/TR/xmlschema11-2/#rf-totalDigits)
ignore integer padding and trailing fractional zeros. The scale still
matters, so a limit of one admits 0.1 and excludes 0.01.

Use the same calendar key for comparisons and identity constraints.
Store the signed decimal year, whole seconds in that year, exact fractional
digits and timezone presence. A year can exceed machine integer bounds.
Gregorian leap years repeat every 400 years, so the final four digits
suffice for the leap test. A timezone adjustment or end-of-day carry can
cross one year boundary. Adjust the decimal year only at that boundary.
Keep timezone-free values separate and compare their possible UTC interval
when only one operand has a timezone.

Under [Datatypes sections 3.3.7 and 3.3.8](https://www.w3.org/TR/xmlschema11-2/#dateTime),
24:00:00 maps to midnight for time and advances the day for dateTime.
Year zero is legal. The [XSTS decision](0027-xsts-instance-expectations.md)
records the affected Microsoft case.

## Consequences

Invalid patterns and unsupported facet combinations fail at schema build
even if no instance reaches them. The type cache shares union members
and retains the whitespace mode for each simple content layer. Temporal
keys take space proportional to the year and fraction lengths. They do
not impose an integer conversion cutoff.

Run `cargo test --test review_properties --test w3c_xsts`.
