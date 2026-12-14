# Uppsala

A **zero-dependency** pure Rust XML library.

Uppsala implements the core XML stack from parsing through schema validation,
with no external crates. The parser, DOM, XPath engine, XSD validator, and XSD
regex engine are built from scratch.

## Features

- **XML 1.0 (Fifth Edition)** parsing and well-formedness checking
- **Namespaces in XML 1.0 (Third Edition)** with prefix resolution and scoping
- **Pull parser** (`PullParser`) — a streaming event API sharing the same
  well-formedness checks, namespace semantics, and hardening switches as the
  DOM parser
- **Arena-based DOM** with tree mutation (insert, remove, replace)
- **XPath 1.0** evaluation (all axes, functions, predicates, operators)
- **XSD 1.1 validation subset** (structures + datatypes, 40+ built-in types)
- **XSD regex engine** (custom NFA matcher for pattern facets)
- **Accelerated parsing & C14N** (compact-arena DOM with runtime-dispatched
  64-byte AVX2/BMI1/BMI2 structural bitmask parsing and SSE2 scanners on
  x86_64; scalar fallback elsewhere)
- **Serialization** with round-trip fidelity, pretty-printing, and streaming output
- **XmlWriter** for imperative XML construction without a DOM
- **UTF-16 auto-detection** (LE/BE with or without BOM)
- **XSLT 1.0 support** We have minimal support for XSLT 1.0, will be added fully in the future.

## Conformance

Uppsala is tested against the W3C conformance suites:

| Suite | Pass Rate | Tests |
|-------|-----------|-------|
| W3C XML Conformance (not-wf) | 100% | 631/631 |
| W3C XML Conformance (valid) | 100% | 531/531 |
| W3C XML Conformance (invalid) | 100% | 46/46 |
| W3C XSD -- NIST Datatypes | 98.6% | 18,957/19,217 |
| W3C XSD -- Sun Combined | 100% | 199/199 |
| W3C XSD -- MS DataTypes | 99.3% | 1,204/1,212 |

The XSD percentages show agreement with the bundled catalog. CI checks
each case against its catalog verdict or a documented exception. The
[conformance policy](docs/adr/0027-xsts-instance-expectations.md) explains
the 260 NIST root ID cases and the Microsoft fixed ID, year zero and positive infinity cases.

The MS DataTypes count includes the [W3C issue 4052 correction for hexBinary](docs/adr/0023-hex-binary-whitespace-and-w3c-4052.md)
and reports [four corrected schemas](docs/adr/0031-facet-restrictions.md) separately from unmodified matches.
It excludes [one offline schema skip](docs/adr/0003-ms-datatypes-anyuri-test-skip.md).
The [QName length facet decision](docs/adr/0001-configurable-qname-length-facet-enforcement.md)
explains the different NIST and MS settings.

```bash
# Run all tests
cargo test

# Run W3C XML Conformance Suite (~1208 tests)
cargo test --test w3c_xmlconf

# Run the selected W3C XML Schema instance suites
cargo test --test w3c_xsts

# Show per-suite counts
cargo test --test w3c_xsts xsts_ -- --nocapture
```

## Performance

Uppsala parses directly into a flat compact-arena DOM using a runtime-dispatched
64-byte AVX2/BMI1/BMI2 structural bitmask scanner on x86_64 (with SSE2 and
scalar fallbacks elsewhere). Performance depends heavily on the document shape:
long plain-text spans and ASCII-heavy XML favor the bulk scanners, while very
small documents are dominated by fixed parser overhead.

The tables below compare release builds (`RUSTFLAGS='-C target-cpu=native'`) of
Uppsala 0.12.2 (`5c7e1c15`) against a local static release build of libxml2
2.16.0 (`c8eaf223`, `-O3 -DNDEBUG -fno-semantic-interposition -march=native`),
called directly through `xmlReadMemory` on an AMD EPYC 7551 server (4 vCPU VM,
Debian 13, pinned with `taskset -c 0`). Results are median in-memory parse times
(301 samples); values above `1.0` mean Uppsala parsed faster than libxml2.

| Input | Size | Uppsala ns | Uppsala no-ns | libxml2 | Ratio ns | Ratio no-ns |
|---|---:|---:|---:|---:|---:|---:|
| SAML small | 3.4 KB | 10.6 us | 8.8 us | 121.9 us | 11.50x | 13.82x |
| SAML medium | 8.9 KB | 23.8 us | 19.2 us | 184.6 us | 7.77x | 9.62x |
| SAML large | 27.2 KB | 31.0 us | 26.4 us | 336.5 us | 10.85x | 12.73x |
| SAML metadata aggregate | 666.3 KB | 840.1 us | 613.7 us | 8.901 ms | 10.60x | 14.50x |
| Atom feed archive | 848.2 KB | 773.1 us | 734.4 us | 12.064 ms | 15.60x | 16.43x |
| SOAP invoice batch | 715.2 KB | 877.8 us | 626.5 us | 10.526 ms | 11.99x | 16.80x |
| pyFF sample metadata | 3.5 KB | 7.0 us | 4.9 us | 63.6 us | 9.13x | 12.92x |
| libxml2 `nvdcve_0.xml` | 287.4 KB | 599.6 us | 487.3 us | 4.739 ms | 7.90x | 9.72x |
| libxml2 `comps_0.xml` | 607.9 KB | 994.1 us | 1.002 ms | 9.445 ms | 9.50x | 9.43x |

