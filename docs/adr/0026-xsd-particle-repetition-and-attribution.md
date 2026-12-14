# ADR 0026 - Distinguish repeated matches from competing XSD particles

## Status

Accepted

## Context

A sequence repeated twice contains an element x that occurs once or twice.
Two x children satisfy the model by taking one per repetition. Greedily
consuming both children in the first repetition rejects that document.
Conversely, repeating a sequence of required a then optional a can put two
different declarations in competition for the second child.

## Decision

At schema construction, compare the positions that can still consume a child
at the end of one repetition with the positions that can start the next.
Only distinct particles compete. Respect optional prefixes and suffixes,
substitutions and wildcard overlap. See [XSD 1.1 Part 1, section 3.8.6.4](../../specs/xmlschema11-1.html#cos-nonambig).

Also check [section 3.8.6.3](../../specs/xmlschema11-1.html#cos-element-consistent)
for declarations with the same expanded name. Compare named types, ordered
type alternatives, XPath expressions and namespace bindings, and the
effective default type. Use a conservative comparison. The validator does
not prove equivalence of different XPath expressions.

At validation, a run of n items can fill k repetitions of a particle with
bounds m through M when `k*m <= n <= k*M`. Track the fewest repetitions
needed and the extra repetitions available to meet the enclosing minimum.
Use this rule for choice alternatives and for a sequence whose other members
can all match empty. A single-use group containing one member preserves that
member's bounds. A wildcard can yield to a reachable explicit element only
at a feasible boundary.

## Consequences

The matcher scans the run without enumerating partitions or replaying
validation side effects. Work depends on actual children even with unbounded
occurrences. This handles runs of one matching term, without implementing
general backtracking across arbitrary nested models.

Run `cargo test --test xsd_occurs` for exact and variable bounds, optional
suffixes, repeated wildcards, enclosing elements and type tables.
