//! XSD type definitions and core data structures.
//!
//! Contains all the structs and enums that represent the XSD type system:
//! element declarations, type definitions (simple and complex), content models,
//! particles, facets, wildcards, identity constraints, and built-in types.
//!
//! These types are used throughout the XSD validation pipeline — from schema
//! parsing (builder/parser) through validation.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use super::wildcard::{intersect_namespace_constraints, wildcard_allows_namespace};

/// Sentinel for an unstamped or unresolved schema component index.
pub(super) const UNRESOLVED_INDEX: u32 = u32::MAX;

/// Component map keyed by [`QNameKey`] (`(Option<String>, String)`), backed by
/// a dense `entries` table and indexed by local name so:
/// - validation lookups by `(Option<&str>, &str)` do a single `HashMap` probe,
/// - pre-stamped schema references (`resolved_ref` / `resolved_type`) resolve
///   in O(1) via direct `entries[idx]` indexing with zero hashing.
#[derive(Debug, Clone)]
pub(crate) struct QNameMap<T> {
    entries: Vec<(QNameKey, T)>,
    by_local: HashMap<String, Vec<usize>>,
}

impl<T> Default for QNameMap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> QNameMap<T> {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            by_local: HashMap::new(),
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.by_local.clear();
    }

    #[inline]
    pub(crate) fn get_by_index(&self, idx: u32) -> Option<&T> {
        if idx == UNRESOLVED_INDEX {
            None
        } else {
            self.entries.get(idx as usize).map(|(_, v)| v)
        }
    }

    #[inline]
    pub(crate) fn get_by_parts(&self, ns: Option<&str>, local: &str) -> Option<(&QNameKey, &T)> {
        if self.entries.is_empty() {
            return None;
        }
        let indices = self.by_local.get(local)?;
        for &idx in indices {
            let (k, v) = &self.entries[idx];
            if k.0.as_deref() == ns {
                return Some((k, v));
            }
        }
        None
    }

    #[inline]
    pub(crate) fn get(&self, key: &QNameKey) -> Option<&T> {
        self.get_by_parts(key.0.as_deref(), &key.1).map(|(_, v)| v)
    }

    #[inline]
    pub(crate) fn get_key_value(&self, key: &QNameKey) -> Option<(&QNameKey, &T)> {
        self.get_by_parts(key.0.as_deref(), &key.1)
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, key: &QNameKey) -> Option<&mut T> {
        let indices = self.by_local.get(&key.1)?;
        for &idx in indices {
            if self.entries[idx].0 .0 == key.0 {
                return Some(&mut self.entries[idx].1);
            }
        }
        None
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn contains_key(&self, key: &QNameKey) -> bool {
        self.get(key).is_some()
    }

    pub(crate) fn insert(&mut self, key: QNameKey, value: T) -> Option<T> {
        let indices = self.by_local.entry(key.1.clone()).or_default();
        for &idx in indices.iter() {
            if self.entries[idx].0 .0 == key.0 {
                return Some(std::mem::replace(&mut self.entries[idx].1, value));
            }
        }
        let idx = self.entries.len();
        self.entries.push((key, value));
        indices.push(idx);
        None
    }

    pub(crate) fn insert_unique(&mut self, key: QNameKey, value: T) -> Result<(), String> {
        let indices = self.by_local.entry(key.1.clone()).or_default();
        if indices.iter().any(|&idx| self.entries[idx].0 .0 == key.0) {
            return Err(key.1);
        }
        let idx = self.entries.len();
        self.entries.push((key, value));
        indices.push(idx);
        Ok(())
    }

    pub(crate) fn remove(&mut self, key: &QNameKey) -> Option<T> {
        let indices = self.by_local.get_mut(&key.1)?;
        let pos = indices
            .iter()
            .position(|&idx| self.entries[idx].0 .0 == key.0)?;
        let removed_idx = indices.swap_remove(pos);
        if indices.is_empty() {
            self.by_local.remove(&key.1);
        }
        let last_idx = self.entries.len() - 1;
        let (_, val) = self.entries.swap_remove(removed_idx);
        if removed_idx != last_idx {
            let moved_local = &self.entries[removed_idx].0 .1;
            if let Some(moved_indices) = self.by_local.get_mut(moved_local) {
                for slot in moved_indices.iter_mut() {
                    if *slot == last_idx {
                        *slot = removed_idx;
                        break;
                    }
                }
            }
        }
        Some(val)
    }

    pub(crate) fn index_snapshot(&self) -> HashMap<String, Vec<(Option<String>, u32)>> {
        let mut snap: HashMap<String, Vec<(Option<String>, u32)>> =
            HashMap::with_capacity(self.by_local.len());
        for (idx, (k, _)) in self.entries.iter().enumerate() {
            if let Ok(u) = u32::try_from(idx) {
                if u != UNRESOLVED_INDEX {
                    snap.entry(k.1.clone()).or_default().push((k.0.clone(), u));
                }
            }
        }
        snap
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &QNameKey> {
        self.entries.iter().map(|(k, _)| k)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &T> {
        self.entries.iter().map(|(_, val)| val)
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().map(|(_, val)| val)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&QNameKey, &T)> {
        self.entries.iter().map(|(k, val)| (k, val))
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&QNameKey, &mut T)> {
        self.entries.iter_mut().map(|(k, val)| (&*k, val))
    }

    #[cfg(test)]
    pub(crate) fn entries_for_local(&self, local: &str) -> Vec<&QNameKey> {
        self.by_local
            .get(local)
            .map(|indices| indices.iter().map(|&idx| &self.entries[idx].0).collect())
            .unwrap_or_default()
    }
}

impl<T> std::ops::Index<&QNameKey> for QNameMap<T> {
    type Output = T;

    fn index(&self, key: &QNameKey) -> &Self::Output {
        self.get(key).expect("no entry found for key")
    }
}

impl<T> Extend<(QNameKey, T)> for QNameMap<T> {
    fn extend<I: IntoIterator<Item = (QNameKey, T)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

/// Type alias for substitution group maps: head element key -> vec of member element keys.
pub(super) type SubstitutionGroupMap = QNameMap<Vec<(Option<String>, String)>>;

/// An XSD validator that holds a compiled schema and validates documents against it.
///
/// Built from a parsed XSD schema document via [`XsdValidator::from_schema`] or
/// [`XsdValidator::from_schema_with_base_path`]. Holds all top-level declarations
/// (elements, types, attributes, groups) and provides the [`validate`](XsdValidator::validate)
/// method to check instance documents.
pub struct XsdValidator {
    /// Top-level element declarations: (namespace_uri, local_name) -> ElementDecl
    pub(super) elements: QNameMap<ElementDecl>,
    /// Named type definitions: (namespace_uri, local_name) -> TypeDef
    pub(super) types: QNameMap<TypeDef>,
    /// Expanded names of notation declarations across the composed schema.
    pub(super) notations: HashSet<QNameKey>,
    /// Global attribute declarations: (namespace_uri, local_name) -> AttributeDecl
    pub(super) global_attributes: QNameMap<AttributeDecl>,
    /// Attribute group definitions: (namespace_uri, local_name) -> AttributeGroupDef
    pub(super) attribute_groups: HashMap<(Option<String>, String), AttributeGroupDef>,
    /// Model group definitions: (namespace_uri, local_name) -> ModelGroupDef
    pub(super) model_groups: HashMap<(Option<String>, String), ModelGroupDef>,
    /// Shared definitions for xs:key, xs:unique and xs:keyref references.
    pub(super) identities: HashMap<QNameKey, IdentityConstraint>,
    /// Whether to enforce length/minLength/maxLength facets on QName and NOTATION types.
    /// NIST tests expect these to be ignored (Bug #4009), MS tests expect enforcement.
    /// Default: true (enforce).
    pub(super) enforce_qname_length_facets: bool,
    /// Substitution group membership: head_key -> vec of member keys (transitive).
    /// Each key is (namespace, local_name).
    pub(super) substitution_groups: SubstitutionGroupMap,
    /// libxml2-compatible lenient datatype validation. When `true`, datatype
    /// checks that are stricter than libxml2 are relaxed (currently: `anyURI`
    /// accepts values containing spaces). Default `false` (strict, spec-faithful).
    /// See [`XsdValidator::set_lenient`].
    pub(super) lenient: bool,
    /// Validation caches of inline complex types whose cache holds content
    /// particles, keyed by the address of the type definition. Owned here
    /// rather than by the type so the particles (which own inline types) can
    /// never form a reference cycle with the type they are cached for.
    pub(super) inline_caches: InlineCacheTable,
    /// Worker threads for parallel sibling validation; 0 selects the OS
    /// parallelism (capped at 4).
    pub(super) validation_threads: usize,
    /// Scan for absent attributes only if defaults can supply IDs or inherited values.
    pub(super) has_context_defaults: bool,
}

/// See [`XsdValidator::inline_caches`]. Each entry keeps its type definition
/// alive so the address used as key cannot be reused while the entry exists.
pub(crate) type InlineCacheTable =
    crate::fasthash::FastHashMap<usize, (Arc<TypeDef>, Arc<ComplexTypeCache>)>;

pub(crate) type QNameKey = (Option<String>, String);

/// A type table is evaluated in document order. Only the final alternative
/// may omit its test, in which case it supplies the default type.
#[derive(Debug, Clone)]
pub(super) struct TypeAlternative {
    pub(super) test: Option<super::assertion::XPathTest>,
    pub(super) ty: TypeRef,
}

/// An element declaration parsed from the schema.
///
/// Represents either a top-level (global) element or a local element within
/// a content model. Contains the element's name, namespace, type reference,
/// and optional features like nillability and substitution groups. Occurrence
/// constraints belong to the containing [`Particle`].
#[derive(Debug, Clone)]
pub(crate) struct ElementDecl {
    /// Expanded group members already carry their author's QName bindings.
    pub(super) from_group: bool,
    /// Cloning a group preserves the component's identity (§3.17.6.1).
    pub(super) origin: Arc<()>,
    pub(super) name: String,
    pub(super) namespace: Option<String>,
    pub(super) type_ref: TypeRef,
    pub(super) alternatives: Vec<TypeAlternative>,
    pub(super) nillable: bool,
    /// Block constraint on this element (blocks xsi:type substitution).
    pub(super) block_extension: bool,
    pub(super) block_restriction: bool,
    /// True if this element was created from an `<element ref="..."/>` reference.
    /// At validation time, the actual type is resolved from the global element map.
    pub(super) is_ref: bool,
    /// The first head supplies the type if the declaration omitted it.
    pub(super) substitution_heads: Vec<QNameKey>,
    pub(super) inherit_head_type: bool,
    pub(super) block_substitution: bool,
    pub(super) final_extension: bool,
    pub(super) final_restriction: bool,
    /// Whether this element is abstract (cannot appear directly in instances).
    pub(super) is_abstract: bool,
    /// Supplied when the element is empty and not nilled (cvc-elt 5.1).
    pub(super) value_constraint: Option<Box<ValueConstraint>>,
    /// Identity constraints declared on this element.
    pub(super) identity_constraints: Vec<IdentityUse>,
    /// Pre-stamped index into `XsdValidator::elements` when `is_ref` is true.
    pub(super) resolved_ref: u32,
    /// Pre-stamped index into `XsdValidator::types` when `type_ref` is `Named`.
    pub(super) resolved_type: u32,
}

/// Schema-supplied value of an element, attribute declaration, or attribute use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ValueConstraint {
    pub(super) is_fixed: bool,
    /// The attribute value as written.
    pub(super) text: String,
    /// Types can be resolved after composition. Save the environment once,
    /// without interpreting the literal as a sequence of names.
    pub(super) bindings: Arc<std::collections::BTreeMap<String, String>>,
}

impl ValueConstraint {
    /// An absent default namespace is legal. A missing explicit prefix is not.
    pub(super) fn namespace(&self, prefix: &str) -> Option<&str> {
        if prefix.is_empty() {
            Some(self.bindings.get("").map_or("", String::as_str))
        } else {
            self.bindings.get(prefix).map(String::as_str)
        }
    }
}

/// §3.11.2. A reference reuses the original selector and field bindings
/// but evaluates them in the scope of the referencing element.
#[derive(Debug, Clone)]
pub(super) enum IdentityUse {
    Definition(Box<IdentityConstraint>),
    Reference(QNameKey, IdentityConstraintKind),
}

/// An identity constraint (xs:key, xs:unique, xs:keyref).
///
/// Identity constraints enforce uniqueness and referential integrity within
/// a scope defined by the selector XPath expression. Fields identify the
/// values that make up the constraint key.
#[derive(Debug, Clone)]
pub(crate) struct IdentityConstraint {
    /// Cloning a group preserves the component's identity (§3.17.6.1).
    pub(super) origin: Arc<()>,
    /// Expanded name of the constraint, independent of the element's form.
    pub(super) name: QNameKey,
    /// Kind: Key, Unique, or KeyRef.
    pub(super) kind: IdentityConstraintKind,
    /// XPath selector expression (restricted subset).
    pub(super) selector: String,
    /// XPath field expressions (restricted subset). One or more.
    pub(super) fields: Vec<String>,
    /// For keyref: the name of the referred key/unique constraint.
    pub(super) refer: Option<QNameKey>,
    /// Prefix bindings visible from the selector XPath expression.
    pub(super) selector_namespaces: HashMap<String, String>,
    /// Prefix bindings visible from each field XPath expression.
    pub(super) field_namespaces: Vec<HashMap<String, String>>,
}

/// The kind of identity constraint.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IdentityConstraintKind {
    Key,
    Unique,
    KeyRef,
}

/// Reference to a type - either a named type or an anonymous inline type.
///
/// Used in element declarations and simple content to point to the type
/// that governs validation. Can be a named reference (resolved at validation
/// time), an inline anonymous type, or a direct built-in type reference.
#[derive(Debug, Clone)]
pub(crate) enum TypeRef {
    Named(Option<String>, String), // (namespace, local_name)
    Inline(Arc<TypeDef>),
    BuiltIn(BuiltInType),
}

/// A type definition (complex or simple).
#[derive(Debug, Clone)]
pub(crate) enum TypeDef {
    Complex(ComplexTypeDef),
    Simple(SimpleTypeDef),
}
/// Namespace constraint for attribute/element wildcards.
///
/// Defines which namespaces are allowed or disallowed by a wildcard
/// (`xs:any` or `xs:anyAttribute`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum NamespaceConstraint {
    /// ##any — any namespace
    Any,
    /// ##other — any namespace other than the target namespace
    Other(Option<String>), // holds the target namespace to exclude
    /// ##local — no namespace (unqualified attributes only)
    Local,
    /// ##targetNamespace — only the target namespace
    TargetNamespace(Option<String>), // holds the target namespace
    /// Explicit list of namespace URIs
    List(Vec<String>),
    /// Any namespace-qualified name, but not no-namespace names.
    NotLocal,
    /// Any namespace-qualified name except the listed namespace URIs.
    Not(Vec<String>),
    /// Any namespace, including no namespace, except the listed namespace URIs.
    AnyExcept(Vec<String>),
}

