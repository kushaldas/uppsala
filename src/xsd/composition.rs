//! Schema composition — `xs:include`, `xs:redefine`, and `xs:import`.
//!
//! Load sources in dependency order, preserving each document's namespace
//! context. Group references are resolved only after collecting all sources.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::dom::{Document, NodeId};
use crate::error::{XmlError, XmlResult};

use super::builder::SchemaSource;
use super::is_xs_element;
use super::parser::{parse_complex_type, parse_simple_type};
use super::types::{
    AttributeDecl, ContentModel, ElementDecl, Particle, ParticleKind, TypeDef, TypeRef,
    XsdValidator,
};
use super::SchemaAttributes;

/// Maximum depth of `xs:include` / `xs:redefine` / `xs:import` nesting.
///
/// Real-world schemas rarely nest more than 2-3 levels (`A` imports `B`
/// which imports `C`). 16 gives generous headroom while preventing the
/// stack overflow a circular-include chain would otherwise trigger. Used
/// in combination with a per-build visited-paths set so self-referential
/// cycles short-circuit even earlier.
pub(super) const MAX_INCLUDE_DEPTH: u8 = 16;

/// Internal synthetic namespace for storing pre-redefinition type definitions
/// saved during `xs:redefine` processing.
///
/// Contains NUL (`\0`), which is illegal in XML 1.0 documents (both in
/// namespace URIs and in type names), keeping saved definitions strictly
/// outside the user QName space so no user-declared type (e.g.,
/// `__redefine_base_T`) can ever collide with or overwrite them.
const REDEFINE_BASE_NAMESPACE: &str = "\0uppsala:redefine-base";

/// An external module retains its own QName bindings and form defaults.
pub(super) struct Module {
    pub(super) doc: Document<'static>,
    pub(super) target: Option<String>,
    pub(super) redefines: Vec<NodeId>,
}

#[derive(Default)]
pub(super) struct CompositionState {
    /// Recheck the declared namespace on every directive, including aliases.
    targets: HashMap<PathBuf, Option<String>>,
    /// Each chameleon instantiation contributes distinct components.
    composed: HashMap<(PathBuf, Option<String>), usize>,
    /// Namespaces already supplied by a resolved `xs:import` (§4.2.6.2, ADR 0034).
    imported_namespaces: HashSet<String>,
    imported_no_namespace: bool,
    scopes: Vec<ModuleScope>,
    // (referencing module, directive, target module) in source order.
    replacements: Vec<(usize, NodeId, usize)>,
    pub(super) documents: Vec<Module>,
}

/// Keep the inclusion graph distinct from the global symbol tables.
/// A module is identified by its canonical path and effective namespace.
#[derive(Default)]
struct ModuleScope {
    includes: Vec<usize>,
    // Only the entry schema lives outside the postorder document list.
    document: Option<usize>,
}

impl CompositionState {
    fn has_imported_namespace(&self, target: Option<&str>) -> bool {
        match target {
            Some(ns) => self.imported_namespaces.contains(ns),
            None => self.imported_no_namespace,
        }
    }

    fn record_imported_namespace(&mut self, target: Option<&str>) {
        match target {
            Some(ns) => {
                self.imported_namespaces.insert(ns.to_owned());
            }
            None => self.imported_no_namespace = true,
        }
    }

