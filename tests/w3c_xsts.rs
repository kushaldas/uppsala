//! W3C XML Schema instance conformance and pull/DOM agreement.
//!
//! Every selected case must run with its catalog verdict or the precise
//! XSD 1.1 behavior recorded in ADR 0027. No pass-rate thresholds.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use uppsala::{Document, ValidationError, XmlError, XsdOptions, XsdValidator};

const BASE: &str = "test-data/xsts/xmlschema2006-11-06";
const CATALOG_NS: &str = "http://www.w3.org/XML/2004/xml-schema-test-suite/";
const XLINK: &str = "http://www.w3.org/1999/xlink";

struct Suite {
    name: &'static str,
    catalog: &'static str,
    groups: usize,
    instances: usize,
    files: usize,
    enforce_qname_length_facets: bool,
}

const NIST: Suite = Suite {
    name: "NIST Datatypes",
    catalog: "nistMeta/NISTXMLSchemaDatatypes.testSet",
    groups: 3953,
    instances: 19217,
    files: 23170,
    // ADR 0001 and W3C issue 4009. Apply this to schema literals too.
    enforce_qname_length_facets: false,
};
const MS: Suite = Suite {
    name: "MS DataTypes",
    catalog: "msMeta/DataTypes_w3c.xml",
    groups: 2247,
    instances: 1213,
    files: 3118,
    enforce_qname_length_facets: true,
};
const SUN: Suite = Suite {
    name: "Sun Combined",
    catalog: "sunMeta/suntest.testSet",
    groups: 52,
    instances: 199,
    files: 251,
    enforce_qname_length_facets: true,
};

struct XstsTestGroup {
    name: String,
    schema_path: PathBuf,
    schema_valid: bool,
    instance_tests: Vec<XstsInstanceTest>,
}

struct XstsInstanceTest {
    name: String,
    path: PathBuf,
    expected_valid: bool,
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn parse<'a>(path: &Path, text: &'a str) -> Document<'a> {
    uppsala::parse(text).unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()))
}

/// Use the XML reader so comments, quoting and truncated catalogs cannot
/// silently change the tests selected by a substring search.
fn parse_test_set(path: &Path, diagnostic: bool) -> Vec<XstsTestGroup> {
    let source = read(path);
    let doc = parse(path, &source);
    let root = doc.document_element().unwrap();
    let children = |parent, name| doc.child_elements_by_name_ns(parent, CATALOG_NS, name);
    let name = |node| {
        doc.get_attribute(node, "name")
            .expect("missing test name")
            .to_owned()
    };
    let file = |node| {
        let href = doc
            .get_attribute_ns(node, XLINK, "href")
            .expect("missing xlink:href");
        path.parent().unwrap().join(href)
    };
    let valid = |test| {
        let [expected] = children(test, "expected")[..] else {
            panic!("expected one verdict for {}", name(test));
        };
        match doc.get_attribute(expected, "validity") {
            Some("valid") => true,
            Some("invalid") => false,
            other => panic!("{} has unknown validity {other:?}", name(test)),
        }
    };
    let mut groups = Vec::new();
    for group in children(root, "testGroup") {
        // The optional Structures comparison historically selects the first
        // schema. A conformance verdict requires exactly one schema document.
        let schemas = children(group, "schemaTest");
        let documents: Vec<_> = schemas
            .iter()
            .flat_map(|&s| children(s, "schemaDocument"))
            .collect();
        if !diagnostic {
            assert_eq!(
                schemas.len(),
                1,
                "{}: expected one schema test",
                name(group)
            );
            assert_eq!(
                documents.len(),
                1,
                "{}: expected one schema document",
                name(group)
            );
        }
        let (Some(&schema), Some(&schema_doc)) = (schemas.first(), documents.first()) else {
            continue;
        };
        let mut instance_tests = Vec::new();
        for test in children(group, "instanceTest") {
            let [instance] = children(test, "instanceDocument")[..] else {
                panic!("expected one instance document for {}", name(test));
            };
            instance_tests.push(XstsInstanceTest {
                name: name(test),
                path: file(instance),
                expected_valid: valid(test),
            });
        }
        groups.push(XstsTestGroup {
            name: name(group),
            schema_path: file(schema_doc),
            schema_valid: valid(schema),
            instance_tests,
        });
    }
    groups
}

