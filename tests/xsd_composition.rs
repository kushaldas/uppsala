//! Regression tests for XSD schema composition (`xs:import`, `xs:include`,
//! `xs:redefine`) interacting with content models.
//!
//! Each test that needs sibling schema files writes them to a unique
//! tempdir and passes the schema path to `from_schema_with_base_path` so
//! `schemaLocation` resolution works. No external test fixture files.

mod common;
use common::parse;

use std::fs;
use std::path::PathBuf;

use uppsala::XsdValidator;

fn mkdir_unique(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "uppsala-test-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::create_dir_all(&dir).expect("create tempdir");
    dir
}

fn validate(schema: &str, schema_path: &std::path::Path, instance: &str) -> Vec<String> {
    let schema_doc = parse(schema).expect("parse schema");
    let validator = XsdValidator::from_schema_with_base_path(&schema_doc, Some(schema_path))
        .expect("build validator");
    let doc = parse(instance).expect("parse instance");
    validator
        .validate(&doc)
        .into_iter()
        .map(|e| format!("{}", e))
        .collect()
}

/// Control case: same-namespace `xs:element ref="..."` inside an unbounded
/// choice in mixed content. This works correctly today and is included so
/// the cross-namespace regression below can be compared against a known-good
/// baseline.
#[test]
fn same_namespace_ref_in_unbounded_choice_mixed_content() {
    let dir = mkdir_unique("same-ns-choice");
    let schema = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:m="urn:test:m"
           targetNamespace="urn:test:m"
           elementFormDefault="qualified">
  <xs:element name="ref">
    <xs:complexType><xs:attribute name="term" type="xs:string"/></xs:complexType>
  </xs:element>
  <xs:element name="p">
    <xs:complexType mixed="true">
      <xs:choice minOccurs="0" maxOccurs="unbounded">
        <xs:element ref="m:ref"/>
        <xs:element name="b" type="xs:string"/>
      </xs:choice>
    </xs:complexType>
  </xs:element>
</xs:schema>"#;
    let schema_path = dir.join("schema.xsd");
    fs::write(&schema_path, schema).unwrap();

    let instance = r#"<m:p xmlns:m="urn:test:m">
Text <m:ref term="x"/> and <m:b>bold</m:b> and <m:ref term="y"/> more.
</m:p>"#;

    let errors = validate(schema, &schema_path, instance);
    fs::remove_dir_all(&dir).ok();

    assert!(
        errors.is_empty(),
        "same-namespace ref in unbounded choice should validate, got: {:?}",
        errors
    );
}

/// Regression: when an `xs:element ref="foreign:name"` (resolved across an
/// `xs:import` boundary) appears inside an unbounded choice in mixed content,
/// validation incorrectly reports `Unexpected element ... after choice` for
/// the second and subsequent occurrences. This is the "cross-namespace ref
/// in unbounded choice" bug.
///
/// Schema layout:
///   inner.xsd — defines a global element `i:ref` in namespace `urn:test:inner`
///   outer.xsd — imports inner, declares `o:p` whose content model is
///               mixed + unbounded choice over `i:ref` and a local `b`.
///
/// Instance: `<o:p>` containing two `<i:ref/>` interleaved with text and a
/// `<o:b>`. By spec this is valid (choice is unbounded; mixed allows text).
#[test]
fn cross_namespace_ref_in_unbounded_choice_mixed_content() {
    let dir = mkdir_unique("cross-ns-choice");

    let inner = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           targetNamespace="urn:test:inner"
           elementFormDefault="qualified">
  <xs:element name="ref">
    <xs:complexType><xs:attribute name="term" type="xs:string"/></xs:complexType>
  </xs:element>
</xs:schema>"#;
    fs::write(dir.join("inner.xsd"), inner).unwrap();

    let outer = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           xmlns:o="urn:test:outer"
           targetNamespace="urn:test:outer"
           elementFormDefault="qualified">
  <xs:import namespace="urn:test:inner" schemaLocation="inner.xsd"/>
  <xs:element name="p">
    <xs:complexType mixed="true">
      <xs:choice minOccurs="0" maxOccurs="unbounded">
        <xs:element ref="i:ref"/>
        <xs:element name="b" type="xs:string"/>
      </xs:choice>
    </xs:complexType>
  </xs:element>
</xs:schema>"#;
    let outer_path = dir.join("outer.xsd");
    fs::write(&outer_path, outer).unwrap();

    let instance = r#"<o:p xmlns:o="urn:test:outer" xmlns:i="urn:test:inner">
Text with <i:ref term="x"/> and <o:b>bold</o:b> and <i:ref term="y"/>.
</o:p>"#;

    let errors = validate(outer, &outer_path, instance);
    fs::remove_dir_all(&dir).ok();

    assert!(
        errors.is_empty(),
        "cross-namespace ref in unbounded choice should validate, got: {:?}",
        errors
    );
}

/// Regression: `xs:import` must resolve `schemaLocation` when the caller passes
/// the schema *directory* as `base_path`, not just the schema *file*.
///
/// The public entry points hand a directory to `from_schema_with_base_path`:
/// the schema is supplied as a string (no file of its own), and the pyuppsala
/// `XsdValidator.from_file(schema_xml, base_path)` / etree
/// `XMLSchema(file=...)` facade passes `os.path.dirname(file)`. Composition
/// used to do `base_path.parent()` unconditionally, treating that directory as
/// a file and stripping one level, so every `xs:import`/`xs:include` silently
/// failed to resolve and *all* imported declarations (types **and** the global
/// element used to validate the instance root) went missing -- surfacing as
/// "No element declaration found for '<root>'". This test passes the directory
/// (as the real callers do) and asserts the imported global element resolves.
///
/// The sibling tests above pass the schema *file* path, whose `.parent()` is
/// the directory, so they validated correctly even with the bug and never
/// exercised this path.
#[test]
fn import_resolves_with_directory_base_path() {
    let dir = mkdir_unique("import-dir-base");

    // Imported schema declares a global element (and its type) in its own
    // namespace -- this is the element used to validate the instance root.
    let inner = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           targetNamespace="urn:test:inner"
           elementFormDefault="qualified">
  <xs:element name="Thing" type="i:ThingType"/>
  <xs:complexType name="ThingType">
    <xs:attribute name="id" type="xs:string"/>
  </xs:complexType>
</xs:schema>"#;
    fs::write(dir.join("inner.xsd"), inner).unwrap();

    // Entry schema (different targetNamespace) only imports the inner one.
    let composite = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           targetNamespace="urn:test:aggregate" version="1.0">
  <xs:import namespace="urn:test:inner" schemaLocation="inner.xsd"/>
</xs:schema>"#;

    let instance = r#"<i:Thing xmlns:i="urn:test:inner" id="x"/>"#;

    // Pass the DIRECTORY as base_path (what the public callers do), NOT the
    // schema file path.
    let schema_doc = parse(composite).expect("parse composite schema");
    let validator = XsdValidator::from_schema_with_base_path(&schema_doc, Some(dir.as_path()))
        .expect("build validator from directory base_path");
    let doc = parse(instance).expect("parse instance");
    let errors: Vec<String> = validator
        .validate(&doc)
        .into_iter()
        .map(|e| format!("{e}"))
        .collect();
    fs::remove_dir_all(&dir).ok();

    assert!(
        errors.is_empty(),
        "imported global element must resolve when base_path is the schema \
         directory, got: {errors:?}",
    );
}

/// Regression: a `base_path` directory that does not exist must fail closed,
/// not silently resolve `schemaLocation` against its (existing) parent.
///
/// The effective base directory is computed by reducing only a *known regular
/// file* to its parent; a missing/unreadable path is kept as the directory so
/// the canonicalize-or-reject guard fires. A `!is_dir()` test would instead
/// treat the missing directory as a file and fall back to its parent, which may
/// canonicalize successfully and re-open the contained-resolution hole.
#[test]
fn missing_base_directory_fails_closed() {
    let parent = mkdir_unique("missing-base-parent");
    let missing = parent.join("does-not-exist");

    let schema = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           targetNamespace="urn:test:agg" version="1.0">
  <xs:import namespace="urn:test:inner" schemaLocation="inner.xsd"/>
</xs:schema>"#;

    let schema_doc = parse(schema).expect("parse schema");
    let built = XsdValidator::from_schema_with_base_path(&schema_doc, Some(missing.as_path()));
    fs::remove_dir_all(&parent).ok();

    assert!(
        built.is_err(),
        "a missing base directory must fail closed (canonicalize error), not \
         resolve imports against its parent",
    );
}

