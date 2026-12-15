//! XSD validation logic for element and content model validation.
//!
//! This module contains the core validation methods on `XsdValidator`:
//! - `validate()` — entry point: validates an entire document against the schema
//! - `validate_element_impl()` — validates a single element against its declaration
//! - `validate_complex_content()` — validates attributes and content model of complex types
//! - `validate_sequence()` / `validate_choice()` / `validate_all()` — content model validators
//! - `validate_simple_type_value()` — validates text content against a simple type
//! - `validate_attribute_value()` — validates an attribute value against its declared type
//! - xsi:type resolution and type substitution blocking checks
//! - Substitution group matching for element declarations

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use crate::dom::{Document, NodeId, NodeKindTag};
use crate::error::{ValidationError, XmlError};
use crate::namespace::build_resolver_for_node;

use super::builtins::{
    apply_whitespace_normalization, builtin_values_equal, validate_builtin_value, validate_facet,
    validate_list_facet, whitespace_for_type, ValueContext,
};
use super::parser::parse_builtin_type;
use super::types::*;
use super::wildcard::wildcard_allows_namespace;
use super::{XSI_NAMESPACE, XS_NAMESPACE};

/// Part 1 sections 3.3.4.5 and 3.17.5.2. Collect in assessment order so
/// references may precede their targets, including in another worker.
#[derive(Default)]
struct IdBindings(Vec<(NodeId, bool, String)>);

impl IdBindings {
    fn record(&mut self, node: NodeId, ty: &BuiltInType, value: &str) {
        let id = matches!(ty, BuiltInType::ID);
        if id || matches!(ty, BuiltInType::IDREF | BuiltInType::IDREFS) {
            for token in value
                .split(crate::parser::is_xml_whitespace)
                .filter(|s| !s.is_empty())
            {
                self.0.push((node, id, token.to_string()));
            }
        }
    }

    fn merge(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    fn check(&self, doc: &Document, errors: &mut Vec<ValidationError>) {
        if self.0.is_empty() {
            return;
        }
        // sic-id (§3.17.5.2) defines a set of *elements* per token.
        // Repeated bindings to the same owner contribute a single member.
        let mut owners = HashMap::new();
        for (node, id, value) in &self.0 {
            if *id && owners.insert(value, node).is_some_and(|prev| prev != node) {
                errors.push(ValidationError {
                    message: format!("ID '{value}' is bound to multiple elements"),
                    line: Some(doc.node_line(*node)),
                    column: Some(doc.node_column(*node)),
                });
            }
        }
        for (node, id, value) in &self.0 {
            if !id && !owners.contains_key(value) {
                errors.push(ValidationError {
                    message: format!("ID/IDREF '{value}' has no matching ID binding"),
                    line: Some(doc.node_line(*node)),
                    column: Some(doc.node_column(*node)),
                });
            }
        }
    }
}

/// Zero-allocation fast path for reading an element's deep text content.
/// Avoids allocating a `String` for the common empty or single-text-child case.
#[inline]
fn with_element_text<R>(doc: &Document, node: NodeId, f: impl FnOnce(&str) -> R) -> R {
    match doc.first_child(node) {
        None => f(""),
        Some(c) if doc.next_sibling(c).is_none() => {
            if let Some(t) = doc.text_content(c) {
                f(t)
            } else if matches!(
                doc.node_kind_tag_of(c),
                Some(NodeKindTag::Comment | NodeKindTag::ProcessingInstruction)
            ) {
                f("")
            } else {
                let owned = doc.text_content_deep(node);
                f(&owned)
            }
        }
        _ => {
            let owned = doc.text_content_deep(node);
            f(&owned)
        }
    }
}

/// Pass the origin of the value along with the text so QName resolution
/// uses the same bindings for built-in types and inherited facets.
fn with_element_value(
    doc: &Document,
    node: NodeId,
    fixed: Option<&ValueConstraint>,
    validate: impl FnOnce(&str, ValueContext<'_>),
) {
    let context = ValueContext::new(node, fixed);
    match fixed {
        Some(value) => validate(&value.text, context),
        None => with_element_text(doc, node, |text| validate(text, context)),
    }
}

/// Minimum number of matched sibling elements before spawning parallel workers.
const PARALLEL_VALIDATE_THRESHOLD: usize = 64;

/// Most matched siblings buffered before they are handed to the workers, so
/// a long run costs a bounded job buffer rather than one entry per child.
const PARALLEL_VALIDATE_MAX_BATCH: usize = 16 * 1024;

/// Worker threads used for parallel sibling validation (1..=4), queried from
/// the OS once per process rather than once per validated batch.
fn validation_worker_threads() -> usize {
    static THREADS: OnceLock<usize> = OnceLock::new();
    *THREADS.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4)
    })
}

#[cfg(test)]
thread_local! {
    pub(super) static VALIDATION_SPAWNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of sibling batches validated on worker threads on this thread (test observability).
    pub(super) static PARALLEL_BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of times sequence/choice matchers collected a child batch for
    /// parallel validation on this thread (test observability).
    pub(super) static BATCH_COLLECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Capacity used by the most recently matched element-only choice.
    pub(super) static CHOICE_JOB_CAPACITY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Ancestor steps walked inside `validate_simple_type_value` (test observability).
    pub(super) static SIMPLE_ANCESTOR_VISITS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// Calls to `check_enumeration` (test observability).
    pub(super) static ENUM_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// When `Some(n)`, the next `n` XSD validation worker spawns succeed and
    /// subsequent ones fail with an `io::Error` (for deterministic testing of
    /// `Builder::spawn_scoped` caller-thread fallback).
    pub(super) static TEST_XSD_SPAWN_BUDGET: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn spawn_validation_worker<'scope, 'env, F, T>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: F,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    #[cfg(test)]
    {
        let blocked = TEST_XSD_SPAWN_BUDGET.with(|cell| match cell.get() {
            Some(0) => true,
            Some(n) => {
                cell.set(Some(n - 1));
                false
            }
            None => false,
        });
        if blocked {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated XSD validation worker spawn failure",
            ));
        }
    }
    let handle = std::thread::Builder::new().spawn_scoped(scope, f)?;
    #[cfg(test)]
    VALIDATION_SPAWNS.with(|c| c.set(c.get() + 1));
    Ok(handle)
}

type ExpandedNameKey<'t> = (Option<&'t str>, &'t str);
type AttrUndoEntry<'t> = (ExpandedNameKey<'t>, Option<&'t AttributeDecl>);

/// How a run of children matching one particle is partitioned.
struct ParticleRun {
    /// Children to consume.
    take: u64,
    /// Fewest repetitions of the group that hold them (at least 1).
    reps: u64,
    /// Further repetitions the same children could be split into.
    spare: u64,
}

/// Union members are retained in schema order. An atomic member cannot
/// be selected from a type alone, and each list item can select its own.
#[derive(Debug, Clone)]
pub(super) struct SimpleValueKind {
    pub(super) base: BuiltInType,
    pub(super) ws: WhiteSpaceHandling,
    pub(super) item: Option<BuiltInType>,
    pub(super) union: Option<Arc<Vec<TypeRef>>>,
}

/// Per-call context. Each worker returns its local bindings and assessed
/// fields so identity constraints can span sibling batches.
#[derive(Default)]
struct ValidationState {
    depth: usize,
    parallel_available: bool,
    /// `None` if compact doc has no XSI namespace; `Some(Some(id))` for a single
    /// compact `ns_id`; `Some(None)` to scan attributes by namespace URI.
    xsi_ns: Option<Option<u16>>,
    identity: Option<Box<super::identity::IdentityScope>>,
    ids: IdBindings,
    /// Inheritable ancestor attributes in document order. Descending into a
    /// child pushes entries and returning truncates this stack (sic-inheritedAttrs).
    inherited: Vec<(QNameKey, String)>,
}

impl ValidationState {
    /// Programmatic DOMs can bypass parser limits. Count both element
    /// assessments and recursive model groups so a recursive declaration
    /// with nested compositors cannot multiply the call stack unchecked.
    fn enter(&mut self, doc: &Document, node: NodeId, errors: &mut Vec<ValidationError>) -> bool {
        if self.depth >= crate::parser::DEFAULT_MAX_DEPTH as usize {
            errors.push(ValidationError {
                message: "XSD validation depth limit exceeded".to_string(),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return false;
        }
        self.depth += 1;
        true
    }
}

type Jobs<'a> = Vec<(NodeId, &'a ElementDecl)>;
type ChunkResult = (Vec<ValidationError>, ValidationState);

struct ValidationWorker<'a> {
    send: std::sync::mpsc::Sender<Jobs<'a>>,
    receive: std::sync::mpsc::Receiver<(Jobs<'a>, ChunkResult)>,
    buffer: Jobs<'a>,
}

/// Only the first eligible sibling run can start workers. Dropping its
/// senders ends their receive loops before the enclosing scope joins them.
struct ValidationTeam<'scope, 'env> {
    scope: Option<&'scope std::thread::Scope<'scope, 'env>>,
    workers: Vec<ValidationWorker<'env>>,
    active: bool,
}

fn with_validation_team<'env, T>(
    enabled: bool,
    run: impl for<'scope> FnOnce(&mut ValidationTeam<'scope, 'env>) -> T,
) -> T {
    if enabled {
        std::thread::scope(|scope| {
            run(&mut ValidationTeam {
                scope: Some(scope),
                workers: Vec::new(),
                active: false,
            })
        })
    } else {
        run(&mut ValidationTeam {
            scope: None,
            workers: Vec::new(),
            active: false,
        })
    }
}

/// XSD 1.1 Part 1 distinguishes registering a head (§3.3.6.1 clause 4)
/// from actually matching its particle (§3.3.6.3). Only the latter collects
/// prohibitions from every intermediate type in the derivation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SubstitutionCheck {
    Affiliation,
    Member,
    Override,
    AttributeRestriction,
    ElementRestriction,
}

/// Result of resolving an `xsi:type` attribute on an element.
///
/// When an instance element carries `xsi:type`, the validator resolves it to one of:
/// - A built-in XSD type (e.g. `xs:int`)
/// - A named schema type (simple or complex)
/// - Not found (error case)
enum XsiTypeResult<'a> {
    /// A built-in XSD type like xs:string, xs:int, etc.
    BuiltIn(BuiltInType),
    /// A named type definition from the schema.
    Named(&'a QNameKey, &'a TypeDef),
    /// The xsi:type QName could not be resolved.
    NotFound(String),
}

impl SimpleTypeDef {
    /// New lists and unions derive from anySimpleType. Restrictions of
    /// built-in lists retain the list type as their immediate base.
    fn derivation_base(&self) -> &BuiltInType {
        let builtin_list = matches!(
            self.base,
            BuiltInType::NMTOKENS | BuiltInType::IDREFS | BuiltInType::ENTITIES
        );
        if (self.is_list && !builtin_list) || self.union_members.is_some() {
            &BuiltInType::AnySimpleType
        } else {
            &self.base
        }
    }
}