/// processContents for wildcards.
///
/// Controls how content matched by a wildcard is validated:
/// - `Strict`: require a governing declaration or type.
/// - `Lax`: assess known declarations and types, including on descendants.
/// - `Skip`: no validation performed
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProcessContents {
    Skip,
    Lax,
    Strict,
}

/// An attribute wildcard (xs:anyAttribute).
///
/// Allows attributes from specified namespaces with configurable validation
/// strictness. Used in complex type definitions to allow extensibility.
#[derive(Debug, Clone)]
pub(crate) struct AttributeWildcard {
    pub(super) namespace_constraint: NamespaceConstraint,
    pub(super) process_contents: ProcessContents,
}

impl AttributeWildcard {
    /// Section 3.6.2.2 keeps the local wildcard's processing mode, or the
    /// first referenced group's mode when there is no local wildcard.
    /// An empty intersection is still a constraint on subsequent groups.
    pub(super) fn intersect_with(&mut self, other: &Self) {
        self.namespace_constraint = intersect_namespace_constraints(
            &self.namespace_constraint,
            &other.namespace_constraint,
        )
        .unwrap_or_else(|| NamespaceConstraint::List(Vec::new()));
    }
}

/// An attribute group definition (for resolving attributeGroup refs).
///
/// Groups a set of attribute declarations and an optional attribute wildcard
/// that can be referenced by name from complex type definitions.
#[derive(Debug, Clone)]
pub(crate) struct AttributeGroupDef {
    /// Direct edges only. Consumers materialize the reachable uses once.
    pub(super) references: Vec<QNameKey>,
    pub(super) attributes: Vec<AttributeDecl>,
    pub(super) wildcard: Option<AttributeWildcard>,
}