/// Regression: `<xs:attribute ref="foreign:attr"/>` across an `xs:import`
/// boundary. Before the fix, the prefix was stripped and the lookup keyed
/// against the outer schema's targetNamespace, so the imported global
/// attribute was never found and the `use="required"` constraint wasn't
/// enforced.
#[test]
fn cross_namespace_attribute_ref_required() {
    let dir = mkdir_unique("cross-ns-attr");

    let inner = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           targetNamespace="urn:test:inner"
           elementFormDefault="qualified"
           attributeFormDefault="qualified">
  <xs:attribute name="lang" type="xs:string"/>
</xs:schema>"#;
    fs::write(dir.join("inner.xsd"), inner).unwrap();

    let outer = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           xmlns:o="urn:test:outer"
           targetNamespace="urn:test:outer"
           elementFormDefault="qualified">
  <xs:import namespace="urn:test:inner" schemaLocation="inner.xsd"/>
  <xs:element name="p">
    <xs:complexType>
      <xs:attribute ref="i:lang" use="required"/>
    </xs:complexType>
  </xs:element>
</xs:schema>"#;
    let outer_path = dir.join("outer.xsd");
    fs::write(&outer_path, outer).unwrap();

    // Valid — attribute present.
    let ok_instance = r#"<o:p xmlns:o="urn:test:outer" xmlns:i="urn:test:inner" i:lang="en"/>"#;
    let errors = validate(outer, &outer_path, ok_instance);
    assert!(
        errors.is_empty(),
        "cross-namespace attribute ref should resolve, got: {:?}",
        errors
    );

    // Invalid — required foreign attribute missing. Pre-fix this would
    // ALSO have produced errors, but for the wrong reason (unresolved
    // local-namespace decl, not the real `use="required"` violation).
    let bad_instance = r#"<o:p xmlns:o="urn:test:outer"/>"#;
    let errors = validate(outer, &outer_path, bad_instance);
    fs::remove_dir_all(&dir).ok();
    assert!(
        !errors.is_empty(),
        "missing required cross-namespace attribute should fail validation"
    );
}

/// Regression: `<xs:attributeGroup ref="foreign:group"/>` across an
/// `xs:import` boundary. Pre-fix, the prefix was ignored and the lookup
/// keyed against the outer schema's targetNamespace, so the imported
/// group's attributes were silently dropped from the effective attribute
/// list — any required attributes declared in the group went unenforced.
#[test]
fn cross_namespace_attribute_group_ref() {
    let dir = mkdir_unique("cross-ns-ag");

    let inner = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           targetNamespace="urn:test:inner"
           elementFormDefault="qualified"
           attributeFormDefault="qualified">
  <xs:attributeGroup name="meta">
    <xs:attribute name="id" type="xs:string" use="required"/>
  </xs:attributeGroup>
</xs:schema>"#;
    fs::write(dir.join("inner.xsd"), inner).unwrap();

    let outer = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:i="urn:test:inner"
           xmlns:o="urn:test:outer"
           targetNamespace="urn:test:outer"
           elementFormDefault="qualified">
  <xs:import namespace="urn:test:inner" schemaLocation="inner.xsd"/>
  <xs:element name="p">
    <xs:complexType>
      <xs:attributeGroup ref="i:meta"/>
    </xs:complexType>
  </xs:element>
</xs:schema>"#;
    let outer_path = dir.join("outer.xsd");
    fs::write(&outer_path, outer).unwrap();

    // Missing imported required attribute must fail.
    let bad_instance = r#"<o:p xmlns:o="urn:test:outer"/>"#;
    let errors = validate(outer, &outer_path, bad_instance);
    fs::remove_dir_all(&dir).ok();
    assert!(
        !errors.is_empty(),
        "cross-namespace attributeGroup ref should contribute its required \
         attributes to the effective attribute list; got no errors which \
         means the group was silently dropped"
    );
}

/// An undeclared prefix must fail before a particle can bind to the
/// wrong target namespace or a no-namespace declaration.
#[test]
fn undeclared_prefix_in_ref_fails_closed() {
    let schema = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
           xmlns:m="urn:test:m"
           targetNamespace="urn:test:m"
           elementFormDefault="qualified">
  <xs:element name="p">
    <xs:complexType>
      <xs:sequence>
        <xs:element ref="nobdy:foo"/>
      </xs:sequence>
    </xs:complexType>
  </xs:element>
</xs:schema>"#;
    let error = XsdValidator::from_schema(&parse(schema).unwrap())
        .err()
        .expect("unbound element reference");
    assert!(
        error
            .to_string()
            .contains("Undeclared namespace prefix 'nobdy'"),
        "{error}"
    );
}

/// F-10: a schema that uses `xs:include schemaLocation="/etc/passwd"` or
/// any absolute path outside its own base directory must be rejected.
/// Before the fix, the loader `std::fs::read_to_string`d the path verbatim.
#[test]
fn absolute_schema_location_is_rejected() {
    let dir = std::env::temp_dir().join(format!(
        "uppsala-f10-abs-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    fs::create_dir_all(&dir).unwrap();

    // Put the "secret" schema OUTSIDE the schema's base directory.
    let outside =
        std::env::temp_dir().join(format!("uppsala-f10-outside-{}.xsd", std::process::id()));
    fs::write(
        &outside,
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:element name="leaked" type="xs:string"/>
</xs:schema>"#,
    )
    .unwrap();

    // The schema we hand the validator tries to include it by absolute path.
    let schema_path = dir.join("evil.xsd");
    let schema = format!(
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="{}"/>
  <xs:element name="x" type="xs:string"/>
</xs:schema>"#,
        outside.display()
    );
    fs::write(&schema_path, &schema).unwrap();

    let schema_doc = parse(&schema).unwrap();
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&schema_path));

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(&outside);

    let err = built
        .err()
        .expect("absolute schemaLocation must be rejected");
    let msg = format!("{}", err);
    assert!(
        msg.contains("escapes the schema's base directory")
            || msg.contains("absolute URI not supported"),
        "expected containment error, got: {}",
        msg
    );
}

/// F-10: `schemaLocation="../../../../etc/passwd"` that canonicalizes to
/// a path outside the schema's directory must be rejected.
#[test]
fn parent_traversal_schema_location_is_rejected() {
    let dir = mkdir_unique("f10-traversal");
    let nested = dir.join("sub");
    fs::create_dir_all(&nested).unwrap();

    // "Secret" file lives in `dir` (one level up from `nested`).
    let secret = dir.join("secret.xsd");
    fs::write(
        &secret,
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:element name="secret" type="xs:string"/>
</xs:schema>"#,
    )
    .unwrap();

    // The schema's base dir is `nested/`; the include escapes upward.
    let schema_path = nested.join("evil.xsd");
    let schema = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="../secret.xsd"/>
  <xs:element name="x" type="xs:string"/>
</xs:schema>"#;
    fs::write(&schema_path, schema).unwrap();

    let schema_doc = parse(schema).unwrap();
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&schema_path));
    fs::remove_dir_all(&dir).ok();

    assert!(
        built.is_err(),
        "`../` traversal out of schema base dir must be rejected"
    );
}

/// F-10 positive control: an include within the same directory works fine.
#[test]
fn same_directory_include_is_allowed() {
    let dir = mkdir_unique("f10-same-dir");

    let inner_path = dir.join("inner.xsd");
    fs::write(
        &inner_path,
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:element name="inner_leaf" type="xs:string"/>
</xs:schema>"#,
    )
    .unwrap();

    let schema_path = dir.join("outer.xsd");
    let schema = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="inner.xsd"/>
  <xs:element name="x" type="xs:string"/>
</xs:schema>"#;
    fs::write(&schema_path, schema).unwrap();

    let schema_doc = parse(schema).unwrap();
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&schema_path));
    fs::remove_dir_all(&dir).ok();

    let _validator = built.expect("same-dir include must be allowed");
}

/// F-11: a.xsd includes b.xsd which includes a.xsd. Before the fix this
/// recursed until the thread stack overflowed. With the visited-paths
/// set the second `xs:include` is short-circuited and the build succeeds.
#[test]
fn circular_include_terminates() {
    let dir = mkdir_unique("f11-circular");

    let a_path = dir.join("a.xsd");
    let b_path = dir.join("b.xsd");
    fs::write(
        &a_path,
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="b.xsd"/>
  <xs:element name="a_leaf" type="xs:string"/>
</xs:schema>"#,
    )
    .unwrap();
    fs::write(
        &b_path,
        r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="a.xsd"/>
  <xs:element name="b_leaf" type="xs:string"/>
</xs:schema>"#,
    )
    .unwrap();

    let schema_src = fs::read_to_string(&a_path).unwrap();
    let schema_doc = parse(&schema_src).unwrap();
    // Without the visited set this call recurses until SIGABRT.
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&a_path));
    fs::remove_dir_all(&dir).ok();
    assert!(
        built.is_ok(),
        "circular include must terminate cleanly, got: {:?}",
        built.err()
    );
}