impl XsdValidator {
    /// Stamp dense `QNameMap` indices onto schema element/attribute declarations
    /// and references so runtime validation resolves `ref="..."` and named types
    /// via O(1) slice indexing without per-node hashing.
    fn stamp_resolved_indices(&mut self) {
        let type_idx = self.types.index_snapshot();
        let elem_idx = self.elements.index_snapshot();
        let attr_idx = self.global_attributes.index_snapshot();

        let lookup = |snap: &HashMap<String, Vec<(Option<String>, u32)>>,
                      ns: Option<&str>,
                      local: &str|
         -> u32 {
            snap.get(local)
                .and_then(|v| {
                    v.iter()
                        .find(|(k_ns, _)| k_ns.as_deref() == ns)
                        .map(|&(_, idx)| idx)
                })
                .unwrap_or(UNRESOLVED_INDEX)
        };

        let stamp_attr = |attr: &mut AttributeDecl| {
            attr.resolved_ref = if attr.is_ref {
                lookup(&attr_idx, attr.namespace.as_deref(), &attr.name)
            } else {
                UNRESOLVED_INDEX
            };
            attr.resolved_type = match &attr.type_ref {
                TypeRef::Named(ns, name) => lookup(&type_idx, ns.as_deref(), name),
                _ => UNRESOLVED_INDEX,
            };
        };

        // Iterative worklist over mutable particles & complex types so deeply
        // nested inline declarations cannot overflow the call stack.
        enum Work<'a> {
            Complex(&'a mut ComplexTypeDef),
            Particles(&'a mut [Particle]),
        }
        let mut work: Vec<Work<'_>> = Vec::new();

        for attr in self.global_attributes.values_mut() {
            stamp_attr(attr);
        }
        for decl in self.elements.values_mut() {
            decl.resolved_ref = if decl.is_ref {
                lookup(&elem_idx, decl.namespace.as_deref(), &decl.name)
            } else {
                UNRESOLVED_INDEX
            };
            decl.resolved_type = match &decl.type_ref {
                TypeRef::Named(ns, name) => lookup(&type_idx, ns.as_deref(), name),
                _ => UNRESOLVED_INDEX,
            };
            if let TypeRef::Inline(td) = &mut decl.type_ref {
                if let Some(TypeDef::Complex(ct)) = Arc::get_mut(td) {
                    work.push(Work::Complex(ct));
                }
            }
        }
        for td in self.types.values_mut() {
            if let TypeDef::Complex(ct) = td {
                work.push(Work::Complex(ct));
            }
        }
        while let Some(item) = work.pop() {
            match item {
                Work::Complex(ct) => {
                    for attr in &mut ct.attributes {
                        stamp_attr(attr);
                    }
                    match &mut ct.content {
                        ContentModel::Sequence(ps, _, _)
                        | ContentModel::Choice(ps, _, _)
                        | ContentModel::All(ps, _) => work.push(Work::Particles(ps)),
                        _ => {}
                    }
                }
                Work::Particles(ps) => {
                    for p in ps {
                        match &mut p.kind {
                            ParticleKind::Element(decl) => {
                                decl.resolved_ref = if decl.is_ref {
                                    lookup(&elem_idx, decl.namespace.as_deref(), &decl.name)
                                } else {
                                    UNRESOLVED_INDEX
                                };
                                decl.resolved_type = match &decl.type_ref {
                                    TypeRef::Named(ns, name) => {
                                        lookup(&type_idx, ns.as_deref(), name)
                                    }
                                    _ => UNRESOLVED_INDEX,
                                };
                                if let TypeRef::Inline(td) = &mut decl.type_ref {
                                    if let Some(TypeDef::Complex(ct)) = Arc::get_mut(td) {
                                        work.push(Work::Complex(ct));
                                    }
                                }
                            }
                            ParticleKind::Sequence(sub) | ParticleKind::Choice(sub) => {
                                work.push(Work::Particles(sub));
                            }
                            ParticleKind::Any { .. } => {}
                        }
                    }
                }
            }
        }
    }

    /// Precompute per-`ComplexTypeDef` inheritance caches and zero-allocation
    /// local-name lookup indices once at the end of schema construction.
    pub(super) fn finalize_validation_caches(
        &mut self,
        schema: &Document,
    ) -> crate::error::XmlResult<()> {
        // Drop any prior inline caches before stamping so Arc::get_mut succeeds
        // even if finalize_validation_caches is called more than once.
        self.inline_caches.clear();
        self.stamp_resolved_indices();
        // Phase 1: (re)build the cache of every named complex type, base types
        // first. Each complex type has at most one complex base type, so the
        // inheritance graph is a forest of rooted trees plus (in invalid
        // schemas) components containing a derivation cycle.
        //
        // Walking each tree with an iterative DFS and an undo-logged
        // expanded-name index keeps finalization linear in the total number of
        // declared attributes across arbitrary extension and restriction chains.
        for td in self.types.values_mut() {
            if let TypeDef::Complex(ct) = td {
                ct.cache = OnceLock::new();
            }
        }
        // Collect every inline complex type reachable from named types and
        // global elements iteratively (no call-stack recursion) so they can be
        // resolved inside Phase 1's DFS while their base type's expanded-name
        // index is active.
        let mut inline_caches = std::mem::take(&mut self.inline_caches);
        inline_caches.clear();
        let mut referenced_heads = HashSet::new();
        let mut discovered_inlines: Vec<Arc<TypeDef>> = Vec::new();
        {
            let mut seen_inline: HashSet<usize> = HashSet::new();
            let mut cm_worklist: Vec<&ContentModel> = Vec::new();
            let mut tr_worklist: Vec<&TypeRef> = Vec::new();
            for td in self.types.values() {
                if let TypeDef::Complex(ct) = td {
                    cm_worklist.push(&ct.content);
                }
            }
            // Component checks also visit unused group declarations,
            // including local defaults on their anonymous mixed types.
            cm_worklist.extend(self.model_groups.values().map(|g| &g.content));
            for decl in self.elements.values() {
                tr_worklist.push(&decl.type_ref);
                tr_worklist.extend(decl.alternatives.iter().map(|alt| &alt.ty));
            }
            // Also explore nested inline types inside newly discovered inline
            // types iteratively using an index cursor into `discovered_inlines`.
            let mut inline_cursor = 0usize;
            loop {
                while let Some(cm) = cm_worklist.pop() {
                    match cm {
                        ContentModel::Sequence(particles, _, _)
                        | ContentModel::Choice(particles, _, _)
                        | ContentModel::All(particles, _) => {
                            let mut pstack: Vec<&[Particle]> = vec![particles];
                            while let Some(slice) = pstack.pop() {
                                for p in slice {
                                    match &p.kind {
                                        ParticleKind::Element(decl) => {
                                            if decl.is_ref {
                                                referenced_heads.insert((
                                                    decl.namespace.clone(),
                                                    decl.name.clone(),
                                                ));
                                            }
                                            tr_worklist.push(&decl.type_ref);
                                            tr_worklist.extend(
                                                decl.alternatives.iter().map(|alt| &alt.ty),
                                            );
                                        }
                                        ParticleKind::Sequence(subs)
                                        | ParticleKind::Choice(subs) => {
                                            pstack.push(subs);
                                        }
                                        ParticleKind::Any { .. } => {}
                                    }
                                }
                            }
                        }
                        ContentModel::SimpleContent(tr) => tr_worklist.push(tr),
                        ContentModel::Empty | ContentModel::Any => {}
                    }
                }
                while let Some(tr) = tr_worklist.pop() {
                    if let TypeRef::Inline(td) = tr {
                        if let TypeDef::Complex(ct) = &**td {
                            let key = Self::inline_cache_key(ct);
                            if seen_inline.insert(key) {
                                discovered_inlines.push(Arc::clone(td));
                            }
                        }
                    }
                }
                if inline_cursor >= discovered_inlines.len() {
                    break;
                }
                // Walk the content model of the next discovered inline type.
                let td = Arc::clone(&discovered_inlines[inline_cursor]);
                inline_cursor += 1;
                if let TypeDef::Complex(ct) = &*td {
                    let mut local_pstack: Vec<&[Particle]> = Vec::new();
                    match &ct.content {
                        ContentModel::Sequence(particles, _, _)
                        | ContentModel::Choice(particles, _, _)
                        | ContentModel::All(particles, _) => local_pstack.push(particles),
                        ContentModel::SimpleContent(tr) => {
                            if let TypeRef::Inline(inner) = tr.as_ref() {
                                if let TypeDef::Complex(ict) = &**inner {
                                    if seen_inline.insert(Self::inline_cache_key(ict)) {
                                        discovered_inlines.push(Arc::clone(inner));
                                    }
                                }
                            }
                        }
                        ContentModel::Empty | ContentModel::Any => {}
                    }
                    while let Some(slice) = local_pstack.pop() {
                        for p in slice {
                            match &p.kind {
                                ParticleKind::Element(decl) => {
                                    if decl.is_ref {
                                        referenced_heads
                                            .insert((decl.namespace.clone(), decl.name.clone()));
                                    }
                                    for ty in std::iter::once(&decl.type_ref)
                                        .chain(decl.alternatives.iter().map(|alt| &alt.ty))
                                    {
                                        if let TypeRef::Inline(inner) = ty {
                                            if let TypeDef::Complex(ict) = &**inner {
                                                if seen_inline.insert(Self::inline_cache_key(ict)) {
                                                    discovered_inlines.push(Arc::clone(inner));
                                                }
                                            }
                                        }
                                    }
                                }
                                ParticleKind::Sequence(subs) | ParticleKind::Choice(subs) => {
                                    local_pstack.push(subs);
                                }
                                ParticleKind::Any { .. } => {}
                            }
                        }
                    }
                }
            }
        }

        // Partition discovered inline complex types into roots vs. leaves
        // derived from a named complex type in `self.types`.
        let mut inline_roots: Vec<&Arc<TypeDef>> = Vec::new();
        let mut inline_by_base: crate::fasthash::FastHashMap<
            *const ComplexTypeDef,
            Vec<&Arc<TypeDef>>,
        > = crate::fasthash::FastHashMap::default();
        for td in &discovered_inlines {
            let TypeDef::Complex(ct) = &**td else {
                continue;
            };
            if ct.cache.get().is_some() {
                continue;
            }
            match ct.base_type.as_ref().and_then(|bk| self.types.get(bk)) {
                Some(TypeDef::Complex(base_ct)) => {
                    inline_by_base
                        .entry(base_ct as *const ComplexTypeDef)
                        .or_default()
                        .push(td);
                }
                _ => inline_roots.push(td),
            }
        }

        let mut roots: Vec<&ComplexTypeDef> = Vec::new();
        let mut children_by_base: crate::fasthash::FastHashMap<
            *const ComplexTypeDef,
            Vec<&ComplexTypeDef>,
        > = crate::fasthash::FastHashMap::default();
        for td in self.types.values() {
            let TypeDef::Complex(ct) = td else {
                continue;
            };
            match ct.base_type.as_ref().and_then(|bk| self.types.get(bk)) {
                Some(TypeDef::Complex(base_ct)) => {
                    children_by_base
                        .entry(base_ct as *const ComplexTypeDef)
                        .or_default()
                        .push(ct);
                }
                _ => roots.push(ct),
            }
        }

        // Undo-logged expanded-name membership index for the current ancestor
        // chain. Keep the active use for both its origin and required flag.
        let mut active_attrs: crate::fasthash::FastHashMap<ExpandedNameKey<'_>, &AttributeDecl> =
            crate::fasthash::FastHashMap::default();
        let mut attr_undo: Vec<AttrUndoEntry<'_>> = Vec::new();

        enum DfsStep<'t> {
            Enter {
                ct: &'t ComplexTypeDef,
                base: Option<(&'t ComplexTypeDef, Arc<ComplexTypeCache>)>,
            },
            Exit(usize),
        }

        let mut stack: Vec<DfsStep<'_>> = Vec::with_capacity(roots.len());
        for root in roots {
            stack.push(DfsStep::Enter {
                ct: root,
                base: None,
            });
        }

        let attach_inline_cache =
            |td: &Arc<TypeDef>,
             ict: &ComplexTypeDef,
             cache: Arc<ComplexTypeCache>,
             inline_caches: &mut InlineCacheTable| {
                if cache.effective_particles.is_some() {
                    inline_caches.insert(Self::inline_cache_key(ict), (Arc::clone(td), cache));
                } else {
                    let _ = ict.cache.set(cache);
                }
            };

        while let Some(step) = stack.pop() {
            match step {
                DfsStep::Exit(mark) => {
                    while attr_undo.len() > mark {
                        let (key, prev) = attr_undo.pop().unwrap();
                        match prev {
                            Some(previous) => {
                                active_attrs.insert(key, previous);
                            }
                            None => {
                                active_attrs.remove(&key);
                            }
                        }
                    }
                }
                DfsStep::Enter { ct, base } => {
                    if let Some((_, cache)) = &base {
                        Self::check_all_extension(ct, cache)?;
                    }
                    let mark = attr_undo.len();
                    let cache = Arc::new(self.derive_complex_type_cache_indexed(
                        schema,
                        ct,
                        base.as_ref().map(|(c, k)| (*c, &**k)),
                        &mut active_attrs,
                        &mut attr_undo,
                    )?);
                    let _ = ct.cache.set(Arc::clone(&cache));
                    // Resolve any inline complex types that directly derive
                    // from `ct` while `active_attrs` holds `ct`'s attributes.
                    if let Some(inlines) = inline_by_base.get(&(ct as *const ComplexTypeDef)) {
                        for &td in inlines {
                            if let TypeDef::Complex(ict) = &**td {
                                Self::check_all_extension(ict, &cache)?;
                                let imark = attr_undo.len();
                                let icache = Arc::new(self.derive_complex_type_cache_indexed(
                                    schema,
                                    ict,
                                    Some((ct, &*cache)),
                                    &mut active_attrs,
                                    &mut attr_undo,
                                )?);
                                while attr_undo.len() > imark {
                                    let (key, prev) = attr_undo.pop().unwrap();
                                    match prev {
                                        Some(previous) => {
                                            active_attrs.insert(key, previous);
                                        }
                                        None => {
                                            active_attrs.remove(&key);
                                        }
                                    }
                                }
                                attach_inline_cache(td, ict, icache, &mut inline_caches);
                            }
                        }
                    }
                    stack.push(DfsStep::Exit(mark));
                    if let Some(derived_list) = children_by_base.get(&(ct as *const ComplexTypeDef))
                    {
                        for &derived in derived_list {
                            stack.push(DfsStep::Enter {
                                ct: derived,
                                base: Some((ct, Arc::clone(&cache))),
                            });
                        }
                    }
                }
            }
        }

        // Resolve inline complex types with no complex base in `self.types`.
        debug_assert!(active_attrs.is_empty());
        for td in inline_roots {
            if let TypeDef::Complex(ict) = &**td {
                let imark = attr_undo.len();
                let icache = Arc::new(self.derive_complex_type_cache_indexed(
                    schema,
                    ict,
                    None,
                    &mut active_attrs,
                    &mut attr_undo,
                )?);
                while attr_undo.len() > imark {
                    let (key, prev) = attr_undo.pop().unwrap();
                    match prev {
                        Some(previous) => {
                            active_attrs.insert(key, previous);
                        }
                        None => {
                            active_attrs.remove(&key);
                        }
                    }
                }
                attach_inline_cache(td, ict, icache, &mut inline_caches);
            }
        }

        // ct-props-correct 3 (§3.4.6.1). Every named type in an acyclic
        // base chain was visited from a root. An unvisited component is
        // invalid even if no element ever selects it. Recursion through
        // child element declarations is unrelated to base-type derivation.
        if self
            .types
            .values()
            .any(|td| matches!(td, TypeDef::Complex(ct) if ct.cache.get().is_none()))
        {
            return Err(crate::error::XmlError::validation(
                "Complex type derivation cycle detected",
            ));
        }
        self.inline_caches = inline_caches;

        // Phase 4: expand referenced substitution groups.
        self.index_substitution_members(referenced_heads);
        Ok(())
    }

    /// Return `ct`'s validation cache, building it (and, base types first,
    /// the cache of every not-yet-cached type it derives from) when missing.
    ///
    /// The derivation chain is walked with an explicit stack, so a long chain
    /// cannot overflow the call stack, and each type's cache is derived from
    /// its base type's finished cache instead of re-walking the chain. With
    /// `store`, every cache built is attached to its type.
    fn complex_type_cache(
        ct: &ComplexTypeDef,
        types: &QNameMap<TypeDef>,
        store: bool,
    ) -> Arc<ComplexTypeCache> {
        if let Some(cache) = ct.cache.get() {
            return Arc::clone(cache);
        }

        // Walk up to the first cached (or root) type, recording the path.
        let mut path: Vec<&ComplexTypeDef> = vec![ct];
        let mut on_path: HashSet<*const ComplexTypeDef> = HashSet::new();
        on_path.insert(ct as *const ComplexTypeDef);
        let mut base: Option<(&ComplexTypeDef, Arc<ComplexTypeCache>)> = None;
        let mut has_cycle = false;
        while let Some(base_key) = &path[path.len() - 1].base_type {
            let Some(TypeDef::Complex(base_ct)) = types.get(base_key) else {
                break;
            };
            if let Some(cache) = base_ct.cache.get() {
                has_cycle = cache.has_cycle;
                base = Some((base_ct, Arc::clone(cache)));
                break;
            }
            if !on_path.insert(base_ct as *const ComplexTypeDef) {
                has_cycle = true;
                break;
            }
            path.push(base_ct);
        }

        // Build the caches back down the path, base types first.
        for &cur in path.iter().rev() {
            let cache = Arc::new(if has_cycle {
                // Validation stops at the cycle error and reads nothing else.
                ComplexTypeCache::cycle()
            } else {
                Self::derive_complex_type_cache(cur, base.as_ref().map(|(c, k)| (*c, &**k)))
            });
            if store {
                let _ = cur.cache.set(Arc::clone(&cache));
            }
            base = Some((cur, cache));
        }
        match base {
            Some((_, cache)) => cache,
            None => unreachable!("the derivation path always holds `ct`"),
        }
    }

    /// The DFS index `active_attrs` needs time and space linear in local
    /// uses. Checking replacements also walks their type derivations.
    fn derive_complex_type_cache_indexed<'t>(
        &self,
        schema: &Document,
        ct: &'t ComplexTypeDef,
        base: Option<(&'t ComplexTypeDef, &ComplexTypeCache)>,
        active_attrs: &mut crate::fasthash::FastHashMap<ExpandedNameKey<'t>, &'t AttributeDecl>,
        attr_undo: &mut Vec<AttrUndoEntry<'t>>,
    ) -> crate::error::XmlResult<ComplexTypeCache> {
        let content_kind = Self::derive_content_kind(ct, base);
        if let Some((parent, cache)) = base {
            if ct.explicit_simple_content && cache.content_kind != ContentKind::Simple {
                return Err(XmlError::validation(
                    "simpleContent requires a base with simple content",
                ));
            }
            if ct.derived_by_extension == Some(false) {
                if content_kind == ContentKind::Mixed && cache.content_kind != ContentKind::Mixed {
                    return Err(XmlError::validation(
                        "Mixed complex content restriction requires a mixed base type",
                    ));
                }
                if Self::model_emptiable(&ct.content) && !Self::content_emptiable(parent, cache) {
                    return Err(XmlError::validation(
                        "Empty restriction requires an emptiable base content model",
                    ));
                }
                if let Some(wc) = &ct.attribute_wildcard {
                    if !cache
                        .effective_wildcard
                        .as_deref()
                        .is_some_and(|base| super::wildcard::restricts(wc, base))
                    {
                        return Err(XmlError::validation("Attribute wildcard restriction widens namespaces or weakens processContents"));
                    }
                }
            }
        } else if ct.explicit_simple_content && ct.derived_by_extension == Some(false) {
            return Err(XmlError::validation(
                "simpleContent restriction requires a complex base with simple content",
            ));
        } else if !ct.explicit_simple_content && ct.base_type.is_some() {
            return Err(XmlError::validation(
                "complexContent requires a complex base type",
            ));
        }
        let effective_wildcard = Self::derive_effective_wildcard(ct, base);
        let effective_particles = Self::derive_effective_particles(ct, base);

        let effective_attributes = match (base, ct.derived_by_extension) {
            (None, _) | (_, None) => {
                // Clear any inherited map entries if a synthetic type sets
                // `base_type` without `derived_by_extension`.
                if !active_attrs.is_empty() {
                    for (k, v) in active_attrs.drain() {
                        attr_undo.push((k, Some(v)));
                    }
                }
                let mut seen: HashSet<(Option<&'t str>, &'t str)> =
                    HashSet::with_capacity(ct.attributes.len());
                let mut own: Vec<AttributeDecl> = Vec::new();
                for attr in &ct.attributes {
                    let key = (attr.namespace.as_deref(), attr.name.as_str());
                    if seen.insert(key) && !attr.prohibited {
                        let prev = active_attrs.insert(key, attr);
                        attr_undo.push((key, prev));
                        own.push(attr.clone());
                    }
                }
                EffectiveAttrs::root(own)
            }
            // Extension: share base attributes and append only newly declared
            // names, checked in O(1) against `active_attrs`.
            (Some((_, base_cache)), Some(true)) => {
                let base_list = &base_cache.effective_attributes;
                let mut added: Vec<AttributeDecl> = Vec::new();
                for attr in &ct.attributes {
                    if attr.prohibited {
                        continue;
                    }
                    let key = (attr.namespace.as_deref(), attr.name.as_str());
                    use std::collections::hash_map::Entry;
                    match active_attrs.entry(key) {
                        Entry::Vacant(slot) => {
                            slot.insert(attr);
                            attr_undo.push((key, None));
                            added.push(attr.clone());
                        }
                        // A shared attribute group can reach the same use
                        // through both the base and the extension.
                        Entry::Occupied(slot) if Arc::ptr_eq(&slot.get().origin, &attr.origin) => {}
                        Entry::Occupied(_) => {
                            return Err(crate::error::XmlError::validation(format!(
                                "Duplicate attribute use '{}' in extension",
                                attr.name
                            )))
                        }
                    }
                }
                EffectiveAttrs::extend(base_list, added)
            }
            // Restriction: share base attributes and record only this
            // restriction's overrides and prohibition tombstones.
            (Some((_, base_cache)), Some(false)) => {
                let base_list = &base_cache.effective_attributes;
                let mut active_len = base_list.len();
                let mut required_count = base_list.required_count();
                let mut seen: HashSet<(Option<&'t str>, &'t str)> =
                    HashSet::with_capacity(ct.attributes.len());
                let mut delta: Vec<AttributeDecl> = Vec::new();
                for attr in &ct.attributes {
                    let key = (attr.namespace.as_deref(), attr.name.as_str());
                    if !seen.insert(key) {
                        continue;
                    }
                    if let Some(previous) = active_attrs.get(&key) {
                        self.check_attribute_restriction(schema, previous, attr)?;
                    } else if !attr.prohibited {
                        // A new name must have been accepted by the base. A
                        // non-skip wildcard assesses any known declaration.
                        let wc = base_cache
                            .effective_wildcard
                            .as_deref()
                            .filter(|w| w.allows_namespace(key.0))
                            .ok_or_else(|| {
                                XmlError::validation(format!(
                                    "No base wildcard allows attribute '{}' in restriction",
                                    attr.name
                                ))
                            })?;
                        if wc.process_contents != ProcessContents::Skip {
                            if let Some(global) = self.lookup_global_attr(key.0, key.1) {
                                self.check_attribute_restriction(schema, global, attr)?;
                            } else if wc.process_contents == ProcessContents::Strict {
                                return Err(XmlError::validation(format!(
                                    "Strict base wildcard requires a declaration for '{}'",
                                    attr.name
                                )));
                            }
                        }
                    }
                    if attr.prohibited {
                        if let Some(previous) = active_attrs.remove(&key) {
                            attr_undo.push((key, Some(previous)));
                            active_len -= 1;
                            required_count -= usize::from(previous.required);
                            delta.push(attr.clone());
                        }
                    } else {
                        let prev = active_attrs.insert(key, attr);
                        attr_undo.push((key, prev));
                        match prev {
                            Some(previous) => {
                                required_count = required_count - usize::from(previous.required)
                                    + usize::from(attr.required);
                            }
                            None => {
                                active_len += 1;
                                required_count += usize::from(attr.required);
                            }
                        }
                        delta.push(attr.clone());
                    }
                }
                EffectiveAttrs::restrict(base_list, delta, active_len, required_count)
            }
        };

        let has_required_attr = effective_attributes.has_required_attr();
        let has_context_defaults = base.is_some_and(|(_, bc)| bc.has_context_defaults)
            || ct.attributes.iter().any(|attr| {
                if attr.prohibited || attr.required {
                    return false;
                }
                let global = if attr.is_ref {
                    self.lookup_global_attr(attr.namespace.as_deref(), &attr.name)
                } else {
                    None
                };
                let has_val = attr.value_constraint.is_some()
                    || global.and_then(|g| g.value_constraint.as_deref()).is_some();
                if !has_val {
                    return false;
                }
                if attr
                    .inheritable
                    .or_else(|| global.and_then(|g| g.inheritable))
                    == Some(true)
                {
                    return true;
                }
                let ty = &global.unwrap_or(attr).type_ref;
                self.id_kind(ty, self.resolve_type(ty)).is_some()
            });
        let simple_value = self.content_value_kind(ct);
        let may_have_id = simple_value.as_ref().is_some_and(|kind| {
            kind.union.is_some()
                || matches!(
                    kind.item.as_ref().unwrap_or(&kind.base),
                    BuiltInType::ID | BuiltInType::IDREF | BuiltInType::IDREFS
                )
        });
        if let Some(kind) = &simple_value {
            super::facet_resolution::check_facets(
                &ct.simple_facets,
                &kind.base,
                kind.item.as_ref(),
                kind.union.is_some(),
            )?;
        }
        Ok(ComplexTypeCache {
            simple_value,
            may_have_id,
            has_cycle: false,
            assertions: ct.effective_assertions(base.map(|(_, cache)| cache)),
            content_kind,
            effective_attributes,
            has_required_attr,
            has_context_defaults,
            effective_wildcard,
            effective_particles,
            all_min: Self::derive_all_min(ct, base),
            own_particles: OnceLock::new(),
        })
    }

    /// Build the cache of a complex type from the finished cache of its
    /// complex base type (`None` when it has no complex base type), used for
    /// inline complex types and uncached synthetic definitions.
    fn derive_complex_type_cache(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> ComplexTypeCache {
        let effective_wildcard = Self::derive_effective_wildcard(ct, base);
        let effective_particles = Self::derive_effective_particles(ct, base);

        let effective_attributes = match (base, ct.derived_by_extension) {
            (None, _) | (_, None) => {
                let own = Self::dedup_active_attribute_uses(&ct.attributes);
                EffectiveAttrs::root(own)
            }
            // Extension: share base attributes and append only newly declared names.
            (Some((_, base_cache)), Some(true)) => {
                let base_list = &base_cache.effective_attributes;
                if ct.attributes.is_empty() {
                    Arc::clone(base_list)
                } else {
                    let mut seen: HashSet<(Option<&str>, &str)> =
                        HashSet::with_capacity(ct.attributes.len());
                    let mut added: Vec<AttributeDecl> = Vec::new();
                    for attr in &ct.attributes {
                        if attr.prohibited {
                            continue;
                        }
                        let key = (attr.namespace.as_deref(), attr.name.as_str());
                        if seen.insert(key)
                            && base_list
                                .find_attr(attr.namespace.as_deref(), &attr.name)
                                .is_none()
                        {
                            added.push(attr.clone());
                        }
                    }
                    EffectiveAttrs::extend(base_list, added)
                }
            }
            // Restriction: share base attributes and store only overrides/removals.
            (Some((_, base_cache)), Some(false)) => {
                let base_list = &base_cache.effective_attributes;
                if ct.attributes.is_empty() {
                    Arc::clone(base_list)
                } else {
                    let mut active_len = base_list.len();
                    let mut required_count = base_list.required_count();
                    let mut seen: HashSet<(Option<&str>, &str)> =
                        HashSet::with_capacity(ct.attributes.len());
                    let mut delta: Vec<AttributeDecl> = Vec::new();
                    for attr in &ct.attributes {
                        let key = (attr.namespace.as_deref(), attr.name.as_str());
                        if !seen.insert(key) {
                            continue;
                        }
                        let prev = base_list.find_attr(attr.namespace.as_deref(), &attr.name);
                        if attr.prohibited {
                            if let Some(prev_attr) = prev {
                                active_len -= 1;
                                required_count -= usize::from(prev_attr.required);
                                delta.push(attr.clone());
                            }
                        } else {
                            match prev {
                                Some(prev_attr) => {
                                    required_count = required_count
                                        - usize::from(prev_attr.required)
                                        + usize::from(attr.required);
                                }
                                None => {
                                    active_len += 1;
                                    required_count += usize::from(attr.required);
                                }
                            }
                            delta.push(attr.clone());
                        }
                    }
                    EffectiveAttrs::restrict(base_list, delta, active_len, required_count)
                }
            }
        };

        let has_required_attr = effective_attributes.has_required_attr();
        ComplexTypeCache {
            simple_value: None,
            may_have_id: false,
            has_cycle: false,
            assertions: ct.effective_assertions(base.map(|(_, cache)| cache)),
            content_kind: Self::derive_content_kind(ct, base),
            effective_attributes,
            has_required_attr,
            has_context_defaults: true,
            effective_wildcard,
            effective_particles,
            all_min: Self::derive_all_min(ct, base),
            own_particles: OnceLock::new(),
        }
    }

    /// An extension with no local particles inherits the base's content
    /// kind, including empty content even when the merged list is cached.
    fn derive_content_kind(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> ContentKind {
        if let (Some(true), Some((_, cache))) = (ct.derived_by_extension, base) {
            if matches!(ct.content, ContentModel::SimpleContent(_))
                || matches!(&ct.content, ContentModel::Sequence(items, ..) if items.is_empty())
            {
                return cache.content_kind;
            }
        }
        match ct.content {
            _ if ct.mixed || ct.extends_any_type => ContentKind::Mixed,
            ContentModel::Empty => ContentKind::Empty,
            ContentModel::SimpleContent(_) => ContentKind::Simple,
            ContentModel::Any => ContentKind::Mixed,
            _ => ContentKind::ElementOnly,
        }
    }

    #[inline]
    fn derive_effective_wildcard(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> Option<Arc<EffectiveWildcard>> {
        if ct.derived_by_extension == Some(true) {
            // The built-in base has no named cache. Its attribute
            // wildcard is ##any with lax assessment (§3.4.7).
            let any = ct.extends_any_type.then(|| {
                EffectiveWildcard::from_wildcard(&AttributeWildcard {
                    namespace_constraint: NamespaceConstraint::Any,
                    process_contents: ProcessContents::Lax,
                })
            });
            let base_wildcard = any
                .as_ref()
                .or_else(|| base.and_then(|(_, c)| c.effective_wildcard.as_ref()));
            match (base_wildcard, &ct.attribute_wildcard) {
                (Some(base_wc), Some(derived_wc)) => {
                    Some(EffectiveWildcard::extend(base_wc, derived_wc))
                }
                (Some(base_wc), None) => Some(Arc::clone(base_wc)),
                (None, Some(derived_wc)) => Some(EffectiveWildcard::from_wildcard(derived_wc)),
                (None, None) => None,
            }
        } else {
            ct.attribute_wildcard
                .as_ref()
                .map(EffectiveWildcard::from_wildcard)
        }
    }

    /// All Group Limited (§3.8.6.2) prevents nesting an all group
    /// inside an extension sequence. Two all groups may be joined when
    /// their minimum counts agree (§3.9.6.2).
    fn check_all_extension(
        ct: &ComplexTypeDef,
        base: &ComplexTypeCache,
    ) -> crate::error::XmlResult<()> {
        if ct.derived_by_extension != Some(true) || base.content_kind == ContentKind::Empty {
            return Ok(());
        }
        let compatible = match ct.content {
            ContentModel::All(_, min) => base.all_min == Some(min),
            ContentModel::Sequence(..) | ContentModel::Choice(..) => base.all_min.is_none(),
            _ => true,
        };
        if compatible {
            Ok(())
        } else {
            Err(crate::error::XmlError::validation(
                "Extending xs:all requires another xs:all with the same minOccurs",
            ))
        }
    }

    /// §3.4.2, clause 4.2.3.2 joins all-group members into a single
    /// unordered model with the minimum of the extending compositor.
    fn derive_all_min(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> Option<u64> {
        match &ct.content {
            ContentModel::All(_, min) => Some(*min),
            ContentModel::SimpleContent(_) if ct.derived_by_extension == Some(true) => {
                base.and_then(|(_, cache)| cache.all_min)
            }
            _ => None,
        }
    }

    #[inline]
    fn derive_effective_particles(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> Option<Arc<SegList<Particle>>> {
        if ct.derived_by_extension != Some(true) {
            return None;
        }
        // Compatible all groups merge directly. For ordered extensions,
        // only a 1..1 sequence can be flattened into the outer sequence.
        fn as_particles(content: &ContentModel) -> Option<Vec<Particle>> {
            match content {
                ContentModel::Empty => Some(Vec::new()),
                ContentModel::All(items, _)
                | ContentModel::Sequence(items, 1, MaxOccurs::Bounded(1)) => Some(items.clone()),
                ContentModel::Sequence(items, min, max) => Some(vec![Particle {
                    kind: ParticleKind::Sequence(items.clone()),
                    min_occurs: *min,
                    max_occurs: *max,
                }]),
                ContentModel::Choice(items, min, max) => Some(vec![Particle {
                    kind: ParticleKind::Choice(items.clone()),
                    min_occurs: *min,
                    max_occurs: *max,
                }]),
                _ => None,
            }
        }
        let (base_ct, base_cache) = base?;
        let base_particles = match &base_cache.effective_particles {
            Some(merged) => Arc::clone(merged),
            None => base_cache
                .own_particles
                .get_or_init(|| as_particles(&base_ct.content).map(SegList::root))
                .clone()?,
        };
        // With no local compositor the parser retains the base reference.
        // A base that contributed particles has complex content, so an
        // attribute-only extension inherits that exact particle list.
        if matches!(ct.content, ContentModel::SimpleContent(_)) {
            return Some(base_particles);
        }
        let own_particles = as_particles(&ct.content)?;
        Some(SegList::extend(&base_particles, own_particles))
    }

    /// Active (`!prohibited`) attribute uses, keeping only the first use of
    /// each expanded name, in order.
    fn dedup_active_attribute_uses(attrs: &[AttributeDecl]) -> Vec<AttributeDecl> {
        let mut seen: HashSet<(Option<&str>, &str)> = HashSet::with_capacity(attrs.len());
        attrs
            .iter()
            .filter(|a| seen.insert((a.namespace.as_deref(), a.name.as_str())) && !a.prohibited)
            .cloned()
            .collect()
    }

    /// Key of an inline complex type in `XsdValidator::inline_caches`: the
    /// address of its definition inside the `Arc` every user of it shares.
    #[inline]
    pub(super) fn inline_cache_key(ct: &ComplexTypeDef) -> usize {
        ct as *const ComplexTypeDef as usize
    }

    #[inline]
    pub(super) fn lookup_element(&self, ns: Option<&str>, local: &str) -> Option<&ElementDecl> {
        self.elements.get_by_parts(ns, local).map(|(_, v)| v)
    }

    #[inline]
    fn lookup_type(&self, ns: Option<&str>, local: &str) -> Option<&TypeDef> {
        self.types.get_by_parts(ns, local).map(|(_, v)| v)
    }

    #[inline]
    pub(super) fn lookup_global_attr(
        &self,
        ns: Option<&str>,
        local: &str,
    ) -> Option<&AttributeDecl> {
        if ns == Some(XSI_NAMESPACE) {
            return xsi_attribute(local);
        }
        self.global_attributes
            .get_by_parts(ns, local)
            .map(|(_, v)| v)
    }

    #[inline]
    fn effective_validation_threads(&self) -> usize {
        match self.validation_threads {
            0 => validation_worker_threads(),
            n => n,
        }
    }

    /// Validate a document against this schema.
    ///
    /// The root needs a global declaration or an `xsi:type` that resolves to
    /// a governing type. Invalid overrides are reported and validation then
    /// continues against the selected type (XSD 1.1 Part 1 §3.3.4.3).
    ///
    /// Returns an empty vector if no violations were found. Defaults take
    /// part in validation without modifying the DOM. IDs and references
    /// are checked after all descendants have been assessed (§3.3.4.5),
    /// so references may precede their targets.
    ///
    /// Validation reports an error if nested element assessments and
    /// model groups exceed the parser's default depth limit (128 combined).
    /// This also applies to trees constructed directly with the DOM API.
    pub fn validate(&self, doc: &Document) -> Vec<ValidationError> {
        let mut errors = Vec::new();

        let doc_elem = match doc.document_element() {
            Some(e) => e,
            None => {
                errors.push(ValidationError {
                    message: "Document has no root element".to_string(),
                    line: None,
                    column: None,
                });
                return errors;
            }
        };

        // Only the first large run gets a worker team. All descendants
        // and subsequent runs share this per-validation budget.
        let mut state = ValidationState {
            parallel_available: self.effective_validation_threads() >= 2,
            xsi_ns: doc.xsi_namespace_hint(XSI_NAMESPACE),
            ..Default::default()
        };
        self.validate_wildcard_element(
            doc,
            doc_elem,
            &ProcessContents::Strict,
            &mut errors,
            &mut state,
        );
        state.ids.check(doc, &mut errors);
        errors
    }

    /// Check if an element has any child elements (not just text nodes).
    #[inline]
    fn element_has_child_elements(&self, doc: &Document, node: NodeId) -> bool {
        for child in doc.children_iter(node) {
            if doc.node_kind_tag_of(child) == Some(NodeKindTag::Element) {
                return true;
            }
        }
        false
    }

    /// Get a display name for a built-in type (e.g. "xs:string").
    pub(super) fn builtin_type_name(bt: &BuiltInType) -> &'static str {
        match bt {
            BuiltInType::String => "xs:string",
            BuiltInType::Boolean => "xs:boolean",
            BuiltInType::Decimal => "xs:decimal",
            BuiltInType::Float => "xs:float",
            BuiltInType::Double => "xs:double",
            BuiltInType::Integer => "xs:integer",
            BuiltInType::Long => "xs:long",
            BuiltInType::Int => "xs:int",
            BuiltInType::Short => "xs:short",
            BuiltInType::Byte => "xs:byte",
            BuiltInType::NonNegativeInteger => "xs:nonNegativeInteger",
            BuiltInType::PositiveInteger => "xs:positiveInteger",
            BuiltInType::NonPositiveInteger => "xs:nonPositiveInteger",
            BuiltInType::NegativeInteger => "xs:negativeInteger",
            BuiltInType::UnsignedLong => "xs:unsignedLong",
            BuiltInType::UnsignedInt => "xs:unsignedInt",
            BuiltInType::UnsignedShort => "xs:unsignedShort",
            BuiltInType::UnsignedByte => "xs:unsignedByte",
            BuiltInType::DateTime => "xs:dateTime",
            BuiltInType::Date => "xs:date",
            BuiltInType::Time => "xs:time",
            BuiltInType::Duration => "xs:duration",
            BuiltInType::GYear => "xs:gYear",
            BuiltInType::GYearMonth => "xs:gYearMonth",
            BuiltInType::GMonth => "xs:gMonth",
            BuiltInType::GMonthDay => "xs:gMonthDay",
            BuiltInType::GDay => "xs:gDay",
            BuiltInType::HexBinary => "xs:hexBinary",
            BuiltInType::Base64Binary => "xs:base64Binary",
            BuiltInType::AnyURI => "xs:anyURI",
            BuiltInType::QName => "xs:QName",
            BuiltInType::NormalizedString => "xs:normalizedString",
            BuiltInType::Token => "xs:token",
            BuiltInType::Language => "xs:language",
            BuiltInType::Name => "xs:Name",
            BuiltInType::NCName => "xs:NCName",
            BuiltInType::ID => "xs:ID",
            BuiltInType::IDREF => "xs:IDREF",
            BuiltInType::IDREFS => "xs:IDREFS",
            BuiltInType::NMTOKEN => "xs:NMTOKEN",
            BuiltInType::NMTOKENS => "xs:NMTOKENS",
            BuiltInType::NOTATION => "xs:NOTATION",
            BuiltInType::ENTITY => "xs:ENTITY",
            BuiltInType::ENTITIES => "xs:ENTITIES",
            BuiltInType::AnyType => "xs:anyType",
            BuiltInType::AnySimpleType => "xs:anySimpleType",
        }
    }

    /// Resolve an already-fetched `xsi:type` attribute value on an element.
    fn resolve_xsi_type_value(
        &self,
        doc: &Document,
        node: NodeId,
        raw_value: &str,
    ) -> XsiTypeResult<'_> {
        let value = raw_value.trim_matches([' ', '\t', '\n', '\r']);
        if !crate::writer::is_valid_xml_qname(value) {
            return XsiTypeResult::NotFound(value.to_owned());
        }
        let resolver = build_resolver_for_node(doc, node);
        let (ns, local) = match value.split_once(':') {
            Some((prefix, local)) => {
                let Some(uri) = resolver.resolve(prefix).filter(|uri| !uri.is_empty()) else {
                    return XsiTypeResult::NotFound(value.to_owned());
                };
                (Some(uri.as_ref()), local)
            }
            None => (resolver.resolve_default().map(|uri| uri.as_ref()), value),
        };
        if ns == Some(XS_NAMESPACE) {
            if let Some(bt) = parse_builtin_type(local) {
                return XsiTypeResult::BuiltIn(bt);
            }
        }
        // Keep the exact expanded name for derivation checks, even when
        // imported schemas define multiple types with this local name.
        match self.types.get_by_parts(ns, local) {
            Some((key, td)) => XsiTypeResult::Named(key, td),
            None => XsiTypeResult::NotFound(value.to_owned()),
        }
    }

    /// A reference's placeholder cannot establish a derivation relationship.
    fn attribute_declaration<'a>(
        &'a self,
        usage: &'a AttributeDecl,
    ) -> crate::error::XmlResult<&'a AttributeDecl> {
        if !usage.is_ref {
            return Ok(usage);
        }
        self.lookup_global_attr(usage.namespace.as_deref(), &usage.name)
            .ok_or_else(|| {
                crate::error::XmlError::validation(format!(
                    "Unresolved attribute '{}' in restriction",
                    usage.name
                ))
            })
    }

    /// Section 3.4.6.3 clauses 3 and 4. Check the inherited use while it
    /// is still visible, before applying this restriction's cache delta.
    fn check_attribute_restriction(
        &self,
        schema: &Document,
        base: &AttributeDecl,
        attr: &AttributeDecl,
    ) -> crate::error::XmlResult<()> {
        if base.required && !attr.required {
            return Err(crate::error::XmlError::validation(format!(
                "Restriction must keep attribute '{}' required",
                attr.name
            )));
        }
        if attr.prohibited || Arc::ptr_eq(&attr.origin, &base.origin) {
            return Ok(());
        }
        let inherited = self.attribute_declaration(base)?;
        let replacement = self.attribute_declaration(attr)?;
        if !self.type_derives_from(
            &replacement.type_ref,
            &inherited.type_ref,
            None,
            SubstitutionCheck::AttributeRestriction,
        ) {
            return Err(crate::error::XmlError::validation(format!(
                "Invalid type restriction for attribute '{}'",
                attr.name
            )));
        }
        if base.inheritable.or(inherited.inheritable).unwrap_or(false)
            != attr
                .inheritable
                .or(replacement.inheritable)
                .unwrap_or(false)
        {
            return Err(XmlError::validation(format!(
                "Restriction changes inheritable on '{}'",
                attr.name
            )));
        }
        // §3.4.6.4(5.2) compares effective constraints, using each
        // literal's own namespace bindings even across imported schemas.
        if let Some(fixed) = base
            .value_constraint
            .as_deref()
            .or(inherited.value_constraint.as_deref())
            .filter(|v| v.is_fixed)
        {
            let changed = || {
                XmlError::validation(format!(
                    "Restriction must preserve fixed value of '{}'",
                    attr.name
                ))
            };
            let value = attr
                .value_constraint
                .as_deref()
                .or(replacement.value_constraint.as_deref())
                .filter(|v| v.is_fixed)
                .ok_or_else(changed)?;
            if !self.same_constraint_value(
                schema,
                &inherited.type_ref,
                fixed,
                &replacement.type_ref,
                value,
            ) {
                return Err(changed());
            }
        }
        Ok(())
    }

    /// Both literals belong to schema declarations. In particular neither
    /// QName can borrow a prefix binding from the other declaration.
    pub(super) fn same_constraint_value(
        &self,
        schema: &Document,
        base: &TypeRef,
        fixed: &ValueConstraint,
        derived: &TypeRef,
        value: &ValueConstraint,
    ) -> bool {
        let typed = |ty, v: &ValueConstraint| {
            let def = self.resolve_type(ty);
            // §3.3.2.1: mixed content uses xs:string as its effective
            // simple type. Equal lexical text need not mean equal values.
            let kind = self.simple_value_kind(ty, def).or_else(|| {
                if matches!(ty, TypeRef::BuiltIn(BuiltInType::AnyType))
                    || matches!(def, Some(TypeDef::Complex(_)))
                {
                    self.simple_value_kind(&TypeRef::BuiltIn(BuiltInType::String), None)
                } else {
                    None
                }
            })?;
            self.typed_value(
                schema,
                ValueContext::new(schema.root(), Some(v)),
                &v.text,
                &kind,
            )
        };
        typed(base, fixed).is_some_and(|key| typed(derived, value) == Some(key))
    }

    /// Reuse the instance derivation walk for a schema-specified type.
    /// A declaration's final controls membership, block controls actual use.
    pub(super) fn type_substitutable(
        &self,
        ty: &TypeRef,
        head: &ElementDecl,
        check: SubstitutionCheck,
    ) -> bool {
        self.type_derives_from(ty, &head.type_ref, Some(head), check)
    }

    pub(super) fn type_derives_from(
        &self,
        ty: &TypeRef,
        selected: &TypeRef,
        decl: Option<&ElementDecl>,
        check: SubstitutionCheck,
    ) -> bool {
        // A named type cannot derive from a locally declared anonymous
        // type. An inline candidate, however, can derive from a named base.
        let inline_base;
        let (ty, first_step) = if let TypeRef::Inline(td) = ty {
            if let TypeRef::Inline(base) = selected {
                return Arc::ptr_eq(td, base);
            }
            let (extension, base) = match td.as_ref() {
                TypeDef::Simple(st) => (
                    false,
                    st.base_type_ref
                        .clone()
                        .map(|(ns, n)| TypeRef::Named(ns, n))
                        .unwrap_or_else(|| TypeRef::BuiltIn(st.derivation_base().clone())),
                ),
                TypeDef::Complex(ct) => (
                    ct.derived_by_extension == Some(true),
                    match &ct.content {
                        ContentModel::SimpleContent(tr) => tr.as_ref().clone(),
                        _ => ct
                            .base_type
                            .clone()
                            .map(|(ns, n)| TypeRef::Named(ns, n))
                            .unwrap_or(TypeRef::BuiltIn(BuiltInType::AnyType)),
                    },
                ),
            };
            inline_base = base;
            (&inline_base, Some(extension))
        } else {
            (ty, None)
        };
        let candidate = match ty {
            TypeRef::Named(ns, local) => {
                let Some((key, td)) = self.types.get_by_parts(ns.as_deref(), local) else {
                    return false;
                };
                XsiTypeResult::Named(key, td)
            }
            TypeRef::BuiltIn(bt) => XsiTypeResult::BuiltIn(bt.clone()),
            TypeRef::Inline(_) => return false,
        };
        self.check_xsi_type(&candidate, decl, selected, check, first_step)
            .is_ok()
    }

    /// §3.16.6.3 clause 2.2.4 also permits derivation through transitive
    /// members of a union. A facet on the target or any intervening union
    /// closes that path. Keep ordinary derivation available in either case.
    fn check_xsi_type(
        &self,
        override_type: &XsiTypeResult<'_>,
        decl: Option<&ElementDecl>,
        selected: &TypeRef,
        check: SubstitutionCheck,
        first_step: Option<bool>,
    ) -> Result<(), String> {
        let result = self.check_direct_derivation(override_type, decl, selected, check, first_step);
        if result.is_ok()
            || decl.is_some_and(|d| {
                if check == SubstitutionCheck::Affiliation {
                    d.final_restriction
                } else {
                    d.block_restriction
                }
            })
        {
            return result;
        }
        let mut pending = vec![selected];
        let mut seen = HashSet::new();
        while let Some(ty) = pending.pop() {
            let Some(TypeDef::Simple(st)) = self.resolve_type(ty) else {
                continue;
            };
            if st.is_list || !seen.insert(std::ptr::from_ref(st)) {
                continue;
            }
            let Some(members) = self.union_members(st) else {
                continue;
            };
            let mut layer = st;
            while layer.facets.is_empty() {
                let Some(TypeDef::Simple(base)) = layer
                    .base_type_ref
                    .as_ref()
                    .and_then(|name| self.types.get(name))
                else {
                    break;
                };
                layer = base;
            }
            if !layer.facets.is_empty() {
                continue;
            }
            for member in members.iter() {
                if self
                    .check_direct_derivation(override_type, decl, member, check, first_step)
                    .is_ok()
                {
                    return Ok(());
                }
                pending.push(member);
            }
        }
        result
    }

    /// Walk only the steps between the override and the declared type.
    /// Ancestors above the declaration do not participate in its block check.
    fn check_direct_derivation(
        &self,
        override_type: &XsiTypeResult<'_>,
        decl: Option<&ElementDecl>,
        selected: &TypeRef,
        check: SubstitutionCheck,
        first_step: Option<bool>,
    ) -> Result<(), String> {
        let (name, mut current, mut builtin) = match override_type {
            XsiTypeResult::BuiltIn(BuiltInType::NOTATION)
                if check != SubstitutionCheck::AttributeRestriction =>
            {
                return Err("xs:NOTATION cannot be used as the type of an element".to_string());
            }
            XsiTypeResult::BuiltIn(bt) => (Self::builtin_type_name(bt), None, bt),
            XsiTypeResult::Named(key, td) => {
                (key.1.as_str(), Some((*key, *td)), &BuiltInType::AnyType)
            }
            XsiTypeResult::NotFound(name) => return Err(format!("xsi:type '{name}' not found")),
        };
        // For restrictions compare declared types directly. An element's
        // block is checked separately (§3.4.6.4 clauses 4.4 and 4.5).
        let (mut block_ext, mut block_rst) = match decl {
            Some(d) if check == SubstitutionCheck::Affiliation => {
                (d.final_extension, d.final_restriction)
            }
            Some(d) => (d.block_extension, d.block_restriction),
            None if matches!(
                check,
                SubstitutionCheck::AttributeRestriction | SubstitutionCheck::ElementRestriction
            ) =>
            {
                (true, false)
            }
            None => return Ok(()),
        };
        if let Some(TypeDef::Complex(ct)) = self.resolve_type(selected) {
            block_ext |= ct.block_extension;
            block_rst |= ct.block_restriction;
        }
        let invalid = || format!("xsi:type '{name}' is not derived from the declared element type");
        let mut used_ext = first_step == Some(true);
        let mut used_rst = first_step == Some(false);
        if (used_ext && block_ext) || (used_rst && block_rst) {
            return Err(invalid());
        }
        // At most one visit per named type in an acyclic chain.
        for _ in 0..self.types.len() {
            let Some((key, td)) = current else { break };
            if matches!(selected, TypeRef::Named(ns, local) if (&key.0, &key.1) == (ns, local)) {
                return Ok(());
            }
            let extension =
                matches!(td, TypeDef::Complex(ct) if ct.derived_by_extension == Some(true));
            // §3.3.6.3 clause 2.3 compares two sets over the *whole*
            // path. A prohibition seen here can rule out an earlier step.
            // Exclude the member's own type, which is not intermediate.
            if check == SubstitutionCheck::Member && (used_ext || used_rst) {
                if let TypeDef::Complex(ct) = td {
                    block_ext |= ct.block_extension;
                    block_rst |= ct.block_restriction;
                }
            }
            used_ext |= extension;
            used_rst |= !extension;
            if (used_ext && block_ext) || (used_rst && block_rst) {
                let method = if used_ext && block_ext {
                    "extension"
                } else {
                    "restriction"
                };
                return Err(format!("Type substitution blocked by {method}"));
            }
            let base = match td {
                TypeDef::Complex(ct) => {
                    if let ContentModel::SimpleContent(tr) = &ct.content {
                        if let TypeRef::BuiltIn(bt) = tr.as_ref() {
                            builtin = bt;
                        }
                    }
                    ct.base_type.as_ref()
                }
                TypeDef::Simple(st) => {
                    builtin = st.derivation_base();
                    st.base_type_ref.as_ref()
                }
            };
            current = match base {
                Some(key) => Some((key, self.types.get(key).ok_or_else(invalid)?)),
                None => None,
            };
        }
        let TypeRef::BuiltIn(declared) = selected else {
            return Err(invalid());
        };
        if current.is_some() {
            return Err(invalid());
        }
        // Built-in simple types derive by restriction. Walk their direct
        // bases so, for example, xs:int can narrow xs:integer but not vice versa.
        use BuiltInType::*;
        while builtin != declared {
            if block_rst {
                return Err("Type substitution blocked by restriction".to_string());
            }
            builtin = match builtin {
                Byte => &Short,
                Short => &Int,
                Int => &Long,
                Long | NonNegativeInteger | NonPositiveInteger => &Integer,
                Integer => &Decimal,
                NegativeInteger => &NonPositiveInteger,
                PositiveInteger | UnsignedLong => &NonNegativeInteger,
                UnsignedByte => &UnsignedShort,
                UnsignedShort => &UnsignedInt,
                UnsignedInt => &UnsignedLong,
                ID | IDREF | ENTITY => &NCName,
                NCName => &Name,
                Name | Language | NMTOKEN => &Token,
                Token => &NormalizedString,
                NormalizedString => &String,
                AnyType => return Err(invalid()),
                AnySimpleType => &AnyType,
                _ => &AnySimpleType,
            };
        }
        Ok(())
    }

    fn exempt_attribute(ns: Option<&str>, prefix: Option<&str>, local: &str) -> bool {
        (prefix.is_none() && ns.is_none() && local == "xmlns")
            || prefix == Some("xmlns")
            || (ns == Some(XSI_NAMESPACE)
                && matches!(
                    local,
                    "type" | "nil" | "schemaLocation" | "noNamespaceSchemaLocation"
                ))
    }

    fn validate_simple_attributes(doc: &Document, node: NodeId, errors: &mut Vec<ValidationError>) {
        doc.for_each_attribute_full(node, |ns, prefix, local, _| {
            if !Self::exempt_attribute(ns, prefix, local) {
                errors.push(ValidationError {
                    message: format!(
                        "Attribute '{}' is not allowed on an element with simple type",
                        local
                    ),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
        });
    }

    /// Validate a single element against its element declaration.
    ///
    /// This is the main per-element validation entry point. It handles:
    /// 1. Element reference resolution (is_ref → look up global declaration)
    /// 2. Abstract element rejection
    /// 3. `xsi:nil` processing (nillable elements with nil=true must be empty)
    /// 4. `xsi:type` override resolution and type substitution blocking
    /// 5. Type resolution and dispatch to complex/simple content validation
    /// 6. Identity constraint evaluation (key/unique/keyref)
    fn validate_element_impl(
        &self,
        doc: &Document,
        node: NodeId,
        decl: &ElementDecl,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        // If this is an element reference, resolve the actual declaration from the
        // global elements map without cloning (O(1) via pre-stamped index).
        if decl.is_ref {
            if let Some(global_decl) = self
                .elements
                .get_by_index(decl.resolved_ref)
                .or_else(|| self.lookup_element(decl.namespace.as_deref(), &decl.name))
            {
                self.validate_element_impl(doc, node, global_decl, errors, state);
                return;
            }
            let display = decl
                .namespace
                .as_ref()
                .map(|uri| format!("{{{}}}{}", uri, decl.name))
                .unwrap_or_else(|| decl.name.clone());
            errors.push(ValidationError {
                message: format!("Element reference '{}' not found", display),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return;
        }

        // Reject abstract elements: they cannot appear directly in instances
        if decl.is_abstract {
            errors.push(ValidationError {
                message: format!(
                    "Element '{}' is abstract and cannot appear in an instance document",
                    decl.name
                ),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return;
        }

        self.validate_assessed_element(doc, node, Some(decl), errors, state);
    }

    /// The root and elements attributed to non-skip wildcards may have
    /// a governing type even when no declaration exists (§3.3.4.6).
    fn validate_wildcard_element(
        &self,
        doc: &Document,
        node: NodeId,
        mode: &ProcessContents,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        if *mode == ProcessContents::Skip {
            return;
        }
        let Some((ns, _, local)) = doc.element_qname_parts(node) else {
            return;
        };
        if let Some(decl) = self.lookup_element(ns, local) {
            self.validate_element_impl(doc, node, decl, errors, state);
        } else if *mode == ProcessContents::Strict
            && doc.get_attribute_ns(node, XSI_NAMESPACE, "type").is_none()
        {
            errors.push(ValidationError {
                message: format!(
                    "No element declaration found for '{local}' and no xsi:type supplied"
                ),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
        } else {
            self.validate_assessed_element(doc, node, None, errors, state);
        }
    }

    /// Section 3.12.4 tests an untyped, detached copy without children.
    /// Dynamic errors count as false. No copy is needed in the common case
    /// of an element declaration without a type table.
    fn selected_type<'t>(
        doc: &Document,
        node: NodeId,
        decl: &'t ElementDecl,
        state: &ValidationState,
    ) -> &'t TypeRef {
        if decl.alternatives.is_empty() {
            return &decl.type_ref;
        }
        let elem = doc.element(node).unwrap();
        let mut copy = Document::new();
        let context = copy.create_element(elem.name.clone());
        *copy.element_mut(context).unwrap() = elem.clone();
        // The closest eligible ancestor wins unless the element supplies
        // its own attribute of the same expanded name (§3.12.4).
        let host = copy.element_mut(context).unwrap();
        for ((ns, local), value) in state.inherited.iter().rev() {
            if host
                .attributes
                .iter()
                .any(|a| a.name.matches(ns.as_deref(), local))
            {
                continue;
            }
            let name = match ns {
                Some(uri) => crate::dom::QName::with_namespace(uri.clone(), local.clone()),
                None => crate::dom::QName::local(local.clone()),
            };
            host.set_attribute(name, value.clone().into());
        }
        copy.append_child_unchecked(copy.root(), context);
        copy.prepare_xpath();
        copy.detach(context);
        for alt in &decl.alternatives {
            if alt
                .test
                .as_ref()
                .is_none_or(|test| test.evaluate(&copy, context).unwrap_or(false))
            {
                return &alt.ty;
            }
        }
        &decl.type_ref
    }

    fn validate_assessed_element(
        &self,
        doc: &Document,
        node: NodeId,
        decl: Option<&ElementDecl>,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        if !state.enter(doc, node, errors) {
            return;
        }
        self.assess_element(doc, node, decl, errors, state);
        state.depth -= 1;
    }

    fn assess_element(
        &self,
        doc: &Document,
        node: NodeId,
        decl: Option<&ElementDecl>,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        // §3.3.4.1 selects an alternative before xsi:type is checked.
        // An override must narrow that selection, even if the declaration
        // itself permits a broader type.
        let selected = decl.map_or(&TypeRef::BuiltIn(BuiltInType::AnyType), |d| {
            Self::selected_type(doc, node, d, state)
        });
        let constraint = decl.and_then(|d| d.value_constraint.as_deref());
        let mut xsi_type = None;
        let mut nilled = false;
        if let Some(xsi_ns_id) = state.xsi_ns {
            if doc.has_attributes(node) {
                let (xsi_nil_raw, xsi_type_raw) =
                    doc.get_xsi_nil_and_type(node, XSI_NAMESPACE, xsi_ns_id);
                if let Some(value) = xsi_nil_raw {
                    // cvc-elt 3.1: a non-nillable declaration prohibits the
                    // attribute itself, whatever its value.
                    if decl.is_some_and(|d| !d.nillable) {
                        errors.push(ValidationError {
                            message: format!("xsi:nil='{}' on non-nillable element", value),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                    match value.trim_matches([' ', '\t', '\n', '\r']) {
                        "true" | "1" => nilled = decl.is_some_and(|d| d.nillable),
                        "false" | "0" => {}
                        _ => errors.push(ValidationError {
                            message: format!("Invalid xsi:nil value '{}'", value),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        }),
                    }
                }
                if nilled {
                    if constraint.is_some_and(|v| v.is_fixed) {
                        errors.push(ValidationError {
                            message: "Element with a fixed value cannot have xsi:nil='true'"
                                .to_string(),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                    if doc.children_iter(node).any(|c| {
                        doc.node_kind_tag_of(c) == Some(NodeKindTag::Element)
                            || doc.text_content(c).is_some_and(|s| !s.is_empty())
                    }) {
                        errors.push(ValidationError {
                            message: "Element with xsi:nil='true' must have no content".to_string(),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                    // A nilled element still has a type and attribute constraints.
                }

                if let Some(raw_type) = xsi_type_raw {
                    let override_type = self.resolve_xsi_type_value(doc, node, raw_type);
                    if let Err(message) = self.check_xsi_type(
                        &override_type,
                        decl,
                        selected,
                        SubstitutionCheck::Override,
                        None,
                    ) {
                        errors.push(ValidationError {
                            message,
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                        // An invalid or unresolved override leaves the selected type
                        // in force (§3.3.4.3, clause 4).
                    } else {
                        xsi_type = Some(override_type);
                    }
                }
            }
        }

        // cvc-elt 5.1 (§3.3.4.3) counts character information items,
        // including whitespace. Comments and processing instructions do
        // not suppress a default. The effective type must accept the value.
        let supplied = constraint.filter(|_| {
            !nilled
                && !doc
                    .children_iter(node)
                    .any(|c| match doc.node_kind_tag_of(c) {
                        Some(NodeKindTag::Element) => true,
                        Some(NodeKindTag::Text | NodeKindTag::CData) => {
                            doc.text_content(c).is_some_and(|s| !s.is_empty())
                        }
                        _ => false,
                    })
        });

        // Dispatch once for both the declared and overridden type. Fixed
        // values and identity constraints always come from the declaration.
        let builtin_override;
        let overridden = xsi_type.is_some();
        let mut type_ref = selected;
        let type_def = match xsi_type {
            Some(XsiTypeResult::Named(_, td)) => Some(td),
            Some(XsiTypeResult::BuiltIn(bt)) => {
                builtin_override = TypeRef::BuiltIn(bt);
                type_ref = &builtin_override;
                None
            }
            Some(XsiTypeResult::NotFound(_)) => return, // reported by check_xsi_type
            None => match decl {
                Some(d) if d.alternatives.is_empty() && d.resolved_type != UNRESOLVED_INDEX => {
                    self.types.get_by_index(d.resolved_type)
                }
                _ => self.resolve_type(type_ref),
            },
        };

        let before_assessment = errors.len();
        let inherited_start = state.inherited.len();
        let complex_cache = match type_def {
            Some(TypeDef::Complex(ct)) => self.cached_type(ct),
            _ => None,
        };
        // Assertions and identity fields both require the assessed values
        // of the current element and its descendants. Retain the outermost
        // scope across child batches and nested assertions.
        let starts_scope = state.identity.is_none()
            && (decl.is_some_and(|d| !d.identity_constraints.is_empty())
                || complex_cache.is_some_and(|cache| cache.assertions.is_some()));
        if starts_scope {
            state.identity = Some(Box::default());
        }
        if let Some(scope) = &mut state.identity {
            scope.elements.insert(
                node,
                super::identity::AssessedElement {
                    content: None,
                    kind: self.simple_value_kind(type_ref, type_def),
                    nilled,
                    nillable: decl.is_some_and(|d| d.nillable),
                    skip_wildcard_attributes: false,
                    supplied: supplied.cloned().map(Box::new),
                    attributes: None,
                },
            );
        }

        match type_def {
            Some(TypeDef::Complex(ct)) => {
                // Check the governing type after substitution. An abstract
                // declaration type can be overridden by a concrete subtype.
                if ct.is_abstract {
                    errors.push(ValidationError {
                        message: format!(
                            "Complex type '{}' is abstract",
                            ct.name.as_deref().unwrap_or("(anonymous)")
                        ),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
                self.validate_complex_content(
                    doc,
                    node,
                    ct,
                    complex_cache,
                    errors,
                    nilled,
                    supplied,
                    state,
                );
            }
            Some(TypeDef::Simple(st)) => {
                Self::validate_simple_attributes(doc, node, errors);
                if !nilled {
                    // Simple types cannot have child elements
                    if self.element_has_child_elements(doc, node) {
                        let elem_name = doc
                            .element_qname_parts(node)
                            .map(|(_, _, local)| local)
                            .unwrap_or("?");
                        errors.push(ValidationError {
                            message: format!(
                                "Element '{}' has simple type but contains child elements",
                                elem_name
                            ),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                    with_element_value(doc, node, supplied, |text, context| {
                        self.validate_simple_type_value(text, st, doc, context, errors);
                    });
                }
            }
            None => match type_ref {
                TypeRef::BuiltIn(bt) => match bt {
                    BuiltInType::AnyType => {
                        self.validate_any_type(doc, node, errors, state);
                    }
                    _ => {
                        Self::validate_simple_attributes(doc, node, errors);
                        if !nilled {
                            if self.element_has_child_elements(doc, node) {
                                let elem_name = doc
                                    .element_qname_parts(node)
                                    .map(|(_, _, local)| local)
                                    .unwrap_or("?");
                                errors.push(ValidationError {
                                    message: format!(
                                        "Element '{}' has simple type '{:?}' but contains child elements",
                                        elem_name, bt
                                    ),
                                    line: Some(doc.node_line(node)),
                                    column: Some(doc.node_column(node)),
                                });
                            }
                            with_element_value(doc, node, supplied, |text, context| {
                                validate_builtin_value(
                                    text,
                                    bt,
                                    doc,
                                    context,
                                    errors,
                                    self.lenient,
                                );
                            });
                        }
                    }
                },
                TypeRef::Named(ns, name) => {
                    let display = ns
                        .as_ref()
                        .map(|uri| format!("{{{}}}{}", uri, name))
                        .unwrap_or_else(|| name.clone());
                    errors.push(ValidationError {
                        message: format!("Type '{}' not found", display),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
                TypeRef::Inline(_) => {}
            },
        }

        state.inherited.truncate(inherited_start);
        let Some(decl) = decl else {
            // Undeclared intermediates can still contain declared children
            // whose key tables must reach a keyref on an ancestor.
            if let Some(scope) = &mut state.identity {
                self.evaluate_identity_constraints(doc, node, &[], scope, errors);
            }
            if starts_scope {
                state.identity = None;
            }
            return;
        };

        // Check the fixed-value constraint. A simple value is compared in the
        // value space of the declared type, after each side's own whitespace
        // normalization: an xsi:type override may narrow that normalization.
        if let Some(fixed_value) = decl
            .value_constraint
            .as_ref()
            .filter(|v| v.is_fixed && !nilled && supplied.is_none())
        {
            let declared =
                self.simple_value_kind(&decl.type_ref, self.resolve_type(&decl.type_ref));
            let actual = if overridden || !decl.alternatives.is_empty() {
                self.simple_value_kind(type_ref, type_def)
            } else {
                declared.clone()
            };
            // A mixed model may permit the child, but a fixed value
            // requires character-only content. Never compare descendant text.
            if self.element_has_child_elements(doc, node) {
                if actual.is_none() {
                    errors.push(ValidationError {
                        message: format!(
                            "Element '{}' has a fixed value and must not contain child elements",
                            decl.name
                        ),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            } else {
                with_element_text(doc, node, |text| {
                    if !self.fixed_value_matches(
                        doc,
                        ValueContext::new(node, None),
                        text,
                        actual.as_ref(),
                        fixed_value,
                        declared.as_ref(),
                    ) {
                        errors.push(ValidationError {
                            message: format!(
                                "Element '{}' has fixed value '{}' but content is '{}'",
                                decl.name, fixed_value.text, text
                            ),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                });
            }
        }

        // Do not let a selected member create a binding when an outer
        // restriction (or another validity check) rejected the element.
        if !nilled && errors.len() == before_assessment {
            let id_kind = if let Some(cache) = complex_cache {
                if cache.may_have_id {
                    cache.simple_value.clone()
                } else {
                    None
                }
            } else {
                self.id_kind(type_ref, type_def)
            };
            if let Some(kind) = id_kind {
                // Element IDs bind their parent. A validation-root ID
                // contributes a token but has no owner (§3.3.4.5).
                let owner = doc
                    .parent(node)
                    .filter(|p| doc.element_qname_parts(*p).is_some());
                with_element_value(doc, node, supplied, |text, ctx| {
                    self.record_ids(&kind, text, doc, ctx, owner, &mut state.ids);
                });
            }
        }

        // Evaluate identity constraints declared on this element
        if let Some(scope) = &mut state.identity {
            self.evaluate_identity_constraints(
                doc,
                node,
                &decl.identity_constraints,
                scope,
                errors,
            );
        }
        if starts_scope {
            state.identity = None;
        }
    }

    /// The built-in type whose value space a simple value belongs to, its
    /// whiteSpace mode, and the item type when the value is a list. `None`
    /// when the type has no simple value (element-only or mixed content).
    pub(super) fn simple_value_kind(
        &self,
        type_ref: &TypeRef,
        type_def: Option<&TypeDef>,
    ) -> Option<SimpleValueKind> {
        let mut content_ws = WhiteSpaceHandling::Preserve;
        let mut type_ref = type_ref;
        let mut type_def = type_def;
        // Allow an inline type, each named type once, and a terminal built-in.
        for _ in 0..=self.types.len() + 1 {
            match type_def {
                Some(TypeDef::Simple(st)) => {
                    let mut kind = self.simple_kind(st);
                    kind.ws = kind.ws.max(content_ws);
                    return Some(kind);
                }
                Some(TypeDef::Complex(ct)) => {
                    if let Some(cache) = self.cached_type(ct) {
                        // None is also a completed result. Attribute-only
                        // extensions can inherit a non-simple content model
                        // through an arbitrarily long chain of base links.
                        let mut kind = cache.simple_value.clone()?;
                        kind.ws = kind.ws.max(content_ws);
                        return Some(kind);
                    }
                    let ContentModel::SimpleContent(inner) = &ct.content else {
                        return None;
                    };
                    for facet in &ct.simple_facets {
                        if let Facet::WhiteSpace(mode) = facet {
                            content_ws = content_ws.max(*mode);
                        }
                    }
                    type_ref = inner.as_ref();
                    type_def = self.resolve_type(type_ref);
                    if matches!(type_def, Some(TypeDef::Complex(base))
                        if !matches!(base.content, ContentModel::SimpleContent(_)))
                    {
                        return None;
                    }
                }
                None => {
                    let TypeRef::BuiltIn(bt) = type_ref else {
                        return None;
                    };
                    let item = match bt {
                        BuiltInType::AnyType => return None,
                        BuiltInType::NMTOKENS => Some(BuiltInType::NMTOKEN),
                        BuiltInType::IDREFS => Some(BuiltInType::IDREF),
                        BuiltInType::ENTITIES => Some(BuiltInType::ENTITY),
                        _ => None,
                    };
                    return Some(SimpleValueKind {
                        base: bt.clone(),
                        ws: whitespace_for_type(bt).max(content_ws),
                        item,
                        union: None,
                    });
                }
            }
        }
        None
    }

    /// Whether element content equals the declaration's fixed value. `actual`
    /// describes the type the content was validated against and `declared`
    /// the type the fixed value was written for.
    pub(super) fn fixed_value_matches(
        &self,
        doc: &Document,
        context: ValueContext<'_>,
        text: &str,
        actual: Option<&SimpleValueKind>,
        fixed: &ValueConstraint,
        declared: Option<&SimpleValueKind>,
    ) -> bool {
        // Without a simple value on both sides only the text can be compared.
        // With one, equal text is not enough: the two sides may normalize
        // whitespace differently, or bind a prefix to different namespaces.
        let (Some(actual), Some(declared)) = (actual, declared) else {
            return text == fixed.text;
        };
        if actual.union.is_some() || declared.union.is_some() {
            let expected = ValueContext {
                fixed: Some(fixed),
                ..context
            };
            return self
                .typed_value(doc, context, text, actual)
                .is_some_and(|value| {
                    Some(value) == self.typed_value(doc, expected, &fixed.text, declared)
                });
        }
        let (base, item) = (&declared.base, &declared.item);
        let text = apply_whitespace_normalization(text, &actual.ws);
        let fixed_text = apply_whitespace_normalization(&fixed.text, &declared.ws);
        if matches!(
            item.as_ref().unwrap_or(base),
            BuiltInType::QName | BuiltInType::NOTATION
        ) {
            // Compare names in lockstep without materializing either list.
            let resolver = std::cell::LazyCell::new(|| build_resolver_for_node(doc, context.node));
            let left = context.with_resolver(&resolver);
            let right = ValueContext::new(context.node, Some(fixed));
            let mut actual = crate::parser::xml_tokens(&text);
            for expected in crate::parser::xml_tokens(&fixed_text) {
                let Some(name) = right.expanded_name(expected) else {
                    return false;
                };
                if actual.next().and_then(|token| left.expanded_name(token)) != Some(name) {
                    return false;
                }
            }
            return actual.next().is_none();
        }
        match item {
            Some(item) => {
                let (mut left, mut right) = (
                    crate::parser::xml_tokens(&text),
                    crate::parser::xml_tokens(&fixed_text),
                );
                loop {
                    match (left.next(), right.next()) {
                        (None, None) => return true,
                        (Some(a), Some(b)) if builtin_values_equal(a, b, item) => {}
                        _ => return false,
                    }
                }
            }
            None => builtin_values_equal(&text, &fixed_text, base),
        }
    }

    #[inline]
    pub(super) fn resolve_type<'a>(&'a self, type_ref: &'a TypeRef) -> Option<&'a TypeDef> {
        match type_ref {
            TypeRef::Named(ns, name) => self.lookup_type(ns.as_deref(), name),
            TypeRef::Inline(td) => Some(td.as_ref()),
            TypeRef::BuiltIn(_) => None,
        }
    }

    /// Both wildcards of xs:anyType are lax, so known attributes and
    /// descendant declarations still receive their own validation.
    fn validate_any_type(
        &self,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        if !self.global_attributes.is_empty() {
            doc.for_each_attribute_full(node, |ns, prefix, local, value| {
                if !Self::exempt_attribute(ns, prefix, local) {
                    if let Some(decl) = self.lookup_global_attr(ns, local) {
                        self.validate_attribute_use(value, decl, doc, node, errors, state);
                    }
                }
            });
        }
        for child in doc.children_iter(node) {
            self.validate_wildcard_element(doc, child, &ProcessContents::Lax, errors, state);
        }
    }

    pub(super) fn cached_type<'a>(
        &'a self,
        ct: &'a ComplexTypeDef,
    ) -> Option<&'a ComplexTypeCache> {
        ct.cache
            .get()
            .or_else(|| {
                self.inline_caches
                    .get(&Self::inline_cache_key(ct))
                    .map(|(_, c)| c)
            })
            .map(Arc::as_ref)
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_complex_content(
        &self,
        doc: &Document,
        node: NodeId,
        ct: &ComplexTypeDef,
        precomputed: Option<&ComplexTypeCache>,
        errors: &mut Vec<ValidationError>,
        nilled: bool,
        supplied: Option<&ValueConstraint>,
        state: &mut ValidationState,
    ) {
        // Use the precomputed schema cache: on the type itself, or in the
        // validator-owned table for inline types whose cache holds particles.
        // Compute dynamically only for uncached test-constructed
        // ComplexTypeDefs.
        let fallback_cache;
        let cache = match precomputed {
            Some(c) => c,
            None => {
                fallback_cache = Self::complex_type_cache(ct, &self.types, false);
                &fallback_cache
            }
        };

        if cache.has_cycle {
            errors.push(ValidationError {
                message: "Complex type derivation cycle detected".to_string(),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return;
        }

        if let Some(element) = state
            .identity
            .as_mut()
            .and_then(|scope| scope.elements.get_mut(&node))
        {
            element.content = Some(cache.content_kind);
            element.attributes = Some(Arc::clone(&cache.effective_attributes));
            element.skip_wildcard_attributes = cache
                .effective_wildcard
                .as_ref()
                .is_some_and(|wc| wc.process_contents == ProcessContents::Skip);
        }
        let effective_attrs = &*cache.effective_attributes;
        let effective_wildcard = cache.effective_wildcard.as_deref();

        // Single-pass zero-materialization attribute validation.
        if !doc.has_attributes(node) {
            if cache.has_required_attr {
                effective_attrs.for_each_active(|attr_decl| {
                    if attr_decl.required {
                        let display = attr_decl
                            .namespace
                            .as_ref()
                            .map(|uri| format!("{{{}}}{}", uri, attr_decl.name))
                            .unwrap_or_else(|| attr_decl.name.clone());
                        errors.push(ValidationError {
                            message: format!("Required attribute '{}' is missing", display),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                    }
                });
            }
        } else {
            let has_restriction = effective_attrs.has_restriction();
            let req_count = effective_attrs.required_count();
            let use_small_req = has_restriction && cache.has_required_attr && req_count <= 8;
            let mut found_mask: u64 = 0;
            let mut found_wide: Vec<bool> =
                if !has_restriction && cache.has_required_attr && effective_attrs.len() > 64 {
                    vec![false; effective_attrs.len()]
                } else {
                    Vec::new()
                };
            let mut found_req_small: [*const AttributeDecl; 8] = [std::ptr::null(); 8];
            let mut found_req_small_len: usize = 0;
            let mut found_req_names: HashSet<(Option<&str>, &str)> =
                if has_restriction && cache.has_required_attr && !use_small_req {
                    HashSet::with_capacity(req_count.min(16))
                } else {
                    HashSet::new()
                };
            let errors_before_attrs = errors.len();

            doc.for_each_attribute_full(node, |attr_ns, attr_prefix, attr_local, attr_val| {
                // Match against explicit attribute declarations first so schemas
                // that explicitly declare e.g. `p:xmlns` or `xsi:schemaLocation`
                // enforce required presence and datatype validation.
                let matched = if !has_restriction {
                    effective_attrs
                        .find_disjoint_indexed(attr_ns, attr_local)
                        .map(|(idx, decl)| {
                            if idx < 64 {
                                found_mask |= 1u64 << idx;
                            } else if idx < found_wide.len() {
                                found_wide[idx] = true;
                            }
                            decl
                        })
                } else {
                    effective_attrs.find_attr(attr_ns, attr_local).inspect(|decl| {
                        if decl.required {
                            if use_small_req {
                                let ptr = *decl as *const AttributeDecl;
                                if !found_req_small[..found_req_small_len].contains(&ptr)
                                    && found_req_small_len < found_req_small.len()
                                {
                                    found_req_small[found_req_small_len] = ptr;
                                    found_req_small_len += 1;
                                }
                            } else {
                                found_req_names
                                    .insert((decl.namespace.as_deref(), decl.name.as_str()));
                            }
                        }
                    })
                };
                if let Some(attr_decl) = matched {
                    self.validate_attribute_use(attr_val, attr_decl, doc, node, errors, state);
                    return;
                }

                // Only namespace declarations and the four built-in XSI attributes are exempt.
                if Self::exempt_attribute(attr_ns, attr_prefix, attr_local) {
                    return;
                }

                // Unmatched attribute: check wildcard or reject
                if let Some(wildcard) = effective_wildcard {
                    if !wildcard.allows_namespace(attr_ns) {
                        errors.push(ValidationError {
                            message: format!(
                                "Attribute '{}' in namespace '{}' is not allowed by wildcard constraint",
                                attr_local,
                                attr_ns.unwrap_or("(no namespace)")
                            ),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                        return;
                    }
                    match wildcard.process_contents {
                        ProcessContents::Skip => {}
                        ProcessContents::Lax | ProcessContents::Strict => {
                            match self.lookup_global_attr(attr_ns, attr_local) {
                                Some(decl) => {
                                    self.validate_attribute_use(
                                        attr_val,
                                        decl,
                                        doc,
                                        node,
                                        errors,
                                        state,
                                    );
                                }
                                None => {
                                    if wildcard.process_contents == ProcessContents::Strict {
                                        errors.push(ValidationError {
                                            message: format!(
                                                "Attribute '{}' in namespace '{}' has no global declaration (strict processContents)",
                                                attr_local,
                                                attr_ns.unwrap_or("(no namespace)")
                                            ),
                                            line: Some(doc.node_line(node)),
                                            column: Some(doc.node_column(node)),
                                        });
                                    }
                                }
                            }
                        }
                    }
                } else {
                    errors.push(ValidationError {
                        message: format!(
                            "Attribute '{}' is not allowed (no wildcard permits additional attributes)",
                            attr_local,
                        ),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            });

            if cache.has_required_attr {
                let mut missing: Vec<ValidationError> = Vec::new();
                if !has_restriction {
                    let req_mask = effective_attrs.required_mask();
                    if effective_attrs.len() > 64 || (found_mask & req_mask) != req_mask {
                        effective_attrs.for_each_disjoint_indexed(|idx, attr_decl| {
                            if !attr_decl.required {
                                return;
                            }
                            let present = if idx < 64 {
                                (found_mask & (1u64 << idx)) != 0
                            } else {
                                found_wide.get(idx).copied().unwrap_or(false)
                            };
                            if !present {
                                let display = attr_decl
                                    .namespace
                                    .as_ref()
                                    .map(|uri| format!("{{{}}}{}", uri, attr_decl.name))
                                    .unwrap_or_else(|| attr_decl.name.clone());
                                missing.push(ValidationError {
                                    message: format!("Required attribute '{}' is missing", display),
                                    line: Some(doc.node_line(node)),
                                    column: Some(doc.node_column(node)),
                                });
                            }
                        });
                    }
                } else if use_small_req {
                    if found_req_small_len < req_count {
                        effective_attrs.for_each_active(|attr_decl| {
                            if !attr_decl.required {
                                return;
                            }
                            let ptr = attr_decl as *const AttributeDecl;
                            if !found_req_small[..found_req_small_len].contains(&ptr) {
                                let display = attr_decl
                                    .namespace
                                    .as_ref()
                                    .map(|uri| format!("{{{}}}{}", uri, attr_decl.name))
                                    .unwrap_or_else(|| attr_decl.name.clone());
                                missing.push(ValidationError {
                                    message: format!("Required attribute '{}' is missing", display),
                                    line: Some(doc.node_line(node)),
                                    column: Some(doc.node_column(node)),
                                });
                            }
                        });
                    }
                } else if found_req_names.len() < req_count {
                    effective_attrs.for_each_active(|attr_decl| {
                        if !attr_decl.required {
                            return;
                        }
                        if !found_req_names
                            .contains(&(attr_decl.namespace.as_deref(), attr_decl.name.as_str()))
                        {
                            let display = attr_decl
                                .namespace
                                .as_ref()
                                .map(|uri| format!("{{{}}}{}", uri, attr_decl.name))
                                .unwrap_or_else(|| attr_decl.name.clone());
                            missing.push(ValidationError {
                                message: format!("Required attribute '{}' is missing", display),
                                line: Some(doc.node_line(node)),
                                column: Some(doc.node_column(node)),
                            });
                        }
                    });
                }
                if !missing.is_empty() {
                    errors.splice(errors_before_attrs..errors_before_attrs, missing);
                }
            }
        }

        if self.has_context_defaults && cache.has_context_defaults {
            effective_attrs.for_each_active(|attr| {
                let global = if attr.is_ref {
                    self.lookup_global_attr(attr.namespace.as_deref(), &attr.name)
                } else {
                    None
                };
                let Some(value) = attr
                    .value_constraint
                    .as_deref()
                    .or_else(|| global.and_then(|g| g.value_constraint.as_deref()))
                else {
                    return;
                };
                if attr.required
                    || doc
                        .get_attribute_exact(node, attr.namespace.as_deref(), &attr.name)
                        .is_some()
                {
                    return;
                }
                let ty = &global.unwrap_or(attr).type_ref;
                if let Some(kind) = self.id_kind(ty, self.resolve_type(ty)) {
                    self.record_ids(
                        &kind,
                        &value.text,
                        doc,
                        ValueContext::new(node, Some(value)),
                        Some(node),
                        &mut state.ids,
                    );
                }
                if attr
                    .inheritable
                    .or_else(|| global.and_then(|g| g.inheritable))
                    == Some(true)
                {
                    state.inherited.push((
                        (attr.namespace.clone(), attr.name.clone()),
                        value.text.clone(),
                    ));
                }
            });
        }

        if !nilled {
            self.validate_complex_body(doc, node, ct, cache, errors, supplied, state);
        }
        // cvc-complex-type clause 6 also applies to a nilled element.
        if let (Some(tests), Some(scope)) = (&cache.assertions, &state.identity) {
            self.validate_assertions(doc, node, tests, scope, errors);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_complex_body(
        &self,
        doc: &Document,
        node: NodeId,
        ct: &ComplexTypeDef,
        cache: &ComplexTypeCache,
        errors: &mut Vec<ValidationError>,
        supplied: Option<&ValueConstraint>,
        state: &mut ValidationState,
    ) {
        // Inspect direct character children once, excluding comments and PIs.
        // Keep up to 16 child elements on the stack to avoid heap allocation
        // per complex element on typical XML trees.
        let empty = cache.content_kind == ContentKind::Empty;
        let check_text = empty || cache.content_kind == ContentKind::ElementOnly;
        let mut inline_children = [NodeId(0); 16];
        let mut inline_len = 0usize;
        let mut heap_children: Vec<NodeId> = Vec::new();
        // A supplied value must be valid for the governing type (§3.3.4.3).
        // Keep checking particles and attributes after reporting the text.
        let mut bad_text_node = supplied.filter(|_| check_text).map(|_| node);
        for child in doc.children_iter(node) {
            match doc.node_kind_tag_of(child) {
                Some(NodeKindTag::Element) => {
                    if heap_children.is_empty() && inline_len < inline_children.len() {
                        inline_children[inline_len] = child;
                        inline_len += 1;
                    } else {
                        if heap_children.is_empty() {
                            heap_children.reserve(32);
                            heap_children.extend_from_slice(&inline_children);
                        }
                        heap_children.push(child);
                    }
                }
                Some(NodeKindTag::Text | NodeKindTag::CData)
                    if check_text && bad_text_node.is_none() =>
                {
                    if let Some(text) = doc.text_content(child) {
                        if (empty && !text.is_empty())
                            || !text
                                .bytes()
                                .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
                        {
                            bad_text_node = Some(child);
                        }
                    }
                }
                _ => {}
            }
        }
        let child_elements: &[NodeId] = if heap_children.is_empty() {
            &inline_children[..inline_len]
        } else {
            &heap_children
        };
        if empty {
            if !child_elements.is_empty() || bad_text_node.is_some() {
                let message = if bad_text_node.is_some() {
                    "Element should have empty content but contains text"
                } else {
                    "Element should have empty content"
                };
                errors.push(ValidationError {
                    message: message.to_string(),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
            }
            return;
        }
        if let Some(child) = bad_text_node {
            errors.push(ValidationError {
                message: "Non-whitespace text content is not allowed in element-only content"
                    .to_string(),
                line: Some(doc.node_line(child)),
                column: Some(doc.node_column(child)),
            });
        }

        // For extension types, use the precomputed merged particles
        if let Some(ref merged_particles) = cache.effective_particles {
            if let Some(min) = cache.all_min {
                let segments = merged_particles.segments();
                self.validate_all(
                    doc,
                    child_elements,
                    segments.iter(),
                    min,
                    node,
                    errors,
                    state,
                );
                return;
            }
            let consumed = match merged_particles.as_slice() {
                Some(particles) => self.validate_sequence(
                    doc,
                    child_elements,
                    particles,
                    1,
                    &MaxOccurs::Bounded(1),
                    node,
                    errors,
                    state,
                    &[],
                ),
                // Inherited particles are shared with the base types: walk
                // the segments in place instead of flattening them.
                None => {
                    let segments = merged_particles.segments();
                    self.validate_sequence_over(
                        doc,
                        child_elements,
                        segments.iter(),
                        1,
                        &MaxOccurs::Bounded(1),
                        node,
                        errors,
                        state,
                        &[],
                    )
                }
            };
            for &remaining in &child_elements[consumed..] {
                if let Some((_, _, local)) = doc.element_qname_parts(remaining) {
                    errors.push(ValidationError {
                        message: format!("Unexpected element '{}' in sequence", local),
                        line: Some(doc.node_line(remaining)),
                        column: Some(doc.node_column(remaining)),
                    });
                }
            }
            return;
        }

        match &ct.content {
            ContentModel::Empty => {
                if !child_elements.is_empty() {
                    errors.push(ValidationError {
                        message: "Element should have empty content".to_string(),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
            ContentModel::Sequence(particles, min_occurs, max_occurs) => {
                let consumed = self.validate_sequence(
                    doc,
                    child_elements,
                    particles,
                    *min_occurs,
                    max_occurs,
                    node,
                    errors,
                    state,
                    &[],
                );
                for &remaining in &child_elements[consumed..] {
                    if let Some((_, _, local)) = doc.element_qname_parts(remaining) {
                        errors.push(ValidationError {
                            message: format!("Unexpected element '{}' in sequence", local),
                            line: Some(doc.node_line(remaining)),
                            column: Some(doc.node_column(remaining)),
                        });
                    }
                }
            }
            ContentModel::Choice(particles, min_occurs, max_occurs) => {
                let consumed = self.validate_choice(
                    doc,
                    child_elements,
                    particles,
                    *min_occurs,
                    max_occurs,
                    node,
                    errors,
                    state,
                    &[],
                );
                for &remaining in &child_elements[consumed..] {
                    if let Some((_, _, local)) = doc.element_qname_parts(remaining) {
                        errors.push(ValidationError {
                            message: format!("Unexpected element '{}' after choice", local),
                            line: Some(doc.node_line(remaining)),
                            column: Some(doc.node_column(remaining)),
                        });
                    }
                }
            }
            ContentModel::All(particles, min) => {
                self.validate_all(
                    doc,
                    child_elements,
                    particles.iter(),
                    *min,
                    node,
                    errors,
                    state,
                );
            }
            ContentModel::SimpleContent(type_ref) => {
                // Gather only layers with facets. Read and normalize the
                // element text once, after reaching its terminal value type.
                let mut layers = Vec::new();
                if !ct.simple_facets.is_empty() {
                    layers.push(ct);
                }
                let mut current = type_ref.as_ref();
                // Most simpleContent chains resolve in 1-2 hops; track up to 4
                // visited named keys inline before lazily allocating a HashSet.
                let mut seen_small: [Option<(&Option<String>, &String)>; 4] = [None; 4];
                let mut seen_small_len = 0usize;
                let mut seen_wide: Option<HashSet<(&Option<String>, &String)>> = None;
                let failure = loop {
                    if matches!(current, TypeRef::BuiltIn(BuiltInType::AnyType)) {
                        // Attributes were assessed by the effective cache.
                        // The inherited anyType particle is still lax.
                        for &child in child_elements {
                            self.validate_wildcard_element(
                                doc,
                                child,
                                &ProcessContents::Lax,
                                errors,
                                state,
                            );
                        }
                        break None;
                    }
                    if let TypeRef::Named(ns, name) = current {
                        let key = (ns, name);
                        let is_cycle = if let Some(ref mut set) = seen_wide {
                            !set.insert(key)
                        } else if seen_small[..seen_small_len].contains(&Some(key)) {
                            true
                        } else if seen_small_len < seen_small.len() {
                            seen_small[seen_small_len] = Some(key);
                            seen_small_len += 1;
                            false
                        } else {
                            let mut set = HashSet::with_capacity(8);
                            for k in seen_small.into_iter().flatten() {
                                set.insert(k);
                            }
                            set.insert(key);
                            seen_wide = Some(set);
                            false
                        };
                        if is_cycle {
                            break Some("Complex type derivation cycle detected".to_string());
                        }
                    }
                    let terminal = self.resolve_type(current);
                    match (current, terminal) {
                        (TypeRef::BuiltIn(_), _) | (_, Some(TypeDef::Simple(_))) => {
                            if layers.is_empty() {
                                // No complex-type facets: avoid redundant whitespace
                                // normalization and let the terminal validator use its
                                // own fast path (e.g. zero-alloc base64Binary/string).
                                if child_elements.is_empty() {
                                    with_element_value(doc, node, supplied, |text, context| {
                                        if let Some(TypeDef::Simple(st)) = terminal {
                                            self.validate_simple_type_value(
                                                text, st, doc, context, errors,
                                            );
                                        } else if let TypeRef::BuiltIn(bt) = current {
                                            validate_builtin_value(
                                                text,
                                                bt,
                                                doc,
                                                context,
                                                errors,
                                                self.lenient,
                                            );
                                        }
                                    });
                                }
                            } else {
                                let mode = cache
                                    .simple_value
                                    .as_ref()
                                    .map(|k| k.ws)
                                    .or_else(|| self.content_value_kind(ct).map(|k| k.ws))
                                    .unwrap_or(WhiteSpaceHandling::Preserve);
                                with_element_value(doc, node, supplied, |text, context| {
                                    let text = apply_whitespace_normalization(text, &mode);
                                    for layer in layers {
                                        self.check_content_facets(
                                            layer, &text, doc, context, errors,
                                        );
                                    }
                                    if !child_elements.is_empty() {
                                        return;
                                    }
                                    if let Some(TypeDef::Simple(st)) = terminal {
                                        self.validate_simple_type_value(
                                            &text, st, doc, context, errors,
                                        );
                                    } else if let TypeRef::BuiltIn(bt) = current {
                                        validate_builtin_value(
                                            &text,
                                            bt,
                                            doc,
                                            context,
                                            errors,
                                            self.lenient,
                                        );
                                    }
                                });
                            }
                            break (!child_elements.is_empty()).then(|| {
                                "Simple content must not contain child elements".to_string()
                            });
                        }
                        (_, Some(TypeDef::Complex(base))) => match &base.content {
                            ContentModel::SimpleContent(base_ref) => {
                                if !base.simple_facets.is_empty() {
                                    layers.push(base);
                                }
                                current = base_ref.as_ref();
                            }
                            // An inherited all group keeps its unordered semantics.
                            ContentModel::All(particles, min) => {
                                self.validate_all(
                                    doc,
                                    child_elements,
                                    particles.iter(),
                                    *min,
                                    node,
                                    errors,
                                    state,
                                );
                                break None;
                            }
                            _ => break None,
                        },
                        _ => {
                            let message = match current {
                                TypeRef::Named(ns, name) => {
                                    let display = ns.as_ref().map_or_else(
                                        || name.clone(),
                                        |uri| format!("{{{uri}}}{name}"),
                                    );
                                    format!("Type '{display}' not found")
                                }
                                _ => "Simple content value type could not be resolved".to_string(),
                            };
                            break Some(message);
                        }
                    }
                };
                if let Some(message) = failure {
                    errors.push(ValidationError {
                        message,
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            }
            ContentModel::Any => {}
        }
    }

    /// Find a global element declaration by local name and namespace (zero-alloc).
    #[inline]
    fn find_global_element(&self, name: &str, ns: Option<&str>) -> Option<&ElementDecl> {
        self.lookup_element(ns, name)
    }

    /// Check if an instance element matches a declared element or is a member of
    /// its substitution group (zero-alloc).
    #[inline]
    fn element_matches_with_substitution(
        &self,
        elem_name: &str,
        elem_ns: Option<&str>,
        decl: &ElementDecl,
    ) -> Option<&ElementDecl> {
        // A same-named local declaration is never a substitution head.
        if !decl.is_ref {
            return None;
        }
        let (_, members) = self
            .substitution_groups
            .get_by_parts(decl.namespace.as_deref(), &decl.name)?;
        if members
            .iter()
            .any(|m| m.1 == elem_name && m.0.as_deref() == elem_ns)
        {
            return self.find_global_element(elem_name, elem_ns);
        }
        None
    }

    /// Handle one bounded chunk. An unstarted worker uses the same path
    /// on the caller, including inherited attributes and identity records.
    fn validate_chunk(
        &self,
        doc: &Document,
        jobs: &[(NodeId, &ElementDecl)],
        inherited: &[(QNameKey, String)],
        collect_identity: bool,
        xsi_ns: Option<Option<u16>>,
        depth: usize,
    ) -> ChunkResult {
        let mut worker = ValidationState {
            depth,
            xsi_ns,
            identity: collect_identity.then(Box::default),
            inherited: inherited.to_vec(),
            ..Default::default()
        };
        let mut errors = Vec::new();
        for &(child, decl) in jobs {
            self.validate_element_impl(doc, child, decl, &mut errors, &mut worker);
        }
        (errors, worker)
    }

    /// Keep a single scoped team for all batches in a run. At most one
    /// chunk per worker is in flight, and the same buffers are recycled.
    fn flush_matched_batch<'env>(
        &'env self,
        doc: &'env Document,
        jobs: &mut Jobs<'env>,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
        team: &mut ValidationTeam<'_, 'env>,
    ) {
        if jobs.is_empty() {
            return;
        }
        if jobs.len() < PARALLEL_VALIDATE_THRESHOLD || !(team.active || state.parallel_available) {
            for (child, decl) in jobs.drain(..) {
                self.validate_element_impl(doc, child, decl, errors, state);
            }
            return;
        }
        #[cfg(test)]
        PARALLEL_BATCHES.with(|c| c.set(c.get() + 1));
        let n_threads = self.effective_validation_threads();
        let collect_identity = state.identity.is_some();
        let xsi_ns = state.xsi_ns;
        let depth = state.depth;
        if !team.active {
            let scope = team.scope.expect("only a parallel run can queue jobs");
            state.parallel_available = false;
            team.active = true;
            for _ in 0..n_threads.min(jobs.len()) {
                let (send, input) = std::sync::mpsc::channel::<Jobs<'env>>();
                let (output, receive) = std::sync::mpsc::channel();
                let inherited = state.inherited.clone();
                let spawned = spawn_validation_worker(scope, move || {
                    while let Ok(chunk) = input.recv() {
                        let result = self.validate_chunk(
                            doc,
                            &chunk,
                            &inherited,
                            collect_identity,
                            xsi_ns,
                            depth,
                        );
                        if output.send((chunk, result)).is_err() {
                            break;
                        }
                    }
                });
                if spawned.is_err() {
                    // Do not retry failed spawns on every subsequent batch.
                    break;
                }
                team.workers.push(ValidationWorker {
                    send,
                    receive,
                    buffer: Vec::new(),
                });
            }
        }
        let size = jobs.len().div_ceil(n_threads);
        let chunks = jobs.chunks(size);
        for (worker, chunk) in team.workers.iter_mut().zip(chunks.clone()) {
            worker.buffer.extend_from_slice(chunk);
            worker
                .send
                .send(std::mem::take(&mut worker.buffer))
                .expect("XSD validation worker exited");
        }
        // Unstarted chunks form a suffix. Run it concurrently with the
        // worker prefix and merge both in document order.
        let local: Vec<_> = chunks
            .clone()
            .skip(team.workers.len())
            .map(|chunk| {
                self.validate_chunk(
                    doc,
                    chunk,
                    &state.inherited,
                    collect_identity,
                    xsi_ns,
                    depth,
                )
            })
            .collect();
        let parallel = team.workers.iter_mut().take(chunks.len()).map(|worker| {
            let (mut buffer, result) = worker
                .receive
                .recv()
                .expect("XSD validation worker panicked");
            buffer.clear();
            worker.buffer = buffer;
            result
        });
        for (chunk_errs, worker) in parallel.chain(local) {
            state.ids.merge(worker.ids);
            if let (Some(scope), Some(chunk)) = (&mut state.identity, worker.identity) {
                scope.elements.extend(chunk.elements);
                scope.tables.extend(chunk.tables);
            }
            errors.extend(chunk_errs);
        }
        jobs.clear();
    }

    /// Append reachable first terms. Return whether the whole suffix
    /// can be skipped to reach a repetition or enclosing group.
    fn collect_starts<'a>(
        particles: impl Iterator<Item = &'a Particle>,
        out: &mut Vec<&'a Particle>,
    ) -> bool {
        for p in particles {
            super::attribution::first_terms(p, out);
            if !Self::particle_is_nullable(p) {
                return false;
            }
        }
        true
    }

    /// A reachable element or substitution member takes priority over a wildcard.
    fn matches_explicit(&self, terms: &[&Particle], ns: Option<&str>, local: &str) -> bool {
        terms.iter().any(|term| {
            matches!(&term.kind, ParticleKind::Element(d)
                if (d.name == local && d.namespace.as_deref() == ns)
                || self.element_matches_with_substitution(local, ns, d).is_some())
        })
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn validate_sequence(
        &self,
        doc: &Document,
        children: &[NodeId],
        particles: &[Particle],
        compositor_min: u64,
        compositor_max: &MaxOccurs,
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
        continuation: &[&Particle],
    ) -> usize {
        self.validate_sequence_over(
            doc,
            children,
            particles.iter(),
            compositor_min,
            compositor_max,
            parent,
            errors,
            state,
            continuation,
        )
    }

    /// `validate_sequence` over any re-iterable run of particles, so the
    /// merged content of an extension type can be validated straight from the
    /// particle segments it shares with its base types.
    #[allow(clippy::too_many_arguments)]
    fn validate_sequence_over<'p, I>(
        &'p self,
        doc: &Document,
        children: &[NodeId],
        particles: I,
        compositor_min: u64,
        compositor_max: &MaxOccurs,
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
        continuation: &[&'p Particle],
    ) -> usize
    where
        I: Iterator<Item = &'p Particle> + Clone,
    {
        if !state.enter(doc, parent, errors) {
            return 0;
        }
        let max_reps = match compositor_max {
            MaxOccurs::Bounded(n) => *n,
            MaxOccurs::Unbounded => u64::MAX,
        };

        let mut child_idx = 0;
        let mut seq_reps = 0u64;
        let mut spare_reps = 0u64;
        // A run can cross a repetition boundary when all other particles
        // can be skipped. Test once per sequence, never once per child.
        let can_split = max_reps > 1
            && particles
                .clone()
                .filter(|p| !Self::particle_is_nullable(p))
                .take(2)
                .count()
                == 1;
        // One job buffer and one continuation buffer reused across iterations
        // of this sequence so short runs and nested compositors do not reallocate.
        let mut jobs: Vec<(NodeId, &ElementDecl)> = Vec::new();
        let mut following_buf: Vec<&'p Particle> = Vec::new();

        'outer: while seq_reps < max_reps {
            // At a repetition boundary even a required leading wildcard
            // can be bypassed if the whole group may finish here.
            if seq_reps.saturating_add(spare_reps) >= compositor_min && !continuation.is_empty() {
                if let Some((ns, _, local)) = children
                    .get(child_idx)
                    .and_then(|&id| doc.element_qname_parts(id))
                {
                    if self.matches_explicit(continuation, ns, local) {
                        break;
                    }
                }
            }
            let start_idx = child_idx;

            let mut remaining = particles.clone();
            while let Some(particle) = remaining.next() {
                // Preserve nested choice batching unless a run can cross
                // a repetition boundary in this sequence.
                let particle = if can_split {
                    Self::unwrap_singleton(particle)
                } else {
                    particle
                };
                let mut count = 0u64;
                let max = match particle.max_occurs {
                    MaxOccurs::Bounded(n) => n,
                    MaxOccurs::Unbounded => u64::MAX,
                };

                // A sole required term can fill several repetitions. Take
                // the fewest needed now and retain the other feasible
                // partitions for the minimum and continuation checks.
                let split = can_split
                    && particle.min_occurs > 0
                    && max > particle.min_occurs
                    && seq_reps + 1 < max_reps;
                let following_terms = || {
                    let mut starts = Vec::new();
                    if !Self::collect_starts(remaining.clone(), &mut starts) {
                        return starts;
                    }
                    if seq_reps + 1 < max_reps {
                        Self::collect_starts(particles.clone(), &mut starts);
                    }
                    if (seq_reps + 1).saturating_add(spare_reps) >= compositor_min
                        || particles.clone().all(Self::particle_is_nullable)
                    {
                        starts.extend_from_slice(continuation);
                    }
                    starts
                };

                match &particle.kind {
                    ParticleKind::Element(decl) => {
                        let match_child = |child| {
                            let (ns, _, local) = doc.element_qname_parts(child)?;
                            if local == decl.name && ns == decl.namespace.as_deref() {
                                Some(decl)
                            } else {
                                self.element_matches_with_substitution(local, ns, decl)
                            }
                        };
                        let max = if split {
                            let run = Self::matching_run(
                                &children[child_idx..],
                                particle.min_occurs,
                                max,
                                max_reps - seq_reps,
                                |child| match_child(child).is_some(),
                            );
                            seq_reps += run.reps - 1;
                            spare_reps = spare_reps.saturating_add(run.spare);
                            run.take
                        } else {
                            max
                        };
                        let batch = state.parallel_available
                            && max >= PARALLEL_VALIDATE_THRESHOLD as u64
                            && children.len().saturating_sub(child_idx)
                                >= PARALLEL_VALIDATE_THRESHOLD;
                        #[cfg(test)]
                        if batch {
                            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
                        }
                        with_validation_team(batch, |team| {
                            while child_idx < children.len() && count < max {
                                let child = children[child_idx];
                                let Some(matched) = match_child(child) else {
                                    break;
                                };
                                if batch {
                                    jobs.push((child, matched));
                                    if jobs.len() == PARALLEL_VALIDATE_MAX_BATCH {
                                        self.flush_matched_batch(
                                            doc, &mut jobs, errors, state, team,
                                        );
                                    }
                                } else {
                                    self.validate_element_impl(doc, child, matched, errors, state);
                                }
                                count += 1;
                                child_idx += 1;
                            }
                            self.flush_matched_batch(doc, &mut jobs, errors, state, team);
                        });
                        if count < particle.min_occurs {
                            if seq_reps.saturating_add(spare_reps) >= compositor_min
                                && child_idx == start_idx
                            {
                                break 'outer;
                            }
                            errors.push(ValidationError {
                                message: format!(
                                    "Expected at least {} occurrence(s) of element '{}', found {}",
                                    particle.min_occurs, decl.name, count
                                ),
                                line: Some(doc.node_line(parent)),
                                column: Some(doc.node_column(parent)),
                            });
                            break 'outer;
                        }
                    }
                    ParticleKind::Sequence(sub_particles) | ParticleKind::Choice(sub_particles) => {
                        let before = errors.len();
                        let validate = match particle.kind {
                            ParticleKind::Sequence(_) => Self::validate_sequence,
                            _ => Self::validate_choice,
                        };
                        let following: &[&'p Particle] =
                            if remaining.clone().next().is_none() && seq_reps + 1 >= max_reps {
                                if (seq_reps + 1).saturating_add(spare_reps) >= compositor_min
                                    || particles.clone().all(Self::particle_is_nullable)
                                {
                                    continuation
                                } else {
                                    &[]
                                }
                            } else {
                                following_buf.clear();
                                if Self::collect_starts(remaining.clone(), &mut following_buf) {
                                    if seq_reps + 1 < max_reps {
                                        Self::collect_starts(particles.clone(), &mut following_buf);
                                    }
                                    if (seq_reps + 1).saturating_add(spare_reps) >= compositor_min
                                        || particles.clone().all(Self::particle_is_nullable)
                                    {
                                        following_buf.extend_from_slice(continuation);
                                    }
                                }
                                &following_buf
                            };
                        let consumed = validate(
                            self,
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            particle.min_occurs,
                            &particle.max_occurs,
                            parent,
                            errors,
                            state,
                            following,
                        );
                        // A failed probe for an optional repetition belongs to the
                        // following particle. Never discard errors after a match.
                        if consumed == 0
                            && child_idx == start_idx
                            && seq_reps.saturating_add(spare_reps) >= compositor_min
                            && errors.len() > before
                        {
                            errors.truncate(before);
                            break 'outer;
                        }
                        child_idx += consumed;
                    }
                    ParticleKind::Any {
                        namespace_constraint,
                        process_contents,
                    } => {
                        // §3.9.4.3 gives an eligible element precedence over
                        // a wildcard. Look through nullable intervening groups.
                        let mut starts = Vec::new();
                        let max = if split {
                            let mut suffix = Vec::new();
                            let mut prefix = Vec::new();
                            Self::collect_starts(remaining.clone(), &mut suffix);
                            Self::collect_starts(particles.clone(), &mut prefix);
                            let left = max_reps - seq_reps;
                            let mut matched = 0u64;
                            let run = Self::matching_run(
                                &children[child_idx..],
                                particle.min_occurs,
                                max,
                                left,
                                |child| {
                                    let Some((ns, _, local)) = doc.element_qname_parts(child)
                                    else {
                                        return false;
                                    };
                                    if !wildcard_allows_namespace(namespace_constraint, ns) {
                                        return false;
                                    }
                                    if let Some((fewest, most)) =
                                        Self::partitions(matched, particle.min_occurs, max, left)
                                    {
                                        if matched > 0
                                            && (self.matches_explicit(&suffix, ns, local)
                                                || fewest < left
                                                    && self.matches_explicit(&prefix, ns, local)
                                                || (seq_reps + most).saturating_add(spare_reps)
                                                    >= compositor_min
                                                    && self.matches_explicit(
                                                        continuation,
                                                        ns,
                                                        local,
                                                    ))
                                        {
                                            return false;
                                        }
                                    }
                                    matched += 1;
                                    true
                                },
                            );
                            seq_reps += run.reps - 1;
                            spare_reps = spare_reps.saturating_add(run.spare);
                            run.take
                        } else {
                            if particle.min_occurs < max {
                                starts = following_terms();
                            }
                            max
                        };
                        while child_idx < children.len() && count < max {
                            let child = children[child_idx];
                            let Some((elem_ns, _, local)) = doc.element_qname_parts(child) else {
                                break;
                            };
                            if count >= particle.min_occurs
                                && self.matches_explicit(&starts, elem_ns, local)
                            {
                                break;
                            }
                            if wildcard_allows_namespace(namespace_constraint, elem_ns) {
                                self.validate_wildcard_element(
                                    doc,
                                    child,
                                    process_contents,
                                    errors,
                                    state,
                                );
                                count += 1;
                                child_idx += 1;
                            } else {
                                break;
                            }
                        }
                        if count < particle.min_occurs {
                            if seq_reps.saturating_add(spare_reps) >= compositor_min
                                && child_idx == start_idx
                            {
                                break 'outer;
                            }
                            errors.push(ValidationError {
                                message: format!(
                                    "Expected at least {} element(s) matching wildcard, found {}",
                                    particle.min_occurs, count
                                ),
                                line: Some(doc.node_line(parent)),
                                column: Some(doc.node_column(parent)),
                            });
                            break 'outer;
                        }
                    }
                }
            }

            seq_reps += 1;

            if child_idx == start_idx {
                break;
            }

            if child_idx >= children.len() {
                break;
            }
        }

        // Empty repetitions can satisfy the remainder without looping up to
        // minOccurs, even when the last child was just consumed.
        if seq_reps.saturating_add(spare_reps) < compositor_min
            && !particles.clone().all(Self::particle_is_nullable)
        {
            errors.push(ValidationError {
                message: format!(
                    "Sequence must occur at least {} time(s), found {}",
                    compositor_min, seq_reps
                ),
                line: Some(doc.node_line(parent)),
                column: Some(doc.node_column(parent)),
            });
        }

        state.depth -= 1;
        child_idx
    }

    /// A 1..1 wrapper with one member contributes no extra choice of
    /// partition. Keep the member's own bounds, including any gaps.
    fn unwrap_singleton(mut p: &Particle) -> &Particle {
        while matches!((p.min_occurs, p.max_occurs), (1, MaxOccurs::Bounded(1))) {
            match &p.kind {
                ParticleKind::Sequence(ps) | ParticleKind::Choice(ps) if ps.len() == 1 => {
                    p = &ps[0]
                }
                _ => break,
            }
        }
        p
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_choice(
        &self,
        doc: &Document,
        children: &[NodeId],
        particles: &[Particle],
        compositor_min: u64,
        compositor_max: &MaxOccurs,
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
        continuation: &[&Particle],
    ) -> usize {
        let max_reps = match compositor_max {
            MaxOccurs::Bounded(n) => *n,
            MaxOccurs::Unbounded => u64::MAX,
        };

        // Use the same matcher in both modes. Flush pending child jobs
        // before reporting a structural error to preserve document order.
        let batch_elements = state.parallel_available
            && children.len() >= PARALLEL_VALIDATE_THRESHOLD
            && particles
                .iter()
                .all(|p| matches!(p.kind, ParticleKind::Element(_)));
        #[cfg(test)]
        if batch_elements {
            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
        }
        with_validation_team(batch_elements, |team| {
            self.validate_choice_run(
                doc,
                children,
                particles,
                compositor_min,
                max_reps,
                parent,
                errors,
                state,
                continuation,
                team,
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_choice_run<'env>(
        &'env self,
        doc: &'env Document,
        children: &[NodeId],
        particles: &'env [Particle],
        compositor_min: u64,
        max_reps: u64,
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
        continuation: &[&Particle],
        team: &mut ValidationTeam<'_, 'env>,
    ) -> usize {
        if !state.enter(doc, parent, errors) {
            return 0;
        }
        let batch_elements = team.scope.is_some();
        // A competing wildcard can itself be nested in a group. Choose
        // the branch whose first element matches before trying any wildcard.
        // Only collect first terms when at least one branch can start with a wildcard.
        let mut elements = Vec::new();
        let mut has_wildcard = false;
        if Self::particles_have_first_wildcard(particles) {
            let mut starts = Vec::new();
            for (index, p) in particles.iter().enumerate() {
                super::attribution::first_terms(p, &mut starts);
                for first in starts.drain(..) {
                    match &first.kind {
                        ParticleKind::Element(d) => elements.push((index, d)),
                        ParticleKind::Any { .. } => has_wildcard = true,
                        _ => unreachable!(),
                    }
                }
            }
        }
        let preferred = |ns: Option<&str>, local: &str| {
            if !has_wildcard {
                return None;
            }
            elements.iter().find_map(|(index, d)| {
                ((d.name == local && d.namespace.as_deref() == ns)
                    || self
                        .element_matches_with_substitution(local, ns, d)
                        .is_some())
                .then_some(*index)
            })
        };
        let mut jobs = Vec::new();
        let mut child_idx = 0;
        let mut choice_reps = 0u64;
        // A run of children matching one alternative is split over as few
        // repetitions as possible. `spare_reps` counts how many more the
        // same runs could be split into, so the choice's own minOccurs can
        // still be met.
        let mut spare_reps = 0u64;

        let nullable = Self::choice_is_nullable(particles);
        while choice_reps < max_reps && child_idx < children.len() {
            let current_child = children[child_idx];
            let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(current_child) else {
                break;
            };

            let mut matched_any = false;

            let can_finish =
                |reps: u64| reps.saturating_add(spare_reps) >= compositor_min || nullable;
            let selected = preferred(elem_ns, elem_local);
            if selected.is_none()
                && can_finish(choice_reps)
                && self.matches_explicit(continuation, elem_ns, elem_local)
            {
                break;
            }
            for (index, p) in particles.iter().enumerate() {
                if selected.is_some_and(|i| i != index) {
                    continue;
                }
                let p = Self::unwrap_singleton(p);
                if matches!(p.max_occurs, MaxOccurs::Bounded(0)) {
                    continue;
                }
                match &p.kind {
                    ParticleKind::Element(decl) => {
                        let direct =
                            decl.name == elem_local && elem_ns == decl.namespace.as_deref();
                        let subst_decl = if !direct {
                            self.element_matches_with_substitution(elem_local, elem_ns, decl)
                        } else {
                            None
                        };
                        if direct || subst_decl.is_some() {
                            let max = match p.max_occurs {
                                MaxOccurs::Bounded(n) => n,
                                MaxOccurs::Unbounded => u64::MAX,
                            };
                            let first_matched = if direct { decl } else { subst_decl.unwrap() };
                            let match_child = |child: NodeId| {
                                let (cns, _, clocal) = doc.element_qname_parts(child)?;
                                if clocal == decl.name && cns == decl.namespace.as_deref() {
                                    Some(decl)
                                } else {
                                    self.element_matches_with_substitution(clocal, cns, decl)
                                }
                            };
                            let remaining_reps = max_reps - choice_reps;
                            let mut count = 0u64;
                            let (reps, spare) = if p.min_occurs == 1 && max == 1 {
                                // Fast path: each matching child is strictly 1 repetition.
                                let mut next_matched = Some(first_matched);
                                while count < remaining_reps {
                                    let Some(matched) = next_matched else {
                                        break;
                                    };
                                    let child = children[child_idx];
                                    if batch_elements && (state.parallel_available || team.active) {
                                        jobs.push((child, matched));
                                        if jobs.len() == PARALLEL_VALIDATE_MAX_BATCH {
                                            self.flush_matched_batch(
                                                doc, &mut jobs, errors, state, team,
                                            );
                                        }
                                    } else {
                                        self.validate_element_impl(
                                            doc, child, matched, errors, state,
                                        );
                                    }
                                    child_idx += 1;
                                    count += 1;
                                    next_matched = if child_idx < children.len() {
                                        match_child(children[child_idx])
                                    } else {
                                        None
                                    };
                                }
                                (count, 0u64)
                            } else if remaining_reps == 1 {
                                // Fast path: only 1 repetition of the choice remains.
                                let mut next_matched = Some(first_matched);
                                while count < max {
                                    let Some(matched) = next_matched else {
                                        break;
                                    };
                                    let child = children[child_idx];
                                    if batch_elements && (state.parallel_available || team.active) {
                                        jobs.push((child, matched));
                                        if jobs.len() == PARALLEL_VALIDATE_MAX_BATCH {
                                            self.flush_matched_batch(
                                                doc, &mut jobs, errors, state, team,
                                            );
                                        }
                                    } else {
                                        self.validate_element_impl(
                                            doc, child, matched, errors, state,
                                        );
                                    }
                                    child_idx += 1;
                                    count += 1;
                                    next_matched = if child_idx < children.len() {
                                        match_child(children[child_idx])
                                    } else {
                                        None
                                    };
                                }
                                (1u64, 0u64)
                            } else {
                                let run = Self::matching_run(
                                    &children[child_idx..],
                                    p.min_occurs,
                                    max,
                                    remaining_reps,
                                    |child| match_child(child).is_some(),
                                );
                                while count < run.take {
                                    let child = children[child_idx];
                                    let Some(matched) = match_child(child) else {
                                        break;
                                    };
                                    if batch_elements && (state.parallel_available || team.active) {
                                        jobs.push((child, matched));
                                        if jobs.len() == PARALLEL_VALIDATE_MAX_BATCH {
                                            self.flush_matched_batch(
                                                doc, &mut jobs, errors, state, team,
                                            );
                                        }
                                    } else {
                                        self.validate_element_impl(
                                            doc, child, matched, errors, state,
                                        );
                                    }
                                    child_idx += 1;
                                    count += 1;
                                }
                                (run.reps, run.spare)
                            };
                            if count < p.min_occurs {
                                self.flush_matched_batch(doc, &mut jobs, errors, state, team);
                                // A structural error ends this run. Later matches
                                // cannot reuse a budget spent before the error.
                                team.active = false;
                                errors.push(ValidationError {
                                    message: format!(
                                        "Expected at least {} occurrence(s) of element '{}' in choice, found {}",
                                        p.min_occurs, decl.name, count
                                    ),
                                    line: Some(doc.node_line(current_child)),
                                    column: Some(doc.node_column(current_child)),
                                });
                            }
                            spare_reps = spare_reps.saturating_add(spare);
                            choice_reps += reps - 1;
                            matched_any = true;
                            break;
                        }
                    }
                    ParticleKind::Sequence(sub_particles) | ParticleKind::Choice(sub_particles) => {
                        let before_errors = errors.len();
                        let validate = match p.kind {
                            ParticleKind::Sequence(_) => Self::validate_sequence,
                            _ => Self::validate_choice,
                        };
                        let following_owned;
                        let following: &[&Particle] = if choice_reps + 1 < max_reps {
                            let mut buf = Vec::new();
                            for alternative in particles {
                                super::attribution::first_terms(alternative, &mut buf);
                            }
                            if can_finish(choice_reps + 1) {
                                buf.extend_from_slice(continuation);
                            }
                            following_owned = buf;
                            &following_owned
                        } else if can_finish(choice_reps + 1) {
                            continuation
                        } else {
                            &[]
                        };
                        let consumed = validate(
                            self,
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            p.min_occurs,
                            &p.max_occurs,
                            parent,
                            errors,
                            state,
                            following,
                        );
                        if consumed > 0 {
                            child_idx += consumed;
                            matched_any = true;
                            break;
                        }
                        errors.truncate(before_errors);
                    }
                    ParticleKind::Any {
                        namespace_constraint,
                        process_contents,
                    } => {
                        if wildcard_allows_namespace(namespace_constraint, elem_ns) {
                            let max = match p.max_occurs {
                                MaxOccurs::Bounded(n) => n,
                                MaxOccurs::Unbounded => u64::MAX,
                            };
                            let remaining = max_reps - choice_reps;
                            let mut matched = 0u64;
                            let run = Self::matching_run(
                                &children[child_idx..],
                                p.min_occurs,
                                max,
                                remaining,
                                |child| {
                                    let Some((ns, _, local)) = doc.element_qname_parts(child)
                                    else {
                                        return false;
                                    };
                                    if !wildcard_allows_namespace(namespace_constraint, ns) {
                                        return false;
                                    }
                                    // A run may fit in one repetition and also
                                    // be splittable across several. The fewest
                                    // determines whether a new branch can start.
                                    // The most determines whether we can exit.
                                    if let Some((fewest, most)) =
                                        Self::partitions(matched, p.min_occurs, max, remaining)
                                    {
                                        if fewest < remaining && preferred(ns, local).is_some()
                                            || can_finish(choice_reps + most)
                                                && self.matches_explicit(continuation, ns, local)
                                        {
                                            return false;
                                        }
                                    }
                                    matched += 1;
                                    true
                                },
                            );
                            let count = run.take;
                            for &child in &children[child_idx..child_idx + count as usize] {
                                self.validate_wildcard_element(
                                    doc,
                                    child,
                                    process_contents,
                                    errors,
                                    state,
                                );
                            }
                            child_idx += count as usize;
                            if count < p.min_occurs {
                                errors.push(ValidationError {
                                    message: format!(
                                        "Expected at least {} element(s) matching wildcard in choice, found {}",
                                        p.min_occurs, count
                                    ),
                                    line: Some(doc.node_line(current_child)),
                                    column: Some(doc.node_column(current_child)),
                                });
                            }
                            matched_any = count > 0;
                            if matched_any {
                                spare_reps = spare_reps.saturating_add(run.spare);
                                choice_reps += run.reps - 1;
                                break;
                            }
                        }
                    }
                }
            }

            if !matched_any {
                break;
            }
            choice_reps += 1;
        }

        #[cfg(test)]
        if batch_elements {
            CHOICE_JOB_CAPACITY.with(|c| c.set(jobs.capacity()));
        }
        self.flush_matched_batch(doc, &mut jobs, errors, state, team);
        if choice_reps.saturating_add(spare_reps) < compositor_min && !nullable {
            let (node, message) = match children.get(child_idx) {
                Some(&child) => {
                    let local = doc
                        .element_qname_parts(child)
                        .map_or("", |(_, _, name)| name);
                    (
                        child,
                        format!("Element '{}' does not match any choice alternative", local),
                    )
                }
                None => (
                    parent,
                    "Expected one of the choice alternatives".to_string(),
                ),
            };
            errors.push(ValidationError {
                message,
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
        }
        state.depth -= 1;
        child_idx
    }

    /// A wildcard may yield only at a feasible partition boundary.
    /// The shortest partition leaves room for further repetitions, while
    /// the longest determines whether the enclosing minimum can be met.
    fn partitions(count: u64, min: u64, max: u64, remaining: u64) -> Option<(u64, u64)> {
        let fewest = count.div_ceil(max);
        let most = count.checked_div(min).unwrap_or(remaining).min(remaining);
        (fewest <= most).then_some((fewest, most))
    }

    /// Decide how much of a matching run can fit in the remaining group
    /// repetitions without committing to a single partition (§3.9.4.3).
    ///
    /// `k` repetitions hold between `k * min` and `k * max` children, so the
    /// longest prefix that some `k <= remaining` can hold is taken, as the
    /// fewest repetitions that hold it. A run shorter than `min` is taken
    /// whole as one repetition for the caller to report.
    fn matching_run(
        children: &[NodeId],
        min: u64,
        max: u64,
        remaining: u64,
        mut matches: impl FnMut(NodeId) -> bool,
    ) -> ParticleRun {
        let limit = remaining.saturating_mul(max);
        let mut run = 0u64;
        for &child in children {
            if run == limit || !matches(child) {
                break;
            }
            run += 1;
        }
        let mut take = run;
        let mut reps = take.div_ceil(max.max(1)).max(1);
        if reps.saturating_mul(min) > take && reps > 1 {
            // `reps` repetitions need more children than the run has, and
            // one fewer cannot hold them all: fill one fewer completely.
            reps -= 1;
            take = reps.saturating_mul(max);
        }
        let most = match take.checked_div(min) {
            Some(most) => most.min(remaining),
            None => remaining,
        };
        ParticleRun {
            take,
            reps,
            spare: most.saturating_sub(reps),
        }
    }

    fn particles_have_first_wildcard(particles: &[Particle]) -> bool {
        particles.iter().any(Self::particle_has_first_wildcard)
    }

    fn particle_has_first_wildcard(p: &Particle) -> bool {
        if matches!(p.max_occurs, MaxOccurs::Bounded(0)) {
            return false;
        }
        match &p.kind {
            ParticleKind::Any { .. } => true,
            ParticleKind::Element(_) => false,
            ParticleKind::Choice(ps) => ps.iter().any(Self::particle_has_first_wildcard),
            ParticleKind::Sequence(ps) => {
                for child in ps {
                    if Self::particle_has_first_wildcard(child) {
                        return true;
                    }
                    if !Self::particle_is_nullable(child) {
                        break;
                    }
                }
                false
            }
        }
    }

    pub(super) fn choice_is_nullable(particles: &[Particle]) -> bool {
        // A disabled particle can be skipped in a sequence but cannot be
        // selected as the empty alternative of a required choice.
        particles.iter().any(|p| {
            !matches!(p.max_occurs, MaxOccurs::Bounded(0)) && Self::particle_is_nullable(p)
        })
    }

    /// Whether a particle can match the empty sequence (is *nullable*).
    ///
    /// A particle with `minOccurs=0` is always nullable. Otherwise nullability
    /// depends on the kind:
    /// - element / wildcard with `minOccurs>=1`: not nullable (must match one),
    /// - sequence: nullable iff every sub-particle is nullable (an empty
    ///   sequence is vacuously nullable),
    /// - choice: nullable iff any sub-particle is nullable.
    pub(super) fn particle_is_nullable(particle: &Particle) -> bool {
        if particle.min_occurs == 0 {
            return true;
        }
        match &particle.kind {
            ParticleKind::Element(_) | ParticleKind::Any { .. } => false,
            ParticleKind::Sequence(subs) => subs.iter().all(Self::particle_is_nullable),
            ParticleKind::Choice(subs) => Self::choice_is_nullable(subs),
        }
    }

    /// Validate an `xs:all` content model.
    ///
    /// XSD 1.1 §3.8.4.1.3 permits repetitions of each member in any order.
    /// An element particle wins over a competing wildcard until its maximum
    /// is reached, even if the wildcard occurs first in the schema.
    #[allow(clippy::too_many_arguments)]
    fn validate_all<'p>(
        &self,
        doc: &Document,
        children: &[NodeId],
        particles: impl Iterator<Item = &'p Particle> + Clone,
        compositor_min: u64,
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        // Once any member appears, all required members must be present.
        if compositor_min == 0 && children.is_empty() {
            return;
        }
        if !state.enter(doc, parent, errors) {
            return;
        }
        let mut counts = vec![0_u64; particles.clone().count()];

        'children: for &child in children {
            let Some((ns, _, local)) = doc.element_qname_parts(child) else {
                continue;
            };
            let mut wildcard = None;
            for (i, particle) in particles.clone().enumerate() {
                if matches!(particle.max_occurs, MaxOccurs::Bounded(max) if counts[i] >= max) {
                    continue;
                }
                match &particle.kind {
                    ParticleKind::Element(decl) => {
                        let matched = if decl.name == local && ns == decl.namespace.as_deref() {
                            decl
                        } else if let Some(subst) =
                            self.element_matches_with_substitution(local, ns, decl)
                        {
                            subst
                        } else {
                            continue;
                        };
                        counts[i] += 1;
                        self.validate_element_impl(doc, child, matched, errors, state);
                        continue 'children;
                    }
                    ParticleKind::Any {
                        namespace_constraint,
                        process_contents,
                    } if wildcard.is_none()
                        && wildcard_allows_namespace(namespace_constraint, ns) =>
                    {
                        wildcard = Some((i, process_contents));
                    }
                    _ => {}
                }
            }
            if let Some((i, process_contents)) = wildcard {
                counts[i] += 1;
                self.validate_wildcard_element(doc, child, process_contents, errors, state);
            } else {
                errors.push(ValidationError {
                    message: format!("Unexpected element '{local}' in all group"),
                    line: Some(doc.node_line(child)),
                    column: Some(doc.node_column(child)),
                });
            }
        }

        state.depth -= 1;
        for (particle, count) in particles.zip(counts) {
            if count < particle.min_occurs {
                let member = match &particle.kind {
                    ParticleKind::Element(decl) => format!("element '{}'", decl.name),
                    _ => "wildcard".to_string(),
                };
                errors.push(ValidationError {
                    message: format!(
                        "Expected at least {} occurrence(s) of {member} in all group, found {count}",
                        particle.min_occurs
                    ),
                    line: Some(doc.node_line(parent)),
                    column: Some(doc.node_column(parent)),
                });
            }
        }
    }

    /// Resolution records the defining type, so inherited members require
    /// at most one lookup, regardless of restriction depth.
    fn union_members<'a>(&'a self, st: &'a SimpleTypeDef) -> Option<&'a Arc<Vec<TypeRef>>> {
        match st.union_members.as_deref()? {
            UnionMembers::Local(members) => Some(members),
            UnionMembers::Named(key) => {
                let Some(TypeDef::Simple(source)) = self.types.get(key) else {
                    unreachable!("union source checked at schema construction")
                };
                let Some(UnionMembers::Local(members)) = source.union_members.as_deref() else {
                    unreachable!("union source always declares its own members")
                };
                Some(members)
            }
        }
    }

    fn content_value_kind(&self, ct: &ComplexTypeDef) -> Option<SimpleValueKind> {
        if let Some(cache) = self.cached_type(ct) {
            return cache.simple_value.clone();
        }
        let ContentModel::SimpleContent(base) = &ct.content else {
            return None;
        };
        let mut kind = self.simple_value_kind(base, self.resolve_type(base))?;
        for facet in &ct.simple_facets {
            if let Facet::WhiteSpace(mode) = facet {
                kind.ws = kind.ws.max(*mode);
            }
        }
        Some(kind)
    }

    /// Simple content inherits the value type and all restrictions along
    /// its base chain (§3.4.2). Apply the current layer to both instance
    /// content and schema value constraints.
    pub(super) fn check_content_facets(
        &self,
        ct: &ComplexTypeDef,
        text: &str,
        doc: &Document,
        context: ValueContext<'_>,
        errors: &mut Vec<ValidationError>,
    ) {
        // The candidate is already normalized. Interpret literals
        // using the immediate base even when this step tightens whiteSpace.
        let ContentModel::SimpleContent(base) = &ct.content else {
            return;
        };
        let Some(kind) = self.simple_value_kind(base, self.resolve_type(base)) else {
            return;
        };
        for facet in &ct.simple_facets {
            if let Facet::Enumeration(values) = facet {
                self.check_enumeration(text, values, &kind, doc, context, errors);
            } else if kind.item.is_some() {
                let items = crate::parser::xml_tokens(text).collect::<Vec<_>>();
                validate_list_facet(&items, facet, text, doc, context.node, errors);
            } else {
                validate_facet(
                    text,
                    facet,
                    &kind.base,
                    doc,
                    context,
                    errors,
                    self.enforce_qname_length_facets,
                );
            }
        }
    }

    /// Try union members in declaration order (§3.16.2.4). Nested unions
    /// form a DAG, so use a worklist and visit each definition at most
    /// once per token. A list member may itself have a union item type,
    /// but list items cannot transitively contain lists (§3.16.6.2).
    pub(super) fn validate_union<'a>(
        &'a self,
        text: &str,
        members: &'a [TypeRef],
        doc: &Document,
        context: ValueContext<'_>,
        errors: &mut Vec<ValidationError>,
    ) -> Option<&'a TypeRef> {
        // Fast path for flat unions without nested unions (e.g. xml:lang =
        // xs:language | ""): avoids allocating `pending: Vec` and `selected: HashMap`.
        let mut trial = Vec::new();
        let mut nested_idx = None;
        for (idx, member) in members.iter().enumerate() {
            trial.clear();
            if let TypeRef::BuiltIn(bt) = member {
                validate_builtin_value(text, bt, doc, context, &mut trial, self.lenient);
                if trial.is_empty() {
                    return Some(member);
                }
            } else if let Some(TypeDef::Simple(st)) = self.resolve_type(member) {
                if self.union_members(st).is_some() && !st.is_list {
                    nested_idx = Some(idx);
                    break;
                }
                self.validate_simple_type_value(text, st, doc, context, &mut trial);
                if trial.is_empty() {
                    return Some(member);
                }
            }
        }
        let Some(start_idx) = nested_idx else {
            errors.push(ValidationError {
                message: format!("'{text}' does not match any union member type"),
                line: Some(doc.node_line(context.node)),
                column: Some(doc.node_column(context.node)),
            });
            return None;
        };

        // A restriction has to select a member for both the candidate and
        // each enumeration literal. Resolve those dependencies on the same
        // stack, memoizing by member list and literal (including its QName
        // bindings). Recursing through typed_value here would revisit the
        // same subgraph exponentially on chains of restricted unions.
        let mut pending = vec![(members, None::<&ValueConstraint>, start_idx)];
        let mut selected = HashMap::new();
        let literal_context = |v| ValueContext::new(context.node, Some(v));
        let key = |ty: &TypeRef, value: &str, ctx| {
            let kind = self.simple_value_kind(ty, self.resolve_type(ty))?;
            self.typed_value(doc, ctx, value, &kind)
        };
        while let Some((group, literal, index)) = pending.pop() {
            let group_key = (std::ptr::from_ref(group), literal);
            let Some(member) = group.get(index) else {
                selected.insert(group_key, None);
                continue;
            };
            let next = (group, literal, index + 1);
            let (value, ctx) = match literal {
                Some(v) => (v.text.as_str(), literal_context(v)),
                None => (text, context),
            };
            trial.clear();
            let mut matched = member;
            if let TypeRef::BuiltIn(bt) = member {
                validate_builtin_value(value, bt, doc, ctx, &mut trial, self.lenient);
            } else if let Some(TypeDef::Simple(st)) = self.resolve_type(member) {
                if let Some(nested) = self.union_members(st).filter(|_| !st.is_list) {
                    let id = std::ptr::from_ref(nested.as_slice());
                    let Some(&result) = selected.get(&(id, literal)) else {
                        pending.push((group, literal, index));
                        pending.push((nested, literal, 0));
                        continue;
                    };
                    let Some(leaf) = result else {
                        pending.push(next);
                        continue;
                    };
                    matched = leaf;
                    // The selected member is fixed before evaluating the
                    // restriction. If it fails, try the next outer member.
                    let mut current = st;
                    let mut allowed = true;
                    // Suspend the parent while untried literals are resolved.
                    let depth = pending.len();
                    loop {
                        for facet in &current.facets {
                            if let Facet::Enumeration(values) = facet {
                                let actual = key(leaf, value, ctx);
                                let mut found = false;
                                for v in values {
                                    match selected.get(&(id, Some(v))) {
                                        None => {
                                            if pending.len() == depth {
                                                pending.push((group, literal, index));
                                            }
                                            pending.push((nested, Some(v), 0));
                                        }
                                        Some(Some(ty))
                                            if actual.is_some()
                                                && key(ty, &v.text, literal_context(v))
                                                    == actual =>
                                        {
                                            found = true;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                allowed &= found;
                            } else {
                                validate_facet(
                                    value,
                                    facet,
                                    &current.base,
                                    doc,
                                    ctx,
                                    &mut trial,
                                    self.enforce_qname_length_facets,
                                );
                            }
                        }
                        let Some(TypeDef::Simple(base)) = current
                            .base_type_ref
                            .as_ref()
                            .and_then(|key| self.types.get(key))
                        else {
                            break;
                        };
                        current = base;
                    }
                    if pending.len() != depth {
                        continue;
                    }
                    if !allowed {
                        pending.push(next);
                        continue;
                    }
                } else {
                    self.validate_simple_type_value(value, st, doc, ctx, &mut trial);
                }
            } else {
                pending.push(next);
                continue;
            }
            if trial.is_empty() {
                if pending.is_empty() {
                    return Some(matched);
                }
                selected.insert(group_key, Some(matched));
            } else {
                pending.push(next);
            }
        }
        errors.push(ValidationError {
            message: format!("'{text}' does not match any union member type"),
            line: Some(doc.node_line(context.node)),
            column: Some(doc.node_column(context.node)),
        });
        None
    }

    fn simple_kind(&self, st: &SimpleTypeDef) -> SimpleValueKind {
        let mut ws = if st.is_list {
            WhiteSpaceHandling::Collapse
        } else {
            whitespace_for_type(&st.base)
        };
        let mut layer = st;
        for _ in 0..=self.types.len() {
            for facet in &layer.facets {
                if let Facet::WhiteSpace(facet_ws) = facet {
                    ws = ws.max(*facet_ws);
                }
            }
            match layer.base_type_ref.as_ref().map(|key| self.types.get(key)) {
                Some(Some(TypeDef::Simple(base))) => layer = base,
                _ => break,
            }
        }
        self.kind_with_whitespace(st, ws)
    }

    pub(super) fn kind_with_whitespace(
        &self,
        st: &SimpleTypeDef,
        ws: WhiteSpaceHandling,
    ) -> SimpleValueKind {
        let item = st
            .is_list
            .then(|| st.item_type.clone().unwrap_or(BuiltInType::String));
        SimpleValueKind {
            base: st.base.clone(),
            ws,
            item,
            union: self.union_members(st).cloned(),
        }
    }

    /// The candidate already has the most-derived whitespace normalization.
    /// Each enumeration literal belongs to its own restriction step. Carry
    /// that step's whitespace mode forward once, including inline bases.
    fn check_atomic_facets<'a>(
        &self,
        text: &str,
        base: &BuiltInType,
        layers: impl IntoIterator<Item = &'a SimpleTypeDef>,
        doc: &Document,
        context: ValueContext<'_>,
        errors: &mut Vec<ValidationError>,
    ) {
        let mut ws = whitespace_for_type(base);
        for layer in layers {
            for facet in &layer.facets {
                match facet {
                    Facet::WhiteSpace(mode) => ws = ws.max(*mode),
                    Facet::Enumeration(values) => {
                        let kind = self.kind_with_whitespace(layer, ws);
                        self.check_enumeration(text, values, &kind, doc, context, errors);
                    }
                    _ => validate_facet(
                        text,
                        facet,
                        base,
                        doc,
                        context,
                        errors,
                        self.enforce_qname_length_facets,
                    ),
                }
            }
        }
    }

    fn check_enumeration(
        &self,
        text: &str,
        values: &[ValueConstraint],
        kind: &SimpleValueKind,
        doc: &Document,
        context: ValueContext<'_>,
        errors: &mut Vec<ValidationError>,
    ) {
        #[cfg(test)]
        ENUM_CHECKS.with(|c| c.set(c.get() + 1));
        // Zero-allocation fast path for string-like atomic enumerations whose
        // value-space equality is whitespace-normalized lexical equality.
        if kind.item.is_none()
            && kind.union.is_none()
            && matches!(
                kind.base,
                BuiltInType::String
                    | BuiltInType::NormalizedString
                    | BuiltInType::Token
                    | BuiltInType::Language
                    | BuiltInType::Name
                    | BuiltInType::NCName
                    | BuiltInType::NMTOKEN
                    | BuiltInType::ID
                    | BuiltInType::IDREF
                    | BuiltInType::ENTITY
                    | BuiltInType::AnySimpleType
                    | BuiltInType::AnyURI
            )
        {
            let actual = apply_whitespace_normalization(text, &kind.ws);
            let found = values.iter().any(|v| {
                apply_whitespace_normalization(&v.text, &kind.ws).as_ref() == actual.as_ref()
            });
            if !found {
                errors.push(ValidationError {
                    message: format!("'{text}' is not one of the allowed values"),
                    line: Some(doc.node_line(context.node)),
                    column: Some(doc.node_column(context.node)),
                });
            }
            return;
        }
        let found = self
            .typed_value(doc, context, text, kind)
            .is_some_and(|actual| {
                values.iter().any(|v| {
                    let expected = ValueContext::new(context.node, Some(v));
                    self.typed_value(doc, expected, &v.text, kind)
                        .is_some_and(|key| key == actual)
                })
            });
        if !found {
            errors.push(ValidationError {
                message: format!("'{text}' is not one of the allowed values"),
                line: Some(doc.node_line(context.node)),
                column: Some(doc.node_column(context.node)),
            });
        }
    }

    /// NOTATION uses QName syntax only under an enumeration. Its values
    /// retain their own primitive type for equality and member selection.
    fn lexical_type<'a>(base: &'a BuiltInType, layers: &[&SimpleTypeDef]) -> &'a BuiltInType {
        if *base == BuiltInType::NOTATION
            && layers
                .iter()
                .any(|st| st.facets.iter().any(|f| matches!(f, Facet::Enumeration(_))))
        {
            &BuiltInType::QName
        } else {
            base
        }
    }

    /// Validate a value string against a simple type definition, walking
    /// `base_type_ref` and `item_type_ref` links iteratively so inherited
    /// facets are enforced in base-to-derived order without copying ancestor
    /// facet vectors into every derived type.
    pub(super) fn validate_simple_type_value(
        &self,
        text: &str,
        st: &SimpleTypeDef,
        doc: &Document,
        context: ValueContext<'_>,
        errors: &mut Vec<ValidationError>,
    ) {
        // Fast path for non-list simple types without a named base_type_ref
        // (avoids allocating a `Vec<&SimpleTypeDef>` on every leaf element/attr).
        if !st.is_list && st.base_type_ref.is_none() {
            if let Some(members) = self.union_members(st) {
                if st.facets.is_empty() {
                    self.validate_union(text, members, doc, context, errors);
                    return;
                }
                let mut ws_mode = whitespace_for_type(&st.base);
                for facet in &st.facets {
                    if let Facet::WhiteSpace(ws) = facet {
                        if *ws > ws_mode {
                            ws_mode = *ws;
                        }
                    }
                }
                let normalized = apply_whitespace_normalization(text, &ws_mode);
                let text: &str = normalized.as_ref();
                self.validate_union(text, members, doc, context, errors);
                self.check_atomic_facets(text, &st.base, [st], doc, context, errors);
                return;
            }
            if st.facets.is_empty() {
                validate_builtin_value(text, &st.base, doc, context, errors, self.lenient);
                return;
            }
            let mut ws_mode = whitespace_for_type(&st.base);
            for facet in &st.facets {
                if let Facet::WhiteSpace(ws) = facet {
                    if *ws > ws_mode {
                        ws_mode = *ws;
                    }
                }
            }
            let normalized = apply_whitespace_normalization(text, &ws_mode);
            let text: &str = normalized.as_ref();
            validate_builtin_value(
                text,
                Self::lexical_type(&st.base, &[st]),
                doc,
                context,
                errors,
                self.lenient,
            );
            self.check_atomic_facets(text, &st.base, [st], doc, context, errors);
            return;
        }

        // Zero-allocation fast path for simple built-in list types with no
        // facets or item derivation chain (e.g. SAML `md:anyURIListType`).
        if st.is_list
            && st.base_type_ref.is_none()
            && st.inline_item.is_none()
            && st.item_type_ref.is_none()
            && st.union_members.is_none()
            && st.facets.is_empty()
            && !super::facet_resolution::list_builtin(&st.base)
        {
            if let Some(ref item_bt) = st.item_type {
                if matches!(item_bt, BuiltInType::AnyURI) && self.lenient {
                    return;
                }
                let resolver =
                    std::cell::LazyCell::new(|| build_resolver_for_node(doc, context.node));
                let context = context.with_resolver(&resolver);
                for item in crate::parser::xml_tokens(text) {
                    validate_builtin_value(item, item_bt, doc, context, errors, self.lenient);
                }
            }
            return;
        }

        let mut chain: Vec<&SimpleTypeDef> = Vec::new();
        let mut cur = st;
        let mut steps = 0usize;
        loop {
            chain.push(cur);
            let Some(ref base_key) = cur.base_type_ref else {
                break;
            };
            steps += 1;
            #[cfg(test)]
            SIMPLE_ANCESTOR_VISITS.with(|c| c.set(c.get() + 1));
            if steps > self.types.len() {
                break;
            }
            match self.types.get(base_key) {
                Some(TypeDef::Simple(base_st)) => cur = base_st,
                _ => break,
            }
        }

        // Compute the effective XSD whiteSpace normalization mode for this
        // simple type: list types always collapse (XSD Part 2 §4.3.6); atomic
        // types start from their built-in base type's whiteSpace mode and
        // tighten with any stricter whiteSpace facets along the derivation
        // chain before validating built-in or facet constraints.
        let mut ws_mode = if st.is_list {
            WhiteSpaceHandling::Collapse
        } else {
            whitespace_for_type(&st.base)
        };
        for layer in chain.iter().rev() {
            for facet in &layer.facets {
                if let Facet::WhiteSpace(ws) = facet {
                    if *ws > ws_mode {
                        ws_mode = *ws;
                    }
                }
            }
        }
        let normalized = apply_whitespace_normalization(text, &ws_mode);
        let text: &str = normalized.as_ref();

        if st.is_list {
            let resolver = std::cell::LazyCell::new(|| build_resolver_for_node(doc, context.node));
            let context = context.with_resolver(&resolver);
            // List type: value is whitespace-separated items
            let items: Vec<&str> = crate::parser::xml_tokens(text).collect();

            // Only the three built-in lists have an implicit minLength of
            // one. A user-defined list of the same item type may be empty.
            if items.is_empty() && super::facet_resolution::list_builtin(&st.base) {
                validate_builtin_value(text, &st.base, doc, context, errors, self.lenient);
            }

            // Validate each item against the item type
            if let Some(ref item_bt) = st.item_type {
                // Collect item-type derivation chain(s) once per value rather
                // than re-walking for every list item.
                let mut item_ref_chain: Vec<&SimpleTypeDef> = Vec::new();
                for layer in chain.iter().rev() {
                    let named =
                        layer
                            .item_type_ref
                            .as_ref()
                            .and_then(|key| match self.types.get(key) {
                                Some(TypeDef::Simple(item)) => Some(item),
                                _ => None,
                            });
                    if let Some(item_st) = layer.inline_item.as_deref().or(named) {
                        let mut item_cur = item_st;
                        let mut item_chain: Vec<&SimpleTypeDef> = Vec::new();
                        let mut item_steps = 0usize;
                        loop {
                            item_chain.push(item_cur);
                            let Some(ref bk) = item_cur.base_type_ref else {
                                break;
                            };
                            item_steps += 1;
                            if item_steps > self.types.len() {
                                break;
                            }
                            match self.types.get(bk) {
                                Some(TypeDef::Simple(base_st)) => item_cur = base_st,
                                _ => break,
                            }
                        }
                        item_ref_chain.extend(item_chain.into_iter().rev());
                    }
                }

                let lexical = Self::lexical_type(item_bt, &item_ref_chain);
                for item in &items {
                    if let Some(members) = self.union_members(st) {
                        self.validate_union(item, members, doc, context, errors);
                    } else {
                        validate_builtin_value(item, lexical, doc, context, errors, self.lenient);
                    }
                    self.check_atomic_facets(
                        item,
                        item_bt,
                        item_ref_chain.iter().copied(),
                        doc,
                        context,
                        errors,
                    );
                }
            }

            // Validate list-level facets (length counts items, not chars)
            for layer in chain.iter().rev() {
                for facet in &layer.facets {
                    if let Facet::Enumeration(values) = facet {
                        let kind = self.kind_with_whitespace(layer, WhiteSpaceHandling::Collapse);
                        self.check_enumeration(text, values, &kind, doc, context, errors);
                    } else {
                        validate_list_facet(&items, facet, text, doc, context.node, errors);
                    }
                }
            }
        } else {
            if let Some(members) = self.union_members(st) {
                self.validate_union(text, members, doc, context, errors);
            } else {
                validate_builtin_value(
                    text,
                    Self::lexical_type(&st.base, &chain),
                    doc,
                    context,
                    errors,
                    self.lenient,
                );
            }

            self.check_atomic_facets(
                text,
                &st.base,
                chain.into_iter().rev(),
                doc,
                context,
                errors,
            );
        }
    }

    /// Check without heap allocation or `Arc::clone` whether any transitive
    /// member of a union can produce an `xs:ID`, `xs:IDREF`, or `xs:IDREFS`
    /// binding (e.g. `xml:lang = xs:language | ""` returns `false` immediately).
    fn union_may_have_id(&self, members: &[TypeRef]) -> bool {
        use BuiltInType::{ID, IDREF, IDREFS};
        let mut pending: Vec<&[TypeRef]> = Vec::new();
        let mut seen: HashSet<*const [TypeRef]> = HashSet::new();
        let mut current = members;
        loop {
            for member in current {
                match member {
                    TypeRef::BuiltIn(ID | IDREF | IDREFS) => return true,
                    TypeRef::BuiltIn(_) => {}
                    _ => {
                        if let Some(TypeDef::Simple(st)) = self.resolve_type(member) {
                            if let Some(nested) = self.union_members(st) {
                                let ptr = std::ptr::from_ref(nested.as_slice());
                                if seen.is_empty() {
                                    seen.insert(std::ptr::from_ref(members));
                                }
                                if seen.insert(ptr) {
                                    pending.push(nested.as_slice());
                                }
                            } else if matches!(
                                st.item_type.as_ref().unwrap_or(&st.base),
                                ID | IDREF | IDREFS
                            ) {
                                return true;
                            }
                        }
                    }
                }
            }
            let Some(next) = pending.pop() else {
                return false;
            };
            current = next;
        }
    }

    /// Avoid walking ordinary facet chains unless member selection
    /// can produce an ID or a reference.
    pub(super) fn id_kind(&self, ty: &TypeRef, def: Option<&TypeDef>) -> Option<SimpleValueKind> {
        use BuiltInType::{ID, IDREF, IDREFS};
        match def {
            Some(TypeDef::Simple(st)) => match self.union_members(st) {
                Some(members) => {
                    if !self.union_may_have_id(members) {
                        return None;
                    }
                }
                None if !matches!(
                    st.item_type.as_ref().unwrap_or(&st.base),
                    ID | IDREF | IDREFS
                ) =>
                {
                    return None;
                }
                None => {}
            },
            Some(TypeDef::Complex(ct)) => {
                if let Some(cache) = self.cached_type(ct) {
                    if !cache.may_have_id {
                        return None;
                    }
                    return cache.simple_value.clone();
                }
            }
            None if !matches!(ty, TypeRef::BuiltIn(ID | IDREF | IDREFS)) => return None,
            _ => {}
        }
        let kind = self.simple_value_kind(ty, def)?;
        (kind
            .union
            .as_deref()
            .is_some_and(|m| self.union_may_have_id(m))
            || matches!(
                kind.item.as_ref().unwrap_or(&kind.base),
                ID | IDREF | IDREFS
            ))
        .then_some(kind)
    }

    /// Only the first successful union member contributes bindings. A list
    /// selects separately for each item. validate_union flattens nested
    /// unions, and list items cannot themselves contain lists (§3.16.6.2).
    fn record_ids(
        &self,
        kind: &SimpleValueKind,
        text: &str,
        doc: &Document,
        ctx: ValueContext<'_>,
        owner: Option<NodeId>,
        ids: &mut IdBindings,
    ) {
        let Some(members) = &kind.union else {
            let ty = kind.item.as_ref().unwrap_or(&kind.base);
            ids.record(
                owner.unwrap_or(ctx.node),
                if owner.is_some() {
                    ty
                } else {
                    &BuiltInType::IDREF
                },
                text,
            );
            return;
        };
        let resolver = std::cell::LazyCell::new(|| build_resolver_for_node(doc, ctx.node));
        let ctx = ctx.with_resolver(&resolver);
        let mut selected = |token: &str, context| {
            if let Some(ty) = self.validate_union(token, members, doc, context, &mut Vec::new()) {
                if let Some(selected) = self.id_kind(ty, self.resolve_type(ty)) {
                    self.record_ids(&selected, token, doc, context, owner, ids);
                }
            }
        };
        if kind.item.is_some() {
            for token in crate::parser::xml_tokens(text) {
                selected(token, ctx);
            }
        } else {
            selected(text, ctx);
        }
    }

    /// Check both the global declaration (cvc-attribute 4) and any
    /// narrower fixed constraint on this particular use (cvc-au).
    fn validate_attribute_use(
        &self,
        value: &str,
        attr: &AttributeDecl,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
        state: &mut ValidationState,
    ) {
        let global = if attr.is_ref {
            self.global_attributes
                .get_by_index(attr.resolved_ref)
                .or_else(|| self.lookup_global_attr(attr.namespace.as_deref(), &attr.name))
        } else {
            None
        };
        // A placeholder for an unresolved ref carries no usable type.
        if attr.is_ref && global.is_none() {
            let display = attr
                .namespace
                .as_ref()
                .map_or_else(|| attr.name.clone(), |ns| format!("{{{ns}}}{}", attr.name));
            errors.push(ValidationError {
                message: format!("Attribute reference '{display}' not found"),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return;
        }
        let target_attr = global.unwrap_or(attr);
        let ty = &target_attr.type_ref;
        let resolved = if target_attr.resolved_type != UNRESOLVED_INDEX {
            self.types.get_by_index(target_attr.resolved_type)
        } else {
            self.resolve_type(ty)
        };
        let before = errors.len();
        self.validate_attribute_value_resolved(value, ty, resolved, doc, node, errors);
        if errors.len() != before {
            return;
        }
        if let Some(kind) = self.id_kind(ty, resolved) {
            self.record_ids(
                &kind,
                value,
                doc,
                ValueContext::new(node, None),
                Some(node),
                &mut state.ids,
            );
        }
        if attr
            .inheritable
            .or_else(|| global.and_then(|g| g.inheritable))
            == Some(true)
        {
            state.inherited.push((
                (attr.namespace.clone(), attr.name.clone()),
                value.to_owned(),
            ));
        }
        for constraint in [Some(attr), global]
            .into_iter()
            .flatten()
            .filter_map(|a| a.value_constraint.as_deref())
            .filter(|v| v.is_fixed)
        {
            let kind = self.simple_value_kind(ty, resolved);
            if !self.fixed_value_matches(
                doc,
                ValueContext::new(node, None),
                value,
                kind.as_ref(),
                constraint,
                kind.as_ref(),
            ) {
                errors.push(ValidationError {
                    message: format!(
                        "Attribute '{}' has fixed value '{}' but found '{}'",
                        attr.name, constraint.text, value
                    ),
                    line: Some(doc.node_line(node)),
                    column: Some(doc.node_column(node)),
                });
                break;
            }
        }
    }

    fn validate_attribute_value_resolved(
        &self,
        value: &str,
        type_ref: &TypeRef,
        resolved: Option<&TypeDef>,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
    ) {
        let context = ValueContext::new(node, None);
        match type_ref {
            TypeRef::BuiltIn(bt) => {
                validate_builtin_value(value, bt, doc, context, errors, self.lenient);
            }
            TypeRef::Inline(td) => {
                if let TypeDef::Simple(st) = td.as_ref() {
                    self.validate_simple_type_value(value, st, doc, context, errors);
                }
            }
            TypeRef::Named(ns, name) => match resolved {
                Some(TypeDef::Simple(st)) => {
                    self.validate_simple_type_value(value, st, doc, context, errors);
                }
                Some(TypeDef::Complex(_)) => {
                    let display = ns
                        .as_ref()
                        .map(|uri| format!("{{{}}}{}", uri, name))
                        .unwrap_or_else(|| name.clone());
                    errors.push(ValidationError {
                        message: format!("Attribute type '{}' must be a simple type", display),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
                None => {
                    if ns.as_deref() == Some(XS_NAMESPACE) {
                        if let Some(bt) = parse_builtin_type(name) {
                            validate_builtin_value(value, &bt, doc, context, errors, self.lenient);
                            return;
                        }
                    }
                    let display = ns
                        .as_ref()
                        .map(|uri| format!("{{{}}}{}", uri, name))
                        .unwrap_or_else(|| name.clone());
                    errors.push(ValidationError {
                        message: format!("Type '{}' not found", display),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
            },
        }
    }
}