The main production target is SAML: namespace-heavy assertions, requests, and
federation metadata aggregates. On real-world SAML files on the same server
(1001 samples; SWAMID 31 samples; eduGAIN 5 samples):

| Input | Size | Uppsala ns | Uppsala no-ns | libxml2 | Ratio ns | Ratio no-ns |
|---|---:|---:|---:|---:|---:|---:|
| `saml-authn-request.xml` | 3.6 KB | 2.95 us | 2.50 us | 26.39 us | 8.95x | 10.56x |
| `saml-metadata.xml` | 5.1 KB | 4.30 us | 3.53 us | 36.68 us | 8.53x | 10.39x |
| `saml-response.xml` | 11.2 KB | 10.65 us | 9.18 us | 94.33 us | 8.86x | 10.28x |
| `swamid-2.0-test.xml` | 6.78 MB | 7.040 ms | 5.006 ms | 76.695 ms | 10.90x | 15.32x |
| `edugain-v2.xml` (eduGAIN aggregate) | 90.06 MB | 108.5 ms | 74.4 ms | 906.6 ms | 8.36x | 12.19x |

Disabling namespace resolution improves some ordinary XML inputs further, but
SAML users should keep namespace-aware parsing enabled.

These numbers come from the in-repo `performance-harness`. See
[`docs/performance.md`](docs/performance.md) for Pull parser timings, server
Criterion microbenchmarks, laptop measurements, and the exact commands used to
reproduce them.

## Usage

Add to your `Cargo.toml`:

```toml
[dependencies]
uppsala = "0.12"
```

### Parse and query

```rust
use uppsala::{parse, XPathEvaluator};
use uppsala::xpath::XPathValue;

let xml = r#"
<bookstore>
  <book category="fiction">
    <title>The Great Gatsby</title>
    <author>F. Scott Fitzgerald</author>
    <price>10.99</price>
  </book>
  <book category="non-fiction">
    <title>Sapiens</title>
    <author>Yuval Noah Harari</author>
    <price>14.99</price>
  </book>
</bookstore>
"#;

let mut doc = parse(xml).unwrap();

// DOM traversal
let titles = doc.get_elements_by_tag_name("title");
for id in &titles {
    println!("{}", doc.text_content_deep(*id));
}

// XPath queries
doc.prepare_xpath();
let eval = XPathEvaluator::new();
let root = doc.root();
if let Ok(XPathValue::NodeSet(nodes)) =
    eval.evaluate(&doc, root, "//book[@category='fiction']/title")
{
    for id in &nodes {
        println!("Fiction: {}", doc.text_content_deep(*id));
    }
}
```

### Stream events with the pull parser

For scanning large documents without materializing a DOM, `PullParser`
yields events (start/end element, text, CDATA, comments, processing
instructions, namespace scopes) with resolved qualified names, element
depth, and source byte ranges:

```rust
use uppsala::{PullEvent, PullParser};

let xml = r#"<feed><entry id="1">Hello</entry></feed>"#;
for event in PullParser::new(xml) {
    match event.unwrap() {
        PullEvent::StartElement { name, depth, .. } => {
            println!("{:indent$}<{name}>", "", indent = depth as usize * 2);
        }
        PullEvent::Text { content, .. } => println!("  text: {content}"),
        _ => {}
    }
}
```

The same safety limits and opt-in hardening as the DOM parser apply
(`with_max_depth`, `with_max_entity_expansion`, `with_forbid_dtd`,
`with_forbid_entities`), and external entities are never resolved.

### Validate against an XSD schema

```rust
use uppsala::{parse, XsdValidator};

let schema_xml = r#"
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:element name="temperature" type="xs:decimal"/>
</xs:schema>
"#;

let instance_xml = "<temperature>36.6</temperature>";

let schema_doc = parse(schema_xml).unwrap();
let instance_doc = parse(instance_xml).unwrap();
let validator = XsdValidator::from_schema(&schema_doc).unwrap();
let errors = validator.validate(&instance_doc);

if errors.is_empty() {
    println!("Valid!");
} else {
    for e in &errors {
        println!("Validation error: {}", e);
    }
}
```

### Build XML with XmlWriter

```rust
use uppsala::XmlWriter;

let mut w = XmlWriter::new();
w.write_declaration();
w.start_element("catalog", &[("xmlns", "urn:example:catalog")]);
w.start_element("item", &[("id", "1")]);
w.text("Widget");
w.end_element("item");
w.empty_element("item", &[("id", "2"), ("name", "Gadget")]);
w.end_element("catalog");

println!("{}", w.into_string());
```

### Pretty-print a document

