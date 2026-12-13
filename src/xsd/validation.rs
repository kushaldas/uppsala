//! XSD validation logic for element and content model validation.
//!
//! This module contains the core validation methods on `XsdValidator`:
//! - `validate()` — entry point: validates an entire document against the schema
//! - `validate_element()` — validates a single element against its declaration
//! - `validate_complex_content()` — validates attributes and content model of complex types
//! - `validate_sequence()` / `validate_choice()` / `validate_all()` — content model validators
//! - `validate_simple_content()` — validates text content against a simple type
//! - `validate_attribute_value()` — validates an attribute value against its declared type
//! - xsi:type resolution and type substitution blocking checks
//! - Substitution group matching for element declarations

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use crate::dom::{Document, NodeId, NodeKindTag};
use crate::error::ValidationError;
use crate::namespace::build_resolver_for_node;

use super::builtins::{
    apply_whitespace_normalization, builtin_values_equal, validate_builtin_value, validate_facet,
    validate_list_facet, whitespace_for_type,
};
use super::parser::parse_builtin_type;
use super::types::*;
use super::wildcard::wildcard_allows_namespace;
use super::{XSI_NAMESPACE, XS_NAMESPACE};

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
    /// Number of sibling batches validated on worker threads on this thread (test observability).
    pub(super) static PARALLEL_BATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of times sequence/choice matchers collected a child batch for
    /// parallel validation on this thread (test observability).
    pub(super) static BATCH_COLLECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Capacity used by the most recently matched element-only choice.
    pub(super) static CHOICE_JOB_CAPACITY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
    std::thread::Builder::new().spawn_scoped(scope, f)
}

type ExpandedNameKey<'t> = (Option<&'t str>, &'t str);
type AttrUndoEntry<'t> = (ExpandedNameKey<'t>, Option<bool>);

/// How a run of children matching one choice alternative is consumed.
struct ChoiceRun {
    /// Children to consume.
    take: u64,
    /// Fewest repetitions of the choice that hold them (at least 1).
    reps: u64,
    /// Further repetitions the same children could be split into.
    spare: u64,
}

/// Built-in base type, whiteSpace mode, and list item type of a simple value.
type SimpleValueKind = (BuiltInType, WhiteSpaceHandling, Option<BuiltInType>);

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

