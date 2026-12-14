//! Namespaces in XML 1.0 (Third Edition) implementation.
//!
//! This module provides namespace prefix resolution with proper scoping.
//! The [`NamespaceResolver`] maintains a stack of scopes, each of which maps
//! prefixes to namespace URIs. When the parser enters an element with
//! `xmlns` declarations a new scope is pushed, and when the element closes
//! the scope is popped.

use std::borrow::Cow;

use crate::dom::{Document, NodeId, NodeKindTag};

/// The XML namespace URI (`http://www.w3.org/XML/1998/namespace`),
/// bound to the `xml` prefix by definition.
pub const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
/// The XMLNS namespace URI (`http://www.w3.org/2000/xmlns/`),
/// bound to the `xmlns` prefix by definition.
pub const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

static XML_NS_COW: Cow<'static, str> = Cow::Borrowed(XML_NAMESPACE);
static XMLNS_NS_COW: Cow<'static, str> = Cow::Borrowed(XMLNS_NAMESPACE);

/// Resolves namespace prefixes to URIs, maintaining a stack of scopes.
///
/// The resolver always has the built-in `xml` prefix bound to
/// `http://www.w3.org/XML/1998/namespace` and the `xmlns` prefix bound to
/// `http://www.w3.org/2000/xmlns/`.
#[derive(Debug, Clone)]
pub struct NamespaceResolver<'a> {
    /// Flat stack of `(prefix, uri)` bindings across all active scopes.
    /// Avoids a heap `Vec` allocation per pushed scope.
    bindings: Vec<(Cow<'a, str>, Cow<'a, str>)>,
    /// Starting index into `bindings` for each pushed scope (excluding the
    /// implicit root scope, so `depth() == scope_marks.len() + 1`).
    scope_marks: Vec<usize>,
    default_namespace: Option<Cow<'a, str>>,
    default_namespace_stack: Vec<Option<Cow<'a, str>>>,
}

impl<'a> NamespaceResolver<'a> {
    /// Create a new resolver with the built-in `xml` and `xmlns` bindings.
    #[inline]
    pub fn new() -> Self {
        NamespaceResolver {
            bindings: Vec::new(),
            scope_marks: Vec::new(),
            default_namespace: None,
            default_namespace_stack: Vec::new(),
        }
    }

    /// Push a new (empty) namespace scope. Call this when entering an element.
    #[inline]
    pub fn push_scope(&mut self) {
        self.scope_marks.push(self.bindings.len());
        self.default_namespace_stack
            .push(self.default_namespace.clone());
    }

    /// Pop the current namespace scope. Call this when leaving an element.
    #[inline]
    pub fn pop_scope(&mut self) {
        if let Some(mark) = self.scope_marks.pop() {
            self.bindings.truncate(mark);
            self.default_namespace = self.default_namespace_stack.pop().unwrap_or(None);
        }
    }

    /// Pop the current namespace scope and return `true` if any removed binding
    /// matched `cached_prefix` (so a caller's single-entry MRU cache can avoid
    /// invalidation when an inner scope only bound unrelated prefixes).
    #[inline]
    pub(crate) fn pop_scope_invalidates(&mut self, cached_prefix: &str) -> bool {
        if let Some(mark) = self.scope_marks.pop() {
            let invalidated = !cached_prefix.is_empty()
                && self.bindings[mark..]
                    .iter()
                    .any(|(p, _)| p.as_bytes() == cached_prefix.as_bytes());
            self.bindings.truncate(mark);
            self.default_namespace = self.default_namespace_stack.pop().unwrap_or(None);
            invalidated
        } else {
            false
        }
    }

    /// Number of active scopes, including the root scope (so a resolver with no
    /// element open reports `1`). Used to assert `push_scope`/`pop_scope`
    /// balance in tests.
    #[cfg(test)]
    pub(crate) fn scope_depth(&self) -> usize {
        self.scope_marks.len() + 1
    }

    /// Declare a namespace binding in the current scope.
    ///
    /// `prefix` is the empty string for a default namespace declaration.
    ///
    /// Per Namespaces in XML §3 the three bindings below are reserved
    /// and cannot be declared by consumer code. The parser already
    /// rejects them at source-level; this method silently ignores them
    /// so the resolver's invariants cannot be broken by a caller that
    /// constructs a resolver programmatically:
    ///
    /// * the prefix `xml` bound to anything other than
    ///   `http://www.w3.org/XML/1998/namespace`
    /// * the prefix `xmlns` (may never be declared)
    /// * any prefix other than `xml` — including the default namespace —
    ///   bound to `http://www.w3.org/XML/1998/namespace`
    /// * any prefix bound to `http://www.w3.org/2000/xmlns/`
    pub fn declare(&mut self, prefix: Cow<'a, str>, uri: Cow<'a, str>) {
        if &*prefix == "xmlns" {
            return;
        }
        if &*prefix == "xml" && &*uri != XML_NAMESPACE {
            return;
        }
        if &*uri == XML_NAMESPACE && &*prefix != "xml" {
            return;
        }
        if &*uri == XMLNS_NAMESPACE {
            return;
        }
        self.declare_validated(prefix, uri);
    }

    /// Declare an already-validated namespace binding in the current scope.
    #[inline]
    pub(crate) fn declare_validated(&mut self, prefix: Cow<'a, str>, uri: Cow<'a, str>) {
        if prefix.is_empty() {
            self.default_namespace = if uri.is_empty() {
                None
            } else {
                Some(uri.clone())
            };
        }
        self.bindings.push((prefix, uri));
    }

