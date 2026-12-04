# ADR 0021: Flat compact-arena DOM and streaming 64-byte AVX2 structural bitmask parser

## Status

Accepted (2026-12-04). Builds on [ADR 0002](0002-simd-accelerated-byte-scanning.md),
[ADR 0009](0009-keep-parser-byte-scanning-dependency-free.md),
[ADR 0014](0014-simd-scalar-parity-and-differential-fuzzing.md),
[ADR 0015](0015-serializer-reserved-prefix-strip-idempotence.md), and
[ADR 0019](0019-direct-dom-construction-from-shared-tokenizer.md).

## Context

After [ADR 0019](0019-direct-dom-construction-from-shared-tokenizer.md) restored
direct DOM construction from `pull::Tokenizer`, `uppsala` v0.12.1 (`04c94918`)
parsed SAML documents 3.1x–3.5x faster than `libxml2`, but still ran at
~168–220 MiB/s on x86_64 Linux (Intel Core Ultra 7 155H, AVX2/BMI1/BMI2):

- Criterion `parse/saml` (29,955 B, 40 assertions, 484 nodes, 366 attributes,
  40 entity-bearing text nodes): **170.06 µs (168.0 MiB/s)**
- `performance-harness saml 301` (`-C target-cpu=native`):
  `saml-small` **18.17 µs** (3.47x vs `libxml2`),
  `saml-medium` **39.39 µs** (3.34x),
  `saml-large` **114.06 µs** (3.12x)
- Allocation/drop profile on `bench_saml_40` (29,955 B):
  **530 heap allocations**, **86 reallocations**, **197,784 B live DOM**
  (6.6x the input size), **166.42 µs parse**, **12.95 µs drop**, **179.75 µs total**.

### Diagnosis

Profiling the SAML hot loop with `perf record -e task-clock` and a counting
global allocator identified five distinct bottlenecks:

1. **Per-node heap churn and oversized DOM structs.**
   Each `NodeData` occupied 216 bytes (`Element` 120 B, `QName` 72 B,
   `Attribute` 96 B). Elements owned separate `Vec<Attribute>` and
   `Vec<(Option<Cow<str>>, Cow<str>)>` buffers, and every entity-expanded text
   or attribute value allocated its own `String`. Dropping a 30 KB SAML
   document required walking all nodes and freeing hundreds of small buffers
   (12.95 µs).
2. **Per-token SIMD calls and `Result<_, XmlError>` ABI overhead.**
   Every tag name, attribute name, attribute value, and text run invoked a
   separate SIMD helper with fresh load/setup work, and name helpers returned
   `Result<_, XmlError>` with a 56-byte error type passed via hidden `sret`
   stack slots even on the happy path.
3. **Store-to-load forwarding (STLF) stalls on the open-element stack.**
   Early profiling of a compact parser showed 15.2% self time stalled on
   mismatched-width stores and loads against open-element stack entries.
4. **SAML-specific hot-path misses and non-inlined scanner calls.**
   - Every `<saml:AttributeValue xmlns:xsi="..." xsi:type="xs:string">` in
     real SAML assertions carried both a namespace declaration and a prefixed
     attribute, bailing out of unprefixed attribute fast paths and thrashing a
     1-entry prefix cache between `"saml"` and `"xsi"`.
   - Entity-bearing attributes (e.g., `&amp;`, `&lt;`, `&gt;`) rolled back
     previously parsed attributes and fell back to the generic path.
   - `Block64::load_full_64` initially executed ~35 AVX2 ops per 32 bytes (21%
     of total time), and `Block64::scan_name_and_colon_end` was too large for
     LLVM to inline (8.4% of total time, executing 7 stack pushes, 6 pops, and
     `vzeroupper` ~850 times per SAML document).
5. **Eager DOM view materialization during XPath and serialization.**
   Calling `Document::node_kind(id)` from `write_node_to` and XPath node-test
   / string-value evaluation materialized full `NodeKind`/`Element`/`Attribute`
   views and per-element `seen_attrs`/namespace-planning vectors even on
   read-only parsed documents.

## Decision