/// A model group definition (for resolving xs:group refs).
///
/// Contains a content model (sequence, choice, or all) that can be
/// referenced by name from complex type definitions.
#[derive(Debug, Clone)]
pub(crate) struct ModelGroupDef {
    /// The content model compositor (sequence, choice, or all) with its particles.
    pub(super) content: ContentModel,
}

/// The occurrence range belongs to the reference, even if a later
/// xs:redefine replaces the group's compositor.
#[derive(Debug, Clone)]
pub(crate) struct ModelGroupRef {
    pub(super) key: QNameKey,
    pub(super) min_occurs: u64,
    pub(super) max_occurs: MaxOccurs,
}

impl ModelGroupRef {
    /// Instantiate the current group definition with this use's bounds.
    pub(super) fn instantiate(
        &self,
        group: &ModelGroupDef,
    ) -> crate::error::XmlResult<ContentModel> {
        Ok(match &group.content {
            ContentModel::Sequence(ps, ..) => {
                ContentModel::Sequence(ps.clone(), self.min_occurs, self.max_occurs)
            }
            ContentModel::Choice(ps, ..) => {
                ContentModel::Choice(ps.clone(), self.min_occurs, self.max_occurs)
            }
            ContentModel::All(ps, _) => {
                if !matches!(self.max_occurs, MaxOccurs::Bounded(1)) {
                    return Err(crate::error::XmlError::validation(
                        "A reference to an xs:all group must have maxOccurs of 1",
                    ));
                }
                ContentModel::All(ps.clone(), self.min_occurs)
            }
            other => other.clone(),
        })
    }
}

