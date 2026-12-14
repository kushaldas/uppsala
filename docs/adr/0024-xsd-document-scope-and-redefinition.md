# ADR 0024 - Preserve document scope during XSD composition

## Status

Accepted

## Context

An included document can use a model group or an attribute group declared in
its parent or in a later include. Resolving the complete graph accommodates
both orders. A lookup by expanded name alone also lets an unrelated sibling
supply the original for a redefinition, or a parent grant an import to a child.

## Decision

Apply [XSD 1.1 Part 1, section 3.17.6.2](../../specs/xmlschema11-1.html#src-resolve)
to component references in each source document. Resolve QNames with the
bindings at the reference. Check the effective target namespace, the built-in
schema namespaces and that document's own imports before component lookup.
A chameleon include acquires the including namespace. An import can omit its
location when another module supplies the components, as in [ADR 0011](0011-xsd-import-schemalocation-hint.md).

For [section 4.2.4](../../specs/xmlschema11-1.html#src-redefine), retain
include and redefine edges between module instances keyed by canonical path
and effective namespace. Record each directive even when its target was
loaded earlier. Check all originals on one directive in a single traversal
of its target's inclusion graph. A visited set bounds work on cycles. Import
edges do not contribute originals.

Require a readable source for a redefine with replacement children. Check the
original's name and component kind before installing replacements. Replacing
types must derive from their originals. A group can reference its original
at most once, with occurrence bounds 1..1 for model groups. Check these
constraints before expansion can erase duplicates or disabled particles.

## Consequences

Invalid imports, unbound reference prefixes and invalid redefinitions fail
during schema construction. A prefix binding alone cannot authorize an import.
An annotation-only redefine may still omit a readable target. The validator
does not attempt a general proof of language inclusion for a group replacement
without a self-reference.

Run `cargo test --test xsd_composition --test xsd_conformance` for direct,
transitive, cached, sibling, nested and chameleon cases.