Introduce a flat, index-based compact arena inside `Document<'a>` backed by a
streaming 64-byte AVX2/BMI1/BMI2 structural bitmask parser, while keeping
zero runtime crate dependencies ([ADR 0009](0009-keep-parser-byte-scanning-dependency-free.md)),
full public API compatibility, and exact W3C XML 1.0 + Namespaces parity.

### 1. Flat Compact-Arena DOM (`src/compact.rs`, `src/dom.rs`, `src/lib.rs`)

- Store parsed read-only documents in `CompactTree<'a>` using dense, flat
  arenas with `u32` indices:
  - `CompactNode` (40 B, down from 216 B `NodeData`) storing parent/child/sibling
    links, kind, span/tag offsets, interned namespace ID, and attribute slice.
  - `CompactAttr` (16 B power-of-two, down from 96 B `Attribute`) storing name
    and value spans/offsets, local-name offset, interned namespace ID, and
    source/owned flags.
  - `CompactNsDecl` (12 B) indexed via a sparse `NsDeclRange` side-table so
    elements without `xmlns` declarations pay zero per-element overhead.
  - Interned namespace URI table (12-bit IDs) and a single bump-allocated
    `owned_strings: String` buffer for entity-expanded text and attribute values.
- Preserve the existing `Document<'a>` API (`node_kind`, `element`, `text`,
  etc.) via a lazy per-node `OnceLock<Box<[OnceLock<NodeKind<'static>>]>>`
  `view_cache`. Erasing `'a` to `'static` strictly inside the private cache
  (and re-narrowing to `'a` on return) keeps `Document<'a>` covariant in `'a`,
  dropck-compatible with `src/xsd/`, and `Send + Sync`.
- On any DOM mutation, `Document::ensure_mutable()` transparently promotes the
  compact tree into the mutable `Vec<NodeData<'a>>` representation.
- If any compact index limit is exceeded (`>= 2 GiB` input, `> 1023` attributes
  on a single element, `> 4095` distinct namespace URIs) or a document uses
  constructs handled by the generic pipeline (such as DTD internal subsets),
  `CompactParser` returns `CompactOutcome::Overflow` and `Parser::parse`
  transparently falls back to `pull::build_document`.

### 2. Streaming 64-Byte AVX2 Structural Bitmask Classifier (`Block64` in `src/simd.rs`)

- Implement `Block64` (40 bytes: `base: usize` plus four `u64` masks:
  `non_name`, `colon`, `stop_text`, `stop_attr`) using `std::arch::x86_64`
  intrinsics only.
- `load_full_64` classifies 64 bytes in two 32-byte AVX2 passes (`c0`, `c1`)
  using shared nibble extraction (`(c >> 4) & 0x0F`) and dual `vpshufb` nibble
  LUTs (`LO_NAME`/`HI_NAME` for XML `NameChar`, `LO_SP`/`HI_SP` + `c & 0x80`
  for text/attribute stop sets), producing all four 64-bit masks in 8
  `vpmovmskb` instructions with zero stack frame.
- `load_tail_64` is split out as `#[cold] #[inline(never)]` and pads remaining
  `< 64` EOF bytes with `0x00`, which sets `non_name`, `stop_text`, and
  `stop_attr` at and past EOF while clearing `colon`.
- Each token scanner (`scan_name_and_colon_end`, `scan_content_clean`,
  `scan_attr_dquote_clean_pos`, `scan_ncname_end`) is split into a tiny
  `#[inline]` intra-block `tzcnt`/`bzhi` fast path and a `#[cold] #[inline(never)]`
  boundary-crossing slow path, eliminating per-token function-call and
  `vzeroupper` overhead.
- Exhaustive unit test `block64_matches_scalar_all_bytes_and_boundaries` verifies
  all 256 byte values across every offset and block boundary against the scalar
  reference classification ([ADR 0014](0014-simd-scalar-parity-and-differential-fuzzing.md)).

### 3. Unified AVX2/BMI1/BMI2 Compact Parser (`CompactParser::run_content_avx2` in `src/compact.rs`)