    /// Section 4.2.4 requires each original in the redefined schema. Walk
    /// only include/redefine edges, including edges to already loaded files.
    /// Check after loading so a cycle cannot hide a later declaration.
    pub(super) fn check_originals(&self, entry: &Document) -> XmlResult<()> {
        let document = |id: usize| {
            self.scopes[id]
                .document
                .map_or(entry, |i| &self.documents[i].doc)
        };
        for &(from, directive, target) in &self.replacements {
            let source = document(from);
            // Check every replacement on the directive in one traversal.
            // Schemas without redefinitions need no extra name index.
            let mut required: HashSet<_> = source
                .children_iter(directive)
                .filter_map(|n| source.element(n))
                .filter_map(|e| Some((e.name.local_name.as_ref(), e.schema_attribute("name")?)))
                .collect();
            let mut pending = vec![target];
            let mut visited = HashSet::new();
            while let Some(id) = pending.pop() {
                if !visited.insert(id) {
                    continue;
                }
                let doc = document(id);
                let root = schema_root(doc)?;
                for e in doc.children_iter(root).filter_map(|n| doc.element(n)) {
                    if let Some(name) = e.schema_attribute("name") {
                        required.remove(&(e.name.local_name.as_ref(), name));
                    }
                }
                if required.is_empty() {
                    break;
                }
                pending.extend(&self.scopes[id].includes);
            }
            if let Some((kind, name)) = required.into_iter().min() {
                return Err(XmlError::validation(format!(
                    "Missing original {kind} '{name}' in redefined schema"
                )));
            }
        }
        Ok(())
    }
}

pub(super) fn has_replacements(doc: &Document, directive: NodeId) -> bool {
    doc.children_iter(directive).any(|id| {
        doc.element(id)
            .is_some_and(|e| is_xs_element(e) && e.name.local_name != "annotation")
    })
}

struct ResolvedSchemaPath {
    path: PathBuf,
    identity: Option<FileIdentity>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    Some(FileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        ctime: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
    })
}

#[cfg(not(unix))]
fn file_identity(_metadata: &fs::Metadata) -> Option<FileIdentity> {
    None
}

/// Resolve a `schemaLocation` attribute to a filesystem path, applying
/// F-10 containment and the first half of the
/// F-12 TOCTOU defense.
///
/// Returns:
/// * `Ok(Some(resolved))` — load this path through `read_resolved_schema`,
///   not directly. The path has been canonicalized and paired with the file
///   identity observed during resolution so the read side can detect a later
///   symlink swap before trusting bytes from the opened handle.
/// * `Ok(None)` skips an unavailable location. Repeated paths still go
///   through the caller's target namespace check before being skipped.
/// * `Err(...)` — reject: the target escapes the schema's base directory,
///   or the attribute value is an absolute URI with a scheme we don't
///   support (`http://`, `ftp://`, ...).
fn resolve_include_path(
    schema_location: &str,
    base_dir: &Path,
    canonical_base: &Path,
    kind: &str,
) -> XmlResult<Option<ResolvedSchemaPath>> {
    let Ok(path) = base_dir.join(schema_location).canonicalize() else {
        if is_absolute_uri(schema_location) {
            return Err(XmlError::validation(format!(
                "Cannot resolve {kind} schemaLocation '{schema_location}': absolute URI not supported"
            )));
        }
        return Ok(None);
    };
    if !path.starts_with(canonical_base) {
        return Err(XmlError::validation(format!(
            "Cannot resolve {kind} schemaLocation '{schema_location}': path escapes the schema's base directory"
        )));
    }
    let identity = fs::metadata(&path).ok().and_then(|m| file_identity(&m));
    Ok(Some(ResolvedSchemaPath { path, identity }))
}

fn read_resolved_schema(
    resolved: &ResolvedSchemaPath,
    schema_location: &str,
    kind: &str,
) -> XmlResult<Option<String>> {
    let mut file = match File::open(&resolved.path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };

    if let Some(expected) = resolved.identity {
        let actual = file
            .metadata()
            .ok()
            .and_then(|metadata| file_identity(&metadata));
        if actual != Some(expected) {
            return Err(XmlError::validation(format!(
                "Cannot resolve {} schemaLocation '{}': file changed during resolution",
                kind, schema_location
            )));
        }
    }

    let mut contents = String::new();
    match file.read_to_string(&mut contents) {
        Ok(_) => Ok(Some(contents)),
        Err(_) => Ok(None),
    }
}