impl XsdValidator {
    /// Precompute per-`ComplexTypeDef` inheritance caches and zero-allocation
    /// local-name lookup indices once at the end of schema construction.
    pub(super) fn finalize_validation_caches(&mut self) {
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
            for decl in self.elements.values() {
                tr_worklist.push(&decl.type_ref);
            }
            // Also explore nested inline types inside newly discovered inline
            // types iteratively using an index cursor into `discovered_inlines`.
            let mut inline_cursor = 0usize;
            loop {
                while let Some(cm) = cm_worklist.pop() {
                    match cm {
                        ContentModel::Sequence(particles, _, _)
                        | ContentModel::Choice(particles, _, _)
                        | ContentModel::All(particles) => {
                            let mut pstack: Vec<&[Particle]> = vec![particles];
                            while let Some(slice) = pstack.pop() {
                                for p in slice {
                                    match &p.kind {
                                        ParticleKind::Element(decl) => {
                                            tr_worklist.push(&decl.type_ref);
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
                        | ContentModel::All(particles) => local_pstack.push(particles),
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
                                    if let TypeRef::Inline(inner) = &decl.type_ref {
                                        if let TypeDef::Complex(ict) = &**inner {
                                            if seen_inline.insert(Self::inline_cache_key(ict)) {
                                                discovered_inlines.push(Arc::clone(inner));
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
        // chain: `(namespace, local_name) -> required`.
        let mut active_attrs: crate::fasthash::FastHashMap<ExpandedNameKey<'_>, bool> =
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
                            Some(req) => {
                                active_attrs.insert(key, req);
                            }
                            None => {
                                active_attrs.remove(&key);
                            }
                        }
                    }
                }
                DfsStep::Enter { ct, base } => {
                    let mark = attr_undo.len();
                    let cache = Arc::new(Self::derive_complex_type_cache_indexed(
                        ct,
                        base.as_ref().map(|(c, k)| (*c, &**k)),
                        &mut active_attrs,
                        &mut attr_undo,
                    ));
                    let _ = ct.cache.set(Arc::clone(&cache));
                    // Resolve any inline complex types that directly derive
                    // from `ct` while `active_attrs` holds `ct`'s attributes.
                    if let Some(inlines) = inline_by_base.get(&(ct as *const ComplexTypeDef)) {
                        for &td in inlines {
                            if let TypeDef::Complex(ict) = &**td {
                                let imark = attr_undo.len();
                                let icache = Arc::new(Self::derive_complex_type_cache_indexed(
                                    ict,
                                    Some((ct, &*cache)),
                                    &mut active_attrs,
                                    &mut attr_undo,
                                ));
                                while attr_undo.len() > imark {
                                    let (key, prev) = attr_undo.pop().unwrap();
                                    match prev {
                                        Some(req) => {
                                            active_attrs.insert(key, req);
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
                let icache = Arc::new(Self::derive_complex_type_cache_indexed(
                    ict,
                    None,
                    &mut active_attrs,
                    &mut attr_undo,
                ));
                while attr_undo.len() > imark {
                    let (key, prev) = attr_undo.pop().unwrap();
                    match prev {
                        Some(req) => {
                            active_attrs.insert(key, req);
                        }
                        None => {
                            active_attrs.remove(&key);
                        }
                    }
                }
                attach_inline_cache(td, ict, icache, &mut inline_caches);
            }
        }

        // Any named or inline complex type not reachable from an acyclic root
        // has a derivation cycle in its ancestor chain.
        let cycle_cache = Arc::new(ComplexTypeCache::cycle());
        for td in self.types.values() {
            if let TypeDef::Complex(ct) = td {
                if ct.cache.get().is_none() {
                    let _ = ct.cache.set(Arc::clone(&cycle_cache));
                }
            }
        }
        for td in &discovered_inlines {
            if let TypeDef::Complex(ict) = &**td {
                let key = Self::inline_cache_key(ict);
                if ict.cache.get().is_none() && !inline_caches.contains_key(&key) {
                    let _ = ict.cache.set(Arc::clone(&cycle_cache));
                }
            }
        }
        self.inline_caches = inline_caches;

        // Phase 4: build zero-allocation local-name lookup tables.
        fn index_names<T>(map: &HashMap<QNameKey, T>) -> LocalNameIndex {
            let mut index = LocalNameIndex::new();
            for key in map.keys() {
                index.entry(key.1.clone()).or_default().push(key.clone());
            }
            index
        }
        self.elements_by_local = index_names(&self.elements);
        self.types_by_local = index_names(&self.types);
        self.global_attrs_by_local = index_names(&self.global_attributes);
        self.subst_by_local = index_names(&self.substitution_groups);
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
        types: &HashMap<(Option<String>, String), TypeDef>,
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

    /// Build the cache of a complex type using the DFS expanded-name
    /// membership index `active_attrs` (O(ct.attributes.len()) time and space
    /// for both extensions and restrictions).
    fn derive_complex_type_cache_indexed<'t>(
        ct: &'t ComplexTypeDef,
        base: Option<(&'t ComplexTypeDef, &ComplexTypeCache)>,
        active_attrs: &mut crate::fasthash::FastHashMap<ExpandedNameKey<'t>, bool>,
        attr_undo: &mut Vec<AttrUndoEntry<'t>>,
    ) -> ComplexTypeCache {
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
                        let prev = active_attrs.insert(key, attr.required);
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
                    if let std::collections::hash_map::Entry::Vacant(e) = active_attrs.entry(key) {
                        e.insert(attr.required);
                        attr_undo.push((key, None));
                        added.push(attr.clone());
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
                    if attr.prohibited {
                        if let Some(was_req) = active_attrs.remove(&key) {
                            attr_undo.push((key, Some(was_req)));
                            active_len -= 1;
                            required_count -= usize::from(was_req);
                            delta.push(attr.clone());
                        }
                    } else {
                        let prev = active_attrs.insert(key, attr.required);
                        attr_undo.push((key, prev));
                        match prev {
                            Some(was_req) => {
                                required_count = required_count - usize::from(was_req)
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
        ComplexTypeCache {
            has_cycle: false,
            mixed: Self::derive_effective_mixed(ct, base),
            effective_attributes,
            has_required_attr,
            effective_wildcard,
            effective_particles,
            own_sequence: OnceLock::new(),
        }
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
            has_cycle: false,
            mixed: Self::derive_effective_mixed(ct, base),
            effective_attributes,
            has_required_attr,
            effective_wildcard,
            effective_particles,
            own_sequence: OnceLock::new(),
        }
    }

    /// An extension that adds no particles keeps its base's content type,
    /// including whether that content is mixed.
    #[inline]
    fn derive_effective_mixed(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> bool {
        let adds_no_particles = match &ct.content {
            ContentModel::SimpleContent(_) => true,
            ContentModel::Sequence(items, ..) => items.is_empty(),
            _ => false,
        };
        match base {
            Some((_, base_cache)) if ct.derived_by_extension == Some(true) && adds_no_particles => {
                base_cache.mixed
            }
            _ => ct.mixed,
        }
    }

    #[inline]
    fn derive_effective_wildcard(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> Option<Arc<EffectiveWildcard>> {
        if ct.derived_by_extension == Some(true) {
            let base_wildcard = base.and_then(|(_, c)| c.effective_wildcard.as_ref());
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

    #[inline]
    fn derive_effective_particles(
        ct: &ComplexTypeDef,
        base: Option<(&ComplexTypeDef, &ComplexTypeCache)>,
    ) -> Option<Arc<SegList<Particle>>> {
        if ct.derived_by_extension != Some(true) {
            return None;
        }
        // Extension concatenates two content models. Only a sequence
        // occurring exactly once can be flattened into that outer sequence.
        fn as_particles(content: &ContentModel) -> Option<Vec<Particle>> {
            match content {
                ContentModel::Empty => Some(Vec::new()),
                ContentModel::Sequence(items, 1, MaxOccurs::Bounded(1)) => Some(items.clone()),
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
                .own_sequence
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
    fn lookup_indexed<'a, T>(
        map: &'a HashMap<QNameKey, T>,
        index: &LocalNameIndex,
        ns: Option<&str>,
        local: &str,
    ) -> Option<(&'a QNameKey, &'a T)> {
        if map.is_empty() {
            return None;
        }
        if index.is_empty() {
            // Before schema finalization only the original map is available.
            return map.get_key_value(&(ns.map(str::to_owned), local.to_owned()));
        }
        let key = index.get(local)?.iter().find(|k| k.0.as_deref() == ns)?;
        map.get_key_value(key)
    }

    #[inline]
    fn lookup_element(&self, ns: Option<&str>, local: &str) -> Option<&ElementDecl> {
        Self::lookup_indexed(&self.elements, &self.elements_by_local, ns, local).map(|(_, v)| v)
    }

    #[inline]
    fn lookup_type(&self, ns: Option<&str>, local: &str) -> Option<&TypeDef> {
        Self::lookup_indexed(&self.types, &self.types_by_local, ns, local).map(|(_, v)| v)
    }

    #[inline]
    fn lookup_global_attr(&self, ns: Option<&str>, local: &str) -> Option<&AttributeDecl> {
        Self::lookup_indexed(
            &self.global_attributes,
            &self.global_attrs_by_local,
            ns,
            local,
        )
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
    /// Finds the root element, looks up its global element declaration, and
    /// delegates to `validate_element()`. Returns a (possibly empty) list of
    /// validation errors.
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

        let (ns_uri, _pfx, local_name) = match doc.element_qname_parts(doc_elem) {
            Some(parts) => parts,
            None => return errors,
        };

        let decl = self.lookup_element(ns_uri, local_name);
        match decl {
            Some(decl) => {
                // Only enable child batching when at least 2 workers are
                // available so single-core hosts skip building job lists.
                // Only the first large run gets a worker team. All descendants
                // and subsequent runs share this per-validation budget.
                let mut parallel_available = self.effective_validation_threads() >= 2;
                self.validate_element_impl(
                    doc,
                    doc_elem,
                    decl,
                    &mut errors,
                    &mut parallel_available,
                );
            }
            None => {
                errors.push(ValidationError {
                    message: format!("No element declaration found for '{}'", local_name),
                    line: Some(doc.node_line(doc_elem)),
                    column: Some(doc.node_column(doc_elem)),
                });
            }
        }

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
    fn builtin_type_name(&self, bt: &BuiltInType) -> &'static str {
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

    /// Resolve an `xsi:type` attribute on an element.
    ///
    /// Looks for `xsi:type` in the element's attributes, parses the QName value,
    /// resolves the prefix to a namespace URI, and looks up the type in the schema
    /// or built-in type registry.
    ///
    /// Returns `None` if no `xsi:type` is present.
    fn resolve_xsi_type(&self, doc: &Document, node: NodeId) -> Option<XsiTypeResult<'_>> {
        let value = doc
            .get_attribute_ns(node, XSI_NAMESPACE, "type")?
            .trim_matches([' ', '\t', '\n', '\r']);
        let resolver = build_resolver_for_node(doc, node);
        let (ns, local) = match value.split_once(':') {
            Some((prefix, local)) => {
                let Some(uri) = resolver.resolve(prefix).filter(|_| !prefix.is_empty()) else {
                    return Some(XsiTypeResult::NotFound(value.to_owned()));
                };
                (Some(uri.as_ref()), local)
            }
            None => (resolver.resolve_default().map(|uri| uri.as_ref()), value),
        };
        if ns == Some(XS_NAMESPACE) {
            if let Some(bt) = parse_builtin_type(local) {
                return Some(XsiTypeResult::BuiltIn(bt));
            }
        }
        // Keep the exact expanded name for derivation checks, even when
        // imported schemas define multiple types with this local name.
        Some(
            match Self::lookup_indexed(&self.types, &self.types_by_local, ns, local) {
                Some((key, td)) => XsiTypeResult::Named(key, td),
                None => XsiTypeResult::NotFound(value.to_owned()),
            },
        )
    }

    /// Walk only the steps between the override and the declared type.
    /// Ancestors above the declaration do not participate in its block check.
    fn check_xsi_type(
        &self,
        override_type: &XsiTypeResult<'_>,
        decl: &ElementDecl,
    ) -> Result<(), String> {
        let (mut block_ext, mut block_rst) = (decl.block_extension, decl.block_restriction);
        if let Some(TypeDef::Complex(ct)) = self.resolve_type(&decl.type_ref) {
            block_ext |= ct.block_extension;
            block_rst |= ct.block_restriction;
        }
        let (name, mut current, mut builtin) = match override_type {
            XsiTypeResult::BuiltIn(BuiltInType::NOTATION) => {
                return Err("xs:NOTATION cannot be used as the type of an element".to_string());
            }
            XsiTypeResult::BuiltIn(bt) => (self.builtin_type_name(bt), None, bt),
            XsiTypeResult::Named(key, td) => {
                (key.1.as_str(), Some((*key, *td)), &BuiltInType::AnyType)
            }
            XsiTypeResult::NotFound(name) => return Err(format!("xsi:type '{name}' not found")),
        };
        let invalid = || format!("xsi:type '{name}' is not derived from the declared element type");
        // At most one visit per named type in an acyclic chain.
        for _ in 0..self.types.len() {
            let Some((key, td)) = current else { break };
            if matches!(&decl.type_ref, TypeRef::Named(ns, local) if (&key.0, &key.1) == (ns, local))
            {
                return Ok(());
            }
            let extension =
                matches!(td, TypeDef::Complex(ct) if ct.derived_by_extension == Some(true));
            if (extension && block_ext) || (!extension && block_rst) {
                let method = if extension {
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
                    // A restriction of xs:NMTOKENS, xs:IDREFS or xs:ENTITIES
                    // keeps that built-in list as its base. Only a list
                    // introduced by xs:list derives from xs:anySimpleType.
                    let builtin_list = matches!(
                        st.base,
                        BuiltInType::NMTOKENS | BuiltInType::IDREFS | BuiltInType::ENTITIES
                    );
                    builtin = if st.is_list && !builtin_list {
                        &BuiltInType::AnySimpleType
                    } else {
                        &st.base
                    };
                    st.base_type_ref.as_ref()
                }
            };
            current = match base {
                Some(key) => Some((key, self.types.get(key).ok_or_else(invalid)?)),
                None => None,
            };
        }
        let TypeRef::BuiltIn(declared) = &decl.type_ref else {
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
            || ns == Some(XSI_NAMESPACE)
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
        parallel_available: &mut bool,
    ) {
        // If this is an element reference, resolve the actual declaration from the
        // global elements map without cloning.
        if decl.is_ref {
            if let Some(global_decl) = self.lookup_element(decl.namespace.as_deref(), &decl.name) {
                self.validate_element_impl(doc, node, global_decl, errors, parallel_available);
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

        // Zero-materialization check for xsi:nil="true" / xsi:type (only when attributes exist)
        let mut xsi_type = None;
        let mut nilled = false;
        if doc.has_attributes(node) {
            if let Some(value) = doc.get_attribute_ns(node, XSI_NAMESPACE, "nil") {
                // cvc-elt 3.1: a non-nillable declaration prohibits the
                // attribute itself, whatever its value.
                if !decl.nillable {
                    errors.push(ValidationError {
                        message: format!("xsi:nil='{}' on non-nillable element", value),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
                match value.trim_matches([' ', '\t', '\n', '\r']) {
                    "true" | "1" => nilled = true,
                    "false" | "0" => {}
                    _ => errors.push(ValidationError {
                        message: format!("Invalid xsi:nil value '{}'", value),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    }),
                }
            }
            if nilled {
                if !decl.nillable {
                    return; // reported above
                }
                if decl.fixed.is_some() {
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

            xsi_type = self.resolve_xsi_type(doc, node);
            if let Some(ref override_type) = xsi_type {
                if let Err(message) = self.check_xsi_type(override_type, decl) {
                    errors.push(ValidationError {
                        message,
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                    return;
                }
            }
        }

        // An element with no character or element children takes the
        // declaration's fixed value, which the effective type then validates.
        let supplied = decl.fixed.as_ref().map(|f| f.text.as_str()).filter(|_| {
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
        let mut type_ref = &decl.type_ref;
        let type_def = match xsi_type {
            Some(XsiTypeResult::Named(_, td)) => Some(td),
            Some(XsiTypeResult::BuiltIn(bt)) => {
                builtin_override = TypeRef::BuiltIn(bt);
                type_ref = &builtin_override;
                None
            }
            Some(XsiTypeResult::NotFound(_)) => return, // reported by check_xsi_type
            None => self.resolve_type(type_ref),
        };

        match type_def {
            Some(TypeDef::Complex(ct)) => {
                self.validate_complex_content(
                    doc,
                    node,
                    ct,
                    errors,
                    nilled,
                    supplied,
                    parallel_available,
                );
            }
            Some(TypeDef::Simple(st)) => {
                Self::validate_simple_attributes(doc, node, errors);
                if nilled {
                    return;
                }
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
                match supplied {
                    Some(value) => self.validate_simple_type_value(value, st, doc, node, errors),
                    None => self.validate_simple_content(doc, node, st, errors),
                }
            }
            None => match type_ref {
                TypeRef::BuiltIn(bt) => match bt {
                    BuiltInType::AnyType => {
                        self.validate_children_against_global_decls(
                            doc,
                            node,
                            errors,
                            parallel_available,
                        );
                    }
                    _ => {
                        Self::validate_simple_attributes(doc, node, errors);
                        if nilled {
                            return;
                        }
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
                        match supplied {
                            Some(value) => {
                                validate_builtin_value(value, bt, doc, node, errors, self.lenient)
                            }
                            None => with_element_text(doc, node, |text| {
                                validate_builtin_value(text, bt, doc, node, errors, self.lenient);
                            }),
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

        // Check the fixed-value constraint. A simple value is compared in the
        // value space of the declared type, after each side's own whitespace
        // normalization: an xsi:type override may narrow that normalization.
        if let Some(fixed_value) = decl
            .fixed
            .as_ref()
            .filter(|_| !nilled && supplied.is_none())
        {
            let declared =
                self.simple_value_kind(&decl.type_ref, self.resolve_type(&decl.type_ref));
            let actual = if overridden {
                self.simple_value_kind(type_ref, type_def)
            } else {
                declared.clone()
            };
            with_element_text(doc, node, |text| {
                if !Self::fixed_value_matches(
                    doc,
                    node,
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

        // Evaluate identity constraints declared on this element
        if !decl.identity_constraints.is_empty() {
            self.evaluate_identity_constraints(doc, node, &decl.identity_constraints, errors);
        }
    }

    /// The built-in type whose value space a simple value belongs to, its
    /// whiteSpace mode, and the item type when the value is a list. `None`
    /// when the type has no simple value (element-only or mixed content).
    fn simple_value_kind(
        &self,
        type_ref: &TypeRef,
        type_def: Option<&TypeDef>,
    ) -> Option<SimpleValueKind> {
        let mut type_ref = type_ref;
        let mut type_def = type_def;
        // At most one visit per named type in an acyclic chain.
        for _ in 0..=self.types.len() {
            match type_def {
                Some(TypeDef::Simple(st)) => {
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
                    let item = st
                        .is_list
                        .then(|| st.item_type.clone().unwrap_or(BuiltInType::String));
                    return Some((st.base.clone(), ws, item));
                }
                Some(TypeDef::Complex(ct)) => {
                    let ContentModel::SimpleContent(inner) = &ct.content else {
                        return None;
                    };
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
                    return Some((bt.clone(), whitespace_for_type(bt), item));
                }
            }
        }
        None
    }

    /// Whether element content equals the declaration's fixed value. `actual`
    /// describes the type the content was validated against and `declared`
    /// the type the fixed value was written for.
    fn fixed_value_matches(
        doc: &Document,
        node: NodeId,
        text: &str,
        actual: Option<&SimpleValueKind>,
        fixed: &FixedValue,
        declared: Option<&SimpleValueKind>,
    ) -> bool {
        // Without a simple value on both sides only the text can be compared.
        // With one, equal text is not enough: the two sides may normalize
        // whitespace differently, or bind a prefix to different namespaces.
        let (Some((_, text_ws, _)), Some((base, fixed_ws, item))) = (actual, declared) else {
            return text == fixed.text;
        };
        let text = apply_whitespace_normalization(text, text_ws);
        let fixed_text = apply_whitespace_normalization(&fixed.text, fixed_ws);
        fn tokens(s: &str) -> impl Iterator<Item = &str> {
            s.split(crate::parser::is_xml_whitespace)
                .filter(|token| !token.is_empty())
        }
        if matches!(
            item.as_ref().unwrap_or(base),
            BuiltInType::QName | BuiltInType::NOTATION
        ) {
            // Compare expanded names: the instance's bindings against the
            // ones that were in scope at the schema declaration.
            let resolver = build_resolver_for_node(doc, node);
            let mut actual = tokens(&text);
            for expected in &fixed.qnames {
                let (Some(token), Some((expected_ns, expected_local))) = (actual.next(), expected)
                else {
                    return false;
                };
                let (ns, local) = match token.split_once(':') {
                    Some((prefix, local)) => match resolver.resolve(prefix) {
                        Some(uri) => (Some(uri.as_ref()), local),
                        None => return false,
                    },
                    None => (resolver.resolve_default().map(|uri| uri.as_ref()), token),
                };
                if local != expected_local
                    || ns.filter(|uri| !uri.is_empty()) != expected_ns.as_deref()
                {
                    return false;
                }
            }
            return actual.next().is_none();
        }
        match item {
            Some(item) => {
                let (mut left, mut right) = (tokens(&text), tokens(&fixed_text));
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

    /// Validate an element inside an already-dispatched batch: its worker
    /// team is the only one of the validation, so no budget is passed down.
    #[inline]
    fn validate_element(
        &self,
        doc: &Document,
        node: NodeId,
        decl: &ElementDecl,
        errors: &mut Vec<ValidationError>,
    ) {
        self.validate_element_impl(doc, node, decl, errors, &mut false);
    }

    #[inline]
    fn resolve_type<'a>(&'a self, type_ref: &'a TypeRef) -> Option<&'a TypeDef> {
        match type_ref {
            TypeRef::Named(ns, name) => self.lookup_type(ns.as_deref(), name),
            TypeRef::Inline(td) => Some(td.as_ref()),
            TypeRef::BuiltIn(_) => None,
        }
    }

    fn validate_children_against_global_decls(
        &self,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
        parallel_available: &mut bool,
    ) {
        for child in doc.children_iter(node) {
            if let Some((ns_uri, _pfx, local_name)) = doc.element_qname_parts(child) {
                let child_decl = self.lookup_element(ns_uri, local_name).or_else(|| {
                    if ns_uri.is_none() {
                        self.lookup_element(None, local_name)
                    } else {
                        None
                    }
                });

                if let Some(decl) = child_decl {
                    self.validate_element_impl(doc, child, decl, errors, parallel_available);
                } else {
                    self.validate_children_against_global_decls(
                        doc,
                        child,
                        errors,
                        parallel_available,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_complex_content(
        &self,
        doc: &Document,
        node: NodeId,
        ct: &ComplexTypeDef,
        errors: &mut Vec<ValidationError>,
        nilled: bool,
        supplied: Option<&str>,
        parallel_available: &mut bool,
    ) {
        // Use the precomputed schema cache: on the type itself, or in the
        // validator-owned table for inline types whose cache holds particles.
        // Compute dynamically only for uncached test-constructed
        // ComplexTypeDefs.
        let fallback_cache;
        let cache: &ComplexTypeCache = match ct.cache.get() {
            Some(c) => c,
            None => match self.inline_caches.get(&Self::inline_cache_key(ct)) {
                Some((_, c)) => c,
                None => {
                    fallback_cache = Self::complex_type_cache(ct, &self.types, false);
                    &fallback_cache
                }
            },
        };

        if cache.has_cycle {
            errors.push(ValidationError {
                message: "Complex type derivation cycle detected".to_string(),
                line: Some(doc.node_line(node)),
                column: Some(doc.node_column(node)),
            });
            return;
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
            let mut found_mask: u64 = 0;
            let mut found_wide: Vec<bool> =
                if !has_restriction && cache.has_required_attr && effective_attrs.len() > 64 {
                    vec![false; effective_attrs.len()]
                } else {
                    Vec::new()
                };
            let mut found_req_names: HashSet<(Option<&str>, &str)> =
                if has_restriction && cache.has_required_attr {
                    HashSet::with_capacity(effective_attrs.required_count().min(16))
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
                            found_req_names.insert((decl.namespace.as_deref(), decl.name.as_str()));
                        }
                    })
                };
                if let Some(attr_decl) = matched {
                    let resolved_type_ref = if attr_decl.is_ref {
                        self.lookup_global_attr(attr_decl.namespace.as_deref(), &attr_decl.name)
                            .map(|g| &g.type_ref)
                            .unwrap_or(&attr_decl.type_ref)
                    } else {
                        &attr_decl.type_ref
                    };
                    self.validate_attribute_value(attr_val, resolved_type_ref, doc, node, errors);
                    return;
                }

                // Unmatched namespace declarations and xsi:* attributes are exempt.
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
                                    self.validate_attribute_value(
                                        attr_val,
                                        &decl.type_ref,
                                        doc,
                                        node,
                                        errors,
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
                } else if found_req_names.len() < effective_attrs.required_count() {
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

        if nilled {
            return;
        }

        // Single-pass zero-materialization child scan: collect element children
        // and reject non-whitespace text in element-only content models.
        let check_non_ws_text = !cache.mixed
            && (cache.effective_particles.is_some()
                || matches!(
                    ct.content,
                    ContentModel::Sequence(..) | ContentModel::Choice(..) | ContentModel::All(..)
                ));
        let mut child_elements: Vec<NodeId> = Vec::new();
        let mut bad_text_node: Option<NodeId> = None;
        for child in doc.children_iter(node) {
            match doc.node_kind_tag_of(child) {
                Some(NodeKindTag::Element) => child_elements.push(child),
                Some(NodeKindTag::Text | NodeKindTag::CData)
                    if check_non_ws_text && bad_text_node.is_none() =>
                {
                    if let Some(text) = doc.text_content(child) {
                        if !text.chars().all(crate::parser::is_xml_whitespace) {
                            bad_text_node = Some(child);
                        }
                    }
                }
                _ => {}
            }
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
            let consumed = match merged_particles.as_slice() {
                Some(particles) => self.validate_sequence(
                    doc,
                    &child_elements,
                    particles,
                    1,
                    &MaxOccurs::Bounded(1),
                    node,
                    errors,
                    parallel_available,
                ),
                // Inherited particles are shared with the base types: walk
                // the segments in place instead of flattening them.
                None => {
                    let segments = merged_particles.segments();
                    self.validate_sequence_over(
                        doc,
                        &child_elements,
                        segments.iter(),
                        1,
                        &MaxOccurs::Bounded(1),
                        node,
                        errors,
                        parallel_available,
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
                if !cache.mixed {
                    // Empty content allows no character children at all, not
                    // even whitespace. Comments and PIs are not text.
                    with_element_text(doc, node, |text| {
                        if !text.is_empty() {
                            errors.push(ValidationError {
                                message: "Element should have empty content but contains text"
                                    .to_string(),
                                line: Some(doc.node_line(node)),
                                column: Some(doc.node_column(node)),
                            });
                        }
                    });
                }
            }
            ContentModel::Sequence(particles, min_occurs, max_occurs) => {
                let consumed = self.validate_sequence(
                    doc,
                    &child_elements,
                    particles,
                    *min_occurs,
                    max_occurs,
                    node,
                    errors,
                    parallel_available,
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
                    &child_elements,
                    particles,
                    *min_occurs,
                    max_occurs,
                    node,
                    errors,
                    parallel_available,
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
            ContentModel::All(particles) => {
                self.validate_all(
                    doc,
                    &child_elements,
                    particles,
                    node,
                    errors,
                    parallel_available,
                );
            }
            ContentModel::SimpleContent(type_ref) => {
                let mut current = type_ref.as_ref();
                let mut seen = HashSet::new();
                let failure = loop {
                    if let TypeRef::BuiltIn(bt) = current {
                        if matches!(bt, BuiltInType::AnyType) {
                            break None;
                        }
                        if !child_elements.is_empty() {
                            break Some(
                                "Simple content must not contain child elements".to_string(),
                            );
                        }
                        match supplied {
                            Some(value) => {
                                validate_builtin_value(value, bt, doc, node, errors, self.lenient)
                            }
                            None => with_element_text(doc, node, |text| {
                                validate_builtin_value(text, bt, doc, node, errors, self.lenient);
                            }),
                        }
                        break None;
                    }
                    if let TypeRef::Named(ns, name) = current {
                        if !seen.insert((ns, name)) {
                            break Some("Complex type derivation cycle detected".to_string());
                        }
                    }
                    match self.resolve_type(current) {
                        Some(TypeDef::Simple(st)) => {
                            if !child_elements.is_empty() {
                                break Some(
                                    "Simple content must not contain child elements".to_string(),
                                );
                            }
                            match supplied {
                                Some(value) => {
                                    self.validate_simple_type_value(value, st, doc, node, errors)
                                }
                                None => self.validate_simple_content(doc, node, st, errors),
                            }
                            break None;
                        }
                        Some(TypeDef::Complex(base)) => match &base.content {
                            ContentModel::SimpleContent(base_ref) => current = base_ref.as_ref(),
                            // An inherited all group keeps its unordered semantics.
                            ContentModel::All(particles) => {
                                self.validate_all(
                                    doc,
                                    &child_elements,
                                    particles,
                                    node,
                                    errors,
                                    parallel_available,
                                );
                                if !cache.mixed
                                    && doc.children_iter(node).any(|c| {
                                        doc.text_content(c).is_some_and(|text| {
                                            !text.chars().all(crate::parser::is_xml_whitespace)
                                        })
                                    })
                                {
                                    break Some("Non-whitespace text content is not allowed in element-only content".to_string());
                                }
                                break None;
                            }
                            _ => break None,
                        },
                        None => {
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
        let (_, members) = Self::lookup_indexed(
            &self.substitution_groups,
            &self.subst_by_local,
            decl.namespace.as_deref(),
            &decl.name,
        )?;
        if members
            .iter()
            .any(|m| m.1 == elem_name && m.0.as_deref() == elem_ns)
        {
            return self.find_global_element(elem_name, elem_ns);
        }
        None
    }

    /// Validate a slice of matched `(NodeId, &ElementDecl)` pairs, fanning out
    /// across up to four workers for the first large batch in a document.
    /// Error ordering matches sequential validation exactly.
    fn validate_matched_batch(
        &self,
        doc: &Document,
        jobs: &[(NodeId, &ElementDecl)],
        errors: &mut Vec<ValidationError>,
        parallel_available: &mut bool,
    ) {
        if jobs.len() < PARALLEL_VALIDATE_THRESHOLD {
            // No team starts here, so a descendant may still use the budget.
            for &(child, decl) in jobs {
                self.validate_element_impl(doc, child, decl, errors, parallel_available);
            }
            return;
        }
        if !std::mem::take(parallel_available) {
            for &(child, decl) in jobs {
                self.validate_element(doc, child, decl, errors);
            }
            return;
        }
        let n_threads = self.effective_validation_threads();
        if n_threads < 2 {
            for &(child, decl) in jobs {
                self.validate_element(doc, child, decl, errors);
            }
            return;
        }
        #[cfg(test)]
        PARALLEL_BATCHES.with(|c| c.set(c.get() + 1));

        enum ChunkTask<'scope, 'a> {
            Spawned(std::thread::ScopedJoinHandle<'scope, Vec<ValidationError>>),
            Local(&'a [(NodeId, &'a ElementDecl)]),
        }

        let chunk_size = jobs.len().div_ceil(n_threads);
        let mut per_chunk: Vec<Vec<ValidationError>> = std::thread::scope(|s| {
            let mut tasks: Vec<ChunkTask<'_, '_>> = Vec::with_capacity(n_threads);
            let mut spawn_failed = false;
            for chunk in jobs.chunks(chunk_size) {
                if spawn_failed {
                    tasks.push(ChunkTask::Local(chunk));
                    continue;
                }
                match spawn_validation_worker(s, move || {
                    let mut local_errors = Vec::new();
                    for &(child, decl) in chunk {
                        self.validate_element(doc, child, decl, &mut local_errors);
                    }
                    local_errors
                }) {
                    Ok(handle) => tasks.push(ChunkTask::Spawned(handle)),
                    Err(_) => {
                        spawn_failed = true;
                        tasks.push(ChunkTask::Local(chunk));
                    }
                }
            }
            // Validate any chunks whose thread failed to spawn on the caller
            // thread while started workers run, keeping errors in chunk order.
            let mut local_results: Vec<Option<Vec<ValidationError>>> = vec![None; tasks.len()];
            for (slot, task) in local_results.iter_mut().zip(tasks.iter()) {
                if let ChunkTask::Local(chunk) = task {
                    let mut local_errors = Vec::new();
                    for &(child, decl) in *chunk {
                        self.validate_element(doc, child, decl, &mut local_errors);
                    }
                    *slot = Some(local_errors);
                }
            }
            tasks
                .into_iter()
                .zip(local_results)
                .map(|(task, local)| match task {
                    ChunkTask::Spawned(h) => h.join().expect("XSD validation worker panicked"),
                    ChunkTask::Local(_) => local.expect("local chunk already validated"),
                })
                .collect()
        });
        for chunk_errs in per_chunk.drain(..) {
            errors.extend(chunk_errs);
        }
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
        parallel_available: &mut bool,
    ) -> usize {
        self.validate_sequence_over(
            doc,
            children,
            particles.iter(),
            compositor_min,
            compositor_max,
            parent,
            errors,
            parallel_available,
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
        parallel_available: &mut bool,
    ) -> usize
    where
        I: Iterator<Item = &'p Particle> + Clone,
    {
        let max_reps = match compositor_max {
            MaxOccurs::Bounded(n) => *n,
            MaxOccurs::Unbounded => u64::MAX,
        };

        let mut child_idx = 0;
        let mut seq_reps = 0u64;
        // One job buffer for every run of this sequence, however often it
        // repeats: short runs reuse it instead of allocating their own.
        let mut jobs: Vec<(NodeId, &ElementDecl)> = Vec::new();

        'outer: while seq_reps < max_reps {
            let start_idx = child_idx;

            for particle in particles.clone() {
                let mut count = 0u64;
                let max = match particle.max_occurs {
                    MaxOccurs::Bounded(n) => n,
                    MaxOccurs::Unbounded => u64::MAX,
                };

                match &particle.kind {
                    ParticleKind::Element(decl) => {
                        let batch = *parallel_available
                            && max >= PARALLEL_VALIDATE_THRESHOLD as u64
                            && children.len().saturating_sub(child_idx)
                                >= PARALLEL_VALIDATE_THRESHOLD;
                        #[cfg(test)]
                        if batch {
                            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
                        }
                        // Whether this run started the validation's worker
                        // team. Its later batches may then start one as well.
                        let mut owns_team = false;
                        jobs.clear();
                        while child_idx < children.len() && count < max {
                            let child = children[child_idx];
                            let Some((ns, _, local)) = doc.element_qname_parts(child) else {
                                break;
                            };
                            let matched = if local == decl.name && ns == decl.namespace.as_deref() {
                                decl
                            } else if let Some(subst) =
                                self.element_matches_with_substitution(local, ns, decl)
                            {
                                subst
                            } else {
                                break;
                            };
                            if batch {
                                jobs.push((child, matched));
                                if jobs.len() == PARALLEL_VALIDATE_MAX_BATCH {
                                    owns_team |= *parallel_available;
                                    *parallel_available = owns_team;
                                    self.validate_matched_batch(
                                        doc,
                                        &jobs,
                                        errors,
                                        parallel_available,
                                    );
                                    jobs.clear();
                                }
                            } else {
                                self.validate_element_impl(
                                    doc,
                                    child,
                                    matched,
                                    errors,
                                    parallel_available,
                                );
                            }
                            count += 1;
                            child_idx += 1;
                        }
                        if !jobs.is_empty() {
                            if owns_team {
                                *parallel_available = jobs.len() >= PARALLEL_VALIDATE_THRESHOLD;
                            }
                            self.validate_matched_batch(doc, &jobs, errors, parallel_available);
                        }
                        if owns_team {
                            *parallel_available = false;
                        }
                        if count < particle.min_occurs {
                            if seq_reps >= compositor_min && child_idx == start_idx {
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
                        let consumed = validate(
                            self,
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            particle.min_occurs,
                            &particle.max_occurs,
                            parent,
                            errors,
                            parallel_available,
                        );
                        // A failed probe for an optional repetition belongs to the
                        // following particle. Never discard errors after a match.
                        if consumed == 0
                            && child_idx == start_idx
                            && seq_reps >= compositor_min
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
                        while child_idx < children.len() && count < max {
                            let child = children[child_idx];
                            let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(child)
                            else {
                                break;
                            };
                            if wildcard_allows_namespace(namespace_constraint, elem_ns) {
                                match process_contents {
                                    ProcessContents::Skip => {}
                                    ProcessContents::Lax => {
                                        if let Some(global_decl) =
                                            self.find_global_element(elem_local, elem_ns)
                                        {
                                            self.validate_element_impl(
                                                doc,
                                                child,
                                                global_decl,
                                                errors,
                                                parallel_available,
                                            );
                                        }
                                    }
                                    ProcessContents::Strict => {
                                        if let Some(global_decl) =
                                            self.find_global_element(elem_local, elem_ns)
                                        {
                                            self.validate_element_impl(
                                                doc,
                                                child,
                                                global_decl,
                                                errors,
                                                parallel_available,
                                            );
                                        } else {
                                            errors.push(ValidationError {
                                                message: format!(
                                                    "No global element declaration found for '{}' (strict wildcard)",
                                                    elem_local
                                                ),
                                                line: Some(doc.node_line(child)),
                                                column: Some(doc.node_column(child)),
                                            });
                                        }
                                    }
                                }
                                count += 1;
                                child_idx += 1;
                            } else {
                                break;
                            }
                        }
                        if count < particle.min_occurs {
                            if seq_reps >= compositor_min && child_idx == start_idx {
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
        if seq_reps < compositor_min && !particles.clone().all(Self::particle_is_nullable) {
            errors.push(ValidationError {
                message: format!(
                    "Sequence must occur at least {} time(s), found {}",
                    compositor_min, seq_reps
                ),
                line: Some(doc.node_line(parent)),
                column: Some(doc.node_column(parent)),
            });
        }

        child_idx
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
        parallel_available: &mut bool,
    ) -> usize {
        let max_reps = match compositor_max {
            MaxOccurs::Bounded(n) => *n,
            MaxOccurs::Unbounded => u64::MAX,
        };

        // Use the same matcher in both modes. Flush pending child jobs
        // before reporting a structural error to preserve document order.
        let batch_elements = *parallel_available
            && children.len() >= PARALLEL_VALIDATE_THRESHOLD
            && particles
                .iter()
                .all(|p| matches!(p.kind, ParticleKind::Element(_)));
        #[cfg(test)]
        if batch_elements {
            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
        }
        let mut jobs = Vec::new();
        let mut child_idx = 0;
        let mut choice_reps = 0u64;
        // A run of children matching one alternative is split over as few
        // repetitions as possible. `spare_reps` counts how many more the
        // same runs could be split into, so the choice's own minOccurs can
        // still be met.
        let mut spare_reps = 0u64;

        while choice_reps < max_reps && child_idx < children.len() {
            let current_child = children[child_idx];
            let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(current_child) else {
                break;
            };

            let mut matched_any = false;

            for p in particles {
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
                            let match_child = |child: NodeId| {
                                let (cns, _, clocal) = doc.element_qname_parts(child)?;
                                if clocal == decl.name && cns == decl.namespace.as_deref() {
                                    Some(decl)
                                } else {
                                    self.element_matches_with_substitution(clocal, cns, decl)
                                }
                            };
                            let run = Self::choice_run(
                                &children[child_idx..],
                                p.min_occurs,
                                max,
                                max_reps - choice_reps,
                                |child| match_child(child).is_some(),
                            );
                            let mut count = 0u64;
                            while count < run.take {
                                let child = children[child_idx];
                                let Some(matched) = match_child(child) else {
                                    break;
                                };
                                if batch_elements && *parallel_available {
                                    jobs.push((child, matched));
                                } else {
                                    self.validate_element_impl(
                                        doc,
                                        child,
                                        matched,
                                        errors,
                                        parallel_available,
                                    );
                                }
                                child_idx += 1;
                                count += 1;
                            }
                            if count < p.min_occurs {
                                if !jobs.is_empty() {
                                    self.validate_matched_batch(
                                        doc,
                                        &jobs,
                                        errors,
                                        parallel_available,
                                    );
                                    jobs.clear();
                                }
                                errors.push(ValidationError {
                                    message: format!(
                                        "Expected at least {} occurrence(s) of element '{}' in choice, found {}",
                                        p.min_occurs, decl.name, count
                                    ),
                                    line: Some(doc.node_line(current_child)),
                                    column: Some(doc.node_column(current_child)),
                                });
                            }
                            spare_reps = spare_reps.saturating_add(run.spare);
                            choice_reps += run.reps - 1;
                            matched_any = true;
                            break;
                        }
                    }
                    ParticleKind::Sequence(sub_particles) => {
                        let sub_min = p.min_occurs;
                        let sub_max = &p.max_occurs;
                        let before_errors = errors.len();
                        let consumed = self.validate_sequence(
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            sub_min,
                            sub_max,
                            parent,
                            errors,
                            parallel_available,
                        );
                        if consumed > 0 {
                            child_idx += consumed;
                            matched_any = true;
                            break;
                        } else if errors.len() > before_errors {
                            errors.truncate(before_errors);
                        }
                    }
                    ParticleKind::Choice(sub_particles) => {
                        let sub_min = p.min_occurs;
                        let sub_max = &p.max_occurs;
                        let before_errors = errors.len();
                        let consumed = self.validate_choice(
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            sub_min,
                            sub_max,
                            parent,
                            errors,
                            parallel_available,
                        );
                        if consumed > 0 {
                            child_idx += consumed;
                            matched_any = true;
                            break;
                        } else if errors.len() > before_errors {
                            errors.truncate(before_errors);
                        }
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
                            let run = Self::choice_run(
                                &children[child_idx..],
                                p.min_occurs,
                                max,
                                max_reps - choice_reps,
                                |child| {
                                    doc.element_qname_parts(child).is_some_and(|(cns, _, _)| {
                                        wildcard_allows_namespace(namespace_constraint, cns)
                                    })
                                },
                            );
                            let mut count = 0u64;
                            while count < run.take {
                                let child = children[child_idx];
                                let Some((cns, _, clocal)) = doc.element_qname_parts(child) else {
                                    break;
                                };
                                if wildcard_allows_namespace(namespace_constraint, cns) {
                                    match process_contents {
                                        ProcessContents::Skip => {}
                                        ProcessContents::Lax => {
                                            if let Some(global_decl) =
                                                self.find_global_element(clocal, cns)
                                            {
                                                self.validate_element_impl(
                                                    doc,
                                                    child,
                                                    global_decl,
                                                    errors,
                                                    parallel_available,
                                                );
                                            }
                                        }
                                        ProcessContents::Strict => {
                                            if let Some(global_decl) =
                                                self.find_global_element(clocal, cns)
                                            {
                                                self.validate_element_impl(
                                                    doc,
                                                    child,
                                                    global_decl,
                                                    errors,
                                                    parallel_available,
                                                );
                                            } else {
                                                errors.push(ValidationError {
                                                    message: format!(
                                                        "No global element declaration found for '{}' (strict wildcard)",
                                                        clocal
                                                    ),
                                                    line: Some(doc.node_line(child)),
                                                    column: Some(doc.node_column(child)),
                                                });
                                            }
                                        }
                                    }
                                    child_idx += 1;
                                    count += 1;
                                } else {
                                    break;
                                }
                            }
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
        if !jobs.is_empty() {
            self.validate_matched_batch(doc, &jobs, errors, parallel_available);
        }
        if choice_reps.saturating_add(spare_reps) < compositor_min
            && !Self::choice_is_nullable(particles)
        {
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
        child_idx
    }

    /// Decide how much of the run of `children` matching one choice
    /// alternative (occurring `min..=max` times) to consume when `remaining`
    /// repetitions of the choice are left.
    ///
    /// `k` repetitions hold between `k * min` and `k * max` children, so the
    /// longest prefix that some `k <= remaining` can hold is taken, as the
    /// fewest repetitions that hold it. A run shorter than `min` is taken
    /// whole as one repetition for the caller to report.
    fn choice_run(
        children: &[NodeId],
        min: u64,
        max: u64,
        remaining: u64,
        mut matches: impl FnMut(NodeId) -> bool,
    ) -> ChoiceRun {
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
        ChoiceRun {
            take,
            reps,
            spare: most.saturating_sub(reps),
        }
    }

    fn choice_is_nullable(particles: &[Particle]) -> bool {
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
    fn particle_is_nullable(particle: &Particle) -> bool {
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
    /// In an all group, each particle can appear at most once, and order doesn't matter.
    /// Required particles (min_occurs > 0) must all be present.
    /// Supports both element particles and wildcard particles.
    fn validate_all(
        &self,
        doc: &Document,
        children: &[NodeId],
        particles: &[Particle],
        parent: NodeId,
        errors: &mut Vec<ValidationError>,
        parallel_available: &mut bool,
    ) {
        let mut matched = vec![false; particles.len()];

        for &child in children {
            if let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(child) {
                let mut found = false;
                for (i, particle) in particles.iter().enumerate() {
                    match &particle.kind {
                        ParticleKind::Element(decl) => {
                            let direct =
                                decl.name == elem_local && elem_ns == decl.namespace.as_deref();
                            let subst_decl = if !direct {
                                self.element_matches_with_substitution(elem_local, elem_ns, decl)
                            } else {
                                None
                            };
                            if direct || subst_decl.is_some() {
                                if matched[i] {
                                    errors.push(ValidationError {
                                        message: format!(
                                            "Duplicate element '{}' in all group",
                                            elem_local
                                        ),
                                        line: Some(doc.node_line(child)),
                                        column: Some(doc.node_column(child)),
                                    });
                                } else {
                                    matched[i] = true;
                                    if let Some(sd) = subst_decl {
                                        self.validate_element_impl(
                                            doc,
                                            child,
                                            sd,
                                            errors,
                                            parallel_available,
                                        );
                                    } else {
                                        self.validate_element_impl(
                                            doc,
                                            child,
                                            decl,
                                            errors,
                                            parallel_available,
                                        );
                                    }
                                }
                                found = true;
                                break;
                            }
                        }
                        ParticleKind::Any {
                            namespace_constraint,
                            process_contents,
                        } if wildcard_allows_namespace(namespace_constraint, elem_ns) => {
                            matched[i] = true;
                            match process_contents {
                                ProcessContents::Skip => {}
                                ProcessContents::Lax => {
                                    if let Some(global_decl) =
                                        self.find_global_element(elem_local, elem_ns)
                                    {
                                        self.validate_element_impl(
                                            doc,
                                            child,
                                            global_decl,
                                            errors,
                                            parallel_available,
                                        );
                                    }
                                }
                                ProcessContents::Strict => {
                                    if let Some(global_decl) =
                                        self.find_global_element(elem_local, elem_ns)
                                    {
                                        self.validate_element_impl(
                                            doc,
                                            child,
                                            global_decl,
                                            errors,
                                            parallel_available,
                                        );
                                    } else {
                                        errors.push(ValidationError {
                                            message: format!(
                                                "No global element declaration found for '{}' (strict wildcard)",
                                                elem_local
                                            ),
                                            line: Some(doc.node_line(child)),
                                            column: Some(doc.node_column(child)),
                                        });
                                    }
                                }
                            }
                            found = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if !found {
                    errors.push(ValidationError {
                        message: format!("Unexpected element '{}' in all group", elem_local),
                        line: Some(doc.node_line(child)),
                        column: Some(doc.node_column(child)),
                    });
                }
            }
        }

        // Check required elements
        for (i, particle) in particles.iter().enumerate() {
            if particle.min_occurs > 0 && !matched[i] {
                if let ParticleKind::Element(decl) = &particle.kind {
                    errors.push(ValidationError {
                        message: format!(
                            "Required element '{}' is missing in all group",
                            decl.name
                        ),
                        line: Some(doc.node_line(parent)),
                        column: Some(doc.node_column(parent)),
                    });
                }
            }
        }
    }

    /// Validate a value string against a simple type definition, walking
    /// `base_type_ref` and `item_type_ref` links iteratively so inherited
    /// facets are enforced in base-to-derived order without copying ancestor
    /// facet vectors into every derived type.
    fn validate_simple_type_value(
        &self,
        text: &str,
        st: &SimpleTypeDef,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
    ) {
        // Fast path for non-list simple types without a named base_type_ref
        // (avoids allocating a `Vec<&SimpleTypeDef>` on every leaf element/attr).
        if !st.is_list && st.base_type_ref.is_none() {
            if st.facets.is_empty() {
                validate_builtin_value(text, &st.base, doc, node, errors, self.lenient);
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
            validate_builtin_value(text, &st.base, doc, node, errors, self.lenient);
            for facet in &st.facets {
                validate_facet(
                    text,
                    facet,
                    &st.base,
                    doc,
                    node,
                    errors,
                    self.enforce_qname_length_facets,
                );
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
            // List type: value is whitespace-separated items
            let items: Vec<&str> = text
                .split(crate::parser::is_xml_whitespace)
                .filter(|s| !s.is_empty())
                .collect();

            // Validate each item against the item type
            if let Some(ref item_bt) = st.item_type {
                // Collect item-type derivation chain(s) once per value rather
                // than re-walking for every list item.
                let mut item_ref_chain: Vec<&SimpleTypeDef> = Vec::new();
                for layer in chain.iter().rev() {
                    if let Some(ref item_key) = layer.item_type_ref {
                        let Some(TypeDef::Simple(item_st)) = self.types.get(item_key) else {
                            continue;
                        };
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

                for item in &items {
                    validate_builtin_value(item, item_bt, doc, node, errors, self.lenient);
                    // Validate facets inherited from named itemType chains
                    for item_layer in &item_ref_chain {
                        for facet in &item_layer.facets {
                            validate_facet(
                                item,
                                facet,
                                item_bt,
                                doc,
                                node,
                                errors,
                                self.enforce_qname_length_facets,
                            );
                        }
                    }
                    // Validate inline item facets declared directly on `<xs:list><xs:simpleType>`
                    for layer in chain.iter().rev() {
                        for facet in &layer.item_facets {
                            validate_facet(
                                item,
                                facet,
                                item_bt,
                                doc,
                                node,
                                errors,
                                self.enforce_qname_length_facets,
                            );
                        }
                    }
                }
            }

            // Validate list-level facets (length counts items, not chars)
            for layer in chain.iter().rev() {
                for facet in &layer.facets {
                    validate_list_facet(&items, facet, text, doc, node, errors);
                }
            }
        } else {
            validate_builtin_value(text, &st.base, doc, node, errors, self.lenient);

            // Validate facets in base-to-derived order
            for layer in chain.iter().rev() {
                for facet in &layer.facets {
                    validate_facet(
                        text,
                        facet,
                        &st.base,
                        doc,
                        node,
                        errors,
                        self.enforce_qname_length_facets,
                    );
                }
            }
        }
    }

    /// Validate simple (text) content of an element against a simple type definition.
    ///
    /// Handles both list types (whitespace-separated items validated individually)
    /// and atomic types. Applies XSD whiteSpace normalization before validation.
    fn validate_simple_content(
        &self,
        doc: &Document,
        node: NodeId,
        st: &SimpleTypeDef,
        errors: &mut Vec<ValidationError>,
    ) {
        with_element_text(doc, node, |raw_text| {
            self.validate_simple_type_value(raw_text, st, doc, node, errors);
        });
    }

    fn validate_attribute_value(
        &self,
        value: &str,
        type_ref: &TypeRef,
        doc: &Document,
        node: NodeId,
        errors: &mut Vec<ValidationError>,
    ) {
        match type_ref {
            TypeRef::BuiltIn(bt) => {
                validate_builtin_value(value, bt, doc, node, errors, self.lenient);
            }
            TypeRef::Inline(td) => {
                if let TypeDef::Simple(st) = td.as_ref() {
                    self.validate_simple_type_value(value, st, doc, node, errors);
                }
            }
            TypeRef::Named(ns, name) => match self.lookup_type(ns.as_deref(), name) {
                Some(TypeDef::Simple(st)) => {
                    self.validate_simple_type_value(value, st, doc, node, errors);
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
                            validate_builtin_value(value, &bt, doc, node, errors, self.lenient);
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