- Dispatched at runtime via `is_x86_feature_detected!("avx2") && is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2")`
  so default x86_64 builds get full AVX2/BMI speed without requiring
  `-C target-cpu=native` (and statically enabled when compiled with native CPU
  flags).
- Pack `CompactOpen` into two `u64` words written directly in
  `InlineStack::push_open`, eliminating the 15.2% STLF stall.
- Add a fused `<tag [attrs]>text</tag>` leaf-element fast path
  (`CompactTree::push_elem_and_text`) that skips open-stack push/pop and a
  second dispatch iteration, including SAML elements carrying `xmlns:*`
  declarations and prefixed attributes (`scan_start_element_attrs_blk`).
- Batch attribute writes directly into `tree.attrs` via raw pointers (`set_len`
  once per element), separate attribute prefix lookup (`resolve_attr_prefix`)
  from the element prefix cache so `xsi:type` does not evict `"saml"`, key
  prefix comparisons on `&[u8]` instead of `&str`, and expand predefined
  entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`) directly into
  `owned_strings` in-place (`scan_text_slow_blk`, `scan_attr_entities_blk`)
  without attribute rollback.

### 4. Shared Namespace, Pull Parser & Legacy Scanner Improvements (`src/namespace.rs`, `src/parser.rs`, `src/pull.rs`, `src/simd.rs`)

- Flatten `NamespaceResolver` to a flat stack with static `xml`/`xmlns`
  fallbacks.
- Add register-returning `scan_name_fast` in `src/parser.rs` (eliminating
  56-byte `XmlError` `sret` and `split_qname` on the hot path), upgrade
  SSSE3/AVX2 nibble-LUT scanners in `src/simd.rs`, and add fast closing-tag
  and zero-attribute paths to `pull::Tokenizer`.

### 5. Zero-Materialization Compact Serialization & XPath (`src/dom.rs`, `src/xpath.rs`)

- Add `Document::write_compact_node_to` to serialize intact `CompactTree`
  documents directly from flat arenas without populating `view_cache` or
  allocating per-element namespace/attribute tables. Elements with reserved
  `xmlns:` prefixes delegate to `write_node_to` so
  [ADR 0015](0015-serializer-reserved-prefix-strip-idempotence.md) semantics are
  preserved.
- Add compact query helpers (`node_kind_tag`, `elem_or_attr_name_ns`,
  `node_string_value`) and wire them into `src/xpath.rs` (`ResolvedTest::matches`,
  `string_value_of_node`, `PatternDispatch::could_match`, attribute/document
  checks) so XPath evaluation on parsed SAML documents does not materialize
  `view_cache`.

### Alternatives Rejected

- **Multi-slot buffered bitmasks (`Block256` / `Block512`).** Storing 192–384 B
  of `[Masks64; N]` on the stack proved slower than a direct 40-byte `Block64`
  because of index multiplication and 16-byte vector-store to 8-byte `shrxq`
  STLF stalls when copying slots.
- **Storing `NodeKind<'a>` directly inside `OnceLock`.** `OnceLock<T>` is
  invariant in `T`, which broke lifetime covariance required by `src/xsd/`.
- **Lazy/tape-only public API or external SIMD crates.** Rejected to preserve
  100% public API compatibility and the zero-dependency policy
  ([ADR 0009](0009-keep-parser-byte-scanning-dependency-free.md)).

## Results

Measured on x86_64 Linux (Intel Core Ultra 7 155H). "Baseline" is `v0.12.1`
(`04c94918`); "After" is this change.

### Criterion (`cargo bench --bench uppsala`, default x86_64 target)

| Benchmark | Baseline | After | Speedup |
|---|---:|---:|---:|
| `parse/saml` (29,955 B) | 170.06 µs (168 MiB/s) | **27.18 µs (1.03 GiB/s)** | **6.26x** |
| `parse/text_heavy` | — | **41.74 µs (2.16 GiB/s)** | — |
| `parse/attr_heavy` | — | **116.62 µs (514 MiB/s)** | — |
| `serialize/saml` | 131.6 µs (pre-compact) | **59.84 µs (477 MiB/s)** | **2.20x** |
| `serialize/text_heavy` | — | **65.20 µs (1.38 GiB/s)** | — |
| `pull/scan_saml` | 203.28 µs | **125.05 µs** | **1.63x** |
| `pull/to_dom_saml` | 254.83 µs | **163.45 µs** | **1.56x** |