/// F-11: include-nesting past `MAX_INCLUDE_DEPTH` errors with a clear
/// message instead of exhausting the stack.
#[test]
fn deep_include_chain_rejected() {
    let dir = mkdir_unique("f11-deep");
    // 20 schemas each including the next one. Exceeds MAX_INCLUDE_DEPTH = 16.
    let n = 20usize;
    for i in 0..n {
        let next = i + 1;
        let body = if next < n {
            format!(r#"<xs:include schemaLocation="s{}.xsd"/>"#, next)
        } else {
            String::new()
        };
        let path = dir.join(format!("s{}.xsd", i));
        fs::write(
            &path,
            format!(
                r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  {}
  <xs:element name="e{}" type="xs:string"/>
</xs:schema>"#,
                body, i
            ),
        )
        .unwrap();
    }

    let entry = dir.join("s0.xsd");
    let schema_src = fs::read_to_string(&entry).unwrap();
    let schema_doc = parse(&schema_src).unwrap();
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&entry));
    fs::remove_dir_all(&dir).ok();

    let err = built.err().expect("20-deep include chain must be rejected");
    assert!(
        format!("{}", err).contains("nesting exceeds maximum depth"),
        "expected include-depth error, got: {}",
        err
    );
}

/// When the caller supplies a `base_path` whose parent directory cannot
/// be canonicalized, the composition layer must fail closed rather than
/// silently dropping the F-10 containment check. Pre-fix, the
/// containment-anchor was `base_dir.canonicalize().ok()`, so any
/// canonicalize failure (missing dir, permission denied, race) collapsed
/// `canonical_base` to `None` and left the include path unchecked.
#[test]
fn uncanonicalizable_base_path_fails_closed() {
    // Construct a base_path whose parent directory does NOT exist.
    let bogus_parent = std::env::temp_dir().join(format!(
        "uppsala-nonexistent-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    let bogus_schema = bogus_parent.join("schema.xsd");
    assert!(
        !bogus_parent.exists(),
        "test precondition: parent must not exist"
    );

    // Schema body itself is benign; it just has to reach
    // process_schema_composition (which fires on any xs:include /
    // xs:redefine / xs:import — even one with a missing target).
    let schema_src = r#"<?xml version="1.0"?>
<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <xs:include schemaLocation="other.xsd"/>
  <xs:element name="x" type="xs:string"/>
</xs:schema>"#;
    let schema_doc = parse(schema_src).expect("parse");
    let built = uppsala::XsdValidator::from_schema_with_base_path(&schema_doc, Some(&bogus_schema));

    let err = built
        .err()
        .expect("uncanonicalizable base directory must fail closed");
    assert!(
        format!("{}", err).contains("canonicalize schema base directory"),
        "expected canonicalize error, got: {}",
        err
    );
}

#[test]
fn redefined_simple_content_uses_original_value_type() {
    let dir = mkdir_unique("redefine-simple-content");
    fs::write(
        dir.join("base.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:complexType name="Amount"><xs:simpleContent>
        <xs:extension base="xs:decimal"/>
      </xs:simpleContent></xs:complexType>
    </xs:schema>"#,
    )
    .unwrap();
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:redefine schemaLocation="base.xsd">
        <xs:complexType name="Amount"><xs:simpleContent>
          <xs:extension base="Amount">
            <xs:attribute name="unit" type="xs:string" use="required"/>
          </xs:extension>
        </xs:simpleContent></xs:complexType>
      </xs:redefine>
      <xs:element name="r" type="Amount"/>
    </xs:schema>"#;
    fs::write(dir.join("schema.xsd"), schema).unwrap();
    let validator = XsdValidator::from_schema_with_base_path(
        &parse(schema).unwrap(),
        Some(&dir.join("schema.xsd")),
    )
    .unwrap();
    fs::remove_dir_all(&dir).unwrap();
    for (xml, valid) in [
        (r#"<r unit="USD">12.50</r>"#, true),
        (r#"<r unit="USD">garbage</r>"#, false),
        ("<r>12.50</r>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml}: {errors:?}");
    }
}

#[test]
fn redefined_group_retains_reference_occurrence_bounds() {
    let dir = mkdir_unique("redefine-group-bounds");
    fs::write(
        dir.join("base.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:group name="G"><xs:sequence><xs:element name="a"/></xs:sequence></xs:group>
          <xs:complexType name="T"><xs:group ref="G" minOccurs="0" maxOccurs="2"/></xs:complexType>
        </xs:schema>"#,
    )
    .unwrap();
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:redefine schemaLocation="base.xsd">
        <xs:group name="G"><xs:sequence><xs:group ref="G"/><xs:element name="b"/></xs:sequence></xs:group>
      </xs:redefine>
      <xs:element name="r" type="T"/>
    </xs:schema>"#;
    fs::write(dir.join("schema.xsd"), schema).unwrap();
    let validator = XsdValidator::from_schema_with_base_path(
        &parse(schema).unwrap(),
        Some(&dir.join("schema.xsd")),
    )
    .unwrap();
    fs::remove_dir_all(&dir).unwrap();
    for (xml, valid) in [
        ("<r/>", true),
        ("<r><a/></r>", false),
        ("<r><a/><b/><a/><b/></r>", true),
        ("<r><a/><b/><a/><b/><a/><b/></r>", false),
    ] {
        let errors = validator.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml}: {errors:?}");
    }
}

/// XSD 1.1 §§4.2.3 and 4.2.6.2 distinguish a missing location from a
/// resolved resource that fails the schema or namespace requirements.
#[test]
fn resolved_schema_documents_must_match_the_directive() {
    let dir = mkdir_unique("composition-namespace");
    let outer = dir.join("outer.xsd");
    let inner = dir.join("inner.xsd");
    for (directive, target, valid) in [
        ("include", "", true),
        ("include", "targetNamespace='urn:outer'", true),
        ("include", "targetNamespace='urn:other'", false),
        ("redefine", "targetNamespace='urn:other'", false),
        ("import", "", true),
        ("import", "targetNamespace='urn:other'", false),
        ("import namespace='urn:other'", "", false),
        (
            "import namespace='urn:other'",
            "targetNamespace='urn:wrong'",
            false,
        ),
        (
            "import namespace='urn:other'",
            "targetNamespace='urn:other'",
            true,
        ),
    ] {
        let schema = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:outer'>
              <xs:{directive} schemaLocation='inner.xsd'/>
            </xs:schema>"
        );
        fs::write(&outer, &schema).unwrap();
        fs::write(
            &inner,
            format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' {target}/>"),
        )
        .unwrap();
        let result =
            XsdValidator::from_schema_with_base_path(&parse(&schema).unwrap(), Some(&outer));
        assert_eq!(
            result.is_ok(),
            valid,
            "{directive} {target} {:?}",
            result.err()
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resolved_include_must_be_well_formed() {
    let dir = mkdir_unique("malformed-include");
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:include schemaLocation="inner.xsd"/>
    </xs:schema>"#;
    let outer = dir.join("outer.xsd");
    fs::write(&outer, schema).unwrap();
    fs::write(dir.join("inner.xsd"), "<broken>").unwrap();
    let result = XsdValidator::from_schema_with_base_path(&parse(schema).unwrap(), Some(&outer));
    fs::remove_dir_all(dir).unwrap();
    let error = result
        .err()
        .expect("malformed include accepted")
        .to_string();
    assert!(
        error.contains("inner.xsd") && error.contains("well-formed"),
        "{error}"
    );
}

/// src-import clause 1 applies even without a location hint.
#[test]
fn cannot_import_the_schemas_own_namespace() {
    for (target, namespace, valid) in [
        ("", "", false),
        ("targetNamespace='urn:t'", "namespace='urn:t'", false),
        ("targetNamespace='urn:t'", "", true),
        ("", "namespace='urn:t'", true),
    ] {
        let schema = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' {target}>
              <xs:import {namespace}/>
            </xs:schema>"
        );
        assert_eq!(
            XsdValidator::from_schema(&parse(&schema).unwrap()).is_ok(),
            valid,
            "{schema}"
        );
    }
}

#[test]
fn unresolved_attribute_refs_cannot_use_the_placeholder_string_type() {
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
                       xmlns:i="http://www.w3.org/2001/XMLSchema-instance">
      <xs:import namespace="urn:other"/>
      <xs:attribute name="a" type="xs:int"/>
      <xs:element name="r"><xs:complexType>
        <xs:attribute xmlns="urn:other" ref="a"/>
        <xs:attribute ref="i:noNamespaceSchemaLocation"/>
      </xs:complexType></xs:element>
    </xs:schema>"#;
    let validator = XsdValidator::from_schema(&parse(schema).unwrap()).unwrap();
    let missing = parse(r#"<r xmlns:p="urn:other" p:a="42"/>"#).unwrap();
    let errors = validator.validate(&missing);
    assert!(
        errors.iter().any(|e| e.message.contains("{urn:other}a")),
        "{errors:?}"
    );
    let builtin = parse(r#"<r xmlns:i="http://www.w3.org/2001/XMLSchema-instance" i:noNamespaceSchemaLocation="test.xsd"/>"#).unwrap();
    assert!(validator.validate(&builtin).is_empty());
    let typo = schema.replace("ref=\"a\"", "ref=\"typo:a\"");
    assert!(XsdValidator::from_schema(&parse(&typo).unwrap()).is_err());
}

/// XSD 1.1 §§3.11.4–5 and 4.2.3. A key contributed by a chameleon
/// include takes the including schema's namespace. A same-named key
/// from another namespace must not satisfy a reference to that key.
#[test]
fn chameleon_identity_constraints_use_expanded_names() {
    let dir = mkdir_unique("chameleon-key");
    fs::write(
        dir.join("child.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
          <xs:element name="item" type="xs:string">
            <xs:key name="k"><xs:selector xpath="."/><xs:field xpath="."/></xs:key>
            <xs:keyref name="selfRef" refer="k"><xs:selector xpath="."/><xs:field xpath="."/></xs:keyref>
          </xs:element>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("other.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:other">
          <xs:element name="item" type="xs:string">
            <xs:key name="k"><xs:selector xpath="."/><xs:field xpath="."/></xs:key>
          </xs:element>
        </xs:schema>"#,
    )
    .unwrap();
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
        targetNamespace="urn:items" xmlns:m="urn:items" xmlns:other="urn:other">
      <xs:include schemaLocation="child.xsd"/>
      <xs:import namespace="urn:other" schemaLocation="other.xsd"/>
      <xs:element name="root">
        <xs:complexType><xs:sequence>
          <xs:element ref="m:item"/>
          <xs:element ref="other:item"/>
          <xs:element name="ref" type="xs:string"/>
        </xs:sequence></xs:complexType>
        <xs:keyref name="r" refer="m:k"><xs:selector xpath="ref"/><xs:field xpath="."/></xs:keyref>
      </xs:element>
    </xs:schema>"#;
    let path = dir.join("schema.xsd");
    fs::write(&path, schema).unwrap();
    let instance = r#"<m:root xmlns:m="urn:items"><m:item>x</m:item><item xmlns="urn:other">y</item><ref>x</ref></m:root>"#;
    let errors = validate(schema, &path, instance);
    assert!(errors.is_empty(), "{errors:?}");
    let errors = validate(
        schema,
        &path,
        &instance.replace("<ref>x</ref>", "<ref>y</ref>"),
    );
    assert!(
        errors.iter().any(|e| e.contains("no matching key value")),
        "{errors:?}"
    );
    fs::remove_dir_all(&dir).unwrap();
}

/// §3.17.6 clause 2 applies to the combined component set after inclusion.
#[test]
fn separate_schema_documents_cannot_redeclare_a_global_element() {
    let dir = mkdir_unique("duplicate-component");
    let schema = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
      <xs:element name="x" type="xs:int"/></xs:schema>"#;
    fs::write(dir.join("a.xsd"), schema).unwrap();
    fs::write(dir.join("b.xsd"), schema).unwrap();
    for other in [
        r#"<xs:element name="x"/>"#,
        r#"<xs:include schemaLocation="b.xsd"/>"#,
    ] {
        let main = format!(
            r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xs:include schemaLocation="a.xsd"/>{other}</xs:schema>"#
        );
        let doc = parse(&main).unwrap();
        assert!(XsdValidator::from_schema_with_base_path(&doc, Some(&dir)).is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn repeated_schema_paths_still_check_each_directives_namespace() {
    let dir = mkdir_unique("repeat-directive");
    fs::write(
        dir.join("types.xsd"),
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:t'/>",
    )
    .unwrap();
    for (second, valid) in [
        ("import namespace='urn:t'", true),
        ("import namespace='urn:wrong'", false),
        ("include", false),
        ("redefine", false),
    ] {
        let schema = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
            <xs:import namespace='urn:t' schemaLocation='types.xsd'/>
            <xs:{second} schemaLocation='./types.xsd'/></xs:schema>"
        );
        assert_eq!(
            XsdValidator::from_schema_with_base_path(&parse(&schema).unwrap(), Some(&dir)).is_ok(),
            valid,
            "{second}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn chameleon_xpath_defaults_follow_nested_includes() {
    let dir = mkdir_unique("xpath-chameleon");
    fs::write(
        dir.join("inner.xsd"),
        r###"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
        xpathDefaultNamespace="##targetNamespace" elementFormDefault="qualified">
        <xs:element name="r"><xs:complexType><xs:sequence>
            <xs:element name="row" maxOccurs="unbounded"><xs:complexType><xs:sequence>
                <xs:element name="value" type="xs:int"/>
            </xs:sequence></xs:complexType></xs:element>
        </xs:sequence>
        <xs:assert test="count(row) = 2"/>
        <xs:assert xpathDefaultNamespace="##local" test="count(row) = 0"/>
        </xs:complexType>
        <xs:key name="k"><xs:selector xpath="row"/><xs:field xpath="value"/></xs:key>
        </xs:element>
        <xs:element name="n"><xs:alternative test="self::n" type="xs:int"/></xs:element>
    </xs:schema>"###,
    )
    .unwrap();
    fs::write(dir.join("middle.xsd"), "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:include schemaLocation='inner.xsd'/></xs:schema>").unwrap();
    let schema = parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:test'><xs:include schemaLocation='middle.xsd'/></xs:schema>").unwrap();
    let v = XsdValidator::from_schema_with_base_path(&schema, Some(&dir)).unwrap();
    for (xml, valid) in [
        (
            "<r xmlns='urn:test'><row><value>1</value></row><row><value>2</value></row></r>",
            true,
        ),
        (
            "<r xmlns='urn:test'><row><value>1</value></row><row><value>1</value></row></r>",
            false,
        ),
        ("<n xmlns='urn:test'>bad</n>", false),
        ("<n xmlns='urn:test'>2</n>", true),
    ] {
        let errors = v.validate(&parse(xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn identity_names_are_unique_across_included_documents() {
    let dir = mkdir_unique("duplicate-keys");
    for name in ["a", "b"] {
        fs::write(dir.join(format!("{name}.xsd")), format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
            <xs:element name='{name}' type='xs:int'><xs:key name='k'><xs:selector xpath='.'/><xs:field xpath='.'/></xs:key></xs:element></xs:schema>")).unwrap();
    }
    let schema = parse("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:include schemaLocation='a.xsd'/><xs:include schemaLocation='b.xsd'/></xs:schema>").unwrap();
    let error = XsdValidator::from_schema_with_base_path(&schema, Some(&dir))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("Duplicate identity constraint"),
        "{error}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn attribute_group_diamond_across_include_preserves_use_identity() {
    let dir = mkdir_unique("shared-use");
    fs::write(dir.join("base.xsd"), "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:attributeGroup name='Shared'><xs:attribute name='code' use='required'/></xs:attributeGroup>
        <xs:attributeGroup name='Left'><xs:attributeGroup ref='Shared'/></xs:attributeGroup>
    </xs:schema>").unwrap();
    let schema = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:include schemaLocation='base.xsd'/>
        <xs:attributeGroup name='Both'><xs:attributeGroup ref='Left'/><xs:attributeGroup ref='Shared'/></xs:attributeGroup>
        <xs:element name='r'><xs:complexType><xs:attributeGroup ref='Both'/></xs:complexType></xs:element>
    </xs:schema>";
    let v = XsdValidator::from_schema_with_base_path(&parse(schema).unwrap(), Some(&dir)).unwrap();
    assert!(v.validate(&parse("<r code='a'/>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<r/>").unwrap()).is_empty());
    let conflict = schema.replace(
        "<xs:attributeGroup ref='Shared'/>",
        "<xs:attribute name='code'/>",
    );
    assert!(
        XsdValidator::from_schema_with_base_path(&parse(&conflict).unwrap(), Some(&dir)).is_err()
    );
    fs::remove_dir_all(dir).unwrap();
}

/// Resolve dependencies across the complete component set, independent
/// of include order. A genuine cycle across documents must still fail.
#[test]
fn included_model_groups_can_reference_parent_and_sibling_groups() {
    let dir = mkdir_unique("group-dependencies");
    fs::write(dir.join("inner.xsd"),"<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:group name='Inner'><xs:sequence><xs:group ref='Outer'/><xs:group ref='Sibling'/></xs:sequence></xs:group>
        <xs:element name='r'><xs:complexType><xs:group ref='Inner'/></xs:complexType></xs:element>
    </xs:schema>").unwrap();
    fs::write(dir.join("sibling.xsd"),"<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:group name='Sibling'><xs:sequence><xs:element name='b'/></xs:sequence></xs:group></xs:schema>").unwrap();
    for (first, second) in [("inner", "sibling"), ("sibling", "inner")] {
        let xml=format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
          <xs:include schemaLocation='{first}.xsd'/><xs:include schemaLocation='{second}.xsd'/>
          <xs:group name='Outer'><xs:sequence><xs:element name='a'/></xs:sequence></xs:group></xs:schema>");
        let build = |source: &str| {
            XsdValidator::from_schema_with_base_path(&parse(source).unwrap(), Some(&dir))
        };
        let v = build(&xml).unwrap();
        assert!(v.validate(&parse("<r><a/><b/></r>").unwrap()).is_empty());
        assert!(!v.validate(&parse("<r><b/><a/></r>").unwrap()).is_empty());
        let cycle = xml.replace("<xs:element name='a'/>", "<xs:group ref='Inner'/>");
        assert!(build(&cycle)
            .err()
            .unwrap()
            .to_string()
            .contains("Circular model group"));
        assert!(build(&xml.replace("name='Outer'", "name='Other'")).is_err());
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn chameleon_import_checks_use_the_effective_target_namespace() {
    let dir = mkdir_unique("chameleon-import");
    let inner = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'><xs:import/>
          <xs:group name='Inner'><xs:sequence><xs:group ref='Outer'/><xs:element name='local'/></xs:sequence></xs:group>
          </xs:schema>";
    let outer = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:outer' xmlns:t='urn:outer'
           elementFormDefault='qualified'><xs:include schemaLocation='inner.xsd'/>
           <xs:group name='Outer'><xs:sequence><xs:element name='a'/></xs:sequence></xs:group>
           <xs:element name='r'><xs:complexType><xs:group ref='t:Inner'/></xs:complexType></xs:element></xs:schema>";
    fs::write(dir.join("inner.xsd"), inner).unwrap();
    let schema = parse(outer).unwrap();
    let v = XsdValidator::from_schema_with_base_path(&schema, Some(&dir)).unwrap();
    assert!(v
        .validate(&parse("<r xmlns='urn:outer'><a/><local xmlns=''/></r>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<r xmlns='urn:outer'><a/><local/></r>").unwrap())
        .is_empty());
    fs::write(
        dir.join("inner.xsd"),
        inner.replace("<xs:import/>", "<xs:import namespace='urn:outer'/>"),
    )
    .unwrap();
    assert!(XsdValidator::from_schema_with_base_path(&schema, Some(&dir)).is_err());
    fs::remove_dir_all(dir).unwrap();
}

/// Resolve a set of sibling schemas, then check the resulting validator after
/// removing the files. All components must have been compiled eagerly.
fn composed(label: &str, body: &str, files: &[(&str, &str)]) -> uppsala::XmlResult<XsdValidator> {
    let dir = mkdir_unique(label);
    for &(file, source) in files {
        fs::write(dir.join(file), source).unwrap();
    }
    let schema =
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>");
    let result = XsdValidator::from_schema_with_base_path(&parse(&schema).unwrap(), Some(&dir));
    fs::remove_dir_all(dir).unwrap();
    result
}

#[test]
fn chameleon_attribute_wildcards_intersect_in_the_including_namespace() {
    for (attr, qualified) in [("namespace", true), ("notNamespace", false)] {
        let shared = format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
            <xs:attributeGroup name='A'><xs:anyAttribute {attr}='##targetNamespace' processContents='skip'/></xs:attributeGroup>
            <xs:attributeGroup name='B'><xs:attributeGroup ref='A'/>
                <xs:anyAttribute namespace='##local urn:t' processContents='skip'/>
            </xs:attributeGroup></xs:schema>");
        let outer = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:t' xmlns:t='urn:t'>
            <xs:include schemaLocation='shared.xsd'/>
            <xs:element name='r'><xs:complexType><xs:attributeGroup ref='t:B'/></xs:complexType></xs:element></xs:schema>";
        let v = composed(
            "group-wildcard",
            "<xs:import namespace='urn:t' schemaLocation='outer.xsd'/>",
            &[("outer.xsd", outer), ("shared.xsd", &shared)],
        )
        .unwrap();
        for (name, valid) in [("t:x", qualified), ("x", !qualified), ("other:x", false)] {
            let xml = format!("<t:r xmlns:t='urn:t' xmlns:other='urn:o' {name}='1'/>");
            let errors = v.validate(&parse(&xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{attr} {xml} {errors:?}");
        }
    }
}

#[test]
fn included_attribute_groups_see_parent_and_sibling_definitions() {
    let inner = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:attributeGroup name='Inner'><xs:attributeGroup ref='Outer'/><xs:attributeGroup ref='Sibling'/></xs:attributeGroup>
        <xs:element name='r'><xs:complexType><xs:attributeGroup ref='Inner'/></xs:complexType></xs:element></xs:schema>";
    let sibling = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:attributeGroup name='Sibling'><xs:attribute name='b' use='required'/></xs:attributeGroup></xs:schema>";
    let files = [("inner.xsd", inner), ("sibling.xsd", sibling)];
    for (first, second) in [("inner", "sibling"), ("sibling", "inner")] {
        let body = format!("<xs:include schemaLocation='{first}.xsd'/><xs:include schemaLocation='{second}.xsd'/>
          <xs:attributeGroup name='Outer'><xs:attribute name='a' type='xs:int' use='required'/></xs:attributeGroup>");
        let v = composed("attr-siblings", &body, &files).unwrap();
        for (xml, valid) in [
            ("<r a='1' b='2'/>", true),
            ("<r a='1'/>", false),
            ("<r b='2'/>", false),
            ("<r a='bad' b='2'/>", false),
        ] {
            assert_eq!(v.validate(&parse(xml).unwrap()).is_empty(), valid, "{xml}");
        }
        assert!(composed(
            "attr-missing",
            &body.replace("name='Outer'", "name='Missing'"),
            &files
        )
        .is_err());
    }
}

#[test]
fn chameleon_path_is_composed_once_per_effective_namespace() {
    let shared = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:simpleType name='T'><xs:restriction base='xs:int'/></xs:simpleType>
        <xs:element name='r' type='T'/></xs:schema>";
    let module = |ns| {
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='{ns}'>
        <xs:include schemaLocation='shared.xsd'/><xs:include schemaLocation='./shared.xsd'/></xs:schema>")
    };
    let v = composed(
        "two-targets",
        "<xs:import namespace='urn:a' schemaLocation='a.xsd'/>
        <xs:import namespace='urn:b' schemaLocation='b.xsd'/>",
        &[
            ("a.xsd", &module("urn:a")),
            ("b.xsd", &module("urn:b")),
            ("shared.xsd", shared),
        ],
    )
    .unwrap();
    for ns in ["urn:a", "urn:b"] {
        for (text, valid) in [("42", true), ("bad", false)] {
            let xml = format!("<r xmlns='{ns}'>{text}</r>");
            let errors = v.validate(&parse(&xml).unwrap());
            assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
        }
    }
}

#[test]
fn redefined_model_group_uses_original_and_composed_dependencies() {
    let base = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:group name='G'><xs:sequence><xs:element name='a'/></xs:sequence></xs:group>
        <xs:complexType name='T'><xs:sequence><xs:group ref='G'/></xs:sequence></xs:complexType></xs:schema>";
    let sibling = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:group name='H'><xs:sequence><xs:element name='b'/></xs:sequence></xs:group></xs:schema>";
    let files = [("base.xsd", base), ("sibling.xsd", sibling)];
    let include = "<xs:include schemaLocation='sibling.xsd'/>";
    let redefine = "<xs:redefine schemaLocation='base.xsd'>
        <xs:group name='G'><xs:sequence><xs:group ref='G'/><xs:group ref='H'/></xs:sequence></xs:group></xs:redefine>";
    for directives in [
        format!("{include}{redefine}"),
        format!("{redefine}{include}"),
    ] {
        let body = format!("{directives}<xs:element name='r' type='T'/>");
        let v = composed("redefined-group", &body, &files).unwrap();
        for (xml, valid) in [
            ("<r><a/><b/></r>", true),
            ("<r><a/></r>", false),
            ("<r><b/></r>", false),
        ] {
            assert_eq!(v.validate(&parse(xml).unwrap()).is_empty(), valid, "{xml}");
        }
        let cycle = sibling.replace("<xs:element name='b'/>", "<xs:group ref='G'/>");
        assert!(composed(
            "redefined-cycle",
            &body,
            &[("base.xsd", base), ("sibling.xsd", &cycle)]
        )
        .is_err());
    }
}

#[test]
fn redefined_attribute_group_keeps_original_and_direct_attributes() {
    let base = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:attributeGroup name='A'><xs:attribute name='a' use='required'/></xs:attributeGroup>
        <xs:complexType name='T'><xs:attribute name='b' use='required'/><xs:attributeGroup ref='A'/></xs:complexType>
        </xs:schema>";
    let body = "<xs:redefine schemaLocation='base.xsd'><xs:attributeGroup name='A'>
        <xs:attributeGroup ref='A'/><xs:attributeGroup ref='Other'/></xs:attributeGroup></xs:redefine>
        <xs:attributeGroup name='Other'><xs:attribute name='c' use='required'/></xs:attributeGroup>
        <xs:element name='r' type='T'/>";
    let v = composed("redefined-attributes", body, &[("base.xsd", base)]).unwrap();
    let xml = "<r a='1' b='2' c='3'/>";
    assert!(v.validate(&parse(xml).unwrap()).is_empty());
    for attr in ["a='1'", "b='2'", "c='3'"] {
        let missing = xml.replace(attr, "");
        assert!(
            !v.validate(&parse(&missing).unwrap()).is_empty(),
            "{missing}"
        );
    }
}

const ORIGINALS: &str = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
    <xs:complexType name='T'/>
    <xs:simpleType name='S'><xs:restriction base='xs:int'/></xs:simpleType>
    <xs:group name='G'><xs:sequence><xs:element name='x'/></xs:sequence></xs:group>
    <xs:attributeGroup name='A'><xs:attribute name='code'/></xs:attributeGroup>
    </xs:schema>";

fn redefine(replacement: &str) -> uppsala::XmlResult<XsdValidator> {
    composed(
        "replace",
        &format!("<xs:redefine schemaLocation='base.xsd'>{replacement}</xs:redefine>"),
        &[("base.xsd", ORIGINALS)],
    )
}

/// Section 4.2.4 requires the original in the schema named by the directive.
/// An unrelated module in the same namespace cannot supply that original.
fn wrong_source(replacement: &str) {
    redefine(replacement).unwrap();
    let body = format!(
        "<xs:include schemaLocation='base.xsd'/>
        <xs:redefine schemaLocation='other.xsd'>{replacement}</xs:redefine>"
    );
    for (include, valid) in [
        ("<xs:include schemaLocation='base.xsd'/>", true),
        ("", false),
    ] {
        let other =
            format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{include}</xs:schema>");
        let result = composed(
            "source",
            &body,
            &[("base.xsd", ORIGINALS), ("other.xsd", &other)],
        );
        assert_eq!(result.is_ok(), valid, "{replacement} {:?}", result.err());
    }
}

#[test]
fn redefine_wrong_source() {
    wrong_source(
        "<xs:group name='G'><xs:sequence><xs:group ref='G'/>
        <xs:element name='added'/></xs:sequence></xs:group>",
    );
}

#[test]
fn redefine_wrong_source_type() {
    wrong_source("<xs:complexType name='T'><xs:complexContent><xs:extension base='T'>
        <xs:attribute name='new' use='required'/></xs:extension></xs:complexContent></xs:complexType>");
    wrong_source("<xs:simpleType name='S'><xs:restriction base='S'/></xs:simpleType>");
}

#[test]
fn redefine_wrong_source_attributes() {
    wrong_source(
        "<xs:attributeGroup name='A'><xs:attributeGroup ref='A'/>
        <xs:attribute name='added'/></xs:attributeGroup>",
    );
}

#[test]
fn redefine_missing_source() {
    let body="<xs:redefine schemaLocation='missing.xsd'><xs:complexType name='T'>
        <xs:complexContent><xs:extension base='T'/></xs:complexContent></xs:complexType></xs:redefine>";
    composed("present", body, &[("missing.xsd", ORIGINALS)]).unwrap();
    assert!(composed("missing", body, &[]).is_err());
    let source =
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>");
    assert!(XsdValidator::from_schema(&parse(&source).unwrap()).is_err());
    composed(
        "empty",
        "<xs:redefine schemaLocation='missing.xsd'><xs:annotation/></xs:redefine>",
        &[],
    )
    .unwrap();
}

#[test]
fn redefine_group_self_ref_bounds() {
    for bounds in ["", " minOccurs='0'", " maxOccurs='2'"] {
        let replacement = format!(
            "<xs:group name='G'><xs:sequence><xs:group ref='G'{bounds}/></xs:sequence></xs:group>"
        );
        assert_eq!(redefine(&replacement).is_ok(), bounds.is_empty());
    }
    assert!(redefine(
        "<xs:group name='G'><xs:sequence><xs:group ref='G'/>
        <xs:group ref='G'/></xs:sequence></xs:group>"
    )
    .is_err());
}

#[test]
fn redefine_attribute_group_only_one_self_ref() {
    redefine("<xs:attributeGroup name='A'><xs:attributeGroup ref='A'/></xs:attributeGroup>")
        .unwrap();
    assert!(redefine(
        "<xs:attributeGroup name='A'><xs:attributeGroup ref='A'/>
        <xs:attributeGroup ref='A'/></xs:attributeGroup>"
    )
    .is_err());
}

#[test]
fn redefine_complex_type_must_derive_from_original() {
    redefine(
        "<xs:complexType name='T'><xs:complexContent>
        <xs:extension base='T'/></xs:complexContent></xs:complexType>",
    )
    .unwrap();
    for invalid in [
        "<xs:complexType name='T'><xs:attribute name='x'/></xs:complexType>",
        "<xs:complexType name='T'><xs:complexContent><xs:extension base='xs:anyType'/></xs:complexContent></xs:complexType>",
        "<xs:simpleType name='S'><xs:restriction base='xs:string'/></xs:simpleType>",
    ] {
        assert!(redefine(invalid).is_err(),"{invalid}");
    }
}

/// A prefix binding identifies the namespace. Each referencing module
/// must also import it, even when another document supplies its location.
fn check_group_import(kind: &str, content: &str) {
    let external = format!(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:g'>
        <xs:{kind} name='G'>{content}</xs:{kind}></xs:schema>"
    );
    let top="<xs:import namespace='urn:g' schemaLocation='g.xsd'/><xs:include schemaLocation='inner.xsd'/>";
    for import in ["<xs:import namespace='urn:g'/>", ""] {
        let inner = format!(
            "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' xmlns:g='urn:g'>
          {import}<xs:element name='r'><xs:complexType><xs:{kind} ref='g:G'/>
          </xs:complexType></xs:element></xs:schema>"
        );
        let result = composed("scope", top, &[("inner.xsd", &inner), ("g.xsd", &external)]);
        assert_eq!(result.is_ok(), !import.is_empty(), "{:?}", result.err());
    }
}

#[test]
fn foreign_group_needs_import_in_referencing_document() {
    check_group_import("group", "<xs:sequence><xs:element name='x'/></xs:sequence>");
}

#[test]
fn foreign_attribute_group_needs_import_in_referencing_document() {
    check_group_import("attributeGroup", "<xs:attribute name='x'/>");
}

#[test]
fn import_scope_applies_to_default_groups_types_and_element_refs() {
    let foreign =
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:ext'>
        <xs:attributeGroup name='A'><xs:attribute name='code' use='required'/></xs:attributeGroup>
        <xs:simpleType name='I'><xs:restriction base='xs:int'/></xs:simpleType>
        <xs:element name='x' type='xs:int'/></xs:schema>";
    let top = "<xs:include schemaLocation='use.xsd'/>
        <xs:import namespace='urn:ext' schemaLocation='decl.xsd'/>";
    for (defaults, decl) in [
        (
            "defaultAttributes='e:A'",
            "<xs:element name='r'><xs:complexType/></xs:element>",
        ),
        ("", "<xs:element name='r' type='e:I'/>"),
        (
            "",
            "<xs:element name='r'><xs:complexType><xs:sequence>
             <xs:element xmlns='urn:ext' ref='x'/></xs:sequence></xs:complexType></xs:element>",
        ),
    ] {
        for import in ["<xs:import namespace='urn:ext'/>", ""] {
            let source = format!(
                "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'
                xmlns:e='urn:ext' {defaults}>{import}{decl}</xs:schema>"
            );
            let result = composed(
                "import-scope",
                top,
                &[("decl.xsd", foreign), ("use.xsd", &source)],
            );
            if import.is_empty() {
                let err = result.err().expect("missing import");
                assert!(err.to_string().contains("requires an import"), "{err}");
            } else {
                let v = result.unwrap();
                if decl.contains("ref='x'") {
                    for (n, valid) in [("7", true), ("bad", false)] {
                        let xml = format!("<r><x xmlns='urn:ext'>{n}</x></r>");
                        assert_eq!(v.validate(&parse(&xml).unwrap()).is_empty(), valid);
                    }
                }
            }
        }
    }
}

#[test]
fn cached_include_still_applies_redefinition() {
    let body = "<xs:include schemaLocation='base.xsd'/>
        <xs:redefine schemaLocation='./base.xsd'><xs:complexType name='T'><xs:complexContent>
          <xs:extension base='T'><xs:attribute name='required' use='required'/></xs:extension>
        </xs:complexContent></xs:complexType></xs:redefine><xs:element name='r' type='T'/>";
    let v = composed("cached-replacement", body, &[("base.xsd", ORIGINALS)]).unwrap();
    assert!(v
        .validate(&parse("<r required='yes'/>").unwrap())
        .is_empty());
    assert!(!v.validate(&parse("<r/>").unwrap()).is_empty());
}

/// A group authored by the parent can legitimately refer to a type
/// imported from no namespace. A chameleon consumer cannot retarget it.
fn chameleon_group_owners(wrapped: bool) -> XsdValidator {
    let dir = mkdir_unique("group-owners");
    fs::write(
        dir.join("plain.xsd"),
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:simpleType name='Num'><xs:restriction base='xs:int'/></xs:simpleType>
        </xs:schema>",
    )
    .unwrap();
    let consumers = "<xs:group name='Outer'><xs:sequence><xs:group ref='G'/></xs:sequence></xs:group>
        <xs:complexType name='T'><xs:group ref='Outer'/><xs:attributeGroup ref='A'/></xs:complexType>";
    let local = if wrapped { "" } else { consumers };
    // Parent references need a prefix. A no-target included document uses
    // unprefixed local references before acquiring its effective target.
    let local = local.replace("ref='", "ref='t:");
    let include = if wrapped { consumers } else { "" };
    fs::write(
        dir.join("cham.xsd"),
        format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{include}</xs:schema>"),
    )
    .unwrap();
    let source = format!(
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'
        targetNamespace='urn:t' xmlns:t='urn:t'>
        <xs:import schemaLocation='plain.xsd'/><xs:include schemaLocation='cham.xsd'/>
        <xs:simpleType name='Num'><xs:restriction base='xs:string'/></xs:simpleType>
        <xs:group name='G'><xs:sequence><xs:element name='x' type='Num'/></xs:sequence></xs:group>
        <xs:attributeGroup name='A'><xs:attribute name='code' type='Num'/></xs:attributeGroup>
        {local}<xs:element name='r' type='t:T'/></xs:schema>"
    );
    let validator = XsdValidator::from_schema_with_base_path(&parse(&source).unwrap(), Some(&dir));
    fs::remove_dir_all(dir).unwrap();
    validator.unwrap()
}

fn check_group_owners(wrapped: bool) {
    let v = chameleon_group_owners(wrapped);
    let mut missed = vec![];
    for (code, x) in [("1", "2"), ("bad", "2"), ("1", "bad")] {
        let xml = format!("<t:r xmlns:t='urn:t' code='{code}'><x>{x}</x></t:r>");
        let errors = v.validate(&parse(&xml).unwrap());
        if code == "1" && x == "2" {
            assert!(errors.is_empty(), "{errors:?}");
        } else if errors.is_empty() {
            missed.push(xml);
        } else {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].message.contains("bad"), "{errors:?}");
        }
    }
    assert!(missed.is_empty(), "wrong Num type selected for {missed:?}");
}

#[test]
fn imported_group_members_keep_the_authors_namespace() {
    check_group_owners(false);
}

// PR 83 r4909865248
#[test]
fn review_chameleon_group_members_keep_the_authors_namespace() {
    check_group_owners(true);
}

#[test]
fn review_r19_imported_notation_uses_expanded_names() {
    let dir = mkdir_unique("notation");
    fs::write(
        dir.join("images.xsd"),
        "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema' targetNamespace='urn:images'>
        <xs:notation name='gif' system='image.gif'/></xs:schema>",
    )
    .unwrap();
    let schema = "<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>
        <xs:import namespace='urn:images' schemaLocation='images.xsd'/>
        <xs:simpleType name='T'><xs:restriction base='xs:NOTATION'>
        <xs:enumeration xmlns:t='urn:images' value='t:gif'/></xs:restriction></xs:simpleType>
        <xs:element name='r'><xs:complexType><xs:attribute name='fmt' type='T'/></xs:complexType></xs:element>
        </xs:schema>";
    let validator = XsdValidator::from_schema_with_base_path(&parse(schema).unwrap(), Some(&dir));
    fs::remove_dir_all(dir).unwrap();
    let v = validator.unwrap();
    for (ns, valid) in [("urn:images", true), ("urn:other", false)] {
        let xml = format!("<r xmlns:q='{ns}' fmt='q:gif'/>");
        let errors = v.validate(&parse(&xml).unwrap());
        assert_eq!(errors.is_empty(), valid, "{xml} {errors:?}");
    }
}

/// ADR 0034 / XSD 1.1 §4.2.6.2 Note: once a namespace has been loaded by a
/// resolved `xs:import`, subsequent `xs:import` location hints for that same
/// namespace are ignored (matching libxml2/Xerces and unblocking pyFF's
/// duplicate SAML metadata imports).
#[test]
fn subsequent_import_for_already_imported_namespace_uses_first_document() {
    let dir = mkdir_unique("import-first-ns-wins");
    let b1 = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
        <xs:simpleType name="entityIDType"><xs:restriction base="xs:int"/></xs:simpleType>
        <xs:element name="item" type="b:entityIDType" xmlns:b="urn:b"/>
    </xs:schema>"#;
    let b2 = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
        <xs:simpleType name="entityIDType"><xs:restriction base="xs:string"/></xs:simpleType>
        <xs:element name="item" type="b:entityIDType" xmlns:b="urn:b"/>
    </xs:schema>"#;
    let a = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
        <xs:import namespace="urn:b" schemaLocation="b1.xsd"/>
    </xs:schema>"#;
    let main = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema"
            targetNamespace="urn:root" xmlns:b="urn:b">
        <xs:import namespace="urn:a" schemaLocation="a.xsd"/>
        <xs:import namespace=" urn:b " schemaLocation="b2.xsd"/>
        <xs:element name="root" type="b:entityIDType"/>
    </xs:schema>"#;
    fs::write(dir.join("b1.xsd"), b1).unwrap();
    fs::write(dir.join("b2.xsd"), b2).unwrap();
    fs::write(dir.join("a.xsd"), a).unwrap();
    let main_path = dir.join("main.xsd");
    fs::write(&main_path, main).unwrap();

    let doc = parse(main).unwrap();
    for base in [main_path.as_path(), dir.as_path()] {
        let v = XsdValidator::from_schema_with_base_path(&doc, Some(base)).unwrap();
        // First resolved import (b1.xsd, xs:int) must govern both b:item and root:root.
        assert!(v
            .validate(&parse("<b:item xmlns:b='urn:b'>42</b:item>").unwrap())
            .is_empty());
        assert!(!v
            .validate(&parse("<b:item xmlns:b='urn:b'>not-int</b:item>").unwrap())
            .is_empty());
        assert!(v
            .validate(&parse("<r:root xmlns:r='urn:root'>7</r:root>").unwrap())
            .is_empty());
        assert!(!v
            .validate(&parse("<r:root xmlns:r='urn:root'>not-int</r:root>").unwrap())
            .is_empty());
    }

    // Control: removing main's own xs:import still fails per-document licensing (§3.17.6.2).
    let unlicensed = main.replace(
        r#"<xs:import namespace=" urn:b " schemaLocation="b2.xsd"/>"#,
        "",
    );
    let err = XsdValidator::from_schema_with_base_path(&parse(&unlicensed).unwrap(), Some(&dir))
        .err()
        .expect("missing import must fail");
    assert!(
        err.to_string().contains("requires an import"),
        "unexpected error: {err}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn no_namespace_import_deduplicates_by_first_resolved_document() {
    let dir = mkdir_unique("import-first-no-ns");
    fs::write(
        dir.join("b1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xs:element name="item" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("b2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xs:element name="item" type="xs:string"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("a.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
            <xs:import schemaLocation="b1.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let main = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:a" schemaLocation="a.xsd"/>
        <xs:import schemaLocation="b2.xsd"/>
    </xs:schema>"#;
    let v = XsdValidator::from_schema_with_base_path(&parse(main).unwrap(), Some(&dir)).unwrap();
    assert!(v.validate(&parse("<item>9</item>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<item>bad</item>").unwrap()).is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unloaded_import_hints_do_not_suppress_later_resolvable_import() {
    let dir = mkdir_unique("import-unloaded-hints");
    fs::write(
        dir.join("b1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:element name="item" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("a.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
            <xs:import namespace="urn:b"/>
            <xs:import namespace="urn:b" schemaLocation="classpath:/schema/b.xsd"/>
            <xs:import namespace="urn:b" schemaLocation="does-not-exist.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let main = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:a" schemaLocation="a.xsd"/>
        <xs:import namespace="urn:b"/>
        <xs:import namespace="urn:b" schemaLocation="classpath:/schema/missing.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b1.xsd"/>
    </xs:schema>"#;
    let v = XsdValidator::from_schema_with_base_path(&parse(main).unwrap(), Some(&dir)).unwrap();
    assert!(v
        .validate(&parse("<b:item xmlns:b='urn:b'>12</b:item>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<b:item xmlns:b='urn:b'>bad</b:item>").unwrap())
        .is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn first_resolvable_import_still_validates_target_and_well_formedness() {
    let dir = mkdir_unique("import-first-strict");
    fs::write(
        dir.join("b1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:element name="item" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(dir.join("broken.xsd"), "<xs:schema><unclosed").unwrap();
    fs::write(
        dir.join("wrong_ns.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:wrong"/>"#,
    )
    .unwrap();

    // Malformed first import must fail even if a valid second import follows.
    let malformed_first = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:b" schemaLocation="broken.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b1.xsd"/>
    </xs:schema>"#;
    let err =
        XsdValidator::from_schema_with_base_path(&parse(malformed_first).unwrap(), Some(&dir))
            .err()
            .expect("malformed first import must fail");
    assert!(
        err.to_string().contains("not well-formed"),
        "unexpected error: {err}"
    );

    // Mismatched targetNamespace on first import must fail.
    let wrong_ns_first = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:b" schemaLocation="wrong_ns.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b1.xsd"/>
    </xs:schema>"#;
    let err = XsdValidator::from_schema_with_base_path(&parse(wrong_ns_first).unwrap(), Some(&dir))
        .err()
        .expect("mismatched targetNamespace on first import must fail");
    assert!(
        err.to_string().contains("different targetNamespace"),
        "unexpected error: {err}"
    );

    // Entry schema's own targetNamespace is not pre-seeded as an imported namespace:
    // importing a distinct file with conflicting declarations in the entry namespace still fails.
    fs::write(
        dir.join("bridge.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:bridge">
            <xs:import namespace="urn:root" schemaLocation="root_dup.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("root_dup.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
            <xs:element name="foo" type="xs:string"/>
        </xs:schema>"#,
    )
    .unwrap();
    let root_conflict = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:bridge" schemaLocation="bridge.xsd"/>
        <xs:element name="foo" type="xs:int"/>
    </xs:schema>"#;
    let err = XsdValidator::from_schema_with_base_path(&parse(root_conflict).unwrap(), Some(&dir))
        .err()
        .expect("conflicting declaration in entry namespace must fail");
    assert!(
        err.to_string().contains("Duplicate schema component"),
        "unexpected error: {err}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn imported_module_includes_remain_loaded_and_strict() {
    let dir = mkdir_unique("import-nested-include");
    fs::write(
        dir.join("b1_part2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:element name="extra" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("b1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:include schemaLocation="b1_part2.xsd"/>
            <xs:simpleType name="entityIDType"><xs:restriction base="xs:int"/></xs:simpleType>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("b2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:simpleType name="entityIDType"><xs:restriction base="xs:string"/></xs:simpleType>
        </xs:schema>"#,
    )
    .unwrap();
    let main = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:root">
        <xs:import namespace="urn:b" schemaLocation="b1.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b2.xsd"/>
    </xs:schema>"#;
    let v = XsdValidator::from_schema_with_base_path(&parse(main).unwrap(), Some(&dir)).unwrap();
    assert!(v
        .validate(&parse("<b:extra xmlns:b='urn:b'>5</b:extra>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<b:extra xmlns:b='urn:b'>bad</b:extra>").unwrap())
        .is_empty());

    // Control: duplicate component across xs:include inside the imported module still fails.
    fs::write(
        dir.join("b1_part2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:simpleType name="entityIDType"><xs:restriction base="xs:int"/></xs:simpleType>
        </xs:schema>"#,
    )
    .unwrap();
    let err = XsdValidator::from_schema_with_base_path(&parse(main).unwrap(), Some(&dir))
        .err()
        .expect("duplicate across xs:include must fail");
    assert!(
        err.to_string().contains("Duplicate schema component"),
        "unexpected error: {err}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cached_import_records_namespace_for_named_and_no_namespace_imports() {
    // Named namespace: entry includes a1.xsd, then imports b.xsd which imports
    // the already-composed a1.xsd followed by a conflicting a2.xsd.
    let dir = mkdir_unique("cached-import-named");
    fs::write(
        dir.join("a1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
            <xs:element name="item" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("a2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
            <xs:element name="item" type="xs:string"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("b.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:import namespace="urn:a" schemaLocation="a1.xsd"/>
            <xs:import namespace="urn:a" schemaLocation="a2.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let main_named = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
        <xs:include schemaLocation="a1.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b.xsd"/>
    </xs:schema>"#;
    let v =
        XsdValidator::from_schema_with_base_path(&parse(main_named).unwrap(), Some(&dir)).unwrap();
    assert!(v
        .validate(&parse("<a:item xmlns:a='urn:a'>42</a:item>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<a:item xmlns:a='urn:a'>bad</a:item>").unwrap())
        .is_empty());

    // Entry schema file itself cached at depth 0: b.xsd imports main.xsd then a2.xsd.
    let main_self = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
        <xs:import namespace="urn:b" schemaLocation="b_self.xsd"/>
        <xs:element name="item" type="xs:int"/>
    </xs:schema>"#;
    let main_self_path = dir.join("main_self.xsd");
    fs::write(&main_self_path, main_self).unwrap();
    fs::write(
        dir.join("b_self.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:import namespace="urn:a" schemaLocation="main_self.xsd"/>
            <xs:import namespace="urn:a" schemaLocation="a2.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let v = XsdValidator::from_schema_with_base_path(
        &parse(main_self).unwrap(),
        Some(main_self_path.as_path()),
    )
    .unwrap();
    assert!(v
        .validate(&parse("<a:item xmlns:a='urn:a'>7</a:item>").unwrap())
        .is_empty());
    assert!(!v
        .validate(&parse("<a:item xmlns:a='urn:a'>bad</a:item>").unwrap())
        .is_empty());

    // Control: cached import with mismatched targetNamespace still fails check_target.
    fs::write(
        dir.join("b_wrong.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:import namespace="urn:wrong" schemaLocation="a1.xsd"/>
            <xs:import namespace="urn:wrong" schemaLocation="a2.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let main_wrong = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:a">
        <xs:include schemaLocation="a1.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b_wrong.xsd"/>
    </xs:schema>"#;
    let err = XsdValidator::from_schema_with_base_path(&parse(main_wrong).unwrap(), Some(&dir))
        .err()
        .expect("mismatched cached import must fail");
    assert!(
        err.to_string().contains("different targetNamespace"),
        "unexpected error: {err}"
    );
    fs::remove_dir_all(dir).unwrap();

    // No-namespace: entry schema (no targetNamespace) includes n1.xsd, then imports
    // b.xsd which imports the already-composed n1.xsd followed by a conflicting n2.xsd.
    let dir = mkdir_unique("cached-import-no-ns");
    fs::write(
        dir.join("n1.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xs:element name="item" type="xs:int"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("n2.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
            <xs:element name="item" type="xs:string"/>
        </xs:schema>"#,
    )
    .unwrap();
    fs::write(
        dir.join("b.xsd"),
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" targetNamespace="urn:b">
            <xs:import schemaLocation="n1.xsd"/>
            <xs:import schemaLocation="n2.xsd"/>
        </xs:schema>"#,
    )
    .unwrap();
    let main_no_ns = r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema">
        <xs:include schemaLocation="n1.xsd"/>
        <xs:import namespace="urn:b" schemaLocation="b.xsd"/>
    </xs:schema>"#;
    let v =
        XsdValidator::from_schema_with_base_path(&parse(main_no_ns).unwrap(), Some(&dir)).unwrap();
    assert!(v.validate(&parse("<item>9</item>").unwrap()).is_empty());
    assert!(!v.validate(&parse("<item>bad</item>").unwrap()).is_empty());
    fs::remove_dir_all(dir).unwrap();
}
