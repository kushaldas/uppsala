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
    apply_whitespace_normalization, validate_builtin_value, validate_facet, validate_list_facet,
    whitespace_for_type,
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

/// Result of resolving an `xsi:type` attribute on an element.
///
/// When an instance element carries `xsi:type`, the validator resolves it to one of:
/// - A built-in XSD type (e.g. `xs:int`)
/// - A named schema type (simple or complex)
/// - Not found (error case)
enum XsiTypeResult {
    /// A built-in XSD type like xs:string, xs:int, etc.
    BuiltIn(BuiltInType),
    /// A named type definition from the schema.
    Named(Box<TypeDef>),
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
        self.elements_vec.clear();
        self.elements_by_local.clear();
        for (k, v) in &self.elements {
            let idx = self.elements_vec.len();
            self.elements_by_local
                .entry(k.1.clone())
                .or_default()
                .push(idx);
            self.elements_vec.push((k.clone(), v.clone()));
        }

        self.types_vec.clear();
        self.types_by_local.clear();
        for (k, v) in &self.types {
            let idx = self.types_vec.len();
            self.types_by_local
                .entry(k.1.clone())
                .or_default()
                .push(idx);
            self.types_vec.push((k.clone(), v.clone()));
        }

        self.global_attrs_vec.clear();
        self.global_attrs_by_local.clear();
        for (k, v) in &self.global_attributes {
            let idx = self.global_attrs_vec.len();
            self.global_attrs_by_local
                .entry(k.1.clone())
                .or_default()
                .push(idx);
            self.global_attrs_vec.push((k.clone(), v.clone()));
        }

        self.subst_by_local.clear();
        for (head_key, members) in &self.substitution_groups {
            self.subst_by_local
                .entry(head_key.1.clone())
                .or_default()
                .push((head_key.clone(), members.clone()));
        }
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
            effective_attributes,
            has_required_attr,
            effective_wildcard,
            effective_particles,
            own_sequence: OnceLock::new(),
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
        let (base_ct, base_cache) = base?;
        let base_particles = match &base_cache.effective_particles {
            Some(merged) => Arc::clone(merged),
            // No further merging needed: the base type's own particles.
            None => base_cache
                .own_sequence
                .get_or_init(|| match &base_ct.content {
                    ContentModel::Sequence(particles, _, _) => {
                        Some(SegList::root(particles.clone()))
                    }
                    ContentModel::Empty => Some(SegList::root(Vec::new())),
                    _ => None, // Can't merge non-sequence base content
                })
                .clone()?,
        };
        let own_particles = match &ct.content {
            ContentModel::Sequence(particles, _, _) => particles.clone(),
            ContentModel::Empty => Vec::new(),
            _ => return None,
        };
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
    fn lookup_element(&self, ns: Option<&str>, local: &str) -> Option<&ElementDecl> {
        if let Some(indices) = self.elements_by_local.get(local) {
            for &idx in indices {
                let (k, decl) = &self.elements_vec[idx];
                if k.0.as_deref() == ns {
                    return Some(decl);
                }
            }
            return None;
        }
        if !self.elements_vec.is_empty() {
            return None;
        }
        let key = (ns.map(|s| s.to_string()), local.to_string());
        self.elements.get(&key)
    }

    #[inline]
    fn lookup_type(&self, ns: Option<&str>, local: &str) -> Option<&TypeDef> {
        if let Some(indices) = self.types_by_local.get(local) {
            for &idx in indices {
                let (k, td) = &self.types_vec[idx];
                if k.0.as_deref() == ns {
                    return Some(td);
                }
            }
            return None;
        }
        if !self.types_vec.is_empty() {
            return None;
        }
        let key = (ns.map(|s| s.to_string()), local.to_string());
        self.types.get(&key)
    }