### SAML Fixtures vs `libxml2` (`performance-harness saml 301`, `-C target-cpu=native`)

| Fixture | Size | Baseline | After (NS) | After (no-NS) | `libxml2` | vs Baseline | vs `libxml2` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `saml-small` | 3,467 B | 18.17 µs | **4.52 µs** | 4.13 µs | 68.40 µs | **4.02x** | **15.14x** |
| `saml-medium` | 9,144 B | 39.39 µs | **9.66 µs** | 8.79 µs | 130.94 µs | **4.08x** | **13.56x** |
| `saml-large` | 27,814 B | 114.06 µs | **25.64 µs** | 23.69 µs | 364.94 µs | **4.45x** | **14.23x** |

### Allocations, Live Memory & Drop (`uppsala-prof`, `-C target-cpu=native`)

| Fixture | Metric | Baseline | After | Improvement |
|---|---|---:|---:|---:|
| `bench_saml_40` (29,955 B) | Parse / Drop / Total | 166.42 / 12.95 / 179.75 µs | **25.76 / 0.61 / 26.37 µs (1.08 GiB/s)** | **6.82x total / 21.2x drop** |
| `bench_saml_40` | Allocs / Reallocs | 530 / 86 | **6 / 0** | **88.3x fewer allocs** |
| `bench_saml_40` | Live DOM Bytes | 197,784 B | **57,720 B** | **3.43x smaller** |
| `saml-large` (27,814 B) | Parse / Drop / Total | 109.81 / 10.49 / 120.26 µs | **25.36 / 0.64 / 26.01 µs (1.02 GiB/s)** | **4.62x total / 16.4x drop** |
| `saml-large` | Allocs / Live Bytes | 420 / 183,648 B | **5 / 53,904 B** | **84.0x fewer allocs / 3.41x smaller** |

### Verification

- `cargo test --release`, `cargo test --features fuzzing --lib`, and
  `RUSTFLAGS='-C target-cpu=native' cargo test`: all 748+ tests pass across
  all 24 test targets, including `w3c_xmlconf`, `w3c_xsts`, `pull_differential`,
  `namespace_conformance`, `xml_conformance`, `xpath_conformance`,
  `serialization_conformance`, `range_conformance`, `perf_regressions`, and
  `security_regressions`.
- `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, and
  `RUSTFLAGS='-C target-cpu=native' cargo clippy --all-targets -- -D warnings`:
  zero warnings and zero errors.

## Consequences

- **Parity between `CompactParser` and `pull::Tokenizer` is a hard invariant.**
  `CompactParser` is a fast-path DOM builder alongside `pull::Tokenizer` (which
  remains the pull-event and fallback builder from ADR 0019). Any change to XML
  1.0 well-formedness, namespace validation, security resource limits, or error
  positions must preserve exact agreement between both paths and pass
  `pull_differential`, `w3c_xmlconf`, and `security_regressions`.
- **Keep read-only consumers off `view_cache`.** New read-only `Document`,
  XPath, or serialization code should query `self.compact` directly rather than
  calling `node_kind()` on hot loops, so parsed SAML documents stay zero-copy
  and avoid materializing `NodeKind` views.
- **Overflow and mutation stay transparent.** Any future compact field packing
  must preserve checked bounds returning `CompactOutcome::Overflow` and keep
  `Document::ensure_mutable()` lossless.
- **Hardware ceiling for further parse gains.** Standalone SAML DOM parsing now
  exceeds 1.0 GiB/s (~95% of cycles spent inside `run_content_avx2` and
  `Block64::load_full_64`, with allocator and drop overhead near zero). Pushing
  standalone parsing toward 10x (~1.7 GiB/s) while keeping full W3C XML 1.0 +
  Namespaces DOM semantics would require AVX-512 support or a separate lazy/tape
  API that defers tree/namespace resolution until queried.
