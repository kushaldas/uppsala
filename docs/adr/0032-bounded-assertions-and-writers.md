# ADR 0032 - Bound assertion comparisons and writer stack use

## Status

Accepted.

## Context

A pair of list-typed nodes expands into a product of item counts.
Counting only node pairs missed this work. Similarly, a bounded output
buffer left a recursive serializer exposed to unbounded DOM depth. A
programmatically built document can exceed any parser depth setting.

## Decision

Pass the active XPath budget to the typed comparison. The existing charge
for each node pair covers its first item pair. Charge before each further
atomic comparison, with no reset between node pairs. Preserve existential
semantics for both equality and inequality, empty sequences, short circuit
success and type errors. An exhausted budget produces an assertion error.
This limits comparisons per expression. The cost of comparing the values
and the memory needed for atomization still depend on the input.

Use the same budget for arithmetic in predicates and other XSD tests.
Charge each atomic item in a sum. For decimal addition and subtraction,
charge the sum of the operand text lengths. For multiplication, charge
their product before allocating working digits. This bounds the nested
digit loops and keeps temporary storage linear in the operand lengths.
Short-circuited branches incur no arithmetic charge.

Use one iterative depth-first traversal for formatting, compact bytes and
namespace repair. Save open ancestors and indentation state, then unwind
before visiting a sibling. A fragment stops at its original root. A
document contributes no indentation level. Save the repaired name and
binding boundary for each open element. Restore the boundary on close so
shadowed prefixes become visible again. Bindings taken from a transient
compact view must outlive the view.

The traversal uses constant native stack depth, with heap state for open
ancestors, active namespace bindings and name repairs. Output size and
namespace lookup cost remain input dependent. Pretty printing can emit
quadratically many indentation bytes on a deep chain.

## Verification

The public tests exercise early and exhaustive comparisons at three list
sizes. A 512 KiB thread writes depth 512 with 90,000 bytes of leaf text
through both storage models with and without indentation. Compare bytes
across output APIs and against the source. Existing namespace repair,
escaping, partial writer failure and worker fallback tests remain in force.