    /// Resolve a prefixed name to a namespace URI.
    ///
    /// Searches from the innermost scope outward.
    /// Returns the Cow so callers can clone cheaply if it's borrowed.
    #[inline]
    pub fn resolve(&self, prefix: &str) -> Option<&Cow<'a, str>> {
        let pb = prefix.as_bytes();
        for (p, uri) in self.bindings.iter().rev() {
            if p.as_bytes() == pb {
                return Some(uri);
            }
        }
        if pb == b"xml" {
            return Some(&XML_NS_COW);
        }
        if pb == b"xmlns" {
            return Some(&XMLNS_NS_COW);
        }
        None
    }

    /// Resolve the default namespace (empty prefix).
    #[inline]
    pub fn resolve_default(&self) -> Option<&Cow<'a, str>> {
        self.default_namespace.as_ref()
    }

    /// Return all in-scope namespace bindings (prefix -> URI).
    pub fn in_scope_namespaces(&self) -> Vec<(&str, &str)> {
        let mut result: Vec<(&str, &str)> = Vec::new();
        let mut seen_prefixes = std::collections::HashSet::new();
        for (p, uri) in self.bindings.iter().rev() {
            if seen_prefixes.insert(&**p) {
                result.push((&**p, &**uri));
            }
        }
        if seen_prefixes.insert("xmlns") {
            result.push(("xmlns", XMLNS_NAMESPACE));
        }
        if seen_prefixes.insert("xml") {
            result.push(("xml", XML_NAMESPACE));
        }
        result
    }

    /// Return the depth of the namespace scope stack.
    #[inline]
    pub fn depth(&self) -> usize {
        self.scope_marks.len() + 1
    }
}

impl<'a> Default for NamespaceResolver<'a> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static RESOLVER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Build a `NamespaceResolver` from a document by walking from a node up to
/// the root, collecting all in-scope namespace declarations.
pub fn build_resolver_for_node<'a>(
    doc: &'a Document<'a>,
    node_id: NodeId,
) -> NamespaceResolver<'a> {
    #[cfg(test)]
    RESOLVER_BUILDS.set(RESOLVER_BUILDS.get() + 1);
    let mut resolver = NamespaceResolver::new();

    // Collect ancestor chain (from root down to the node)
    let mut chain = Vec::new();
    let mut current = Some(node_id);
    while let Some(id) = current {
        chain.push(id);
        current = doc.parent(id);
    }
    chain.reverse();

    // Walk from root to node, pushing scopes
    for &id in &chain {
        if doc.node_kind_tag_of(id) == Some(NodeKindTag::Element) {
            resolver.push_scope();
            doc.for_each_ns_decl(id, |prefix, uri| {
                resolver.declare(Cow::Borrowed(prefix), Cow::Borrowed(uri));
            });
        }
    }

    resolver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_prefix() {
        let mut resolver = NamespaceResolver::new();
        resolver.push_scope();
        resolver.declare(
            Cow::Owned("soap".to_string()),
            Cow::Owned("http://www.w3.org/2003/05/soap-envelope".to_string()),
        );
        assert_eq!(
            resolver.resolve("soap").map(|c| &**c),
            Some("http://www.w3.org/2003/05/soap-envelope")
        );
    }

    #[test]
    fn test_resolve_default_namespace() {
        let mut resolver = NamespaceResolver::new();
        resolver.push_scope();
        resolver.declare(
            Cow::Owned(String::new()),
            Cow::Owned("http://example.com/default".to_string()),
        );
        assert_eq!(
            resolver.resolve_default().map(|c| &**c),
            Some("http://example.com/default")
        );
    }

    #[test]
    fn test_scope_shadowing() {
        let mut resolver = NamespaceResolver::new();
        resolver.push_scope();
        resolver.declare(
            Cow::Owned("ns".to_string()),
            Cow::Owned("http://first.com".to_string()),
        );
        assert_eq!(
            resolver.resolve("ns").map(|c| &**c),
            Some("http://first.com")
        );

        resolver.push_scope();
        resolver.declare(
            Cow::Owned("ns".to_string()),
            Cow::Owned("http://second.com".to_string()),
        );
        assert_eq!(
            resolver.resolve("ns").map(|c| &**c),
            Some("http://second.com")
        );

        resolver.pop_scope();
        assert_eq!(
            resolver.resolve("ns").map(|c| &**c),
            Some("http://first.com")
        );
    }

    #[test]
    fn test_undeclare_default_namespace() {
        let mut resolver = NamespaceResolver::new();
        resolver.push_scope();
        resolver.declare(
            Cow::Owned(String::new()),
            Cow::Owned("http://example.com".to_string()),
        );
        assert_eq!(
            resolver.resolve_default().map(|c| &**c),
            Some("http://example.com")
        );

        resolver.push_scope();
        resolver.declare(Cow::Owned(String::new()), Cow::Owned(String::new()));
        assert_eq!(resolver.resolve_default(), None);
    }

    #[test]
    fn test_builtin_xml_prefix() {
        let resolver = NamespaceResolver::new();
        assert_eq!(
            resolver.resolve("xml").map(|c| &**c),
            Some("http://www.w3.org/XML/1998/namespace")
        );
    }
}