/// Number of list segments [`Segs`] holds without a heap allocation; deeper
/// derivation chains than this are rare in practice.
const SEG_INLINE: usize = 6;

/// An immutable list built by appending a type's own items to its base type's
/// list, sharing the base list instead of copying it.
///
/// A derivation chain of N types that each add one item therefore retains N
/// items in total rather than the N²/2 a flattened copy per type would, and
/// building or dropping a list never recurses along the chain.
#[derive(Debug)]
pub(crate) struct SegList<T> {
    /// The inherited prefix (always non-empty when present).
    base: Option<Arc<SegList<T>>>,
    /// Items this list appends after `base` (empty only for an empty list).
    own: Vec<T>,
    /// Total number of items, inherited ones included.
    len: usize,
    /// Number of segments, inherited ones included.
    nsegs: usize,
}

impl<T> SegList<T> {
    pub(super) fn prefix(&self) -> Option<&Arc<Self>> {
        self.base.as_ref()
    }

    /// A list holding exactly `own`.
    pub(super) fn root(own: Vec<T>) -> Arc<Self> {
        let len = own.len();
        Arc::new(SegList {
            base: None,
            own,
            len,
            nsegs: usize::from(len != 0),
        })
    }

    /// The list `base` followed by `own`, sharing `base`.
    pub(super) fn extend(base: &Arc<Self>, own: Vec<T>) -> Arc<Self> {
        if own.is_empty() {
            return Arc::clone(base);
        }
        if base.len == 0 {
            return Self::root(own);
        }
        Arc::new(SegList {
            len: base.len + own.len(),
            nsegs: base.nsegs + 1,
            base: Some(Arc::clone(base)),
            own,
        })
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// Whether this list's inherited prefix is `other` itself (shared, not
    /// copied).
    #[cfg(test)]
    pub(super) fn shares_base(&self, other: &Arc<Self>) -> bool {
        self.base.as_ref().is_some_and(|b| Arc::ptr_eq(b, other))
    }

    /// Number of items this list stores itself, inherited ones excluded.
    #[cfg(test)]
    pub(super) fn own_len(&self) -> usize {
        self.own.len()
    }

    /// Items stored directly on this segment, inherited ones excluded.
    #[cfg(test)]
    pub(super) fn own_slice(&self) -> &[T] {
        &self.own
    }

    /// The whole list as one slice when nothing is inherited (the common
    /// case, and the allocation-free fast path of validation).
    #[inline]
    pub(super) fn as_slice(&self) -> Option<&[T]> {
        if self.base.is_none() {
            Some(&self.own)
        } else {
            None
        }
    }

    /// Find an item and its index in list order. Segments are searched from
    /// the most derived one, so this needs no [`Segs`] view; callers rely on
    /// at most one item matching `pred` across segments.
    #[inline]
    pub(super) fn find_indexed(&self, mut pred: impl FnMut(&T) -> bool) -> Option<(usize, &T)> {
        let mut node = self;
        loop {
            let offset = node.len - node.own.len();
            if let Some(i) = node.own.iter().position(&mut pred) {
                return Some((offset + i, &node.own[i]));
            }
            node = node.base.as_deref()?;
        }
    }

    /// The list's segments in order (inherited items first).
    #[inline]
    pub(super) fn segments(&self) -> Segs<'_, T> {
        let mut segs = Segs {
            inline: [&[]; SEG_INLINE],
            heap: Vec::new(),
            n: self.nsegs,
        };
        if self.nsegs > SEG_INLINE {
            segs.heap = vec![&[][..]; self.nsegs];
        }
        let slots: &mut [&[T]] = if self.nsegs > SEG_INLINE {
            &mut segs.heap
        } else {
            &mut segs.inline[..self.nsegs]
        };
        let mut node = self;
        for slot in slots.iter_mut().rev() {
            *slot = &node.own;
            match node.base.as_deref() {
                Some(base) => node = base,
                None => break,
            }
        }
        segs
    }
}

impl<T> Drop for SegList<T> {
    fn drop(&mut self) {
        // Unlink the inherited chain iteratively: the default recursive drop
        // would overflow the stack on a long derivation chain.
        let mut next = self.base.take();
        while let Some(node) = next {
            next = match Arc::into_inner(node) {
                Some(mut sole) => sole.base.take(),
                None => None,
            };
        }
    }
}

/// The ordered segments of a [`SegList`], borrowed for one validation call.
pub(crate) struct Segs<'s, T> {
    inline: [&'s [T]; SEG_INLINE],
    heap: Vec<&'s [T]>,
    n: usize,
}

impl<'s, T> Segs<'s, T> {
    #[inline]
    pub(super) fn as_slices(&self) -> &[&'s [T]] {
        if self.heap.is_empty() {
            &self.inline[..self.n]
        } else {
            &self.heap
        }
    }

    /// Iterate every item in list order.
    #[inline]
    pub(super) fn iter(
        &self,
    ) -> std::iter::Flatten<std::iter::Copied<std::slice::Iter<'_, &'s [T]>>> {
        self.as_slices().iter().copied().flatten()
    }
}

/// Persistent effective attribute wildcard for a complex type.
///
/// Extensions share their base type's constraint list via [`SegList`] rather
/// than copying inherited namespace lists into every derived type. An attribute
/// namespace is allowed iff any constraint in `constraints` allows it, while
/// `process_contents` comes from the most-derived wildcard.
#[derive(Debug, Clone)]
pub(crate) struct EffectiveWildcard {
    pub(super) constraints: Arc<SegList<NamespaceConstraint>>,
    pub(super) process_contents: ProcessContents,
}

impl EffectiveWildcard {
    #[inline]
    pub(super) fn from_wildcard(wc: &AttributeWildcard) -> Arc<Self> {
        Arc::new(EffectiveWildcard {
            constraints: SegList::root(vec![wc.namespace_constraint.clone()]),
            process_contents: wc.process_contents.clone(),
        })
    }