    #[inline]
    fn lookup_global_attr(&self, ns: Option<&str>, local: &str) -> Option<&AttributeDecl> {
        if let Some(indices) = self.global_attrs_by_local.get(local) {
            for &idx in indices {
                let (k, decl) = &self.global_attrs_vec[idx];
                if k.0.as_deref() == ns {
                    return Some(decl);
                }
            }
            return None;
        }
        if !self.global_attrs_vec.is_empty() {
            return None;
        }
        let key = (ns.map(|s| s.to_string()), local.to_string());
        self.global_attributes.get(&key)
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

        let decl = self.lookup_element(ns_uri, local_name).or_else(|| {
            if ns_uri.is_none() {
                self.lookup_element(None, local_name)
            } else {
                None
            }
        });

        match decl {
            Some(decl) => {
                // Only enable child batching when at least 2 workers are
                // available so single-core hosts skip building job lists.
                let allow_parallel = self.effective_validation_threads() >= 2;
                self.validate_element_impl(doc, doc_elem, decl, &mut errors, allow_parallel);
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
    fn resolve_xsi_type(&self, doc: &Document, node: NodeId) -> Option<XsiTypeResult> {
        // Fast zero-materialization lookup for {http://www.w3.org/2001/XMLSchema-instance}type
        if !doc.has_attributes(node) {
            return None;
        }
        let xsi_type_value = doc.get_attribute_ns(node, XSI_NAMESPACE, "type")?;

        // Parse the QName value (may be prefixed like "xs:int")
        let (prefix, local_name) = if let Some(colon_pos) = xsi_type_value.find(':') {
            (
                Some(&xsi_type_value[..colon_pos]),
                &xsi_type_value[colon_pos + 1..],
            )
        } else {
            (None, xsi_type_value)
        };

        // Resolve prefix to namespace URI
        let type_ns = if let Some(pfx) = prefix {
            let resolver = build_resolver_for_node(doc, node);
            resolver.resolve(pfx).map(|s| s.to_string())
        } else {
            let resolver = build_resolver_for_node(doc, node);
            resolver.resolve_default().map(|s| s.to_string())
        };

        // Check if it's a built-in XSD type
        if type_ns.as_deref() == Some(XS_NAMESPACE) {
            if let Some(bt) = parse_builtin_type(local_name) {
                return Some(XsiTypeResult::BuiltIn(bt));
            }
        }

        // Try looking up in schema types (zero-alloc)
        if let Some(td) = self.lookup_type(type_ns.as_deref(), local_name) {
            return Some(XsiTypeResult::Named(Box::new(td.clone())));
        }
        if let Some(td) = self.lookup_type(None, local_name) {
            return Some(XsiTypeResult::Named(Box::new(td.clone())));
        }

        Some(XsiTypeResult::NotFound(xsi_type_value.to_string()))
    }

    /// Check if xsi:type substitution is blocked by element or type block constraints.
    ///
    /// Per XSD §3.4.4.2 "Type Derivation OK (Complex)", blocking is checked against:
    /// 1. The element declaration's block (`decl_block_ext`/`decl_block_rst`) — blocks any
    ///    derivation step in the entire chain that uses the blocked method.
    /// 2. The declared type's block (`decl_type_block_ext`/`decl_type_block_rst`) — same rule,
    ///    applied to the type that the element declaration refers to.
    ///
    /// Intermediate types' block constraints do NOT affect xsi:type substitution checking.
    ///
    /// Returns `Some(error_message)` if blocked, `None` if allowed.
    fn check_type_substitution_blocked(
        &self,
        xsi_type: &TypeDef,
        decl_block_ext: bool,
        decl_block_rst: bool,
        decl_type_block_ext: bool,
        decl_type_block_rst: bool,
    ) -> Option<String> {
        // Walk up the derivation chain of the xsi:type type.
        // Track which derivation methods appear in the chain.
        let mut has_extension_in_chain = false;
        let mut has_restriction_in_chain = false;
        let mut current = xsi_type;
        let mut seen = HashSet::new();

        while let TypeDef::Complex(ct) = current {
            let is_extension = match ct.derived_by_extension {
                Some(true) => true,
                Some(false) => false,
                None => break, // Not derived, we're at a root type
            };

            if is_extension {
                has_extension_in_chain = true;
            } else {
                has_restriction_in_chain = true;
            }

            // Check element-level block against accumulated chain
            if has_extension_in_chain && decl_block_ext {
                return Some(
                    "Type substitution blocked: derivation chain includes extension, which is blocked by element declaration".to_string(),
                );
            }
            if has_restriction_in_chain && decl_block_rst {
                return Some(
                    "Type substitution blocked: derivation chain includes restriction, which is blocked by element declaration".to_string(),
                );
            }

            // Check the declared type's block against accumulated chain
            if has_extension_in_chain && decl_type_block_ext {
                return Some(
                    "Type substitution blocked: derivation chain includes extension, which is blocked by the declared type".to_string(),
                );
            }
            if has_restriction_in_chain && decl_type_block_rst {
                return Some(
                    "Type substitution blocked: derivation chain includes restriction, which is blocked by the declared type".to_string(),
                );
            }

            // Move up to base type
            if let Some(ref base_key) = ct.base_type {
                if !seen.insert(base_key.clone()) {
                    return Some(format!(
                        "Type derivation cycle detected involving '{}'",
                        base_key.1
                    ));
                }
                if let Some(base_td) = self.types.get(base_key) {
                    current = base_td;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        None
    }

    /// Check if `xsi_type` is the declared type or derived from it.
    ///
    /// The declared element type is given as a `TypeRef`. Returns `true` if the
    /// xsi:type is valid for substitution (ignoring block constraints).
    fn is_type_derived_from_decl(&self, xsi_type: &TypeDef, decl_type_ref: &TypeRef) -> bool {
        // Get the declared type's key (namespace, local_name)
        let decl_key = match decl_type_ref {
            TypeRef::Named(ns, name) => (ns.clone(), name.clone()),
            TypeRef::BuiltIn(bt) => {
                // xsi:type is always a named type here, AnyType allows everything
                if *bt == BuiltInType::AnyType {
                    return true;
                }
                // For other built-in types, the xsi:type must match exactly
                // (named schema types can't derive from built-in complex types normally)
                return false;
            }
            TypeRef::Inline(_) => {
                // Inline (anonymous) type — xsi:type substitution is not meaningful
                // since you can't name the declared type. Allow it.
                return true;
            }
        };

        // Check if xsi:type IS the declared type
        let xsi_key = match xsi_type {
            TypeDef::Complex(ct) => {
                if let Some(ref name) = ct.name {
                    // Try to match: check if namespace+name matches decl_key
                    // We need the type's namespace. Walk through the types map to find it.
                    if let Some(found_key) = self.find_type_key_by_typedef(xsi_type) {
                        if found_key == decl_key {
                            return true;
                        }
                        found_key
                    } else {
                        // Anonymous type — can't be the same as a named declared type
                        (None, name.clone())
                    }
                } else {
                    return false; // anonymous type, can't match
                }
            }
            TypeDef::Simple(st) => {
                if let Some(ref name) = st.name {
                    if let Some(found_key) = self.find_type_key_by_typedef(xsi_type) {
                        if found_key == decl_key {
                            return true;
                        }
                        found_key
                    } else {
                        (None, name.clone())
                    }
                } else {
                    return false;
                }
            }
        };

        // Walk the derivation chain of xsi:type to see if it eventually derives from decl_key
        self.is_derived_from(&xsi_key, &decl_key)
    }

    /// Find the key in `self.types` that corresponds to a given `TypeDef`.
    ///
    /// Searches the types map by matching the type's name field against the map's
    /// local name component. Returns the full `(Option<namespace>, name)` key.
    fn find_type_key_by_typedef(&self, td: &TypeDef) -> Option<(Option<String>, String)> {
        let name = match td {
            TypeDef::Complex(ct) => ct.name.as_ref()?,
            TypeDef::Simple(st) => st.name.as_ref()?,
        };
        // Look for it in the types map
        for key in self.types.keys() {
            if &key.1 == name {
                return Some(key.clone());
            }
        }
        None
    }

    /// Check if a type identified by `type_key` is derived (directly or transitively)
    /// from a type identified by `ancestor_key`.
    ///
    /// Walks up the derivation chain (via `base_type` links on complex types) up to
    /// 50 levels deep to prevent infinite loops.
    fn is_derived_from(
        &self,
        type_key: &(Option<String>, String),
        ancestor_key: &(Option<String>, String),
    ) -> bool {
        let mut current_key = type_key.clone();
        // Walk up to 50 levels to avoid infinite loops
        for _ in 0..50 {
            if let Some(td) = self.types.get(&current_key) {
                match td {
                    TypeDef::Complex(ct) => {
                        if let Some(ref base_key) = ct.base_type {
                            if base_key == ancestor_key {
                                return true;
                            }
                            current_key = base_key.clone();
                        } else {
                            return false; // no base type
                        }
                    }
                    TypeDef::Simple(_st) => {
                        // Simple types derive from their base built-in type
                        // For now, we can't easily walk the chain for simple types
                        // since base is a BuiltInType, not a key
                        return false;
                    }
                }
            } else {
                return false;
            }
        }
        false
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
        allow_parallel: bool,
    ) {
        // If this is an element reference, resolve the actual declaration from the
        // global elements map without cloning.
        if decl.is_ref {
            if let Some(global_decl) = self.lookup_element(decl.namespace.as_deref(), &decl.name) {
                self.validate_element_impl(doc, node, global_decl, errors, allow_parallel);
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
        if doc.has_attributes(node) {
            let xsi_nil_value = doc.get_attribute_ns(node, XSI_NAMESPACE, "nil");
            if xsi_nil_value == Some("true") || xsi_nil_value == Some("1") {
                if !decl.nillable {
                    errors.push(ValidationError {
                        message: "xsi:nil='true' on non-nillable element".to_string(),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                    return;
                }
                let has_children = self.element_has_child_elements(doc, node);
                let has_text = with_element_text(doc, node, |text| !text.trim().is_empty());
                if has_children || has_text {
                    errors.push(ValidationError {
                        message: "Element with xsi:nil='true' must have no content".to_string(),
                        line: Some(doc.node_line(node)),
                        column: Some(doc.node_column(node)),
                    });
                }
                return;
            }

            // Check for xsi:type override
            if let Some(xsi_type_ref) = self.resolve_xsi_type(doc, node) {
                match xsi_type_ref {
                    XsiTypeResult::BuiltIn(bt) => {
                        if bt == BuiltInType::NOTATION {
                            errors.push(ValidationError {
                                message: "xs:NOTATION cannot be used as the type of an element"
                                    .to_string(),
                                line: Some(doc.node_line(node)),
                                column: Some(doc.node_column(node)),
                            });
                            return;
                        }
                        if bt == BuiltInType::AnyType {
                            self.validate_children_against_global_decls(doc, node, errors);
                        } else {
                            if self.element_has_child_elements(doc, node) {
                                errors.push(ValidationError {
                                    message: format!(
                                        "Element with xsi:type '{}' must not have child elements",
                                        self.builtin_type_name(&bt)
                                    ),
                                    line: Some(doc.node_line(node)),
                                    column: Some(doc.node_column(node)),
                                });
                                return;
                            }
                            with_element_text(doc, node, |text| {
                                validate_builtin_value(text, &bt, doc, node, errors, self.lenient);
                            });
                        }
                        return;
                    }
                    XsiTypeResult::Named(td) => {
                        if !self.is_type_derived_from_decl(&td, &decl.type_ref) {
                            let type_name = match td.as_ref() {
                                TypeDef::Complex(ct) => ct.name.as_deref().unwrap_or("anonymous"),
                                TypeDef::Simple(st) => st.name.as_deref().unwrap_or("anonymous"),
                            };
                            errors.push(ValidationError {
                                message: format!(
                                    "xsi:type '{}' is not derived from the declared element type",
                                    type_name,
                                ),
                                line: Some(doc.node_line(node)),
                                column: Some(doc.node_column(node)),
                            });
                            return;
                        }
                        let (decl_type_block_ext, decl_type_block_rst) = match &decl.type_ref {
                            TypeRef::Named(ns, name) => {
                                if let Some(TypeDef::Complex(ct)) =
                                    self.lookup_type(ns.as_deref(), name)
                                {
                                    (ct.block_extension, ct.block_restriction)
                                } else {
                                    (false, false)
                                }
                            }
                            _ => (false, false),
                        };
                        if let Some(block_msg) = self.check_type_substitution_blocked(
                            &td,
                            decl.block_extension,
                            decl.block_restriction,
                            decl_type_block_ext,
                            decl_type_block_rst,
                        ) {
                            errors.push(ValidationError {
                                message: block_msg,
                                line: Some(doc.node_line(node)),
                                column: Some(doc.node_column(node)),
                            });
                            return;
                        }
                        match *td {
                            TypeDef::Complex(ct) => {
                                self.validate_complex_content(
                                    doc,
                                    node,
                                    &ct,
                                    errors,
                                    allow_parallel,
                                );
                            }
                            TypeDef::Simple(st) => {
                                if self.element_has_child_elements(doc, node) {
                                    errors.push(ValidationError {
                                        message:
                                            "Element with simple xsi:type must not have child elements"
                                                .to_string(),
                                        line: Some(doc.node_line(node)),
                                        column: Some(doc.node_column(node)),
                                    });
                                    return;
                                }
                                self.validate_simple_content(doc, node, &st, errors);
                            }
                        }
                        return;
                    }
                    XsiTypeResult::NotFound(type_name) => {
                        errors.push(ValidationError {
                            message: format!("xsi:type '{}' not found", type_name),
                            line: Some(doc.node_line(node)),
                            column: Some(doc.node_column(node)),
                        });
                        return;
                    }
                }
            }
        }

        let type_def = self.resolve_type(&decl.type_ref);

        match type_def {
            Some(TypeDef::Complex(ct)) => {
                self.validate_complex_content(doc, node, ct, errors, allow_parallel);
            }
            Some(TypeDef::Simple(st)) => {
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
                self.validate_simple_content(doc, node, st, errors);
            }
            None => match &decl.type_ref {
                TypeRef::BuiltIn(bt) => match bt {
                    BuiltInType::AnyType => {
                        self.validate_children_against_global_decls(doc, node, errors);
                    }
                    _ => {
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
                        with_element_text(doc, node, |text| {
                            validate_builtin_value(text, bt, doc, node, errors, self.lenient);
                        });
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

        // Check fixed-value constraint (raw lexical comparison, no whitespace normalization)
        if let Some(ref fixed_value) = decl.fixed {
            with_element_text(doc, node, |text| {
                if text != *fixed_value {
                    errors.push(ValidationError {
                        message: format!(
                            "Element '{}' has fixed value '{}' but content is '{}'",
                            decl.name, fixed_value, text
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

    #[inline]
    fn validate_element(
        &self,
        doc: &Document,
        node: NodeId,
        decl: &ElementDecl,
        errors: &mut Vec<ValidationError>,
    ) {
        self.validate_element_impl(doc, node, decl, errors, false);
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
                    self.validate_element(doc, child, decl, errors);
                } else {
                    self.validate_children_against_global_decls(doc, child, errors);
                }
            }
        }
    }

    fn validate_complex_content(
        &self,
        doc: &Document,
        node: NodeId,
        ct: &ComplexTypeDef,
        errors: &mut Vec<ValidationError>,
        allow_parallel: bool,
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
                if attr_local == "xmlns"
                    || attr_prefix == Some("xmlns")
                    || attr_ns == Some(XSI_NAMESPACE)
                {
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

        // Single-pass zero-materialization child scan: collect element children
        // and reject non-whitespace text in element-only content models.
        let check_non_ws_text = !ct.mixed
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
                    allow_parallel,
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
                        allow_parallel,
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
                if !ct.mixed {
                    with_element_text(doc, node, |text| {
                        if !text.trim().is_empty() {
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
                    allow_parallel,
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
                    allow_parallel,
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
                self.validate_all(doc, &child_elements, particles, node, errors);
            }
            ContentModel::SimpleContent(type_ref) => {
                let mut current = type_ref.as_ref();
                let mut seen = Vec::new();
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
                        with_element_text(doc, node, |text| {
                            validate_builtin_value(text, bt, doc, node, errors, self.lenient);
                        });
                        break None;
                    }
                    if let TypeRef::Named(ns, name) = current {
                        if seen.contains(&(ns, name)) {
                            break Some("Complex type derivation cycle detected".to_string());
                        }
                        seen.push((ns, name));
                    }
                    match self.resolve_type(current) {
                        Some(TypeDef::Simple(st)) => {
                            if !child_elements.is_empty() {
                                break Some(
                                    "Simple content must not contain child elements".to_string(),
                                );
                            }
                            self.validate_simple_content(doc, node, st, errors);
                            break None;
                        }
                        Some(TypeDef::Complex(base)) => match &base.content {
                            ContentModel::SimpleContent(base_ref) => current = base_ref.as_ref(),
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
        if self.subst_by_local.is_empty() && self.substitution_groups.is_empty() {
            return None;
        }
        if let Some(entries) = self.subst_by_local.get(decl.name.as_str()) {
            for (head_key, members) in entries {
                if head_key.0 == decl.namespace {
                    if members
                        .iter()
                        .any(|m| m.1 == elem_name && m.0.as_deref() == elem_ns)
                    {
                        return self.find_global_element(elem_name, elem_ns);
                    }
                    return None;
                }
            }
            return None;
        }
        if !self.subst_by_local.is_empty() {
            return None;
        }
        let head_key = (decl.namespace.clone(), decl.name.clone());
        if let Some(members) = self.substitution_groups.get(&head_key) {
            if members
                .iter()
                .any(|m| m.1 == elem_name && m.0.as_deref() == elem_ns)
            {
                return self.find_global_element(elem_name, elem_ns);
            }
        }
        None
    }

    /// Validate a slice of matched `(NodeId, &ElementDecl)` pairs, fanning out
    /// across up to 4 worker threads when `allow_parallel` is true and the batch
    /// is large enough (e.g. `<EntityDescriptor>` children of a large aggregate).
    /// Error ordering matches sequential validation exactly.
    fn validate_matched_batch(
        &self,
        doc: &Document,
        jobs: &[(NodeId, &ElementDecl)],
        errors: &mut Vec<ValidationError>,
        allow_parallel: bool,
    ) {
        if !allow_parallel || jobs.len() < PARALLEL_VALIDATE_THRESHOLD {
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
        allow_parallel: bool,
    ) -> usize {
        self.validate_sequence_over(
            doc,
            children,
            particles.iter(),
            compositor_min,
            compositor_max,
            parent,
            errors,
            allow_parallel,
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
        allow_parallel: bool,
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
                        if allow_parallel
                            && max >= PARALLEL_VALIDATE_THRESHOLD as u64
                            && children.len().saturating_sub(child_idx)
                                >= PARALLEL_VALIDATE_THRESHOLD
                        {
                            #[cfg(test)]
                            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
                            let mut jobs: Vec<(NodeId, &ElementDecl)> = Vec::new();
                            while child_idx < children.len() && count < max {
                                let child = children[child_idx];
                                let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(child)
                                else {
                                    break;
                                };
                                if elem_local == decl.name && elem_ns == decl.namespace.as_deref() {
                                    jobs.push((child, decl));
                                    count += 1;
                                    child_idx += 1;
                                } else if let Some(subst_decl) = self
                                    .element_matches_with_substitution(elem_local, elem_ns, decl)
                                {
                                    jobs.push((child, subst_decl));
                                    count += 1;
                                    child_idx += 1;
                                } else {
                                    break;
                                }
                            }
                            self.validate_matched_batch(doc, &jobs, errors, true);
                        } else {
                            while child_idx < children.len() && count < max {
                                let child = children[child_idx];
                                let Some((elem_ns, _, elem_local)) = doc.element_qname_parts(child)
                                else {
                                    break;
                                };
                                if elem_local == decl.name && elem_ns == decl.namespace.as_deref() {
                                    self.validate_element_impl(
                                        doc,
                                        child,
                                        decl,
                                        errors,
                                        allow_parallel && max == 1,
                                    );
                                    count += 1;
                                    child_idx += 1;
                                } else if let Some(subst_decl) = self
                                    .element_matches_with_substitution(elem_local, elem_ns, decl)
                                {
                                    self.validate_element_impl(
                                        doc,
                                        child,
                                        subst_decl,
                                        errors,
                                        allow_parallel && max == 1,
                                    );
                                    count += 1;
                                    child_idx += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        if count < particle.min_occurs {
                            if seq_reps >= compositor_min {
                                child_idx = start_idx;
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
                    ParticleKind::Sequence(sub_particles) => {
                        let sub_min = particle.min_occurs;
                        let sub_max = &particle.max_occurs;
                        let before = errors.len();
                        let consumed = self.validate_sequence(
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            sub_min,
                            sub_max,
                            parent,
                            errors,
                            allow_parallel,
                        );
                        child_idx += consumed;
                        if errors.len() > before {
                            break 'outer;
                        }
                    }
                    ParticleKind::Choice(sub_particles) => {
                        let sub_min = particle.min_occurs;
                        let sub_max = &particle.max_occurs;
                        let consumed = self.validate_choice(
                            doc,
                            &children[child_idx..],
                            sub_particles,
                            sub_min,
                            sub_max,
                            parent,
                            errors,
                            allow_parallel,
                        );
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
                                            self.validate_element(doc, child, global_decl, errors);
                                        }
                                    }
                                    ProcessContents::Strict => {
                                        if let Some(global_decl) =
                                            self.find_global_element(elem_local, elem_ns)
                                        {
                                            self.validate_element(doc, child, global_decl, errors);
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
                            if seq_reps >= compositor_min {
                                child_idx = start_idx;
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

        if seq_reps < compositor_min {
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
        allow_parallel: bool,
    ) -> usize {
        let max_reps = match compositor_max {
            MaxOccurs::Bounded(n) => *n,
            MaxOccurs::Unbounded => u64::MAX,
        };

        if children.is_empty() {
            if compositor_min > 0 {
                let nullable = particles.iter().any(Self::particle_is_nullable);
                if !nullable && !particles.is_empty() {
                    errors.push(ValidationError {
                        message: "Expected one of the choice alternatives".to_string(),
                        line: Some(doc.node_line(parent)),
                        column: Some(doc.node_column(parent)),
                    });
                }
            }
            return 0;
        }

        // Parallel fast path for large repeating element-only choices (e.g.
        // SAML `<EntitiesDescriptor>`'s `<choice maxOccurs="unbounded">` over
        // `EntityDescriptor | EntitiesDescriptor`).
        if allow_parallel
            && children.len() >= PARALLEL_VALIDATE_THRESHOLD
            && particles
                .iter()
                .all(|p| matches!(p.kind, ParticleKind::Element(_)))
        {
            #[cfg(test)]
            BATCH_COLLECTED.with(|c| c.set(c.get() + 1));
            let mut child_idx = 0usize;
            let mut choice_reps = 0u64;
            let mut jobs: Vec<(NodeId, &ElementDecl)> = Vec::new();
            // Structural errors, each tagged with the number of jobs matched
            // before it so it is reported exactly where serial validation
            // would report it: after the errors of those children.
            let mut structural_errors: Vec<(usize, ValidationError)> = Vec::new();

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
                    let ParticleKind::Element(decl) = &p.kind else {
                        unreachable!()
                    };
                    let direct = decl.name == elem_local && elem_ns == decl.namespace.as_deref();
                    let subst = if !direct {
                        self.element_matches_with_substitution(elem_local, elem_ns, decl)
                    } else {
                        None
                    };
                    if direct || subst.is_some() {
                        let max = match p.max_occurs {
                            MaxOccurs::Bounded(n) => n,
                            MaxOccurs::Unbounded => u64::MAX,
                        };
                        let mut count = 0u64;
                        while child_idx < children.len() && count < max {
                            let child = children[child_idx];
                            let Some((cns, _, clocal)) = doc.element_qname_parts(child) else {
                                break;
                            };
                            if clocal == decl.name && cns == decl.namespace.as_deref() {
                                jobs.push((child, decl));
                                child_idx += 1;
                                count += 1;
                            } else if let Some(cs) =
                                self.element_matches_with_substitution(clocal, cns, decl)
                            {
                                jobs.push((child, cs));
                                child_idx += 1;
                                count += 1;
                            } else {
                                break;
                            }
                        }
                        if count < p.min_occurs {
                            structural_errors.push((
                                jobs.len(),
                                ValidationError {
                                    message: format!(
                                        "Expected at least {} occurrence(s) of element '{}' in choice, found {}",
                                        p.min_occurs, decl.name, count
                                    ),
                                    line: Some(doc.node_line(current_child)),
                                    column: Some(doc.node_column(current_child)),
                                },
                            ));
                        }
                        matched_any = true;
                        break;
                    }
                }
                if !matched_any {
                    let nullable = particles.iter().any(Self::particle_is_nullable);
                    if choice_reps < compositor_min && !nullable {
                        structural_errors.push((
                            jobs.len(),
                            ValidationError {
                                message: format!(
                                    "Element '{}' does not match any choice alternative",
                                    elem_local
                                ),
                                line: Some(doc.node_line(current_child)),
                                column: Some(doc.node_column(current_child)),
                            },
                        ));
                    }
                    break;
                }
                choice_reps += 1;
            }

            #[cfg(test)]
            CHOICE_JOB_CAPACITY.with(|c| c.set(jobs.capacity()));

            // Validate the matched children in batches split at each
            // structural error (none in a valid document: one batch).
            let mut validated = 0usize;
            for (at, error) in structural_errors {
                self.validate_matched_batch(doc, &jobs[validated..at], errors, true);
                validated = at;
                errors.push(error);
            }
            self.validate_matched_batch(doc, &jobs[validated..], errors, true);

            if choice_reps < compositor_min && child_idx == 0 && errors.is_empty() {
                let nullable = particles.iter().any(Self::particle_is_nullable);
                if !nullable && !particles.is_empty() {
                    errors.push(ValidationError {
                        message: "Expected one of the choice alternatives".to_string(),
                        line: Some(doc.node_line(parent)),
                        column: Some(doc.node_column(parent)),
                    });
                }
            }
            return child_idx;
        }

        let mut child_idx = 0;
        let mut choice_reps = 0u64;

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
                            let mut count = 0u64;
                            while child_idx < children.len() && count < max {
                                let child = children[child_idx];
                                let Some((cns, _, clocal)) = doc.element_qname_parts(child) else {
                                    break;
                                };
                                if clocal == decl.name && cns == decl.namespace.as_deref() {
                                    self.validate_element(doc, child, decl, errors);
                                    child_idx += 1;
                                    count += 1;
                                } else if let Some(child_subst) =
                                    self.element_matches_with_substitution(clocal, cns, decl)
                                {
                                    self.validate_element(doc, child, child_subst, errors);
                                    child_idx += 1;
                                    count += 1;
                                } else {
                                    break;
                                }
                            }
                            if count < p.min_occurs {
                                errors.push(ValidationError {
                                    message: format!(
                                        "Expected at least {} occurrence(s) of element '{}' in choice, found {}",
                                        p.min_occurs, decl.name, count
                                    ),
                                    line: Some(doc.node_line(current_child)),
                                    column: Some(doc.node_column(current_child)),
                                });
                            }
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
                            false,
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
                            false,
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
                            let mut count = 0u64;
                            while child_idx < children.len() && count < max {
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
                                                self.validate_element(
                                                    doc,
                                                    child,
                                                    global_decl,
                                                    errors,
                                                );
                                            }
                                        }
                                        ProcessContents::Strict => {
                                            if let Some(global_decl) =
                                                self.find_global_element(clocal, cns)
                                            {
                                                self.validate_element(
                                                    doc,
                                                    child,
                                                    global_decl,
                                                    errors,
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
                            matched_any = count > 0;
                            if matched_any {
                                break;
                            }
                        }
                    }
                }
            }

            if !matched_any {
                let nullable = particles.iter().any(Self::particle_is_nullable);
                if choice_reps < compositor_min && !nullable {
                    errors.push(ValidationError {
                        message: format!(
                            "Element '{}' does not match any choice alternative",
                            elem_local
                        ),
                        line: Some(doc.node_line(current_child)),
                        column: Some(doc.node_column(current_child)),
                    });
                }
                break;
            }

            choice_reps += 1;
        }

        if choice_reps < compositor_min && child_idx == 0 && errors.is_empty() {
            let nullable = particles.iter().any(Self::particle_is_nullable);
            if !nullable && !particles.is_empty() {
                errors.push(ValidationError {
                    message: "Expected one of the choice alternatives".to_string(),
                    line: Some(doc.node_line(parent)),
                    column: Some(doc.node_column(parent)),
                });
            }
        }

        child_idx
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
            ParticleKind::Choice(subs) => subs.iter().any(Self::particle_is_nullable),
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
                                        self.validate_element(doc, child, sd, errors);
                                    } else {
                                        self.validate_element(doc, child, decl, errors);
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
                                        self.validate_element(doc, child, global_decl, errors);
                                    }
                                }
                                ProcessContents::Strict => {
                                    if let Some(global_decl) =
                                        self.find_global_element(elem_local, elem_ns)
                                    {
                                        self.validate_element(doc, child, global_decl, errors);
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
            let items: Vec<&str> = text.split_whitespace().collect();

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
