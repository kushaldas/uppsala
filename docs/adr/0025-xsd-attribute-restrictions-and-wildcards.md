# ADR 0025 - Preserve attribute constraints through XSD derivation

## Status

Accepted

## Context

A restriction of a required integer attribute could remove it or replace its
type with string. Wildcard processing also varied with the spelling of a
complex type. Intersecting two disjoint namespace sets and then adding a
third group could let every namespace through.

## Decision

While building each restriction's cache, check the inherited attribute use
before replacing it. Preserve required uses and check the candidate type
against the inherited type using the existing derivation walk. Follow
references to global declarations on both sides. An attribute without a
declared or inline type has the simple-type root `xs:anySimpleType`.
See [XSD 1.1 Part 1, section 3.4.6.3](../../specs/xmlschema11-1.html#sec-derivation-ok-restriction).

Apply sections 3.4.2.5 and 3.6.2.2 to direct types, extensions, restrictions
and attribute groups. Intersect the namespace sets of all referenced
wildcards and the local wildcard. A local wildcard supplies `processContents`.
Otherwise use the first referenced wildcard in document order. Include the
schema's default attribute group after explicit groups when applicable.

Keep an empty intersection as a wildcard with an empty namespace list.
An absent wildcard means no constraint has been accumulated yet. Only after
computing the complete wildcard does an extension union it with the base
wildcard.

## Consequences

A restriction from `xs:int` to `xs:short` preserves the type relationship.
A change from `xs:string` to `xs:int` does not. The inheritance cache still
shares unchanged uses with the base. Checking a replacement also incurs the
cost of following its type derivation.

Run `cargo test --test xsd_attribute_groups --test xsd_structures` and
`cargo test --lib test_restriction_chain_shares_base_attributes_without_copying`.