    #[inline]
    pub(super) fn extend(base: &Arc<Self>, derived: &AttributeWildcard) -> Arc<Self> {
        let constraints = if derived.namespace_constraint == NamespaceConstraint::Any {
            SegList::root(vec![NamespaceConstraint::Any])
        } else if matches!(
            base.constraints.as_slice(),
            Some([NamespaceConstraint::Any])
        ) {
            Arc::clone(&base.constraints)
        } else {
            SegList::extend(
                &base.constraints,
                vec![derived.namespace_constraint.clone()],
            )
        };
        Arc::new(EffectiveWildcard {
            constraints,
            process_contents: derived.process_contents.clone(),
        })
    }

    #[inline]
    pub(super) fn allows_namespace(&self, attr_ns: Option<&str>) -> bool {
        self.constraints
            .find_indexed(|c| wildcard_allows_namespace(c, attr_ns))
            .is_some()
    }

    #[cfg(test)]
    pub(super) fn shares_base(&self, other: &Arc<Self>) -> bool {
        self.constraints.shares_base(&other.constraints)
    }

    #[cfg(test)]
    pub(super) fn own_uri_count(&self) -> usize {
        self.constraints
            .own_slice()
            .iter()
            .map(|c| match c {
                NamespaceConstraint::List(v)
                | NamespaceConstraint::Not(v)
                | NamespaceConstraint::AnyExcept(v) => v.len(),
                _ => 1,
            })
            .sum()
    }
}

/// Persistent effective attribute set for a complex type.
///
/// Both extensions and restrictions share their base type's attribute list
/// instead of flattening a copy into every derived type:
/// - When `has_restriction` is `false`, every layer's `own` holds only active
///   (`!prohibited`) attributes strictly disjoint from its base, enabling the
///   zero-allocation indexed fast path.
/// - When a restriction layer is present (`has_restriction == true`), each
///   restriction stores only its own overrides (`!prohibited`) and prohibition
///   tombstones (`prohibited`), and lookup walks derived-to-base stopping at
///   the first matching expanded name.
///
/// Dropping a long chain unlinks `base` iteratively to avoid stack overflow.
#[derive(Debug)]
pub(crate) struct EffectiveAttrs {
    base: Option<Arc<EffectiveAttrs>>,
    own: Vec<AttributeDecl>,
    has_restriction: bool,
    active_len: usize,
    required_count: usize,
    /// Bitmask of required attribute indices (`< 64`) when `!has_restriction`.
    required_mask: u64,
    depth: usize,
}

impl EffectiveAttrs {
    pub(super) fn empty() -> Arc<Self> {
        Arc::new(EffectiveAttrs {
            base: None,
            own: Vec::new(),
            has_restriction: false,
            active_len: 0,
            required_count: 0,
            required_mask: 0,
            depth: 0,
        })
    }

    /// Root layer holding only active (`!prohibited`), deduplicated attributes.
    pub(super) fn root(own: Vec<AttributeDecl>) -> Arc<Self> {
        let active_len = own.len();
        let mut required_count = 0usize;
        let mut required_mask = 0u64;
        for (i, a) in own.iter().enumerate() {
            if a.required {
                required_count += 1;
                if i < 64 {
                    required_mask |= 1u64 << i;
                }
            }
        }
        Arc::new(EffectiveAttrs {
            base: None,
            own,
            has_restriction: false,
            active_len,
            required_count,
            required_mask,
            depth: usize::from(active_len != 0),
        })
    }

    /// Extension layer adding `own` (active, disjoint from `base`) on top of `base`.
    pub(super) fn extend(base: &Arc<Self>, own: Vec<AttributeDecl>) -> Arc<Self> {
        if own.is_empty() {
            return Arc::clone(base);
        }
        if base.active_len == 0 && !base.has_restriction {
            return Self::root(own);
        }
        let mut added_req = 0usize;
        let mut required_mask = if base.has_restriction {
            0
        } else {
            base.required_mask
        };
        let offset = base.active_len;
        for (i, a) in own.iter().enumerate() {
            if a.required {
                added_req += 1;
                if !base.has_restriction && offset + i < 64 {
                    required_mask |= 1u64 << (offset + i);
                }
            }
        }
        Arc::new(EffectiveAttrs {
            active_len: base.active_len + own.len(),
            required_count: base.required_count + added_req,
            required_mask,
            has_restriction: base.has_restriction,
            depth: base.depth + 1,
            base: Some(Arc::clone(base)),
            own,
        })
    }

    /// Restriction layer applying `delta` (overrides and prohibition tombstones)
    /// on top of `base`, sharing `base` without copying inherited attributes.
    pub(super) fn restrict(
        base: &Arc<Self>,
        delta: Vec<AttributeDecl>,
        active_len: usize,
        required_count: usize,
    ) -> Arc<Self> {
        if delta.is_empty() {
            return Arc::clone(base);
        }
        if base.active_len == 0 && !base.has_restriction {
            return Self::root(delta);
        }
        Arc::new(EffectiveAttrs {
            base: Some(Arc::clone(base)),
            own: delta,
            has_restriction: true,
            active_len,
            required_count,
            required_mask: 0,
            depth: base.depth + 1,
        })
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.active_len
    }

    #[inline]
    pub(super) fn has_required_attr(&self) -> bool {
        self.required_count > 0
    }

    #[inline]
    pub(super) fn required_mask(&self) -> u64 {
        self.required_mask
    }

    #[inline]
    pub(super) fn required_count(&self) -> usize {
        self.required_count
    }

    #[inline]
    pub(super) fn has_restriction(&self) -> bool {
        self.has_restriction
    }

    #[cfg(test)]
    pub(super) fn shares_base(&self, other: &Arc<Self>) -> bool {
        self.base.as_ref().is_some_and(|b| Arc::ptr_eq(b, other))
    }

    #[cfg(test)]
    pub(super) fn own_len(&self) -> usize {
        self.own.len()
    }