/// Bind ##targetNamespace on the private included document before
/// compiling any XPath (assertions, alternatives, selectors and fields).
/// Other defaults, especially ##local, retain their original meaning.
fn bind_chameleon_xpath(doc: &mut Document, target: &str) {
    for node in doc.descendants(doc.root()) {
        if doc.element(node).is_some_and(|e| {
            is_xs_element(e)
                && e.schema_attribute("xpathDefaultNamespace") == Some("##targetNamespace")
        }) {
            doc.element_mut(node).unwrap().set_attribute(
                crate::dom::QName::local("xpathDefaultNamespace"),
                target.to_owned().into(),
            );
        }
    }
}

fn check_target(
    kind: &str,
    location: &str,
    declared: Option<&str>,
    expected: Option<&str>,
) -> XmlResult<()> {
    if declared != expected && (kind == "import" || declared.is_some()) {
        return Err(XmlError::validation(format!(
            "{kind} schema '{location}' has a different targetNamespace (expected {expected:?}, found {declared:?})"
        )));
    }
    Ok(())
}

/// Check the root before reading any directives from this document.
pub(super) fn schema_root(doc: &Document) -> XmlResult<NodeId> {
    let root = doc
        .document_element()
        .ok_or_else(|| XmlError::validation("Schema document has no root element"))?;
    let elem = doc.element(root).unwrap();
    if !is_xs_element(elem) || elem.name.local_name != "schema" {
        return Err(XmlError::validation(format!(
            "Schema document element must be {{{}}}schema, found {{{}}}{}",
            super::XS_NAMESPACE,
            elem.name.namespace_uri.as_deref().unwrap_or(""),
            elem.name.local_name
        )));
    }
    Ok(root)
}

/// Load external schema documents in postorder. Only a successfully loaded
/// redefine contributes replacement definitions to the composition.
pub(super) fn process_schema_composition(
    source: &SchemaSource<'_>,
    base_path: &Path,
    state: &mut CompositionState,
    depth: u8,
) -> XmlResult<Vec<NodeId>> {
    if depth >= MAX_INCLUDE_DEPTH {
        return Err(XmlError::validation(format!(
            "Schema include/import/redefine nesting exceeds maximum depth of {}",
            MAX_INCLUDE_DEPTH
        )));
    }
    let id = state.scopes.len();
    state.scopes.push(ModuleScope::default());
    if depth == 0 && base_path.is_file() {
        if let Ok(path) = base_path.canonicalize() {
            state.targets.insert(path.clone(), source.target.clone());
            state.composed.insert((path, source.target.clone()), id);
        }
    }

    // The public entry accepts a directory or a schema file. Only a
    // regular file may be reduced to its parent. A bad base directory
    // must fail closed instead of silently widening the containment root.
    let base_dir = if base_path.is_file() {
        base_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    } else {
        base_path
    };
    let canonical_base = base_dir.canonicalize().map_err(|e| {
        XmlError::validation(format!(
            "Failed to canonicalize schema base directory '{}': {}",
            base_dir.display(),
            e
        ))
    })?;

    let mut redefines = Vec::new();
    for child in source.doc.children_iter(source.root) {
        let Some(elem) = source.doc.element(child).filter(|e| is_xs_element(e)) else {
            continue;
        };
        let kind = elem.name.local_name.as_ref();
        let target = match kind {
            "include" | "redefine" => source.target.as_deref(),
            "import" => elem.schema_attribute("namespace"),
            _ => continue,
        };
        let Some(location) = elem.schema_attribute("schemaLocation") else {
            continue;
        };
        // XSD 1.1 §4.2.6.2 Note (ADR 0034): once a namespace has been loaded
        // by a resolved `xs:import`, ignore subsequent `xs:import` location
        // hints for that same namespace.
        if kind == "import" && state.has_imported_namespace(target) {
            continue;
        }
        let required = kind == "redefine" && has_replacements(source.doc, child);
        let missing = || XmlError::validation(format!("Cannot load redefined schema '{location}'"));
        // Unavailable imports remain hints (ADR 0011). A nonempty
        // redefine, however, requires a readable source (§4.2.4 clause 1).
        let resolved = match resolve_include_path(location, base_dir, &canonical_base, kind) {
            Ok(Some(resolved)) => resolved,
            Ok(None) if required => return Err(missing()),
            Ok(None) => continue,
            Err(_) if kind == "import" => continue,
            Err(e) => return Err(e),
        };
        if let Some(declared) = state.targets.get(&resolved.path) {
            check_target(kind, location, declared.as_deref(), target)?;
        }
        let target = target.map(str::to_owned);
        let key = (resolved.path.clone(), target.clone());
        let known = state.composed.get(&key).copied();
        let contents = if known.is_none() {
            match read_resolved_schema(&resolved, location, kind)? {
                Some(contents) => Some(contents),
                None if required => return Err(missing()),
                None => continue,
            }
        } else {
            None
        };
        let dependency = known.unwrap_or(state.scopes.len());
        if kind != "import" {
            state.scopes[id].includes.push(dependency);
        }
        if required {
            redefines.push(child);
            state.replacements.push((id, child, dependency));
        }
        let Some(contents) = contents else {
            if kind == "import" {
                state.record_imported_namespace(target.as_deref());
            }
            continue;
        };
        let mut doc = crate::parse(&contents).map_err(|e| {
            XmlError::validation(format!(
                "{kind} schema '{location}' is not well-formed: {e}"
            ))
        })?;
        let root = schema_root(&doc)?;
        let declared = doc
            .element(root)
            .unwrap()
            .schema_attribute("targetNamespace");
        check_target(kind, location, declared, target.as_deref())?;
        // Mark before descending to break cycles, even across imports.
        state
            .targets
            .insert(resolved.path.clone(), declared.map(str::to_owned));
        state.composed.insert(key, dependency);
        if kind == "import" {
            state.record_imported_namespace(target.as_deref());
        }
        if declared.is_none() {
            if let Some(ns) = &target {
                bind_chameleon_xpath(&mut doc, ns);
            }
        }
        super::representation::check_document(&doc, root, target.as_deref())?;
        let module = SchemaSource::new(&doc, target.clone(), &[]);
        let nested = process_schema_composition(&module, &resolved.path, state, depth + 1)?;
        state.scopes[dependency].document = Some(state.documents.len());
        state.documents.push(Module {
            doc: doc.into_static(),
            target,
            redefines: nested,
        });
    }
    Ok(redefines)
}