```rust
use uppsala::{parse, XmlWriteOptions};

let xml = "<root><a><b>text</b></a></root>";
let doc = parse(xml).unwrap();
let opts = XmlWriteOptions::pretty("  ");
println!("{}", doc.to_xml_with_options(&opts));
```

### External XSLT parameters

XPath expressions and XSLT match patterns recognize the implicit `xml` prefix
without an explicit namespace declaration or registration. Attempts to rebind
`xml` through `XPathEvaluator::add_namespace` are ignored. Stylesheet namespace
contexts preserve the reserved binding even for programmatically mutated DOMs.

`Stylesheet::transform_with_params(&source, &[(name, value)])` applies parameters
to one invocation without changing the compiled stylesheet. Use
`uppsala::xslt::ParameterValue::String(text)` for literal text or
`ParameterValue::Expression(xpath)` for an XPath expression. Expressions use the
source document root (position and size 1) and stylesheet namespace bindings,
and preserve XPath types, including source node sets. Prepare the source for
XPath before calling, as for `transform`.

Unresolvable or unmatched builder `with_param` names are ignored; invocation-local
parameter names remain strictly validated. Ignored builder defaults are never
visible to invocation-local expressions.

Call values override `with_param` defaults. Literals bind first, followed by
expressions in supplied order; the last binding of a duplicate name wins. Names
may be QNames using stylesheet prefixes or `{namespace}local` expanded names.
Unprefixed names have no namespace. Undeclared names and variable declarations
are not overridden. Expressions can refer to literal arguments and earlier
expression arguments, but not stylesheet globals. Stylesheet expressions retain
the namespace bindings in scope on their own declaration elements, including
local prefix rebinding. Defaults resolve global dependencies, reporting unresolved
or circular dependencies as errors. The compiled sheet remains reusable after
success and failure. Global initializers buffer `xsl:message` output until they
succeed, discarding messages and local state from deferred or failed attempts.
Construction work from discarded attempts still counts against resource limits.
This does not add unsupported XSLT instructions such as
imports, includes, or sorting.

## Architecture

Uppsala uses an arena-based DOM where all nodes live in a flat `Vec<NodeData>`
indexed by `NodeId(usize)`. Tree relationships are maintained through
parent/first_child/last_child/next_sibling/prev_sibling indices. This avoids
`Rc`/`RefCell` overhead and makes tree mutation straightforward.

```
src/
  lib.rs            Public API, parse(), parse_bytes(), encoding detection
  error.rs          XmlError enum, XmlResult type alias
  dom.rs            Arena-based DOM: Document, NodeId, QName, serialization
  parser.rs         XML 1.0 scanner helpers and full DTD internal subset
  pull.rs           Shared tokenizer; DOM sink for Parser::parse, event sink for PullParser
  simd.rs           SSE2-accelerated byte scanning (content + attribute delimiters)
  namespace.rs      Namespace prefix resolution with scope stack
  writer.rs         XmlWriter imperative builder
  xpath.rs          XPath 1.0 lexer, parser, and evaluator
  xsd/              XSD validator (split into submodules)
    mod.rs          Module declarations, re-exports
    types.rs        Core data structures (XsdValidator, ElementDecl, TypeDef, etc.)
    builder.rs      Multi-pass schema builder
    parser.rs       Schema element/type/attribute/group parsing
    validation.rs   Instance document validation
    builtins.rs     Built-in type validation, facet enforcement
    composition.rs  xs:include, xs:redefine, xs:import
    identity.rs     xs:key, xs:unique, xs:keyref
    datetime.rs     Date/time/duration validation
    decimal.rs      Arbitrary-precision decimal comparison
  xsd_regex.rs      XSD regex pattern engine (custom NFA matcher)
```

## Examples

The `examples/` directory contains runnable programs:

```bash
# Parse XML, traverse the DOM, and run XPath queries
cargo run --example parse_and_query

# Validate documents against XSD schemas
cargo run --example validate_schema

# Build XML programmatically with XmlWriter and DOM
cargo run --example build_xml
```

## Test Data Licensing

The `test-data/` directory contains third-party conformance test suites.
These files are **not** covered by Uppsala's BSD-2-Clause license; they
retain their original licenses as described below.

### W3C XML Conformance Test Suite

- **Location:** `test-data/xmlconf/`
- **Version:** 20130923
- **Source:** <https://www.w3.org/XML/Test/>
- **License:** [W3C Document License](https://www.w3.org/copyright/document-license-2023/)
- **Contributors:** James Clark (xmltest), Sun Microsystems, IBM,
  OASIS, Edinburgh University (eduni), and others

### W3C XML Schema Test Suite (XSTS)

- **Location:** `test-data/xsts/xmlschema2006-11-06/`
- **Version:** 2006-11-06
- **Source:** <https://www.w3.org/XML/2004/xml-schema-test-suite/>
- **License:** [W3C Document License](https://www.w3.org/copyright/document-license-2023/)
  (see `test-data/xsts/xmlschema2006-11-06/00COPYRIGHT`)
- **Contributors:** NIST, Microsoft, Sun Microsystems, Boeing

## License

Uppsala itself is licensed under the BSD-2-Clause license. See [LICENSE](LICENSE)
for details.