    /// Look up `(ns, local)` on a pure root/extension chain (no restrictions),
    /// returning its stable `0..active_len` index and declaration.
    #[inline]
    pub(super) fn find_disjoint_indexed(
        &self,
        ns: Option<&str>,
        local: &str,
    ) -> Option<(usize, &AttributeDecl)> {
        debug_assert!(!self.has_restriction);
        let mut node = self;
        loop {
            let offset = node.active_len - node.own.len();
            if let Some(i) = node
                .own
                .iter()
                .position(|a| a.name == local && a.namespace.as_deref() == ns)
            {
                return Some((offset + i, &node.own[i]));
            }
            node = node.base.as_deref()?;
        }
    }

    /// Look up `(ns, local)` on any chain (including restrictions), returning
    /// `None` if undeclared or prohibited by the most-derived matching layer.
    #[inline]
    pub(super) fn find_attr(&self, ns: Option<&str>, local: &str) -> Option<&AttributeDecl> {
        let mut node = self;
        loop {
            if let Some(a) = node
                .own
                .iter()
                .find(|a| a.name == local && a.namespace.as_deref() == ns)
            {
                return (!a.prohibited).then_some(a);
            }
            node = node.base.as_deref()?;
        }
    }

    /// Iterate every attribute with its `0..active_len` index in base-first order
    /// on a pure root/extension chain (zero allocation when depth <= SEG_INLINE).
    #[inline]
    pub(super) fn for_each_disjoint_indexed<'s>(
        &'s self,
        mut f: impl FnMut(usize, &'s AttributeDecl),
    ) {
        debug_assert!(!self.has_restriction);
        if self.base.is_none() {
            for (i, a) in self.own.iter().enumerate() {
                f(i, a);
            }
            return;
        }
        let mut inline: [&'s [AttributeDecl]; SEG_INLINE] = [&[]; SEG_INLINE];
        let mut heap: Vec<&'s [AttributeDecl]>;
        let slots: &mut [&'s [AttributeDecl]] = if self.depth > SEG_INLINE {
            heap = vec![&[][..]; self.depth];
            &mut heap
        } else {
            &mut inline[..self.depth]
        };
        let mut node = self;
        for slot in slots.iter_mut().rev() {
            *slot = &node.own;
            match node.base.as_deref() {
                Some(base) => node = base,
                None => break,
            }
        }
        let mut idx = 0;
        for slice in slots.iter() {
            for a in *slice {
                f(idx, a);
                idx += 1;
            }
        }
    }

    /// Iterate every active (non-prohibited) effective attribute in base-first
    /// order, respecting restriction overrides and prohibitions.
    pub(super) fn for_each_active<'s>(&'s self, mut f: impl FnMut(&'s AttributeDecl)) {
        if !self.has_restriction {
            self.for_each_disjoint_indexed(|_, a| f(a));
            return;
        }
        let mut layers: Vec<&'s [AttributeDecl]> = Vec::with_capacity(self.depth);
        let mut node = Some(self);
        while let Some(cur) = node {
            if !cur.own.is_empty() {
                layers.push(&cur.own);
            }
            node = cur.base.as_deref();
        }
        // Most-derived layer wins for each expanded name.
        let mut winner: crate::fasthash::FastHashMap<
            (Option<&'s str>, &'s str),
            &'s AttributeDecl,
        > = crate::fasthash::FastHashMap::default();
        for layer in &layers {
            for a in *layer {
                winner
                    .entry((a.namespace.as_deref(), a.name.as_str()))
                    .or_insert(a);
            }
        }
        let mut emitted: HashSet<(Option<&'s str>, &'s str)> = HashSet::with_capacity(winner.len());
        for layer in layers.iter().rev() {
            for a in *layer {
                let key = (a.namespace.as_deref(), a.name.as_str());
                if emitted.insert(key) {
                    if let Some(&w) = winner.get(&key) {
                        if !w.prohibited {
                            f(w);
                        }
                    }
                }
            }
        }
    }
}

impl Drop for EffectiveAttrs {
    fn drop(&mut self) {
        let mut next = self.base.take();
        while let Some(node) = next {
            next = match Arc::into_inner(node) {
                Some(mut sole) => sole.base.take(),
                None => None,
            };
        }
    }
}

/// Effective content kind after derivation, independent of how particles
/// are stored. Empty content forbids even whitespace between tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContentKind {
    Empty,
    Simple,
    ElementOnly,
    Mixed,
}

/// Precomputed per-`ComplexTypeDef` validation metadata built once at schema
/// finalization time so validation never re-walks inheritance chains or clones
/// attribute/particle vectors per element instance.
///
/// Inherited attributes, wildcards, and particles are shared with the base
/// type's cache ([`EffectiveAttrs`], [`EffectiveWildcard`], [`SegList`]) rather
/// than flattened into every derived type.
#[derive(Debug, Clone)]
pub(crate) struct ComplexTypeCache {
    /// Inherited and local tests, in base-first order (§3.4.2).
    pub(super) assertions: Option<Arc<SegList<super::assertion::XPathTest>>>,
    pub(super) has_cycle: bool,
    pub(super) content_kind: ContentKind,
    /// Effective type of the simple value at this particular restriction step.
    pub(super) simple_value: Option<super::validation::SimpleValueKind>,
    /// Whether `simple_value` can produce an ID, IDREF, or IDREFS token.
    pub(super) may_have_id: bool,
    pub(super) effective_attributes: Arc<EffectiveAttrs>,
    pub(super) has_required_attr: bool,
    /// Whether any effective non-required attribute can supply a default/fixed value.
    pub(super) has_context_defaults: bool,
    pub(super) effective_wildcard: Option<Arc<EffectiveWildcard>>,
    pub(super) effective_particles: Option<Arc<SegList<Particle>>>,
    /// Minimum of an unordered content model, including inherited xs:all.
    /// When absent, any merged particles form a sequence.
    pub(super) all_min: Option<u64>,
    /// Particles for this type when it is the first part of an extension.
    /// All direct extensions share the same list.
    pub(super) own_particles: OnceLock<Option<Arc<SegList<Particle>>>>,
}

impl ComplexTypeCache {
    pub(super) fn cycle() -> Self {
        ComplexTypeCache {
            has_cycle: true,
            assertions: None,
            content_kind: ContentKind::Empty,
            simple_value: None,
            may_have_id: false,
            effective_attributes: EffectiveAttrs::empty(),
            has_required_attr: false,
            has_context_defaults: false,
            effective_wildcard: None,
            effective_particles: None,
            all_min: None,
            own_particles: OnceLock::new(),
        }
    }
}