/// sch-props-correct 2 (§3.17.6). Each symbol space has its own map.
/// Canonical paths have already removed repeated inclusions of the same
/// resource. Two different documents cannot silently replace a component.
pub(super) fn insert_component<T>(
    map: &mut super::types::QNameMap<T>,
    key: super::types::QNameKey,
    component: T,
) -> XmlResult<()> {
    map.insert_unique(key, component)
        .map_err(|local| XmlError::validation(format!("Duplicate schema component '{}'", local)))
}

/// References follow the global declaration. A local declaration's form
/// has already been applied in the context of its own schema document.
pub(super) fn chameleon_fixup_element_decl(decl: &mut ElementDecl, target_ns: &Option<String>) {
    if decl.is_ref && decl.namespace.is_none() {
        decl.namespace = target_ns.clone();
    }
    for (ns, _) in &mut decl.substitution_heads {
        if ns.is_none() {
            *ns = target_ns.clone();
        }
    }
    // Identity-constraint definitions occupy the schema namespace, even
    // when they belong to an unqualified local element.
    for usage in &mut decl.identity_constraints {
        let constraint = match usage {
            super::types::IdentityUse::Reference((ns, _), _) => {
                if ns.is_none() {
                    *ns = target_ns.clone();
                }
                continue;
            }
            super::types::IdentityUse::Definition(c) => c,
        };
        if constraint.name.0.is_none() {
            constraint.name.0 = target_ns.clone();
        }
        if let Some((ns, _)) = &mut constraint.refer {
            if ns.is_none() {
                *ns = target_ns.clone();
            }
        }
    }
    chameleon_fixup_type_ref(&mut decl.type_ref, target_ns);
    for alt in &mut decl.alternatives {
        chameleon_fixup_type_ref(&mut alt.ty, target_ns);
    }
}