impl Suite {
    fn load(&self) -> Vec<XstsTestGroup> {
        let groups = parse_test_set(&Path::new(BASE).join(self.catalog), false);
        assert_eq!(groups.len(), self.groups, "{} group count", self.name);
        let mut seen = HashSet::new();
        for group in &groups {
            for test in &group.instance_tests {
                // Sun reuses instance names across groups.
                assert!(
                    seen.insert((&group.name, &test.name)),
                    "duplicate case {}/{}",
                    group.name,
                    test.name
                );
            }
        }
        assert_eq!(seen.len(), self.instances, "{} instance count", self.name);
        groups
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exception {
    RootId,
    FixedId,
    YearZero,
    PositiveInfinity,
    Base64Padding,
    TokenMinimum,
    TokenMaximum,
    PositiveIntegerMaximum(u8),
    OfflineInclude,
}

type Exceptions = BTreeMap<&'static str, Exception>;

// The only allowed skip is ADR 0003's exact schema compilation failure.
const OFFLINE_ERROR: &str = "Cannot resolve include schemaLocation 'ftp://ftp.is.co.za/rfc/rfc1808.txt': absolute URI not supported";

/// Check both the old catalog expectation and the observed outcome.
/// An exception that now agrees with the catalog needs review as well.
fn check_case(
    id: &str,
    expected_valid: bool,
    exception: Option<Exception>,
    doc: &Document,
    outcome: Result<Vec<ValidationError>, &XmlError>,
) {
    match (exception, outcome) {
        (Some(Exception::OfflineInclude), result) => {
            assert!(!expected_valid, "{id}: offline case metadata changed");
            assert!(
                matches!(result, Err(XmlError::Validation(error)) if error.message == OFFLINE_ERROR),
                "{id}: expected the offline include error, got {result:?}"
            );
        }
        (_, Err(error)) => panic!("{id}: unexpected schema failure: {error}"),
        (Some(Exception::RootId), Ok(errors)) => {
            // XSD 1.1 Part 1 §§3.3.4.5 and 3.17.5.2. A root ID has no
            // parent to identify. Check every token, including list items.
            assert!(expected_valid, "{id}: stale root ID exception");
            let text = doc.text_content_deep(doc.document_element().unwrap());
            let expected: Vec<_> = text
                .split_ascii_whitespace()
                .map(|token| format!("ID/IDREF '{token}' has no matching ID binding"))
                .collect();
            assert!(!expected.is_empty(), "{id}: missing root ID");
            let actual: Vec<_> = errors.iter().map(|e| e.message.as_str()).collect();
            assert_eq!(
                actual, expected,
                "{id}: expected only root ID binding errors"
            );
        }
        (Some(Exception::PositiveIntegerMaximum(value)), Ok(errors)) => {
            assert_eq!(
                doc.text_content_deep(doc.document_element().unwrap())
                    .trim(),
                value.to_string(),
                "{id}: positiveInteger fixture changed"
            );
            assert!(!expected_valid && errors.len() == 1
                && errors[0].message == format!("Value '{value}' is not less than maxExclusive 1"),
                "{id}: expected the exclusive upper bound after correcting the base, got {errors:?}");
        }
        (Some(Exception::TokenMinimum), Ok(errors)) => {
            assert!(
                expected_valid && errors.is_empty(),
                "{id}: expected one valid token after correcting minLength, got {errors:?}"
            );
        }
        (Some(Exception::TokenMaximum), Ok(errors)) => {
            assert!(
                !expected_valid
                    && errors.len() == 1
                    && errors[0].message.contains("exceeds maxLength 0"),
                "{id}: expected a maxLength failure after correcting the list base, got {errors:?}"
            );
        }
        (Some(Exception::Base64Padding), Ok(errors)) => {
            assert!(
                !expected_valid
                    && errors.len() == 1
                    && errors[0].message.contains("allowed values"),
                "{id}: expected enumeration failure after schema correction, got {errors:?}"
            );
        }
        (Some(Exception::PositiveInfinity), Ok(errors)) => {
            assert!(!expected_valid, "{id}: stale positive infinity exception");
            let text = doc.text_content_deep(doc.document_element().unwrap());
            assert_eq!(
                text.split_ascii_whitespace().collect::<Vec<_>>(),
                ["+INF"; 2],
                "{id}: infinity fixture changed"
            );
            assert!(
                errors.is_empty(),
                "{id}: expected valid +INF under XSD 1.1, got {errors:?}"
            );
        }
        (Some(Exception::YearZero), Ok(errors)) => {
            // XSD 1.1 Datatypes §3.3.7.1 permits 0000 (1 BCE). Keep
            // both the complex and simple content witnesses in this case.
            assert!(!expected_valid, "{id}: stale year zero exception");
            let text = doc.text_content_deep(doc.document_element().unwrap());
            assert_eq!(
                text.split_ascii_whitespace().collect::<Vec<_>>(),
                ["0000-01-01T00:00:00"; 2],
                "{id}: year zero fixture changed"
            );
            assert!(
                errors.is_empty(),
                "{id}: expected valid year zero, got {errors:?}"
            );
        }
        (Some(Exception::FixedId), Ok(errors)) => {
            // W3C issue 4054. XSD 1.1 permits a fixed xs:ID value.
            assert!(!expected_valid, "{id}: stale fixed ID exception");
            assert!(
                errors.is_empty(),
                "{id}: expected valid under XSD 1.1, got {errors:?}"
            );
        }
        (None, Ok(errors)) => assert_eq!(
            errors.is_empty(),
            expected_valid,
            "{id}: unexpected instance verdict, errors {errors:?}"
        ),
    }
}

/// ADR 0031. Require both the original schema error and the instance
/// verdict on the smallest correction. Never patch the corpus on disk.
fn schema_correction(
    exception: Option<Exception>,
) -> Option<(&'static str, &'static str, &'static str)> {
    match exception? {
        Exception::Base64Padding => Some((
            "Invalid enumeration facet restriction",
            "M0SyLMT=",
            "M0SyLMQ=",
        )),
        // Datatypes §4.3.8.4 clause 3 requires maxExclusive to exceed
        // the inherited minInclusive (1 for positiveInteger, §3.4.25).
        Exception::PositiveIntegerMaximum(_) => Some((
            "Invalid maxExclusive facet restriction",
            r#"<xsd:restriction base="xsd:positiveInteger">"#,
            r#"<xsd:restriction base="xsd:nonNegativeInteger">"#,
        )),
        Exception::TokenMinimum => Some((
            "Invalid minLength facet restriction",
            r#"<xsd:minLength value="0"/>"#,
            r#"<xsd:minLength value="1"/>"#,
        )),
        Exception::TokenMaximum => Some((
            "Invalid minLength and maxLength facet restriction",
            r#"<xsd:restriction base="xsd:NMTOKENS">"#,
            r#"<xsd:restriction><xsd:simpleType><xsd:list itemType="xsd:NMTOKEN"/></xsd:simpleType>"#,
        )),
        _ => None,
    }
}

fn run_instances(suite: &Suite, mut exceptions: Exceptions) {
    let mut matched = 0;
    let mut corrected_count = 0;
    let mut differences = 0;
    let mut skipped = 0;
    for group in suite.load() {
        // The instance suites do not assess schema-only tests.
        if group.instance_tests.is_empty() {
            continue;
        }
        assert!(
            group.schema_valid,
            "{}: instance group needs a valid schema",
            group.name
        );
        let source = read(&group.schema_path);
        let schema = parse(&group.schema_path, &source);
        let options = XsdOptions {
            enforce_qname_length_facets: suite.enforce_qname_length_facets,
            ..Default::default()
        };
        let validator =
            XsdValidator::from_schema_with_options(&schema, Some(&group.schema_path), options);
        for case in group.instance_tests {
            let id = format!("{}/{}", group.name, case.name);
            let exception = exceptions.remove(id.as_str());
            // Even an invalid instance must parse and reach the validator.
            let xml = read(&case.path);
            let doc = parse(&case.path, &xml);
            let outcome = if let Some((diagnostic, old, new)) = schema_correction(exception) {
                assert!(
                    matches!(&validator, Err(XmlError::Validation(e)) if e.message == diagnostic),
                    "{id}: expected original schema failure {diagnostic}"
                );
                assert_eq!(
                    source.matches(old).count(),
                    1,
                    "{id}: schema fixture changed"
                );
                let corrected = source.replace(old, new);
                let schema = parse(&group.schema_path, &corrected);
                let v = XsdValidator::from_schema_with_options(
                    &schema,
                    Some(&group.schema_path),
                    options,
                )
                .unwrap();
                Ok(v.validate(&doc))
            } else {
                validator.as_ref().map(|v| v.validate(&doc))
            };
            check_case(&id, case.expected_valid, exception, &doc, outcome);
            match exception {
                None => matched += 1,
                Some(_) if schema_correction(exception).is_some() => corrected_count += 1,
                Some(Exception::OfflineInclude) => skipped += 1,
                Some(_) => differences += 1,
            }
        }
    }
    assert!(
        exceptions.is_empty(),
        "unused {} exceptions: {exceptions:?}",
        suite.name
    );
    println!("XSTS {}: {matched} catalog matches, {corrected_count} corrected schemas, {differences} XSD 1.1 differences, {skipped} offline skips", suite.name);
}

#[test]
fn xsts_nist_datatypes() {
    let mut exceptions = Exceptions::new();
    for id in include_str!("data/xsts-nist-root-ids.txt").lines() {
        assert!(
            exceptions.insert(id, Exception::RootId).is_none(),
            "duplicate exception {id}"
        );
    }
    run_instances(&NIST, exceptions);
}

#[test]
fn xsts_ms_datatypes() {
    run_instances(
        &MS,
        Exceptions::from([
            (
                "NMTOKENS_minLength001_1464/NMTOKENS_minLength001_1464.v",
                Exception::TokenMinimum,
            ),
            (
                "NMTOKENS_minLength004_1467/NMTOKENS_minLength004_1467.v",
                Exception::TokenMinimum,
            ),
            (
                "NMTOKENS_maxLength001_1468/NMTOKENS_maxLength001_1468.i",
                Exception::TokenMaximum,
            ),
            (
                "base64Binary_enumeration003_1321/base64Binary_enumeration003_1321.i",
                Exception::Base64Padding,
            ),
            (
                "positiveInteger_maxExclusive001_1834/positiveInteger_maxExclusive001_1834.i",
                Exception::PositiveIntegerMaximum(1),
            ),
            (
                "positiveInteger_maxExclusive002_1835/positiveInteger_maxExclusive002_1835.i",
                Exception::PositiveIntegerMaximum(5),
            ),
            ("float018_1917/float018_1917.i", Exception::PositiveInfinity),
            (
                "double018_1956/double018_1956.i",
                Exception::PositiveInfinity,
            ),
            ("dateTime011_2008/dateTime011_2008.i", Exception::YearZero),
            ("dtZ107447_a_2245/dtZ107447_a_2245.i", Exception::FixedId),
            (
                "anyURI_a004_1339/anyURI_a004_1339.i",
                Exception::OfflineInclude,
            ),
        ]),
    );
}

#[test]
fn xsts_sun_combined() {
    run_instances(&SUN, Exceptions::new());
}

/// All referenced files participate, including schemas without instances
/// and the offline case. A missing file must fail both kinds of sweep.
fn run_pull_agreement_sweep(suite: &Suite) {
    let mut files = Vec::new();
    for group in suite.load() {
        files.push(group.schema_path);
        files.extend(group.instance_tests.into_iter().map(|test| test.path));
    }
    files.sort();
    files.dedup();
    assert_eq!(
        files.len(),
        suite.files,
        "{} distinct file count",
        suite.name
    );
    for path in &files {
        let source = read(path);
        let dom = uppsala::parse(&source).err().map(|e| e.to_string());
        let scan = uppsala::PullParser::new(&source)
            .find_map(|event| event.err())
            .map(|e| e.to_string());
        assert_eq!(scan, dom, "pull/DOM disagreement for {}", path.display());
    }
    println!(
        "XSTS {} pull/DOM agreement: {} files checked",
        suite.name,
        files.len()
    );
}

#[test]
fn xsts_nist_datatypes_pull_agreement() {
    run_pull_agreement_sweep(&NIST);
}

#[test]
fn xsts_ms_datatypes_pull_agreement() {
    run_pull_agreement_sweep(&MS);
}

#[test]
fn xsts_sun_combined_pull_agreement() {
    run_pull_agreement_sweep(&SUN);
}

// Negative controls for the conformance checks themselves.
#[test]
#[should_panic(expected = "unexpected instance verdict")]
fn unexpected_acceptance_fails_even_for_one_case() {
    let doc = uppsala::parse("<x/>").unwrap();
    check_case("group/case", false, None, &doc, Ok(vec![]));
}

#[test]
#[should_panic(expected = "unexpected schema failure")]
fn schema_failure_cannot_skip_an_invalid_instance() {
    let doc = uppsala::parse("<x/>").unwrap();
    check_case(
        "group/case",
        false,
        None,
        &doc,
        Err(&XmlError::validation(OFFLINE_ERROR)),
    );
}

#[test]
#[should_panic(expected = "expected the offline include error")]
fn offline_exception_rejects_an_unrelated_schema_error() {
    let doc = uppsala::parse("<x/>").unwrap();
    check_case(
        "group/case",
        false,
        Some(Exception::OfflineInclude),
        &doc,
        Err(&XmlError::validation("unknown base type")),
    );
}

#[test]
#[should_panic(expected = "expected only root ID binding errors")]
fn root_id_exception_requires_every_token() {
    let doc = uppsala::parse("<x>a b</x>").unwrap();
    let errors = vec![ValidationError {
        message: "ID/IDREF 'a' has no matching ID binding".into(),
        line: None,
        column: None,
    }];
    check_case(
        "group/case",
        true,
        Some(Exception::RootId),
        &doc,
        Ok(errors),
    );
}

#[test]
#[should_panic(expected = "stale fixed ID exception")]
fn corrected_catalog_verdict_requires_removing_the_exception() {
    let doc = uppsala::parse("<x/>").unwrap();
    check_case(
        "group/case",
        true,
        Some(Exception::FixedId),
        &doc,
        Ok(vec![]),
    );
}

#[test]
#[should_panic(expected = "unused Sun Combined exceptions")]
fn removed_or_renamed_case_leaves_an_unused_exception() {
    run_instances(
        &SUN,
        Exceptions::from([("missing/case", Exception::FixedId)]),
    );
}

/// Compare the older Structures fixtures with the XSD 1.1 validator.
/// This is an opt-in diagnostic. The metadata includes XSD 1.0 rules and
/// multi-document tests. The reader selects the first schema, skips sources
/// it cannot read or parse, and does not fetch instance location hints.
/// Print discrepancies so each can be checked against the applicable spec.
#[test]
#[ignore = "XSD 1.0 comparison, including cases with different 1.1 outcomes"]
fn xsts_ms_structures_diagnostic() {
    let dir = Path::new("test-data/xsts/xmlschema2006-11-06/msMeta");
    for family in [
        "Element",
        "Attribute",
        "Group",
        "AttributeGroup",
        "ComplexType",
        "SimpleType",
        "ModelGroups",
        "IdentityConstraint",
        "Particles",
        "Wildcards",
        "Schema",
        "Notations",
        "Annotations",
    ] {
        let groups = parse_test_set(&dir.join(format!("{family}_w3c.xml")), true);
        let mut schemas = 0;
        let mut rejected = 0;
        let mut accepted = 0;
        let mut instances = 0;
        let mut failures = 0;
        for group in groups {
            let path = group.schema_path;
            let Ok(source) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(schema) = uppsala::parse(&source) else {
                continue;
            };
            schemas += 1;
            let validator = match XsdValidator::from_schema_with_base_path(&schema, Some(&path)) {
                Ok(_) if !group.schema_valid => {
                    accepted += 1;
                    eprintln!("{family} accepted invalid schema {}", group.name);
                    continue;
                }
                Ok(v) => v,
                Err(e) if group.schema_valid => {
                    rejected += 1;
                    eprintln!("{family} rejected valid schema {} {e}", group.name);
                    continue;
                }
                Err(_) => continue,
            };
            for test in group.instance_tests {
                let Ok(source) = fs::read_to_string(&test.path) else {
                    continue;
                };
                let Ok(doc) = uppsala::parse(&source) else {
                    continue;
                };
                let errors = validator.validate(&doc);
                instances += 1;
                if test.expected_valid != errors.is_empty() {
                    failures += 1;
                    eprintln!(
                        "{family} {} expected valid={} first error {:?}",
                        test.name,
                        test.expected_valid,
                        errors.first()
                    );
                }
            }
        }
        assert!(
            schemas > 0,
            "missing {family} fixtures in {}",
            dir.display()
        );
        println!("{family} {schemas} schemas {rejected} valid-rejected {accepted} invalid-accepted {instances} instances {failures} mismatches");
    }
}