/// A complex type definition.
///
/// Represents an XSD complex type with its content model, attributes,
/// derivation information, and block constraints. Complex types can
/// contain element children, mixed content, or simple content.
#[derive(Debug, Clone)]
pub(crate) struct ComplexTypeDef {
    /// Tests introduced by this derivation step.
    pub(super) assertions: Vec<super::assertion::XPathTest>,
    pub(super) name: Option<String>,
    /// An abstract type can be a base, but cannot govern an instance element.
    pub(super) is_abstract: bool,
    pub(super) content: ContentModel,
    pub(super) attributes: Vec<AttributeDecl>,
    pub(super) mixed: bool,
    pub(super) attribute_wildcard: Option<AttributeWildcard>,
    /// Base type reference (namespace, local_name) if derived.
    pub(super) base_type: Option<(Option<String>, String)>,
    /// Whether this type was derived by extension (true) or restriction (false).
    pub(super) derived_by_extension: Option<bool>,
    /// A named base can prohibit schema derivations independently of
    /// instance substitution blocking (§3.4.6).
    pub(super) final_extension: bool,
    pub(super) final_restriction: bool,
    /// The parser can also store a compositor-free complex extension as
    /// SimpleContent. Keep the explicit XML form for base checks (§3.4.2).
    pub(super) explicit_simple_content: bool,
    pub(super) extends_any_type: bool,
    pub(super) simple_facets: FacetSet,
    /// Block constraint: blocks xsi:type substitution by these derivation methods.
    pub(super) block_extension: bool,
    pub(super) block_restriction: bool,
    /// Precomputed inheritance-resolved validation cache (populated at build
    /// time). A `OnceLock` so it can be attached through the shared `Arc` of
    /// an inline type: every clone of that `Arc` then sees the same cache.
    /// Left empty for an inline type whose cache holds content particles;
    /// that cache lives in `XsdValidator::inline_caches` instead.
    pub(super) cache: OnceLock<Arc<ComplexTypeCache>>,
}

/// Content model for a complex type.
///
/// Defines how child elements and text content are structured within a
/// complex type. Each variant represents a different XSD compositor or
/// content kind.
#[derive(Debug, Clone)]
pub(crate) enum ContentModel {
    Empty,
    Sequence(Vec<Particle>, u64, MaxOccurs), // particles, min_occurs, max_occurs
    Choice(Vec<Particle>, u64, MaxOccurs),   // particles, min_occurs, max_occurs
    All(Vec<Particle>, u64),                 // particles, min_occurs (max_occurs is always 1)
    SimpleContent(Box<TypeRef>),
    /// Any content (xs:anyType). Placeholder for future xs:anyType handling.
    #[allow(dead_code)]
    Any,
}

/// A particle in a content model (element ref, group, etc.).
///
/// Wraps a [`ParticleKind`] with occurrence constraints (minOccurs/maxOccurs).
#[derive(Debug, Clone)]
pub(crate) struct Particle {
    pub(super) kind: ParticleKind,
    pub(super) min_occurs: u64,
    pub(super) max_occurs: MaxOccurs,
}

/// The kind of content a particle represents.
#[derive(Debug, Clone)]
pub(crate) enum ParticleKind {
    Element(ElementDecl),
    Sequence(Vec<Particle>),
    Choice(Vec<Particle>),
    /// An xs:any element wildcard particle.
    Any {
        namespace_constraint: NamespaceConstraint,
        process_contents: ProcessContents,
    },
}

/// Maximum occurrence count for elements and model groups.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MaxOccurs {
    Bounded(u64),
    Unbounded,
}

/// An attribute declaration.
///
/// Represents a single attribute with its name, type, and usage information.
/// Used in complex type definitions and attribute group definitions.
#[derive(Debug, Clone)]
pub(crate) struct AttributeDecl {
    /// Expanded group members already carry their author's QName bindings.
    pub(super) from_group: bool,
    /// Cloning a group preserves the component's identity (§3.17.6.1).
    pub(super) origin: Arc<()>,
    pub(super) name: String,
    pub(super) namespace: Option<String>,
    pub(super) type_ref: TypeRef,
    pub(super) required: bool,
    /// Absent on a reference means use the global declaration's setting.
    pub(super) inheritable: Option<bool>,
    pub(super) value_constraint: Option<Box<ValueConstraint>>,
    pub(super) prohibited: bool,
    /// Whether this use came from `ref=` (a global attribute reference). Under
    /// chameleon include, ref'd no-namespace attributes move to the including
    /// schema's target namespace while local unqualified ones stay unqualified.
    pub(super) is_ref: bool,
    /// Whether a local (`name=`) use was namespace-qualified via
    /// `form="qualified"` or `attributeFormDefault="qualified"`. Persisted so
    /// chameleon include can move qualified local uses of a no-namespace
    /// module into the including schema's target namespace.
    pub(super) qualified: bool,
    /// Pre-stamped index into `XsdValidator::global_attributes` when `is_ref` is true.
    pub(super) resolved_ref: u32,
    /// Pre-stamped index into `XsdValidator::types` when `type_ref` is `Named`.
    pub(super) resolved_type: u32,
}

/// Keep local members in declaration order. Restrictions and lists can
/// reference the defining type by key without retaining recursive chains
/// of owning pointers through inline members.
#[derive(Debug, Clone)]
pub(super) enum UnionMembers {
    Local(Arc<Vec<TypeRef>>),
    Named(QNameKey),
}