/// Fix up a type reference for chameleon include.
/// Named references with `None` namespace are re-pointed to the target namespace.
fn chameleon_fixup_type_ref(type_ref: &mut TypeRef, target_ns: &Option<String>) {
    match type_ref {
        TypeRef::Named(ref mut ns, _) => {
            if ns.is_none() {
                *ns = target_ns.clone();
            }
        }
        TypeRef::Inline(ref mut td) => {
            chameleon_fixup_type_def(std::sync::Arc::make_mut(td), target_ns);
        }
        _ => {}
    }
}

/// Fix up a type definition for chameleon include.
/// For complex types, fixes the `base_type` reference, the attribute uses,
/// and recurses into the content model.
pub(super) fn chameleon_fixup_type_def(td: &mut TypeDef, target_ns: &Option<String>) {
    match td {
        TypeDef::Complex(ref mut ct) => {
            // Fix base_type reference
            if let Some((ref mut ns, _)) = ct.base_type {
                if ns.is_none() {
                    *ns = target_ns.clone();
                }
            }
            chameleon_fixup_attribute_decls(&mut ct.attributes, target_ns);
            chameleon_fixup_content_model(&mut ct.content, target_ns);
        }
        TypeDef::Simple(st) => chameleon_fixup_simple(st, target_ns),
    }
}

fn chameleon_fixup_simple(st: &mut super::types::SimpleTypeDef, target_ns: &Option<String>) {
    if let Some(item) = &mut st.inline_item {
        chameleon_fixup_simple(item, target_ns);
    }
    if let Some(super::types::UnionMembers::Local(members)) = st.union_members.as_deref_mut() {
        for member in std::sync::Arc::make_mut(members) {
            chameleon_fixup_type_ref(member, target_ns);
        }
    }
    if let Some((ref mut ns, _)) = st.base_type_ref {
        if ns.is_none() {
            *ns = target_ns.clone();
        }
    }
    if let Some((ref mut ns, _)) = st.item_type_ref {
        if ns.is_none() {
            *ns = target_ns.clone();
        }
    }
}

/// Fix up attribute uses for chameleon include: references to the module's
/// global attributes follow those globals into the including schema's target
/// namespace, and local uses qualified via `form`/`attributeFormDefault`
/// (whose namespace was None because the module had no targetNamespace) take
/// the target namespace as well. Local unqualified declarations stay in no
/// namespace.
pub(super) fn chameleon_fixup_attribute_decls(
    attributes: &mut [AttributeDecl],
    target_ns: &Option<String>,
) {
    for attr in attributes {
        if attr.from_group {
            continue;
        }
        if (attr.is_ref || attr.qualified) && attr.namespace.is_none() {
            attr.namespace = target_ns.clone();
        }
        chameleon_fixup_type_ref(&mut attr.type_ref, target_ns);
    }
}

/// Fix up a content model for chameleon include.
/// Recurses into sequences, choices, all groups, and simple content.
pub(super) fn chameleon_fixup_content_model(
    content: &mut ContentModel,
    target_ns: &Option<String>,
) {
    match content {
        ContentModel::Sequence(ref mut particles, _, _)
        | ContentModel::Choice(ref mut particles, _, _) => {
            chameleon_fixup_particles(particles, target_ns);
        }
        ContentModel::All(ref mut particles, _) => {
            chameleon_fixup_particles(particles, target_ns);
        }
        ContentModel::SimpleContent(ref mut type_ref) => {
            chameleon_fixup_type_ref(type_ref, target_ns);
        }
        _ => {}
    }
}

