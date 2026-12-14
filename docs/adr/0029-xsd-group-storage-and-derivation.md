# ADR 0029 - Expand XSD group membership at consumers

## Status

Accepted. Extends [ADR 0024](0024-xsd-document-scope-and-redefinition.md),
[ADR 0025](0025-xsd-attribute-restrictions-and-wildcards.md) and
[ADR 0026](0026-xsd-particle-repetition-and-attribution.md).

## Context

A chain of N groups adding one attribute each retained N*(N+1)/2 uses
even when only its tip was referenced. Counting visits on empty groups
missed this cost. Computing all substitution memberships likewise retained
N*(N-1)/2 pairs for a chain without any particle consumers.

## Decision

Keep local attribute uses and direct references on each group. Resolve
wildcards in dependency order. For names declared multiple times, check
reverse reachability for conflicting uses even in unused groups. Expand
uses once per consuming type with a visited set shared across its explicit
and default groups. Preserve declaration identity and the namespace context
of group members when applying chameleon mapping.

A wildcard-free strongly connected component needs one wildcard search.
Every member reaches the same set of wildcards. When that set is nonempty,
preserve the search from each entry point because the first wildcard can
determine processContents. Check the local particle depth of every named
model group before construction, including unused definitions. Check the
combined depth again at each reference.

Validate every direct substitution affiliation. During particle discovery,
record the global heads referenced by named types, anonymous types and
model groups. Expand membership only for those heads. Keep the same
filtered membership index for particle attribution and instance matching.

Preserve explicit simpleContent syntax separately from the value reference
used by an attribute-only complexContent extension. Check base kind and
effective particle emptiability before accepting a restriction to empty.
While inherited attribute uses are still visible, check typed fixed values,
inheritable flags and wildcard coverage and strength. An extension that
inherits the lax child wildcard from anyType must assess known children.

[Structures sections 3.16.2.1 and 3.4.6.2](../../specs/xmlschema11-1.html)
permit `final="extension"` on a simple type. Reject an extension of that
type during schema construction. Within the supported subset, a simple
content restriction needs a complex base with simple content. The mixed,
emptiable base case requires an inline simple type, which the schema
reader already rejects as unsupported.

An inline empty sequence can leave an all group unchanged. A non-disabled
reference to a named empty sequence still maps to a particle. Combining it
with an all group would put all inside a sequence. See [XSD 1.1 Structures,
sections 3.4.2.3.3, 3.4.6.3, 3.6.2, 3.7.2 and 3.8.6.2](../../specs/xmlschema11-1.html).

## Consequences

For the single-consumer chain the group table retains N uses and N-1 direct
edges. An unused substitution chain retains no expanded memberships.
Many consumers can still require many expanded uses or memberships.
Repeated names, cycles and wildcard intersections can add construction work.
Logical entry counts do not measure peak allocation or elapsed time.

Run `just test-review` and `cargo test --test xsd_attribute_groups --test xsd_occurs --test xsd_structures`.