/// A simple type definition.
///
/// Represents an XSD simple type (atomic, list, or union) with its base
/// built-in type and facet restrictions. List types additionally track
/// their item type and item-level facets.
#[derive(Debug, Clone)]
pub(crate) struct SimpleTypeDef {
    pub(super) name: Option<String>,
    pub(super) base: BuiltInType,
    pub(super) facets: FacetSet,
    /// Union members in schema order (§3.16.2.4), shared by restrictions.
    /// For lists this describes the item union, applied to each token.
    pub(super) union_members: Option<Box<UnionMembers>>,
    /// True for lists and unions containing a list, which cannot be list items.
    pub(super) contains_list: bool,
    pub(super) final_extension: bool,
    pub(super) final_union: bool,
    pub(super) final_list: bool,
    pub(super) final_restriction: bool,
    /// Whether this type is a list type (items separated by whitespace).
    pub(super) is_list: bool,
    /// For list types, the built-in type of each item.
    pub(super) item_type: Option<BuiltInType>,
    /// Keep the anonymous item distinct from its restriction base. The
    /// two derivation steps have different final constraints (§3.16.6.2).
    pub(super) inline_item: Option<Box<SimpleTypeDef>>,
    /// Non-builtin base type expanded QName `(namespace, local_name)`.
    /// Validated acyclic and resolvable during schema build, then retained so
    /// validation walks inherited facets via base links without duplicating
    /// ancestor facet vectors into every derived type.
    pub(super) base_type_ref: Option<(Option<String>, String)>,
    /// Non-builtin item type expanded QName `(namespace, local_name)`.
    /// Validated acyclic and resolvable during schema build, then retained so
    /// validation walks item-type facets without duplicating them.
    pub(super) item_type_ref: Option<(Option<String>, String)>,
}

/// Built-in XSD datatypes.
///
/// Covers all 44+ built-in types from XSD Part 2 (Datatypes), including
/// primitive types (string, boolean, decimal, float, double, etc.) and
/// derived types (integer, long, int, short, byte, etc.).
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::upper_case_acronyms)]
pub(crate) enum BuiltInType {
    String,
    Boolean,
    Decimal,
    Float,
    Double,
    Integer,
    Long,
    Int,
    Short,
    Byte,
    NonNegativeInteger,
    PositiveInteger,
    NonPositiveInteger,
    NegativeInteger,
    UnsignedLong,
    UnsignedInt,
    UnsignedShort,
    UnsignedByte,
    DateTime,
    Date,
    Time,
    Duration,
    GYear,
    GYearMonth,
    GMonth,
    GMonthDay,
    GDay,
    HexBinary,
    Base64Binary,
    AnyURI,
    QName,
    NormalizedString,
    Token,
    Language,
    Name,
    NCName,
    ID,
    IDREF,
    IDREFS,
    NMTOKEN,
    NMTOKENS,
    NOTATION,
    ENTITY,
    ENTITIES,
    AnyType,
    AnySimpleType,
}

/// Preserve restriction boundaries when an anonymous base is flattened.
/// The instance validator can still scan one contiguous slice.
#[derive(Debug, Clone, Default)]
pub(super) struct FacetSet {
    pub(super) values: Vec<Facet>,
    pub(super) steps: Vec<FacetStep>,
}

#[derive(Debug, Clone)]
pub(super) struct FacetStep {
    pub(super) start: usize,
    pub(super) fixed: Vec<String>,
}

impl std::ops::Deref for FacetSet {
    type Target = [Facet];
    fn deref(&self) -> &[Facet] {
        &self.values
    }
}
impl<'a> IntoIterator for &'a FacetSet {
    type Item = &'a Facet;
    type IntoIter = std::slice::Iter<'a, Facet>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Facets for restricting simple types.
///
/// Each variant represents a different constraining facet from XSD Part 2.
/// Facets are applied during validation to restrict the value space of
/// a simple type.
#[derive(Debug, Clone)]
pub(crate) enum Facet {
    MinLength(usize),
    MaxLength(usize),
    Length(usize),
    /// Alternatives within one restriction step (Datatypes §4.3.4).
    Pattern(std::sync::Arc<[(String, crate::xsd_regex::XsdRegex)]>),
    Enumeration(Vec<ValueConstraint>),
    MinInclusive(String),
    MaxInclusive(String),
    MinExclusive(String),
    MaxExclusive(String),
    TotalDigits(usize),
    FractionDigits(usize),
    WhiteSpace(WhiteSpaceHandling),
}

/// Whitespace handling mode for the whiteSpace facet.
///
/// Controls how whitespace in text content is normalized before validation:
/// - `Preserve`: no normalization
/// - `Replace`: all whitespace characters replaced with spaces
/// - `Collapse`: replace + collapse consecutive spaces + trim
///
/// Variant ordering matches XSD restriction strength:
/// `Preserve < Replace < Collapse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WhiteSpaceHandling {
    Preserve,
    Replace,
    Collapse,
}

/// Built-in declarations from XSD 1.1 Part 1 §3.2.7. Explicit references
/// need the same type at schema construction, assessment and atomization.
pub(super) fn xsi_attribute(name: &str) -> Option<&'static AttributeDecl> {
    use BuiltInType::{AnyURI, Boolean, QName};
    static DECLS: std::sync::LazyLock<[AttributeDecl; 4]> = std::sync::LazyLock::new(|| {
        let locations = TypeRef::Inline(Arc::new(TypeDef::Simple(SimpleTypeDef {
            name: None,
            base: BuiltInType::AnySimpleType,
            facets: FacetSet::default(),
            is_list: true,
            item_type: Some(AnyURI),
            contains_list: true,
            union_members: None,
            final_extension: false,
            final_union: false,
            final_list: false,
            final_restriction: false,
            inline_item: None,
            base_type_ref: None,
            item_type_ref: None,
        })));
        [
            ("type", TypeRef::BuiltIn(QName)),
            ("nil", TypeRef::BuiltIn(Boolean)),
            ("noNamespaceSchemaLocation", TypeRef::BuiltIn(AnyURI)),
            ("schemaLocation", locations),
        ]
        .map(|(name, type_ref)| AttributeDecl {
            origin: Arc::new(()),
            name: name.into(),
            namespace: Some(super::XSI_NAMESPACE.into()),
            type_ref,
            required: false,
            inheritable: None,
            value_constraint: None,
            prohibited: false,
            qualified: true,
            is_ref: false,
            from_group: false,
            resolved_ref: UNRESOLVED_INDEX,
            resolved_type: UNRESOLVED_INDEX,
        })
    });
    DECLS.iter().find(|attr| attr.name == name)
}