/// Fix up particles for chameleon include.
/// Recurses into element declarations and nested sequence/choice particles.
fn chameleon_fixup_particles(particles: &mut [Particle], target_ns: &Option<String>) {
    for particle in particles {
        match &mut particle.kind {
            ParticleKind::Element(ref mut decl) => {
                if !decl.from_group {
                    chameleon_fixup_element_decl(decl, target_ns);
                }
            }
            ParticleKind::Sequence(ref mut sub) | ParticleKind::Choice(ref mut sub) => {
                chameleon_fixup_particles(sub, target_ns);
            }
            ParticleKind::Any { .. } => {}
        }
    }
}

/// Type replacements run after the group graphs are complete. A self
/// derivation must retain its old base, including its simple-content link.
pub(super) fn redefine_types(
    source: &SchemaSource<'_>,
    validator: &mut XsdValidator,
    next_id: &mut usize,
) -> XmlResult<()> {
    let doc = source.doc;
    for &directive in source.redefines {
        for child in doc.children_iter(directive) {
            let Some(elem) = doc.element(child).filter(|e| is_xs_element(e)) else {
                continue;
            };
            let mut ty = match elem.name.local_name.as_ref() {
                "simpleType" => parse_simple_type(doc, child)?,
                "complexType" => parse_complex_type(
                    doc,
                    child,
                    &source.local,
                    &source.target,
                    &source.target,
                    &validator.attribute_groups,
                    &validator.model_groups,
                    source.block_extension,
                    source.block_restriction,
                )?,
                _ => continue,
            };
            if source.chameleon {
                chameleon_fixup_type_def(&mut ty, &source.target);
            }
            let name = elem
                .schema_attribute("name")
                .ok_or_else(|| XmlError::validation("Expected named type in redefine"))?;
            let key = (source.target.clone(), name.to_string());
            let old = validator.types.remove(&key).ok_or_else(|| {
                XmlError::validation(format!("Missing original type '{name}' in redefine"))
            })?;
            let base = match &mut ty {
                TypeDef::Simple(st) => &mut st.base_type_ref,
                TypeDef::Complex(ct) => &mut ct.base_type,
            };
            if base.as_ref() != Some(&key) {
                return Err(XmlError::validation(format!(
                    "Redefined type '{name}' must derive from its original definition"
                )));
            }
            let saved = (
                Some(REDEFINE_BASE_NAMESPACE.to_owned()),
                format!("{name}\0{next_id}"),
            );
            *next_id += 1;
            *base = Some(saved.clone());
            if let TypeDef::Complex(ct) = &mut ty {
                if let ContentModel::SimpleContent(value_ref) = &mut ct.content {
                    if matches!(value_ref.as_ref(), TypeRef::Named(ns, n) if ns == &key.0 && n == &key.1)
                    {
                        **value_ref = TypeRef::Named(saved.0.clone(), saved.1.clone());
                    }
                }
            }
            validator.types.insert(saved, old);
            validator.types.insert(key, ty);
        }
    }
    Ok(())
}

/// Check if a string looks like an absolute URI (starts with a scheme per RFC 3986:
/// `ALPHA *(ALPHA / DIGIT / "+" / "-" / ".") ":"`).
fn is_absolute_uri(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    for &b in &bytes[1..] {
        if b == b':' {
            return true;
        }
        if !b.is_ascii_alphanumeric() && b != b'+' && b != b'-' && b != b'.' {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn read_resolved_schema_detects_stale_file_identity() {
        let dir = std::env::temp_dir().join(format!(
            "uppsala-composition-race-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("include.xsd");
        fs::write(&path, "old").unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let resolved = ResolvedSchemaPath {
            path: path.clone(),
            identity: file_identity(&metadata),
        };
        let replacement = dir.join("replacement.xsd");
        fs::write(&replacement, "new").unwrap();
        fs::rename(&replacement, &path).unwrap();

        let err = read_resolved_schema(&resolved, "include.xsd", "include")
            .expect_err("changed file identity must be rejected");
        assert!(err.to_string().contains("file changed during resolution"));

        fs::remove_dir_all(&dir).ok();
    }
}
