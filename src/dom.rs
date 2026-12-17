//! DOM (Document Object Model) based on the XML Information Set specification.
//!
//! This module provides an arena-based tree representation of XML documents.
//! Each node is identified by a [`NodeId`] and stored in a central arena within
//! the [`Document`]. This avoids reference-counting overhead and makes tree
//! mutation straightforward.

use crate::compact::{
    format_ns_prefix, is_valid_cleanup_ns_decl, CompactNode, CompactTree, COLON_NONE,
    FLAG_HAS_CONTENT_CHILD, FLAG_HAS_NS_DECLS, IDX_NONE, KIND_ATTRIBUTE, KIND_CDATA, KIND_COMMENT,
    KIND_DOCUMENT, KIND_ELEMENT, KIND_PI, KIND_TEXT, NS_NONE,
};
use crate::fasthash::{FastHashMap, FastHashSet};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Reusable O(1) namespace interning cache for bulk compact subtree imports
/// into a single destination [`Document`].
///
/// The cache mirrors the destination's namespace table, so both repeated and
/// previously unseen namespace URIs are interned without scanning the table.
/// Passing it to a different destination document is safe: it is rebound to
/// (and reseeded from) that document.
#[derive(Debug, Default)]
pub struct CompactImportCache {
    ns_cache: crate::compact::NsInternCache,
}

impl CompactImportCache {
    /// Create a new empty import cache.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Minimum direct children on the root element before parallelizing compact
/// byte serialization across worker threads.
const PARALLEL_SERIALIZE_MIN_CHILDREN: usize = 64;
/// Minimum subtree size before parallelizing compact byte serialization.
const PARALLEL_SERIALIZE_MIN_NODES: usize = 2048;

enum CompactOutput<'w> {
    Bytes(&'w mut Vec<u8>),
    Stream(&'w mut dyn std::io::Write),
}

/// Target buffered bytes per worker per parallel streaming wave.
const PARALLEL_WORKER_TARGET_BYTES: usize = 2 * 1024 * 1024;
/// Target bytes per worker per wave when serializing into a `Vec<u8>`. Each
/// side buffer is hard-capped at twice this, so the buffers held next to the
/// destination stay bounded by `3 * 2 * PARALLEL_BYTES_WAVE_TARGET`.
const PARALLEL_BYTES_WAVE_TARGET: usize = 8 * 1024 * 1024;
/// Hard per-worker byte cap during parallel streaming waves. Any child that
/// would push a worker buffer past this limit is rolled back and streamed
/// directly in bounded chunks in document order.
const PARALLEL_WORKER_HARD_CAP: usize = 4 * 1024 * 1024;
/// Hard upper bound on the number of direct child IDs collected for one
/// parallel serialization wave, so flat documents with many siblings never
/// allocate a child-ID vector proportional to the entire document.
const PARALLEL_MAX_WAVE_CHILDREN: usize = 4096;
/// Flush threshold for serial/oversized bounded streaming writes.
const STREAM_CHUNK_FLUSH_BYTES: usize = 64 * 1024;
/// Maximum raw input slice escaped in a single step on the bounded streaming
/// path. Escaping one slice can take the buffer past its flush threshold.
const STREAM_MAX_STR_SLICE: usize = 8 * 1024;

#[cfg(test)]
thread_local! {
    static TEST_IO_BRIDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// When `Some(n)`, the next `n` scoped serializer worker spawns succeed and
    /// subsequent ones fail with an `io::Error` (for deterministic testing of
    /// `Builder::spawn_scoped` fallback paths).
    static TEST_SERIALIZE_SPAWN_BUDGET: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
    /// Peak per-wave child-ID vector length observed on this thread.
    static TEST_SERIALIZE_PEAK_WAVE_LEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Spawn a scoped worker thread via `Builder::spawn_scoped`, returning an error
/// instead of panicking if the OS refuses to create a thread.
fn spawn_scoped_worker<'scope, 'env, F, T>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    f: F,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>>
where
    F: FnOnce() -> T + Send + 'scope,
    T: Send + 'scope,
{
    #[cfg(test)]
    {
        let blocked = TEST_SERIALIZE_SPAWN_BUDGET.with(|cell| match cell.get() {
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
                "simulated worker spawn failure",
            ));
        }
    }
    std::thread::Builder::new().spawn_scoped(scope, f)
}

/// Worker threads used by parallel compact serialization (1..=4). The OS is
/// asked for its available parallelism once per process: the query reads
/// scheduler affinity and cgroup limits, which is far too slow to repeat for
/// every serialized subtree.
fn serialize_worker_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .clamp(1, 4)
    })
}

/// A unique identifier for a node within a [`Document`].
///
/// Node IDs are lightweight handles (just a `usize` index into the document's
/// arena). They are [`Copy`], [`Hash`], and can be compared for equality.
/// Use [`NodeId::index()`] to get the raw index and [`NodeId::new()`] to
/// construct from a raw index (e.g. for FFI or serialization).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub(crate) usize);

impl NodeId {
    /// Create a `NodeId` from a raw arena index.
    ///
    /// The caller is responsible for ensuring the index refers to a valid node
    /// in the intended [`Document`]. Passing an out-of-range index will not
    /// cause undefined behaviour, but operations on the resulting `NodeId` will
    /// return `None` or silently do nothing.
    pub fn new(index: usize) -> Self {
        NodeId(index)
    }

    /// Return the raw arena index of this node.
    pub fn index(&self) -> usize {
        self.0
    }
}

/// A qualified name consisting of an optional namespace URI, optional prefix,
/// and a local name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QName<'a> {
    /// The namespace URI, if any.
    pub namespace_uri: Option<Cow<'a, str>>,
    /// The namespace prefix, if any (e.g. `"soap"` in `soap:Envelope`).
    pub prefix: Option<Cow<'a, str>>,
    /// The local part of the name.
    pub local_name: Cow<'a, str>,
}

impl<'a> QName<'a> {
    /// Create a QName with only a local name (no namespace).
    pub fn local(name: impl Into<Cow<'a, str>>) -> Self {
        QName {
            namespace_uri: None,
            prefix: None,
            local_name: name.into(),
        }
    }

    /// Create a QName with a namespace URI and local name.
    pub fn with_namespace(
        namespace_uri: impl Into<Cow<'a, str>>,
        local_name: impl Into<Cow<'a, str>>,
    ) -> Self {
        QName {
            namespace_uri: Some(namespace_uri.into()),
            prefix: None,
            local_name: local_name.into(),
        }
    }

    /// Create a QName with prefix, namespace URI, and local name.
    pub fn full(
        prefix: impl Into<Cow<'a, str>>,
        namespace_uri: impl Into<Cow<'a, str>>,
        local_name: impl Into<Cow<'a, str>>,
    ) -> Self {
        QName {
            namespace_uri: Some(namespace_uri.into()),
            prefix: Some(prefix.into()),
            local_name: local_name.into(),
        }
    }

    /// Check whether this QName matches the given namespace URI and local name.
    ///
    /// Pass `Some("...")` for namespaced names or `None` for names without a
    /// namespace.
    ///
    /// # Example
    ///
    /// ```
    /// use uppsala::QName;
    /// let q = QName::with_namespace("urn:example", "Foo");
    /// assert!(q.matches(Some("urn:example"), "Foo"));
    /// assert!(!q.matches(Some("urn:other"), "Foo"));
    /// assert!(!q.matches(None, "Foo"));
    /// ```
    pub fn matches(&self, namespace_uri: Option<&str>, local_name: &str) -> bool {
        *self.local_name == *local_name && self.namespace_uri.as_deref() == namespace_uri
    }

    /// Returns the prefixed form (e.g. `"soap:Envelope"`) or just the local name.
    pub fn prefixed_name(&self) -> Cow<'_, str> {
        match &self.prefix {
            Some(p) => Cow::Owned(format!("{}:{}", p, self.local_name)),
            None => Cow::Borrowed(&self.local_name),
        }
    }

    /// Convert this QName into a `'static` lifetime by taking ownership of all data.
    pub fn into_static(self) -> QName<'static> {
        QName {
            namespace_uri: self.namespace_uri.map(|s| Cow::Owned(s.into_owned())),
            prefix: self.prefix.map(|s| Cow::Owned(s.into_owned())),
            local_name: Cow::Owned(self.local_name.into_owned()),
        }
    }
}

impl<'a> fmt::Display for QName<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.namespace_uri, &self.prefix) {
            (Some(ns), Some(p)) => write!(f, "{{{}}}{}:{}", ns, p, self.local_name),
            (Some(ns), None) => write!(f, "{{{}}}{}", ns, self.local_name),
            _ => write!(f, "{}", self.local_name),
        }
    }
}

/// Clone a borrowed [`QName`] into an owned (`'static`) one. Used when importing
/// a subtree from another document, where every string must be owned so the
/// result does not borrow from the source. The `'static` result coerces to any
/// `QName<'a>` via the type's covariance in its lifetime.
fn own_qname(q: &QName<'_>) -> QName<'static> {
    QName {
        namespace_uri: q.namespace_uri.as_ref().map(|s| Cow::Owned(s.to_string())),
        prefix: q.prefix.as_ref().map(|s| Cow::Owned(s.to_string())),
        local_name: Cow::Owned(q.local_name.to_string()),
    }
}

/// An iterator over the children of a node.
///
/// This is a zero-allocation alternative to [`Document::children()`] which
/// returns a `Vec<NodeId>`. It walks the linked sibling chain directly.
pub struct ChildrenIter<'d, 'a> {
    doc: &'d Document<'a>,
    next: Option<NodeId>,
    next_back: Option<NodeId>,
}

impl<'d, 'a> Iterator for ChildrenIter<'d, 'a> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        let id = self.next?;
        if Some(id) == self.next_back {
            self.next = None;
            self.next_back = None;
        } else {
            self.next = self.doc.next_sibling(id);
        }
        Some(id)
    }
}

impl<'d, 'a> DoubleEndedIterator for ChildrenIter<'d, 'a> {
    fn next_back(&mut self) -> Option<NodeId> {
        let id = self.next_back?;
        if Some(id) == self.next {
            self.next = None;
            self.next_back = None;
        } else {
            self.next_back = self.doc.previous_sibling(id);
        }
        Some(id)
    }
}

/// An XML attribute (part of the Infoset attribute information item).
#[derive(Debug, Clone, PartialEq)]
pub struct Attribute<'a> {
    /// The qualified name of the attribute.
    pub name: QName<'a>,
    /// The normalized attribute value.
    pub value: Cow<'a, str>,
}

impl<'a> Attribute<'a> {
    /// Convert this Attribute into a `'static` lifetime.
    pub fn into_static(self) -> Attribute<'static> {
        Attribute {
            name: self.name.into_static(),
            value: Cow::Owned(self.value.into_owned()),
        }
    }
}

/// The XML declaration (`<?xml version="1.0" encoding="UTF-8"?>`).
#[derive(Debug, Clone, PartialEq)]
pub struct XmlDeclaration<'a> {
    /// The XML version (e.g. `"1.0"`).
    pub version: Cow<'a, str>,
    /// The declared encoding (e.g. `"UTF-8"`), if specified.
    pub encoding: Option<Cow<'a, str>>,
    /// The standalone declaration, if specified (`true` for `"yes"`, `false` for `"no"`).
    pub standalone: Option<bool>,
}

impl<'a> XmlDeclaration<'a> {
    /// Convert this XmlDeclaration into a `'static` lifetime.
    pub fn into_static(self) -> XmlDeclaration<'static> {
        XmlDeclaration {
            version: Cow::Owned(self.version.into_owned()),
            encoding: self.encoding.map(|s| Cow::Owned(s.into_owned())),
            standalone: self.standalone,
        }
    }
}

/// A processing instruction (`<?target data?>`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessingInstruction<'a> {
    /// The PI target name (e.g. `"xml-stylesheet"`).
    pub target: Cow<'a, str>,
    /// The PI data string, if any.
    pub data: Option<Cow<'a, str>>,
}

impl<'a> ProcessingInstruction<'a> {
    /// Convert this ProcessingInstruction into a `'static` lifetime.
    pub fn into_static(self) -> ProcessingInstruction<'static> {
        ProcessingInstruction {
            target: Cow::Owned(self.target.into_owned()),
            data: self.data.map(|s| Cow::Owned(s.into_owned())),
        }
    }
}

/// Sentinel interned namespace ID meaning "no namespace" in compact documents.
pub const COMPACT_NS_NONE: u16 = NS_NONE;

/// Lightweight discriminant of a node's kind without materializing [`NodeKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKindTag {
    /// Document root.
    Document,
    /// Element node.
    Element,
    /// Text node.
    Text,
    /// CDATA section node.
    CData,
    /// Comment node.
    Comment,
    /// Processing instruction node.
    ProcessingInstruction,
    /// Virtual XPath attribute node.
    Attribute,
}

/// The different kinds of nodes in the DOM tree.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind<'a> {
    /// The document root (Infoset document information item).
    Document,
    /// An element node (Infoset element information item).
    Element(Element<'a>),
    /// A text node (Infoset character information item).
    Text(Cow<'a, str>),
    /// A CDATA section.
    CData(Cow<'a, str>),
    /// A comment node (Infoset comment information item).
    Comment(Cow<'a, str>),
    /// A processing instruction (Infoset PI information item).
    ProcessingInstruction(ProcessingInstruction<'a>),
    /// A virtual attribute node (used by XPath evaluation).
    /// Not part of the normal child tree.
    Attribute(QName<'a>, Cow<'a, str>),
}

impl<'a> NodeKind<'a> {
    /// Convert this NodeKind into a `'static` lifetime.
    pub fn into_static(self) -> NodeKind<'static> {
        match self {
            NodeKind::Document => NodeKind::Document,
            NodeKind::Element(e) => NodeKind::Element(e.into_static()),
            NodeKind::Text(t) => NodeKind::Text(Cow::Owned(t.into_owned())),
            NodeKind::CData(t) => NodeKind::CData(Cow::Owned(t.into_owned())),
            NodeKind::Comment(t) => NodeKind::Comment(Cow::Owned(t.into_owned())),
            NodeKind::ProcessingInstruction(pi) => {
                NodeKind::ProcessingInstruction(pi.into_static())
            }
            NodeKind::Attribute(name, value) => {
                NodeKind::Attribute(name.into_static(), Cow::Owned(value.into_owned()))
            }
        }
    }
}

/// An element with its qualified name and attributes.
#[derive(Debug, Clone, PartialEq)]
pub struct Element<'a> {
    /// The qualified name of the element.
    pub name: QName<'a>,
    /// The element's attributes.
    pub attributes: Vec<Attribute<'a>>,
    /// In-scope namespace declarations on this element.
    /// Each pair is (prefix, namespace_uri). Empty prefix for default namespace.
    pub namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
}

impl<'a> Element<'a> {
    /// Get an attribute value by local name (ignoring namespace).
    pub fn get_attribute(&self, local_name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| *a.name.local_name == *local_name)
            .map(|a| &*a.value)
    }

    /// Get an attribute value by namespace URI and local name.
    pub fn get_attribute_ns(&self, namespace_uri: &str, local_name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| {
                *a.name.local_name == *local_name
                    && a.name.namespace_uri.as_deref() == Some(namespace_uri)
            })
            .map(|a| &*a.value)
    }

    /// Check whether this element matches the given namespace URI and local name.
    ///
    /// Convenience wrapper around `self.name.matches(Some(ns), local)`.
    ///
    /// # Example
    ///
    /// ```
    /// let xml = r#"<saml:Issuer xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion">x</saml:Issuer>"#;
    /// let doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// let elem = doc.element(root).unwrap();
    /// assert!(elem.matches_name_ns("urn:oasis:names:tc:SAML:2.0:assertion", "Issuer"));
    /// assert!(!elem.matches_name_ns("urn:other", "Issuer"));
    /// ```
    pub fn matches_name_ns(&self, namespace_uri: &str, local_name: &str) -> bool {
        self.name.matches(Some(namespace_uri), local_name)
    }

    /// Set or update an attribute. Returns the old value if the attribute already existed.
    pub fn set_attribute(&mut self, name: QName<'a>, value: Cow<'a, str>) -> Option<Cow<'a, str>> {
        for attr in &mut self.attributes {
            if attr.name == name {
                let old = std::mem::replace(&mut attr.value, value);
                return Some(old);
            }
        }
        self.attributes.push(Attribute { name, value });
        None
    }

    /// Remove an attribute by local name. Returns the removed value if found.
    pub fn remove_attribute(&mut self, local_name: &str) -> Option<Cow<'a, str>> {
        if let Some(pos) = self
            .attributes
            .iter()
            .position(|a| *a.name.local_name == *local_name)
        {
            Some(self.attributes.remove(pos).value)
        } else {
            None
        }
    }

    /// Convert this Element into a `'static` lifetime.
    pub fn into_static(self) -> Element<'static> {
        Element {
            name: self.name.into_static(),
            attributes: self
                .attributes
                .into_iter()
                .map(|a| a.into_static())
                .collect(),
            namespace_declarations: self
                .namespace_declarations
                .into_iter()
                .map(|(k, v)| (Cow::Owned(k.into_owned()), Cow::Owned(v.into_owned())))
                .collect::<Vec<_>>(),
        }
    }
}

/// Compact optional `NodeId` packed into 4 bytes (`u32::MAX` = `None`).
/// Keeps `NodeData` 56 bytes smaller than storing five 16-byte `Option<NodeId>`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OptNodeId(u32);

impl OptNodeId {
    pub(crate) const NONE: Self = OptNodeId(u32::MAX);

    #[inline(always)]
    pub(crate) fn some(id: NodeId) -> Self {
        debug_assert!(id.0 < u32::MAX as usize);
        OptNodeId(id.0 as u32)
    }

    #[inline(always)]
    pub(crate) fn to_option(self) -> Option<NodeId> {
        if self.0 == u32::MAX {
            None
        } else {
            Some(NodeId(self.0 as usize))
        }
    }

    #[inline(always)]
    pub(crate) fn is_none(self) -> bool {
        self.0 == u32::MAX
    }
}

/// Internal representation of a node in the arena.
#[derive(Debug, Clone)]
pub(crate) struct NodeData<'a> {
    pub kind: NodeKind<'a>,
    pub parent: OptNodeId,
    pub first_child: OptNodeId,
    pub last_child: OptNodeId,
    pub next_sibling: OptNodeId,
    pub prev_sibling: OptNodeId,
    /// Byte position in the original input for lazy line/column computation.
    pub byte_pos: usize,
    /// Byte position of the end of this node in the original input.
    pub byte_end_pos: usize,
}

impl<'a> NodeData<'a> {
    /// Convert this NodeData into a `'static` lifetime.
    pub fn into_static(self) -> NodeData<'static> {
        NodeData {
            kind: self.kind.into_static(),
            parent: self.parent,
            first_child: self.first_child,
            last_child: self.last_child,
            next_sibling: self.next_sibling,
            prev_sibling: self.prev_sibling,
            byte_pos: self.byte_pos,
            byte_end_pos: self.byte_end_pos,
        }
    }
}

/// Backing arena storage for [`Document`]: either the flat, low-allocation
/// [`CompactTree`] produced by the parser or the mutable `Vec<NodeData>` used
/// for programmatically constructed/mutated documents.
#[derive(Debug, Clone)]
pub(crate) enum DocStorage<'a> {
    Compact(CompactTree<'a>),
    Mutable(Vec<NodeData<'a>>),
}

/// An XML document represented as an arena-based tree.
///
/// Nodes are stored in a flat arena and referenced by [`NodeId`]. This provides
/// O(1) node access and simple tree mutation without reference counting.
#[derive(Debug, Clone)]
pub struct Document<'a> {
    /// The node arena (compact flat arrays for parsed docs, mutable `NodeData` on edit).
    pub(crate) storage: DocStorage<'a>,
    /// The root node id (always NodeId(0), the Document node).
    root: NodeId,
    /// Optional XML declaration.
    pub xml_declaration: Option<XmlDeclaration<'a>>,
    /// Raw DOCTYPE declaration text, preserved verbatim for round-trip fidelity.
    /// e.g. `<!DOCTYPE root SYSTEM "root.dtd">` or `<!DOCTYPE html>`.
    pub doctype: Option<Cow<'a, str>>,
    /// Attribute nodes for each element, keyed by element NodeId.
    /// These are virtual nodes used by XPath attribute axis traversal.
    pub(crate) attribute_nodes: FastHashMap<NodeId, Vec<NodeId>>,
    /// Precomputed document-order position per node, indexed by `NodeId`.
    /// Populated by [`Self::prepare_xpath`]; empty otherwise. Lets node-set
    /// deduplication sort by an O(1) key instead of walking each node to the root
    /// (which is quadratic over wide trees). Unreachable nodes get `u32::MAX`.
    pub(crate) doc_order: Vec<u32>,
    /// Set when a tree/attribute mutation has invalidated the XPath caches
    /// (`attribute_nodes` + `doc_order`), so the next [`Self::prepare_xpath`]
    /// rebuilds them. `true` initially (caches unbuilt); cleared once built and
    /// re-set by every mutator. Keeps `prepare_xpath` a build-once cost on the
    /// common parse -> prepare -> query path while still allowing a mutated
    /// document to be re-prepared.
    pub(crate) xpath_dirty: bool,
    /// Recycle pool of arena slots that previously held virtual attribute
    /// nodes. The arena is append-only, so without reuse every re-preparation
    /// after a mutation would append a full fresh set of attribute nodes and
    /// orphan the old ones; a mutate -> query -> mutate -> query workload
    /// (e.g. pyFF's `set_entity_attributes`) then grows the arena
    /// quadratically and exhausts memory. Re-preparation keeps an element's
    /// existing slots when its attribute count is unchanged (so attribute
    /// `NodeId`s stay stable across unrelated mutations); only the slots of
    /// elements whose attribute list changed shape are drained in here and
    /// overwritten in place by [`Self::build_attribute_nodes`] before new
    /// ones are allocated, keeping the arena size flat.
    pub(crate) attr_node_pool: Vec<NodeId>,
    /// Original input for lazy line/column computation from byte positions.
    pub(crate) input: &'a str,
    /// Whether the tree still mirrors `input`, so a node's source range (and
    /// `input.len()` for the document) is a sound capacity hint for
    /// serializing it. Set by the parser once the tree is complete; cleared
    /// by every mutator (through [`Self::invalidate_xpath_caches`]), because
    /// after `remove_child`, `replace_tree_from` or any other edit the parsed
    /// ranges no longer bound the output: a multi-megabyte input pruned to a
    /// few nodes must not keep reserving the full input length. `false` for
    /// built documents, whose nodes have no ranges anyway.
    pub(crate) source_hint_valid: bool,
}

impl<'a> Document<'a> {
    /// Create a new empty document.
    pub fn new() -> Self {
        let root_node = NodeData {
            kind: NodeKind::Document,
            parent: OptNodeId::NONE,
            first_child: OptNodeId::NONE,
            last_child: OptNodeId::NONE,
            next_sibling: OptNodeId::NONE,
            prev_sibling: OptNodeId::NONE,
            byte_pos: 0,
            byte_end_pos: 0,
        };
        Document {
            storage: DocStorage::Mutable(vec![root_node]),
            root: NodeId(0),
            xml_declaration: None,
            doctype: None,
            attribute_nodes: FastHashMap::default(),
            doc_order: Vec::new(),
            xpath_dirty: true,
            attr_node_pool: Vec::new(),
            input: "",
            source_hint_valid: false,
        }
    }

    /// Construct a parsed `Document` backed by a compact flat-arena tree.
    #[inline]
    pub(crate) fn from_compact(
        input: &'a str,
        tree: CompactTree<'a>,
        xml_declaration: Option<XmlDeclaration<'a>>,
        doctype: Option<Cow<'a, str>>,
    ) -> Self {
        Document {
            storage: DocStorage::Compact(tree),
            root: NodeId(0),
            xml_declaration,
            doctype,
            attribute_nodes: FastHashMap::default(),
            doc_order: Vec::new(),
            xpath_dirty: true,
            attr_node_pool: Vec::new(),
            input,
            source_hint_valid: true,
        }
    }

    /// Create a new document pre-sized for `input` with a best-effort capacity
    /// reservation (single allocation instead of `vec![root]` + `try_reserve`).
    pub(crate) fn with_input_and_capacity(input: &'a str, dense: usize, sparse: usize) -> Self {
        let mut nodes = Vec::new();
        if nodes.try_reserve(dense.saturating_add(1)).is_err() && dense != sparse {
            let _ = nodes.try_reserve(sparse.saturating_add(1));
        }
        nodes.push(NodeData {
            kind: NodeKind::Document,
            parent: OptNodeId::NONE,
            first_child: OptNodeId::NONE,
            last_child: OptNodeId::NONE,
            next_sibling: OptNodeId::NONE,
            prev_sibling: OptNodeId::NONE,
            byte_pos: 0,
            byte_end_pos: 0,
        });
        Document {
            storage: DocStorage::Mutable(nodes),
            root: NodeId(0),
            xml_declaration: None,
            doctype: None,
            attribute_nodes: FastHashMap::default(),
            doc_order: Vec::new(),
            xpath_dirty: true,
            attr_node_pool: Vec::new(),
            input,
            source_hint_valid: false,
        }
    }

    /// Promote compact storage to mutable `Vec<NodeData>` in place when a
    /// mutator is called, preserving every `NodeId` and tree link 1-for-1.
    #[inline]
    fn ensure_mutable(&mut self) -> &mut Vec<NodeData<'a>> {
        if matches!(self.storage, DocStorage::Compact(_)) {
            self.promote_to_mutable();
        }
        match &mut self.storage {
            DocStorage::Mutable(nodes) => nodes,
            DocStorage::Compact(_) => unreachable!(),
        }
    }

    #[cold]
    #[inline(never)]
    fn promote_to_mutable(&mut self) {
        let prev = std::mem::replace(&mut self.storage, DocStorage::Mutable(Vec::new()));
        if let DocStorage::Compact(tree) = prev {
            self.storage = DocStorage::Mutable(tree.into_mutable(self.input));
        }
    }

    #[inline(always)]
    fn node_count(&self) -> usize {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.len(),
            DocStorage::Mutable(n) => n.len(),
        }
    }

    /// Convert this Document into a `'static` lifetime by taking ownership of all data.
    pub fn into_static(self) -> Document<'static> {
        let nodes = match self.storage {
            DocStorage::Compact(t) => t.into_mutable(self.input),
            DocStorage::Mutable(n) => n,
        };
        Document {
            storage: DocStorage::Mutable(nodes.into_iter().map(|n| n.into_static()).collect()),
            root: self.root,
            xml_declaration: self.xml_declaration.map(|d| d.into_static()),
            doctype: self.doctype.map(|s| Cow::Owned(s.into_owned())),
            attribute_nodes: self.attribute_nodes,
            doc_order: self.doc_order,
            xpath_dirty: self.xpath_dirty,
            attr_node_pool: self.attr_node_pool,
            input: "",
            // Node ranges stay meaningful for an unmodified tree even though
            // the input text is gone (the document-level hint becomes 0).
            source_hint_valid: self.source_hint_valid,
        }
    }

    /// Returns the root (Document) node id.
    pub fn root(&self) -> NodeId {
        self.root
    }

    /// Returns the document element (the single top-level element), if any.
    pub fn document_element(&self) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let mut cur = t.nodes.get(self.root.0)?.first_child;
                while cur != IDX_NONE {
                    let n = t.nodes[cur as usize];
                    if n.kind == KIND_ELEMENT {
                        return Some(NodeId(cur as usize));
                    }
                    cur = n.next_sibling;
                }
                None
            }
            DocStorage::Mutable(_) => self
                .children_iter(self.root)
                .find(|&id| matches!(self.node_kind(id), Some(NodeKind::Element(_)))),
        }
    }

    /// Allocate a new node in the arena and return its id.
    pub(crate) fn alloc_node(&mut self, kind: NodeKind<'a>, byte_pos: usize) -> NodeId {
        let nodes = self.ensure_mutable();
        let id = NodeId(nodes.len());
        nodes.push(NodeData {
            kind,
            parent: OptNodeId::NONE,
            first_child: OptNodeId::NONE,
            last_child: OptNodeId::NONE,
            next_sibling: OptNodeId::NONE,
            prev_sibling: OptNodeId::NONE,
            byte_pos,
            byte_end_pos: 0,
        });
        id
    }

    #[cold]
    #[inline(never)]
    fn grow_nodes_one(nodes: &mut Vec<NodeData<'a>>) {
        nodes.reserve(1);
    }

    /// Parser-only fast path: allocate and link a new element child directly
    /// into mutable `nodes` in one pass.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_element_fast(
        &mut self,
        parent: NodeId,
        namespace_uri: Option<Cow<'a, str>>,
        prefix: Option<Cow<'a, str>>,
        local_name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
        byte_pos: usize,
    ) -> NodeId {
        let nodes = self.ensure_mutable();
        let len = nodes.len();
        if len == nodes.capacity() {
            Self::grow_nodes_one(nodes);
        }
        let id = NodeId(len);
        let id_opt = OptNodeId::some(id);
        let prev = {
            let p = &mut nodes[parent.0];
            let prev = p.last_child;
            p.last_child = id_opt;
            if prev.is_none() {
                p.first_child = id_opt;
            }
            prev
        };
        if !prev.is_none() {
            nodes[prev.0 as usize].next_sibling = id_opt;
        }
        // SAFETY: `len < nodes.capacity()` was just established above.
        unsafe {
            let slot = nodes.as_mut_ptr().add(len);
            std::ptr::addr_of_mut!((*slot).kind).write(NodeKind::Element(Element {
                name: QName {
                    namespace_uri,
                    prefix,
                    local_name,
                },
                attributes,
                namespace_declarations,
            }));
            std::ptr::addr_of_mut!((*slot).parent).write(OptNodeId::some(parent));
            std::ptr::addr_of_mut!((*slot).first_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).last_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).next_sibling).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).prev_sibling).write(prev);
            std::ptr::addr_of_mut!((*slot).byte_pos).write(byte_pos);
            std::ptr::addr_of_mut!((*slot).byte_end_pos).write(0);
            nodes.set_len(len + 1);
        }
        id
    }

    /// Parser-only fast path for text nodes.
    #[inline(always)]
    pub(crate) fn push_text_fast(
        &mut self,
        parent: NodeId,
        content: Cow<'a, str>,
        byte_pos: usize,
        byte_end_pos: usize,
    ) {
        let nodes = self.ensure_mutable();
        let len = nodes.len();
        if len == nodes.capacity() {
            Self::grow_nodes_one(nodes);
        }
        let id = NodeId(len);
        let id_opt = OptNodeId::some(id);
        let prev = {
            let p = &mut nodes[parent.0];
            let prev = p.last_child;
            p.last_child = id_opt;
            if prev.is_none() {
                p.first_child = id_opt;
            }
            prev
        };
        if !prev.is_none() {
            nodes[prev.0 as usize].next_sibling = id_opt;
        }
        // SAFETY: `len < nodes.capacity()` was just established above.
        unsafe {
            let slot = nodes.as_mut_ptr().add(len);
            std::ptr::addr_of_mut!((*slot).kind).write(NodeKind::Text(content));
            std::ptr::addr_of_mut!((*slot).parent).write(OptNodeId::some(parent));
            std::ptr::addr_of_mut!((*slot).first_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).last_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).next_sibling).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).prev_sibling).write(prev);
            std::ptr::addr_of_mut!((*slot).byte_pos).write(byte_pos);
            std::ptr::addr_of_mut!((*slot).byte_end_pos).write(byte_end_pos);
            nodes.set_len(len + 1);
        }
    }

    /// Parser-only fast path: allocate and link a leaf node (CData/Comment/PI).
    #[inline(always)]
    pub(crate) fn push_leaf_fast(
        &mut self,
        parent: NodeId,
        kind: NodeKind<'a>,
        byte_pos: usize,
        byte_end_pos: usize,
    ) {
        let nodes = self.ensure_mutable();
        let len = nodes.len();
        if len == nodes.capacity() {
            Self::grow_nodes_one(nodes);
        }
        let id = NodeId(len);
        let id_opt = OptNodeId::some(id);
        let prev = {
            let p = &mut nodes[parent.0];
            let prev = p.last_child;
            p.last_child = id_opt;
            if prev.is_none() {
                p.first_child = id_opt;
            }
            prev
        };
        if !prev.is_none() {
            nodes[prev.0 as usize].next_sibling = id_opt;
        }
        // SAFETY: `len < nodes.capacity()` was just established above.
        unsafe {
            let slot = nodes.as_mut_ptr().add(len);
            std::ptr::addr_of_mut!((*slot).kind).write(kind);
            std::ptr::addr_of_mut!((*slot).parent).write(OptNodeId::some(parent));
            std::ptr::addr_of_mut!((*slot).first_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).last_child).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).next_sibling).write(OptNodeId::NONE);
            std::ptr::addr_of_mut!((*slot).prev_sibling).write(prev);
            std::ptr::addr_of_mut!((*slot).byte_pos).write(byte_pos);
            std::ptr::addr_of_mut!((*slot).byte_end_pos).write(byte_end_pos);
            nodes.set_len(len + 1);
        }
    }

    /// Set the byte end position of a node.
    #[inline(always)]
    pub(crate) fn set_byte_end_pos(&mut self, id: NodeId, pos: usize) {
        match &mut self.storage {
            DocStorage::Compact(t) => {
                if let Some(node) = t.nodes.get_mut(id.0) {
                    node.byte_end_pos = pos as u32;
                }
            }
            DocStorage::Mutable(nodes) => {
                if let Some(node) = nodes.get_mut(id.0) {
                    node.byte_end_pos = pos;
                }
            }
        }
    }

    /// Allocate virtual attribute nodes for an element (mutable storage path).
    pub(crate) fn build_attribute_nodes(&mut self, element_id: NodeId) {
        self.ensure_mutable();
        let attrs: Vec<(QName<'a>, Cow<'a, str>)> = match self.node_kind(element_id) {
            Some(NodeKind::Element(e)) => e
                .attributes
                .iter()
                .map(|a| (a.name.clone(), a.value.clone()))
                .collect(),
            _ => return,
        };
        if let Some(ids) = self.attribute_nodes.remove(&element_id) {
            if ids.len() == attrs.len() {
                let nodes = self.ensure_mutable();
                for (id, (name, value)) in ids.iter().zip(attrs) {
                    nodes[id.0] = NodeData {
                        kind: NodeKind::Attribute(name, value),
                        parent: OptNodeId::some(element_id),
                        first_child: OptNodeId::NONE,
                        last_child: OptNodeId::NONE,
                        next_sibling: OptNodeId::NONE,
                        prev_sibling: OptNodeId::NONE,
                        byte_pos: 0,
                        byte_end_pos: 0,
                    };
                }
                self.attribute_nodes.insert(element_id, ids);
                return;
            }
            self.attr_node_pool.extend(ids);
        }
        let mut attr_ids = Vec::with_capacity(attrs.len());
        for (name, value) in attrs {
            let attr_id = match self.attr_node_pool.pop() {
                Some(id) => {
                    let nodes = self.ensure_mutable();
                    nodes[id.0] = NodeData {
                        kind: NodeKind::Attribute(name, value),
                        parent: OptNodeId::some(element_id),
                        first_child: OptNodeId::NONE,
                        last_child: OptNodeId::NONE,
                        next_sibling: OptNodeId::NONE,
                        prev_sibling: OptNodeId::NONE,
                        byte_pos: 0,
                        byte_end_pos: 0,
                    };
                    id
                }
                None => {
                    let id = self.alloc_node(NodeKind::Attribute(name, value), 0);
                    let nodes = self.ensure_mutable();
                    if let Some(node) = nodes.get_mut(id.0) {
                        node.parent = OptNodeId::some(element_id);
                    }
                    id
                }
            };
            attr_ids.push(attr_id);
        }
        if !attr_ids.is_empty() {
            self.attribute_nodes.insert(element_id, attr_ids);
        }
    }

    /// Get the virtual attribute node IDs for an element.
    ///
    /// Returns an empty slice if [`prepare_xpath()`](Self::prepare_xpath) has
    /// not been called or the element has no attributes.
    ///
    /// # Handle stability
    ///
    /// The returned `NodeId`s stay valid across a mutation followed by
    /// re-[`prepare_xpath()`](Self::prepare_xpath) as long as the element's
    /// own attribute count is unchanged. If attributes were added to or
    /// removed from the element (or the element no longer has any), its old
    /// attribute `NodeId`s are invalidated and their arena slots may be
    /// repurposed for other attributes -- do not read through them.
    pub fn get_attribute_nodes(&self, element_id: NodeId) -> &[NodeId] {
        self.attribute_nodes
            .get(&element_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Build virtual attribute nodes for all elements in the document.
    /// Must be called before XPath evaluation if the document was parsed
    /// without attribute node construction (the default for performance).
    ///
    /// Re-preparing after a mutation recycles the arena slots of superseded
    /// virtual attribute nodes rather than leaking them. Attribute `NodeId`s
    /// obtained earlier (from XPath results or
    /// [`get_attribute_nodes()`](Self::get_attribute_nodes)) remain valid for
    /// elements whose attribute count is unchanged; for elements whose
    /// attribute list changed shape they are invalidated and may be
    /// repurposed for different attributes.
    pub fn prepare_xpath(&mut self) {
        if !self.xpath_dirty {
            return;
        }
        // Fast path for unmutated CompactTree: append lightweight 52-byte
        // `KIND_ATTRIBUTE` records directly without cloning any `QName` or `Cow`!
        if let DocStorage::Compact(ref mut tree) = self.storage {
            if self.attribute_nodes.is_empty() && self.attr_node_pool.is_empty() {
                let orig_len = tree.nodes.len();
                let mut total_attrs = 0usize;
                let mut elem_with_attrs = 0usize;
                for i in 0..orig_len {
                    let n = tree.nodes[i];
                    if n.kind == KIND_ELEMENT {
                        let alen = n.elem_attr_len();
                        if alen > 0 {
                            total_attrs = total_attrs.saturating_add(alen);
                            elem_with_attrs += 1;
                        }
                    }
                }
                let _ = tree.nodes.try_reserve(total_attrs);
                let _ = self.attribute_nodes.try_reserve(elem_with_attrs);
                for i in 0..orig_len {
                    let n = tree.nodes[i];
                    if n.kind == KIND_ELEMENT {
                        let attr_len = n.elem_attr_len();
                        if attr_len > 0 {
                            let attr_start = n.elem_attr_start() as u32;
                            let mut attr_ids = Vec::with_capacity(attr_len);
                            for j in 0..attr_len {
                                let aid = NodeId(tree.nodes.len());
                                tree.nodes.push(CompactNode {
                                    kind: KIND_ATTRIBUTE,
                                    flags: 0,
                                    ns_id: NS_NONE,
                                    parent: i as u32,
                                    first_child: IDX_NONE,
                                    last_child: IDX_NONE,
                                    next_sibling: IDX_NONE,
                                    prev_sibling: IDX_NONE,
                                    byte_pos: 0,
                                    byte_end_pos: 0,
                                    aux1: attr_start + j as u32,
                                    aux2: 0,
                                });
                                attr_ids.push(aid);
                            }
                            self.attribute_nodes.insert(NodeId(i), attr_ids);
                        }
                    }
                }
                // `tree.nodes.len()` grew, so clear any stale `view_cache` slice
                // (it will be re-sized on demand if `node_kind` is ever called).
                tree.view_cache = std::sync::OnceLock::new();
                self.compute_doc_order();
                self.xpath_dirty = false;
                return;
            }
        }

        let nodes = self.ensure_mutable();
        let element_ids: Vec<NodeId> = nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| match &n.kind {
                NodeKind::Element(e) if !e.attributes.is_empty() => Some(NodeId(i)),
                _ => None,
            })
            .collect();
        if self.attribute_nodes.is_empty() {
            let attributes = element_ids.iter().fold(0usize, |count, &id| {
                count.saturating_add(self.element(id).map_or(0, |e| e.attributes.len()))
            });
            let pool_len = self.attr_node_pool.len();
            let nodes = self.ensure_mutable();
            let _ = nodes.try_reserve(attributes.saturating_sub(pool_len));
            let _ = self.attribute_nodes.try_reserve(element_ids.len());
        }
        if !self.attribute_nodes.is_empty() {
            let live: FastHashSet<NodeId> = element_ids.iter().copied().collect();
            let stale: Vec<NodeId> = self
                .attribute_nodes
                .keys()
                .filter(|k| !live.contains(k))
                .copied()
                .collect();
            for key in stale {
                if let Some(ids) = self.attribute_nodes.remove(&key) {
                    self.attr_node_pool.extend(ids);
                }
            }
        }
        for elem_id in element_ids {
            self.build_attribute_nodes(elem_id);
        }
        self.compute_doc_order();
        self.xpath_dirty = false;
    }

    /// Mark the XPath caches (virtual attribute nodes + document-order index)
    /// stale so the next [`Self::prepare_xpath`] rebuilds them. Called by every
    /// tree/attribute mutation; setting a bool is cheap enough to never matter on
    /// a hot path, and it cannot be forgotten the way an external invalidation
    /// call could.
    fn invalidate_xpath_caches(&mut self) {
        self.xpath_dirty = true;
        // The same mutations make parsed source ranges unreliable as
        // serialization capacity hints; see `source_hint_valid`.
        self.source_hint_valid = false;
    }

    /// Record that the arena is a faithful image of `input`, so source ranges
    /// may size serialization buffers. Called by the parser's DOM sink once
    /// the whole document has been built (the build itself goes through
    /// mutators that clear the flag).
    pub(crate) fn mark_source_hint_valid(&mut self) {
        self.source_hint_valid = true;
    }

    /// Assign each node its document-order position into `self.doc_order`, by a
    /// preorder tree walk: an element, then its attribute nodes (in attribute
    /// order), then its children (in document order) — matching XPath 1.0
    /// document order. Must run after attribute nodes are built. Unreachable
    /// nodes keep `u32::MAX`. O(n); used by node-set dedup to avoid per-call
    /// ancestor re-indexing (see `dedup_document_order` in `xpath.rs`).
    fn compute_doc_order(&mut self) {
        let len = self.node_count();
        if len == 0 {
            return;
        }
        let mut order = vec![u32::MAX; len];
        let mut counter: u32 = 0;
        let mut stack: Vec<NodeId> = vec![self.root];
        while let Some(n) = stack.pop() {
            order[n.0] = counter;
            counter = counter.wrapping_add(1);
            if let Some(attrs) = self.attribute_nodes.get(&n) {
                for &a in attrs {
                    if let Some(slot) = order.get_mut(a.0) {
                        *slot = counter;
                        counter = counter.wrapping_add(1);
                    }
                }
            }
            // Push children in reverse document order so they pop in order.
            let start = stack.len();
            let mut child = self.first_child(n);
            while let Some(cid) = child {
                stack.push(cid);
                child = self.next_sibling(cid);
            }
            stack[start..].reverse();
        }
        self.doc_order = order;
    }

    /// Whether the document-order index has been computed (`prepare_xpath`).
    pub(crate) fn doc_order_ready(&self) -> bool {
        !self.doc_order.is_empty()
    }

    /// The document-order position of `id` (`u32::MAX` if unreachable or out of
    /// range). Only meaningful when [`Self::doc_order_ready`].
    pub(crate) fn doc_order_at(&self, id: NodeId) -> u32 {
        self.doc_order.get(id.0).copied().unwrap_or(u32::MAX)
    }

    /// Create a new element node (not yet attached to the tree).
    pub fn create_element(&mut self, name: QName<'a>) -> NodeId {
        self.alloc_node(
            NodeKind::Element(Element {
                name,
                attributes: Vec::new(),
                namespace_declarations: Vec::new(),
            }),
            0,
        )
    }

    /// Declare a namespace binding on an element node.
    ///
    /// `prefix` is `None` (or `""`) for the default namespace. If the element
    /// already declares `prefix`, its URI is updated in place; otherwise a new
    /// declaration is appended. This writes to [`Element::namespace_declarations`]
    /// — the proper home for `xmlns`/`xmlns:*` output — rather than adding an
    /// attribute, so it serializes as a real namespace declaration.
    ///
    /// Returns `true` if `node` is an element (and the binding was recorded),
    /// `false` otherwise. Note that the serializer still filters reserved
    /// bindings (the `xmlns` prefix, `xml` bound to a non-XML URI, or any prefix
    /// bound to the XMLNS namespace), so declaring those here is a no-op on output.
    pub fn declare_namespace(
        &mut self,
        node: NodeId,
        prefix: Option<&str>,
        uri: impl Into<Cow<'a, str>>,
    ) -> bool {
        let prefix = prefix.unwrap_or("");
        match self.element_mut(node) {
            Some(el) => {
                let uri = uri.into();
                match el
                    .namespace_declarations
                    .iter_mut()
                    .find(|(p, _)| p.as_ref() == prefix)
                {
                    Some(slot) => slot.1 = uri,
                    None => {
                        let prefix = if prefix.is_empty() {
                            Cow::Borrowed("")
                        } else {
                            Cow::Owned(prefix.to_string())
                        };
                        el.namespace_declarations.push((prefix, uri));
                    }
                }
                true
            }
            None => false,
        }
    }

    /// Remove a namespace declaration for `prefix` (`None` or `""` for the
    /// default namespace) directly on `node`.
    ///
    /// Returns `true` if `node` is an element that carried a matching
    /// declaration (which has been removed), `false` otherwise.
    pub fn remove_namespace_declaration(&mut self, node: NodeId, prefix: Option<&str>) -> bool {
        let prefix = prefix.unwrap_or("");
        if self.node_kind_tag(node) != Some(KIND_ELEMENT) {
            return false;
        }
        let has_match = {
            let mut found = false;
            self.for_each_ns_decl(node, |p, _| {
                if p == prefix {
                    found = true;
                }
            });
            found
        };
        if !has_match {
            return false;
        }
        if let Some(el) = self.element_mut(node) {
            let before = el.namespace_declarations.len();
            el.namespace_declarations
                .retain(|(p, _)| p.as_ref() != prefix);
            let removed = el.namespace_declarations.len() != before;
            if removed {
                self.invalidate_xpath_caches();
            }
            removed
        } else {
            false
        }
    }

    /// Remove unused and redundant namespace declarations in the subtree rooted
    /// at `root`, consolidating descendant prefixes to in-scope ancestor
    /// declarations and optional `top_nsmap` bindings.
    ///
    /// - `top_nsmap`: optional `(prefix, uri)` pairs to declare on `root` (empty
    ///   prefix `""` denotes the default namespace). These take precedence on
    ///   `root` so descendant usages of the same URI consolidate to them; unused
    ///   entries are still pruned unless also listed in `keep_ns_prefixes`.
    /// - `keep_ns_prefixes`: prefixes (`""` for the default namespace) whose
    ///   declarations must be retained even if no element or attribute name in
    ///   the subtree references them (e.g. prefixes referenced only from QName
    ///   attribute values such as `xsi:type="xsd:string"`). Duplicate
    ///   declarations of the exact same `(prefix, uri)` on descendants are still
    ///   removed.
    ///
    /// Operates directly on compact storage when possible without promoting the
    /// document to mutable storage, falling back to mutable storage only if a
    /// compact arena limit is exceeded.
    ///
    /// Returns `true` if `root` is an element node in this document, `false`
    /// otherwise.
    ///
    /// # Examples
    ///
    /// ```
    /// let xml = r#"<md:Root xmlns:md="urn:md" xmlns:unused="urn:u"><ns0:Child xmlns:ns0="urn:md"/></md:Root>"#;
    /// let mut doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// assert!(doc.cleanup_namespaces(root, &[], &[]));
    /// assert_eq!(
    ///     doc.to_xml(),
    ///     r#"<md:Root xmlns:md="urn:md"><md:Child/></md:Root>"#
    /// );
    /// ```
    /// Compute the effective serialized ancestor namespace scope chain up to
    /// and including `end_elem`, in outermost-first order.
    ///
    /// Each entry is `(prefix, uri, is_synthesized)`, where `is_synthesized`
    /// is `true` for bindings that [`plan_element_namespaces`] synthesizes
    /// during serialization repair (not stored in `namespace_declarations`).
    fn effective_serialized_scope_chain(&self, end_elem: NodeId) -> Vec<(String, String, bool)> {
        let mut ancestors: Vec<NodeId> = Vec::new();
        let mut cur = Some(end_elem);
        while let Some(anc) = cur {
            if self.node_kind_tag(anc) != Some(KIND_ELEMENT) {
                break;
            }
            ancestors.push(anc);
            cur = self.parent(anc);
        }
        let mut accumulated: Vec<NsDecl<'_>> = Vec::new();
        let mut out: Vec<(String, String, bool)> = Vec::new();
        for &anc in ancestors.iter().rev() {
            let transient;
            let elem = match &self.storage {
                DocStorage::Compact(t) if anc.0 < t.nodes.len() => {
                    transient = t.serialization_view(self.input, anc.0);
                    match &transient {
                        NodeKind::Element(e) => Some(e),
                        _ => None,
                    }
                }
                _ => self.element(anc),
            };
            let Some(el) = elem else {
                continue;
            };
            let stored_len = el
                .namespace_declarations
                .iter()
                .filter(|(p, u)| serializable_ns_binding(p, u))
                .count();
            let scope = NsScope {
                parent: None,
                local: &accumulated,
            };
            let (_name_override, _attr_overrides, child_local) =
                plan_element_namespaces(el, &scope);
            for (idx, (p, u)) in child_local.into_iter().enumerate() {
                let p_owned = p.into_owned();
                let u_owned = u.into_owned();
                let is_synth = idx >= stored_len;
                out.push((p_owned.clone(), u_owned.clone(), is_synth));
                accumulated.push((Cow::Owned(p_owned), Cow::Owned(u_owned)));
            }
        }
        out
    }

    pub fn cleanup_namespaces(
        &mut self,
        root: NodeId,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
    ) -> bool {
        if self.node_kind_tag(root) != Some(KIND_ELEMENT) {
            return false;
        }
        let parent_elem = self
            .parent(root)
            .filter(|&pid| self.node_kind_tag(pid) == Some(KIND_ELEMENT));
        let needs_repaired_ancestors = parent_elem.is_some()
            && !matches!(
                &self.storage,
                DocStorage::Compact(t) if t.compact_serializable && t.namespace_aware
            );
        let mut effective_ancestors = if needs_repaired_ancestors {
            parent_elem.map(|pid| self.effective_serialized_scope_chain(pid))
        } else {
            None
        };
        let input = self.input;
        if let DocStorage::Compact(t) = &mut self.storage {
            if let Some(changed) = t.cleanup_namespaces(
                root.0,
                input,
                top_nsmap,
                keep_ns_prefixes,
                effective_ancestors.as_deref(),
            ) {
                if changed {
                    self.invalidate_xpath_caches();
                }
                return true;
            }
        }
        if effective_ancestors.is_none() {
            if let Some(pid) = parent_elem {
                effective_ancestors = Some(self.effective_serialized_scope_chain(pid));
            }
        }
        self.cleanup_namespaces_mutable(
            root,
            top_nsmap,
            keep_ns_prefixes,
            effective_ancestors.as_deref(),
        );
        true
    }

    fn cleanup_namespaces_mutable(
        &mut self,
        root: NodeId,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
        effective_ancestors: Option<&[(String, String, bool)]>,
    ) {
        let mut cur_top = top_nsmap;
        let mut use_attr_hint = false;
        loop {
            let pruned_shadow = self.cleanup_namespaces_mutable_pass(
                root,
                cur_top,
                keep_ns_prefixes,
                effective_ancestors,
                use_attr_hint,
            );
            if !pruned_shadow {
                break;
            }
            cur_top = &[];
            use_attr_hint = true;
        }
    }

    fn cleanup_namespaces_mutable_pass(
        &mut self,
        root: NodeId,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
        effective_ancestors: Option<&[(String, String, bool)]>,
        use_attr_hint: bool,
    ) -> bool {
        use crate::namespace::{XMLNS_NAMESPACE, XML_NAMESPACE};

        struct ScopeEntry {
            prefix: String,
            prefix_id: u32,
            ns_id: usize,
            owner_depth: u32,
            used: bool,
            is_synthesized: bool,
            prev_same_prefix: Option<usize>,
            guards_default: Option<usize>,
            guarded_head: usize,
            guarded_tail: usize,
            prev_in_ns: usize,
            next_in_ns: usize,
        }

        struct MutDecl {
            prefix: String,
            uri: String,
            dropped: bool,
            next_guarded: usize,
        }

        enum WalkStep {
            Enter { node_idx: usize, depth: u32 },
            Exit { node_idx: usize, scope_mark: usize },
        }

        const MUT_NS_NONE: usize = usize::MAX;

        let nodes = self.ensure_mutable();
        if root.0 >= nodes.len() || !matches!(nodes[root.0].kind, NodeKind::Element(_)) {
            return false;
        }

        // Prefix interner (`0` is `""`).
        let mut prefix_to_id: FastHashMap<String, u32> = FastHashMap::default();
        prefix_to_id.insert(String::new(), 0);
        let mut prefix_to_top: Vec<Option<usize>> = vec![None];
        let mut kept_prefix_flags: Vec<bool> = vec![false];
        let mut cand_slot: Vec<u32> = vec![u32::MAX];
        let mut top_prefix_flags: Vec<bool> = vec![false];

        let intern_prefix = |pfx: &str,
                             prefix_to_id: &mut FastHashMap<String, u32>,
                             prefix_to_top: &mut Vec<Option<usize>>,
                             kept_prefix_flags: &mut Vec<bool>,
                             cand_slot: &mut Vec<u32>,
                             top_prefix_flags: &mut Vec<bool>|
         -> u32 {
            if pfx.is_empty() {
                return 0;
            }
            if let Some(&id) = prefix_to_id.get(pfx) {
                return id;
            }
            let id = prefix_to_top.len() as u32;
            prefix_to_id.insert(pfx.to_string(), id);
            prefix_to_top.push(None);
            kept_prefix_flags.push(false);
            cand_slot.push(u32::MAX);
            top_prefix_flags.push(false);
            id
        };

        for &kp in keep_ns_prefixes {
            let pid = intern_prefix(
                kp,
                &mut prefix_to_id,
                &mut prefix_to_top,
                &mut kept_prefix_flags,
                &mut cand_slot,
                &mut top_prefix_flags,
            );
            kept_prefix_flags[pid as usize] = true;
        }

        // Namespace URI interner local to this pass.
        let mut uri_to_id: FastHashMap<String, usize> = FastHashMap::default();
        let mut uris: Vec<String> = Vec::new();
        let mut ns_active: Vec<(usize, usize)> = Vec::new();

        let intern_uri = |uri: &str,
                          uri_to_id: &mut FastHashMap<String, usize>,
                          uris: &mut Vec<String>,
                          ns_active: &mut Vec<(usize, usize)>|
         -> usize {
            if uri.is_empty() {
                return MUT_NS_NONE;
            }
            if let Some(&id) = uri_to_id.get(uri) {
                return id;
            }
            let id = uris.len();
            uris.push(uri.to_string());
            uri_to_id.insert(uri.to_string(), id);
            ns_active.push((usize::MAX, usize::MAX));
            id
        };

        let mut scope_stack: Vec<ScopeEntry> = Vec::with_capacity(16);

        let push_scope = |scope_stack: &mut Vec<ScopeEntry>,
                          prefix_to_top: &mut [Option<usize>],
                          ns_active: &mut [(usize, usize)],
                          prefix: String,
                          prefix_id: u32,
                          ns_id: usize,
                          owner_depth: u32,
                          used: bool,
                          guards_default: Option<usize>,
                          is_synthesized: bool|
         -> usize {
            let idx = scope_stack.len();
            let prev = prefix_to_top[prefix_id as usize];
            prefix_to_top[prefix_id as usize] = Some(idx);
            if let Some(prev_idx) = prev {
                let pns = scope_stack[prev_idx].ns_id;
                if pns != MUT_NS_NONE {
                    let pl = scope_stack[prev_idx].prev_in_ns;
                    let pr = scope_stack[prev_idx].next_in_ns;
                    if pl == usize::MAX {
                        ns_active[pns].0 = pr;
                    } else {
                        scope_stack[pl].next_in_ns = pr;
                    }
                    if pr == usize::MAX {
                        ns_active[pns].1 = pl;
                    } else {
                        scope_stack[pr].prev_in_ns = pl;
                    }
                }
            }
            let prev_in_ns = if ns_id != MUT_NS_NONE {
                let (head, tail) = ns_active[ns_id];
                if head == usize::MAX {
                    ns_active[ns_id] = (idx, idx);
                    usize::MAX
                } else {
                    scope_stack[tail].next_in_ns = idx;
                    ns_active[ns_id].1 = idx;
                    tail
                }
            } else {
                usize::MAX
            };
            scope_stack.push(ScopeEntry {
                prefix,
                prefix_id,
                ns_id,
                owner_depth,
                used,
                is_synthesized,
                prev_same_prefix: prev,
                guards_default,
                guarded_head: usize::MAX,
                guarded_tail: usize::MAX,
                prev_in_ns,
                next_in_ns: usize::MAX,
            });
            idx
        };

        let active_elem_binding = |ns_id: usize, ns_active: &[(usize, usize)]| -> Option<usize> {
            if ns_id == MUT_NS_NONE {
                return None;
            }
            let head = ns_active[ns_id].0;
            if head == usize::MAX {
                None
            } else {
                Some(head)
            }
        };

        let active_attr_binding = |ns_id: usize,
                                   ns_active: &[(usize, usize)],
                                   scope_stack: &[ScopeEntry]|
         -> Option<usize> {
            if ns_id == MUT_NS_NONE {
                return None;
            }
            let head = ns_active[ns_id].0;
            if head == usize::MAX {
                return None;
            }
            if !scope_stack[head].prefix.is_empty() {
                return Some(head);
            }
            let next = scope_stack[head].next_in_ns;
            if next == usize::MAX {
                None
            } else {
                Some(next)
            }
        };

        let synthesize_prefix = |preferred: &str,
                                 gen_counter: &mut usize,
                                 prefix_to_id: &mut FastHashMap<String, u32>,
                                 prefix_to_top: &mut Vec<Option<usize>>,
                                 kept_prefix_flags: &mut Vec<bool>,
                                 cand_slot: &mut Vec<u32>,
                                 top_prefix_flags: &mut Vec<bool>|
         -> (String, u32) {
            if !preferred.is_empty()
                && preferred != "xml"
                && preferred != "xmlns"
                && crate::writer::is_valid_xml_ncname(preferred)
            {
                let pid_opt = prefix_to_id.get(preferred).copied();
                let is_free = pid_opt.is_none_or(|pid| prefix_to_top[pid as usize].is_none());
                if is_free {
                    let pid = pid_opt.unwrap_or_else(|| {
                        let id = prefix_to_top.len() as u32;
                        prefix_to_id.insert(preferred.to_string(), id);
                        prefix_to_top.push(None);
                        kept_prefix_flags.push(false);
                        cand_slot.push(u32::MAX);
                        top_prefix_flags.push(false);
                        id
                    });
                    return (preferred.to_string(), pid);
                }
            }
            let mut buf = [0u8; 24];
            loop {
                let cand = format_ns_prefix(*gen_counter, &mut buf);
                *gen_counter += 1;
                let pid_opt = prefix_to_id.get(cand).copied();
                let is_free = pid_opt.is_none_or(|pid| {
                    prefix_to_top[pid as usize].is_none() && !kept_prefix_flags[pid as usize]
                });
                if is_free {
                    let pid = pid_opt.unwrap_or_else(|| {
                        let id = prefix_to_top.len() as u32;
                        prefix_to_id.insert(cand.to_string(), id);
                        prefix_to_top.push(None);
                        kept_prefix_flags.push(false);
                        cand_slot.push(u32::MAX);
                        top_prefix_flags.push(false);
                        id
                    });
                    return (cand.to_string(), pid);
                }
            }
        };

        // Pre-resolve `top_nsmap` in O(len) deduplicating duplicate prefixes (last wins).
        let mut resolved_top: Vec<(&str, u32, usize)> = Vec::with_capacity(top_nsmap.len());
        for &(pfx, uri) in top_nsmap {
            if !is_valid_cleanup_ns_decl(pfx, uri) {
                continue;
            }
            let ns_id = intern_uri(uri, &mut uri_to_id, &mut uris, &mut ns_active);
            let pfx_id = intern_prefix(
                pfx,
                &mut prefix_to_id,
                &mut prefix_to_top,
                &mut kept_prefix_flags,
                &mut cand_slot,
                &mut top_prefix_flags,
            );
            let slot = cand_slot[pfx_id as usize];
            if slot != u32::MAX {
                resolved_top[slot as usize].2 = ns_id;
            } else {
                cand_slot[pfx_id as usize] = resolved_top.len() as u32;
                top_prefix_flags[pfx_id as usize] = true;
                resolved_top.push((pfx, pfx_id, ns_id));
            }
        }
        for &(_, pfx_id, _) in &resolved_top {
            cand_slot[pfx_id as usize] = u32::MAX;
        }

        // Seed ancestor scope above `root` (outermost-first).
        if let Some(anc_decls) = effective_ancestors {
            for (p_str, u_str, is_synthesized) in anc_decls {
                if !is_valid_cleanup_ns_decl(p_str, u_str) {
                    continue;
                }
                let ns_id = intern_uri(u_str, &mut uri_to_id, &mut uris, &mut ns_active);
                let pfx_id = intern_prefix(
                    p_str,
                    &mut prefix_to_id,
                    &mut prefix_to_top,
                    &mut kept_prefix_flags,
                    &mut cand_slot,
                    &mut top_prefix_flags,
                );
                push_scope(
                    &mut scope_stack,
                    &mut prefix_to_top,
                    &mut ns_active,
                    p_str.clone(),
                    pfx_id,
                    ns_id,
                    0,
                    true,
                    None,
                    *is_synthesized,
                );
            }
        }

        let mut attr_node_span: FastHashMap<usize, (u32, u32)> = FastHashMap::default();
        let mut attr_ns_tins: Vec<Vec<u32>> = Vec::new();
        if use_attr_hint {
            let mut dfs: Vec<(usize, bool)> = vec![(root.0, false)];
            let mut ch_tmp: Vec<usize> = Vec::new();
            let mut timer: u32 = 0;
            while let Some((nid, exiting)) = dfs.pop() {
                if exiting {
                    if let Some(span) = attr_node_span.get_mut(&nid) {
                        span.1 = timer;
                    }
                    continue;
                }
                let NodeKind::Element(el) = &nodes[nid].kind else {
                    continue;
                };
                let tin = timer;
                timer += 1;
                attr_node_span.insert(nid, (tin, tin));
                for attr in &el.attributes {
                    match attr.name.namespace_uri.as_deref() {
                        None | Some("") | Some(XML_NAMESPACE) | Some(XMLNS_NAMESPACE) => {}
                        Some(uri) => {
                            let a_ns = intern_uri(uri, &mut uri_to_id, &mut uris, &mut ns_active);
                            if attr_ns_tins.len() <= a_ns {
                                attr_ns_tins.resize_with(a_ns + 1, Vec::new);
                            }
                            let list = &mut attr_ns_tins[a_ns];
                            if list.last().copied() != Some(tin) {
                                list.push(tin);
                            }
                        }
                    }
                }
                dfs.push((nid, true));
                ch_tmp.clear();
                let mut c = nodes[nid].first_child.to_option();
                while let Some(cid) = c {
                    if matches!(nodes[cid.0].kind, NodeKind::Element(_)) {
                        ch_tmp.push(cid.0);
                    }
                    c = nodes[cid.0].next_sibling.to_option();
                }
                for &ci in ch_tmp.iter().rev() {
                    dfs.push((ci, false));
                }
            }
        }

        let mut staged_decls: Vec<MutDecl> = Vec::new();
        let mut node_decl_ranges: Vec<(usize, usize, usize)> = Vec::new();
        let mut candidates: Vec<(String, u32, usize)> = Vec::new();
        let mut children_buf: Vec<usize> = Vec::new();
        let mut stack: Vec<WalkStep> = Vec::with_capacity(32);
        stack.push(WalkStep::Enter {
            node_idx: root.0,
            depth: 1,
        });

        let mut gen_counter: usize = 0;
        let mut pruned_shadow = false;

        while let Some(step) = stack.pop() {
            match step {
                WalkStep::Exit {
                    node_idx,
                    scope_mark,
                } => {
                    let dstart = staged_decls.len();
                    for idx in scope_mark..scope_stack.len() {
                        let entry_used = scope_stack[idx].used;
                        let entry_is_default = scope_stack[idx].prefix.is_empty();
                        let is_empty_binding = scope_stack[idx].ns_id == MUT_NS_NONE;
                        let prev_same_prefix = scope_stack[idx].prev_same_prefix;
                        let entry_guards_default = scope_stack[idx].guards_default;
                        let g_head = scope_stack[idx].guarded_head;
                        let g_tail = scope_stack[idx].guarded_tail;
                        scope_stack[idx].guarded_head = usize::MAX;
                        scope_stack[idx].guarded_tail = usize::MAX;

                        if !entry_used
                            && prev_same_prefix.is_some_and(|p| scope_stack[p].ns_id != MUT_NS_NONE)
                        {
                            pruned_shadow = true;
                        }
                        if entry_is_default && g_head != usize::MAX {
                            if entry_used {
                                if is_empty_binding {
                                    let mut cur = g_head;
                                    while cur != usize::MAX {
                                        staged_decls[cur].dropped = true;
                                        cur = staged_decls[cur].next_guarded;
                                    }
                                }
                            } else {
                                match prev_same_prefix {
                                    Some(outer_idx) if scope_stack[outer_idx].owner_depth > 0 => {
                                        if scope_stack[outer_idx].guarded_head == usize::MAX {
                                            scope_stack[outer_idx].guarded_head = g_head;
                                        } else {
                                            let prev_tail = scope_stack[outer_idx].guarded_tail;
                                            staged_decls[prev_tail].next_guarded = g_head;
                                        }
                                        scope_stack[outer_idx].guarded_tail = g_tail;
                                    }
                                    Some(outer_idx)
                                        if scope_stack[outer_idx].ns_id != MUT_NS_NONE => {}
                                    _ => {
                                        let mut cur = g_head;
                                        while cur != usize::MAX {
                                            staged_decls[cur].dropped = true;
                                            cur = staged_decls[cur].next_guarded;
                                        }
                                    }
                                }
                            }
                        }
                        if entry_used {
                            let staged_pos = staged_decls.len();
                            let uri = if is_empty_binding {
                                String::new()
                            } else {
                                uris[scope_stack[idx].ns_id].clone()
                            };
                            staged_decls.push(MutDecl {
                                prefix: scope_stack[idx].prefix.clone(),
                                uri,
                                dropped: false,
                                next_guarded: usize::MAX,
                            });
                            if let Some(guarded_idx) = entry_guards_default {
                                if scope_stack[guarded_idx].guarded_head == usize::MAX {
                                    scope_stack[guarded_idx].guarded_head = staged_pos;
                                } else {
                                    let prev_tail = scope_stack[guarded_idx].guarded_tail;
                                    staged_decls[prev_tail].next_guarded = staged_pos;
                                }
                                scope_stack[guarded_idx].guarded_tail = staged_pos;
                            }
                        }
                    }
                    let dlen = staged_decls.len() - dstart;
                    node_decl_ranges.push((node_idx, dstart, dlen));

                    while scope_stack.len() > scope_mark {
                        let entry = scope_stack.pop().expect("scope_stack.len() > scope_mark");
                        prefix_to_top[entry.prefix_id as usize] = entry.prev_same_prefix;
                        if entry.ns_id != MUT_NS_NONE {
                            let pl = entry.prev_in_ns;
                            let pr = entry.next_in_ns;
                            if pl == usize::MAX {
                                ns_active[entry.ns_id].0 = pr;
                            } else {
                                scope_stack[pl].next_in_ns = pr;
                            }
                            if pr == usize::MAX {
                                ns_active[entry.ns_id].1 = pl;
                            } else {
                                scope_stack[pr].prev_in_ns = pl;
                            }
                        }
                        if let Some(prev_idx) = entry.prev_same_prefix {
                            let pns = scope_stack[prev_idx].ns_id;
                            if pns != MUT_NS_NONE {
                                let pl = scope_stack[prev_idx].prev_in_ns;
                                let pr = scope_stack[prev_idx].next_in_ns;
                                if pl == usize::MAX {
                                    ns_active[pns].0 = prev_idx;
                                } else {
                                    scope_stack[pl].next_in_ns = prev_idx;
                                }
                                if pr == usize::MAX {
                                    ns_active[pns].1 = prev_idx;
                                } else {
                                    scope_stack[pr].prev_in_ns = prev_idx;
                                }
                            }
                        }
                    }
                }
                WalkStep::Enter { node_idx, depth } => {
                    let scope_mark = scope_stack.len();

                    // 1. Collect candidate declarations in O(decls) using `cand_slot`.
                    candidates.clear();
                    if node_idx == root.0 {
                        for &(pfx, pfx_id, ns_id) in &resolved_top {
                            cand_slot[pfx_id as usize] = candidates.len() as u32;
                            candidates.push((pfx.to_string(), pfx_id, ns_id));
                        }
                    }
                    if let NodeKind::Element(el) = &nodes[node_idx].kind {
                        for (p, u) in &el.namespace_declarations {
                            let p_str = p.as_ref();
                            let u_str = u.as_ref();
                            if !is_valid_cleanup_ns_decl(p_str, u_str) {
                                continue;
                            }
                            let pfx_id = intern_prefix(
                                p_str,
                                &mut prefix_to_id,
                                &mut prefix_to_top,
                                &mut kept_prefix_flags,
                                &mut cand_slot,
                                &mut top_prefix_flags,
                            );
                            if node_idx == root.0 && top_prefix_flags[pfx_id as usize] {
                                continue;
                            }
                            let ns_id =
                                intern_uri(u_str, &mut uri_to_id, &mut uris, &mut ns_active);
                            let slot = cand_slot[pfx_id as usize];
                            if slot != u32::MAX {
                                let entry = &mut candidates[slot as usize];
                                entry.0.clear();
                                entry.0.push_str(p_str);
                                entry.2 = ns_id;
                            } else {
                                cand_slot[pfx_id as usize] = candidates.len() as u32;
                                candidates.push((p_str.to_string(), pfx_id, ns_id));
                            }
                        }
                    } else {
                        for &(_, pfx_id, _) in &candidates {
                            cand_slot[pfx_id as usize] = u32::MAX;
                        }
                        continue;
                    }
                    for &(_, pfx_id, _) in &candidates {
                        cand_slot[pfx_id as usize] = u32::MAX;
                    }

                    // 2. Push non-redundant candidate declarations.
                    let elem_is_unnamespaced = match &nodes[node_idx].kind {
                        NodeKind::Element(el) => {
                            matches!(el.name.namespace_uri.as_deref(), None | Some(""))
                        }
                        _ => false,
                    };
                    for (pfx, pfx_id, ns_id) in candidates.drain(..) {
                        let is_kept = kept_prefix_flags[pfx_id as usize];
                        if pfx.is_empty() && ns_id != MUT_NS_NONE && elem_is_unnamespaced {
                            continue;
                        }
                        if let Some(active_idx) = prefix_to_top[pfx_id as usize] {
                            if scope_stack[active_idx].ns_id == ns_id
                                && !(is_kept && scope_stack[active_idx].is_synthesized)
                            {
                                continue;
                            }
                        }
                        if ns_id == MUT_NS_NONE {
                            if let Some(def_idx) = prefix_to_top[0] {
                                if scope_stack[def_idx].ns_id != MUT_NS_NONE {
                                    let guards = if scope_stack[def_idx].owner_depth > 0 {
                                        Some(def_idx)
                                    } else {
                                        None
                                    };
                                    push_scope(
                                        &mut scope_stack,
                                        &mut prefix_to_top,
                                        &mut ns_active,
                                        String::new(),
                                        0,
                                        MUT_NS_NONE,
                                        depth,
                                        is_kept,
                                        guards,
                                        false,
                                    );
                                }
                            }
                            continue;
                        }
                        if is_kept {
                            push_scope(
                                &mut scope_stack,
                                &mut prefix_to_top,
                                &mut ns_active,
                                pfx,
                                pfx_id,
                                ns_id,
                                depth,
                                true,
                                None,
                                false,
                            );
                            continue;
                        }
                        if pfx.is_empty() {
                            if active_elem_binding(ns_id, &ns_active).is_some() {
                                continue;
                            }
                        } else {
                            if active_attr_binding(ns_id, &ns_active, &scope_stack).is_some() {
                                continue;
                            }
                            if use_attr_hint {
                                if let Some(elem_idx) = active_elem_binding(ns_id, &ns_active) {
                                    if scope_stack[elem_idx].owner_depth < depth {
                                        let has_attr = attr_node_span.get(&node_idx).is_some_and(
                                            |&(tin, tout)| {
                                                attr_ns_tins.get(ns_id).is_some_and(|list| {
                                                    let pos = list.partition_point(|&t| t < tin);
                                                    pos < list.len() && list[pos] < tout
                                                })
                                            },
                                        );
                                        if !has_attr {
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        push_scope(
                            &mut scope_stack,
                            &mut prefix_to_top,
                            &mut ns_active,
                            pfx,
                            pfx_id,
                            ns_id,
                            depth,
                            false,
                            None,
                            false,
                        );
                    }

                    // 3 & 4. Resolve element QName and attribute QNames.
                    if let NodeKind::Element(el) = &mut nodes[node_idx].kind {
                        match el.name.namespace_uri.as_deref() {
                            None | Some("") => {
                                if let Some(def_idx) = prefix_to_top[0] {
                                    if scope_stack[def_idx].ns_id == MUT_NS_NONE {
                                        scope_stack[def_idx].used = true;
                                    } else {
                                        let guards = if scope_stack[def_idx].owner_depth > 0 {
                                            Some(def_idx)
                                        } else {
                                            None
                                        };
                                        push_scope(
                                            &mut scope_stack,
                                            &mut prefix_to_top,
                                            &mut ns_active,
                                            String::new(),
                                            0,
                                            MUT_NS_NONE,
                                            depth,
                                            true,
                                            guards,
                                            false,
                                        );
                                    }
                                }
                            }
                            Some(XML_NAMESPACE) => {
                                if el.name.prefix.as_deref() != Some("xml") {
                                    el.name.prefix = Some(Cow::Borrowed("xml"));
                                }
                            }
                            Some(XMLNS_NAMESPACE) => {}
                            Some(uri) => {
                                let elem_ns =
                                    intern_uri(uri, &mut uri_to_id, &mut uris, &mut ns_active);
                                let cur_pfx = el.name.prefix.as_deref().unwrap_or("");
                                let chosen_idx = if let Some(first_idx) =
                                    active_elem_binding(elem_ns, &ns_active)
                                {
                                    let owner_d = scope_stack[first_idx].owner_depth;
                                    if owner_d > 1 {
                                        prefix_to_id
                                            .get(cur_pfx)
                                            .and_then(|&pid| prefix_to_top[pid as usize])
                                            .filter(|&cidx| {
                                                scope_stack[cidx].ns_id == elem_ns
                                                    && scope_stack[cidx].owner_depth == owner_d
                                            })
                                            .unwrap_or(first_idx)
                                    } else {
                                        first_idx
                                    }
                                } else {
                                    let (new_pfx, pfx_id) = synthesize_prefix(
                                        cur_pfx,
                                        &mut gen_counter,
                                        &mut prefix_to_id,
                                        &mut prefix_to_top,
                                        &mut kept_prefix_flags,
                                        &mut cand_slot,
                                        &mut top_prefix_flags,
                                    );
                                    push_scope(
                                        &mut scope_stack,
                                        &mut prefix_to_top,
                                        &mut ns_active,
                                        new_pfx,
                                        pfx_id,
                                        elem_ns,
                                        depth,
                                        true,
                                        None,
                                        false,
                                    )
                                };
                                scope_stack[chosen_idx].used = true;
                                let target_pfx = scope_stack[chosen_idx].prefix.as_str();
                                if target_pfx != cur_pfx {
                                    el.name.prefix = if target_pfx.is_empty() {
                                        None
                                    } else {
                                        Some(Cow::Owned(target_pfx.to_string()))
                                    };
                                }
                            }
                        }

                        for attr in &mut el.attributes {
                            match attr.name.namespace_uri.as_deref() {
                                None | Some("") | Some(XMLNS_NAMESPACE) => {}
                                Some(XML_NAMESPACE) => {
                                    if attr.name.prefix.as_deref() != Some("xml") {
                                        attr.name.prefix = Some(Cow::Borrowed("xml"));
                                    }
                                }
                                Some(uri) => {
                                    let a_ns =
                                        intern_uri(uri, &mut uri_to_id, &mut uris, &mut ns_active);
                                    let cur_a_pfx = attr.name.prefix.as_deref().unwrap_or("");
                                    let chosen_idx = if let Some(first_idx) =
                                        active_attr_binding(a_ns, &ns_active, &scope_stack)
                                    {
                                        first_idx
                                    } else {
                                        let (new_pfx, pfx_id) = synthesize_prefix(
                                            cur_a_pfx,
                                            &mut gen_counter,
                                            &mut prefix_to_id,
                                            &mut prefix_to_top,
                                            &mut kept_prefix_flags,
                                            &mut cand_slot,
                                            &mut top_prefix_flags,
                                        );
                                        push_scope(
                                            &mut scope_stack,
                                            &mut prefix_to_top,
                                            &mut ns_active,
                                            new_pfx,
                                            pfx_id,
                                            a_ns,
                                            depth,
                                            true,
                                            None,
                                            false,
                                        )
                                    };
                                    scope_stack[chosen_idx].used = true;
                                    let target_pfx = scope_stack[chosen_idx].prefix.as_str();
                                    if target_pfx != cur_a_pfx {
                                        attr.name.prefix = Some(Cow::Owned(target_pfx.to_string()));
                                    }
                                }
                            }
                        }
                    }

                    stack.push(WalkStep::Exit {
                        node_idx,
                        scope_mark,
                    });
                    children_buf.clear();
                    let mut child = nodes[node_idx].first_child.to_option();
                    while let Some(cid) = child {
                        if matches!(nodes[cid.0].kind, NodeKind::Element(_)) {
                            children_buf.push(cid.0);
                        }
                        child = nodes[cid.0].next_sibling.to_option();
                    }
                    for &ci in children_buf.iter().rev() {
                        stack.push(WalkStep::Enter {
                            node_idx: ci,
                            depth: depth + 1,
                        });
                    }
                }
            }
        }

        // Apply surviving declarations to every visited element.
        for (nid, dstart, dlen) in node_decl_ranges {
            if let NodeKind::Element(el) = &mut nodes[nid].kind {
                el.namespace_declarations.clear();
                for d in &staged_decls[dstart..dstart + dlen] {
                    if d.dropped {
                        continue;
                    }
                    let p = if d.prefix.is_empty() {
                        Cow::Borrowed("")
                    } else {
                        Cow::Owned(d.prefix.clone())
                    };
                    let u = if d.uri.is_empty() {
                        Cow::Borrowed("")
                    } else {
                        Cow::Owned(d.uri.clone())
                    };
                    el.namespace_declarations.push((p, u));
                }
            }
        }

        self.invalidate_xpath_caches();
        pruned_shadow
    }

    /// Create a new text node (not yet attached to the tree).
    pub fn create_text(&mut self, text: impl Into<Cow<'a, str>>) -> NodeId {
        self.alloc_node(NodeKind::Text(text.into()), 0)
    }

    /// Create a new comment node (not yet attached to the tree).
    pub fn create_comment(&mut self, text: impl Into<Cow<'a, str>>) -> NodeId {
        self.alloc_node(NodeKind::Comment(text.into()), 0)
    }

    /// Create a new processing instruction node (not yet attached to the tree).
    pub fn create_processing_instruction(
        &mut self,
        target: impl Into<Cow<'a, str>>,
        data: Option<Cow<'a, str>>,
    ) -> NodeId {
        self.alloc_node(
            NodeKind::ProcessingInstruction(ProcessingInstruction {
                target: target.into(),
                data,
            }),
            0,
        )
    }

    /// Create a new CDATA node (not yet attached to the tree).
    pub fn create_cdata(&mut self, text: impl Into<Cow<'a, str>>) -> NodeId {
        self.alloc_node(NodeKind::CData(text.into()), 0)
    }

    // ─── Tree access ───

    /// Zero-materialization kind tag (`KIND_*`) for XPath hot loops.
    #[inline(always)]
    pub(crate) fn node_kind_tag(&self, id: NodeId) -> Option<u8> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).map(|n| n.kind),
            DocStorage::Mutable(nodes) => nodes.get(id.0).map(|n| match &n.kind {
                NodeKind::Document => KIND_DOCUMENT,
                NodeKind::Element(_) => KIND_ELEMENT,
                NodeKind::Text(_) => KIND_TEXT,
                NodeKind::CData(_) => KIND_CDATA,
                NodeKind::Comment(_) => KIND_COMMENT,
                NodeKind::ProcessingInstruction(_) => KIND_PI,
                NodeKind::Attribute(_, _) => KIND_ATTRIBUTE,
            }),
        }
    }

    /// Zero-materialization `(local_name, namespace_uri)` for Element or Attribute nodes.
    #[inline(always)]
    pub(crate) fn elem_or_attr_name_ns(&self, id: NodeId) -> Option<(&str, Option<&str>)> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let &n = t.nodes.get(id.0)?;
                if n.kind == KIND_ELEMENT {
                    let local = t.elem_local_name(n, self.input);
                    let ns = if n.ns_id == NS_NONE {
                        None
                    } else {
                        t.namespaces.get(n.ns_id as usize).map(|c| c.as_ref())
                    };
                    Some((local, ns))
                } else if n.kind == KIND_ATTRIBUTE {
                    let a = t.attrs[n.aux1 as usize];
                    let local = a.local_name_in(self.input, &t.owned_strings, t.edit_str());
                    let ns_id = a.ns_id();
                    let ns = if ns_id == NS_NONE {
                        None
                    } else {
                        t.namespaces.get(ns_id as usize).map(|c| c.as_ref())
                    };
                    Some((local, ns))
                } else {
                    None
                }
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Element(e) => {
                    Some((e.name.local_name.as_ref(), e.name.namespace_uri.as_deref()))
                }
                NodeKind::Attribute(q, _) => {
                    Some((q.local_name.as_ref(), q.namespace_uri.as_deref()))
                }
                _ => None,
            },
        }
    }

    /// Zero-materialization XPath 1.0 string-value of a node.
    #[inline]
    pub(crate) fn node_string_value(&self, id: NodeId) -> String {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(&n) = t.nodes.get(id.0) else {
                    return String::new();
                };
                match n.kind {
                    KIND_DOCUMENT | KIND_ELEMENT => self.text_content_deep(id),
                    KIND_TEXT | KIND_CDATA | KIND_COMMENT => t.text_str(n, self.input).to_string(),
                    KIND_ATTRIBUTE => t.attrs[n.aux1 as usize]
                        .value_str(self.input, &t.owned_strings, t.edit_str())
                        .to_string(),
                    KIND_PI => t
                        .pi_data_str(n, self.input)
                        .map(str::to_string)
                        .unwrap_or_default(),
                    _ => String::new(),
                }
            }
            DocStorage::Mutable(nodes) => match nodes.get(id.0).map(|n| &n.kind) {
                Some(NodeKind::Document) | Some(NodeKind::Element(_)) => self.text_content_deep(id),
                Some(NodeKind::Text(s)) | Some(NodeKind::CData(s)) | Some(NodeKind::Comment(s)) => {
                    s.to_string()
                }
                Some(NodeKind::ProcessingInstruction(pi)) => {
                    pi.data.as_ref().map(|d| d.to_string()).unwrap_or_default()
                }
                Some(NodeKind::Attribute(_, v)) => v.to_string(),
                None => String::new(),
            },
        }
    }

    /// Returns `true` if this document is backed by compact flat-arena storage.
    #[inline(always)]
    pub fn is_compact(&self) -> bool {
        matches!(self.storage, DocStorage::Compact(_))
    }

    /// Returns `false` when the document is an intact namespace-aware compact
    /// tree (where XML Namespaces parsing guarantees no bare element exists
    /// under a non-empty default namespace).
    #[inline(always)]
    pub fn can_have_bare_name_under_default_ns(&self) -> bool {
        match &self.storage {
            DocStorage::Compact(t) => !t.namespace_aware || !t.compact_serializable,
            DocStorage::Mutable(_) => true,
        }
    }

    /// Zero-materialization kind discriminant of `id`.
    #[inline(always)]
    pub fn node_kind_tag_of(&self, id: NodeId) -> Option<NodeKindTag> {
        match self.node_kind_tag(id)? {
            KIND_DOCUMENT => Some(NodeKindTag::Document),
            KIND_ELEMENT => Some(NodeKindTag::Element),
            KIND_TEXT => Some(NodeKindTag::Text),
            KIND_CDATA => Some(NodeKindTag::CData),
            KIND_COMMENT => Some(NodeKindTag::Comment),
            KIND_PI => Some(NodeKindTag::ProcessingInstruction),
            KIND_ATTRIBUTE => Some(NodeKindTag::Attribute),
            _ => None,
        }
    }

    /// Zero-materialization `(namespace_uri, prefix, local_name)` of an element node.
    #[inline(always)]
    pub fn element_qname_parts(&self, id: NodeId) -> Option<(Option<&str>, Option<&str>, &str)> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind != KIND_ELEMENT {
                    return None;
                }
                let ns = if n.ns_id == NS_NONE {
                    None
                } else {
                    t.namespaces.get(n.ns_id as usize).map(|c| c.as_ref())
                };
                let pfx = t.elem_prefix(n, self.input);
                let local = t.elem_local_name(n, self.input);
                Some((ns, pfx, local))
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Element(e) => Some((
                    e.name.namespace_uri.as_deref(),
                    e.name.prefix.as_deref(),
                    e.name.local_name.as_ref(),
                )),
                _ => None,
            },
        }
    }

    /// Zero-materialization `(interned_ns_id, namespace_uri, local_name)` of an element.
    /// `interned_ns_id` is `u16::MAX` for mutable documents or `NS_NONE` (`0x0FFF`) for no namespace.
    #[inline(always)]
    pub fn element_ns_id_and_local(&self, id: NodeId) -> Option<(u16, Option<&str>, &str)> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind != KIND_ELEMENT {
                    return None;
                }
                let ns = if n.ns_id == NS_NONE {
                    None
                } else {
                    t.namespaces.get(n.ns_id as usize).map(|c| c.as_ref())
                };
                Some((n.ns_id, ns, t.elem_local_name(n, self.input)))
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Element(e) => Some((
                    u16::MAX,
                    e.name.namespace_uri.as_deref(),
                    e.name.local_name.as_ref(),
                )),
                _ => None,
            },
        }
    }

    /// Look up the compact interned namespace id for `uri`, if this document
    /// is compact and contains `uri`.
    #[inline(always)]
    pub fn resolve_namespace_id(&self, uri: &str) -> Option<u16> {
        match &self.storage {
            DocStorage::Compact(t) => t.find_namespace_id(uri),
            DocStorage::Mutable(_) => None,
        }
    }

    /// Return the contiguous pre-order index range `(start, end)` for `id`'s
    /// subtree when backed by a pre-order contiguous compact tree.
    #[inline(always)]
    pub fn compact_subtree_range(&self, id: NodeId) -> Option<(usize, usize)> {
        match &self.storage {
            DocStorage::Compact(t) => t.subtree_end(id.0).map(|end| (id.0, end)),
            DocStorage::Mutable(_) => None,
        }
    }

    /// Advance a flat compact-tree scan over `*pos..end` to the next matching
    /// node, updating `*pos` past the returned match.
    #[inline]
    pub fn compact_scan_next(
        &self,
        pos: &mut usize,
        end: usize,
        mode: u8,
        target_ns_id: u16,
        local: &str,
    ) -> Option<NodeId> {
        let DocStorage::Compact(t) = &self.storage else {
            return None;
        };
        let end = end.min(t.tree_node_len as usize);
        let mut i = *pos;
        let nodes = &t.nodes;
        match mode {
            0 => {
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if matches!(n.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        *pos = i;
                        return Some(NodeId(i - 1));
                    }
                }
            }
            1 => {
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if n.kind == KIND_ELEMENT {
                        *pos = i;
                        return Some(NodeId(i - 1));
                    }
                }
            }
            _ => {
                let lb = local.as_bytes();
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if n.kind == KIND_ELEMENT && n.ns_id == target_ns_id {
                        let el = t.elem_local_name(n, self.input).as_bytes();
                        if el.len() == lb.len() && el == lb {
                            *pos = i;
                            return Some(NodeId(i - 1));
                        }
                    }
                }
            }
        }
        *pos = end;
        None
    }

    /// Fill up to `limit` matching node IDs from a compact-tree scan over
    /// `*pos..end`, updating `*pos`.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn compact_scan_batch(
        &self,
        pos: &mut usize,
        end: usize,
        mode: u8,
        target_ns_id: u16,
        local: &str,
        limit: usize,
        out: &mut Vec<NodeId>,
    ) {
        let DocStorage::Compact(t) = &self.storage else {
            return;
        };
        let end = end.min(t.tree_node_len as usize);
        let mut i = *pos;
        let nodes = &t.nodes;
        match mode {
            0 => {
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if matches!(n.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        out.push(NodeId(i - 1));
                        if out.len() >= limit {
                            *pos = i;
                            return;
                        }
                    }
                }
            }
            1 => {
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if n.kind == KIND_ELEMENT {
                        out.push(NodeId(i - 1));
                        if out.len() >= limit {
                            *pos = i;
                            return;
                        }
                    }
                }
            }
            _ => {
                let lb = local.as_bytes();
                while i < end {
                    let n = nodes[i];
                    i += 1;
                    if n.kind == KIND_ELEMENT && n.ns_id == target_ns_id {
                        let el = t.elem_local_name(n, self.input).as_bytes();
                        if el.len() == lb.len() && el == lb {
                            out.push(NodeId(i - 1));
                            if out.len() >= limit {
                                *pos = i;
                                return;
                            }
                        }
                    }
                }
            }
        }
        *pos = end;
    }

    /// Zero-materialization exact `(namespace_uri, local_name)` attribute lookup.
    /// `namespace_uri = None` matches only attributes with no namespace.
    #[inline]
    pub fn get_attribute_exact(
        &self,
        id: NodeId,
        namespace_uri: Option<&str>,
        local_name: &str,
    ) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind != KIND_ELEMENT {
                    return None;
                }
                for &a in t.elem_attrs(n) {
                    if namespace_uri.is_some() && a.ns_id() == COMPACT_NS_NONE {
                        continue;
                    }
                    if a.local_name_in(self.input, &t.owned_strings, t.edit_str()) == local_name
                        && t.namespaces.get(a.ns_id() as usize).map(|uri| uri.as_ref())
                            == namespace_uri
                    {
                        return Some(a.value_str(self.input, &t.owned_strings, t.edit_str()));
                    }
                }
                None
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Element(e) => e
                    .attributes
                    .iter()
                    .find(|a| {
                        a.name.local_name.as_ref() == local_name
                            && a.name.namespace_uri.as_deref() == namespace_uri
                    })
                    .map(|a| a.value.as_ref()),
                _ => None,
            },
        }
    }

    /// Determine how `xsi:*` attributes can be located in this document:
    /// - `None` when a compact document has no interned `uri` at all (skip all per-element checks)
    /// - `Some(Some(id))` when a compact document interns `uri` at a single `ns_id` (1-compare filter)
    /// - `Some(None)` when mutable storage or multiple interned IDs require URI comparison.
    #[inline]
    pub(crate) fn xsi_namespace_hint(&self, uri: &str) -> Option<Option<u16>> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let mut found: Option<u16> = None;
                for (idx, u) in t.namespaces.iter().enumerate() {
                    if u.as_ref() == uri {
                        if found.is_some() {
                            return Some(None);
                        }
                        found = u16::try_from(idx).ok();
                        if found.is_none() {
                            return Some(None);
                        }
                    }
                }
                found.map(Some)
            }
            DocStorage::Mutable(_) => Some(None),
        }
    }

    /// Fetch `(xsi:nil, xsi:type)` in a single scan over `id`'s attributes,
    /// using `single_ns_id` when available to skip all non-XSI attributes with
    /// a single `u16` comparison.
    #[inline]
    pub(crate) fn get_xsi_nil_and_type(
        &self,
        id: NodeId,
        xsi_ns: &str,
        single_ns_id: Option<u16>,
    ) -> (Option<&str>, Option<&str>) {
        let mut nil = None;
        let mut ty = None;
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(&n) = t.nodes.get(id.0) else {
                    return (None, None);
                };
                if n.kind != KIND_ELEMENT {
                    return (None, None);
                }
                for &a in t.elem_attrs(n) {
                    let is_xsi = match single_ns_id {
                        Some(target_id) => a.ns_id() == target_id,
                        None => {
                            a.ns_id() != COMPACT_NS_NONE
                                && t.namespaces.get(a.ns_id() as usize).map(|u| u.as_ref())
                                    == Some(xsi_ns)
                        }
                    };
                    if is_xsi {
                        match a.local_name_in(self.input, &t.owned_strings, t.edit_str()) {
                            "nil" if nil.is_none() => {
                                nil = Some(a.value_str(self.input, &t.owned_strings, t.edit_str()));
                                if ty.is_some() {
                                    break;
                                }
                            }
                            "type" if ty.is_none() => {
                                ty = Some(a.value_str(self.input, &t.owned_strings, t.edit_str()));
                                if nil.is_some() {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            DocStorage::Mutable(nodes) => {
                if let Some(NodeKind::Element(e)) = nodes.get(id.0).map(|n| &n.kind) {
                    for a in &e.attributes {
                        if a.name.namespace_uri.as_deref() == Some(xsi_ns) {
                            match a.name.local_name.as_ref() {
                                "nil" if nil.is_none() => {
                                    nil = Some(a.value.as_ref());
                                    if ty.is_some() {
                                        break;
                                    }
                                }
                                "type" if ty.is_none() => {
                                    ty = Some(a.value.as_ref());
                                    if nil.is_some() {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
        (nil, ty)
    }

    /// Zero-materialization attribute value of a virtual XPath `Attribute` node.
    #[inline(always)]
    pub fn attribute_value(&self, id: NodeId) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind == KIND_ATTRIBUTE {
                    Some(t.attrs[n.aux1 as usize].value_str(
                        self.input,
                        &t.owned_strings,
                        t.edit_str(),
                    ))
                } else {
                    None
                }
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Attribute(_, v) => Some(v.as_ref()),
                _ => None,
            },
        }
    }

    /// Zero-materialization text of a Comment node.
    #[inline(always)]
    pub fn comment_text(&self, id: NodeId) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind == KIND_COMMENT {
                    Some(t.text_str(n, self.input))
                } else {
                    None
                }
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::Comment(s) => Some(s.as_ref()),
                _ => None,
            },
        }
    }

    /// Zero-materialization `(target, data)` of a ProcessingInstruction node.
    #[inline(always)]
    pub fn pi_parts(&self, id: NodeId) -> Option<(&str, Option<&str>)> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind == KIND_PI {
                    Some((t.pi_target_str(n, self.input), t.pi_data_str(n, self.input)))
                } else {
                    None
                }
            }
            DocStorage::Mutable(nodes) => match &nodes.get(id.0)?.kind {
                NodeKind::ProcessingInstruction(pi) => {
                    Some((pi.target.as_ref(), pi.data.as_deref()))
                }
                _ => None,
            },
        }
    }

    /// Zero-materialization visitor over an element's attributes: `(ns_uri, local_name, value)`.
    #[inline]
    pub fn for_each_attribute<'d>(
        &'d self,
        id: NodeId,
        mut f: impl FnMut(Option<&'d str>, &'d str, &'d str),
    ) {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(&n) = t.nodes.get(id.0) else { return };
                if n.kind != KIND_ELEMENT {
                    return;
                }
                for &a in t.elem_attrs(n) {
                    let ns_id = a.ns_id();
                    let ns = if ns_id == NS_NONE {
                        None
                    } else {
                        t.namespaces.get(ns_id as usize).map(|c| c.as_ref())
                    };
                    let local = a.local_name_in(self.input, &t.owned_strings, t.edit_str());
                    let val = a.value_str(self.input, &t.owned_strings, t.edit_str());
                    f(ns, local, val);
                }
            }
            DocStorage::Mutable(nodes) => {
                if let Some(NodeKind::Element(e)) = nodes.get(id.0).map(|n| &n.kind) {
                    for a in &e.attributes {
                        f(
                            a.name.namespace_uri.as_deref(),
                            a.name.local_name.as_ref(),
                            a.value.as_ref(),
                        );
                    }
                }
            }
        }
    }

    /// Zero-materialization visitor over an element's attributes:
    /// `(ns_uri, prefix, local_name, value)`.
    #[inline]
    pub fn for_each_attribute_full<'d>(
        &'d self,
        id: NodeId,
        mut f: impl FnMut(Option<&'d str>, Option<&'d str>, &'d str, &'d str),
    ) {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(&n) = t.nodes.get(id.0) else { return };
                if n.kind != KIND_ELEMENT || n.elem_attr_len() == 0 {
                    return;
                }
                for &a in t.elem_attrs(n) {
                    let ns_id = a.ns_id();
                    let ns = if ns_id == NS_NONE {
                        None
                    } else {
                        t.namespaces.get(ns_id as usize).map(|c| c.as_ref())
                    };
                    let pfx = a.prefix_in(self.input, &t.owned_strings, t.edit_str());
                    let local = a.local_name_in(self.input, &t.owned_strings, t.edit_str());
                    let val = a.value_str(self.input, &t.owned_strings, t.edit_str());
                    f(ns, pfx, local, val);
                }
            }
            DocStorage::Mutable(nodes) => {
                if let Some(NodeKind::Element(e)) = nodes.get(id.0).map(|n| &n.kind) {
                    for a in &e.attributes {
                        f(
                            a.name.namespace_uri.as_deref(),
                            a.name.prefix.as_deref(),
                            a.name.local_name.as_ref(),
                            a.value.as_ref(),
                        );
                    }
                }
            }
        }
    }

    /// O(1) check whether an element has any non-namespace attributes.
    #[inline]
    pub fn has_attributes(&self, id: NodeId) -> bool {
        match &self.storage {
            DocStorage::Compact(t) => t
                .nodes
                .get(id.0)
                .is_some_and(|n| n.kind == KIND_ELEMENT && n.elem_attr_len() > 0),
            DocStorage::Mutable(nodes) => matches!(
                nodes.get(id.0).map(|n| &n.kind),
                Some(NodeKind::Element(e)) if !e.attributes.is_empty()
            ),
        }
    }

    /// Zero-materialization visitor over an element's own namespace declarations: `(prefix, uri)`.
    #[inline]
    pub fn for_each_ns_decl<'d>(&'d self, id: NodeId, mut f: impl FnMut(&'d str, &'d str)) {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(&n) = t.nodes.get(id.0) else { return };
                if n.kind != KIND_ELEMENT || (n.flags & FLAG_HAS_NS_DECLS) == 0 {
                    return;
                }
                for &d in t.elem_ns_decls(id.0 as u32, n) {
                    let pfx = d.prefix_in(self.input, &t.owned_strings);
                    let uri = if d.ns_id == NS_NONE {
                        ""
                    } else {
                        t.namespaces[d.ns_id as usize].as_ref()
                    };
                    f(pfx, uri);
                }
            }
            DocStorage::Mutable(nodes) => {
                if let Some(NodeKind::Element(e)) = nodes.get(id.0).map(|n| &n.kind) {
                    for (p, u) in &e.namespace_declarations {
                        f(p.as_ref(), u.as_ref());
                    }
                }
            }
        }
    }

    /// O(1) check whether an element has any own namespace declarations.
    #[inline(always)]
    pub fn has_own_ns_decls(&self, id: NodeId) -> bool {
        match &self.storage {
            DocStorage::Compact(t) => t
                .nodes
                .get(id.0)
                .is_some_and(|n| n.kind == KIND_ELEMENT && (n.flags & FLAG_HAS_NS_DECLS) != 0),
            DocStorage::Mutable(nodes) => matches!(
                nodes.get(id.0).map(|n| &n.kind),
                Some(NodeKind::Element(e)) if !e.namespace_declarations.is_empty()
            ),
        }
    }

    /// Check whether the document contains any Comment, ProcessingInstruction,
    /// or CData node matching the requested flags. O(1) on compact parsed trees.
    #[inline]
    pub fn has_any_misc_kind(&self, comments: bool, pis: bool, cdata: bool) -> bool {
        if !comments && !pis && !cdata {
            return false;
        }
        match &self.storage {
            DocStorage::Compact(t) => {
                let mask = (if comments { 1 } else { 0 })
                    | (if cdata { 2 } else { 0 })
                    | (if pis { 4 } else { 0 });
                (t.present_misc_kinds & mask) != 0
            }
            DocStorage::Mutable(nodes) => nodes.iter().any(|n| match n.kind {
                NodeKind::Comment(_) => comments,
                NodeKind::ProcessingInstruction(_) => pis,
                NodeKind::CData(_) => cdata,
                _ => false,
            }),
        }
    }

    /// Count content children (Element, Comment, PI) without materializing views.
    #[inline]
    pub fn content_child_count(&self, id: NodeId) -> usize {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(p) = t.nodes.get(id.0) else {
                    return 0;
                };
                if (p.flags & FLAG_HAS_CONTENT_CHILD) == 0 {
                    return 0;
                }
                let mut n = 0usize;
                let mut c = p.first_child;
                while c != IDX_NONE {
                    let node = t.nodes[c as usize];
                    if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        n += 1;
                    }
                    c = node.next_sibling;
                }
                n
            }
            DocStorage::Mutable(nodes) => {
                let mut n = 0usize;
                let mut c = nodes.get(id.0).and_then(|p| p.first_child.to_option());
                while let Some(cid) = c {
                    let node = &nodes[cid.0];
                    if matches!(
                        node.kind,
                        NodeKind::Element(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction(_)
                    ) {
                        n += 1;
                    }
                    c = node.next_sibling.to_option();
                }
                n
            }
        }
    }

    /// First content child (Element, Comment, PI) of `id`, skipping Text/CData.
    #[inline]
    pub fn first_content_child(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let p = t.nodes.get(id.0)?;
                if (p.flags & FLAG_HAS_CONTENT_CHILD) == 0 {
                    return None;
                }
                let mut c = p.first_child;
                while c != IDX_NONE {
                    let node = t.nodes[c as usize];
                    if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        return Some(NodeId(c as usize));
                    }
                    c = node.next_sibling;
                }
                None
            }
            DocStorage::Mutable(nodes) => {
                let mut c = nodes.get(id.0)?.first_child.to_option();
                while let Some(cid) = c {
                    let node = &nodes[cid.0];
                    if matches!(
                        node.kind,
                        NodeKind::Element(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction(_)
                    ) {
                        return Some(cid);
                    }
                    c = node.next_sibling.to_option();
                }
                None
            }
        }
    }

    /// Next content sibling (Element, Comment, PI) after `id`, skipping Text/CData.
    #[inline]
    pub fn next_content_sibling(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let mut c = t.nodes.get(id.0)?.next_sibling;
                while c != IDX_NONE {
                    let node = t.nodes[c as usize];
                    if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        return Some(NodeId(c as usize));
                    }
                    c = node.next_sibling;
                }
                None
            }
            DocStorage::Mutable(nodes) => {
                let mut c = nodes.get(id.0)?.next_sibling.to_option();
                while let Some(cid) = c {
                    let node = &nodes[cid.0];
                    if matches!(
                        node.kind,
                        NodeKind::Element(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction(_)
                    ) {
                        return Some(cid);
                    }
                    c = node.next_sibling.to_option();
                }
                None
            }
        }
    }

    /// Previous content sibling (Element, Comment, PI) before `id`, skipping Text/CData.
    #[inline]
    pub fn prev_content_sibling(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let mut c = t.nodes.get(id.0)?.prev_sibling;
                while c != IDX_NONE {
                    let node = t.nodes[c as usize];
                    if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        return Some(NodeId(c as usize));
                    }
                    c = node.prev_sibling;
                }
                None
            }
            DocStorage::Mutable(nodes) => {
                let mut c = nodes.get(id.0)?.prev_sibling.to_option();
                while let Some(cid) = c {
                    let node = &nodes[cid.0];
                    if matches!(
                        node.kind,
                        NodeKind::Element(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction(_)
                    ) {
                        return Some(cid);
                    }
                    c = node.prev_sibling.to_option();
                }
                None
            }
        }
    }

    /// Collect all content children (Element, Comment, PI) of `id` into `out`.
    #[inline]
    pub fn content_children_ids(&self, id: NodeId, out: &mut Vec<NodeId>) {
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(p) = t.nodes.get(id.0) else { return };
                let mut c = p.first_child;
                while c != IDX_NONE {
                    let node = t.nodes[c as usize];
                    if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                        out.push(NodeId(c as usize));
                    }
                    c = node.next_sibling;
                }
            }
            DocStorage::Mutable(nodes) => {
                let mut c = nodes.get(id.0).and_then(|p| p.first_child.to_option());
                while let Some(cid) = c {
                    let node = &nodes[cid.0];
                    if matches!(
                        node.kind,
                        NodeKind::Element(_)
                            | NodeKind::Comment(_)
                            | NodeKind::ProcessingInstruction(_)
                    ) {
                        out.push(cid);
                    }
                    c = node.next_sibling.to_option();
                }
            }
        }
    }

    /// Fast zero-materialization pre-order descendant scan matching `(ns, local)`
    /// (or `None` for all content nodes, or `Some((None, "*"))` for elements only),
    /// starting at `start` (inclusive).
    ///
    /// On pre-order contiguous compact trees this scans a flat slice of 40-byte
    /// `CompactNode`s with pre-resolved 12-bit `ns_id` comparison.
    pub fn scan_descendants_matching(
        &self,
        start: NodeId,
        mode: u8, // 0 = All content, 1 = Elements only, 2 = Named(ns, local)
        ns: Option<&str>,
        local: &str,
        limit: usize,
        out: &mut Vec<NodeId>,
    ) {
        if limit == 0 {
            return;
        }
        if let DocStorage::Compact(t) = &self.storage {
            if let Some(end) = t.subtree_end(start.0) {
                let nodes = &t.nodes[start.0..end];
                match mode {
                    0 => {
                        for (off, &n) in nodes.iter().enumerate() {
                            if matches!(n.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                                out.push(NodeId(start.0 + off));
                                if out.len() >= limit {
                                    return;
                                }
                            }
                        }
                    }
                    1 => {
                        for (off, &n) in nodes.iter().enumerate() {
                            if n.kind == KIND_ELEMENT {
                                out.push(NodeId(start.0 + off));
                                if out.len() >= limit {
                                    return;
                                }
                            }
                        }
                    }
                    _ => {
                        let target_ns = match ns {
                            None => NS_NONE,
                            Some(uri) => match t.find_namespace_id(uri) {
                                Some(id) => id,
                                None => return,
                            },
                        };
                        let local_bytes = local.as_bytes();
                        for (off, &n) in nodes.iter().enumerate() {
                            if n.kind == KIND_ELEMENT && n.ns_id == target_ns {
                                let el_local = t.elem_local_name(n, self.input).as_bytes();
                                if el_local.len() == local_bytes.len() && el_local == local_bytes {
                                    out.push(NodeId(start.0 + off));
                                    if out.len() >= limit {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                return;
            }
        }
        // Generic pointer walk (zero heap allocation for stack).
        let mut cur = start;
        loop {
            let matched = match mode {
                0 => matches!(
                    self.node_kind_tag(cur),
                    Some(KIND_ELEMENT | KIND_COMMENT | KIND_PI)
                ),
                1 => self.node_kind_tag(cur) == Some(KIND_ELEMENT),
                _ => self
                    .element_qname_parts(cur)
                    .is_some_and(|(ens, _, elocal)| ens == ns && elocal == local),
            };
            if matched {
                out.push(cur);
                if out.len() >= limit {
                    return;
                }
            }
            if let Some(fc) = self.first_child(cur) {
                cur = fc;
                continue;
            }
            loop {
                if cur == start {
                    return;
                }
                if let Some(s) = self.next_sibling(cur) {
                    cur = s;
                    break;
                }
                match self.parent(cur) {
                    Some(p) => cur = p,
                    None => return,
                }
            }
        }
    }

    /// Count descendants (including `start`) matching `mode`/`ns`/`local` with zero allocation.
    pub fn count_descendants_matching(
        &self,
        start: NodeId,
        mode: u8,
        ns: Option<&str>,
        local: &str,
    ) -> usize {
        if let DocStorage::Compact(t) = &self.storage {
            if let Some(end) = t.subtree_end(start.0) {
                let nodes = &t.nodes[start.0..end];
                let mut count = 0usize;
                match mode {
                    0 => {
                        for &n in nodes {
                            if matches!(n.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                                count += 1;
                            }
                        }
                    }
                    1 => {
                        for &n in nodes {
                            if n.kind == KIND_ELEMENT {
                                count += 1;
                            }
                        }
                    }
                    _ => {
                        let target_ns = match ns {
                            None => NS_NONE,
                            Some(uri) => match t.find_namespace_id(uri) {
                                Some(id) => id,
                                None => return 0,
                            },
                        };
                        let local_bytes = local.as_bytes();
                        for &n in nodes {
                            if n.kind == KIND_ELEMENT && n.ns_id == target_ns {
                                let el_local = t.elem_local_name(n, self.input).as_bytes();
                                if el_local.len() == local_bytes.len() && el_local == local_bytes {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
                return count;
            }
        }
        let mut count = 0usize;
        let mut cur = start;
        loop {
            let matched = match mode {
                0 => matches!(
                    self.node_kind_tag(cur),
                    Some(KIND_ELEMENT | KIND_COMMENT | KIND_PI)
                ),
                1 => self.node_kind_tag(cur) == Some(KIND_ELEMENT),
                _ => self
                    .element_qname_parts(cur)
                    .is_some_and(|(ens, _, elocal)| ens == ns && elocal == local),
            };
            if matched {
                count += 1;
            }
            if let Some(fc) = self.first_child(cur) {
                cur = fc;
                continue;
            }
            loop {
                if cur == start {
                    return count;
                }
                if let Some(s) = self.next_sibling(cur) {
                    cur = s;
                    break;
                }
                match self.parent(cur) {
                    Some(p) => cur = p,
                    None => return count,
                }
            }
        }
    }

    /// Find direct child elements (or descendants when `descendants == true`)
    /// matching optional tag filter and optional attribute presence/value predicate.
    #[allow(clippy::too_many_arguments)]
    pub fn find_elements_by_tag_and_attr(
        &self,
        parent: NodeId,
        descendants: bool,
        tag_wildcard: bool,
        tag_ns: Option<&str>,
        tag_local: &str,
        attr_filter: Option<(Option<&str>, &str, Option<&str>)>,
        limit: usize,
        out: &mut Vec<NodeId>,
    ) {
        if limit == 0 {
            return;
        }
        if let DocStorage::Compact(t) = &self.storage {
            let target_tag_ns = if tag_wildcard {
                NS_NONE
            } else {
                match tag_ns {
                    None => NS_NONE,
                    Some(uri) => match t.find_namespace_id(uri) {
                        Some(id) => id,
                        None => return,
                    },
                }
            };
            let target_attr = match attr_filter {
                None => None,
                Some((ans, alocal, aval)) => {
                    let ans_id = match ans {
                        None => NS_NONE,
                        Some(uri) => match t.find_namespace_id(uri) {
                            Some(id) => id,
                            None => return,
                        },
                    };
                    Some((ans_id, alocal.as_bytes(), aval.map(str::as_bytes)))
                }
            };
            let tag_local_b = tag_local.as_bytes();
            let check_node = |n: CompactNode| -> bool {
                if n.kind != KIND_ELEMENT {
                    return false;
                }
                if !tag_wildcard {
                    if n.ns_id != target_tag_ns {
                        return false;
                    }
                    let el_local = t.elem_local_name(n, self.input).as_bytes();
                    if el_local.len() != tag_local_b.len() || el_local != tag_local_b {
                        return false;
                    }
                }
                if let Some((ans_id, alocal_b, aval_b)) = target_attr {
                    let mut ok = false;
                    for &a in t.elem_attrs(n) {
                        if a.ns_id() == ans_id {
                            let al = a
                                .local_name_in(self.input, &t.owned_strings, t.edit_str())
                                .as_bytes();
                            if al.len() == alocal_b.len() && al == alocal_b {
                                ok = match aval_b {
                                    None => true,
                                    Some(expected) => {
                                        a.value_str(self.input, &t.owned_strings, t.edit_str())
                                            .as_bytes()
                                            == expected
                                    }
                                };
                                break;
                            }
                        }
                    }
                    if !ok {
                        return false;
                    }
                }
                true
            };

            if descendants {
                if let Some(end) = t.subtree_end(parent.0) {
                    let start = parent.0 + 1;
                    if start < end {
                        for (off, &n) in t.nodes[start..end].iter().enumerate() {
                            if check_node(n) {
                                out.push(NodeId(start + off));
                                if out.len() >= limit {
                                    return;
                                }
                            }
                        }
                    }
                    return;
                }
            } else {
                let Some(p) = t.nodes.get(parent.0) else {
                    return;
                };
                let mut c = p.first_child;
                while c != IDX_NONE {
                    let n = t.nodes[c as usize];
                    if check_node(n) {
                        out.push(NodeId(c as usize));
                        if out.len() >= limit {
                            return;
                        }
                    }
                    c = n.next_sibling;
                }
                return;
            }
        }

        // Generic fallback for Mutable or non-contiguous trees.
        let matches_node = |id: NodeId| -> bool {
            let Some((ens, _, elocal)) = self.element_qname_parts(id) else {
                return false;
            };
            if !tag_wildcard && (ens != tag_ns || elocal != tag_local) {
                return false;
            }
            if let Some((ans, alocal, aval)) = attr_filter {
                match self.get_attribute_exact(id, ans, alocal) {
                    None => return false,
                    Some(v) => {
                        if let Some(expected) = aval {
                            if v != expected {
                                return false;
                            }
                        }
                    }
                }
            }
            true
        };

        if !descendants {
            let mut c = self.first_child(parent);
            while let Some(cid) = c {
                if matches_node(cid) {
                    out.push(cid);
                    if out.len() >= limit {
                        return;
                    }
                }
                c = self.next_sibling(cid);
            }
        } else {
            let Some(mut cur) = self.first_child(parent) else {
                return;
            };
            loop {
                if matches_node(cur) {
                    out.push(cur);
                    if out.len() >= limit {
                        return;
                    }
                }
                if let Some(fc) = self.first_child(cur) {
                    cur = fc;
                    continue;
                }
                loop {
                    if cur == parent {
                        return;
                    }
                    if let Some(s) = self.next_sibling(cur) {
                        cur = s;
                        break;
                    }
                    match self.parent(cur) {
                        Some(p) => cur = p,
                        None => return,
                    }
                }
            }
        }
    }

    /// Set or update an attribute on `id` in place while staying in compact
    /// storage whenever possible (unnamespaced valid-NCName non-`xmlns`
    /// attributes without forbidden XML chars). Returns `Err(())` if `self` is
    /// not compact or requires mutable fallback.
    ///
    /// Repeated edits keep compact storage proportional to the live
    /// attributes: a replaced value reuses its own bytes where possible, and
    /// storage abandoned by earlier edits is compacted once it dominates and
    /// again before overflow is reported. Source positions of other nodes are
    /// unaffected.
    #[allow(clippy::result_unit_err)]
    pub fn set_attribute_compact(
        &mut self,
        id: NodeId,
        local_name: &str,
        namespace_uri: Option<&str>,
        prefix: Option<&str>,
        value: &str,
    ) -> Result<Option<String>, ()> {
        let input = self.input;
        let DocStorage::Compact(t) = &mut self.storage else {
            return Err(());
        };
        let res = t.set_attribute_compact(id.0, input, local_name, namespace_uri, prefix, value)?;
        self.invalidate_xpath_caches();
        Ok(res)
    }

    /// Remove an attribute on `id` in place while staying in compact storage.
    /// Returns `Err(())` if `self` is not compact or `id` is not an element.
    #[allow(clippy::result_unit_err)]
    pub fn remove_attribute_compact(
        &mut self,
        id: NodeId,
        local_name: &str,
        namespace_uri: Option<&str>,
    ) -> Result<Option<String>, ()> {
        let input = self.input;
        let DocStorage::Compact(t) = &mut self.storage else {
            return Err(());
        };
        let res = t.remove_attribute_compact(id.0, input, local_name, namespace_uri)?;
        self.invalidate_xpath_caches();
        Ok(res)
    }

    /// Create a compact-backed document with a single root element attached to
    /// the document node. Falls back to mutable storage on compact overflow.
    pub fn create_compact_root_element(
        local_name: &str,
        namespace_uri: Option<&str>,
        prefix: Option<&str>,
        ns_decls: &[(&str, &str)],
    ) -> Document<'static> {
        if let Some(tree) =
            CompactTree::new_single_element(local_name, namespace_uri, prefix, ns_decls)
        {
            return Document {
                storage: DocStorage::Compact(tree),
                root: NodeId(0),
                xml_declaration: None,
                doctype: None,
                attribute_nodes: FastHashMap::default(),
                doc_order: Vec::new(),
                xpath_dirty: true,
                attr_node_pool: Vec::new(),
                input: "",
                source_hint_valid: false,
            };
        }
        let mut doc = Document::new();
        let qname = match (namespace_uri, prefix) {
            (Some(ns), Some(p)) if !p.is_empty() => {
                QName::full(p.to_string(), ns.to_string(), local_name.to_string())
            }
            (Some(ns), _) => QName::with_namespace(ns.to_string(), local_name.to_string()),
            _ => QName::local(local_name.to_string()),
        };
        let nid = doc.create_element(qname);
        for &(p, u) in ns_decls {
            let pfx = if p.is_empty() { None } else { Some(p) };
            doc.declare_namespace(nid, pfx, u.to_string());
        }
        doc.append_child(doc.root, nid);
        doc
    }

    /// Clone a full document into a self-contained `'static` document preserving
    /// every `NodeId` 1-to-1 (used for Copy-on-Write materialization).
    pub fn clone_as_static(&self) -> Document<'static> {
        if let DocStorage::Compact(src_t) = &self.storage {
            if let Some(root_el) = self.document_element() {
                if self.first_child(self.root) == Some(root_el)
                    && self.last_child(self.root) == Some(root_el)
                    && root_el.0 == 1
                {
                    let mut dst_t = CompactTree::with_capacity(src_t.tree_node_len as usize, 0);
                    dst_t.has_source_ranges = false;
                    dst_t.namespace_aware = src_t.namespace_aware;
                    dst_t.compact_serializable = src_t.compact_serializable;
                    if dst_t
                        .import_subtree_from(src_t, self.input, 1, &[], Some(0), "")
                        .is_some()
                    {
                        return Document {
                            storage: DocStorage::Compact(dst_t),
                            root: NodeId(0),
                            xml_declaration: self
                                .xml_declaration
                                .as_ref()
                                .map(|d| d.clone().into_static()),
                            doctype: self
                                .doctype
                                .as_ref()
                                .map(|s| Cow::Owned(s.as_ref().to_string())),
                            attribute_nodes: FastHashMap::default(),
                            doc_order: Vec::new(),
                            xpath_dirty: true,
                            attr_node_pool: Vec::new(),
                            input: "",
                            source_hint_valid: false,
                        };
                    }
                }
            }
        }
        self.clone().into_static()
    }

    /// Clone a subtree into a brand new standalone `Document<'static>`, optionally
    /// redeclaring ancestor-inherited namespaces on the cloned root.
    /// Uses zero-per-node-allocation compact copy when `self` is compact.
    pub fn clone_subtree_as_document(
        &self,
        id: NodeId,
        inherit_ns: bool,
    ) -> Option<(Document<'static>, NodeId)> {
        if !self.is_linkable_node(id) {
            return None;
        }
        if let DocStorage::Compact(src_t) = &self.storage {
            let extra = if inherit_ns {
                self.inherited_ns_nearest_first(id)
            } else {
                Vec::new()
            };
            let mut dst_t = CompactTree::with_capacity(
                src_t
                    .subtree_end(id.0)
                    .map_or(16, |e| e.saturating_sub(id.0)),
                0,
            );
            dst_t.has_source_ranges = false;
            dst_t.namespace_aware = src_t.namespace_aware;
            dst_t.compact_serializable = src_t.compact_serializable;
            let trusted_clone = inherit_ns && src_t.compact_serializable && src_t.namespace_aware;
            if let Some(new_idx) = dst_t.import_subtree_from_mode_cached(
                src_t,
                self.input,
                id.0,
                &extra,
                None,
                false,
                "",
                None,
                trusted_clone,
            ) {
                let doc = Document {
                    storage: DocStorage::Compact(dst_t),
                    root: NodeId(0),
                    xml_declaration: None,
                    doctype: None,
                    attribute_nodes: FastHashMap::default(),
                    doc_order: Vec::new(),
                    xpath_dirty: true,
                    attr_node_pool: Vec::new(),
                    input: "",
                    source_hint_valid: false,
                };
                return Some((doc, NodeId(new_idx)));
            }
        }
        let mut dst = Document::new();
        let new_id = dst.import_subtree_with_ns(self, id, inherit_ns, None)?;
        Some((dst, new_id))
    }

    /// Pre-reserve compact arena storage for a batch of upcoming
    /// `import_subtree_with_ns` calls from compact sources, avoiding repeated
    /// reallocations of `nodes`, `attrs`, `ns_decls`, and `owned_strings`.
    pub fn reserve_for_compact_imports(
        &mut self,
        extra_nodes: usize,
        extra_attrs: usize,
        extra_ns_decls: usize,
        extra_ns_ranges: usize,
        extra_owned_bytes: usize,
    ) {
        if let DocStorage::Compact(dst_t) = &mut self.storage {
            dst_t.nodes.reserve(extra_nodes);
            dst_t.attrs.reserve(extra_attrs);
            dst_t.ns_decls.reserve(extra_ns_decls);
            dst_t.ns_decl_ranges.reserve(extra_ns_ranges);
            dst_t.owned_strings.reserve(extra_owned_bytes);
        }
    }

    /// Return a `(nodes, attrs, ns_decls, ns_ranges, owned_bytes)` size
    /// estimate for importing `id` from a compact document.
    pub fn compact_import_size_hint(
        &self,
        id: NodeId,
    ) -> Option<(usize, usize, usize, usize, usize)> {
        let DocStorage::Compact(t) = &self.storage else {
            return None;
        };
        t.subtree_import_size_hint(self.input, id.0)
    }

    /// Like [`import_subtree_with_ns`](Self::import_subtree_with_ns), using a
    /// caller-owned [`CompactImportCache`] for O(1) namespace interning across
    /// large batches of imports into the same destination document.
    pub fn import_subtree_with_ns_cached(
        &mut self,
        src: &Document<'_>,
        src_id: NodeId,
        inherit_ns: bool,
        append_to: Option<NodeId>,
        cache: &mut CompactImportCache,
    ) -> Option<NodeId> {
        self.import_subtree_with_ns_impl(
            src,
            src_id,
            inherit_ns,
            append_to,
            Some(&mut cache.ns_cache),
        )
    }

    /// Deep-copy `src_id` from `src` into `self` (staying in compact storage
    /// whenever both documents are compact), optionally appending it to
    /// `append_to` and inheriting ancestor namespaces from `src`.
    ///
    /// Returns `None` without mutating or promoting `self` if `src_id` is not
    /// an importable node or if `append_to` is not a valid container node
    /// (document or element) in `self`.
    pub fn import_subtree_with_ns(
        &mut self,
        src: &Document<'_>,
        src_id: NodeId,
        inherit_ns: bool,
        append_to: Option<NodeId>,
    ) -> Option<NodeId> {
        self.import_subtree_with_ns_impl(src, src_id, inherit_ns, append_to, None)
    }

    fn import_subtree_with_ns_impl(
        &mut self,
        src: &Document<'_>,
        src_id: NodeId,
        inherit_ns: bool,
        append_to: Option<NodeId>,
        cache: Option<&mut crate::compact::NsInternCache>,
    ) -> Option<NodeId> {
        if let Some(pid) = append_to {
            if !self.is_valid_parent_node(pid) {
                return None;
            }
        }
        if !src.is_linkable_node(src_id) {
            return None;
        }
        let mut extra = if inherit_ns {
            src.inherited_ns_nearest_first(src_id)
        } else {
            Vec::new()
        };
        if let Some(pid) = append_to {
            self.filter_redundant_inherited_ns(pid, &mut extra);
        }
        let dst_input = self.input;
        if let (DocStorage::Compact(dst_t), DocStorage::Compact(src_t)) =
            (&mut self.storage, &src.storage)
        {
            if let Some(new_idx) = dst_t.import_subtree_from_mode_cached(
                src_t,
                src.input,
                src_id.0,
                &extra,
                append_to.map(|p| p.0),
                false,
                dst_input,
                cache,
                false,
            ) {
                self.invalidate_xpath_caches();
                return Some(NodeId(new_idx));
            }
        }
        let new_id = self.import_subtree(src, src_id)?;
        if !extra.is_empty() {
            let owned_extra: Vec<(Cow<'static, str>, Cow<'static, str>)> = extra
                .into_iter()
                .map(|(p, u)| (Cow::Owned(p.to_string()), Cow::Owned(u.to_string())))
                .collect();
            if let Some(el) = self.element_mut(new_id) {
                el.namespace_declarations.extend(owned_extra);
            }
        }
        if let Some(pid) = append_to {
            self.append_child(pid, new_id);
        }
        Some(new_id)
    }

    /// Deep-copy `src_id` from `src` and prepend it as the first child of
    /// `parent`, staying in compact arena storage whenever both documents are
    /// compact (avoids promoting a large parsed tree to `Mutable`).
    ///
    /// Preserves any namespace declarations inherited from ancestors of
    /// `src_id` in `src` (redeclaring them on the imported root) so prefixes
    /// remain bound after prepending into `self`.
    ///
    /// Returns `None` without mutating or promoting `self` if `parent` is not
    /// a valid container node (document or element) in `self` or if `src_id`
    /// is not an importable node in `src`.
    pub fn import_subtree_prepend(
        &mut self,
        src: &Document<'_>,
        src_id: NodeId,
        parent: NodeId,
    ) -> Option<NodeId> {
        if !self.is_valid_parent_node(parent) || !src.is_linkable_node(src_id) {
            return None;
        }
        let mut extra = src.inherited_ns_nearest_first(src_id);
        self.filter_redundant_inherited_ns(parent, &mut extra);
        let dst_input = self.input;
        if let (DocStorage::Compact(dst_t), DocStorage::Compact(src_t)) =
            (&mut self.storage, &src.storage)
        {
            if let Some(new_idx) = dst_t.import_subtree_from_mode(
                src_t,
                src.input,
                src_id.0,
                &extra,
                Some(parent.0),
                true,
                dst_input,
            ) {
                self.invalidate_xpath_caches();
                return Some(NodeId(new_idx));
            }
        }
        let imported = self.import_subtree(src, src_id)?;
        if !extra.is_empty() {
            let owned_extra: Vec<(Cow<'static, str>, Cow<'static, str>)> = extra
                .into_iter()
                .map(|(p, u)| (Cow::Owned(p.to_string()), Cow::Owned(u.to_string())))
                .collect();
            if let Some(el) = self.element_mut(imported) {
                el.namespace_declarations.extend(owned_extra);
            }
        }
        match self.first_child(parent) {
            Some(first) => self.insert_before(parent, imported, first),
            None => self.append_child(parent, imported),
        }
        Some(imported)
    }

    /// Filter inherited `(prefix, uri)` pairs to omit any binding already
    /// identically in scope at `parent` in `self`.
    fn filter_redundant_inherited_ns(&self, parent: NodeId, extra: &mut Vec<(&str, &str)>) {
        if extra.is_empty() || self.node_kind_tag(parent) != Some(KIND_ELEMENT) {
            return;
        }
        if matches!(
            &self.storage,
            DocStorage::Compact(t) if t.compact_serializable && t.namespace_aware
        ) {
            let mut dst_in_scope: FastHashMap<&str, &str> = FastHashMap::default();
            let mut cur = Some(parent);
            while let Some(anc) = cur {
                if self.node_kind_tag(anc) != Some(KIND_ELEMENT) {
                    break;
                }
                self.for_each_ns_decl(anc, |p, u| {
                    dst_in_scope.entry(p).or_insert(u);
                });
                cur = self.parent(anc);
            }
            extra.retain(|&(p, u)| match dst_in_scope.get(p) {
                Some(&dst_u) => dst_u != u,
                None => !(p.is_empty() && u.is_empty()),
            });
            return;
        }
        let chain = self.effective_serialized_scope_chain(parent);
        // Track the innermost effective binding per prefix: `Some(uri)` when
        // backed by a stored declaration, or `None` when serializer-synthesized
        // (which shadows outer stored bindings without being stored in DOM).
        let mut dst_in_scope: FastHashMap<&str, Option<&str>> = FastHashMap::default();
        for (p, u, is_synthesized) in &chain {
            if *is_synthesized {
                dst_in_scope.insert(p.as_str(), None);
            } else {
                dst_in_scope.insert(p.as_str(), Some(u.as_str()));
            }
        }
        extra.retain(|&(p, u)| match dst_in_scope.get(p) {
            Some(Some(dst_u)) => *dst_u != u,
            Some(None) => true,
            None => !(p.is_empty() && u.is_empty()),
        });
    }

    /// Namespace declarations `id` inherits from element ancestors and does not
    /// declare itself, nearest ancestor first (zero-materialization).
    fn inherited_ns_nearest_first(&self, id: NodeId) -> Vec<(&str, &str)> {
        if self.node_kind_tag(id) != Some(KIND_ELEMENT) {
            return Vec::new();
        }
        let mut parent = self.parent(id);
        // Fast path: root element has no element ancestors.
        match parent {
            Some(pid) if self.node_kind_tag(pid) == Some(KIND_ELEMENT) => {}
            _ => return Vec::new(),
        }
        let mut seen: FastHashSet<&str> = FastHashSet::default();
        self.for_each_ns_decl(id, |p, _| {
            seen.insert(p);
        });
        let mut out: Vec<(&str, &str)> = Vec::new();
        while let Some(anc) = parent {
            if self.node_kind_tag(anc) != Some(KIND_ELEMENT) {
                break;
            }
            self.for_each_ns_decl(anc, |p, u| {
                if seen.insert(p) {
                    out.push((p, u));
                }
            });
            parent = self.parent(anc);
        }
        out
    }

    /// Outermost-first inherited namespace declarations not redeclared on `id`
    /// (inner binding overrides outer in place, matching `dict(nsmap)` order).
    fn inherited_ns_outermost_first(&self, id: NodeId) -> Vec<(&str, &str)> {
        if self.node_kind_tag(id) != Some(KIND_ELEMENT) {
            return Vec::new();
        }
        let mut chain: [NodeId; 32] = [NodeId(0); 32];
        let mut depth = 0usize;
        let mut overflow: Vec<NodeId> = Vec::new();
        let mut cur = self.parent(id);
        while let Some(aid) = cur {
            if self.node_kind_tag(aid) != Some(KIND_ELEMENT) {
                break;
            }
            if depth < 32 {
                chain[depth] = aid;
                depth += 1;
            } else {
                overflow.push(aid);
            }
            cur = self.parent(aid);
        }
        if depth == 0 {
            return Vec::new();
        }
        let mut scope: Vec<(&str, &str)> = Vec::new();
        let mut index: FastHashMap<&str, usize> = FastHashMap::default();
        let mut visit = |aid: NodeId| {
            self.for_each_ns_decl(aid, |p, u| {
                if let Some(&slot) = index.get(p) {
                    scope[slot].1 = u;
                } else {
                    let slot = scope.len();
                    scope.push((p, u));
                    index.insert(p, slot);
                }
            });
        };
        for &aid in overflow.iter().rev() {
            visit(aid);
        }
        for i in (0..depth).rev() {
            visit(chain[i]);
        }
        if self.has_own_ns_decls(id) {
            let mut own: FastHashSet<&str> = FastHashSet::default();
            self.for_each_ns_decl(id, |p, _| {
                own.insert(p);
            });
            scope.retain(|(p, _)| !own.contains(p));
        }
        scope
    }

    /// Get the kind of a node.
    pub fn node_kind(&self, id: NodeId) -> Option<&NodeKind<'a>> {
        match &self.storage {
            DocStorage::Compact(t) => t.get_node_kind(self.input, id.0),
            DocStorage::Mutable(nodes) => nodes.get(id.0).map(|n| &n.kind),
        }
    }

    /// Get a mutable reference to a node's kind.
    pub fn node_kind_mut(&mut self, id: NodeId) -> Option<&mut NodeKind<'a>> {
        // Conservatively invalidate: the caller may rename, re-kind, or edit the
        // attributes of the node through this `&mut` (also covers `element_mut`,
        // which delegates here).
        self.invalidate_xpath_caches();
        let nodes = self.ensure_mutable();
        nodes.get_mut(id.0).map(|n| &mut n.kind)
    }

    /// Get the element data for an element node.
    pub fn element(&self, id: NodeId) -> Option<&Element<'a>> {
        match self.node_kind(id) {
            Some(NodeKind::Element(e)) => Some(e),
            _ => None,
        }
    }

    /// Get mutable element data for an element node.
    pub fn element_mut(&mut self, id: NodeId) -> Option<&mut Element<'a>> {
        match self.node_kind_mut(id) {
            Some(NodeKind::Element(e)) => Some(e),
            _ => None,
        }
    }

    /// Get the text content of a text or CDATA node.
    pub fn text_content(&self, id: NodeId) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind == KIND_TEXT || n.kind == KIND_CDATA {
                    Some(t.text_str(n, self.input))
                } else {
                    None
                }
            }
            DocStorage::Mutable(nodes) => match nodes.get(id.0).map(|n| &n.kind) {
                Some(NodeKind::Text(t)) => Some(t),
                Some(NodeKind::CData(t)) => Some(t),
                _ => None,
            },
        }
    }

    /// Get the text of an element's first Text or CDATA child, zero-copy.
    ///
    /// This is the common operation of reading the text inside an element like
    /// `<Name>value</Name>`. Unlike [`text_content_deep`](Self::text_content_deep)
    /// this does **not** allocate — it returns a borrowed `&str` from the
    /// original parsed input.
    ///
    /// Returns `None` if the node has no text/CDATA children.
    ///
    /// # Example
    ///
    /// ```
    /// let doc = uppsala::parse("<name>hello</name>").unwrap();
    /// let root = doc.document_element().unwrap();
    /// assert_eq!(doc.element_text(root), Some("hello"));
    /// ```
    pub fn element_text(&self, id: NodeId) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let mut child = t.nodes.get(id.0)?.first_child;
                while child != IDX_NONE {
                    let n = t.nodes[child as usize];
                    if n.kind == KIND_TEXT || n.kind == KIND_CDATA {
                        return Some(t.text_str(n, self.input));
                    }
                    child = n.next_sibling;
                }
                None
            }
            DocStorage::Mutable(nodes) => {
                let mut child = nodes.get(id.0).and_then(|n| n.first_child.to_option());
                while let Some(cid) = child {
                    match nodes.get(cid.0).map(|n| &n.kind) {
                        Some(NodeKind::Text(t)) => return Some(t),
                        Some(NodeKind::CData(t)) => return Some(t),
                        _ => {}
                    }
                    child = nodes.get(cid.0).and_then(|n| n.next_sibling.to_option());
                }
                None
            }
        }
    }

    /// Get an attribute value by local name directly from a node ID.
    ///
    /// This is a convenience shortcut for `doc.element(id)?.get_attribute(name)`.
    ///
    /// # Example
    ///
    /// ```
    /// let doc = uppsala::parse(r#"<item id="42" status="active"/>"#).unwrap();
    /// let root = doc.document_element().unwrap();
    /// assert_eq!(doc.get_attribute(root, "id"), Some("42"));
    /// assert_eq!(doc.get_attribute(root, "missing"), None);
    /// ```
    pub fn get_attribute(&self, id: NodeId, local_name: &str) -> Option<&str> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let n = *t.nodes.get(id.0)?;
                if n.kind != KIND_ELEMENT {
                    return None;
                }
                for &a in t.elem_attrs(n) {
                    if a.local_name_in(self.input, &t.owned_strings, t.edit_str()) == local_name {
                        return Some(a.value_str(self.input, &t.owned_strings, t.edit_str()));
                    }
                }
                None
            }
            DocStorage::Mutable(_) => self.element(id)?.get_attribute(local_name),
        }
    }

    /// Get an attribute value by namespace URI and local name directly from a node ID.
    ///
    /// This is a convenience shortcut for `doc.element(id)?.get_attribute_ns(ns, name)`.
    pub fn get_attribute_ns(
        &self,
        id: NodeId,
        namespace_uri: &str,
        local_name: &str,
    ) -> Option<&str> {
        self.get_attribute_exact(id, Some(namespace_uri), local_name)
    }

    /// Get the parent of a node.
    #[inline]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).and_then(|n| n.parent_opt()),
            DocStorage::Mutable(nodes) => nodes.get(id.0).and_then(|n| n.parent.to_option()),
        }
    }

    /// Get the children of a node.
    pub fn children(&self, id: NodeId) -> Vec<NodeId> {
        let mut result = Vec::new();
        let len = self.node_count();
        let mut current = self.first_child(id);
        let mut steps = 0usize;
        while let Some(child_id) = current {
            if child_id.0 >= len || steps >= len {
                break;
            }
            result.push(child_id);
            current = self.next_sibling(child_id);
            steps += 1;
        }
        result
    }

    /// Count the children of a node in O(children) time without allocating.
    pub fn children_count(&self, id: NodeId) -> usize {
        self.children_iter(id).count()
    }

    /// Return a zero-allocation iterator over the children of a node.
    ///
    /// This is more efficient than [`children()`](Self::children) when you
    /// don't need the results as a `Vec`.
    ///
    /// # Example
    ///
    /// ```
    /// let doc = uppsala::parse("<r><a/><b/><c/></r>").unwrap();
    /// let root = doc.document_element().unwrap();
    /// let names: Vec<&str> = doc.children_iter(root)
    ///     .filter_map(|id| doc.element(id))
    ///     .map(|e| e.name.local_name.as_ref())
    ///     .collect();
    /// assert_eq!(names, vec!["a", "b", "c"]);
    /// ```
    #[inline]
    pub fn children_iter(&self, id: NodeId) -> ChildrenIter<'_, 'a> {
        ChildrenIter {
            doc: self,
            next_back: self.last_child(id),
            next: self.first_child(id),
        }
    }

    /// Get the source line of a node (computed lazily from byte position).
    pub fn node_line(&self, id: NodeId) -> usize {
        let byte_pos = match &self.storage {
            DocStorage::Compact(t) => {
                if !t.has_source_ranges {
                    return 1;
                }
                match t.nodes.get(id.0) {
                    Some(n) => n.byte_pos as usize,
                    None => return 0,
                }
            }
            DocStorage::Mutable(nodes) => match nodes.get(id.0) {
                Some(n) => n.byte_pos,
                None => return 0,
            },
        };
        if self.input.is_empty() || byte_pos == 0 {
            return 1;
        }
        self.input.as_bytes()[..byte_pos]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    }

    /// Get the source column of a node (computed lazily from byte position).
    pub fn node_column(&self, id: NodeId) -> usize {
        let byte_pos = match &self.storage {
            DocStorage::Compact(t) => {
                if !t.has_source_ranges {
                    return 1;
                }
                match t.nodes.get(id.0) {
                    Some(n) => n.byte_pos as usize,
                    None => return 0,
                }
            }
            DocStorage::Mutable(nodes) => match nodes.get(id.0) {
                Some(n) => n.byte_pos,
                None => return 0,
            },
        };
        if self.input.is_empty() || byte_pos == 0 {
            return 1;
        }
        let bytes = &self.input.as_bytes()[..byte_pos];
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(nl_pos) => byte_pos - nl_pos,
            None => byte_pos + 1,
        }
    }

    /// Returns the byte range of a node in the original source text.
    ///
    /// The range spans from the opening `<` of the element (or start of text/comment/PI)
    /// to the closing `>` of the end tag (or `/>` for self-closing elements).
    ///
    /// Returns `None` if the node was programmatically created (not parsed from source)
    /// or if the node ID is invalid.
    ///
    /// # Example
    /// ```
    /// let xml = r#"<root><child>text</child></root>"#;
    /// let doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// let child_id = doc.children(root)[0];
    /// let range = doc.node_range(child_id).unwrap();
    /// assert_eq!(&xml[range], "<child>text</child>");
    /// ```
    pub fn node_range(&self, id: NodeId) -> Option<std::ops::Range<usize>> {
        let (byte_pos, byte_end_pos) = match &self.storage {
            DocStorage::Compact(t) => {
                if !t.has_source_ranges {
                    return None;
                }
                let n = t.nodes.get(id.0)?;
                (n.byte_pos as usize, n.byte_end_pos as usize)
            }
            DocStorage::Mutable(nodes) => {
                let n = nodes.get(id.0)?;
                (n.byte_pos, n.byte_end_pos)
            }
        };
        if byte_end_pos == 0 && id.0 != 0 {
            return None; // Programmatically created node
        }
        Some(byte_pos..byte_end_pos)
    }

    /// Returns the original source text of a node as a string slice.
    ///
    /// This is a convenience method equivalent to `&input[doc.node_range(id)?]`.
    /// Returns the exact text from the original XML input that produced this node.
    ///
    /// Returns `None` if the node was programmatically created or the ID is invalid.
    ///
    /// # Example
    /// ```
    /// let xml = r#"<root><item id="1">hello</item></root>"#;
    /// let doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// let item = doc.children(root)[0];
    /// assert_eq!(doc.node_source(item).unwrap(), r#"<item id="1">hello</item>"#);
    /// ```
    pub fn node_source(&self, id: NodeId) -> Option<&'a str> {
        let range = self.node_range(id)?;
        if range.end > self.input.len() {
            return None;
        }
        Some(&self.input[range])
    }

    /// Returns the original input text that was parsed to create this document.
    ///
    /// Returns an empty string for programmatically constructed documents.
    pub fn input_text(&self) -> &'a str {
        self.input
    }

    /// Get all descendant element nodes matching a local name.
    pub fn get_elements_by_tag_name(&self, local_name: &str) -> Vec<NodeId> {
        let mut results = Vec::new();
        match &self.storage {
            DocStorage::Compact(t) => {
                self.collect_elements_by_tag_name_compact(t, self.root.0, local_name, &mut results);
            }
            DocStorage::Mutable(_) => {
                self.collect_elements_by_tag_name(self.root, local_name, &mut results);
            }
        }
        results
    }

    fn collect_elements_by_tag_name_compact(
        &self,
        t: &CompactTree<'a>,
        idx: usize,
        local_name: &str,
        results: &mut Vec<NodeId>,
    ) {
        let n = t.nodes[idx];
        if n.kind == KIND_ELEMENT && t.elem_local_name(n, self.input) == local_name {
            results.push(NodeId(idx));
        }
        let mut child = n.first_child;
        while child != IDX_NONE {
            self.collect_elements_by_tag_name_compact(t, child as usize, local_name, results);
            child = t.nodes[child as usize].next_sibling;
        }
    }

    fn collect_elements_by_tag_name(
        &self,
        id: NodeId,
        local_name: &str,
        results: &mut Vec<NodeId>,
    ) {
        if let Some(NodeKind::Element(e)) = self.node_kind(id) {
            if *e.name.local_name == *local_name {
                results.push(id);
            }
        }
        for child in self.children_iter(id) {
            self.collect_elements_by_tag_name(child, local_name, results);
        }
    }

    /// Get all descendant element nodes matching a namespace URI and local name.
    pub fn get_elements_by_tag_name_ns(
        &self,
        namespace_uri: &str,
        local_name: &str,
    ) -> Vec<NodeId> {
        let mut results = Vec::new();
        match &self.storage {
            DocStorage::Compact(t) => {
                if let Some(ns_id) = t.find_namespace_id(namespace_uri) {
                    self.collect_elements_by_tag_name_ns_compact(
                        t,
                        self.root.0,
                        ns_id,
                        local_name,
                        &mut results,
                    );
                }
            }
            DocStorage::Mutable(_) => {
                self.collect_elements_by_tag_name_ns(
                    self.root,
                    namespace_uri,
                    local_name,
                    &mut results,
                );
            }
        }
        results
    }

    fn collect_elements_by_tag_name_ns_compact(
        &self,
        t: &CompactTree<'a>,
        idx: usize,
        ns_id: u16,
        local_name: &str,
        results: &mut Vec<NodeId>,
    ) {
        let n = t.nodes[idx];
        if n.kind == KIND_ELEMENT
            && n.ns_id == ns_id
            && t.elem_local_name(n, self.input) == local_name
        {
            results.push(NodeId(idx));
        }
        let mut child = n.first_child;
        while child != IDX_NONE {
            self.collect_elements_by_tag_name_ns_compact(
                t,
                child as usize,
                ns_id,
                local_name,
                results,
            );
            child = t.nodes[child as usize].next_sibling;
        }
    }

    fn collect_elements_by_tag_name_ns(
        &self,
        id: NodeId,
        namespace_uri: &str,
        local_name: &str,
        results: &mut Vec<NodeId>,
    ) {
        if let Some(NodeKind::Element(e)) = self.node_kind(id) {
            if *e.name.local_name == *local_name
                && e.name.namespace_uri.as_deref() == Some(namespace_uri)
            {
                results.push(id);
            }
        }
        for child in self.children_iter(id) {
            self.collect_elements_by_tag_name_ns(child, namespace_uri, local_name, results);
        }
    }

    /// Find the first direct child element matching a namespace URI and local name.
    ///
    /// Unlike [`get_elements_by_tag_name_ns`](Self::get_elements_by_tag_name_ns)
    /// which searches all descendants, this only looks at immediate children.
    ///
    /// # Example
    ///
    /// ```
    /// let xml = r#"<r xmlns:a="urn:a"><a:x/><a:y/><a:x/></r>"#;
    /// let doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// let x = doc.first_child_element_by_name_ns(root, "urn:a", "x");
    /// assert!(x.is_some());
    /// let elem = doc.element(x.unwrap()).unwrap();
    /// assert_eq!(elem.name.local_name.as_ref(), "x");
    /// ```
    pub fn first_child_element_by_name_ns(
        &self,
        parent: NodeId,
        namespace_uri: &str,
        local_name: &str,
    ) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => {
                let ns_id = t.find_namespace_id(namespace_uri)?;
                let mut child = t.nodes.get(parent.0)?.first_child;
                while child != IDX_NONE {
                    let n = t.nodes[child as usize];
                    if n.kind == KIND_ELEMENT
                        && n.ns_id == ns_id
                        && t.elem_local_name(n, self.input) == local_name
                    {
                        return Some(NodeId(child as usize));
                    }
                    child = n.next_sibling;
                }
                None
            }
            DocStorage::Mutable(nodes) => {
                let mut child = nodes.get(parent.0).and_then(|n| n.first_child.to_option());
                while let Some(cid) = child {
                    if let Some(elem) = self.element(cid) {
                        if elem.matches_name_ns(namespace_uri, local_name) {
                            return Some(cid);
                        }
                    }
                    child = nodes.get(cid.0).and_then(|n| n.next_sibling.to_option());
                }
                None
            }
        }
    }

    /// Find all direct child elements matching a namespace URI and local name.
    ///
    /// Unlike [`get_elements_by_tag_name_ns`](Self::get_elements_by_tag_name_ns)
    /// which searches all descendants, this only looks at immediate children.
    ///
    /// # Example
    ///
    /// ```
    /// let xml = r#"<r xmlns:a="urn:a"><a:x/><a:y/><a:x/></r>"#;
    /// let doc = uppsala::parse(xml).unwrap();
    /// let root = doc.document_element().unwrap();
    /// let xs = doc.child_elements_by_name_ns(root, "urn:a", "x");
    /// assert_eq!(xs.len(), 2);
    /// ```
    pub fn child_elements_by_name_ns(
        &self,
        parent: NodeId,
        namespace_uri: &str,
        local_name: &str,
    ) -> Vec<NodeId> {
        let mut result = Vec::new();
        match &self.storage {
            DocStorage::Compact(t) => {
                let Some(ns_id) = t.find_namespace_id(namespace_uri) else {
                    return result;
                };
                let Some(p) = t.nodes.get(parent.0) else {
                    return result;
                };
                let mut child = p.first_child;
                while child != IDX_NONE {
                    let n = t.nodes[child as usize];
                    if n.kind == KIND_ELEMENT
                        && n.ns_id == ns_id
                        && t.elem_local_name(n, self.input) == local_name
                    {
                        result.push(NodeId(child as usize));
                    }
                    child = n.next_sibling;
                }
            }
            DocStorage::Mutable(nodes) => {
                let mut child = nodes.get(parent.0).and_then(|n| n.first_child.to_option());
                while let Some(cid) = child {
                    if let Some(elem) = self.element(cid) {
                        if elem.matches_name_ns(namespace_uri, local_name) {
                            result.push(cid);
                        }
                    }
                    child = nodes.get(cid.0).and_then(|n| n.next_sibling.to_option());
                }
            }
        }
        result
    }

    /// Collect all text content of this node and its descendants (depth-first).
    pub fn text_content_deep(&self, id: NodeId) -> String {
        let mut buf = String::new();
        for node in self.subtree_iter(id) {
            if let Some(text) = self.text_content(node) {
                buf.push_str(text);
            }
        }
        buf
    }

    /// Preorder including the root. Parent links let us visit arbitrarily
    /// deep subtrees without recursion or a stack of pending siblings.
    pub(crate) fn subtree_iter(&self, root: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(root), move |&node| {
            if let Some(child) = self.first_child(node) {
                return Some(child);
            }
            let mut current = node;
            while current != root {
                if let Some(sibling) = self.next_sibling(current) {
                    return Some(sibling);
                }
                current = self.parent(current)?;
            }
            None
        })
    }

    // ─── Tree mutation ───

    /// Append a child node to a parent. Detaches the child from any previous parent.
    ///
    /// The document root and virtual XPath attribute nodes are not part of the
    /// sibling-linked tree and cannot be appended; such calls are a no-op (as
    /// are self/ancestor cycles and invalid ids).
    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if !self.can_reparent(parent, child) {
            return;
        }
        // Detach from old parent first
        self.detach(child);
        self.append_child_unchecked(parent, child);
    }

    /// Append a freshly-allocated child node to a parent without detaching.
    /// The child must have no parent, no siblings. Used during parsing for speed.
    #[inline]
    pub(crate) fn append_child_unchecked(&mut self, parent: NodeId, child: NodeId) {
        self.invalidate_xpath_caches();
        debug_assert!(self.valid_node_id(parent));
        debug_assert!(self.valid_node_id(child));
        debug_assert!(!self.is_ancestor_of(child, parent));
        let nodes = self.ensure_mutable();
        let child_opt = OptNodeId::some(child);
        // Set new parent
        nodes[child.0].parent = OptNodeId::some(parent);
        // Link into parent's child list
        let last = nodes[parent.0].last_child;
        if !last.is_none() {
            // Append after last child
            nodes[last.0 as usize].next_sibling = child_opt;
            nodes[child.0].prev_sibling = last;
            nodes[parent.0].last_child = child_opt;
        } else {
            // First child
            nodes[parent.0].first_child = child_opt;
            nodes[parent.0].last_child = child_opt;
        }
    }

    /// Insert a child before a reference node. Both must share the same parent.
    pub fn insert_before(&mut self, parent: NodeId, new_child: NodeId, reference: NodeId) {
        if new_child == reference
            || !self.can_reparent(parent, new_child)
            || self.parent(reference) != Some(parent)
            // A virtual attribute node passes the parent check (its `parent`
            // is the owner element) but is not in the child list; splicing
            // around its empty sibling links would corrupt the real children.
            || !self.is_linkable_node(reference)
        {
            return;
        }
        self.invalidate_xpath_caches();
        self.detach(new_child);
        let nodes = self.ensure_mutable();
        let new_opt = OptNodeId::some(new_child);
        if let Some(node) = nodes.get_mut(new_child.0) {
            node.parent = OptNodeId::some(parent);
        }
        let prev = nodes
            .get(reference.0)
            .map_or(OptNodeId::NONE, |n| n.prev_sibling);
        // Link new_child before reference
        if let Some(nc) = nodes.get_mut(new_child.0) {
            nc.prev_sibling = prev;
            nc.next_sibling = OptNodeId::some(reference);
        }
        if let Some(r) = nodes.get_mut(reference.0) {
            r.prev_sibling = new_opt;
        }
        if let Some(prev_id) = prev.to_option() {
            if let Some(p) = nodes.get_mut(prev_id.0) {
                p.next_sibling = new_opt;
            }
        } else {
            // new_child is now the first child
            if let Some(p) = nodes.get_mut(parent.0) {
                p.first_child = new_opt;
            }
        }
    }

    /// Insert a child after a reference node.
    pub fn insert_after(&mut self, parent: NodeId, new_child: NodeId, reference: NodeId) {
        if new_child == reference
            || !self.can_reparent(parent, new_child)
            || self.parent(reference) != Some(parent)
            // See insert_before: an attribute node is not a real child.
            || !self.is_linkable_node(reference)
        {
            return;
        }
        self.invalidate_xpath_caches();
        self.detach(new_child);
        let nodes = self.ensure_mutable();
        let new_opt = OptNodeId::some(new_child);
        if let Some(node) = nodes.get_mut(new_child.0) {
            node.parent = OptNodeId::some(parent);
        }
        let next = nodes
            .get(reference.0)
            .map_or(OptNodeId::NONE, |n| n.next_sibling);
        if let Some(nc) = nodes.get_mut(new_child.0) {
            nc.prev_sibling = OptNodeId::some(reference);
            nc.next_sibling = next;
        }
        if let Some(r) = nodes.get_mut(reference.0) {
            r.next_sibling = new_opt;
        }
        if let Some(next_id) = next.to_option() {
            if let Some(n) = nodes.get_mut(next_id.0) {
                n.prev_sibling = new_opt;
            }
        } else {
            // new_child is now the last child
            if let Some(p) = nodes.get_mut(parent.0) {
                p.last_child = new_opt;
            }
        }
    }

    /// Remove a child from its parent. The node remains in the arena but is detached.
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) {
        if self.parent(child) != Some(parent) {
            return;
        }
        self.detach(child);
    }

    /// Replace an old child with a new child under the given parent.
    pub fn replace_child(&mut self, parent: NodeId, new_child: NodeId, old_child: NodeId) {
        if new_child == old_child
            || !self.can_reparent(parent, new_child)
            || self.parent(old_child) != Some(parent)
            // See insert_before: an attribute node is not a real child, so it
            // cannot be replaced; splicing `new_child` in via its empty
            // sibling links would make it the parent's sole child.
            || !self.is_linkable_node(old_child)
        {
            return;
        }
        self.invalidate_xpath_caches();
        self.detach(new_child);
        let nodes = self.ensure_mutable();
        let new_opt = OptNodeId::some(new_child);
        let prev = nodes
            .get(old_child.0)
            .map_or(OptNodeId::NONE, |n| n.prev_sibling);
        let next = nodes
            .get(old_child.0)
            .map_or(OptNodeId::NONE, |n| n.next_sibling);
        // Set new_child links
        if let Some(nc) = nodes.get_mut(new_child.0) {
            nc.parent = OptNodeId::some(parent);
            nc.prev_sibling = prev;
            nc.next_sibling = next;
        }
        // Update neighbors
        if let Some(prev_id) = prev.to_option() {
            if let Some(p) = nodes.get_mut(prev_id.0) {
                p.next_sibling = new_opt;
            }
        } else if let Some(p) = nodes.get_mut(parent.0) {
            p.first_child = new_opt;
        }
        if let Some(next_id) = next.to_option() {
            if let Some(n) = nodes.get_mut(next_id.0) {
                n.prev_sibling = new_opt;
            }
        } else if let Some(p) = nodes.get_mut(parent.0) {
            p.last_child = new_opt;
        }
        // Detach old_child
        if let Some(oc) = nodes.get_mut(old_child.0) {
            oc.parent = OptNodeId::NONE;
            oc.prev_sibling = OptNodeId::NONE;
            oc.next_sibling = OptNodeId::NONE;
        }
    }

    /// Detach a node from its parent, removing it from the tree.
    ///
    /// The node remains in the arena and can be re-attached elsewhere with
    /// [`append_child`](Self::append_child), [`insert_before`](Self::insert_before),
    /// or [`insert_after`](Self::insert_after).
    ///
    /// Virtual XPath attribute nodes are not part of the sibling-linked tree;
    /// detaching one is a no-op (remove the attribute from its owner element
    /// instead).
    pub fn detach(&mut self, id: NodeId) {
        // A virtual attribute node has `parent = Some(owner)` but sits in no
        // child list; the unlink logic below would interpret its empty sibling
        // links as "only child" and wipe the owner's real child list. There is
        // nothing to detach for such nodes (see `is_linkable_node`).
        if !self.is_linkable_node(id) {
            return;
        }
        if self.parent(id).is_none() {
            return;
        }
        // Only an attached node changes the tree shape; a parentless node is
        // a no-op and leaves the caches valid.
        self.invalidate_xpath_caches();
        let nodes = self.ensure_mutable();
        let (parent_id, prev, next) = match nodes.get(id.0) {
            Some(n) => (n.parent.to_option(), n.prev_sibling, n.next_sibling),
            None => return,
        };
        if let Some(parent_id) = parent_id {
            // Update prev sibling or parent's first_child
            if let Some(prev_id) = prev.to_option() {
                if let Some(p) = nodes.get_mut(prev_id.0) {
                    p.next_sibling = next;
                }
            } else if let Some(p) = nodes.get_mut(parent_id.0) {
                p.first_child = next;
            }
            // Update next sibling or parent's last_child
            if let Some(next_id) = next.to_option() {
                if let Some(n) = nodes.get_mut(next_id.0) {
                    n.prev_sibling = prev;
                }
            } else if let Some(p) = nodes.get_mut(parent_id.0) {
                p.last_child = prev;
            }
            // Clear the detached node's links
            if let Some(node) = nodes.get_mut(id.0) {
                node.parent = OptNodeId::NONE;
                node.prev_sibling = OptNodeId::NONE;
                node.next_sibling = OptNodeId::NONE;
            }
        }
    }

    /// Deep-copy a node and its entire subtree from another document into this
    /// one, returning the new (detached) root node id.
    ///
    /// `NodeId`s are scoped to a single document's arena, so an element cannot be
    /// reparented across documents directly; moving a subtree between documents
    /// requires cloning it. This is the native equivalent of the per-node Python
    /// clone the etree layer used to do for cross-tree `append`/`deepcopy`, which
    /// dominated pyFF's aggregation step (see pyFF/performance.md): it recreates
    /// the whole subtree in one native pass instead of one FFI call per node.
    ///
    /// All copied strings (names, namespace declarations, attribute values, text)
    /// are taken by value as owned data, so the result is independent of `src`'s
    /// lifetime. The element's own namespace declarations are copied; namespaces
    /// inherited from ancestors *outside* the subtree are the caller's
    /// responsibility (mirroring the previous behaviour). Document and virtual
    /// attribute nodes cannot be imported and yield `None`.
    pub fn import_subtree<'b>(&mut self, src: &Document<'b>, src_id: NodeId) -> Option<NodeId> {
        // Only invalidate the XPath caches when the import actually mutates this
        // document. A rejected root (invalid `src_id`, or a `Document`/`Attribute`
        // node) returns `None` from `import_node_rec` before creating any node, so
        // a no-op import must not force an unnecessary `prepare_xpath()` rebuild.
        let new_id = self.import_node_rec(src, src_id)?;
        self.invalidate_xpath_caches();
        Some(new_id)
    }

    /// Replace the attached document tree with a deep copy of another document.
    ///
    /// The destination arena is kept alive. When both documents have a document
    /// element, the existing document element's [`NodeId`] is reused and its
    /// payload and children are replaced. This keeps root-level live views
    /// attached to the replacement tree. Other previously attached nodes are
    /// detached, not overwritten, so their ids cannot alias replacement nodes.
    ///
    /// XML declaration and DOCTYPE metadata are copied from `src`. Imported
    /// nodes contain owned strings and have no source byte ranges because those
    /// ranges belong to `src`'s input buffer.
    pub fn replace_tree_from<'b>(&mut self, src: &Document<'b>) {
        // Import first so the attached tree remains unchanged if a future
        // fallible import path is introduced. Document children can never be
        // virtual attribute nodes, so every valid child is importable.
        let mut replacements: Vec<NodeId> = src
            .children_iter(src.root())
            .filter_map(|child| self.import_subtree(src, child))
            .collect();

        // Preserve the existing document element id so bindings with a live
        // root proxy continue to observe the replacement. Descendant handles
        // are detached because matching arbitrary old and new subtrees by
        // position would make stale ids silently identify unrelated nodes.
        if let (Some(old_root), Some((new_root_index, new_root))) = (
            self.document_element(),
            replacements
                .iter()
                .copied()
                .enumerate()
                .find(|(_, id)| matches!(self.node_kind(*id), Some(NodeKind::Element(_)))),
        ) {
            let new_element = self
                .element(new_root)
                .expect("replacement document element must be an element")
                .clone();
            for child in self.children(old_root) {
                self.detach(child);
            }
            for child in self.children(new_root) {
                self.append_child(old_root, child);
            }
            *self
                .node_kind_mut(old_root)
                .expect("existing document element id must remain valid") =
                NodeKind::Element(new_element);
            // The imported payload does not refer to the destination's source
            // text; ensure source APIs report it as programmatically replaced.
            let nodes = self.ensure_mutable();
            nodes[old_root.0].byte_pos = 0;
            nodes[old_root.0].byte_end_pos = 0;
            replacements[new_root_index] = old_root;
        }

        for child in self.children(self.root) {
            self.detach(child);
        }
        for child in replacements {
            self.append_child(self.root, child);
        }

        self.xml_declaration = src
            .xml_declaration
            .as_ref()
            .cloned()
            .map(XmlDeclaration::into_static);
        self.doctype = src
            .doctype
            .as_ref()
            .map(|doctype| Cow::Owned(doctype.to_string()));
    }

    /// Recursive worker for [`import_subtree`](Self::import_subtree). Creates the
    /// node for `src_id` in this document, then imports each child and appends it.
    fn import_node_rec<'b>(&mut self, src: &Document<'b>, src_id: NodeId) -> Option<NodeId> {
        let new_id = match src.node_kind(src_id)? {
            NodeKind::Element(e) => {
                let new_id = self.create_element(own_qname(&e.name));
                // Copy attributes and the element's own namespace declarations.
                // Building owned (`'static`) data that coerces into this
                // document's lifetime `'a`.
                let attributes: Vec<Attribute<'a>> = e
                    .attributes
                    .iter()
                    .map(|a| Attribute {
                        name: own_qname(&a.name),
                        value: Cow::Owned(a.value.to_string()),
                    })
                    .collect();
                let ns_decls: Vec<(Cow<'a, str>, Cow<'a, str>)> = e
                    .namespace_declarations
                    .iter()
                    .map(|(p, u)| (Cow::Owned(p.to_string()), Cow::Owned(u.to_string())))
                    .collect();
                // `create_element` always allocates an element node, so this is
                // an invariant rather than a recoverable case: a non-element here
                // would mean a silently partially-copied subtree. Fail loudly.
                let el = self
                    .element_mut(new_id)
                    .expect("create_element must allocate an element node");
                el.attributes = attributes;
                el.namespace_declarations = ns_decls;
                new_id
            }
            NodeKind::Text(t) => self.create_text(Cow::Owned(t.to_string())),
            NodeKind::CData(t) => self.create_cdata(Cow::Owned(t.to_string())),
            NodeKind::Comment(t) => self.create_comment(Cow::Owned(t.to_string())),
            NodeKind::ProcessingInstruction(pi) => self.create_processing_instruction(
                Cow::Owned(pi.target.to_string()),
                pi.data.as_ref().map(|d| Cow::Owned(d.to_string())),
            ),
            // The document root and virtual XPath attribute nodes are not part of
            // a movable subtree.
            NodeKind::Document | NodeKind::Attribute(_, _) => return None,
        };
        // Import children in order. `children_iter` walks `src`'s sibling links
        // without allocating a `Vec` per recursion level; iterating `src` while
        // mutating `self` is sound because they are distinct arenas (the iterator
        // borrows `src`, never `self`).
        for child in src.children_iter(src_id) {
            if let Some(child_new) = self.import_node_rec(src, child) {
                self.append_child_unchecked(new_id, child_new);
            }
        }
        Some(new_id)
    }

    fn valid_node_id(&self, id: NodeId) -> bool {
        id.0 < self.node_count()
    }

    /// True when `id` denotes a valid container node (`Document` or `Element`)
    /// that can accept imported child subtrees.
    #[inline]
    fn is_valid_parent_node(&self, id: NodeId) -> bool {
        matches!(self.node_kind_tag(id), Some(KIND_DOCUMENT | KIND_ELEMENT))
    }

    /// True when `id` denotes a node that participates in the sibling-linked
    /// tree. The document root and virtual XPath attribute nodes do not: an
    /// attribute node carries `parent = Some(owner_element)` but is never in
    /// the owner's child list, so child-list surgery that trusts its (empty)
    /// sibling links would wipe the owner's real `first_child`/`last_child`.
    /// Every mutator that unlinks or splices around a node checks this first.
    fn is_linkable_node(&self, id: NodeId) -> bool {
        match &self.storage {
            DocStorage::Compact(t) => match t.nodes.get(id.0) {
                None => false,
                Some(n) => n.kind != KIND_DOCUMENT && n.kind != KIND_ATTRIBUTE,
            },
            DocStorage::Mutable(_) => !matches!(
                self.node_kind(id),
                None | Some(NodeKind::Document) | Some(NodeKind::Attribute(_, _))
            ),
        }
    }

    fn can_reparent(&self, parent: NodeId, child: NodeId) -> bool {
        self.valid_node_id(parent)
            && self.valid_node_id(child)
            && parent != child
            && self.is_linkable_node(child)
            && !self.is_ancestor_of(child, parent)
    }

    fn is_ancestor_of(&self, maybe_ancestor: NodeId, node: NodeId) -> bool {
        let len = self.node_count();
        let mut current = Some(node);
        let mut steps = 0usize;
        while let Some(id) = current {
            if id == maybe_ancestor {
                return true;
            }
            if steps >= len {
                return true;
            }
            current = self.parent(id);
            steps += 1;
        }
        false
    }

    // ─── Navigation helpers ───

    /// Get the first child of a node.
    #[inline]
    pub fn first_child(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).and_then(|n| n.first_child_opt()),
            DocStorage::Mutable(nodes) => nodes.get(id.0).and_then(|n| n.first_child.to_option()),
        }
    }

    /// Get the last child of a node.
    #[inline]
    pub fn last_child(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).and_then(|n| n.last_child_opt()),
            DocStorage::Mutable(nodes) => nodes.get(id.0).and_then(|n| n.last_child.to_option()),
        }
    }

    /// Get the next sibling of a node.
    #[inline]
    pub fn next_sibling(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).and_then(|n| n.next_sibling_opt()),
            DocStorage::Mutable(nodes) => nodes.get(id.0).and_then(|n| n.next_sibling.to_option()),
        }
    }

    /// Get the previous sibling of a node.
    #[inline]
    pub fn previous_sibling(&self, id: NodeId) -> Option<NodeId> {
        match &self.storage {
            DocStorage::Compact(t) => t.nodes.get(id.0).and_then(|n| n.prev_sibling_opt()),
            DocStorage::Mutable(nodes) => nodes.get(id.0).and_then(|n| n.prev_sibling.to_option()),
        }
    }

    /// Return all ancestor node ids from the node up to (but not including) the root.
    pub fn ancestors(&self, id: NodeId) -> Vec<NodeId> {
        let mut result = Vec::new();
        let mut current = self.parent(id);
        while let Some(pid) = current {
            result.push(pid);
            current = self.parent(pid);
        }
        result
    }

    /// Depth-first pre-order traversal of descendants (not including the node itself).
    pub fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        self.subtree_iter(id).skip(1).collect()
    }

    // ─── Serialization ───

    /// Serialize the document back to an XML string (compact, no indentation).
    pub fn to_xml(&self) -> String {
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable {
                let mut buf = Vec::with_capacity(self.serialized_size_hint(self.root));
                self.write_document_to_bytes_compact(t, &XmlWriteOptions::default(), &mut buf);
                // SAFETY: all written literals and slices are valid UTF-8.
                return unsafe { String::from_utf8_unchecked(buf) };
            }
        }
        let mut output = String::with_capacity(self.serialized_size_hint(self.root));
        // write_document_to cannot fail when writing to String
        self.write_document_to(&mut output, &XmlWriteOptions::default())
            .unwrap();
        output
    }

    /// Serialize the document with formatting options.
    pub fn to_xml_with_options(&self, opts: &XmlWriteOptions) -> String {
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable {
                let mut buf = Vec::with_capacity(self.serialized_size_hint(self.root));
                self.write_document_to_bytes_compact(t, opts, &mut buf);
                // SAFETY: all written literals and slices are valid UTF-8.
                return unsafe { String::from_utf8_unchecked(buf) };
            }
        }
        let mut output = String::with_capacity(self.serialized_size_hint(self.root));
        self.write_document_to(&mut output, opts).unwrap();
        output
    }

    /// Initial buffer capacity for serializing `id`: the length of its source
    /// range when it was parsed (serialized output is usually within a few
    /// percent of the input), or zero for a built node or for any node of a
    /// document that has been mutated since parsing (`source_hint_valid`).
    /// Only a hint: `String` grows as usual if the output is longer.
    /// Reserving up front avoids the doubling reallocations (and the page
    /// faults of each fresh larger block) that otherwise dominate the
    /// whole-document path on multi-megabyte inputs; declining to reserve
    /// after a mutation costs only those reallocations, never correctness.
    fn serialized_size_hint(&self, id: NodeId) -> usize {
        if !self.source_hint_valid {
            if id == self.root {
                if let DocStorage::Compact(t) = &self.storage {
                    return t
                        .owned_strings
                        .len()
                        .saturating_add(t.nodes.len().saturating_mul(64));
                }
            }
            return 0;
        }
        if id == self.root {
            return self.input.len();
        }
        self.node_range(id).map(|r| r.len()).unwrap_or(0)
    }

    /// Serialize a single node (and its subtree) to an XML string.
    ///
    /// Useful for extracting XML fragments without the XML declaration or DOCTYPE.
    pub fn node_to_xml(&self, id: NodeId) -> String {
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable && id.0 < t.nodes.len() {
                let mut buf = Vec::with_capacity(self.serialized_size_hint(id));
                self.write_compact_node_to_bytes(
                    t,
                    id.0 as u32,
                    &mut buf,
                    &XmlWriteOptions::default(),
                    0,
                    false,
                    &[],
                    false,
                );
                // SAFETY: all written literals and slices are valid UTF-8.
                return unsafe { String::from_utf8_unchecked(buf) };
            }
        }
        let mut output = String::with_capacity(self.serialized_size_hint(id));
        let binds = self.ancestor_ns_bindings(id);
        let scope = NsScope {
            parent: None,
            local: &binds,
        };
        self.write_node_to(
            id,
            &mut output,
            &XmlWriteOptions::default(),
            0,
            false,
            &scope,
            &[],
            false,
        )
        .unwrap();
        output
    }

    /// Serialize a single node (and its subtree) with formatting options.
    pub fn node_to_xml_with_options(&self, id: NodeId, opts: &XmlWriteOptions) -> String {
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable && id.0 < t.nodes.len() {
                let mut buf = Vec::with_capacity(self.serialized_size_hint(id));
                self.write_compact_node_to_bytes(
                    t,
                    id.0 as u32,
                    &mut buf,
                    opts,
                    0,
                    false,
                    &[],
                    false,
                );
                // SAFETY: all written literals and slices are valid UTF-8.
                return unsafe { String::from_utf8_unchecked(buf) };
            }
        }
        let mut output = String::with_capacity(self.serialized_size_hint(id));
        self.write_node_to_with_options(id, &mut output, opts)
            .unwrap();
        output
    }

    /// Serialize a single node standalone (injecting ancestor-inherited
    /// namespace declarations directly into the root start tag) into `out`.
    /// When `ascii_charrefs` is `true`, non-ASCII characters in text and
    /// attribute values become decimal character references (`&#NNN;`).
    /// Names, comments, CDATA and processing instructions retain UTF-8.
    ///
    /// Large compact non-indented elements are serialized by up to 4 threads
    /// in waves appended to `out` as they finish, so the memory held besides
    /// `out` stays bounded (at most 16 MiB per extra worker) instead of
    /// growing with the document: a child too large for a worker's buffer is
    /// written straight into `out`.
    pub fn write_node_standalone_bytes(
        &self,
        id: NodeId,
        opts: &XmlWriteOptions,
        ascii_charrefs: bool,
        out: &mut Vec<u8>,
    ) {
        let missing = self.inherited_ns_outermost_first(id);
        let hint = self.serialized_size_hint(id);
        if hint > 0 {
            out.reserve(hint + missing.len() * 48);
        }
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable && id.0 < t.nodes.len() {
                if opts.indent.is_none() && t.namespace_aware {
                    if self.can_parallel_serialize(t, id.0 as u32) {
                        self.write_compact_subtree_bytes_parallel(
                            t,
                            id.0 as u32,
                            out,
                            opts,
                            &missing,
                            ascii_charrefs,
                            PARALLEL_BYTES_WAVE_TARGET,
                            serialize_worker_threads(),
                        );
                    } else {
                        self.write_compact_subtree_bytes_fast(
                            t,
                            id.0 as u32,
                            out,
                            opts,
                            &missing,
                            ascii_charrefs,
                        );
                    }
                } else {
                    self.write_compact_node_to_bytes(
                        t,
                        id.0 as u32,
                        out,
                        opts,
                        0,
                        false,
                        &missing,
                        ascii_charrefs,
                    );
                }
                return;
            }
        }
        self.write_fragment(
            id,
            &mut IoWriteAdapter { inner: out },
            opts,
            &missing,
            ascii_charrefs,
        )
        .expect("writing to a Vec is infallible");
    }

    /// Stream standalone node serialization directly into any `std::io::Write`
    /// sink without buffering the entire document. As in
    /// [`Self::write_node_standalone_bytes`], `ascii_charrefs` applies only
    /// to text and attribute values.
    ///
    /// For large compact non-indented elements on multi-core hosts, child
    /// subtrees are serialized in byte-bounded parallel waves and oversized
    /// children are streamed directly in document order. Single-core hosts,
    /// document nodes, indented output, and mutable/non-compact-serializable
    /// trees stream in chunks with a 64 KiB flush threshold. An individual
    /// write can exceed the threshold by one escaped slice and markup.
    pub fn write_node_standalone_to_writer<W: std::io::Write + ?Sized>(
        &self,
        id: NodeId,
        opts: &XmlWriteOptions,
        ascii_charrefs: bool,
        mut writer: &mut W,
    ) -> std::io::Result<()> {
        let missing = self.inherited_ns_outermost_first(id);
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable
                && id.0 < t.nodes.len()
                && opts.indent.is_none()
                && t.namespace_aware
            {
                if self.can_parallel_serialize(t, id.0 as u32) {
                    return self.write_compact_subtree_parallel_to_writer(
                        t,
                        id.0 as u32,
                        opts,
                        &missing,
                        ascii_charrefs,
                        &mut writer,
                        serialize_worker_threads(),
                    );
                }
                return self.write_compact_subtree_streamed_to_writer(
                    t,
                    id.0 as u32,
                    opts,
                    &missing,
                    ascii_charrefs,
                    &mut writer,
                );
            }
        }
        self.write_standalone_fallback(id, opts, ascii_charrefs, &mut writer, &missing)
    }

    fn write_standalone_fallback<W: std::io::Write>(
        &self,
        id: NodeId,
        opts: &XmlWriteOptions,
        ascii_charrefs: bool,
        writer: &mut W,
        missing: &[(&str, &str)],
    ) -> std::io::Result<()> {
        let mut bridge = FmtIoBridge::new(writer);
        let _ = self.write_fragment(id, &mut bridge, opts, missing, ascii_charrefs);
        bridge.finish()
    }

    /// Return `true` if `idx` qualifies for parallel compact serialization
    /// (large compact tree, fast-writable non-empty root element with at least
    /// `PARALLEL_SERIALIZE_MIN_CHILDREN` direct children, and more than 1
    /// available CPU core).
    ///
    /// Parsed subtrees have contiguous ranges. For edited trees, count nodes
    /// via sibling and parent links only until the threshold is reached.
    fn can_parallel_serialize(&self, t: &CompactTree<'a>, idx: u32) -> bool {
        if t.nodes.len() < PARALLEL_SERIALIZE_MIN_NODES {
            return false;
        }
        let n = t.nodes[idx as usize];
        if n.kind != KIND_ELEMENT || n.first_child == IDX_NONE {
            return false;
        }
        let mut seen = 0usize;
        let mut c = n.first_child;
        while c != IDX_NONE && seen < PARALLEL_SERIALIZE_MIN_CHILDREN {
            seen += 1;
            c = t.nodes[c as usize].next_sibling;
        }
        seen >= PARALLEL_SERIALIZE_MIN_CHILDREN
            && subtree_has_min_nodes(t, idx, PARALLEL_SERIALIZE_MIN_NODES)
            && compact_elem_can_fast_write(t, n, self.input)
            && serialize_worker_threads() > 1
    }

    /// Write the opening start tag `<name xmlns... attrs... extra_root_ns...>`
    /// (with trailing `>`) of a fast-writable non-empty compact element.
    fn write_compact_root_open_tag(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        out: &mut Vec<u8>,
    ) {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                if ascii_charrefs {
                    // SAFETY: AVX2 availability verified above.
                    unsafe {
                        self.write_compact_root_open_tag_avx2::<true>(t, idx, extra_root_ns, out);
                    }
                } else {
                    unsafe {
                        self.write_compact_root_open_tag_avx2::<false>(t, idx, extra_root_ns, out);
                    }
                }
                return;
            }
        }
        if ascii_charrefs {
            unsafe {
                self.write_compact_root_open_tag_impl::<true, false>(t, idx, extra_root_ns, out);
            }
        } else {
            unsafe {
                self.write_compact_root_open_tag_impl::<false, false>(t, idx, extra_root_ns, out);
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn write_compact_root_open_tag_avx2<const ASCII: bool>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        extra_root_ns: &[(&str, &str)],
        out: &mut Vec<u8>,
    ) {
        self.write_compact_root_open_tag_impl::<ASCII, true>(t, idx, extra_root_ns, out);
    }

    #[inline(always)]
    unsafe fn write_compact_root_open_tag_impl<const ASCII: bool, const USE_AVX2: bool>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        extra_root_ns: &[(&str, &str)],
        out: &mut Vec<u8>,
    ) {
        let input = self.input;
        let owned = &t.owned_strings;
        let n = *t.nodes.get_unchecked(idx as usize);
        let mut fb = FastBuf::new(out);
        let raw_name = t.elem_raw_name(n, input);
        let rb = raw_name.as_bytes();

        fb.ensure(rb.len() + 2);
        fb.put_byte(b'<');
        fb.put_bytes(rb);

        if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
            for &d in t.elem_ns_decls(idx, n) {
                let pfx = d.prefix_in(input, owned);
                let uri = if d.ns_id == NS_NONE {
                    ""
                } else {
                    t.namespaces[d.ns_id as usize].as_ref()
                };
                if pfx.is_empty() {
                    fb.ensure(8);
                    fb.put_bytes(b" xmlns=\"");
                } else {
                    let pb = pfx.as_bytes();

                    fb.ensure(pb.len() + 9);
                    fb.put_bytes(b" xmlns:");
                    fb.put_bytes(pb);
                    fb.put_bytes(b"=\"");
                }
                fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(uri);
                fb.ensure(1);
                fb.put_byte(b'"');
            }
        }
        for &a in t.elem_attrs(n) {
            let a_raw = a.raw_name_in(input, owned, t.edit_str());
            let ab = a_raw.as_bytes();

            fb.ensure(ab.len() + 3);
            fb.put_byte(b' ');
            fb.put_bytes(ab);
            fb.put_bytes(b"=\"");

            fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(a.value_str(
                input,
                owned,
                t.edit_str(),
            ));
            fb.ensure(1);
            fb.put_byte(b'"');
        }
        for &(pfx, uri) in extra_root_ns {
            if pfx.is_empty() {
                fb.ensure(8);
                fb.put_bytes(b" xmlns=\"");
            } else {
                let pb = pfx.as_bytes();

                fb.ensure(pb.len() + 9);
                fb.put_bytes(b" xmlns:");
                fb.put_bytes(pb);
                fb.put_bytes(b"=\"");
            }
            fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(uri);
            fb.ensure(1);
            fb.put_byte(b'"');
        }
        fb.ensure(1);
        fb.put_byte(b'>');
    }

    /// Write the closing tag `</name>` of a compact element.
    fn write_compact_root_close_tag(&self, t: &CompactTree<'a>, idx: u32, out: &mut Vec<u8>) {
        out.extend_from_slice(b"</");
        out.extend_from_slice(
            t.elem_raw_name(t.nodes[idx as usize], self.input)
                .as_bytes(),
        );
        out.push(b'>');
    }

    /// Start one team per output operation. A worker owns one capped buffer
    /// and receives just the first sibling and count for its part of a wave.
    /// The caller drains replies in sibling order and replays any suffix
    /// that didn't fit. Only the caller ever touches the destination.
    #[allow(clippy::too_many_arguments)]
    fn write_compact_child_waves(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        opts: &XmlWriteOptions,
        ascii_charrefs: bool,
        worker_threads: usize,
        target: usize,
        mut output: CompactOutput<'_>,
    ) -> std::io::Result<()> {
        use std::sync::mpsc::sync_channel;

        let bytes = matches!(output, CompactOutput::Bytes(_));
        let cap = if bytes {
            target.saturating_mul(2)
        } else {
            PARALLEL_WORKER_HARD_CAP
        };
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            // The first byte-output slice goes straight into the destination
            // Vec on the caller thread. Streaming can buffer all slices.
            for _ in usize::from(bytes)..worker_threads {
                let (send, jobs) = sync_channel::<(u32, usize, Vec<u8>)>(1);
                let (reply, results) = sync_channel(1);
                let spawned = spawn_scoped_worker(scope, move || {
                    while let Ok((mut cid, count, mut buf)) = jobs.recv() {
                        buf.clear();
                        let mut done = 0;
                        while done < count {
                            let saved_len = buf.len();
                            if !self.write_compact_subtree_bytes_capped(
                                t,
                                cid,
                                &mut buf,
                                opts,
                                ascii_charrefs,
                                cap,
                            ) {
                                buf.truncate(saved_len);
                                break;
                            }
                            done += 1;
                            cid = t.nodes[cid as usize].next_sibling;
                        }
                        // A sink error may have ended the call mid-wave.
                        if reply.send((buf, done)).is_err() {
                            break;
                        }
                    }
                });
                if spawned.is_err() {
                    // Use the workers already started, or run entirely on
                    // the caller if the OS couldn't start any of them.
                    break;
                }
                workers.push((send, results, Vec::new()));
            }

            let caller = usize::from(bytes || workers.is_empty());
            let lanes = workers.len() + caller;
            let mut batch = PARALLEL_SERIALIZE_MIN_CHILDREN;
            let mut cursor = t.nodes[idx as usize].first_child;
            let mut wave = Vec::new();
            // One chunk buffer for every child the caller streams itself, so
            // small children reach the writer in chunks, not one write each.
            let mut stream_buf: Vec<u8> = Vec::new();
            while cursor != IDX_NONE {
                wave.clear();
                let limit = (lanes * batch).min(PARALLEL_MAX_WAVE_CHILDREN);
                while cursor != IDX_NONE && wave.len() < limit {
                    wave.push(cursor);
                    cursor = t.nodes[cursor as usize].next_sibling;
                }
                #[cfg(test)]
                TEST_SERIALIZE_PEAK_WAVE_LEN.with(|c| c.set(c.get().max(wave.len())));
                let chunk_size = wave.len().div_ceil(lanes);
                for (chunk, (send, _, buf)) in
                    wave.chunks(chunk_size).skip(caller).zip(&mut workers)
                {
                    send.send((chunk[0], chunk.len(), std::mem::take(buf)))
                        .expect("compact serializer worker stopped");
                }

                let mut buffered = 0;
                let mut completed = 0;
                for (i, chunk) in wave.chunks(chunk_size).enumerate() {
                    let mut remaining = chunk;
                    if i >= caller {
                        let (_, results, reusable) = &mut workers[i - caller];
                        let (buf, done) =
                            results.recv().expect("compact serializer worker stopped");
                        debug_assert!(buf.capacity() <= cap);
                        match &mut output {
                            CompactOutput::Bytes(out) => out.extend_from_slice(&buf),
                            CompactOutput::Stream(writer) => {
                                // Replayed children come first in document order.
                                if !stream_buf.is_empty() {
                                    writer.write_all(&stream_buf)?;
                                    stream_buf.clear();
                                }
                                writer.write_all(&buf)?
                            }
                        }
                        buffered += buf.len();
                        completed += done;
                        *reusable = buf;
                        remaining = &chunk[done..];
                    }
                    match &mut output {
                        CompactOutput::Bytes(out) => {
                            let before = out.len();
                            for &cid in remaining {
                                self.write_compact_subtree_bytes_fast(
                                    t,
                                    cid,
                                    out,
                                    opts,
                                    &[],
                                    ascii_charrefs,
                                );
                            }
                            buffered += out.len() - before;
                            completed += remaining.len();
                        }
                        CompactOutput::Stream(writer) => {
                            for &cid in remaining {
                                self.stream_compact_subtree_into(
                                    t,
                                    cid,
                                    opts,
                                    &[],
                                    ascii_charrefs,
                                    &mut stream_buf,
                                    writer,
                                )?;
                            }
                        }
                    }
                }
                batch = match buffered.checked_div(completed) {
                    Some(avg) => (target / avg.max(1)).clamp(1, PARALLEL_MAX_WAVE_CHILDREN),
                    None => (batch / 2).max(1),
                };
            }
            if let CompactOutput::Stream(writer) = &mut output {
                if !stream_buf.is_empty() {
                    writer.write_all(&stream_buf)?;
                }
            }
            // Dropping the senders ends the workers before scope joins them.
            Ok(())
        })
    }

    /// Serialize `idx` in parallel into `out` (byte-identical to serial
    /// `write_compact_subtree_bytes_fast`).
    #[allow(clippy::too_many_arguments)]
    fn write_compact_subtree_bytes_parallel(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        wave_target_bytes: usize,
        worker_threads: usize,
    ) {
        self.write_compact_root_open_tag(t, idx, extra_root_ns, ascii_charrefs, out);
        self.write_compact_child_waves(
            t,
            idx,
            opts,
            ascii_charrefs,
            worker_threads,
            wave_target_bytes,
            CompactOutput::Bytes(out),
        )
        .expect("writing to a Vec is infallible");
        self.write_compact_root_close_tag(t, idx, out);
    }

    /// Stream `idx` in byte-bounded parallel waves directly into `writer`.
    /// Each worker buffer is hard-capped at `PARALLEL_WORKER_HARD_CAP`; any
    /// oversized child or tail of an overflowing slice is streamed in bounded
    /// chunks in exact document order.
    #[allow(clippy::too_many_arguments)]
    fn write_compact_subtree_parallel_to_writer<W: std::io::Write>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        writer: &mut W,
        worker_threads: usize,
    ) -> std::io::Result<()> {
        // Stream the root start tag through the bounded chunk buffer: nothing
        // caps the size of the root's attribute or namespace values.
        let mut tag_buf = Vec::with_capacity(256);
        self.stream_compact_open_tag(t, idx, extra_root_ns, ascii_charrefs, &mut tag_buf, writer)?;
        tag_buf.push(b'>');
        writer.write_all(&tag_buf)?;
        if tag_buf.capacity() > STREAM_CHUNK_FLUSH_BYTES * 4 {
            tag_buf = Vec::new();
        }

        self.write_compact_child_waves(
            t,
            idx,
            opts,
            ascii_charrefs,
            worker_threads,
            PARALLEL_WORKER_TARGET_BYTES,
            CompactOutput::Stream(writer),
        )?;

        tag_buf.clear();
        tag_buf.extend_from_slice(b"</");
        write_raw_chunked(
            &mut tag_buf,
            writer,
            t.elem_raw_name(t.nodes[idx as usize], self.input),
        )?;
        tag_buf.push(b'>');
        writer.write_all(&tag_buf)
    }

    /// Stream the start tag of fast-writable compact element `idx` up to, but
    /// not including, its closing `>` / `/>`: name, stored namespace
    /// declarations, attributes, then `extra_ns` declarations. Names and
    /// values are escaped in `STREAM_MAX_STR_SLICE` pieces and `buf` is
    /// flushed to `writer` whenever it reaches `STREAM_CHUNK_FLUSH_BYTES`, so
    /// memory stays bounded however large an attribute or namespace value is.
    fn stream_compact_open_tag<W: std::io::Write>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        extra_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        buf: &mut Vec<u8>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let input = self.input;
        let owned = &t.owned_strings;
        let n = t.nodes[idx as usize];
        buf.push(b'<');
        write_raw_chunked(buf, writer, t.elem_raw_name(n, input))?;

        if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
            for &d in t.elem_ns_decls(idx, n) {
                let pfx = d.prefix_in(input, owned);
                let uri = if d.ns_id == NS_NONE {
                    ""
                } else {
                    t.namespaces[d.ns_id as usize].as_ref()
                };
                if pfx.is_empty() {
                    buf.extend_from_slice(b" xmlns=\"");
                } else {
                    buf.extend_from_slice(b" xmlns:");
                    write_raw_chunked(buf, writer, pfx)?;
                    buf.extend_from_slice(b"=\"");
                }
                write_escaped_chunked(buf, writer, uri, true, ascii_charrefs)?;
                buf.push(b'"');
                flush_if_full(buf, writer)?;
            }
        }

        for &a in t.elem_attrs(n) {
            buf.push(b' ');
            write_raw_chunked(buf, writer, a.raw_name_in(input, owned, t.edit_str()))?;
            buf.extend_from_slice(b"=\"");
            write_escaped_chunked(
                buf,
                writer,
                a.value_str(input, owned, t.edit_str()),
                true,
                ascii_charrefs,
            )?;
            buf.push(b'"');
            flush_if_full(buf, writer)?;
        }

        for &(pfx, uri) in extra_ns {
            if pfx.is_empty() {
                buf.extend_from_slice(b" xmlns=\"");
            } else {
                buf.extend_from_slice(b" xmlns:");
                write_raw_chunked(buf, writer, pfx)?;
                buf.extend_from_slice(b"=\"");
            }
            write_escaped_chunked(buf, writer, uri, true, ascii_charrefs)?;
            buf.push(b'"');
            flush_if_full(buf, writer)?;
        }
        Ok(())
    }

    /// Bounded-memory iterative compact serializer streaming directly into
    /// `writer`, flushing after a slice or markup reaches the chunk threshold.
    #[allow(clippy::too_many_arguments)]
    fn write_compact_subtree_streamed_to_writer<W: std::io::Write>(
        &self,
        t: &CompactTree<'a>,
        root_idx: u32,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(STREAM_CHUNK_FLUSH_BYTES);
        self.stream_compact_subtree_into(
            t,
            root_idx,
            opts,
            extra_root_ns,
            ascii_charrefs,
            &mut buf,
            writer,
        )?;
        if buf.is_empty() {
            return Ok(());
        }
        writer.write_all(&buf)
    }

    /// Stream `root_idx` through the caller's chunk buffer. Output below the
    /// flush threshold stays in `buf`, so consecutive subtrees share one
    /// buffer and reach `writer` in chunks; the caller writes what is left.
    #[allow(clippy::too_many_arguments)]
    fn stream_compact_subtree_into<W: std::io::Write>(
        &self,
        t: &CompactTree<'a>,
        root_idx: u32,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
        buf: &mut Vec<u8>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let input = self.input;
        let nodes = &t.nodes;
        let expand_empty = opts.expand_empty_elements;
        let mut close_stack: Vec<u32> = Vec::with_capacity(32);
        let mut cur = root_idx;
        let mut is_root = true;

        loop {
            let n = nodes[cur as usize];
            match n.kind {
                KIND_ELEMENT => {
                    if !compact_elem_can_fast_write(t, n, input) {
                        let extra = if is_root { extra_root_ns } else { &[] };
                        is_root = false;
                        if !buf.is_empty() {
                            writer.write_all(buf)?;
                            buf.clear();
                        }
                        let mut bridge = FmtIoBridge::new(writer);
                        let _ = self.write_compact_node_to(
                            t,
                            cur,
                            &mut bridge,
                            opts,
                            0,
                            false,
                            extra,
                            ascii_charrefs,
                        );
                        bridge.finish()?;
                    } else {
                        let raw_name = t.elem_raw_name(n, input);
                        let extra = if is_root { extra_root_ns } else { &[] };
                        is_root = false;
                        self.stream_compact_open_tag(t, cur, extra, ascii_charrefs, buf, writer)?;

                        if n.first_child == IDX_NONE {
                            if expand_empty {
                                buf.extend_from_slice(b"></");
                                write_raw_chunked(buf, writer, raw_name)?;
                                buf.push(b'>');
                            } else {
                                buf.extend_from_slice(b"/>");
                            }
                            flush_if_full(buf, writer)?;
                        } else {
                            buf.push(b'>');
                            flush_if_full(buf, writer)?;
                            close_stack.push(cur);
                            cur = n.first_child;
                            continue;
                        }
                    }
                }
                KIND_TEXT => {
                    is_root = false;
                    write_escaped_chunked(
                        buf,
                        writer,
                        t.text_str(n, input),
                        false,
                        ascii_charrefs,
                    )?;
                }
                KIND_CDATA => {
                    is_root = false;
                    buf.extend_from_slice(b"<![CDATA[");
                    crate::writer::stream_split_cdata_content(t.text_str(n, input), |part| {
                        write_raw_chunked(buf, writer, part)
                    })?;
                    buf.extend_from_slice(b"]]>");
                    flush_if_full(buf, writer)?;
                }
                KIND_COMMENT => {
                    is_root = false;
                    buf.extend_from_slice(b"<!--");
                    crate::writer::stream_sanitize_comment_content(t.text_str(n, input), |part| {
                        write_raw_chunked(buf, writer, part)
                    })?;
                    buf.extend_from_slice(b"-->");
                    flush_if_full(buf, writer)?;
                }
                KIND_PI => {
                    is_root = false;
                    let target = crate::writer::sanitize_pi_target(t.pi_target_str(n, input));
                    buf.extend_from_slice(b"<?");
                    write_raw_chunked(buf, writer, &target)?;
                    if let Some(data) = t.pi_data_str(n, input) {
                        buf.push(b' ');
                        crate::writer::stream_sanitize_pi_data(data, |part| {
                            write_raw_chunked(buf, writer, part)
                        })?;
                    }
                    buf.extend_from_slice(b"?>");
                    flush_if_full(buf, writer)?;
                }
                KIND_DOCUMENT => {
                    is_root = false;
                    if n.first_child != IDX_NONE {
                        close_stack.push(cur);
                        cur = n.first_child;
                        continue;
                    }
                }
                _ => {
                    is_root = false;
                }
            }

            loop {
                if cur == root_idx {
                    return Ok(());
                }
                let next = nodes[cur as usize].next_sibling;
                if next != IDX_NONE {
                    cur = next;
                    break;
                }
                let Some(parent_idx) = close_stack.pop() else {
                    return Ok(());
                };
                let pn = nodes[parent_idx as usize];
                if pn.kind == KIND_ELEMENT {
                    let raw_name = t.elem_raw_name(pn, input);
                    buf.extend_from_slice(b"</");
                    write_raw_chunked(buf, writer, raw_name)?;
                    buf.push(b'>');
                    flush_if_full(buf, writer)?;
                }
                cur = parent_idx;
            }
        }
    }

    /// Serialize a single node (and its subtree) into any `fmt::Write` sink
    /// with formatting options: the node-level counterpart of
    /// [`write_to_with_options`](Self::write_to_with_options). The sink
    /// receives exactly the text `node_to_xml_with_options` would return, so a
    /// caller that serializes repeatedly can reuse one buffer instead of
    /// paying for a fresh multi-megabyte allocation per call.
    ///
    /// Namespace bindings declared on `id`'s ancestors are treated as in
    /// scope (and so not re-declared), exactly as in `node_to_xml`. No XML
    /// declaration or DOCTYPE is written. An error from `out` is returned as
    /// soon as it occurs; the sink may then hold a partial document.
    ///
    /// # Examples
    ///
    /// ```
    /// use uppsala::{parse, XmlWriteOptions};
    ///
    /// let doc = parse("<r><a x=\"1\"/><b/></r>").unwrap();
    /// let root = doc.document_element().unwrap();
    /// let opts = XmlWriteOptions::compact();
    /// let mut buf = String::new();
    /// for child in doc.children(root) {
    ///     buf.clear();
    ///     buf.reserve(doc.node_serialized_size_hint(child));
    ///     doc.write_node_to_with_options(child, &mut buf, &opts).unwrap();
    ///     assert_eq!(buf, doc.node_to_xml_with_options(child, &opts));
    /// }
    /// ```
    pub fn write_node_to_with_options(
        &self,
        id: NodeId,
        out: &mut dyn fmt::Write,
        opts: &XmlWriteOptions,
    ) -> fmt::Result {
        self.write_fragment(id, out, opts, &[], false)
    }

    fn write_fragment(
        &self,
        id: NodeId,
        out: &mut dyn fmt::Write,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
    ) -> fmt::Result {
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable && id.0 < t.nodes.len() {
                return self.write_compact_node_to(
                    t,
                    id.0 as u32,
                    out,
                    opts,
                    0,
                    false,
                    extra_root_ns,
                    ascii_charrefs,
                );
            }
        }
        let binds = self.ancestor_ns_bindings(id);
        let scope = NsScope {
            parent: None,
            local: &binds,
        };
        self.write_node_to(
            id,
            out,
            opts,
            0,
            false,
            &scope,
            extra_root_ns,
            ascii_charrefs,
        )
    }

    /// Suggested buffer capacity for serializing `id`, for callers of
    /// [`write_node_to_with_options`](Self::write_node_to_with_options) that
    /// size their own sink: the length of the node's source range when it was
    /// parsed (the whole input length for the document node), or `0` for a
    /// node built programmatically and for every node once the document has
    /// been mutated after parsing, since the parsed ranges then no longer
    /// describe the tree. A hint only, never an upper bound.
    pub fn node_serialized_size_hint(&self, id: NodeId) -> usize {
        self.serialized_size_hint(id)
    }

    /// Write the entire document to any `io::Write` sink (file, socket, `Vec<u8>`, etc.)
    /// without intermediate String allocation.
    pub fn write_to(&self, writer: &mut dyn std::io::Write) -> std::io::Result<()> {
        let opts = XmlWriteOptions::default();
        self.write_to_with_options(writer, &opts)
    }

    /// Write the entire document to an `io::Write` sink with formatting options.
    pub fn write_to_with_options(
        &self,
        writer: &mut dyn std::io::Write,
        opts: &XmlWriteOptions,
    ) -> std::io::Result<()> {
        let mut adapter = IoWriteAdapter { inner: writer };
        self.write_document_to(&mut adapter, opts)
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    /// Internal: write the full document (declaration + DOCTYPE + nodes) to a `fmt::Write` sink.
    fn write_document_to(&self, out: &mut dyn fmt::Write, opts: &XmlWriteOptions) -> fmt::Result {
        if let Some(decl) = &self.xml_declaration {
            out.write_str("<?xml version=\"")?;
            out.write_str(&crate::writer::safe_xml_version(&decl.version))?;
            out.write_char('"')?;
            if let Some(enc) = &decl.encoding {
                out.write_str(" encoding=\"")?;
                out.write_str(&crate::writer::safe_xml_encoding(enc))?;
                out.write_char('"')?;
            }
            if let Some(sa) = decl.standalone {
                out.write_str(" standalone=\"")?;
                out.write_str(if sa { "yes" } else { "no" })?;
                out.write_char('"')?;
            }
            out.write_str("?>")?;
        }
        if opts.include_doctype {
            if let Some(dt) = &self.doctype {
                out.write_str(dt)?;
            }
        }
        if let DocStorage::Compact(t) = &self.storage {
            if t.compact_serializable {
                let mut c = t.nodes[self.root.0].first_child;
                while c != IDX_NONE {
                    self.write_compact_node_to(
                        t,
                        c,
                        out,
                        opts,
                        0,
                        opts.indent.is_some(),
                        &[],
                        false,
                    )?;
                    c = t.nodes[c as usize].next_sibling;
                }
                return Ok(());
            }
        }
        let root_scope = NsScope {
            parent: None,
            local: &[],
        };
        for child in self.children(self.root) {
            self.write_node_to(
                child,
                out,
                opts,
                0,
                opts.indent.is_some(),
                &root_scope,
                &[],
                false,
            )?;
        }
        Ok(())
    }

    /// Depth-first writer shared by the namespace-repair, formatting and
    /// compact byte paths. A start event returns the indentation policy
    /// for its children, or None if it already emitted the entire subtree.
    /// Keep only open ancestors, never the full set of pending siblings.
    fn walk_serialization(
        &self,
        root: NodeId,
        mut depth: usize,
        mut indent: bool,
        mut emit: impl FnMut(NodeId, usize, bool, Option<bool>) -> Result<Option<bool>, fmt::Error>,
    ) -> fmt::Result {
        let mut id = root;
        let mut parents = Vec::new();
        loop {
            let document = self.node_kind_tag(id) == Some(KIND_DOCUMENT);
            let descend = if document {
                Some(indent)
            } else {
                emit(id, depth, indent, None)?
            };
            if let Some((child, child_indent)) =
                descend.and_then(|ind| self.first_child(id).map(|child| (child, ind)))
            {
                parents.push((id, indent, document));
                depth += usize::from(!document);
                id = child;
                indent = child_indent;
                continue;
            }
            loop {
                if id == root {
                    return Ok(());
                }
                if let Some(sibling) = self.next_sibling(id) {
                    id = sibling;
                    break;
                }
                let (parent, outer, document) = parents.pop().expect("non-root has an open parent");
                id = parent;
                if !document {
                    depth -= 1;
                    emit(parent, depth, outer, Some(indent))?;
                }
                indent = outer;
            }
        }
    }

    /// Zero-materialization, zero-per-element-allocation serializer for intact
    /// (unmutated) parsed `CompactTree` documents.
    #[allow(clippy::too_many_arguments)]
    fn write_compact_node_to(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut dyn fmt::Write,
        opts: &XmlWriteOptions,
        depth: usize,
        indent_self: bool,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
    ) -> fmt::Result {
        let root = NodeId(idx as usize);
        self.walk_serialization(
            root,
            depth,
            indent_self,
            |id, depth, indent_self, closing| {
                let idx = id.0 as u32;
                let extra_root_ns = if id == root { extra_root_ns } else { &[] };
                let n = t.nodes[idx as usize];
                if let Some(indent_children) = closing {
                    if indent_children {
                        write_indent(out, opts, depth)?;
                    }
                    out.write_str("</")?;
                    out.write_str(t.elem_raw_name(n, self.input))?;
                    out.write_char('>')?;
                    if indent_self {
                        out.write_char('\n')?;
                    }
                    return Ok(None);
                }
                match n.kind {
                    KIND_ELEMENT => {
                        // Delegate elements with reserved `xmlns:` prefix or any
                        // invalid element/attribute QName to `write_node_to` so
                        // namespace planning and sanitized-name deduplication run.
                        if !compact_elem_can_fast_write(t, n, self.input) {
                            let nid = NodeId(idx as usize);
                            let binds = self.ancestor_ns_bindings(nid);
                            let scope = NsScope {
                                parent: None,
                                local: &binds,
                            };
                            self.write_node_to(
                                nid,
                                out,
                                opts,
                                depth,
                                indent_self,
                                &scope,
                                extra_root_ns,
                                ascii_charrefs,
                            )?;
                            return Ok(None);
                        }
                        let raw_name = t.elem_raw_name(n, self.input);
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        out.write_char('<')?;
                        out.write_str(raw_name)?;

                        // Emit stored namespace declarations (parsed XML guarantees uniqueness).
                        for &d in t.elem_ns_decls(idx, n) {
                            let pfx = d.prefix_in(self.input, &t.owned_strings);
                            let uri = if d.ns_id == NS_NONE {
                                ""
                            } else {
                                t.namespaces[d.ns_id as usize].as_ref()
                            };
                            if pfx.is_empty() {
                                out.write_str(" xmlns=\"")?;
                            } else {
                                out.write_str(" xmlns:")?;
                                out.write_str(pfx)?;
                                out.write_str("=\"")?;
                            }
                            write_escaped_attr(out, uri, ascii_charrefs)?;
                            out.write_char('"')?;
                        }

                        // Emit attributes directly from `CompactTree::attrs`.
                        for &a in t.elem_attrs(n) {
                            out.write_char(' ')?;
                            out.write_str(a.raw_name_in(
                                self.input,
                                &t.owned_strings,
                                t.edit_str(),
                            ))?;
                            out.write_str("=\"")?;
                            write_escaped_attr(
                                out,
                                a.value_str(self.input, &t.owned_strings, t.edit_str()),
                                ascii_charrefs,
                            )?;
                            out.write_char('"')?;
                        }

                        for &(prefix, uri) in extra_root_ns {
                            out.write_str(" xmlns")?;
                            if !prefix.is_empty() {
                                out.write_char(':')?;
                                out.write_str(prefix)?;
                            }
                            out.write_str("=\"")?;
                            write_escaped_attr(out, uri, ascii_charrefs)?;
                            out.write_char('"')?;
                        }

                        if n.first_child == IDX_NONE {
                            if opts.expand_empty_elements {
                                out.write_str("></")?;
                                out.write_str(raw_name)?;
                                out.write_char('>')?;
                            } else {
                                out.write_str("/>")?;
                            }
                        } else {
                            out.write_char('>')?;
                            let element_only = opts.indent.is_some() && {
                                let mut only = true;
                                let mut c = n.first_child;
                                while c != IDX_NONE {
                                    let ck = t.nodes[c as usize].kind;
                                    if ck == KIND_TEXT || ck == KIND_CDATA {
                                        only = false;
                                        break;
                                    }
                                    c = t.nodes[c as usize].next_sibling;
                                }
                                only
                            };
                            if element_only {
                                out.write_char('\n')?;
                            }
                            return Ok(Some(element_only));
                        }
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    KIND_TEXT => {
                        write_escaped_text(out, t.text_str(n, self.input), ascii_charrefs)?;
                    }
                    KIND_CDATA => {
                        out.write_str("<![CDATA[")?;
                        crate::writer::stream_split_cdata_content(
                            t.text_str(n, self.input),
                            |part| out.write_str(part),
                        )?;
                        out.write_str("]]>")?;
                    }
                    KIND_COMMENT => {
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        out.write_str("<!--")?;
                        crate::writer::stream_sanitize_comment_content(
                            t.text_str(n, self.input),
                            |part| out.write_str(part),
                        )?;
                        out.write_str("-->")?;
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    KIND_PI => {
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        let target = t.pi_target_str(n, self.input);
                        out.write_str("<?")?;
                        out.write_str(&crate::writer::sanitize_pi_target(target))?;
                        if let Some(data) = t.pi_data_str(n, self.input) {
                            out.write_char(' ')?;
                            crate::writer::stream_sanitize_pi_data(data, |part| {
                                out.write_str(part)
                            })?;
                        }
                        out.write_str("?>")?;
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    _ => {}
                }
                Ok(None)
            },
        )
    }

    /// Monomorphized compact document serializer writing directly into `Vec<u8>`.
    fn write_document_to_bytes_compact(
        &self,
        t: &CompactTree<'a>,
        opts: &XmlWriteOptions,
        out: &mut Vec<u8>,
    ) {
        if let Some(decl) = &self.xml_declaration {
            out.extend_from_slice(b"<?xml version=\"");
            out.extend_from_slice(crate::writer::safe_xml_version(&decl.version).as_bytes());
            out.push(b'"');
            if let Some(enc) = &decl.encoding {
                out.extend_from_slice(b" encoding=\"");
                out.extend_from_slice(crate::writer::safe_xml_encoding(enc).as_bytes());
                out.push(b'"');
            }
            if let Some(sa) = decl.standalone {
                out.extend_from_slice(b" standalone=\"");
                out.extend_from_slice(if sa { b"yes" } else { b"no" });
                out.push(b'"');
            }
            out.extend_from_slice(b"?>");
        }
        if opts.include_doctype {
            if let Some(dt) = &self.doctype {
                out.extend_from_slice(dt.as_bytes());
            }
        }
        let indent_self = opts.indent.is_some();
        let mut c = t.nodes[self.root.0].first_child;
        if !indent_self && t.namespace_aware {
            while c != IDX_NONE {
                self.write_compact_subtree_bytes_fast(t, c, out, opts, &[], false);
                c = t.nodes[c as usize].next_sibling;
            }
        } else {
            while c != IDX_NONE {
                self.write_compact_node_to_bytes(t, c, out, opts, 0, indent_self, &[], false);
                c = t.nodes[c as usize].next_sibling;
            }
        }
    }

    /// Dispatch to the iterative `FastBuf` + inlined-AVX2/LUT compact byte
    /// serializer for `indent == None && namespace_aware`.
    fn write_compact_subtree_bytes_fast(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
    ) {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                if ascii_charrefs {
                    // SAFETY: AVX2 availability verified above.
                    unsafe {
                        self.write_compact_subtree_avx2::<true, false>(
                            t,
                            idx,
                            out,
                            opts,
                            extra_root_ns,
                            usize::MAX,
                        );
                    }
                } else {
                    unsafe {
                        self.write_compact_subtree_avx2::<false, false>(
                            t,
                            idx,
                            out,
                            opts,
                            extra_root_ns,
                            usize::MAX,
                        );
                    }
                }
                return;
            }
        }
        if ascii_charrefs {
            self.write_compact_subtree_scalar::<true, false>(
                t,
                idx,
                out,
                opts,
                extra_root_ns,
                usize::MAX,
            );
        } else {
            self.write_compact_subtree_scalar::<false, false>(
                t,
                idx,
                out,
                opts,
                extra_root_ns,
                usize::MAX,
            );
        }
    }

    /// Size-capped variant of `write_compact_subtree_bytes_fast`: returns
    /// `true` if the entire subtree fit within `max_bytes`, or `false` early
    /// (before allocating past `max_bytes`) so the caller can roll back and
    /// stream the oversized subtree directly.
    fn write_compact_subtree_bytes_capped(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        ascii_charrefs: bool,
        max_bytes: usize,
    ) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                return if ascii_charrefs {
                    // SAFETY: AVX2 availability verified above.
                    unsafe {
                        self.write_compact_subtree_avx2::<true, true>(
                            t,
                            idx,
                            out,
                            opts,
                            &[],
                            max_bytes,
                        )
                    }
                } else {
                    unsafe {
                        self.write_compact_subtree_avx2::<false, true>(
                            t,
                            idx,
                            out,
                            opts,
                            &[],
                            max_bytes,
                        )
                    }
                };
            }
        }
        if ascii_charrefs {
            self.write_compact_subtree_scalar::<true, true>(t, idx, out, opts, &[], max_bytes)
        } else {
            self.write_compact_subtree_scalar::<false, true>(t, idx, out, opts, &[], max_bytes)
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn write_compact_subtree_avx2<const ASCII: bool, const CAPPED: bool>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        max_bytes: usize,
    ) -> bool {
        self.write_compact_subtree_impl::<ASCII, true, CAPPED>(
            t,
            idx,
            out,
            opts,
            extra_root_ns,
            max_bytes,
        )
    }

    fn write_compact_subtree_scalar<const ASCII: bool, const CAPPED: bool>(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        max_bytes: usize,
    ) -> bool {
        // SAFETY: `USE_AVX2 = false` never invokes AVX2 intrinsics.
        unsafe {
            self.write_compact_subtree_impl::<ASCII, false, CAPPED>(
                t,
                idx,
                out,
                opts,
                extra_root_ns,
                max_bytes,
            )
        }
    }

    /// Iterative, register-resident `FastBuf` compact byte serializer.
    /// When `CAPPED = false`, all cap checks are constant-folded away.
    #[inline(always)]
    unsafe fn write_compact_subtree_impl<
        const ASCII: bool,
        const USE_AVX2: bool,
        const CAPPED: bool,
    >(
        &self,
        t: &CompactTree<'a>,
        root_idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        extra_root_ns: &[(&str, &str)],
        max_bytes: usize,
    ) -> bool {
        let input = self.input;
        let owned = &t.owned_strings;
        let nodes = &t.nodes;
        let expand_empty = opts.expand_empty_elements;
        let mut fb = FastBuf::new(out);
        fb.limit = max_bytes;
        let mut close_stack: Vec<u32> = Vec::with_capacity(32);
        let mut cur = root_idx;
        let mut is_root = true;

        loop {
            if CAPPED && fb.len > max_bytes {
                return false;
            }
            let n = *nodes.get_unchecked(cur as usize);
            match n.kind {
                KIND_ELEMENT => {
                    if !compact_elem_can_fast_write(t, n, input) {
                        if CAPPED {
                            return false;
                        }
                        let extra = if is_root { extra_root_ns } else { &[] };
                        is_root = false;
                        fb.flush();
                        self.write_compact_node_to_bytes(
                            t, cur, fb.vec, opts, 0, false, extra, ASCII,
                        );
                        fb.reload();
                    } else {
                        let raw_name = t.elem_raw_name(n, input);
                        let rb = raw_name.as_bytes();
                        if CAPPED && fb.len.saturating_add(rb.len().saturating_add(2)) > max_bytes {
                            return false;
                        }

                        fb.ensure(rb.len() + 2);
                        fb.put_byte(b'<');
                        fb.put_bytes(rb);

                        if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
                            for &d in t.elem_ns_decls(cur, n) {
                                let pfx = d.prefix_in(input, owned);
                                let uri = if d.ns_id == NS_NONE {
                                    ""
                                } else {
                                    t.namespaces[d.ns_id as usize].as_ref()
                                };
                                if CAPPED
                                    && fb.len.saturating_add(
                                        pfx.len()
                                            .saturating_add(uri.len())
                                            .saturating_mul(8)
                                            .saturating_add(12),
                                    ) > max_bytes
                                {
                                    return false;
                                }
                                if pfx.is_empty() {
                                    fb.ensure(8);
                                    fb.put_bytes(b" xmlns=\"");
                                } else {
                                    let pb = pfx.as_bytes();

                                    fb.ensure(pb.len() + 9);
                                    fb.put_bytes(b" xmlns:");
                                    fb.put_bytes(pb);
                                    fb.put_bytes(b"=\"");
                                }
                                fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(uri);
                                fb.ensure(1);
                                fb.put_byte(b'"');
                            }
                        }

                        for &a in t.elem_attrs(n) {
                            let a_raw = a.raw_name_in(input, owned, t.edit_str());
                            let ab = a_raw.as_bytes();
                            let a_val = a.value_str(input, owned, t.edit_str());
                            if CAPPED
                                && fb.len.saturating_add(
                                    ab.len()
                                        .saturating_add(a_val.len())
                                        .saturating_mul(8)
                                        .saturating_add(6),
                                ) > max_bytes
                            {
                                return false;
                            }

                            fb.ensure(ab.len() + 3);
                            fb.put_byte(b' ');
                            fb.put_bytes(ab);
                            fb.put_bytes(b"=\"");

                            fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(a_val);
                            fb.ensure(1);
                            fb.put_byte(b'"');
                        }

                        if is_root {
                            is_root = false;
                            for &(pfx, uri) in extra_root_ns {
                                if CAPPED
                                    && fb.len.saturating_add(
                                        pfx.len()
                                            .saturating_add(uri.len())
                                            .saturating_mul(8)
                                            .saturating_add(12),
                                    ) > max_bytes
                                {
                                    return false;
                                }
                                if pfx.is_empty() {
                                    fb.ensure(8);
                                    fb.put_bytes(b" xmlns=\"");
                                } else {
                                    let pb = pfx.as_bytes();

                                    fb.ensure(pb.len() + 9);
                                    fb.put_bytes(b" xmlns:");
                                    fb.put_bytes(pb);
                                    fb.put_bytes(b"=\"");
                                }
                                fb.write_escaped_dispatch::<true, ASCII, USE_AVX2>(uri);
                                fb.ensure(1);
                                fb.put_byte(b'"');
                            }
                        }

                        let terminator_bound = if n.first_child != IDX_NONE {
                            1
                        } else if expand_empty {
                            rb.len().saturating_add(4)
                        } else {
                            2
                        };
                        if CAPPED && fb.len.saturating_add(terminator_bound) > max_bytes {
                            return false;
                        }
                        if n.first_child == IDX_NONE {
                            if expand_empty {
                                fb.ensure(rb.len() + 4);
                                fb.put_bytes(b"></");
                                fb.put_bytes(rb);
                                fb.put_byte(b'>');
                            } else {
                                fb.ensure(2);
                                fb.put_bytes(b"/>");
                            }
                        } else {
                            fb.ensure(1);
                            fb.put_byte(b'>');
                            close_stack.push(cur);
                            cur = n.first_child;
                            continue;
                        }
                    }
                }
                KIND_TEXT => {
                    is_root = false;
                    let s = t.text_str(n, input);
                    if CAPPED && s.len() > (max_bytes - fb.len) / 8 {
                        // The worst case exceeds the budget. A verbatim run
                        // only needs its actual byte count, even in ASCII mode.
                        if s.len() > max_bytes - fb.len
                            || !s.chars().all(|ch| {
                                if ch.is_ascii() {
                                    TEXT_SAFE_LUT[ch as usize] != 0
                                } else {
                                    !ASCII && crate::parser::is_xml_char(ch)
                                }
                            })
                        {
                            return false;
                        }
                        fb.ensure(s.len());
                        fb.put_bytes(s.as_bytes());
                    } else {
                        fb.write_escaped_dispatch::<false, ASCII, USE_AVX2>(s);
                    }
                }
                KIND_CDATA => {
                    is_root = false;
                    let raw = t.text_str(n, input);
                    if CAPPED && fb.len.saturating_add(raw.len().saturating_add(12)) > max_bytes {
                        return false;
                    }
                    fb.ensure(9);
                    fb.put_bytes(b"<![CDATA[");
                    let ok = crate::writer::stream_split_cdata_content(raw, |part| {
                        if CAPPED && fb.len.saturating_add(part.len().saturating_add(3)) > max_bytes
                        {
                            return Err(());
                        }

                        let pb = part.as_bytes();
                        fb.ensure(pb.len());
                        fb.put_bytes(pb);
                        Ok(())
                    });
                    if ok.is_err() {
                        return false;
                    }
                    fb.ensure(3);
                    fb.put_bytes(b"]]>");
                }
                KIND_COMMENT => {
                    is_root = false;
                    let raw = t.text_str(n, input);
                    if CAPPED && fb.len.saturating_add(raw.len().saturating_add(7)) > max_bytes {
                        return false;
                    }
                    fb.ensure(4);
                    fb.put_bytes(b"<!--");
                    let ok = crate::writer::stream_sanitize_comment_content(raw, |part| {
                        if CAPPED && fb.len.saturating_add(part.len().saturating_add(3)) > max_bytes
                        {
                            return Err(());
                        }

                        let pb = part.as_bytes();
                        fb.ensure(pb.len());
                        fb.put_bytes(pb);
                        Ok(())
                    });
                    if ok.is_err() {
                        return false;
                    }
                    fb.ensure(3);
                    fb.put_bytes(b"-->");
                }
                KIND_PI => {
                    is_root = false;
                    let raw_target = t.pi_target_str(n, input);
                    let raw_data_len = t.pi_data_str(n, input).map_or(0, str::len);
                    if CAPPED
                        && fb.len.saturating_add(
                            raw_target
                                .len()
                                .saturating_add(raw_data_len)
                                .saturating_add(5),
                        ) > max_bytes
                    {
                        return false;
                    }
                    let target = crate::writer::sanitize_pi_target(raw_target);
                    if CAPPED && fb.len.saturating_add(target.len().saturating_add(5)) > max_bytes {
                        return false;
                    }
                    fb.ensure(2);
                    fb.put_bytes(b"<?");

                    let tb = target.as_bytes();
                    fb.ensure(tb.len());
                    fb.put_bytes(tb);

                    if let Some(data) = t.pi_data_str(n, input) {
                        if CAPPED && fb.len.saturating_add(3) > max_bytes {
                            return false;
                        }
                        fb.ensure(1);
                        fb.put_byte(b' ');
                        let ok = crate::writer::stream_sanitize_pi_data(data, |part| {
                            if CAPPED
                                && fb.len.saturating_add(part.len().saturating_add(2)) > max_bytes
                            {
                                return Err(());
                            }

                            let pb = part.as_bytes();
                            fb.ensure(pb.len());
                            fb.put_bytes(pb);
                            Ok(())
                        });
                        if ok.is_err() {
                            return false;
                        }
                    }
                    fb.ensure(2);
                    fb.put_bytes(b"?>");
                }
                KIND_DOCUMENT => {
                    is_root = false;
                    if n.first_child != IDX_NONE {
                        close_stack.push(cur);
                        cur = n.first_child;
                        continue;
                    }
                }
                _ => {
                    is_root = false;
                }
            }

            // Advance to next sibling or close ancestor elements.
            loop {
                if cur == root_idx {
                    return !CAPPED || fb.len <= max_bytes;
                }
                let next = nodes.get_unchecked(cur as usize).next_sibling;
                if next != IDX_NONE {
                    cur = next;
                    break;
                }
                let Some(parent_idx) = close_stack.pop() else {
                    return !CAPPED || fb.len <= max_bytes;
                };
                let pn = *nodes.get_unchecked(parent_idx as usize);
                if pn.kind == KIND_ELEMENT {
                    let raw_name = t.elem_raw_name(pn, input);
                    let rb = raw_name.as_bytes();
                    if CAPPED && fb.len.saturating_add(rb.len().saturating_add(3)) > max_bytes {
                        return false;
                    }

                    fb.ensure(rb.len() + 3);
                    fb.put_bytes(b"</");
                    fb.put_bytes(rb);
                    fb.put_byte(b'>');
                }
                cur = parent_idx;
            }
        }
    }

    /// Monomorphized zero-vtable compact serializer writing directly into `Vec<u8>`.
    /// Supports inline `extra_root_ns` (injected into the start tag of `idx` only,
    /// avoiding a post-pass `open_tag_end` scan + `memmove`) and single-pass
    /// `ascii_charrefs` (`&#NNN;` for non-ASCII characters).
    #[allow(clippy::too_many_arguments)]
    fn write_compact_node_to_bytes(
        &self,
        t: &CompactTree<'a>,
        idx: u32,
        out: &mut Vec<u8>,
        opts: &XmlWriteOptions,
        depth: usize,
        indent_self: bool,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
    ) {
        let root = NodeId(idx as usize);
        self.walk_serialization(
            root,
            depth,
            indent_self,
            |id, depth, indent_self, closing| {
                let idx = id.0 as u32;
                let extra_root_ns = if id == root { extra_root_ns } else { &[] };
                let n = t.nodes[idx as usize];
                if let Some(indent_children) = closing {
                    if indent_children {
                        write_indent(&mut IoWriteAdapter { inner: out }, opts, depth)?;
                    }
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(t.elem_raw_name(n, self.input).as_bytes());
                    out.push(b'>');
                    if indent_self {
                        out.push(b'\n');
                    }
                    return Ok(None);
                }
                match n.kind {
                    KIND_ELEMENT => {
                        if !compact_elem_can_fast_write(t, n, self.input) {
                            let nid = NodeId(idx as usize);
                            let binds = self.ancestor_ns_bindings(nid);
                            let scope = NsScope {
                                parent: None,
                                local: &binds,
                            };
                            self.write_node_to(
                                nid,
                                &mut IoWriteAdapter { inner: out },
                                opts,
                                depth,
                                indent_self,
                                &scope,
                                extra_root_ns,
                                ascii_charrefs,
                            )
                            .expect("writing to a Vec is infallible");
                            return Ok(None);
                        }
                        let raw_name = t.elem_raw_name(n, self.input);
                        if indent_self {
                            if let Some(ref indent) = opts.indent {
                                let ib = indent.as_bytes();
                                for _ in 0..depth {
                                    out.extend_from_slice(ib);
                                }
                            }
                        }
                        out.push(b'<');
                        out.extend_from_slice(raw_name.as_bytes());

                        // Stored namespace declarations.
                        for &d in t.elem_ns_decls(idx, n) {
                            let pfx = d.prefix_in(self.input, &t.owned_strings);
                            let uri = if d.ns_id == NS_NONE {
                                ""
                            } else {
                                t.namespaces[d.ns_id as usize].as_ref()
                            };
                            if pfx.is_empty() {
                                out.extend_from_slice(b" xmlns=\"");
                            } else {
                                out.extend_from_slice(b" xmlns:");
                                out.extend_from_slice(pfx.as_bytes());
                                out.extend_from_slice(b"=\"");
                            }
                            write_escaped_bytes(out, uri, true, ascii_charrefs);
                            out.push(b'"');
                        }

                        // Attributes.
                        for &a in t.elem_attrs(n) {
                            out.push(b' ');
                            out.extend_from_slice(
                                a.raw_name_in(self.input, &t.owned_strings, t.edit_str())
                                    .as_bytes(),
                            );
                            out.extend_from_slice(b"=\"");
                            write_escaped_bytes(
                                out,
                                a.value_str(self.input, &t.owned_strings, t.edit_str()),
                                true,
                                ascii_charrefs,
                            );
                            out.push(b'"');
                        }

                        // Inherited root namespace declarations (appended at end of start
                        // tag, matching `open_tag_end` + `insert_str` byte-for-byte!).
                        for &(pfx, uri) in extra_root_ns {
                            if pfx.is_empty() {
                                out.extend_from_slice(b" xmlns=\"");
                            } else {
                                out.extend_from_slice(b" xmlns:");
                                out.extend_from_slice(pfx.as_bytes());
                                out.extend_from_slice(b"=\"");
                            }
                            write_escaped_bytes(out, uri, true, ascii_charrefs);
                            out.push(b'"');
                        }

                        if n.first_child == IDX_NONE {
                            if opts.expand_empty_elements {
                                out.extend_from_slice(b"></");
                                out.extend_from_slice(raw_name.as_bytes());
                                out.push(b'>');
                            } else {
                                out.extend_from_slice(b"/>");
                            }
                        } else {
                            out.push(b'>');
                            let element_only = opts.indent.is_some() && {
                                let mut only = true;
                                let mut c = n.first_child;
                                while c != IDX_NONE {
                                    let ck = t.nodes[c as usize].kind;
                                    if ck == KIND_TEXT || ck == KIND_CDATA {
                                        only = false;
                                        break;
                                    }
                                    c = t.nodes[c as usize].next_sibling;
                                }
                                only
                            };
                            if element_only {
                                out.push(b'\n');
                            }
                            return Ok(Some(element_only));
                        }
                        if indent_self {
                            out.push(b'\n');
                        }
                    }
                    KIND_TEXT => {
                        write_escaped_bytes(out, t.text_str(n, self.input), false, ascii_charrefs);
                    }
                    KIND_CDATA => {
                        out.extend_from_slice(b"<![CDATA[");
                        let _ = crate::writer::stream_split_cdata_content(
                            t.text_str(n, self.input),
                            |part| {
                                out.extend_from_slice(part.as_bytes());

                                Ok::<(), std::convert::Infallible>(())
                            },
                        );
                        out.extend_from_slice(b"]]>");
                    }
                    KIND_COMMENT => {
                        if indent_self {
                            if let Some(ref indent) = opts.indent {
                                let ib = indent.as_bytes();
                                for _ in 0..depth {
                                    out.extend_from_slice(ib);
                                }
                            }
                        }
                        out.extend_from_slice(b"<!--");
                        let _ = crate::writer::stream_sanitize_comment_content(
                            t.text_str(n, self.input),
                            |part| {
                                out.extend_from_slice(part.as_bytes());

                                Ok::<(), std::convert::Infallible>(())
                            },
                        );
                        out.extend_from_slice(b"-->");
                        if indent_self {
                            out.push(b'\n');
                        }
                    }
                    KIND_PI => {
                        if indent_self {
                            if let Some(ref indent) = opts.indent {
                                let ib = indent.as_bytes();
                                for _ in 0..depth {
                                    out.extend_from_slice(ib);
                                }
                            }
                        }
                        let target =
                            crate::writer::sanitize_pi_target(t.pi_target_str(n, self.input));
                        out.extend_from_slice(b"<?");
                        out.extend_from_slice(target.as_bytes());
                        if let Some(data) = t.pi_data_str(n, self.input) {
                            out.push(b' ');
                            let _ = crate::writer::stream_sanitize_pi_data(data, |part| {
                                out.extend_from_slice(part.as_bytes());

                                Ok::<(), std::convert::Infallible>(())
                            });
                        }
                        out.extend_from_slice(b"?>");
                        if indent_self {
                            out.push(b'\n');
                        }
                    }
                    _ => {}
                }
                Ok(None)
            },
        )
        .expect("writing to a Vec is infallible");
    }

    /// Collect the namespace bindings in scope at `id` from its ancestors (not
    /// including `id` itself), outermost-first. Used to seed fragment
    /// serialization so a namespace already declared on an enclosing element is
    /// treated as in-scope and not redundantly re-declared.
    fn ancestor_ns_bindings(&self, id: NodeId) -> Vec<NsDecl<'_>> {
        let mut chain = Vec::new();
        let mut cur = self.parent(id);
        while let Some(p) = cur {
            chain.push(p);
            cur = self.parent(p);
        }
        chain.reverse();
        let mut binds = Vec::new();
        for nid in chain {
            self.for_each_ns_decl(nid, |prefix, uri| {
                binds.push((Cow::Borrowed(prefix), Cow::Borrowed(uri)));
            });
        }
        binds
    }

    /// Internal: write a single node and its subtree to a `fmt::Write` sink.
    ///
    /// `indent_self` — if true, write indentation before this node (set by parent
    /// when it detects element-only content during pretty-printing).
    #[allow(clippy::too_many_arguments)]
    fn write_node_to(
        &self,
        id: NodeId,
        out: &mut dyn fmt::Write,
        opts: &XmlWriteOptions,
        depth: usize,
        indent_self: bool,
        scope: &NsScope,
        extra_root_ns: &[(&str, &str)],
        ascii_charrefs: bool,
    ) -> fmt::Result {
        let root = id;
        let mut bindings = Vec::new();
        let mut names: Vec<(usize, Option<String>)> = Vec::new();
        self.walk_serialization(
            root,
            depth,
            indent_self,
            |id, depth, indent_self, closing| {
                let extra_root_ns = if id == root { extra_root_ns } else { &[] };
                let transient;
                let kind = match &self.storage {
                    DocStorage::Compact(t) if id.0 < t.nodes.len() => {
                        transient = t.serialization_view(self.input, id.0);
                        Some(&transient)
                    }
                    _ => self.node_kind(id),
                };
                match kind {
                    Some(NodeKind::Element(elem)) => {
                        if let Some(indent_children) = closing {
                            let (mark, name) = names.pop().expect("closing an open element");
                            bindings.truncate(mark);
                            if indent_children {
                                write_indent(out, opts, depth)?;
                            }
                            out.write_str("</")?;
                            write_element_name(out, elem, name.as_deref())?;
                            out.write_char('>')?;
                            if indent_self {
                                out.write_char('\n')?;
                            }
                            return Ok(None);
                        }
                        let scope = &NsScope {
                            parent: Some(scope),
                            local: &bindings,
                        };
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        out.write_char('<')?;
                        // Namespace-aware serialization: alongside the element's stored
                        // declarations, synthesize any declarations needed so its own
                        // QName and its attributes' QNames resolve under the current
                        // scope (issue #2). For parsed documents the stored declarations
                        // already satisfy every QName, so nothing extra is emitted.
                        let (elem_name_override, attr_overrides, mut child_local) =
                            if let DocStorage::Mutable(_) = &self.storage {
                                plan_element_namespaces(self.element(id).unwrap(), scope)
                            } else {
                                // A compact serialization view expires at the end of
                                // the event. Only its bindings outlive the start tag.
                                let (name, attrs, local) = plan_element_namespaces(elem, scope);
                                let owned = local
                                    .into_iter()
                                    .map(|(p, u)| {
                                        (Cow::Owned(p.into_owned()), Cow::Owned(u.into_owned()))
                                    })
                                    .collect();
                                (name, attrs, owned)
                            };
                        // The namespace emitter keeps the last binding for each prefix.
                        // Local declarations and repairs therefore shadow inherited ones.
                        let local_count = child_local.len();
                        if !extra_root_ns.is_empty() {
                            child_local.splice(
                                0..0,
                                extra_root_ns
                                    .iter()
                                    .copied()
                                    .filter(|&(p, u)| serializable_ns_binding(p, u))
                                    .map(|(p, u)| (Cow::Borrowed(p), Cow::Borrowed(u))),
                            );
                        }
                        let inherited_count = child_local.len() - local_count;

                        // Emit the element name piecewise (prefix, ':', local) with the
                        // same sanitization safe_xml_qname applied to the joined string,
                        // so the common valid-name case allocates nothing. The override
                        // path (planner-synthesized names) still writes the built string.
                        write_element_name(out, elem, elem_name_override.as_deref())?;
                        // Track names already emitted for this start tag so sanitized
                        // programmatic attributes cannot collide into duplicate XML.
                        // Holds Cows: valid unique names (every parsed document) are
                        // recorded as borrows, so the tracking allocates nothing.
                        // Sized up front: one allocation per element instead of the
                        // 4/8/16 growth steps a `push` loop would take.
                        let mut seen_attrs: Vec<Cow<'_, str>> =
                            Vec::with_capacity(child_local.len() + elem.attributes.len());
                        // Namespace declarations. `child_local` holds every binding this
                        // element introduces (stored + synthesized) in order; emit only
                        // the *last* binding per prefix so a synthesized override — e.g. an
                        // `xmlns=""` undeclaration — wins over a conflicting stored
                        // declaration instead of being dropped as a duplicate.
                        // Sanitized prefixes can also collide (two distinct invalid
                        // prefixes both collapse to `_`), which is disambiguated against
                        // names already emitted for this start tag so output re-parses.
                        //
                        // Precompute the last index per prefix so the "last binding wins"
                        // dedup is O(n) rather than O(n^2) in the number of bindings.
                        // A handful of bindings (the norm) is cheaper to scan than to
                        // hash; the map is only built past that.
                        let last_idx: Option<HashMap<&str, usize>> = if child_local.len() > 8 {
                            let mut m = HashMap::with_capacity(child_local.len());
                            for (i, (prefix, _)) in child_local.iter().enumerate() {
                                m.insert(prefix.as_ref(), i);
                            }
                            Some(m)
                        } else {
                            None
                        };
                        let mut inherited = Vec::new();
                        for i in (inherited_count..child_local.len()).chain(0..inherited_count) {
                            let (prefix, uri) = &child_local[i];
                            let shadowed = match &last_idx {
                                Some(m) => m.get(prefix.as_ref()) != Some(&i),
                                None => child_local[i + 1..].iter().any(|(p, _)| p == prefix),
                            };
                            if shadowed {
                                continue; // shadowed by a later binding for the same prefix
                            }
                            let (prefix, uri) = (prefix.as_ref(), uri.as_ref());
                            if prefix.is_empty() {
                                // A default-namespace declaration has the fixed name
                                // `xmlns`, which cannot be disambiguated; skip a
                                // duplicate rather than emit a malformed document.
                                if seen_attrs.iter().any(|name| name == "xmlns") {
                                    continue;
                                }
                                seen_attrs.push(Cow::Borrowed("xmlns"));
                            } else {
                                let safe = crate::writer::safe_xml_ncname(prefix).into_owned();
                                let mut candidate = safe.clone();
                                // Build the full `xmlns:<candidate>` name once per suffix
                                // attempt and reuse it for the membership test and the
                                // final push, rather than re-`format!`ing it inside the
                                // predicate for every entry already in `seen_attrs`.
                                let mut full = format!("xmlns:{}", candidate);
                                let mut suffix = 1usize;
                                while seen_attrs.iter().any(|name| name.as_ref() == full) {
                                    candidate = format!("{}_{}", safe, suffix);
                                    full = format!("xmlns:{}", candidate);
                                    suffix += 1;
                                }
                                seen_attrs.push(Cow::Owned(full));
                            }
                            let slot = seen_attrs.len() - 1;
                            if i < inherited_count {
                                inherited.push((slot, uri));
                            } else {
                                write_namespace_attribute(
                                    out,
                                    &seen_attrs[slot],
                                    uri,
                                    ascii_charrefs,
                                )?;
                            }
                        }
                        // Attributes. A namespaced attribute without a usable prefix
                        // gets one via `attr_overrides` (see `plan_element_namespaces`).
                        // The common case (valid unprefixed name, no override -- the
                        // bulk of any parsed document) borrows straight from the
                        // element and allocates nothing; only prefixed attributes pay
                        // the `prefix:local` join, exactly as the old code did.
                        for (attr, override_name) in
                            elem.attributes.iter().zip(attr_overrides.iter())
                        {
                            out.write_char(' ')?;
                            match override_name {
                                Some(name) => {
                                    let aname =
                                        crate::writer::unique_safe_xml_qname(name, &mut seen_attrs);
                                    out.write_str(&aname)?;
                                }
                                None => match attr.name.prefix.as_deref() {
                                    None => {
                                        let aname = crate::writer::unique_safe_xml_qname(
                                            &attr.name.local_name,
                                            &mut seen_attrs,
                                        );
                                        out.write_str(&aname)?;
                                    }
                                    Some(_) => {
                                        let joined = attr.name.prefixed_name().into_owned();
                                        let aname = crate::writer::unique_safe_xml_qname_owned(
                                            joined,
                                            &mut seen_attrs,
                                        );
                                        out.write_str(&aname)?;
                                    }
                                },
                            }
                            out.write_str("=\"")?;
                            write_escaped_attr(out, &attr.value, ascii_charrefs)?;
                            out.write_char('"')?;
                        }
                        // Keep inherited declarations at the end of the opening tag,
                        // as on the compact byte and streaming paths.
                        for (slot, uri) in inherited {
                            write_namespace_attribute(out, &seen_attrs[slot], uri, ascii_charrefs)?;
                        }
                        // Walk children via the sibling links rather than materialising
                        // a Vec per element per serialize.
                        if self.first_child(id).is_none() {
                            if opts.expand_empty_elements {
                                out.write_str("></")?;
                                write_element_name(out, elem, elem_name_override.as_deref())?;
                                out.write_char('>')?;
                            } else {
                                out.write_str("/>")?;
                            }
                        } else {
                            out.write_char('>')?;
                            // Determine if this is "element-only" content for pretty-printing.
                            // If any child is text or CDATA, we treat it as mixed content
                            // and do NOT insert newlines/indent (to preserve whitespace
                            // semantics). Only probed when pretty-printing; the compact
                            // path never pays this extra sibling walk.
                            let element_only = opts.indent.is_some() && {
                                let mut only = true;
                                let mut c = self.first_child(id);
                                while let Some(cid) = c {
                                    if matches!(
                                        self.node_kind_tag(cid),
                                        Some(KIND_TEXT | KIND_CDATA)
                                    ) {
                                        only = false;
                                        break;
                                    }
                                    c = self.next_sibling(cid);
                                }
                                only
                            };
                            if element_only {
                                out.write_char('\n')?;
                            }
                            names.push((bindings.len(), elem_name_override));
                            bindings.extend(child_local);
                            return Ok(Some(element_only));
                        }
                        // Trailing newline after the document element when pretty-printing
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    Some(NodeKind::Text(text)) => {
                        write_escaped_text(out, text, ascii_charrefs)?;
                    }
                    Some(NodeKind::CData(text)) => {
                        // F-15: split content containing `]]>` across adjacent
                        // CDATA sections so attacker-crafted DOM nodes cannot
                        // smuggle markup through the serializer.
                        out.write_str("<![CDATA[")?;
                        crate::writer::stream_split_cdata_content(text, |part| {
                            out.write_str(part)
                        })?;
                        out.write_str("]]>")?;
                    }
                    Some(NodeKind::Comment(text)) => {
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        // F-13: pad consecutive dashes so content cannot break
                        // XML 1.0 comment well-formedness and terminate the
                        // comment early.
                        out.write_str("<!--")?;
                        crate::writer::stream_sanitize_comment_content(text, |part| {
                            out.write_str(part)
                        })?;
                        out.write_str("-->")?;
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    Some(NodeKind::ProcessingInstruction(pi)) => {
                        if indent_self {
                            write_indent(out, opts, depth)?;
                        }
                        // F-14: rename a reserved `xml` target so the emitted PI
                        // cannot collide with an XML declaration, and insert a
                        // space between `?` and `>` in data so the PI cannot
                        // terminate early.
                        out.write_str("<?")?;
                        out.write_str(&crate::writer::sanitize_pi_target(&pi.target))?;
                        if let Some(data) = &pi.data {
                            out.write_char(' ')?;
                            crate::writer::stream_sanitize_pi_data(data, |part| {
                                out.write_str(part)
                            })?;
                        }
                        out.write_str("?>")?;
                        if indent_self {
                            out.write_char('\n')?;
                        }
                    }
                    Some(NodeKind::Document | NodeKind::Attribute(_, _)) | None => {}
                }
                Ok(None)
            },
        )
    }
}

fn write_element_name(out: &mut dyn fmt::Write, elem: &Element, name: Option<&str>) -> fmt::Result {
    match name {
        Some(name) => out.write_str(&crate::writer::safe_xml_qname(name)),
        None => crate::writer::write_qname_sanitized(
            out,
            elem.name.prefix.as_deref(),
            &elem.name.local_name,
        ),
    }
}

/// A `(prefix, namespace_uri)` binding; an empty prefix is the default namespace.
/// `Cow` so stored declarations can be borrowed from the element (no per-element
/// allocation), while synthesized bindings own their strings.
type NsDecl<'a> = (Cow<'a, str>, Cow<'a, str>);

/// In-scope namespace bindings during serialization, modeled as a borrowed
/// linked list of per-element frames so no cloning happens per element. Each
/// frame's `local` holds the declarations introduced by one element. The `xml`
/// prefix is always implicitly bound.
struct NsScope<'a> {
    parent: Option<&'a NsScope<'a>>,
    local: &'a [NsDecl<'a>],
}

impl<'a> NsScope<'a> {
    /// Resolve a prefix to its namespace URI in scope. Returns `Some("")` for an
    /// explicitly undeclared default namespace, `None` if the prefix is unbound.
    fn resolve(&self, prefix: &str) -> Option<&str> {
        if prefix == "xml" {
            return Some(crate::namespace::XML_NAMESPACE);
        }
        let mut cur = Some(self);
        while let Some(s) = cur {
            for (p, u) in s.local.iter().rev() {
                if p.as_ref() == prefix {
                    return Some(u.as_ref());
                }
            }
            cur = s.parent;
        }
        None
    }

    /// Find a non-empty prefix currently bound to `uri`, respecting shadowing
    /// (the innermost binding for each prefix wins). The reserved `xml` and
    /// `xmlns` prefixes are never returned: reusing them for an arbitrary URI
    /// would defeat the "reserved prefixes are never rebound" guarantee and
    /// produce output that re-parses into the wrong namespace. Prefixes that are
    /// not valid XML NCNames are also skipped: reusing an invalid programmatic
    /// prefix would yield a QName like `bad prefix:Foo` that `safe_xml_qname`
    /// collapses to `_` (dropping the local name); the caller allocates a fresh
    /// `nsN` prefix instead.
    fn prefix_for(&self, uri: &str) -> Option<String> {
        // Track seen prefixes by reference (no cloning); the innermost binding
        // for each prefix is its effective one, so a prefix seen earlier shadows
        // any later (outer) binding.
        let mut seen: HashSet<&str> = HashSet::new();
        let mut cur = Some(self);
        while let Some(s) = cur {
            for (p, u) in s.local.iter().rev() {
                if seen.insert(p.as_ref())
                    && !p.is_empty()
                    && p.as_ref() != "xml"
                    && p.as_ref() != "xmlns"
                    && crate::writer::is_valid_xml_ncname(p.as_ref())
                    && u.as_ref() == uri
                {
                    return Some(p.as_ref().to_string());
                }
            }
            cur = s.parent;
        }
        None
    }
}

/// Allocate a fresh `nsN` prefix that is not currently bound in `scope` plus the
/// declarations collected so far for this element.
fn alloc_ns_prefix(scope: &NsScope, child_local: &[NsDecl]) -> String {
    let mut n = 0usize;
    loop {
        let cand = format!("ns{}", n);
        let taken = {
            let cur = NsScope {
                parent: Some(scope),
                local: child_local,
            };
            cur.resolve(&cand).is_some()
        };
        if !taken {
            return cand;
        }
        n += 1;
    }
}

/// Return an existing non-empty prefix bound to `uri`, or allocate a fresh one
/// and record a declaration for it in `child_local`. Used when a prefix is
/// required (namespaced attribute) or when the desired prefix is unusable.
fn prefix_for_or_alloc<'e>(
    scope: &NsScope,
    child_local: &mut Vec<NsDecl<'e>>,
    uri: &'e str,
) -> String {
    let reuse = {
        let cur = NsScope {
            parent: Some(scope),
            local: child_local,
        };
        cur.prefix_for(uri)
    };
    if let Some(p) = reuse {
        return p;
    }
    let p = alloc_ns_prefix(scope, child_local);
    child_local.push((Cow::Owned(p.clone()), Cow::Borrowed(uri)));
    p
}

/// Ensure `desired_prefix` (empty string = default namespace) resolves to `uri`
/// for this element, recording any declaration that must be emitted in
/// `child_local`. Returns `Some(prefix)` when the QName must be rewritten to use
/// a *different* prefix — because `desired_prefix` is already declared on this
/// same start tag bound to another URI and a start tag cannot carry two bindings
/// for one prefix — or `None` when `desired_prefix` works as-is.
fn ensure_binding<'e>(
    scope: &NsScope,
    child_local: &mut Vec<NsDecl<'e>>,
    desired_prefix: &'e str,
    uri: &'e str,
) -> Option<String> {
    let already_bound = {
        let cur = NsScope {
            parent: Some(scope),
            local: child_local,
        };
        cur.resolve(desired_prefix) == Some(uri)
    };
    if already_bound {
        return None; // already correctly bound (here or via an ancestor)
    }
    if !child_local
        .iter()
        .any(|(p, _)| p.as_ref() == desired_prefix)
    {
        // Not declared on this element yet: declare it here, shadowing any
        // ancestor binding. The QName keeps its own prefix.
        child_local.push((Cow::Borrowed(desired_prefix), Cow::Borrowed(uri)));
        return None;
    }
    // Same-element conflict: `desired_prefix` is already bound here to a different
    // URI and cannot be redeclared, so bind `uri` to a different prefix and
    // rewrite the QName to use it (otherwise the QName would silently resolve to
    // the colliding declaration).
    Some(prefix_for_or_alloc(scope, child_local, uri))
}

/// If a non-empty default namespace is in scope (inherited or declared on this
/// element), record an `xmlns=""` undeclaration so an unprefixed element name
/// emitted here is not captured by that default namespace on re-parse. Used for
/// elements in no namespace and for elements whose reserved/unrepresentable
/// prefix the planner strips down to a bare local name (ADR 0017).
fn undeclare_default_ns(scope: &NsScope, child_local: &mut Vec<NsDecl<'_>>) {
    let default_ns_set = {
        let cur = NsScope {
            parent: Some(scope),
            local: child_local,
        };
        cur.resolve("").is_some_and(|d| !d.is_empty())
    };
    if default_ns_set {
        child_local.push((Cow::Borrowed(""), Cow::Borrowed("")));
    }
}

fn write_namespace_attribute(
    out: &mut dyn fmt::Write,
    name: &str,
    uri: &str,
    ascii_charrefs: bool,
) -> fmt::Result {
    out.write_char(' ')?;
    out.write_str(name)?;
    out.write_str("=\"")?;
    write_escaped_attr(out, uri, ascii_charrefs)?;
    out.write_char('"')
}

fn serializable_ns_binding(prefix: &str, uri: &str) -> bool {
    use crate::namespace::{XMLNS_NAMESPACE, XML_NAMESPACE};
    prefix != "xmlns"
        && (prefix == "xml") == (uri == XML_NAMESPACE)
        && uri != XMLNS_NAMESPACE
        && (prefix.is_empty() || !uri.is_empty())
}

/// Compute the namespace bindings a serialized element introduces so its own
/// QName and its attributes' QNames resolve correctly under the inherited
/// `scope`. Returns:
/// - `elem_name_override` — a replacement element tag name, set only when the
///   element's own prefix collides with a stored declaration or is the reserved
///   `xml` prefix used for a non-XML namespace,
/// - `attr_overrides` — a per-attribute display-name override, set only for a
///   namespaced attribute that needs a prefix it does not carry (or whose prefix
///   collides / is reserved), and
/// - `child_local` — every binding (stored + synthesized) this element
///   introduces, in order; the serializer emits the last binding per prefix and
///   uses it as the child scope.
///
/// For a parsed document the stored declarations already satisfy every QName, so
/// nothing is synthesized and output is byte-identical to before. The per-element
/// cost is building the small planning vectors (`child_local` borrows the stored
/// declarations rather than cloning them; `attr_overrides`); synthesized bindings
/// and renamed QNames allocate only when actually required.
fn plan_element_namespaces<'e>(
    elem: &'e Element,
    scope: &NsScope,
) -> (Option<String>, Vec<Option<String>>, Vec<NsDecl<'e>>) {
    let xml_ns = crate::namespace::XML_NAMESPACE;
    let xmlns_ns = crate::namespace::XMLNS_NAMESPACE;
    // Borrow the stored declarations, but drop the reserved bindings the parser's
    // `NamespaceResolver::declare` ignores (namespace.rs): the `xmlns` prefix can
    // never be declared, the `xml` prefix may only bind the XML namespace, the
    // XML namespace may only be bound to the `xml` prefix (in particular never
    // as the default namespace), and no prefix may bind the XMLNS namespace.
    // Emitting them (e.g. `xmlns:xmlns=...`) would produce
    // namespace-not-well-formed output.
    let mut child_local: Vec<NsDecl<'e>> = elem
        .namespace_declarations
        .iter()
        .filter(|(p, u)| serializable_ns_binding(p, u))
        .map(|(p, u)| (Cow::Borrowed(p.as_ref()), Cow::Borrowed(u.as_ref())))
        .collect();

    // Element QName.
    let elem_name_override = match (
        elem.name.prefix.as_deref(),
        elem.name.namespace_uri.as_deref(),
    ) {
        (None, None) => {
            // Unprefixed element in no namespace: if a non-empty default
            // namespace is in scope it would otherwise capture this element, so
            // undeclare it with `xmlns=""`.
            undeclare_default_ns(scope, &mut child_local);
            None
        }
        // A reserved prefix with no namespace URI must still be stripped: `xml`
        // and `xmlns` are implicitly bound, so `xml:Foo` would re-parse into the
        // XML namespace and `xmlns:Foo` into the XMLNS namespace, silently
        // changing the element's namespace. Serialize the bare local name,
        // sanitized as an NCName: the parser may have accepted a multi-colon
        // name (`xmlns:xmlns:C` → local `xmlns:C`), and emitting that verbatim
        // would re-parse as a *new* `xmlns`-prefixed element, so serialization
        // would strip one layer per round instead of being a one-pass fixpoint.
        // The stripped name is unprefixed and in no namespace, so like the
        // `(None, None)` arm it must not be captured by an in-scope default
        // namespace (ADR 0017).
        (Some("xml"), None) | (Some("xmlns"), None) => {
            undeclare_default_ns(scope, &mut child_local);
            Some(crate::writer::safe_xml_ncname(&elem.name.local_name).into_owned())
        }
        (Some(_), None) => None, // prefixed but no URI: leave the name as-is
        // The XML namespace is bound to `xml` and only `xml`, and is never
        // declared. Any other prefix (or none) for that URI is rewritten to
        // `xml`; the `xml` prefix used for any other URI is reassigned, since it
        // is reserved and cannot be rebound.
        (Some("xml"), Some(u)) if u == xml_ns => None,
        (_, Some(u)) if u == xml_ns => Some(format!("xml:{}", elem.name.local_name)),
        // The XMLNS namespace cannot be bound to any prefix: the parser ignores
        // every binding to it, so a synthesized `xmlns:nsN="...2000/xmlns/"`
        // declaration would not be namespace-well-formed and would not re-parse.
        // The namespace is unrepresentable, so drop it and serialize the bare
        // local name (never emitting an `xmlns`/`xmlns:*` name). NCName-sanitize
        // it so a multi-colon local name cannot re-form a prefixed name on
        // re-parse (see the reserved-prefix arm above), and undeclare any
        // in-scope default namespace so the bare name is not captured by it
        // (ADR 0017).
        (_, Some(u)) if u == xmlns_ns => {
            undeclare_default_ns(scope, &mut child_local);
            Some(crate::writer::safe_xml_ncname(&elem.name.local_name).into_owned())
        }
        // The reserved `xml`/`xmlns` prefixes bound to any *other* (representable)
        // URI are rebound to a fresh non-reserved prefix; emitting them verbatim
        // would re-parse as the XML namespace / as a declaration.
        (Some("xml"), Some(u)) | (Some("xmlns"), Some(u)) => {
            let pfx = prefix_for_or_alloc(scope, &mut child_local, u);
            Some(format!("{}:{}", pfx, elem.name.local_name))
        }
        (Some(p), Some(u)) => ensure_binding(scope, &mut child_local, p, u)
            .map(|q| format!("{}:{}", q, elem.name.local_name)),
        (None, Some(u)) => ensure_binding(scope, &mut child_local, "", u)
            .map(|q| format!("{}:{}", q, elem.name.local_name)),
    };

    // Attributes. An empty prefix never works for an attribute (attributes are
    // not in the default namespace), so a namespaced-but-prefixless attribute is
    // always given a prefix.
    let mut attr_overrides = Vec::with_capacity(elem.attributes.len());
    for attr in &elem.attributes {
        let override_name = match (
            attr.name.prefix.as_deref(),
            attr.name.namespace_uri.as_deref(),
        ) {
            // A reserved prefix with no namespace URI is stripped: `xml`/`xmlns`
            // are implicitly bound, so `xml:foo` would re-parse into the XML
            // namespace and `xmlns:foo` would be read as a namespace declaration,
            // changing the attribute's effective namespace.
            (None, None) if attr.name.local_name.as_ref() == "xmlns" => Some("xmlns_".to_string()),
            (Some("xml"), None) | (Some("xmlns"), None) => {
                Some(if attr.name.local_name.as_ref() == "xmlns" {
                    "xmlns_".to_string()
                } else {
                    // NCName-sanitize so a multi-colon local name cannot re-form
                    // a prefixed attribute on re-parse (see the element arm).
                    crate::writer::safe_xml_ncname(&attr.name.local_name).into_owned()
                })
            }
            (_, None) => None,
            (Some("xml"), Some(u)) if u == xml_ns => None,
            (_, Some(u)) if u == xml_ns => Some(format!("xml:{}", attr.name.local_name)),
            // XMLNS namespace: unrepresentable (see the element-name planning
            // above), so drop it and serialize the bare local name rather than
            // emit a forbidden `xmlns:nsN="...2000/xmlns/"` declaration.
            (_, Some(u)) if u == xmlns_ns => Some(if attr.name.local_name.as_ref() == "xmlns" {
                "xmlns_".to_string()
            } else {
                crate::writer::safe_xml_ncname(&attr.name.local_name).into_owned()
            }),
            // Reserved `xml`/`xmlns` prefixes on a representable URI: rebind to a
            // fresh non-reserved prefix so the attribute does not masquerade as a
            // namespace declaration.
            (Some("xml"), Some(u)) | (Some("xmlns"), Some(u)) => {
                let pfx = prefix_for_or_alloc(scope, &mut child_local, u);
                Some(format!("{}:{}", pfx, attr.name.local_name))
            }
            (Some(p), Some(u)) => ensure_binding(scope, &mut child_local, p, u)
                .map(|q| format!("{}:{}", q, attr.name.local_name)),
            (None, Some(u)) => {
                let pfx = prefix_for_or_alloc(scope, &mut child_local, u);
                Some(format!("{}:{}", pfx, attr.name.local_name))
            }
        };
        attr_overrides.push(override_name);
    }

    (elem_name_override, attr_overrides, child_local)
}

impl<'a> Default for Document<'a> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> fmt::Display for Document<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_document_to(f, &XmlWriteOptions::default())
    }
}

// ─── Serialization options ───

/// Options controlling XML serialization output format.
#[derive(Debug, Clone)]
pub struct XmlWriteOptions {
    /// Indentation string per level (e.g. `"  "`, `"\t"`).
    /// `None` means compact output with no extra whitespace.
    pub indent: Option<String>,
    /// Use `<foo></foo>` instead of `<foo/>` for empty elements.
    /// Required for W3C Canonical XML (C14N).
    pub expand_empty_elements: bool,
    /// Include the raw DOCTYPE declaration when serializing.
    ///
    /// Disabled by default so parsed DTDs are not handed to downstream XML
    /// processors unless the caller deliberately opts into trusted DTD
    /// round-tripping.
    pub include_doctype: bool,
}

impl XmlWriteOptions {
    /// Compact output: no indentation, self-closing empty elements.
    pub fn compact() -> Self {
        XmlWriteOptions {
            indent: None,
            expand_empty_elements: false,
            include_doctype: false,
        }
    }

    /// Pretty-printed output with the given indentation string.
    pub fn pretty(indent: impl Into<String>) -> Self {
        XmlWriteOptions {
            indent: Some(indent.into()),
            expand_empty_elements: false,
            include_doctype: false,
        }
    }

    /// Set whether empty elements use expanded form (`<foo></foo>`).
    pub fn with_expand_empty_elements(mut self, expand: bool) -> Self {
        self.expand_empty_elements = expand;
        self
    }

    /// Set whether the parsed raw DOCTYPE declaration is serialized.
    pub fn with_doctype(mut self, include: bool) -> Self {
        self.include_doctype = include;
        self
    }
}

impl Default for XmlWriteOptions {
    fn default() -> Self {
        Self::compact()
    }
}

// ─── Escaping and helpers ───

/// Write indentation for the given depth.
fn write_indent(out: &mut dyn fmt::Write, opts: &XmlWriteOptions, depth: usize) -> fmt::Result {
    if let Some(ref indent) = opts.indent {
        for _ in 0..depth {
            out.write_str(indent)?;
        }
    }
    Ok(())
}

/// Write text content with XML escaping to a `fmt::Write` sink.
///
/// Per XML 1.0 and C14N rules:
/// - `&` → `&amp;`
/// - `<` → `&lt;`
/// - `>` → `&gt;`
/// - `\r` → `&#xD;` (preserves CR on round-trip; XML parser normalizes CR)
fn write_escaped_text(out: &mut dyn fmt::Write, s: &str, ascii_charrefs: bool) -> fmt::Result {
    // Run-based: bulk-copies unescaped runs instead of a virtual write_char
    // per character (see writer::write_escaped_run_dyn). Byte-identical
    // output to the previous per-character loop.
    crate::writer::write_escaped_run_dyn(out, s, false, ascii_charrefs)
}

/// Write attribute value with XML escaping to a `fmt::Write` sink.
///
/// Per XML 1.0 and C14N rules:
/// - `&` → `&amp;`
/// - `<` → `&lt;`
/// - `>` → `&gt;`
/// - `"` → `&quot;`
/// - `\t` → `&#x9;` (preserves tab; XML parser normalizes to space)
/// - `\n` → `&#xA;` (preserves newline; XML parser normalizes to space)
/// - `\r` → `&#xD;` (preserves CR; XML parser normalizes CR)
fn write_escaped_attr(out: &mut dyn fmt::Write, s: &str, ascii_charrefs: bool) -> fmt::Result {
    // Run-based; see write_escaped_text above.
    crate::writer::write_escaped_run_dyn(out, s, true, ascii_charrefs)
}

#[inline(always)]
fn push_decimal_charref(out: &mut Vec<u8>, ch: char) {
    let mut code = ch as u32;
    let mut digits = [0u8; 10];
    let mut len = 0usize;
    if code == 0 {
        digits[0] = b'0';
        len = 1;
    } else {
        while code > 0 {
            digits[len] = b'0' + (code % 10) as u8;
            code /= 10;
            len += 1;
        }
    }
    out.extend_from_slice(b"&#");
    while len > 0 {
        len -= 1;
        out.push(digits[len]);
    }
    out.push(b';');
}

/// 256-byte L1-resident LUT: 1 iff byte passes through unescaped in XML text.
const TEXT_SAFE_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0x20usize;
    while i < 0x80 {
        t[i] = 1;
        i += 1;
    }
    t[b'\t' as usize] = 1;
    t[b'\n' as usize] = 1;
    t[b'&' as usize] = 0;
    t[b'<' as usize] = 0;
    t[b'>' as usize] = 0;
    t
};

/// 256-byte L1-resident LUT: 1 iff byte passes through unescaped in double-quoted XML attributes.
const ATTR_SAFE_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0x20usize;
    while i < 0x80 {
        t[i] = 1;
        i += 1;
    }
    t[b'&' as usize] = 0;
    t[b'<' as usize] = 0;
    t[b'>' as usize] = 0;
    t[b'"' as usize] = 0;
    t
};

#[inline]
fn flush_if_full<W: std::io::Write>(buf: &mut Vec<u8>, writer: &mut W) -> std::io::Result<()> {
    if buf.len() >= STREAM_CHUNK_FLUSH_BYTES {
        writer.write_all(buf)?;
        buf.clear();
        if buf.capacity() > STREAM_CHUNK_FLUSH_BYTES * 4 {
            *buf = Vec::with_capacity(STREAM_CHUNK_FLUSH_BYTES);
        }
    }
    Ok(())
}

#[inline]
fn split_utf8_at_limit(s: &str, max_bytes: usize) -> (&str, &str) {
    if s.len() <= max_bytes {
        return (s, "");
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        end = s.chars().next().map_or(0, char::len_utf8);
    }
    s.split_at(end)
}

fn write_raw_chunked<W: std::io::Write>(
    buf: &mut Vec<u8>,
    writer: &mut W,
    mut s: &str,
) -> std::io::Result<()> {
    while !s.is_empty() {
        let (part, rest) = split_utf8_at_limit(s, STREAM_MAX_STR_SLICE);
        buf.extend_from_slice(part.as_bytes());
        flush_if_full(buf, writer)?;
        s = rest;
    }
    Ok(())
}

fn write_escaped_chunked<W: std::io::Write>(
    buf: &mut Vec<u8>,
    writer: &mut W,
    mut s: &str,
    is_attr: bool,
    ascii_charrefs: bool,
) -> std::io::Result<()> {
    while !s.is_empty() {
        let (part, rest) = split_utf8_at_limit(s, STREAM_MAX_STR_SLICE);
        let mut fb = FastBuf::new(buf);
        if is_attr {
            if ascii_charrefs {
                unsafe {
                    fb.write_escaped_dispatch::<true, true, false>(part);
                }
            } else {
                unsafe {
                    fb.write_escaped_dispatch::<true, false, false>(part);
                }
            }
        } else if ascii_charrefs {
            unsafe {
                fb.write_escaped_dispatch::<false, true, false>(part);
            }
        } else {
            unsafe {
                fb.write_escaped_dispatch::<false, false, false>(part);
            }
        }
        drop(fb);
        flush_if_full(buf, writer)?;
        s = rest;
    }
    Ok(())
}

/// Bounded-memory `fmt::Write` -> `std::io::Write` bridge used by
/// `write_node_standalone_to_writer` on non-compact / indented / mutable
/// fallbacks. It writes each completed chunk to the sink once the chunk
/// reaches the flush threshold, including any inline ASCII character references.
struct FmtIoBridge<'w, W: std::io::Write> {
    writer: &'w mut W,
    buf: Vec<u8>,
    err: Option<std::io::Error>,
}

impl<'w, W: std::io::Write> FmtIoBridge<'w, W> {
    fn new(writer: &'w mut W) -> Self {
        #[cfg(test)]
        TEST_IO_BRIDGES.with(|n| n.set(n.get() + 1));
        Self {
            writer,
            buf: Vec::with_capacity(STREAM_CHUNK_FLUSH_BYTES),
            err: None,
        }
    }

    fn flush_chunk(&mut self) -> fmt::Result {
        if self.buf.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.writer.write_all(&self.buf) {
            self.err = Some(e);
            self.buf.clear();
            return Err(fmt::Error);
        }
        self.buf.clear();
        Ok(())
    }

    fn emit_str(&mut self, mut s: &str) -> fmt::Result {
        while !s.is_empty() {
            let (part, rest) = split_utf8_at_limit(s, STREAM_MAX_STR_SLICE);
            self.buf.extend_from_slice(part.as_bytes());
            if self.buf.len() >= STREAM_CHUNK_FLUSH_BYTES {
                self.flush_chunk()?;
            }
            s = rest;
        }
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<()> {
        if let Some(e) = self.err.take() {
            return Err(e);
        }
        if !self.buf.is_empty() {
            self.writer.write_all(&self.buf)?;
        }
        Ok(())
    }
}

impl<W: std::io::Write> fmt::Write for FmtIoBridge<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.err.is_some() {
            return Err(fmt::Error);
        }
        self.emit_str(s)
    }
}

/// Register-resident byte writer wrapping `&mut Vec<u8>` to avoid reloading
/// `ptr`/`len`/`cap` and branching on every tiny token (`<`, `>`, `="`, etc.).
struct FastBuf<'b> {
    vec: &'b mut Vec<u8>,
    ptr: *mut u8,
    len: usize,
    cap: usize,
    limit: usize,
}

impl<'b> FastBuf<'b> {
    #[inline(always)]
    fn new(vec: &'b mut Vec<u8>) -> Self {
        let ptr = vec.as_mut_ptr();
        let len = vec.len();
        let cap = vec.capacity();
        FastBuf {
            vec,
            ptr,
            len,
            cap,
            limit: usize::MAX,
        }
    }

    #[inline(always)]
    fn flush(&mut self) {
        // SAFETY: `self.len <= self.cap` and `0..self.len` are initialized.
        unsafe {
            self.vec.set_len(self.len);
        }
    }

    #[inline(always)]
    fn reload(&mut self) {
        self.ptr = self.vec.as_mut_ptr();
        self.len = self.vec.len();
        self.cap = self.vec.capacity();
    }

    #[inline(always)]
    fn ensure(&mut self, extra: usize) {
        if self.cap - self.len < extra {
            self.grow(extra);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, extra: usize) {
        self.flush();
        let additional = extra.max(self.len / 2).max(256);
        if self.limit == usize::MAX {
            self.vec.reserve(additional);
        } else {
            // Capped serialization preflights each token. Clamp speculative
            // growth and avoid Vec::reserve's implicit capacity doubling.
            assert!(extra <= self.limit - self.len);
            self.vec
                .reserve_exact(additional.min(self.limit - self.len));
        }
        self.reload();
    }

    #[inline(always)]
    unsafe fn put_byte(&mut self, b: u8) {
        *self.ptr.add(self.len) = b;
        self.len += 1;
    }

    #[inline(always)]
    unsafe fn put_bytes(&mut self, s: &[u8]) {
        std::ptr::copy_nonoverlapping(s.as_ptr(), self.ptr.add(self.len), s.len());
        self.len += s.len();
    }

    #[inline(always)]
    unsafe fn put_decimal_charref(&mut self, ch: char) {
        let mut n = ch as u32;
        let mut digits = [0u8; 10];
        let mut idx = 10usize;
        while n > 0 {
            idx -= 1;
            digits[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        let dlen = 10 - idx;
        self.ensure(dlen + 3);
        self.put_byte(b'&');
        self.put_byte(b'#');
        self.put_bytes(&digits[idx..10]);
        self.put_byte(b';');
    }

    #[inline(always)]
    unsafe fn write_escaped_dispatch<
        const IS_ATTR: bool,
        const ASCII: bool,
        const USE_AVX2: bool,
    >(
        &mut self,
        s: &str,
    ) {
        #[cfg(target_arch = "x86_64")]
        if USE_AVX2 {
            self.write_escaped_avx2::<IS_ATTR, ASCII>(s);
            return;
        }
        self.write_escaped_scalar::<IS_ATTR, ASCII>(s);
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn write_escaped_avx2<const IS_ATTR: bool, const ASCII: bool>(&mut self, s: &str) {
        use std::arch::x86_64::*;

        let bytes = s.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return;
        }
        let lut = if IS_ATTR {
            &ATTR_SAFE_LUT
        } else {
            &TEXT_SAFE_LUT
        };
        let mut i = 0usize;
        loop {
            let start = i;
            if len - i >= 32 {
                let v_20 = _mm256_set1_epi8(0x20);
                let v_amp = _mm256_set1_epi8(b'&' as i8);
                let v_lt = _mm256_set1_epi8(b'<' as i8);
                let v_gt = _mm256_set1_epi8(b'>' as i8);
                if IS_ATTR {
                    let v_quot = _mm256_set1_epi8(b'"' as i8);
                    while i + 32 <= len {
                        let chunk = _mm256_loadu_si256(bytes.as_ptr().add(i) as *const __m256i);
                        let lt_20 = _mm256_cmpgt_epi8(v_20, chunk);
                        let delims = _mm256_or_si256(
                            _mm256_or_si256(
                                _mm256_cmpeq_epi8(chunk, v_amp),
                                _mm256_cmpeq_epi8(chunk, v_lt),
                            ),
                            _mm256_or_si256(
                                _mm256_cmpeq_epi8(chunk, v_gt),
                                _mm256_cmpeq_epi8(chunk, v_quot),
                            ),
                        );
                        let mask = _mm256_movemask_epi8(_mm256_or_si256(lt_20, delims)) as u32;
                        if mask != 0 {
                            i += mask.trailing_zeros() as usize;
                            break;
                        }
                        i += 32;
                    }
                } else {
                    let v_tab = _mm256_set1_epi8(0x09);
                    let v_lf = _mm256_set1_epi8(0x0A);
                    while i + 64 <= len {
                        let c0 = _mm256_loadu_si256(bytes.as_ptr().add(i) as *const __m256i);
                        let c1 = _mm256_loadu_si256(bytes.as_ptr().add(i + 32) as *const __m256i);
                        let lt0 = _mm256_cmpgt_epi8(v_20, c0);
                        let a0 = _mm256_or_si256(
                            _mm256_cmpeq_epi8(c0, v_tab),
                            _mm256_cmpeq_epi8(c0, v_lf),
                        );
                        let bad0 = _mm256_or_si256(
                            _mm256_andnot_si256(a0, lt0),
                            _mm256_or_si256(
                                _mm256_or_si256(
                                    _mm256_cmpeq_epi8(c0, v_amp),
                                    _mm256_cmpeq_epi8(c0, v_lt),
                                ),
                                _mm256_cmpeq_epi8(c0, v_gt),
                            ),
                        );
                        let lt1 = _mm256_cmpgt_epi8(v_20, c1);
                        let a1 = _mm256_or_si256(
                            _mm256_cmpeq_epi8(c1, v_tab),
                            _mm256_cmpeq_epi8(c1, v_lf),
                        );
                        let bad1 = _mm256_or_si256(
                            _mm256_andnot_si256(a1, lt1),
                            _mm256_or_si256(
                                _mm256_or_si256(
                                    _mm256_cmpeq_epi8(c1, v_amp),
                                    _mm256_cmpeq_epi8(c1, v_lt),
                                ),
                                _mm256_cmpeq_epi8(c1, v_gt),
                            ),
                        );
                        if _mm256_movemask_epi8(_mm256_or_si256(bad0, bad1)) == 0 {
                            i += 64;
                            continue;
                        }
                        let m0 = _mm256_movemask_epi8(bad0) as u32;
                        if m0 != 0 {
                            i += m0.trailing_zeros() as usize;
                        } else {
                            let m1 = _mm256_movemask_epi8(bad1) as u32;
                            i += 32 + m1.trailing_zeros() as usize;
                        }
                        break;
                    }
                    while i + 32 <= len {
                        let chunk = _mm256_loadu_si256(bytes.as_ptr().add(i) as *const __m256i);
                        let lt_20 = _mm256_cmpgt_epi8(v_20, chunk);
                        let allowed = _mm256_or_si256(
                            _mm256_cmpeq_epi8(chunk, v_tab),
                            _mm256_cmpeq_epi8(chunk, v_lf),
                        );
                        let bad = _mm256_andnot_si256(allowed, lt_20);
                        let delims = _mm256_or_si256(
                            _mm256_or_si256(
                                _mm256_cmpeq_epi8(chunk, v_amp),
                                _mm256_cmpeq_epi8(chunk, v_lt),
                            ),
                            _mm256_cmpeq_epi8(chunk, v_gt),
                        );
                        let mask = _mm256_movemask_epi8(_mm256_or_si256(bad, delims)) as u32;
                        if mask != 0 {
                            i += mask.trailing_zeros() as usize;
                            break;
                        }
                        i += 32;
                    }
                }
            }
            while i < len && *lut.get_unchecked(*bytes.get_unchecked(i) as usize) != 0 {
                i += 1;
            }
            if i > start {
                let run = i - start;
                self.ensure(run);
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr().add(start),
                    self.ptr.add(self.len),
                    run,
                );
                self.len += run;
            }
            if i >= len {
                break;
            }
            i = self.write_escaped_special::<IS_ATTR, ASCII>(s, bytes, i);
        }
    }

    #[inline(always)]
    unsafe fn write_escaped_scalar<const IS_ATTR: bool, const ASCII: bool>(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return;
        }
        let lut = if IS_ATTR {
            &ATTR_SAFE_LUT
        } else {
            &TEXT_SAFE_LUT
        };
        let mut i = 0usize;
        loop {
            let start = i;
            while i < len && *lut.get_unchecked(*bytes.get_unchecked(i) as usize) != 0 {
                i += 1;
            }
            if i > start {
                let run = i - start;
                self.ensure(run);
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr().add(start),
                    self.ptr.add(self.len),
                    run,
                );
                self.len += run;
            }
            if i >= len {
                break;
            }
            i = self.write_escaped_special::<IS_ATTR, ASCII>(s, bytes, i);
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn write_escaped_special<const IS_ATTR: bool, const ASCII: bool>(
        &mut self,
        s: &str,
        bytes: &[u8],
        i: usize,
    ) -> usize {
        let b = *bytes.get_unchecked(i);
        if b >= 0x80 {
            let ch = s[i..].chars().next().unwrap();
            let n = ch.len_utf8();
            let valid = crate::parser::is_xml_char(ch);
            if ASCII {
                self.put_decimal_charref(if valid { ch } else { '\u{FFFD}' });
            } else if valid {
                self.ensure(n);
                self.put_bytes(&bytes[i..i + n]);
            } else {
                self.ensure(3);
                self.put_bytes("\u{FFFD}".as_bytes());
            }
            i + n
        } else {
            self.ensure(6);
            match b {
                b'&' => self.put_bytes(b"&amp;"),
                b'<' => self.put_bytes(b"&lt;"),
                b'>' => self.put_bytes(b"&gt;"),
                b'\r' => self.put_bytes(b"&#xD;"),
                b'"' if IS_ATTR => self.put_bytes(b"&quot;"),
                b'\t' if IS_ATTR => self.put_bytes(b"&#x9;"),
                b'\n' if IS_ATTR => self.put_bytes(b"&#xA;"),
                _ => {
                    if ASCII {
                        self.put_decimal_charref('\u{FFFD}');
                    } else {
                        self.put_bytes("\u{FFFD}".as_bytes());
                    }
                }
            }
            i + 1
        }
    }
}

impl Drop for FastBuf<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.flush();
    }
}

fn subtree_has_min_nodes(t: &CompactTree<'_>, root: u32, minimum: usize) -> bool {
    if let Some(end) = t.subtree_end(root as usize) {
        return end - root as usize >= minimum;
    }
    let mut node = root;
    for _ in 1..minimum {
        let child = t.nodes[node as usize].first_child;
        if child != IDX_NONE {
            node = child;
            continue;
        }
        loop {
            if node == root {
                return false;
            }
            let n = t.nodes[node as usize];
            if n.next_sibling != IDX_NONE {
                node = n.next_sibling;
                break;
            }
            node = n.parent;
        }
    }
    true
}

/// Returns `true` when `raw` (with precomputed `colon` offset or `COLON_NONE`)
/// is a valid XML QName (`NCName` or `NCName:NCName`).
#[inline]
fn is_valid_compact_qname(raw: &str, colon: usize) -> bool {
    if colon == COLON_NONE as usize {
        crate::writer::is_valid_xml_qname(raw)
    } else {
        crate::writer::is_valid_xml_ncname(&raw[..colon])
            && crate::writer::is_valid_xml_ncname(&raw[colon + 1..])
    }
}

/// Returns `true` iff compact element `n` can be serialized directly without
/// delegating to `write_node_to`:
/// - its element name does not use the reserved `xmlns:` prefix,
/// - its element name is a valid XML QName, and
/// - every attribute name is a valid XML QName (preventing invalid QNames and
///   duplicate sanitized attribute names from being emitted).
#[inline]
fn compact_elem_can_fast_write(t: &CompactTree<'_>, n: CompactNode, input: &str) -> bool {
    let raw_name = t.elem_raw_name(n, input);
    let colon = n.elem_colon_off();
    if colon == 5 && raw_name.starts_with("xmlns:") {
        return false;
    }
    if !is_valid_compact_qname(raw_name, colon as usize) {
        return false;
    }
    for &a in t.elem_attrs(n) {
        let a_raw = a.raw_name_in(input, &t.owned_strings, t.edit_str());
        let a_col = a.colon_off();
        let a_col_usize = if a_col == 0xFF {
            COLON_NONE as usize
        } else {
            a_col as usize
        };
        if !is_valid_compact_qname(a_raw, a_col_usize) {
            return false;
        }
    }
    true
}

/// Write XML-escaped text or attribute bytes directly into `out`, using SIMD
/// run scanning and optional inline ASCII decimal character references.
#[inline]
fn write_escaped_bytes(out: &mut Vec<u8>, s: &str, is_attr: bool, ascii_charrefs: bool) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let run = crate::simd::scan_escape_run(&bytes[i..], is_attr);
        if run > 0 {
            out.extend_from_slice(&bytes[i..i + run]);
            i += run;
            if i >= bytes.len() {
                break;
            }
        }
        let b = bytes[i];
        if b >= 0x80 {
            let ch = s[i..].chars().next().unwrap();
            let n = ch.len_utf8();
            let valid = crate::parser::is_xml_char(ch);
            if ascii_charrefs {
                push_decimal_charref(out, if valid { ch } else { '\u{FFFD}' });
            } else if valid {
                out.extend_from_slice(&bytes[i..i + n]);
            } else {
                out.extend_from_slice("\u{FFFD}".as_bytes());
            }
            i += n;
        } else {
            match b {
                b'&' => out.extend_from_slice(b"&amp;"),
                b'<' => out.extend_from_slice(b"&lt;"),
                b'>' => out.extend_from_slice(b"&gt;"),
                b'\r' => out.extend_from_slice(b"&#xD;"),
                b'"' if is_attr => out.extend_from_slice(b"&quot;"),
                b'\t' if is_attr => out.extend_from_slice(b"&#x9;"),
                b'\n' if is_attr => out.extend_from_slice(b"&#xA;"),
                _ => {
                    if ascii_charrefs {
                        push_decimal_charref(out, '\u{FFFD}');
                    } else {
                        out.extend_from_slice("\u{FFFD}".as_bytes());
                    }
                }
            }
            i += 1;
        }
    }
}

/// Adapter that allows writing to an `io::Write` via the `fmt::Write` trait.
struct IoWriteAdapter<'w> {
    inner: &'w mut dyn std::io::Write,
}

impl<'w> fmt::Write for IoWriteAdapter<'w> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.inner.write_all(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

#[cfg(test)]
mod dom_tests {
    use super::*;
    use crate::parser::Parser;

    /// `prepare_xpath()` refreshes the document-order index after a mutation, so
    /// a node appended following an earlier `prepare_xpath()` gets a valid
    /// position once re-prepared (the cache is not a one-shot no-op).
    #[test]
    fn prepare_xpath_reindexes_after_mutation() {
        let mut doc = Parser::new().parse("<r><a/></r>").unwrap();
        doc.prepare_xpath();

        // Append a new element; before re-preparation it has no order entry
        // (the index Vec predates the node).
        let r = doc.first_child(doc.root).unwrap();
        let b = doc.create_element(QName::local("b"));
        doc.append_child(r, b);
        assert_eq!(doc.doc_order_at(b), u32::MAX, "new node not yet indexed");

        // Re-preparing must refresh the index so the new node is ordered.
        doc.prepare_xpath();
        assert_ne!(
            doc.doc_order_at(b),
            u32::MAX,
            "re-prepare did not reindex the appended node"
        );
    }

    /// Repeated mutate -> `prepare_xpath()` rounds must not grow the arena
    /// beyond the genuinely new nodes: the virtual attribute nodes of the
    /// previous generation are recycled through `attr_node_pool`, not
    /// orphaned. Without recycling, a mutate/query loop (pyFF's
    /// `set_entity_attributes` pattern) appends a full fresh attribute-node
    /// set per round and the arena grows quadratically until OOM.
    #[test]
    fn prepare_xpath_recycles_attribute_nodes() {
        let mut doc = Parser::new()
            .parse(r#"<r a="1" b="2"><c d="3"/></r>"#)
            .unwrap();
        doc.prepare_xpath();
        let baseline = doc.node_count();
        let r = doc.first_child(doc.root).unwrap();
        for i in 0..100 {
            // Each round: one real new element (arena +1), then re-prepare.
            // The three attribute nodes (a, b, d) must reuse their slots.
            let e = doc.create_element(QName::local("x"));
            doc.append_child(r, e);
            doc.prepare_xpath();
            assert_eq!(
                doc.node_count(),
                baseline + i + 1,
                "arena grew beyond the real nodes added (attribute nodes leaked)"
            );
        }
    }

    /// An attribute `NodeId` cached before an unrelated mutation must still
    /// denote the same attribute after re-preparation: elements whose
    /// attribute count is unchanged keep their exact slot set, so recycling
    /// cannot silently alias the handle to a different element's attribute
    /// (previously `<c public>`'s handle could end up reading `<r secret>`).
    #[test]
    fn prepare_xpath_keeps_attribute_node_ids_stable() {
        let mut doc = Parser::new()
            .parse(r#"<r secret="TOPSECRET"><c public="hello"/></r>"#)
            .unwrap();
        doc.prepare_xpath();
        let r = doc.first_child(doc.root()).unwrap();
        let c = doc.first_child(r).unwrap();
        let cached = doc.get_attribute_nodes(c)[0];

        // Unrelated mutation (no attribute changes on c), then re-prepare.
        let e = doc.create_element(QName::local("x"));
        doc.append_child(r, e);
        doc.prepare_xpath();

        assert_eq!(doc.get_attribute_nodes(c), &[cached]);
        match doc.node_kind(cached) {
            Some(NodeKind::Attribute(name, value)) => {
                assert_eq!(name.local_name, "public");
                assert_eq!(value, "hello");
            }
            other => panic!("expected attribute node, got {:?}", other),
        }

        // Changing c's attribute *count* invalidates its handles (documented);
        // the old slot is recycled, not leaked, and the new set is coherent.
        doc.element_mut(c)
            .unwrap()
            .set_attribute(QName::local("extra"), Cow::Borrowed("1"));
        doc.prepare_xpath();
        let ids = doc.get_attribute_nodes(c);
        assert_eq!(ids.len(), 2);
        for &id in ids {
            assert!(matches!(doc.node_kind(id), Some(NodeKind::Attribute(..))));
        }
    }

    /// Virtual attribute nodes carry `parent = Some(owner)` but live in no
    /// child list, so tree mutators must reject them: previously
    /// `append_child`/`detach`/`remove_child`/`insert_before`/`insert_after`/
    /// `replace_child` interpreted an attribute node's empty sibling links as
    /// "only child" and silently wiped the owner element's real child list
    /// (`<r a="1"><c b="2"/><tail/></r>` serialized as `<r a="1"/>` after
    /// `append_child(c, attr_of_r)`). All such calls are now no-ops.
    #[test]
    fn tree_mutators_reject_virtual_attribute_nodes() {
        let src = r#"<r a="1"><c b="2"/><tail/></r>"#;
        let mut doc = Parser::new().parse(src).unwrap();
        doc.prepare_xpath();
        let r = doc.first_child(doc.root()).unwrap();
        let c = doc.first_child(r).unwrap();
        let attr = doc.get_attribute_nodes(r)[0];
        let orphan = doc.create_element(QName::local("x"));

        doc.append_child(c, attr);
        doc.detach(attr);
        doc.remove_child(r, attr);
        doc.insert_before(r, orphan, attr);
        doc.insert_after(r, orphan, attr);
        doc.replace_child(r, orphan, attr);

        // The tree is untouched: both children of <r> survive, the attribute
        // node still belongs to its owner, and nothing was spliced in.
        assert_eq!(doc.to_xml(), src);
        assert_eq!(doc.children(r).len(), 2);
        assert_eq!(doc.parent(attr), Some(r));
        assert_eq!(doc.parent(orphan), None);
        assert!(matches!(
            doc.node_kind(attr),
            Some(NodeKind::Attribute(name, value))
                if name.local_name == "a" && value == "1"
        ));

        // The document root is equally non-reparentable.
        let root = doc.root();
        doc.append_child(c, root);
        assert_eq!(doc.parent(root), None);
        assert_eq!(doc.to_xml(), src);
    }

    /// `import_subtree` deep-copies an element subtree (name, namespace
    /// declarations, attributes, nested text/children) from one document into
    /// another, producing an independent, attachable node.
    #[test]
    fn import_subtree_deep_copies_across_documents() {
        let src = Parser::new()
            .parse(r#"<m:Root xmlns:m="urn:m"><m:Child a="1">hi<m:Leaf/></m:Child></m:Root>"#)
            .unwrap();
        let src_root = src.document_element().unwrap();
        let src_child = src.first_child(src_root).unwrap();

        let mut dst = Parser::new().parse("<dst/>").unwrap();
        let dst_root = dst.document_element().unwrap();

        let imported = dst
            .import_subtree(&src, src_child)
            .expect("element subtree should import");
        dst.append_child(dst_root, imported);

        // The cloned subtree serializes with its name, namespace, attribute and
        // descendants intact under the destination root.
        let out = dst.to_xml();
        assert!(
            out.contains(r#"<m:Child"#)
                && out.contains(r#"a="1""#)
                && out.contains("hi")
                && out.contains("<m:Leaf"),
            "unexpected import output: {out}"
        );

        // The copy is independent: mutating the destination subtree must not be
        // visible through the source document.
        if let Some(NodeKind::Element(e)) = dst.node_kind_mut(imported) {
            e.set_attribute(QName::local("a"), Cow::Borrowed("2"));
        }
        assert_eq!(
            src.get_attribute(src_child, "a"),
            Some("1"),
            "source must be untouched by destination mutation"
        );
    }

    #[test]
    fn replace_tree_from_preserves_root_id_and_detaches_old_descendants() {
        let mut dst = crate::parse("<old><child/></old>").unwrap().into_static();
        let old_root = dst.document_element().unwrap();
        let old_child = dst.children(old_root)[0];
        dst.prepare_xpath();

        let src =
            crate::parse(r#"<?xml version="1.0"?><!DOCTYPE new><new><value>42</value></new>"#)
                .unwrap();
        dst.replace_tree_from(&src);

        assert_eq!(dst.document_element(), Some(old_root));
        assert_eq!(dst.parent(old_root), Some(dst.root()));
        assert_eq!(dst.parent(old_child), None);
        assert_eq!(dst.element(old_root).unwrap().name.local_name, "new");
        assert_eq!(
            dst.to_xml(),
            r#"<?xml version="1.0"?><new><value>42</value></new>"#
        );
        assert_eq!(dst.doctype.as_deref(), Some("<!DOCTYPE new>"));

        assert_eq!(dst.node_range(old_root), None);

        // Replacement invalidates the old XPath caches and rebuilding them
        // indexes only the newly attached tree.
        dst.prepare_xpath();
        assert_eq!(dst.parent(old_root), Some(dst.root()));
    }

    /// Without a mutation, a second `prepare_xpath()` is a no-op: it does not
    /// rebuild the caches (no extra virtual attribute nodes are allocated),
    /// preserving the build-once cost of the document-order index.
    #[test]
    fn prepare_xpath_is_idempotent_without_mutation() {
        let mut doc = Parser::new().parse(r#"<r x="1"><a y="2"/></r>"#).unwrap();
        doc.prepare_xpath();
        let nodes_after_first = doc.node_count();

        // No mutation in between -> the second call must short-circuit.
        doc.prepare_xpath();
        assert_eq!(
            doc.node_count(),
            nodes_after_first,
            "redundant prepare_xpath rebuilt the caches (allocated more attribute nodes)"
        );
    }

    #[test]
    fn import_subtree_prepend_preserves_inherited_namespaces() {
        // 1. Compact-to-compact prepend of a prefixed element whose binding is
        //    declared on an ancestor outside the copied subtree.
        let src =
            Parser::new()
                .parse(r#"<root xmlns:ds="urn:signature"><ds:Signature><ds:SignedInfo/></ds:Signature></root>"#)
                .unwrap();
        let src_root = src.document_element().unwrap();
        let sig_id = src.first_child(src_root).unwrap();

        let mut dst = Parser::new().parse("<dst><body/></dst>").unwrap();
        let dst_root = dst.document_element().unwrap();
        let imported = dst.import_subtree_prepend(&src, sig_id, dst_root).unwrap();

        assert!(dst.is_compact());
        assert!(!dst.can_have_bare_name_under_default_ns());
        assert_eq!(dst.first_child(dst_root), Some(imported));

        let xml = dst.to_xml();
        assert_eq!(
            xml,
            r#"<dst><ds:Signature xmlns:ds="urn:signature"><ds:SignedInfo/></ds:Signature><body/></dst>"#
        );
        let reparsed = Parser::new().parse(&xml).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        let rp_sig = reparsed.first_child(rp_root).unwrap();
        assert_eq!(
            reparsed
                .element(rp_sig)
                .unwrap()
                .name
                .namespace_uri
                .as_deref(),
            Some("urn:signature")
        );

        // 2. Nearest ancestor binding wins when shadowed across multiple ancestors.
        let shadowed_src = Parser::new()
            .parse(
                r#"<outer xmlns:ds="urn:outer"><mid xmlns:ds="urn:inner"><ds:Sig/></mid></outer>"#,
            )
            .unwrap();
        let mid = shadowed_src
            .first_child(shadowed_src.document_element().unwrap())
            .unwrap();
        let inner_sig = shadowed_src.first_child(mid).unwrap();
        let mut dst2 = Parser::new().parse("<dst/>").unwrap();
        let dst2_root = dst2.document_element().unwrap();
        dst2.import_subtree_prepend(&shadowed_src, inner_sig, dst2_root)
            .unwrap();
        assert_eq!(
            dst2.to_xml(),
            r#"<dst><ds:Sig xmlns:ds="urn:inner"/></dst>"#
        );

        // 3. Inherited default namespace from source overrides destination's default namespace.
        let def_src = Parser::new()
            .parse(r#"<root xmlns="urn:src"><child/></root>"#)
            .unwrap();
        let def_child = def_src
            .first_child(def_src.document_element().unwrap())
            .unwrap();
        let mut dst3 = Parser::new()
            .parse(r#"<dst xmlns="urn:dst"><existing/></dst>"#)
            .unwrap();
        let dst3_root = dst3.document_element().unwrap();
        dst3.import_subtree_prepend(&def_src, def_child, dst3_root)
            .unwrap();
        assert!(dst3.is_compact());
        assert!(!dst3.can_have_bare_name_under_default_ns());
        assert_eq!(
            dst3.to_xml(),
            r#"<dst xmlns="urn:dst"><child xmlns="urn:src"/><existing/></dst>"#
        );

        // 4. Mutable fallback also preserves inherited namespace bindings.
        let mut dst_mut = Document::new();
        let m_root = dst_mut.create_element(QName::local("dst"));
        dst_mut.append_child(dst_mut.root(), m_root);
        dst_mut
            .import_subtree_prepend(&src, sig_id, m_root)
            .unwrap();
        let mut_xml = dst_mut.to_xml();
        let reparsed_mut = Parser::new().parse(&mut_xml).unwrap();
        let rp_m_sig = reparsed_mut
            .first_child(reparsed_mut.document_element().unwrap())
            .unwrap();
        assert_eq!(
            reparsed_mut
                .element(rp_m_sig)
                .unwrap()
                .name
                .namespace_uri
                .as_deref(),
            Some("urn:signature")
        );
    }

    #[test]
    fn compact_import_accumulates_misc_kinds_only_from_copied_nodes() {
        let src = Parser::new()
            .parse(r#"<s><!--outside--><?pi outside?><a/><c><![CDATA[in]]><!--inside--></c></s>"#)
            .unwrap();
        let src_root = src.document_element().unwrap();
        let children = src.children(src_root);
        let a_id = children[2]; // <a/>
        let c_id = children[3]; // <c>...</c>

        // Importing <a/> via prepend must NOT copy comment/PI/CDATA bits from siblings.
        let mut dst = Parser::new().parse("<dst/>").unwrap();
        let dst_root = dst.document_element().unwrap();
        dst.import_subtree_prepend(&src, a_id, dst_root).unwrap();
        assert!(dst.is_compact());
        assert!(!dst.has_any_misc_kind(true, false, false));
        assert!(!dst.has_any_misc_kind(false, true, false));
        assert!(!dst.has_any_misc_kind(false, false, true));
        assert!(!dst.has_any_misc_kind(true, true, true));

        // Cloning <a/> as a standalone compact document also keeps misc mask empty.
        let (cloned_a, _) = src.clone_subtree_as_document(a_id, false).unwrap();
        assert!(cloned_a.is_compact());
        assert!(!cloned_a.has_any_misc_kind(true, true, true));

        // Importing <c> accumulates only the comment + CDATA bits inside <c>, not the outside PI.
        let mut dst2 = Parser::new().parse("<dst/>").unwrap();
        let dst2_root = dst2.document_element().unwrap();
        dst2.import_subtree_with_ns(&src, c_id, false, Some(dst2_root))
            .unwrap();
        assert!(dst2.is_compact());
        assert!(dst2.has_any_misc_kind(true, false, false));
        assert!(!dst2.has_any_misc_kind(false, true, false));
        assert!(dst2.has_any_misc_kind(false, false, true));
    }

    #[test]
    fn compact_import_invalidates_compact_serializable_only_on_default_ns_conflict() {
        // 1. No active default namespace on destination: prepending `<item/>`
        //    into `<root><a/></root>` keeps the compact serialization fast path.
        let item_doc = Parser::new().parse("<item/>").unwrap();
        let item_id = item_doc.document_element().unwrap();
        let mut dst_plain = Parser::new().parse("<root><a/></root>").unwrap();
        let dst_plain_root = dst_plain.document_element().unwrap();
        dst_plain
            .import_subtree_prepend(&item_doc, item_id, dst_plain_root)
            .unwrap();
        assert!(dst_plain.is_compact());
        assert!(!dst_plain.can_have_bare_name_under_default_ns());
        assert_eq!(dst_plain.to_xml(), "<root><item/><a/></root>");

        // 2. Destination has a default namespace, but imported subtree has only
        //    prefixed elements (e.g. `<ds:Signature>`): no conflict, fast path stays enabled.
        let sig_doc = Parser::new()
            .parse(r#"<ds:Signature xmlns:ds="urn:dsig"><ds:SignedInfo/></ds:Signature>"#)
            .unwrap();
        let sig_id = sig_doc.document_element().unwrap();
        let mut dst_saml = Parser::new()
            .parse(r#"<EntitiesDescriptor xmlns="urn:saml"><Entity/></EntitiesDescriptor>"#)
            .unwrap();
        let dst_saml_root = dst_saml.document_element().unwrap();
        dst_saml
            .import_subtree_prepend(&sig_doc, sig_id, dst_saml_root)
            .unwrap();
        assert!(dst_saml.is_compact());
        assert!(!dst_saml.can_have_bare_name_under_default_ns());
        assert_eq!(
            dst_saml.to_xml(),
            r#"<EntitiesDescriptor xmlns="urn:saml"><ds:Signature xmlns:ds="urn:dsig"><ds:SignedInfo/></ds:Signature><Entity/></EntitiesDescriptor>"#
        );

        // 3. Actual default-namespace conflict: destination has `xmlns="urn:dst"`
        //    and imported `<item/>` is unprefixed with no namespace. Compact
        //    serialization is invalidated so `to_xml()` synthesizes `xmlns=""`.
        let mut dst_conflict = Parser::new()
            .parse(r#"<root xmlns="urn:dst"><a/></root>"#)
            .unwrap();
        let dst_conflict_root = dst_conflict.document_element().unwrap();
        dst_conflict
            .import_subtree_prepend(&item_doc, item_id, dst_conflict_root)
            .unwrap();
        assert!(dst_conflict.is_compact());
        assert!(dst_conflict.can_have_bare_name_under_default_ns());
        let conflict_xml = dst_conflict.to_xml();
        assert_eq!(
            conflict_xml,
            r#"<root xmlns="urn:dst"><item xmlns=""/><a/></root>"#
        );

        let reparsed = Parser::new().parse(&conflict_xml).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        let rp_children = reparsed.children(rp_root);
        assert_eq!(
            reparsed.element(rp_children[0]).unwrap().name.namespace_uri,
            None
        );
        assert_eq!(
            reparsed
                .element(rp_children[1])
                .unwrap()
                .name
                .namespace_uri
                .as_deref(),
            Some("urn:dst")
        );
    }

    #[test]
    fn compact_import_invalidates_compact_serializable_on_unprefixed_ns_and_attr_mismatch() {
        // 1. Unprefixed element in `urn:src` imported without inherited ns into
        //    `<root xmlns="urn:dst"/>` must disable direct compact serialization
        //    so `to_xml()` emits `xmlns="urn:src"` instead of silently changing
        //    its namespace to `urn:dst`.
        let src = Parser::new()
            .parse(r#"<s xmlns="urn:src"><item/></s>"#)
            .unwrap();
        let src_item = src.first_child(src.document_element().unwrap()).unwrap();
        let mut dst = Parser::new().parse(r#"<root xmlns="urn:dst"/>"#).unwrap();
        let dst_root = dst.document_element().unwrap();
        dst.import_subtree_with_ns(&src, src_item, false, Some(dst_root))
            .unwrap();
        assert!(dst.is_compact());
        assert!(dst.can_have_bare_name_under_default_ns());
        let xml = dst.to_xml();
        assert_eq!(
            xml,
            r#"<root xmlns="urn:dst"><item xmlns="urn:src"/></root>"#
        );
        let reparsed = Parser::new().parse(&xml).unwrap();
        let rp_item = reparsed
            .first_child(reparsed.document_element().unwrap())
            .unwrap();
        assert_eq!(
            reparsed
                .element(rp_item)
                .unwrap()
                .name
                .namespace_uri
                .as_deref(),
            Some("urn:src")
        );

        // 2. Same default namespace on source and destination needs no repair
        //    and preserves the compact serialization fast path.
        let mut dst_same = Parser::new().parse(r#"<root xmlns="urn:src"/>"#).unwrap();
        let dst_same_root = dst_same.document_element().unwrap();
        dst_same
            .import_subtree_with_ns(&src, src_item, false, Some(dst_same_root))
            .unwrap();
        assert!(dst_same.is_compact());
        assert!(!dst_same.can_have_bare_name_under_default_ns());
        assert_eq!(dst_same.to_xml(), r#"<root xmlns="urn:src"><item/></root>"#);

        // 3. Imported element carrying a namespaced attribute whose prefix was
        //    declared on a source ancestor (not copied when `inherit_ns=false`)
        //    disables direct serialization so `to_xml()` redeclares the prefix.
        let attr_src = Parser::new()
            .parse(r#"<s xmlns:p="urn:p"><item p:a="1"/></s>"#)
            .unwrap();
        let attr_item = attr_src
            .first_child(attr_src.document_element().unwrap())
            .unwrap();
        let mut dst_plain = Parser::new().parse("<root/>").unwrap();
        let dst_plain_root = dst_plain.document_element().unwrap();
        dst_plain
            .import_subtree_with_ns(&attr_src, attr_item, false, Some(dst_plain_root))
            .unwrap();
        assert!(dst_plain.is_compact());
        assert!(dst_plain.can_have_bare_name_under_default_ns());
        assert_eq!(
            dst_plain.to_xml(),
            r#"<root><item xmlns:p="urn:p" p:a="1"/></root>"#
        );

        // 4. `create_compact_root_element` with an unbound prefix or forbidden
        //    reserved declaration disables direct compact serialization.
        let unbound = Document::create_compact_root_element("r", Some("urn:p"), Some("p"), &[]);
        assert!(unbound.is_compact());
        assert!(unbound.can_have_bare_name_under_default_ns());
        assert_eq!(unbound.to_xml(), r#"<p:r xmlns:p="urn:p"/>"#);

        let reserved = Document::create_compact_root_element(
            "r",
            None,
            None,
            &[("p", crate::namespace::XMLNS_NAMESPACE)],
        );
        assert!(reserved.is_compact());
        assert!(reserved.can_have_bare_name_under_default_ns());
        assert_eq!(reserved.to_xml(), "<r/>");
    }

    #[test]
    fn compact_import_large_shared_namespace_uri_caches_char_validity() {
        // 2,000 elements + attributes sharing a 256 KiB namespace URI:
        // `subtree_needs_ns_repair` must cache XML-char validity per interned
        // namespace ID so importing validates the URI once rather than once per
        // element/attribute.
        let big_uri = format!("urn:{}", "a".repeat(256 * 1024));
        let mut src_xml = String::with_capacity(big_uri.len() + 2_000 * 32);
        src_xml.push_str(r#"<s xmlns:p=""#);
        src_xml.push_str(&big_uri);
        src_xml.push_str(r#""><wrap>"#);
        for i in 0..2_000usize {
            use std::fmt::Write;
            let _ = write!(src_xml, r#"<p:e p:k="{i}"/>"#);
        }
        src_xml.push_str("</wrap></s>");

        let src = Parser::new().parse(&src_xml).unwrap();
        let wrap = src.first_child(src.document_element().unwrap()).unwrap();
        let mut dst = Parser::new().parse("<dst><tail/></dst>").unwrap();
        let dst_root = dst.document_element().unwrap();
        let imported = dst.import_subtree_prepend(&src, wrap, dst_root).unwrap();
        assert!(dst.is_compact());
        assert!(!dst.can_have_bare_name_under_default_ns());
        assert_eq!(dst.first_child(dst_root), Some(imported));

        // A shared namespace URI containing an XML-forbidden character still
        // invalidates `compact_serializable` when checked via the cache.
        let bad = Document::create_compact_root_element(
            "r",
            Some("urn:bad\0uri"),
            Some("p"),
            &[("p", "urn:bad\0uri")],
        );
        assert!(bad.is_compact());
        assert!(bad.can_have_bare_name_under_default_ns());
    }

    #[test]
    fn compact_import_many_root_namespace_decls_stays_linear() {
        use std::fmt::Write;

        let n = 10_000usize;
        let mut src_xml = String::with_capacity(n * 32);
        src_xml.push_str("<s");
        for i in 0..n {
            let _ = write!(src_xml, r#" xmlns:p{i:05}="urn:n{}""#, i % 64);
        }
        src_xml.push_str("><p00000:c p09999:k=\"1\"/></s>");

        let src = Parser::new().parse(&src_xml).unwrap();
        assert!(src.is_compact());
        let src_root = src.document_element().unwrap();
        let mut dst = Parser::new().parse("<dst/>").unwrap();
        let dst_root = dst.document_element().unwrap();
        dst.import_subtree_prepend(&src, src_root, dst_root)
            .unwrap();
        assert!(dst.is_compact());
        assert!(!dst.can_have_bare_name_under_default_ns());

        // Duplicate declarations on a compact root still invalidate compact serialization.
        let dup = Document::create_compact_root_element(
            "r",
            None,
            None,
            &[("p", "urn:a"), ("p", "urn:b")],
        );
        assert!(dup.is_compact());
        assert!(dup.can_have_bare_name_under_default_ns());
    }

    #[test]
    fn import_subtree_rejects_invalid_parent_without_mutating_or_promoting() {
        // Regression for PR #80 round 8: an invalid `parent` (out-of-range,
        // leaf node, or virtual attribute node) must return `None` without
        // mutating the destination or promoting a compact tree to `Mutable`.
        let src_compact = Parser::new()
            .parse(r#"<src xmlns:p="urn:p"><p:item/></src>"#)
            .unwrap();
        let src_item = src_compact
            .first_child(src_compact.document_element().unwrap())
            .unwrap();

        let mut src_mut = Document::new();
        let sm_root = src_mut.create_element(QName::local("m"));
        src_mut.append_child(src_mut.root(), sm_root);

        let mut dst = Parser::new().parse(r#"<dst a="1">hello</dst>"#).unwrap();
        assert!(dst.is_compact());
        let before_xml = dst.to_xml();
        let before_count = dst.node_count();
        let dst_root = dst.document_element().unwrap();
        let dst_text = dst.first_child(dst_root).unwrap();
        let bad_parent = NodeId(999_999);

        // Out-of-range parent on compact destination (compact source & mutable source).
        assert_eq!(
            dst.import_subtree_prepend(&src_compact, src_item, bad_parent),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        assert_eq!(
            dst.import_subtree_prepend(&src_mut, sm_root, bad_parent),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        assert_eq!(
            dst.import_subtree_with_ns(&src_compact, src_item, true, Some(bad_parent)),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        // Leaf text node as parent must also be rejected without promotion.
        assert_eq!(
            dst.import_subtree_prepend(&src_compact, src_item, dst_text),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        assert_eq!(
            dst.import_subtree_with_ns(&src_compact, src_item, false, Some(dst_text)),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        // Invalid `src_id` (out-of-range or Document root) must not promote `dst`.
        assert_eq!(
            dst.import_subtree_prepend(&src_compact, NodeId(999_999), dst_root),
            None
        );
        assert_eq!(
            dst.import_subtree_prepend(&src_compact, src_compact.root(), dst_root),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), before_count);
        assert_eq!(dst.to_xml(), before_xml);

        // Virtual XPath attribute node as parent must be rejected without mutating `dst`.
        dst.prepare_xpath();
        let attr_id = dst.get_attribute_nodes(dst_root)[0];
        let after_xpath_count = dst.node_count();
        assert!(dst.is_compact());
        assert_eq!(
            dst.import_subtree_prepend(&src_compact, src_item, attr_id),
            None
        );
        assert_eq!(
            dst.import_subtree_with_ns(&src_compact, src_item, true, Some(attr_id)),
            None
        );
        assert!(dst.is_compact());
        assert_eq!(dst.node_count(), after_xpath_count);
        assert_eq!(dst.to_xml(), before_xml);

        // Mutable destination with out-of-range parent must not leak orphan nodes.
        let mut dst_mut = Document::new();
        let dm_root = dst_mut.create_element(QName::local("dm"));
        dst_mut.append_child(dst_mut.root(), dm_root);
        let dm_count = dst_mut.node_count();
        assert_eq!(
            dst_mut.import_subtree_prepend(&src_compact, src_item, bad_parent),
            None
        );
        assert_eq!(
            dst_mut.import_subtree_with_ns(&src_compact, src_item, true, Some(bad_parent)),
            None
        );
        assert_eq!(dst_mut.node_count(), dm_count);
    }

    #[test]
    fn import_subtree_prepend_many_inherited_namespaces_stays_linear() {
        // Regression for PR #80 round 8: `inherited_ns_nearest_first` (and
        // `inherited_ns_outermost_first`) previously used O(N^2) linear Vec
        // scans when an ancestor declared thousands of distinct prefixes.
        use std::fmt::Write;

        let n = 10_000usize;
        let mut src_xml = String::with_capacity(n * 32 + 128);
        src_xml.push_str("<outer");
        for i in 0..n {
            let _ = write!(src_xml, r#" xmlns:p{i:05}="urn:outer:{}""#, i % 64);
        }
        src_xml.push_str(
            r#"><mid xmlns:p00001="urn:inner:override"><child xmlns:p00002="urn:own:keep"/></mid></outer>"#,
        );

        let src = Parser::new().parse(&src_xml).unwrap();
        assert!(src.is_compact());
        let outer = src.document_element().unwrap();
        let mid = src.first_child(outer).unwrap();
        let child = src.first_child(mid).unwrap();

        // Check `inherited_ns_nearest_first` order & deduplication directly.
        let nearest = src.inherited_ns_nearest_first(child);
        assert_eq!(nearest.len(), n - 1); // excludes `p00002` declared on `child` itself
        assert_eq!(nearest[0], ("p00001", "urn:inner:override"));
        assert!(!nearest.iter().any(|(p, _)| *p == "p00002"));

        // Check `inherited_ns_outermost_first` order & override directly.
        let outermost = src.inherited_ns_outermost_first(child);
        assert_eq!(outermost.len(), n - 1);
        assert_eq!(outermost[0], ("p00000", "urn:outer:0"));
        assert_eq!(outermost[1], ("p00001", "urn:inner:override"));
        assert!(!outermost.iter().any(|(p, _)| *p == "p00002"));

        // Prepend `child` into a compact destination and confirm it stays compact
        // with the inherited declarations intact.
        let mut dst = Parser::new().parse("<dst><tail/></dst>").unwrap();
        let dst_root = dst.document_element().unwrap();
        let imported = dst.import_subtree_prepend(&src, child, dst_root).unwrap();
        assert!(dst.is_compact());
        assert_eq!(dst.first_child(dst_root), Some(imported));

        let mut decl_count = 0usize;
        let mut p00001_uri = None;
        let mut p00002_uri = None;
        let mut p09999_uri = None;
        dst.for_each_ns_decl(imported, |p, u| {
            decl_count += 1;
            match p {
                "p00001" => p00001_uri = Some(u.to_owned()),
                "p00002" => p00002_uri = Some(u.to_owned()),
                "p09999" => p09999_uri = Some(u.to_owned()),
                _ => {}
            }
        });
        assert_eq!(decl_count, n);
        assert_eq!(p00001_uri.as_deref(), Some("urn:inner:override"));
        assert_eq!(p00002_uri.as_deref(), Some("urn:own:keep"));
        assert_eq!(p09999_uri.as_deref(), Some("urn:outer:15"));
    }

    #[test]
    fn parallel_compact_serialization_matches_serial_byte_for_byte() {
        // Build a large compact document (>2048 nodes, >64 direct children)
        // with namespaces, attributes, text, comments, PIs, CDATA, and UTF-8.
        let mut xml = String::from(
            r#"<md:EntitiesDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" Name="test">"#,
        );
        for i in 0..160 {
            xml.push_str(&format!(
                r#"<md:EntityDescriptor xmlns:ds="http://www.w3.org/2000/09/xmldsig#" entityID="https://idp{i}.example.org/shibboleth"><!-- c{i} --><?pi data{i}?><md:Organization><md:OrganizationName xml:lang="sv">Universitet ÅÄÖ {i} &amp; &lt;test&gt;</md:OrganizationName><md:OrganizationURL>https://idp{i}.example.org</md:OrganizationURL></md:Organization><md:SPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol"><md:KeyDescriptor use="signing"><ds:KeyInfo><ds:X509Data><ds:X509Certificate>QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=</ds:X509Certificate></ds:X509Data></ds:KeyInfo></md:KeyDescriptor><md:AssertionConsumerService Binding="urn:b" Location="https://idp{i}.example.org/acs" index="1"/></md:SPSSODescriptor><md:Extensions><![CDATA[raw <data> {i}]]></md:Extensions></md:EntityDescriptor>"#
            ));
        }
        xml.push_str("</md:EntitiesDescriptor>");

        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let DocStorage::Compact(t) = &doc.storage else {
            panic!("expected compact storage");
        };
        assert!(t.nodes.len() >= PARALLEL_SERIALIZE_MIN_NODES);

        for ascii_charrefs in [false, true] {
            for expand_empty in [false, true] {
                let mut opts = XmlWriteOptions::compact();
                opts.expand_empty_elements = expand_empty;

                let mut serial = Vec::new();
                doc.write_compact_subtree_bytes_fast(
                    t,
                    root.0 as u32,
                    &mut serial,
                    &opts,
                    &[],
                    ascii_charrefs,
                );

                let mut parallel = Vec::new();
                doc.write_node_standalone_bytes(root, &opts, ascii_charrefs, &mut parallel);
                assert_eq!(
                    parallel, serial,
                    "bytes mismatch ascii={ascii_charrefs} expand={expand_empty}"
                );

                let mut streamed = Vec::new();
                doc.write_node_standalone_to_writer(root, &opts, ascii_charrefs, &mut streamed)
                    .unwrap();
                assert_eq!(
                    streamed, serial,
                    "writer mismatch ascii={ascii_charrefs} expand={expand_empty}"
                );
            }
        }
    }

    #[test]
    fn batch_cached_compact_import_preserves_compact_serializable() {
        let mut dst = Document::create_compact_root_element(
            "EntitiesDescriptor",
            Some("urn:oasis:names:tc:SAML:2.0:metadata"),
            Some("md"),
            &[("md", "urn:oasis:names:tc:SAML:2.0:metadata")],
        );
        let dst_root = dst.document_element().unwrap();

        let srcs: Vec<(Document<'static>, NodeId)> = (0..10)
            .map(|i| {
                let s = format!(
                    r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ds="http://www.w3.org/2000/09/xmldsig#" entityID="https://e{i}.example.org"><ds:Signature/></md:EntityDescriptor>"#
                );
                let d = Parser::new().parse(&s).unwrap();
                d.clone_subtree_as_document(d.document_element().unwrap(), true)
                    .unwrap()
            })
            .collect();

        let (mut n, mut a, mut nd, mut nr, mut ob) = (0, 0, 0, 0, 0);
        for (d, r) in &srcs {
            let (dn, da, dnd, dnr, dob) = d.compact_import_size_hint(*r).unwrap();
            n += dn;
            a += da;
            nd += dnd;
            nr += dnr;
            ob += dob;
        }
        dst.reserve_for_compact_imports(n, a, nd, nr, ob);

        let mut cache = CompactImportCache::new();
        for (d, r) in &srcs {
            dst.import_subtree_with_ns_cached(d, *r, true, Some(dst_root), &mut cache)
                .unwrap();
        }
        assert!(dst.is_compact());
        assert!(!dst.can_have_bare_name_under_default_ns());
        let out = dst.to_xml();
        let reparsed = Parser::new().parse(&out).unwrap();
        assert_eq!(
            reparsed
                .children(reparsed.document_element().unwrap())
                .len(),
            10
        );
    }

    #[test]
    fn compact_set_and_remove_attribute_preserves_compact_storage() {
        let mut doc = Document::create_compact_root_element(
            "EntitiesDescriptor",
            Some("urn:oasis:names:tc:SAML:2.0:metadata"),
            Some("md"),
            &[("md", "urn:oasis:names:tc:SAML:2.0:metadata")],
        );
        let root = doc.document_element().unwrap();
        assert_eq!(
            doc.set_attribute_compact(root, "Name", None, None, "initial"),
            Ok(None)
        );
        assert!(doc.is_compact());
        assert!(!doc.can_have_bare_name_under_default_ns());

        // Import a child so root's attrs are no longer at the tail of `t.attrs`.
        let child_doc = Parser::new()
            .parse(r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="https://e1.example.org"/>"#)
            .unwrap();
        doc.import_subtree_with_ns(
            &child_doc,
            child_doc.document_element().unwrap(),
            true,
            Some(root),
        )
        .unwrap();

        // Update existing attribute and add new ones (finalize + sign pattern).
        assert_eq!(
            doc.set_attribute_compact(root, "Name", None, None, "https://mds.example.org/edugain"),
            Ok(Some("initial".to_string()))
        );
        assert_eq!(
            doc.set_attribute_compact(root, "cacheDuration", None, None, "PT5H"),
            Ok(None)
        );
        assert_eq!(
            doc.set_attribute_compact(root, "ID", None, None, "_20261209T120000Z"),
            Ok(None)
        );
        assert!(doc.is_compact());
        assert!(!doc.can_have_bare_name_under_default_ns());

        let xml = doc.to_xml();
        assert!(xml.contains(r#"Name="https://mds.example.org/edugain""#));
        assert!(xml.contains(r#"cacheDuration="PT5H""#));
        assert!(xml.contains(r#"ID="_20261209T120000Z""#));
        assert!(xml.contains(r#"entityID="https://e1.example.org""#));

        // Remove attribute in place.
        assert_eq!(
            doc.remove_attribute_compact(root, "cacheDuration", None),
            Ok(Some("PT5H".to_string()))
        );
        assert!(doc.is_compact());
        assert!(!doc.to_xml().contains("cacheDuration"));
    }

    #[test]
    fn compact_attribute_edits_preserve_source_ranges_and_reclaim_tail_slots() {
        let xml = "<root a=\"1\">\n  <first x=\"1\"/>\n  <empty/>\n  <tail k=\"v\"/>\n</root>";
        let mut doc = Parser::new().parse(xml).unwrap();
        let root = doc.document_element().unwrap();
        let elems: Vec<NodeId> = doc
            .children(root)
            .into_iter()
            .filter(|&id| doc.node_kind_tag_of(id) == Some(NodeKindTag::Element))
            .collect();
        let (first, empty, tail) = (elems[0], elems[1], elems[2]);
        assert_eq!(doc.node_line(first), 2);
        assert_eq!(doc.node_line(empty), 3);
        assert_eq!(doc.node_line(tail), 4);

        // Editing attributes must NOT wipe source ranges for untouched siblings.
        assert_eq!(
            doc.set_attribute_compact(first, "x", None, None, "2"),
            Ok(Some("1".to_string()))
        );
        assert_eq!(doc.node_line(first), 2);
        assert_eq!(doc.node_line(empty), 3);
        assert_eq!(doc.node_line(tail), 4);

        // Repeated set/remove on the tail element must reuse tail slots and
        // never panic when accessing an empty sibling's attributes.
        let initial_attrs_len = match &doc.storage {
            DocStorage::Compact(t) => t.attrs.len(),
            DocStorage::Mutable(_) => panic!("expected compact"),
        };
        for i in 0..500 {
            assert_eq!(
                doc.remove_attribute_compact(tail, "k", None),
                Ok(Some(if i == 0 {
                    "v".to_string()
                } else {
                    format!("v{}", i - 1)
                }))
            );
            // Reading empty sibling attributes must remain valid after tail pop.
            assert_eq!(doc.get_attribute(empty, "anything"), None);
            assert_eq!(
                doc.set_attribute_compact(tail, "k", None, None, &format!("v{i}")),
                Ok(None)
            );
        }
        let final_attrs_len = match &doc.storage {
            DocStorage::Compact(t) => t.attrs.len(),
            DocStorage::Mutable(_) => panic!("expected compact"),
        };
        assert_eq!(final_attrs_len, initial_attrs_len);
        assert_eq!(doc.node_line(empty), 3);
        assert_eq!(doc.node_line(tail), 4);
    }

    #[test]
    fn write_node_standalone_to_writer_streams_bounded_across_all_paths() {
        struct RecordingWriter {
            out: Vec<u8>,
            write_calls: usize,
            max_single_write: usize,
        }
        impl std::io::Write for RecordingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.write_calls += 1;
                self.max_single_write = self.max_single_write.max(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // 1. Document node (>128 KiB) must stream incrementally (multiple writes,
        //    not one giant buffer).
        let mut big_doc_xml = String::from("<root>");
        for i in 0..40 {
            big_doc_xml.push_str(&format!("<item id=\"{i}\">{}</item>", "a".repeat(4096)));
        }
        big_doc_xml.push_str("</root>");
        let doc = Parser::new().parse(&big_doc_xml).unwrap();
        let opts = XmlWriteOptions::compact();
        let mut expected = Vec::new();
        doc.write_node_standalone_bytes(doc.root(), &opts, false, &mut expected);
        let mut rec = RecordingWriter {
            out: Vec::new(),
            write_calls: 0,
            max_single_write: 0,
        };
        doc.write_node_standalone_to_writer(doc.root(), &opts, false, &mut rec)
            .unwrap();
        assert_eq!(rec.out, expected);
        assert!(rec.write_calls > 1, "expected incremental streaming writes");
        assert!(
            rec.max_single_write <= STREAM_CHUNK_FLUSH_BYTES + STREAM_MAX_STR_SLICE * 6,
            "single write {} exceeded chunk bound",
            rec.max_single_write
        );

        // 2. A root containing one oversized (>4 MiB) child must
        //    stream that child in bounded chunks in exact document order.
        let mut mixed_xml = String::from("<root>");
        for i in 0..100 {
            if i == 37 {
                mixed_xml.push_str("<huge>");
                mixed_xml.push_str(&"X".repeat(5 * 1024 * 1024));
                mixed_xml.push_str("</huge>");
            } else {
                mixed_xml.push_str(&format!("<e n=\"{i}\"><a>{i}</a><b>v{i}</b></e>"));
            }
        }
        mixed_xml.push_str("</root>");
        let mixed_doc = Parser::new().parse(&mixed_xml).unwrap();
        let mixed_root = mixed_doc.document_element().unwrap();
        let mut expected_mixed = Vec::new();
        mixed_doc.write_node_standalone_bytes(mixed_root, &opts, false, &mut expected_mixed);
        let mut rec_mixed = RecordingWriter {
            out: Vec::new(),
            write_calls: 0,
            max_single_write: 0,
        };
        mixed_doc
            .write_node_standalone_to_writer(mixed_root, &opts, false, &mut rec_mixed)
            .unwrap();
        assert_eq!(rec_mixed.out, expected_mixed);
        assert!(
            rec_mixed.max_single_write <= PARALLEL_WORKER_HARD_CAP,
            "oversized child write {} exceeded worker hard cap",
            rec_mixed.max_single_write
        );
        // The fixture is far below `PARALLEL_SERIALIZE_MIN_NODES`, so the
        // public method above used the serial writer. Drive the parallel
        // helper directly (with an injected worker count, so this also runs
        // on single-core CI) to cover worker rollback and the ordered replay
        // of the oversized child.
        let mixed_tree = compact_tree(&mixed_doc);
        assert!(mixed_tree.nodes.len() < PARALLEL_SERIALIZE_MIN_NODES);
        for threads in [1, 2, 4] {
            let mut rec_par = RecordingWriter {
                out: Vec::new(),
                write_calls: 0,
                max_single_write: 0,
            };
            mixed_doc
                .write_compact_subtree_parallel_to_writer(
                    mixed_tree,
                    mixed_root.0 as u32,
                    &opts,
                    &[],
                    false,
                    &mut rec_par,
                    threads,
                )
                .unwrap();
            assert!(
                rec_par.out == expected_mixed,
                "parallel writer output differs (threads={threads})"
            );
            assert!(
                rec_par.max_single_write <= PARALLEL_WORKER_HARD_CAP,
                "threads={threads}: write of {} bytes exceeded worker hard cap",
                rec_par.max_single_write
            );
            // The 5 MiB child cannot fit a worker buffer: it was rolled back
            // and streamed directly in bounded chunks.
            assert!(
                rec_par.write_calls >= 5 * 1024 * 1024 / (2 * STREAM_CHUNK_FLUSH_BYTES),
                "threads={threads}: only {} writes",
                rec_par.write_calls
            );
        }

        // 3. Mutable subtree with inherited namespace streams incrementally and
        //    matches `write_node_standalone_bytes` byte-for-byte.
        let mut_xml = format!(
            "<outer xmlns:p=\"urn:p\"><p:sub>{}</p:sub></outer>",
            "Å".repeat(40_000)
        );
        let mut mut_doc = Parser::new().parse(&mut_xml).unwrap();
        let sub = mut_doc
            .first_child(mut_doc.document_element().unwrap())
            .unwrap();
        let _ = mut_doc.element_mut(sub); // promote to Mutable
        for ascii in [false, true] {
            let mut exp_m = Vec::new();
            mut_doc.write_node_standalone_bytes(sub, &opts, ascii, &mut exp_m);
            let mut rec_m = RecordingWriter {
                out: Vec::new(),
                write_calls: 0,
                max_single_write: 0,
            };
            mut_doc
                .write_node_standalone_to_writer(sub, &opts, ascii, &mut rec_m)
                .unwrap();
            assert_eq!(rec_m.out, exp_m, "mutable streaming mismatch ascii={ascii}");
            assert!(rec_m.write_calls > 1);
        }
    }

    fn compact_tree<'d, 'a>(doc: &'d Document<'a>) -> &'d CompactTree<'a> {
        match &doc.storage {
            DocStorage::Compact(t) => t,
            _ => panic!("expected compact storage"),
        }
    }

    fn compact_tree_mut<'d, 'a>(doc: &'d mut Document<'a>) -> &'d mut CompactTree<'a> {
        match &mut doc.storage {
            DocStorage::Compact(t) => t,
            _ => panic!("expected compact storage"),
        }
    }

    #[test]
    fn compact_attribute_edits_keep_storage_bounded() {
        // PR #83: replaced values left their old bytes in `owned_strings` and
        // relocated/removed attributes left dead `attrs` slots, so edit loops
        // over a constant live tree grew compact storage without bound.
        let mut xml = String::from("<root a=\"1\" b=\"2\">");
        for i in 0..50 {
            xml.push_str(&format!("<e k=\"{i}\" n=\"x\"/>"));
        }
        xml.push_str("<tail k=\"t\"/></root>");
        let mut doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let kids = doc.children(root);
        let (first, second) = (kids[0], kids[1]);

        // Warm up so every edited attribute owns its storage, then measure.
        let cycle = |doc: &mut Document<'_>, i: usize| {
            // Alternating lengths on two attributes of the same element, a
            // growing-then-shrinking value, and a remove/reinsert on two
            // different non-tail elements.
            let (va, vb) = if i.is_multiple_of(2) {
                ("aaaaaaaaaaa", "b")
            } else {
                ("a", "bbbbbbbbbbbb")
            };
            doc.set_attribute_compact(root, "a", None, None, va)
                .unwrap();
            doc.set_attribute_compact(root, "b", None, None, vb)
                .unwrap();
            doc.set_attribute_compact(first, "k", None, None, &"é".repeat(1 + i % 7))
                .unwrap();
            assert!(doc
                .remove_attribute_compact(second, "n", None)
                .unwrap()
                .is_some());
            assert_eq!(
                doc.set_attribute_compact(second, "n", None, None, "y"),
                Ok(None)
            );
            assert_eq!(
                doc.set_attribute_compact(first, "extra", None, None, "1"),
                Ok(None)
            );
            assert!(doc
                .remove_attribute_compact(first, "extra", None)
                .unwrap()
                .is_some());
        };
        for i in 0..2_000 {
            cycle(&mut doc, i);
        }
        let high_owned = compact_tree(&doc).owned_strings.len();
        let high_attrs = compact_tree(&doc).attrs.len();
        let mut max_owned = 0usize;
        let mut max_attrs = 0usize;
        for i in 0..200_000 {
            cycle(&mut doc, i);
            if i.is_multiple_of(97) {
                max_owned = max_owned.max(compact_tree(&doc).owned_strings.len());
                max_attrs = max_attrs.max(compact_tree(&doc).attrs.len());
            }
        }
        let t = compact_tree(&doc);
        let records = t.nodes.len() + t.attrs.len();
        assert!(
            max_owned <= high_owned + 2 * ATTR_GC_TEST_MIN_DEAD_BYTES + 4 * records,
            "owned_strings grew from {high_owned} to {max_owned} bytes"
        );
        assert!(
            max_attrs <= high_attrs + 2 * ATTR_GC_TEST_MIN_DEAD_SLOTS + records,
            "attrs grew from {high_attrs} to {max_attrs} slots"
        );

        // The live tree is intact and still serializes from compact storage.
        assert_eq!(doc.get_attribute(root, "a"), Some("a"));
        assert_eq!(doc.get_attribute(root, "b"), Some("bbbbbbbbbbbb"));
        assert_eq!(doc.get_attribute(second, "n"), Some("y"));
        assert_eq!(doc.get_attribute(second, "k"), Some("1"));
        assert_eq!(doc.get_attribute(first, "extra"), None);
        let text = doc.node_to_xml(root);
        let reparsed = Parser::new().parse(&text).unwrap();
        let rroot = reparsed.document_element().unwrap();
        assert_eq!(reparsed.children(rroot).len(), 51);
        assert_eq!(reparsed.get_attribute(rroot, "b"), Some("bbbbbbbbbbbb"));
        // Untouched siblings keep their parsed source positions.
        assert!(doc.node_column(kids[40]) > 1);
    }

    const ATTR_GC_TEST_MIN_DEAD_BYTES: usize = 4096;
    const ATTR_GC_TEST_MIN_DEAD_SLOTS: usize = 1024;

    #[test]
    fn compact_attribute_edits_match_a_model_across_storage_compaction() {
        // Random edits (deterministic LCG) against a plain map model, with
        // attribute storage compacted at arbitrary points.
        let mut xml = String::from("<r>");
        for i in 0..24 {
            xml.push_str(&format!("<e id=\"{i}\" v=\"p&amp;{i}\">t{i}</e>"));
        }
        xml.push_str("</r>");
        let mut doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let kids = doc.children(root);
        let names = ["id", "v", "w", "x", "long-name-attr"];
        let mut model: Vec<std::collections::BTreeMap<&str, String>> = (0..kids.len())
            .map(|i| {
                let mut m = std::collections::BTreeMap::new();
                m.insert("id", i.to_string());
                m.insert("v", format!("p&{i}"));
                m
            })
            .collect();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n
        };
        for step in 0..60_000 {
            let e = next(kids.len());
            let name = names[next(names.len())];
            if next(4) == 0 {
                let got = doc.remove_attribute_compact(kids[e], name, None).unwrap();
                assert_eq!(got, model[e].remove(name), "remove step {step}");
            } else {
                let value = match next(4) {
                    0 => String::new(),
                    1 => "ü<&\">".repeat(next(6)),
                    2 => "z".repeat(next(40)),
                    _ => format!("v{step}"),
                };
                let got = doc
                    .set_attribute_compact(kids[e], name, None, None, &value)
                    .unwrap();
                assert_eq!(got, model[e].insert(name, value), "set step {step}");
            }
            if next(701) == 0 {
                assert!(compact_tree_mut(&mut doc).compact_attr_storage());
            }
        }
        assert!(matches!(doc.storage, DocStorage::Compact(_)));
        let reparsed_text = doc.node_to_xml(root);
        let reparsed = Parser::new().parse(&reparsed_text).unwrap();
        let rkids = reparsed.children(reparsed.document_element().unwrap());
        for (e, m) in model.iter().enumerate() {
            for name in names {
                assert_eq!(
                    doc.get_attribute(kids[e], name),
                    m.get(name).map(String::as_str)
                );
                assert_eq!(
                    reparsed.get_attribute(rkids[e], name),
                    m.get(name).map(String::as_str)
                );
            }
            assert_eq!(doc.text_content_deep(kids[e]), format!("t{e}"));
        }
    }

    #[test]
    fn compact_attribute_set_reclaims_storage_before_reporting_overflow() {
        let mut doc = Parser::new()
            .parse("<r><a k=\"1\"/><b k=\"2\"/><c/></r>")
            .unwrap();
        let root = doc.document_element().unwrap();
        let kids = doc.children(root);
        let (a, b) = (kids[0].0, kids[1].0);
        let input = doc.input;
        let t = compact_tree_mut(&mut doc);

        // Leave garbage behind: growing values on two interleaved attributes.
        for i in 1..=40 {
            let v = "x".repeat(i);
            t.set_attribute_compact(a, input, "k", None, None, &v)
                .unwrap();
            t.set_attribute_compact(b, input, "k", None, None, &v)
                .unwrap();
        }
        let before = t.edit_str().len();
        assert!(t.edit_dead_bytes > 0);

        // A limit the live strings fit under but the garbage does not: the
        // edit must compact and succeed instead of reporting overflow.
        let limit = before + 1;
        let v = "y".repeat(41);
        assert_eq!(
            t.set_attribute_compact_with_limits(a, input, "k", None, None, &v, limit, usize::MAX),
            Ok(Some("x".repeat(40)))
        );
        assert!(
            t.edit_str().len() < before / 4,
            "garbage was not reclaimed: {} of {before} bytes left",
            t.edit_str().len()
        );

        // Dead attribute slots are reclaimed the same way.
        for i in 0..6 {
            let name = format!("n{i}");
            t.set_attribute_compact(a, input, &name, None, None, "1")
                .unwrap();
            t.set_attribute_compact(b, input, &name, None, None, "1")
                .unwrap();
        }
        assert!(t.dead_attr_slots > 0);
        let slots_before = t.attrs.len();
        assert_eq!(
            t.set_attribute_compact_with_limits(
                a,
                input,
                "z",
                None,
                None,
                "1",
                usize::MAX,
                slots_before - 1
            ),
            Ok(None)
        );
        assert!(
            t.attrs.len() < slots_before,
            "dead attribute slots were not reclaimed"
        );

        // Real overflow is still reported, and leaves the document unchanged.
        let xml_before = doc.node_to_xml(root);
        let t = compact_tree_mut(&mut doc);
        assert_eq!(
            t.set_attribute_compact_with_limits(
                a,
                input,
                "k",
                None,
                None,
                &v.repeat(9),
                8,
                usize::MAX
            ),
            Err(())
        );
        assert_eq!(
            t.set_attribute_compact_with_limits(a, input, "new", None, None, "1", usize::MAX, 0),
            Err(())
        );
        assert_eq!(doc.node_to_xml(root), xml_before);
        assert!(matches!(doc.storage, DocStorage::Compact(_)));

        assert_eq!(doc.get_attribute(kids[0], "k"), Some(v.as_str()));
        assert_eq!(
            doc.get_attribute(kids[1], "k"),
            Some("x".repeat(40).as_str())
        );
        assert_eq!(doc.get_attribute(kids[0], "z"), Some("1"));
        assert_eq!(doc.get_attribute(kids[1], "n5"), Some("1"));
    }

    #[test]
    fn small_compact_import_interns_only_namespaces_used_by_the_subtree() {
        let mut xml = String::from("<r>");
        for i in 0..128 {
            xml.push_str(&format!(r#"<p:x xmlns:p="urn:{i}"/>"#));
        }
        xml.push_str(
            r#"<p:leaf xmlns:p="urn:127" xmlns:q="urn:attr" q:a="v" xmlns:u="urn:decl"/></r>"#,
        );
        let src = Parser::new().parse(&xml).unwrap();
        let leaf = src
            .children_iter(src.document_element().unwrap())
            .last()
            .unwrap();
        let mut dst = Document::create_compact_root_element("agg", None, None, &[]);
        let root = dst.document_element().unwrap();
        let before = compact_tree(&dst).namespaces.len();
        let mut cache = CompactImportCache::default();
        for _ in 0..2 {
            let copy = dst
                .import_subtree_with_ns_cached(&src, leaf, true, Some(root), &mut cache)
                .unwrap();
            assert_eq!(dst.element_qname_parts(copy).unwrap().0, Some("urn:127"));
            assert_eq!(
                dst.get_attribute_exact(copy, Some("urn:attr"), "a"),
                Some("v")
            );
            assert_eq!(compact_tree(&dst).namespaces.len(), before + 3);
        }
    }

    #[test]
    fn compact_attribute_edit_region_never_reclaims_imported_strings() {
        // Strings appended by an import after attribute edits are not part of
        // the edit region: later edits must not truncate or overwrite them.
        let src = Parser::new()
            .parse("<s><item name=\"imported-value\">text</item></s>")
            .unwrap();
        let item = src.first_child(src.document_element().unwrap()).unwrap();
        let mut dst = Document::create_compact_root_element("agg", None, None, &[]);
        let root = dst.document_element().unwrap();
        dst.set_attribute_compact(root, "Name", None, None, "one")
            .unwrap();
        let mut cache = CompactImportCache::default();
        let first = dst
            .import_subtree_with_ns_cached(&src, item, true, Some(root), &mut cache)
            .unwrap();
        // Edit, remove and compact around the imported strings.
        dst.set_attribute_compact(root, "Name", None, None, "a-much-longer-name")
            .unwrap();
        dst.set_attribute_compact(first, "name", None, None, "x")
            .unwrap();
        dst.set_attribute_compact(first, "name", None, None, "replaced-value-longer")
            .unwrap();
        let second = dst
            .import_subtree_with_ns_cached(&src, item, true, Some(root), &mut cache)
            .unwrap();
        assert!(dst
            .remove_attribute_compact(first, "name", None)
            .unwrap()
            .is_some());
        dst.set_attribute_compact(root, "Name", None, None, "z")
            .unwrap();
        assert!(compact_tree_mut(&mut dst).compact_attr_storage());
        dst.set_attribute_compact(second, "extra", None, None, "e")
            .unwrap();
        assert!(dst
            .remove_attribute_compact(second, "extra", None)
            .unwrap()
            .is_some());
        assert_eq!(
            dst.node_to_xml(root),
            "<agg Name=\"z\"><item>text</item><item name=\"imported-value\">text</item></agg>"
        );
    }

    #[test]
    fn compact_import_counts_live_attributes_at_the_arena_limit() {
        // A source root whose attribute arena holds abandoned slots imports
        // exactly its live attributes.
        let mut src = Parser::new()
            .parse("<s a=\"1\"><c x=\"1\" y=\"2\"/><d z=\"3\"/></s>")
            .unwrap();
        let sroot = src.document_element().unwrap();
        let skids = src.children(sroot);
        for i in 0..20 {
            let name = format!("n{i}");
            src.set_attribute_compact(skids[0], &name, None, None, "v")
                .unwrap();
            src.set_attribute_compact(skids[1], &name, None, None, "v")
                .unwrap();
            src.remove_attribute_compact(skids[0], &name, None).unwrap();
            src.remove_attribute_compact(skids[1], &name, None).unwrap();
        }
        assert!(
            compact_tree(&src).attrs.len() > 4,
            "expected abandoned slots"
        );
        let mut dst = Document::create_compact_root_element("agg", None, None, &[]);
        let droot = dst.document_element().unwrap();
        dst.import_subtree_with_ns(&src, sroot, false, Some(droot))
            .unwrap();
        assert!(matches!(dst.storage, DocStorage::Compact(_)));
        assert_eq!(compact_tree(&dst).attrs.len(), 4);
        assert_eq!(
            dst.node_to_xml(droot),
            "<agg><s a=\"1\"><c x=\"1\" y=\"2\"/><d z=\"3\"/></s></agg>"
        );
    }

    #[test]
    fn cached_import_interns_inherited_namespaces_through_the_cache() {
        // Nested subtrees inherit `xmlns:*` from ancestors; those inherited
        // declarations are interned through the caller's cache on every copy
        // path and produce the same tree as the uncached import.
        // More inherited namespaces than the small-table scan handles, so the
        // hash cache is what resolves them.
        let extra_ns: String = (0..12)
            .map(|i| format!(" xmlns:n{i}=\"urn:n{i}\""))
            .collect();
        let src_xml = format!(
            "<o:outer xmlns:o=\"urn:o\" xmlns:p=\"urn:p\" xmlns=\"urn:d\"{extra_ns}>\
            <p:mid xmlns:q=\"urn:q\"><q:leaf a=\"1\" p:b=\"2\">t &amp; u</q:leaf><plain/></p:mid>\
            </o:outer>"
        );
        let parsed = Parser::new().parse(&src_xml).unwrap();
        let mid = parsed
            .first_child(parsed.document_element().unwrap())
            .unwrap();
        // An owned (no source ranges) copy of the same document exercises the
        // per-string and whole-buffer copy paths.
        let mut owned = Document::create_compact_root_element("holder", None, None, &[]);
        let holder = owned.document_element().unwrap();
        let owned_outer = owned
            .import_subtree_with_ns(
                &parsed,
                parsed.document_element().unwrap(),
                false,
                Some(holder),
            )
            .unwrap();
        let owned_mid = owned.first_child(owned_outer).unwrap();

        for (src, mid) in [(&parsed, mid), (&owned, owned_mid)] {
            let leaves = src.children(mid);
            let mut plain = Document::create_compact_root_element("agg", None, None, &[]);
            let mut cached = Document::create_compact_root_element("agg", None, None, &[]);
            let (proot, croot) = (
                plain.document_element().unwrap(),
                cached.document_element().unwrap(),
            );
            let mut cache = CompactImportCache::default();
            // Entries cached for another destination must not be trusted:
            // bind the cache to a throwaway document whose namespace table is
            // laid out differently first.
            let mut other = Document::create_compact_root_element("other", None, None, &[]);
            let oroot = other.document_element().unwrap();
            for &n in std::iter::once(&mid).chain(leaves.iter().rev()) {
                other
                    .import_subtree_with_ns_cached(src, n, true, Some(oroot), &mut cache)
                    .unwrap();
            }
            assert!(cache.ns_cache.cached_id("urn:q").is_some());
            for _ in 0..3 {
                for &n in leaves.iter().chain(std::iter::once(&mid)) {
                    plain
                        .import_subtree_with_ns(src, n, true, Some(proot))
                        .unwrap();
                    cached
                        .import_subtree_with_ns_cached(src, n, true, Some(croot), &mut cache)
                        .unwrap();
                }
            }
            assert!(matches!(cached.storage, DocStorage::Compact(_)));
            assert_eq!(cached.node_to_xml(croot), plain.node_to_xml(proot));
            let t = compact_tree(&cached);
            let mut uris: Vec<&str> = t.namespaces.iter().map(|u| u.as_ref()).collect();
            let total = uris.len();
            uris.sort_unstable();
            uris.dedup();
            assert_eq!(uris.len(), total, "namespace table holds duplicates");
            for uri in ["urn:o", "urn:p", "urn:q", "urn:d", "urn:n0", "urn:n11"] {
                let id = cache.ns_cache.cached_id(uri).expect("inherited URI cached");
                assert_eq!(t.namespaces[id as usize].as_ref(), uri);
            }
            // Round-trips to well-formed, namespace-correct XML.
            let cached_text = cached.node_to_xml(croot);
            let re = Parser::new().parse(&cached_text).unwrap();
            assert_eq!(re.children(re.document_element().unwrap()).len(), 9);
        }
    }

    #[test]
    fn standalone_root_repair_shadows_inherited_default_namespace() {
        let mut doc = Parser::new()
            .parse("<outer xmlns='urn:outer' xmlns:p='urn:p'/>")
            .unwrap();
        let outer = doc.document_element().unwrap();
        let inner = doc.create_element(QName::local("inner"));
        doc.append_child(outer, inner);
        for opts in [XmlWriteOptions::compact(), XmlWriteOptions::pretty("  ")] {
            let mut bytes = Vec::new();
            doc.write_node_standalone_bytes(inner, &opts, false, &mut bytes);
            let mut streamed = Vec::new();
            let sink: &mut dyn std::io::Write = &mut streamed;
            doc.write_node_standalone_to_writer(inner, &opts, false, sink)
                .unwrap();
            assert_eq!(streamed, bytes);
            let text = std::str::from_utf8(&streamed).unwrap();
            assert_eq!(text.matches(" xmlns=").count(), 1);
            assert!(text.contains(" xmlns:p=\"urn:p\""));
            let parsed = Parser::new().parse(text).unwrap();
            assert!(parsed
                .element(parsed.document_element().unwrap())
                .unwrap()
                .name
                .namespace_uri
                .is_none());
        }
    }

    #[test]
    fn standalone_fallback_preserves_inherited_declaration_order() {
        let xml = r#"<outer xmlns:p="urn:p"><p:child a="1"/></outer>"#;
        let mut doc = Parser::new().parse(xml).unwrap();
        let outer = doc.document_element().unwrap();
        let inner = doc.first_child(outer).unwrap();
        for promote in [false, true] {
            if promote {
                doc.element_mut(outer).unwrap();
            }
            let mut out = Vec::new();
            doc.write_node_standalone_to_writer(
                inner,
                &XmlWriteOptions::compact(),
                false,
                &mut out,
            )
            .unwrap();
            assert_eq!(out, br#"<p:child a="1" xmlns:p="urn:p"/>"#);
        }
    }

    #[test]
    fn ascii_references_preserve_names_and_literal_content() {
        let xml = format!(
            "<outer xmlns:π='urn:é'><π:café π:clé='é'>é<!--é--><![CDATA[é]]><?tâche é?>{}</π:café></outer>",
            "<π:été/>".repeat(2050)
        );
        let mut doc = Parser::new().parse(&xml).unwrap();
        let root = doc.first_child(doc.document_element().unwrap()).unwrap();
        let opts = XmlWriteOptions {
            expand_empty_elements: true,
            ..XmlWriteOptions::compact()
        };
        let mut expected = Vec::new();
        let tree = compact_tree(&doc);
        let missing = doc.inherited_ns_outermost_first(root);
        doc.write_compact_subtree_bytes_fast(
            tree,
            root.0 as u32,
            &mut expected,
            &opts,
            &missing,
            true,
        );
        let text = std::str::from_utf8(&expected).unwrap();
        assert!(text.starts_with(r#"<π:café π:clé="&#233;" xmlns:π="urn:&#233;">&#233;<!--é--><![CDATA[é]]><?tâche é?><π:été></π:été>"#));
        assert!(text.ends_with("</π:café>"));
        Parser::new().parse(text).unwrap();
        let mut parallel = Vec::new();
        doc.write_compact_subtree_bytes_parallel(
            tree,
            root.0 as u32,
            &mut parallel,
            &opts,
            &missing,
            true,
            4096,
            2,
        );
        assert!(parallel == expected);
        parallel.clear();
        doc.write_compact_subtree_parallel_to_writer(
            tree,
            root.0 as u32,
            &opts,
            &missing,
            true,
            &mut parallel,
            2,
        )
        .unwrap();
        assert!(parallel == expected);

        for promote in [false, true] {
            if promote {
                doc.element_mut(root).unwrap();
            }
            for indent in [None, Some("  ".to_string())] {
                let opts = XmlWriteOptions {
                    indent,
                    expand_empty_elements: true,
                    ..XmlWriteOptions::compact()
                };
                let mut out = b"prefix".to_vec();
                doc.write_node_standalone_bytes(root, &opts, true, &mut out);
                assert_eq!(&out[..6], b"prefix");
                assert!(out[6..] == expected);
                let mut streamed = Vec::new();
                doc.write_node_standalone_to_writer(root, &opts, true, &mut streamed)
                    .unwrap();
                assert!(streamed == expected);
            }
        }
    }

    #[test]
    fn byte_fallback_reuses_the_output_without_an_io_bridge() {
        let mut doc = Parser::new().parse("<r>é</r>").unwrap();
        let root = doc.document_element().unwrap();
        doc.element_mut(root).unwrap();
        let mut out = Vec::with_capacity(256);
        let before = TEST_IO_BRIDGES.with(|n| n.get());
        for _ in 0..8 {
            doc.write_node_standalone_bytes(root, &XmlWriteOptions::compact(), true, &mut out);
        }
        assert_eq!(out, b"<r>&#233;</r>".repeat(8));
        assert_eq!(TEST_IO_BRIDGES.with(|n| n.get()), before);
        doc.write_node_standalone_to_writer(root, &XmlWriteOptions::compact(), true, &mut out)
            .unwrap();
        assert_eq!(TEST_IO_BRIDGES.with(|n| n.get()), before + 1);
    }

    #[test]
    fn import_hint_covers_borrowed_and_owned_content_after_append() {
        let large = "x".repeat(64 * 1024);
        let xml = format!("<r a='{large}'>{large}<?p {large}?></r>");
        let mut source = Parser::new().parse(&xml).unwrap();
        let root = source.document_element().unwrap();
        let child = Parser::new().parse("<child/>").unwrap();
        source
            .import_subtree_with_ns(&child, child.document_element().unwrap(), false, Some(root))
            .unwrap();
        source
            .set_attribute_compact(root, "extra", None, None, "edited")
            .unwrap();
        let mut dst = Document::create_compact_root_element("dest", None, None, &[]);
        let (n, a, nd, nr, bytes) = source.compact_import_size_hint(root).unwrap();
        assert!(bytes >= xml.len() + "extraedited".len());
        dst.reserve_for_compact_imports(n, a, nd, nr, bytes);
        let capacity = compact_tree(&dst).owned_strings.capacity();
        let copied = dst
            .import_subtree_with_ns(&source, root, false, dst.document_element())
            .unwrap();
        assert_eq!(compact_tree(&dst).owned_strings.capacity(), capacity);
        assert!(dst.node_to_xml(copied) == source.node_to_xml(root));
    }

    #[test]
    fn processing_instructions_reuse_bulk_imported_strings() {
        let xml = format!("<r><?plain?><?p {}?><?q x\ry?></r>", "x".repeat(8192));
        let parsed = Parser::new().parse(&xml).unwrap();
        let owned = parsed.clone_as_static();
        let again = owned.clone_as_static();
        assert_eq!(parsed.to_xml(), owned.to_xml());
        assert_eq!(owned.to_xml(), again.to_xml());
        let bytes = compact_tree(&owned).owned_strings.len();
        assert_eq!(bytes, xml.len() + compact_tree(&parsed).owned_strings.len());
        assert_eq!(compact_tree(&again).owned_strings.len(), bytes);
    }

    #[test]
    fn capped_text_can_use_the_full_remaining_worker_budget() {
        let text = "a".repeat(600 * 1024);
        let xml = format!("<r>{text}</r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let t = compact_tree(&doc);
        let root = doc.document_element().unwrap().0 as u32;
        for ascii in [false, true] {
            for cap in [xml.len(), xml.len() + 1, PARALLEL_WORKER_HARD_CAP] {
                let mut buf = vec![b'!'];
                let ok = doc.write_compact_subtree_bytes_capped(
                    t,
                    root,
                    &mut buf,
                    &XmlWriteOptions::compact(),
                    ascii,
                    cap,
                );
                assert_eq!(ok, cap > xml.len());
                assert!(buf.capacity() <= cap);
                if ok {
                    assert_eq!(&buf[1..], xml.as_bytes());
                }
            }
        }
    }

    #[test]
    fn parallel_writer_propagates_mid_wave_sink_failure() {
        let xml = format!("<r>{}</r>", "<item/>".repeat(4096));
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap().0 as u32;
        // A slice sink stops in the second worker's output while other
        // workers can still have outstanding replies.
        let mut prefix = [0; 512];
        let error = doc
            .write_compact_subtree_parallel_to_writer(
                compact_tree(&doc),
                root,
                &XmlWriteOptions::compact(),
                &[],
                false,
                &mut prefix.as_mut_slice(),
                4,
            )
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(prefix, xml.as_bytes()[..prefix.len()]);
    }

    #[test]
    fn capped_text_checks_escaping_before_copying_verbatim() {
        for (text, ascii, fits) in [
            ("Å\n\t", false, true),
            ("Å", true, false),
            ("&amp;", false, false),
            ("&#xD;", false, false),
        ] {
            let xml = format!("<r>{text}</r>");
            let doc = Parser::new().parse(&xml).unwrap();
            let child = doc.first_child(doc.document_element().unwrap()).unwrap();
            let raw = doc.text_content(child).unwrap();
            let mut buf = Vec::new();
            let ok = doc.write_compact_subtree_bytes_capped(
                compact_tree(&doc),
                child.0 as u32,
                &mut buf,
                &XmlWriteOptions::compact(),
                ascii,
                raw.len(),
            );
            assert_eq!(ok, fits, "{text}");
            if fits {
                assert_eq!(buf, raw.as_bytes());
            }
            assert!(buf.capacity() <= raw.len());
        }
    }

    #[test]
    fn streaming_fallback_writes_small_children_in_chunks() {
        struct CountingSink {
            out: Vec<u8>,
            writes: usize,
        }
        impl std::io::Write for CountingSink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let xml = format!("<r>{}</r>", "<a>1</a>".repeat(100_000));
        let doc = Parser::new().parse(&xml).unwrap();
        let t = compact_tree(&doc);
        let root = doc.document_element().unwrap().0 as u32;
        let opts = XmlWriteOptions::compact();
        // With no worker started, every child is streamed by the caller.
        for budget in [0, 1, 3] {
            let _guard = SerializeSpawnBudgetGuard::new(budget);
            let mut sink = CountingSink {
                out: Vec::new(),
                writes: 0,
            };
            doc.write_compact_subtree_parallel_to_writer(t, root, &opts, &[], false, &mut sink, 4)
                .unwrap();
            assert!(sink.out == xml.as_bytes(), "budget={budget}");
            if budget == 0 {
                let chunks = xml.len() / STREAM_CHUNK_FLUSH_BYTES;
                assert!(
                    sink.writes <= chunks + 4,
                    "{} writes for {chunks} chunks",
                    sink.writes
                );
            }
        }
    }

    #[test]
    fn parallel_serializers_reuse_workers_across_small_waves() {
        let xml = format!("<r>{}</r>", "<a/>".repeat(PARALLEL_MAX_WAVE_CHILDREN * 4));
        let doc = Parser::new().parse(&xml).unwrap();
        let t = compact_tree(&doc);
        let root = doc.document_element().unwrap().0 as u32;
        let opts = XmlWriteOptions::compact();
        for streaming in [false, true] {
            let _guard = SerializeSpawnBudgetGuard::new(100);
            let mut out = Vec::new();
            if streaming {
                doc.write_compact_subtree_parallel_to_writer(
                    t,
                    root,
                    &opts,
                    &[],
                    false,
                    &mut out,
                    4,
                )
                .unwrap();
            } else {
                doc.write_compact_subtree_bytes_parallel(
                    t,
                    root,
                    &mut out,
                    &opts,
                    &[],
                    false,
                    PARALLEL_BYTES_WAVE_TARGET,
                    4,
                );
            }
            assert!(out == xml.as_bytes());
            let attempts = 100 - TEST_SERIALIZE_SPAWN_BUDGET.with(|c| c.get().unwrap());
            assert!(
                (1..=4).contains(&attempts),
                "streaming={streaming}, spawns={attempts}"
            );
        }
    }

    #[test]
    fn edited_import_hint_counts_only_live_edit_bytes() {
        let xml = "<r/>";
        let mut source = Parser::new().parse(xml).unwrap();
        let root = source.document_element().unwrap();
        let large = "é".repeat(65536);
        source
            .set_attribute_compact(root, "first", None, None, "old")
            .unwrap();
        source
            .set_attribute_compact(root, "last", None, None, "x")
            .unwrap();
        source
            .set_attribute_compact(root, "first", None, None, &large)
            .unwrap();
        let (n, a, nd, nr, bytes) = source.compact_import_size_hint(root).unwrap();
        assert_eq!(bytes, xml.len() + "firstlastx".len() + large.len());
        let mut dst = Document::create_compact_root_element("dest", None, None, &[]);
        let parent = dst.document_element();
        dst.reserve_for_compact_imports(n, a, nd, nr, bytes);
        let capacity = compact_tree(&dst).owned_strings.capacity();
        let copied = dst
            .import_subtree_with_ns(&source, root, false, parent)
            .unwrap();
        assert_eq!(compact_tree(&dst).owned_strings.capacity(), capacity);
        assert_eq!(dst.get_attribute(copied, "first"), Some(large.as_str()));
    }

    #[test]
    fn namespace_repair_borrows_imported_and_edited_payloads() {
        let mut dst =
            Document::create_compact_root_element("dest", Some("urn:d"), None, &[("", "urn:d")]);
        let large = "é".repeat(65536);
        let xml = format!("<r a='{large}'>{large}<!--é--><![CDATA[é]]><?pi é?></r>");
        let source = Parser::new().parse(&xml).unwrap();
        let copied = dst
            .import_subtree_with_ns(
                &source,
                source.document_element().unwrap(),
                false,
                dst.document_element(),
            )
            .unwrap();
        dst.set_attribute_compact(copied, "edited", None, None, &large)
            .unwrap();
        let t = compact_tree(&dst);
        assert!(!t.compact_serializable);
        let NodeKind::Element(elem) = t.serialization_view(dst.input, copied.0) else {
            panic!()
        };
        assert_eq!(elem.attributes.len(), 2);
        assert!(elem
            .attributes
            .iter()
            .all(|a| matches!(a.value, Cow::Borrowed(_))));
        let mut child = dst.first_child(copied);
        while let Some(id) = child {
            match t.serialization_view(dst.input, id.0) {
                NodeKind::Text(Cow::Borrowed(_))
                | NodeKind::Comment(Cow::Borrowed(_))
                | NodeKind::CData(Cow::Borrowed(_)) => {}
                NodeKind::ProcessingInstruction(pi) => {
                    assert!(matches!(pi.target, Cow::Borrowed(_)));
                    assert!(matches!(pi.data, Some(Cow::Borrowed(_))));
                }
                _ => panic!("expected borrowed payload"),
            }
            child = dst.next_sibling(id);
        }
        let mut out = Vec::new();
        dst.write_node_standalone_to_writer(copied, &XmlWriteOptions::compact(), true, &mut out)
            .unwrap();
        assert!(t.view_cache.get().is_none());
        let text = std::str::from_utf8(&out).unwrap();
        assert_eq!(text.matches("&#233;").count(), 3 * 65536);
        assert!(text.contains("<!--é--><![CDATA[é]]><?pi é?>"));
    }

    #[test]
    fn compact_namespace_repair_uses_transient_node_views() {
        let source = Parser::new()
            .parse("<o xmlns='urn:o' xmlns:p='urn:p'/>")
            .unwrap();
        let (mut doc, outer) = source
            .clone_subtree_as_document(source.document_element().unwrap(), true)
            .unwrap();
        let child_doc = Parser::new().parse("<inner><a/><b/></inner>").unwrap();
        let inner = doc
            .import_subtree_with_ns(
                &child_doc,
                child_doc.document_element().unwrap(),
                false,
                Some(outer),
            )
            .unwrap();
        let tree = compact_tree(&doc);
        assert!(!tree.compact_serializable);
        for opts in [XmlWriteOptions::compact(), XmlWriteOptions::pretty("  ")] {
            let mut buf = Vec::new();
            doc.write_node_standalone_to_writer(inner, &opts, false, &mut buf)
                .unwrap();
            assert!(tree.view_cache.get().is_none());
            let text = std::str::from_utf8(&buf).unwrap();
            assert_eq!(text.matches(" xmlns=").count(), 1);
            let parsed = Parser::new().parse(text).unwrap();
            assert!(parsed
                .element(parsed.document_element().unwrap())
                .unwrap()
                .name
                .namespace_uri
                .is_none());
        }
    }

    #[test]
    fn capped_serialization_never_reserves_beyond_worker_budget() {
        let doc = Parser::new().parse("<r xmlns:p='urn:p'><p:longname a='&quot;'>é&amp;</p:longname><empty/><!--Å--><![CDATA[ß]]><?pi é?></r>").unwrap();
        let t = compact_tree(&doc);
        let root = doc.document_element().unwrap().0 as u32;
        for expand in [false, true] {
            let opts = XmlWriteOptions {
                expand_empty_elements: expand,
                ..XmlWriteOptions::compact()
            };
            for ascii in [false, true] {
                let mut expected = Vec::new();
                doc.write_compact_subtree_bytes_fast(t, root, &mut expected, &opts, &[], ascii);
                for cap in 0..=expected.len() + 256 {
                    let mut buf = Vec::new();
                    let complete = doc
                        .write_compact_subtree_bytes_capped(t, root, &mut buf, &opts, ascii, cap);
                    assert!(
                        buf.capacity() <= cap,
                        "capacity {} exceeds {cap}",
                        buf.capacity()
                    );
                    if complete {
                        assert_eq!(buf, expected);
                    } else {
                        assert!(cap < expected.len() + 256);
                    }
                }
            }
        }
    }

    #[test]
    fn compact_attribute_lookup_matches_expanded_name() {
        let doc = Parser::new()
            .parse("<r xmlns:p='u' xmlns:q='v' a='bare' p:a='p' q:a='q'/>")
            .unwrap();
        let root = doc.document_element().unwrap();
        for (uri, val) in [
            ("u", Some("p")),
            ("v", Some("q")),
            ("", None),
            ("missing", None),
        ] {
            assert_eq!(doc.get_attribute_ns(root, uri, "a"), val);
        }
        assert_eq!(doc.get_attribute_exact(root, None, "a"), Some("bare"));
        assert!(compact_tree(&doc).view_cache.get().is_none());
    }

    #[test]
    fn parallel_eligibility_requires_many_direct_children() {
        // A large document whose root has few children, each with few
        // children: no subtree qualifies, whatever the arena size.
        let mut xml = String::from("<r>");
        for i in 0..40 {
            xml.push_str("<g>");
            for j in 0..63 {
                xml.push_str(&format!("<i n=\"{i}-{j}\"/>"));
            }
            xml.push_str("</g>");
        }
        xml.push_str("<wide>");
        for j in 0..64 {
            xml.push_str(&format!("<i n=\"{j}\"/>"));
        }
        xml.push_str("</wide></r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let t = compact_tree(&doc);
        assert!(t.nodes.len() >= PARALLEL_SERIALIZE_MIN_NODES);
        let root = doc.document_element().unwrap();
        assert!(!doc.can_parallel_serialize(t, root.0 as u32));
        let kids = doc.children(root);
        for &g in &kids[..40] {
            assert!(!doc.can_parallel_serialize(t, g.0 as u32));
            let leaf = doc.first_child(g).unwrap();
            assert!(!doc.can_parallel_serialize(t, leaf.0 as u32));
        }
        assert!(!doc.can_parallel_serialize(t, kids[40].0 as u32));
        // A non-contiguous arena must make the same decisions.
        let mut fragmented = t.clone();
        fragmented.preorder_contiguous = false;
        for tree in [t, &fragmented] {
            assert!(subtree_has_min_nodes(
                tree,
                root.0 as u32,
                PARALLEL_SERIALIZE_MIN_NODES
            ));
            assert!(!subtree_has_min_nodes(
                tree,
                kids[40].0 as u32,
                PARALLEL_SERIALIZE_MIN_NODES
            ));
        }
    }

    #[test]
    fn parallel_bytes_serialization_in_waves_matches_serial() {
        // Children of wildly different sizes, so waves are resized and one
        // child alone exceeds several waves' worth of output.
        let mut xml = String::from("<r xmlns:n=\"urn:n\" a=\"&lt;v&gt;\">");
        for i in 0..700 {
            match i % 100 {
                13 => {
                    xml.push_str("<big>");
                    for j in 0..120 {
                        xml.push_str(&format!(
                            "<n:row id=\"{j}\">ÅÄÖ &amp; {}</n:row>",
                            "y".repeat(300)
                        ));
                    }
                    xml.push_str("</big>");
                }
                50 => xml.push_str(&format!("<blob>{}</blob>", "é".repeat(40_000))),
                _ => xml.push_str(&format!("<s i=\"{i}\"><!--c--><e/>t{i}</s>")),
            }
        }
        xml.push_str("</r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let t = compact_tree(&doc);
        assert!(t.nodes.len() >= PARALLEL_SERIALIZE_MIN_NODES);
        for ascii in [false, true] {
            let opts = XmlWriteOptions::compact();
            let mut serial = Vec::new();
            doc.write_compact_subtree_bytes_fast(t, root.0 as u32, &mut serial, &opts, &[], ascii);
            let mut whole = Vec::new();
            doc.write_node_standalone_bytes(root, &opts, ascii, &mut whole);
            assert!(whole == serial, "parallel output differs (ascii={ascii})");
            // Appending to a non-empty buffer keeps what was there.
            let mut prefixed = b"PREFIX".to_vec();
            doc.write_node_standalone_bytes(root, &opts, ascii, &mut prefixed);
            assert!(prefixed[..6] == *b"PREFIX" && prefixed[6..] == serial[..]);
            // Many small waves, a target smaller than any child, and one wave
            // holding everything. The worker count is injected, so the
            // threaded path is covered on single-CPU hosts as well.
            for threads in [1, 2, 4] {
                for target in [16 * 1024, 1, 1 << 30] {
                    let mut waves = Vec::new();
                    doc.write_compact_subtree_bytes_parallel(
                        t,
                        root.0 as u32,
                        &mut waves,
                        &opts,
                        &[],
                        ascii,
                        target,
                        threads,
                    );
                    assert!(
                        waves == serial,
                        "wave output differs (ascii={ascii} target={target} threads={threads})"
                    );
                }
            }
        }
    }

    #[test]
    fn parallel_writer_streams_an_oversized_root_start_tag() {
        struct MaxWrite {
            out: Vec<u8>,
            max: usize,
        }
        impl std::io::Write for MaxWrite {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.max = self.max.max(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // A parallel-eligible root with a 6 MiB attribute value (larger than
        // a worker's hard cap) that needs escaping, and inherited namespaces.
        let big = "é<&\"x".repeat(1_000_000);
        let mut escaped = String::new();
        write_escaped_attr(&mut escaped, &big, false).unwrap();
        let mut xml =
            format!("<outer xmlns:p=\"urn:p\" xmlns=\"urn:d\"><p:root big=\"{escaped}\" z=\"1\">");
        for i in 0..2100 {
            xml.push_str(&format!("<p:c i=\"{i}\">v</p:c>"));
        }
        xml.push_str("</p:root></outer>");
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.first_child(doc.document_element().unwrap()).unwrap();
        for ascii in [false, true] {
            let opts = XmlWriteOptions::compact();
            let mut expected = Vec::new();
            doc.write_node_standalone_bytes(root, &opts, ascii, &mut expected);
            let mut w = MaxWrite {
                out: Vec::new(),
                max: 0,
            };
            doc.write_node_standalone_to_writer(root, &opts, ascii, &mut w)
                .unwrap();
            assert!(w.out == expected, "streamed bytes differ (ascii={ascii})");
            assert!(expected.len() > PARALLEL_WORKER_HARD_CAP);
            assert!(
                w.max <= PARALLEL_WORKER_HARD_CAP.min(1024 * 1024),
                "a {} byte write means the root start tag was buffered whole",
                w.max
            );
        }
    }

    #[test]
    fn writer_streams_escape_heavy_root_attribute_with_inherited_namespace() {
        struct Counting {
            out: Vec<u8>,
            max: usize,
        }
        impl std::io::Write for Counting {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.max = self.max.max(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        // 400k escaped characters in one attribute of a root that inherits a
        // namespace: the escaper emits every entity as its own piece, which
        // was quadratic (and fully buffered) when each piece rescanned the
        // buffered start tag. Covers the mutable and indented-compact paths.
        let value = "&<\">é".repeat(80_000);
        let mut escaped = String::new();
        write_escaped_attr(&mut escaped, &value, false).unwrap();
        let xml = format!(
            "<outer xmlns:p=\"urn:p\"><p:sub big=\"{escaped}\" s=\"a/\"><p:e/></p:sub><p:empty v=\"{escaped}\"/></outer>"
        );
        let compact = Parser::new().parse(&xml).unwrap();
        let mut mutable = Parser::new().parse(&xml).unwrap();
        let outer = mutable.document_element().unwrap();
        let _ = mutable.element_mut(outer); // promote to Mutable
        let started = std::time::Instant::now();
        for doc in [&compact, &mutable] {
            let kids = doc.children(doc.document_element().unwrap());
            for &node in &kids {
                for opts in [XmlWriteOptions::pretty("  "), XmlWriteOptions::compact()] {
                    for ascii in [false, true] {
                        let mut expected = Vec::new();
                        doc.write_node_standalone_bytes(node, &opts, ascii, &mut expected);
                        let mut w = Counting {
                            out: Vec::new(),
                            max: 0,
                        };
                        doc.write_node_standalone_to_writer(node, &opts, ascii, &mut w)
                            .unwrap();
                        assert!(w.out == expected, "streamed output differs");
                        assert!(
                            w.max <= STREAM_CHUNK_FLUSH_BYTES + STREAM_MAX_STR_SLICE * 6,
                            "start tag was buffered: {} byte write",
                            w.max
                        );
                        let text = String::from_utf8(w.out).unwrap();
                        assert!(text.contains(" xmlns:p=\"urn:p\""));
                        let re = Parser::new().parse(&text).unwrap();
                        let rroot = re.document_element().unwrap();
                        let attr = if re.get_attribute(rroot, "big").is_some() {
                            "big"
                        } else {
                            "v"
                        };
                        if !ascii {
                            assert_eq!(re.get_attribute(rroot, attr), Some(value.as_str()));
                        }
                    }
                }
            }
        }
        // Linear work finishes in well under a second even unoptimized; the
        // quadratic rescan needed on the order of 10^11 byte comparisons.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "start tag injection is no longer linear: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn parallel_bytes_side_buffers_roll_back_oversized_children() {
        // PR #83 review: the wave size is an estimate, so one large child
        // could put nearly the whole output into a side buffer. Side buffers
        // are now capped (a debug assertion checks the bound) and children
        // that do not fit are written straight into `out` in document order.
        let opts = XmlWriteOptions::compact();
        for huge_at in [0usize, 30, 37, 99, 199] {
            let mut xml = String::from("<root>");
            for i in 0..200 {
                if i == huge_at {
                    xml.push_str("<huge a=\"&lt;\">");
                    xml.push_str(&"Ω&amp;".repeat(40_000));
                    xml.push_str("</huge>");
                } else {
                    xml.push_str(&format!("<e n=\"{i}\"><a>{i}</a><b>v{i}</b></e>"));
                }
            }
            xml.push_str("</root>");
            let doc = Parser::new().parse(&xml).unwrap();
            let root = doc.document_element().unwrap();
            let t = compact_tree(&doc);
            for ascii in [false, true] {
                let mut serial = Vec::new();
                doc.write_compact_subtree_bytes_fast(
                    t,
                    root.0 as u32,
                    &mut serial,
                    &opts,
                    &[],
                    ascii,
                );
                for threads in [2, 3, 4] {
                    for target in [4096, 64 * 1024] {
                        let mut out = Vec::new();
                        doc.write_compact_subtree_bytes_parallel(
                            t,
                            root.0 as u32,
                            &mut out,
                            &opts,
                            &[],
                            ascii,
                            target,
                            threads,
                        );
                        assert!(
                            out == serial,
                            "huge_at={huge_at} ascii={ascii} threads={threads} target={target}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn streaming_fallback_streams_large_inherited_namespace_declarations() {
        // PR #83 review: the fallback writer used to build one escaped
        // `String` of all inherited declarations before the first write.
        struct MaxWrite {
            out: Vec<u8>,
            max: usize,
        }
        impl std::io::Write for MaxWrite {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.max = self.max.max(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let big_uri = format!("urn:big:{}", "a&amp;b&lt;é".repeat(60_000));
        for child in ["<p:c a=\"1\">x<d/></p:c>", "<p:c a=\"1\"/>", "<p:c/>"] {
            let xml = format!("<o xmlns:p=\"{big_uri}\" xmlns:q=\"urn:q\"><q:w>{child}</q:w></o>");
            let parsed = Parser::new().parse(&xml).unwrap();
            let mut mutable = Parser::new().parse(&xml).unwrap();
            let mroot = mutable.document_element().unwrap();
            let _ = mutable.element_mut(mroot); // promote to Mutable
            for doc in [&parsed, &mutable] {
                let w = doc.first_child(doc.document_element().unwrap()).unwrap();
                let c = doc.first_child(w).unwrap();
                for opts in [XmlWriteOptions::compact(), XmlWriteOptions::pretty("  ")] {
                    for ascii in [false, true] {
                        let mut expected = Vec::new();
                        doc.write_node_standalone_bytes(c, &opts, ascii, &mut expected);
                        let text = String::from_utf8(expected.clone()).unwrap();
                        assert_eq!(text.matches(" xmlns:p=\"urn:big:").count(), 1);
                        let mut sink = MaxWrite {
                            out: Vec::new(),
                            max: 0,
                        };
                        doc.write_node_standalone_to_writer(c, &opts, ascii, &mut sink)
                            .unwrap();
                        assert!(sink.out == expected, "child={child} ascii={ascii}");
                        assert!(
                            sink.max <= STREAM_CHUNK_FLUSH_BYTES + STREAM_MAX_STR_SLICE * 6,
                            "single write of {} bytes",
                            sink.max
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn attr_compaction_keeps_starts_within_the_packed_limit() {
        // PR #83 review: repacking in node order moved a later node's range
        // past the packed start limit when an early node owned the last
        // (large) range of the arena.
        let mut doc = Parser::new()
            .parse("<r><a/><m/><c z=\"1\"/><d y=\"2\" x=\"3\"/></r>")
            .unwrap();
        let root = doc.document_element().unwrap();
        let kids = doc.children(root);
        let (a, m, c, d) = (kids[0], kids[1], kids[2], kids[3]);
        // `a` (first in node order) ends up owning the tail range.
        for name in ["p", "q", "r", "s"] {
            doc.set_attribute_compact(a, name, None, None, name)
                .unwrap();
        }
        let before = doc.node_to_xml(root);
        let starts = |doc: &Document| -> Vec<(usize, usize)> {
            let t = compact_tree(doc);
            [a, m, c, d]
                .iter()
                .map(|n| {
                    let node = t.nodes[n.0];
                    (node.elem_attr_start(), node.elem_attr_len())
                })
                .collect()
        };
        assert_eq!(starts(&doc), [(3, 4), (0, 0), (0, 1), (1, 2)]);
        // With a start limit of 3 the layout above is representable, but
        // node order would put `d` at start 5.
        let limit = 3;
        assert!(compact_tree_mut(&mut doc).compact_attr_storage_with_limit(limit));
        let packed = starts(&doc);
        assert_eq!(packed, [(3, 4), (0, 0), (0, 1), (1, 2)]);
        assert!(packed.iter().all(|&(start, _)| start <= limit));
        assert_eq!(doc.node_to_xml(root), before);
        // Dead slots are still dropped when repacking in physical order.
        assert_eq!(
            doc.remove_attribute_compact(d, "x", None)
                .unwrap()
                .as_deref(),
            Some("3")
        );
        assert_eq!(compact_tree(&doc).attrs.len(), 7);
        let before = doc.node_to_xml(root);
        assert!(compact_tree_mut(&mut doc).compact_attr_storage_with_limit(limit));
        assert_eq!(starts(&doc), [(2, 4), (0, 0), (0, 1), (1, 1)]);
        assert_eq!(compact_tree(&doc).attrs.len(), 6);
        assert_eq!(doc.node_to_xml(root), before);
        // Below the limit the cheaper node-order repack is used.
        assert!(compact_tree_mut(&mut doc).compact_attr_storage());
        assert_eq!(starts(&doc), [(0, 4), (0, 0), (4, 1), (5, 1)]);
        assert_eq!(doc.node_to_xml(root), before);
        // Later edits keep working on the repacked arena.
        doc.set_attribute_compact(d, "y", None, None, "changed")
            .unwrap();
        assert_eq!(doc.get_attribute(d, "y"), Some("changed"));
        assert_eq!(doc.get_attribute(a, "s"), Some("s"));
    }

    #[test]
    fn empty_attribute_values_survive_arena_truncation() {
        // PR #83 review: an empty value pointed at the arena tail without
        // extending it; shrinking or removing an earlier tail value then left
        // that offset out of bounds and reads panicked.
        for shrink_by_removal in [false, true] {
            for via_replace in [false, true] {
                let mut doc = Parser::new()
                    .parse("<r><a x=\"1\"/><b y=\"2\"/><c/></r>")
                    .unwrap();
                let root = doc.document_element().unwrap();
                let kids = doc.children(root);
                let (a, b, c) = (kids[0], kids[1], kids[2]);
                doc.set_attribute_compact(a, "x", None, None, "hello")
                    .unwrap();
                if via_replace {
                    // Replacement of an existing (source-backed) value.
                    doc.set_attribute_compact(b, "y", None, None, "").unwrap();
                } else {
                    // Replacement of a tail value written by an earlier edit.
                    doc.set_attribute_compact(b, "y", None, None, "tail")
                        .unwrap();
                    doc.set_attribute_compact(b, "y", None, None, "").unwrap();
                }
                if shrink_by_removal {
                    assert_eq!(
                        doc.remove_attribute_compact(a, "x", None)
                            .unwrap()
                            .as_deref(),
                        Some("hello")
                    );
                } else {
                    doc.set_attribute_compact(a, "x", None, None, "hi").unwrap();
                }
                assert_eq!(doc.get_attribute(b, "y"), Some(""));
                // A brand-new empty attribute, then truncation below it.
                doc.set_attribute_compact(c, "k", None, None, "value")
                    .unwrap();
                doc.set_attribute_compact(c, "e", None, None, "").unwrap();
                doc.set_attribute_compact(c, "k", None, None, "").unwrap();
                assert_eq!(
                    doc.remove_attribute_compact(c, "e", None)
                        .unwrap()
                        .as_deref(),
                    Some("")
                );
                doc.set_attribute_compact(c, "e", None, None, "").unwrap();
                assert!(compact_tree_mut(&mut doc).compact_attr_storage());
                doc.set_attribute_compact(c, "k", None, None, "v").unwrap();
                doc.set_attribute_compact(c, "k", None, None, "").unwrap();
                let ax = if shrink_by_removal { "" } else { " x=\"hi\"" };
                assert_eq!(
                    doc.node_to_xml(root),
                    format!("<r><a{ax}/><b y=\"\"/><c k=\"\" e=\"\"/></r>"),
                    "removal={shrink_by_removal} replace={via_replace}"
                );
                assert!(matches!(doc.storage, DocStorage::Compact(_)));
            }
        }
    }

    #[test]
    fn empty_imported_nodes_survive_attribute_truncation() {
        // PR #83 review: an imported empty comment / CDATA section / attribute
        // value references the arena tail without growing it, so the edit
        // region was not sealed and a later attribute shrink truncated past it.
        let src = Parser::new()
            .parse("<s><!----><![CDATA[]]><e v=\"\"/></s>")
            .unwrap();
        let src_kids = src.children(src.document_element().unwrap());
        assert_eq!(src_kids.len(), 3);
        // An owned (no source ranges) copy exercises the other copy modes.
        let mut owned = Document::create_compact_root_element("s", None, None, &[]);
        let owned_root = owned.document_element().unwrap();
        for &k in &src_kids {
            owned
                .import_subtree_with_ns(&src, k, false, Some(owned_root))
                .unwrap();
        }
        let owned_kids = owned.children(owned_root);
        for (from, nodes) in [(&src, &src_kids), (&owned, &owned_kids)] {
            for &node in nodes.iter() {
                for remove in [false, true] {
                    let mut dst = Document::create_compact_root_element("agg", None, None, &[]);
                    let root = dst.document_element().unwrap();
                    dst.set_attribute_compact(root, "Name", None, None, "a-long-value")
                        .unwrap();
                    let imported = dst
                        .import_subtree_with_ns(from, node, false, Some(root))
                        .unwrap();
                    if remove {
                        dst.remove_attribute_compact(root, "Name", None).unwrap();
                    } else {
                        dst.set_attribute_compact(root, "Name", None, None, "b")
                            .unwrap();
                    }
                    assert!(matches!(dst.storage, DocStorage::Compact(_)));
                    let expected_child = from.node_to_xml(node);
                    assert_eq!(dst.node_to_xml(imported), expected_child);
                    let name = if remove { "" } else { " Name=\"b\"" };
                    assert_eq!(
                        dst.node_to_xml(root),
                        format!("<agg{name}>{expected_child}</agg>")
                    );
                }
            }
        }
    }

    #[test]
    fn cached_namespace_interning_handles_distinct_uris_without_rescans() {
        // PR #83 review: only cache hits avoided the linear namespace scan.
        // Misses are now resolved from a cache that mirrors the destination
        // table, including entries interned behind the cache's back.
        let xml = |i: usize| {
            format!(
                "<n{i}:e xmlns:n{i}=\"urn:distinct:{i}\" xmlns:s=\"urn:shared\"><s:c/></n{i}:e>"
            )
        };
        let texts: Vec<String> = (0..600).map(xml).collect();
        let sources: Vec<Document<'_>> = texts
            .iter()
            .map(|text| Parser::new().parse(text).unwrap())
            .collect();
        let mut plain = Document::create_compact_root_element("agg", None, None, &[]);
        let mut cached = Document::create_compact_root_element("agg", None, None, &[]);
        let mut second = Document::create_compact_root_element("agg", None, None, &[]);
        let (proot, croot, sroot) = (
            plain.document_element().unwrap(),
            cached.document_element().unwrap(),
            second.document_element().unwrap(),
        );
        let mut cache = CompactImportCache::new();
        for (i, src) in sources.iter().enumerate() {
            let e = src.document_element().unwrap();
            plain
                .import_subtree_with_ns(src, e, true, Some(proot))
                .unwrap();
            if i % 7 == 3 {
                // Interned without the cache: it must resynchronise.
                cached
                    .import_subtree_with_ns(src, e, true, Some(croot))
                    .unwrap();
            } else {
                cached
                    .import_subtree_with_ns_cached(src, e, true, Some(croot), &mut cache)
                    .unwrap();
            }
        }
        // Every source again: all hits now, no new table entries.
        let table_len = compact_tree(&cached).namespaces.len();
        for src in &sources {
            let e = src.document_element().unwrap();
            plain
                .import_subtree_with_ns(src, e, true, Some(proot))
                .unwrap();
            cached
                .import_subtree_with_ns_cached(src, e, true, Some(croot), &mut cache)
                .unwrap();
        }
        assert_eq!(compact_tree(&cached).namespaces.len(), table_len);
        assert_eq!(table_len, 601);
        assert_eq!(cached.node_to_xml(croot), plain.node_to_xml(proot));
        let t = compact_tree(&cached);
        for (id, uri) in t.namespaces.iter().enumerate() {
            assert_eq!(cache.ns_cache.cached_id(uri), Some(id as u16), "{uri}");
        }
        // Reusing the cache for another destination rebinds it instead of
        // trusting ids (or "known absent" answers) of the first one, and a
        // clone of a destination never shares its binding.
        let mut clone = cached.clone();
        let clone_root = clone.document_element().unwrap();
        for src in sources.iter().rev().take(40) {
            let e = src.document_element().unwrap();
            second
                .import_subtree_with_ns_cached(src, e, true, Some(sroot), &mut cache)
                .unwrap();
        }
        let extra_text = xml(9_999);
        let extra = Parser::new().parse(&extra_text).unwrap();
        let extra_root = extra.document_element().unwrap();
        clone
            .import_subtree_with_ns_cached(&extra, extra_root, true, Some(clone_root), &mut cache)
            .unwrap();
        cached
            .import_subtree_with_ns_cached(&extra, extra_root, true, Some(croot), &mut cache)
            .unwrap();
        for doc in [&second, &clone, &cached] {
            let t = compact_tree(doc);
            let mut uris: Vec<&str> = t.namespaces.iter().map(|u| u.as_ref()).collect();
            let total = uris.len();
            uris.sort_unstable();
            uris.dedup();
            assert_eq!(uris.len(), total, "namespace table holds duplicates");
            let text = doc.node_to_xml(doc.document_element().unwrap());
            Parser::new().parse(&text).unwrap();
        }
        assert_eq!(compact_tree(&second).namespaces.len(), 41);
        assert_eq!(compact_tree(&cached).namespaces.len(), 602);
        assert_eq!(compact_tree(&clone).namespaces.len(), 602);
    }

    struct SerializeSpawnBudgetGuard;

    impl SerializeSpawnBudgetGuard {
        fn new(budget: usize) -> Self {
            TEST_SERIALIZE_SPAWN_BUDGET.with(|c| c.set(Some(budget)));
            Self
        }
    }

    impl Drop for SerializeSpawnBudgetGuard {
        fn drop(&mut self) {
            TEST_SERIALIZE_SPAWN_BUDGET.with(|c| c.set(None));
        }
    }

    #[test]
    fn compact_attribute_remove_triggers_gc_without_subsequent_sets() {
        // PR #83 review (#4901016312): removing many non-tail attributes and
        // then only reading or importing left dead slots and dead edit bytes
        // uncollected because only `set_attribute_compact` checked GC.
        //
        // Case 1: dead attribute slots cross ATTR_GC_MIN_DEAD_SLOTS via removal.
        let mut xml = String::from("<r>");
        for i in 0..1600 {
            xml.push_str(&format!("<e a=\"v{i}\" b=\"keep{i}\"/>"));
        }
        xml.push_str("<tail z=\"anchor\"/></r>");
        let mut doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let kids = doc.children(root);
        let initial_attrs = compact_tree(&doc).attrs.len();
        for &kid in &kids[..1600] {
            assert!(doc
                .remove_attribute_compact(kid, "a", None)
                .unwrap()
                .is_some());
        }
        let t = compact_tree(&doc);
        assert!(
            t.attrs.len() < initial_attrs - 1000,
            "removals alone did not compact dead slots: {} -> {}",
            initial_attrs,
            t.attrs.len()
        );
        assert!(
            t.dead_attr_slots < 1024,
            "dead_attr_slots={}",
            t.dead_attr_slots
        );
        for (i, &kid) in kids[..1600].iter().enumerate() {
            assert_eq!(doc.get_attribute(kid, "a"), None);
            assert_eq!(
                doc.get_attribute(kid, "b"),
                Some(format!("keep{i}").as_str())
            );
        }
        assert_eq!(doc.get_attribute(kids[1600], "z"), Some("anchor"));

        // Case 2: dead edit bytes cross ATTR_GC_MIN_DEAD_BYTES via removal of
        // non-tail edited values (with a tail edited attribute pinning the end).
        let mut doc2 = Parser::new().parse("<r><a/><b/><tail/></r>").unwrap();
        let root2 = doc2.document_element().unwrap();
        let kids2 = doc2.children(root2);
        let big = "x".repeat(8192);
        doc2.set_attribute_compact(kids2[0], "big", None, None, &big)
            .unwrap();
        doc2.set_attribute_compact(kids2[2], "pin", None, None, "tail")
            .unwrap();
        assert!(compact_tree(&doc2).edit_str().len() >= 8192);
        assert_eq!(
            doc2.remove_attribute_compact(kids2[0], "big", None)
                .unwrap(),
            Some(big)
        );
        let t2 = compact_tree(&doc2);
        assert!(
            t2.edit_str().len() < 128,
            "removed non-tail edited value was not reclaimed: {} bytes left",
            t2.edit_str().len()
        );
        assert_eq!(t2.edit_dead_bytes, 0);
        assert_eq!(doc2.get_attribute(kids2[2], "pin"), Some("tail"));
        assert_eq!(
            doc2.node_to_xml(root2),
            "<r><a/><b/><tail pin=\"tail\"/></r>"
        );

        // Case 3: replacing a large non-tail attribute value with "" reclaims
        // it immediately without waiting for another edit, and removing a large
        // tail attribute drops the oversized empty edit buffer.
        let mut doc3 = Parser::new().parse("<r><a/><tail/></r>").unwrap();
        let root3 = doc3.document_element().unwrap();
        let kids3 = doc3.children(root3);
        doc3.set_attribute_compact(kids3[0], "big", None, None, &"q".repeat(16_384))
            .unwrap();
        doc3.set_attribute_compact(kids3[1], "pin", None, None, "tail")
            .unwrap();
        doc3.set_attribute_compact(kids3[0], "big", None, None, "")
            .unwrap();
        assert!(
            compact_tree(&doc3).edit_str().len() < 128,
            "single large replacement did not trigger GC: {} bytes left",
            compact_tree(&doc3).edit_str().len()
        );
        doc3.set_attribute_compact(kids3[1], "huge", None, None, &"w".repeat(16_384))
            .unwrap();
        assert!(doc3
            .remove_attribute_compact(kids3[1], "huge", None)
            .unwrap()
            .is_some());
        assert!(doc3
            .remove_attribute_compact(kids3[1], "pin", None)
            .unwrap()
            .is_some());
        assert!(doc3
            .remove_attribute_compact(kids3[0], "big", None)
            .unwrap()
            .is_some());
        let tree = compact_tree(&doc3);
        assert!(tree.edit_str().is_empty());
        assert!(
            tree.edit_strings
                .as_ref()
                .is_none_or(|buf| buf.capacity() <= 4096),
            "empty oversized edit buffer was not released"
        );
    }

    #[test]
    fn compact_attribute_edits_reclaim_storage_across_interleaved_imports() {
        // PR #83 review (#4901016331): sealing the edit region on every import
        // made prior attribute-edit strings permanently unreclaimable, so a
        // bulk import loop updating a large attribute between small imports
        // retained every prior value.
        let src = Parser::new()
            .parse("<s><item k=\"v\">ok</item></s>")
            .unwrap();
        let item = src.first_child(src.document_element().unwrap()).unwrap();
        let mut dst = Document::create_compact_root_element("agg", None, None, &[]);
        let root = dst.document_element().unwrap();
        let mut cache = CompactImportCache::new();

        // Sub-case A: single large attribute updated between 300 small imports.
        let payload_len = 4096;
        for i in 0..300 {
            let val = format!("{i:04}{}", "A".repeat(payload_len - 4));
            dst.set_attribute_compact(root, "big", None, None, &val)
                .unwrap();
            dst.import_subtree_with_ns_cached(&src, item, true, Some(root), &mut cache)
                .unwrap();
        }
        assert!(matches!(dst.storage, DocStorage::Compact(_)));
        let t = compact_tree(&dst);
        assert!(
            t.edit_str().len() <= payload_len + 16,
            "edit_strings grew across imports: {} bytes",
            t.edit_str().len()
        );
        assert!(
            t.owned_strings.len() < 300 * 64,
            "old edit values leaked into owned_strings: {} bytes",
            t.owned_strings.len()
        );
        let expected_last = format!("{:04}{}", 299, "A".repeat(payload_len - 4));
        assert_eq!(dst.get_attribute(root, "big"), Some(expected_last.as_str()));

        // Sub-case B: two alternating large attributes between imports under a
        // tight edit_limit that fits the live values but not uncollected history.
        let mut dst2 = Document::create_compact_root_element("agg", None, None, &[]);
        let root2 = dst2.document_element().unwrap();
        let mut cache2 = CompactImportCache::new();
        let edit_limit = 64 * 1024;
        for i in 0..100 {
            let va = format!("a{i:03}{}", "x".repeat(2048));
            let vb = format!("b{i:03}{}", "y".repeat(2048));
            let input = dst2.input;
            compact_tree_mut(&mut dst2)
                .set_attribute_compact_with_limits(
                    root2.0,
                    input,
                    "a",
                    None,
                    None,
                    &va,
                    edit_limit,
                    usize::MAX,
                )
                .unwrap();
            dst2.import_subtree_with_ns_cached(&src, item, true, Some(root2), &mut cache2)
                .unwrap();
            let input = dst2.input;
            compact_tree_mut(&mut dst2)
                .set_attribute_compact_with_limits(
                    root2.0,
                    input,
                    "b",
                    None,
                    None,
                    &vb,
                    edit_limit,
                    usize::MAX,
                )
                .unwrap();
        }
        assert!(compact_tree(&dst2).edit_str().len() < edit_limit);
        let last_a = format!("a099{}", "x".repeat(2048));
        let last_b = format!("b099{}", "y".repeat(2048));
        assert_eq!(dst2.get_attribute(root2, "a"), Some(last_a.as_str()));
        assert_eq!(dst2.get_attribute(root2, "b"), Some(last_b.as_str()));

        // Importing a compact document that has live strings in `edit_strings`
        // (WholeOwned + SourceRange + PerString paths) preserves every attribute.
        let mut third = Document::create_compact_root_element("wrap", None, None, &[]);
        let wroot = third.document_element().unwrap();
        let imported_whole = third
            .import_subtree_with_ns(&dst2, root2, true, Some(wroot))
            .unwrap();
        assert_eq!(
            third.get_attribute(imported_whole, "a"),
            Some(last_a.as_str())
        );
        assert_eq!(
            third.get_attribute(imported_whole, "b"),
            Some(last_b.as_str())
        );
        // Also verify parsed source with an edited attribute (SourceRange path).
        let mut parsed_src = Parser::new().parse("<s orig=\"1\"><c/></s>").unwrap();
        let ps_root = parsed_src.document_element().unwrap();
        parsed_src
            .set_attribute_compact(ps_root, "edited", None, None, "from-edit-arena")
            .unwrap();
        let imported_src = third
            .import_subtree_with_ns(&parsed_src, ps_root, true, Some(wroot))
            .unwrap();
        assert_eq!(third.get_attribute(imported_src, "orig"), Some("1"));
        assert_eq!(
            third.get_attribute(imported_src, "edited"),
            Some("from-edit-arena")
        );
        // Materializing an element with edited attributes works too.
        let elem = third.element(imported_whole).unwrap();
        assert_eq!(elem.get_attribute("a"), Some(last_a.as_str()));
        assert_eq!(elem.get_attribute("b"), Some(last_b.as_str()));
        // Reparse round-trip check.
        let xml_out = third.node_to_xml(wroot);
        let reparsed = Parser::new().parse(&xml_out).unwrap();
        assert_eq!(
            reparsed.get_attribute(
                reparsed.children(reparsed.document_element().unwrap())[0],
                "a"
            ),
            Some(last_a.as_str())
        );
    }

    #[test]
    fn streaming_writer_bounds_large_cdata_comment_and_pi_sanitization() {
        // PR #83 review (#4901016346): streaming fallback and compact writer
        // must stream CDATA splitting, comment sanitization, and PI data
        // sanitization directly without buffering a full-node copy.
        struct MaxWrite {
            out: Vec<u8>,
            max: usize,
            calls: usize,
        }
        impl std::io::Write for MaxWrite {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.max = self.max.max(buf.len());
                self.calls += 1;
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut doc = Document::new();
        let outer = doc.create_element(QName {
            namespace_uri: Some(Cow::Borrowed("urn:outer")),
            prefix: Some(Cow::Borrowed("o")),
            local_name: Cow::Borrowed("outer"),
        });
        if let Some(NodeKind::Element(e)) = doc.node_kind_mut(outer) {
            e.namespace_declarations
                .push((Cow::Borrowed("o"), Cow::Borrowed("urn:outer")));
        }
        let root = doc.root();
        doc.append_child(root, outer);
        let inner = doc.create_element(QName::local("inner"));
        doc.append_child(outer, inner);

        let cdata_payload = format!("{}]]>\0{}", "c".repeat(120_000), "d".repeat(120_000));
        let comment_payload = format!("{}--\u{FFFE}{}-", "m".repeat(120_000), "n".repeat(120_000));
        let pi_payload = format!("{}?>\x01{}", "p".repeat(120_000), "q".repeat(120_000));
        let cdata_node = doc.create_cdata(cdata_payload);
        let comment_node = doc.create_comment(comment_payload);
        let pi_node = doc.create_processing_instruction("target", Some(pi_payload.into()));
        doc.append_child(inner, cdata_node);
        doc.append_child(inner, comment_node);
        doc.append_child(inner, pi_node);

        let opts = XmlWriteOptions::compact();
        for ascii in [false, true] {
            let mut expected = Vec::new();
            doc.write_node_standalone_bytes(inner, &opts, ascii, &mut expected);
            let mut sink = MaxWrite {
                out: Vec::new(),
                max: 0,
                calls: 0,
            };
            doc.write_node_standalone_to_writer(inner, &opts, ascii, &mut sink)
                .unwrap();
            assert_eq!(sink.out, expected, "ascii={ascii}");
            assert!(
                sink.max <= STREAM_CHUNK_FLUSH_BYTES + STREAM_MAX_STR_SLICE * 6 + 64,
                "ascii={ascii}: chunk {} exceeded streaming bound",
                sink.max
            );
            assert!(
                sink.calls >= 8,
                "ascii={ascii}: expected multiple streamed chunks, got {}",
                sink.calls
            );
            // Output must be well-formed XML (no unsplit `]]>`, `--`, `?>`).
            let text = std::str::from_utf8(&sink.out).unwrap();
            Parser::new().parse(text).unwrap();
        }
    }

    #[test]
    fn parallel_serializers_bound_wave_child_id_collection() {
        // PR #83 review (#4901016360): parallel serializers must collect child
        // IDs one bounded wave at a time via a sibling cursor rather than
        // collecting every direct child ID upfront.
        let count = PARALLEL_MAX_WAVE_CHILDREN + 1500;
        let mut xml = String::with_capacity(count * 16 + 16);
        xml.push_str("<r>");
        for i in 0..count {
            xml.push_str(&format!("<c i=\"{i}\"/>"));
        }
        xml.push_str("</r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let t = compact_tree(&doc);
        let opts = XmlWriteOptions::compact();

        let mut serial = Vec::new();
        doc.write_compact_subtree_bytes_fast(t, root.0 as u32, &mut serial, &opts, &[], false);

        // 1. Parallel bytes path with a huge wave target (so only
        //    PARALLEL_MAX_WAVE_CHILDREN caps the wave vector).
        TEST_SERIALIZE_PEAK_WAVE_LEN.with(|c| c.set(0));
        let mut par_bytes = Vec::new();
        doc.write_compact_subtree_bytes_parallel(
            t,
            root.0 as u32,
            &mut par_bytes,
            &opts,
            &[],
            false,
            1 << 30,
            4,
        );
        let peak_bytes = TEST_SERIALIZE_PEAK_WAVE_LEN.with(|c| c.get());
        assert_eq!(par_bytes, serial);
        assert!(peak_bytes > 0);
        assert!(
            peak_bytes <= PARALLEL_MAX_WAVE_CHILDREN,
            "bytes serializer collected {peak_bytes} IDs in one wave (> {PARALLEL_MAX_WAVE_CHILDREN})"
        );

        // 2. Parallel streaming writer path.
        TEST_SERIALIZE_PEAK_WAVE_LEN.with(|c| c.set(0));
        let mut par_stream = Vec::new();
        doc.write_compact_subtree_parallel_to_writer(
            t,
            root.0 as u32,
            &opts,
            &[],
            false,
            &mut par_stream,
            4,
        )
        .unwrap();
        let peak_stream = TEST_SERIALIZE_PEAK_WAVE_LEN.with(|c| c.get());
        assert_eq!(par_stream, serial);
        assert!(peak_stream > 0);
        assert!(
            peak_stream <= PARALLEL_MAX_WAVE_CHILDREN,
            "streaming serializer collected {peak_stream} IDs in one wave (> {PARALLEL_MAX_WAVE_CHILDREN})"
        );
    }

    #[test]
    fn parallel_bytes_serializer_falls_back_serially_when_worker_spawn_fails() {
        // PR #83 review (#4901016373): if the OS refuses to create a worker
        // thread, `write_compact_subtree_bytes_parallel` must not panic and
        // must use the available workers or the caller, preserving document order.
        let mut xml = String::from("<r xmlns:n=\"urn:n\">");
        for i in 0..320 {
            if i == 77 {
                xml.push_str(&format!("<big>{}</big>", "z".repeat(40_000)));
            } else {
                xml.push_str(&format!("<n:e i=\"{i}\">Å{i}</n:e>"));
            }
        }
        xml.push_str("</r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let t = compact_tree(&doc);
        let opts = XmlWriteOptions::compact();

        for ascii in [false, true] {
            let mut serial = Vec::new();
            doc.write_compact_subtree_bytes_fast(t, root.0 as u32, &mut serial, &opts, &[], ascii);
            for budget in [0usize, 1, 2, 4] {
                let _guard = SerializeSpawnBudgetGuard::new(budget);
                let mut out = Vec::new();
                doc.write_compact_subtree_bytes_parallel(
                    t,
                    root.0 as u32,
                    &mut out,
                    &opts,
                    &[],
                    ascii,
                    8 * 1024,
                    4,
                );
                assert_eq!(
                    out, serial,
                    "spawn failure fallback mismatch (ascii={ascii}, budget={budget})"
                );
            }
        }
    }

    #[test]
    fn parallel_writer_serializer_falls_back_serially_when_worker_spawn_fails() {
        // PR #83 review (#4901016382): if the OS refuses to create a worker
        // thread, `write_compact_subtree_parallel_to_writer` must not panic
        // and must preserve document order even with fewer or zero workers.
        struct MaxWrite {
            out: Vec<u8>,
            max: usize,
        }
        impl std::io::Write for MaxWrite {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.max = self.max.max(buf.len());
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut xml = String::from("<r xmlns:n=\"urn:n\">");
        for i in 0..320 {
            if i == 111 {
                xml.push_str(&format!("<big>{}</big>", "q".repeat(120_000)));
            } else {
                xml.push_str(&format!("<n:e i=\"{i}\">é{i}</n:e>"));
            }
        }
        xml.push_str("</r>");
        let doc = Parser::new().parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        let t = compact_tree(&doc);
        let opts = XmlWriteOptions::compact();

        for ascii in [false, true] {
            let mut serial = Vec::new();
            doc.write_compact_subtree_bytes_fast(t, root.0 as u32, &mut serial, &opts, &[], ascii);
            for budget in [0usize, 1, 2, 4] {
                let _guard = SerializeSpawnBudgetGuard::new(budget);
                let mut sink = MaxWrite {
                    out: Vec::new(),
                    max: 0,
                };
                doc.write_compact_subtree_parallel_to_writer(
                    t,
                    root.0 as u32,
                    &opts,
                    &[],
                    ascii,
                    &mut sink,
                    4,
                )
                .unwrap();
                assert_eq!(
                    sink.out, serial,
                    "streaming spawn failure fallback mismatch (ascii={ascii}, budget={budget})"
                );
                assert!(
                    sink.max <= PARALLEL_WORKER_HARD_CAP,
                    "write {} exceeded worker hard cap (budget={budget})",
                    sink.max
                );
            }
        }
    }

    // -----------------------------------------------------------------------
    // cleanup_namespaces, remove_namespace_declaration & import dedup tests
    // -----------------------------------------------------------------------

    /// Independent semantic snapshot of a document (expanded Clark names,
    /// sorted expanded attributes, text, comments, PIs, CDATA) ignoring
    /// namespace prefixes and declaration placement.
    fn expanded_semantic_snapshot(doc: &Document<'_>, root: NodeId) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            match doc.node_kind(id) {
                Some(NodeKind::Element(el)) => {
                    let tag = match el.name.namespace_uri.as_deref() {
                        Some(u) if !u.is_empty() => format!("{{{u}}}{}", el.name.local_name),
                        _ => el.name.local_name.to_string(),
                    };
                    let mut attrs: Vec<(String, String)> = el
                        .attributes
                        .iter()
                        .map(|a| {
                            let k = match a.name.namespace_uri.as_deref() {
                                Some(u) if !u.is_empty() => {
                                    format!("{{{u}}}{}", a.name.local_name)
                                }
                                _ => a.name.local_name.to_string(),
                            };
                            (k, a.value.to_string())
                        })
                        .collect();
                    attrs.sort();
                    out.push(format!("E:{tag}:{attrs:?}"));
                    let children = doc.children(id);
                    for &c in children.iter().rev() {
                        stack.push(c);
                    }
                }
                Some(NodeKind::Text(t)) => out.push(format!("T:{t}")),
                Some(NodeKind::CData(t)) => out.push(format!("CD:{t}")),
                Some(NodeKind::Comment(t)) => out.push(format!("CM:{t}")),
                Some(NodeKind::ProcessingInstruction(pi)) => {
                    out.push(format!("PI:{}:{:?}", pi.target, pi.data));
                }
                _ => {}
            }
        }
        out
    }

    fn c14n_bytes(doc: &Document<'_>, exclusive: bool) -> Vec<u8> {
        use crate::c14n::C14nStreamOptions;
        let opts = C14nStreamOptions {
            exclusive,
            with_comments: true,
            include_top_level_misc: true,
            inclusive_prefixes: &[],
            skip_node: None,
            id_attrs: &[],
            initial_ids: &[],
            expected_root_id: None,
        };
        let mut buf = Vec::new();
        doc.stream_c14n_chunks(&opts, |chunk| -> Result<(), ()> {
            buf.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        buf
    }

    /// Run `cleanup_namespaces` on both Compact and Mutable storage, asserting:
    /// 1. Compact stays compact and preserves `compact_serializable`.
    /// 2. Compact and Mutable produce byte-identical XML and C14N bytes.
    /// 3. Cleanup is one-pass idempotent on both storages.
    /// 4. Reparsing produces the exact same expanded semantic tree as the input.
    fn assert_cleanup_parity(
        xml: &str,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
    ) -> String {
        let orig = Parser::new().parse(xml).unwrap();
        let orig_root = orig.document_element().unwrap();
        let orig_sem = expanded_semantic_snapshot(&orig, orig_root);

        let mut compact_doc = Parser::new().parse(xml).unwrap();
        assert!(compact_doc.is_compact());
        let c_root = compact_doc.document_element().unwrap();
        assert!(compact_doc.cleanup_namespaces(c_root, top_nsmap, keep_ns_prefixes));
        assert!(
            compact_doc.is_compact(),
            "cleanup_namespaces unexpectedly promoted compact document to Mutable"
        );
        assert!(
            compact_tree(&compact_doc).compact_serializable,
            "cleanup_namespaces unexpectedly cleared compact_serializable"
        );
        let c_xml = compact_doc.to_xml();

        // Idempotence on compact.
        assert!(compact_doc.cleanup_namespaces(c_root, top_nsmap, keep_ns_prefixes));
        assert_eq!(
            compact_doc.to_xml(),
            c_xml,
            "compact cleanup_namespaces was not one-pass idempotent"
        );

        let mut mut_doc = Parser::new().parse(xml).unwrap();
        mut_doc.ensure_mutable();
        assert!(!mut_doc.is_compact());
        let m_root = mut_doc.document_element().unwrap();
        assert!(mut_doc.cleanup_namespaces(m_root, top_nsmap, keep_ns_prefixes));
        let m_xml = mut_doc.to_xml();
        assert_eq!(
            c_xml, m_xml,
            "compact vs mutable cleanup_namespaces mismatch"
        );

        // Idempotence on mutable.
        assert!(mut_doc.cleanup_namespaces(m_root, top_nsmap, keep_ns_prefixes));
        assert_eq!(
            mut_doc.to_xml(),
            m_xml,
            "mutable cleanup_namespaces was not one-pass idempotent"
        );

        // C14N parity (both inclusive and exclusive).
        assert_eq!(
            c14n_bytes(&compact_doc, false),
            c14n_bytes(&mut_doc, false),
            "inclusive C14N compact vs mutable mismatch"
        );
        assert_eq!(
            c14n_bytes(&compact_doc, true),
            c14n_bytes(&mut_doc, true),
            "exclusive C14N compact vs mutable mismatch"
        );

        // Round-trip semantic equivalence after reparse.
        let reparsed = Parser::new()
            .parse(&c_xml)
            .unwrap_or_else(|e| panic!("cleaned XML failed to reparse: {e}\n{c_xml}"));
        let r_root = reparsed.document_element().unwrap();
        assert_eq!(
            expanded_semantic_snapshot(&reparsed, r_root),
            orig_sem,
            "expanded semantic tree changed after cleanup + reparse:\n{c_xml}"
        );
        c_xml
    }

    #[test]
    fn cleanup_namespaces_pyff_364_saml_aggregate_compact_and_mutable() {
        let md = "urn:oasis:names:tc:SAML:2.0:metadata";
        let ds = "http://www.w3.org/2000/09/xmldsig#";
        let mdui = "urn:oasis:names:tc:SAML:metadata:ui";
        let mdattr = "urn:oasis:names:tc:SAML:metadata:attribute";
        let mdrpi = "urn:oasis:names:tc:SAML:metadata:rpi";
        let shibmd = "urn:mace:shibboleth:metadata:1.0";
        let saml = "urn:oasis:names:tc:SAML:2.0:assertion";
        let xs = "http://www.w3.org/2001/XMLSchema";
        let xsi = "http://www.w3.org/2001/XMLSchema-instance";

        let src_xml = concat!(
            r#"<EntitiesDescriptor xmlns="urn:oasis:names:tc:SAML:2.0:metadata">"#,
            r#"<ns0:EntityDescriptor xmlns:ns0="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ns1="urn:oasis:names:tc:SAML:metadata:rpi" xmlns:ns2="urn:oasis:names:tc:SAML:metadata:ui" xmlns:ns3="http://www.w3.org/2000/09/xmldsig#" xmlns:ns4="urn:mace:shibboleth:metadata:1.0" entityID="https://idp.example.org/idp">"#,
            r#"<ns0:Extensions><ns1:RegistrationInfo registrationAuthority="https://fed.example.org/"/></ns0:Extensions>"#,
            r#"<ns0:IDPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">"#,
            r#"<ns0:Extensions><ns4:Scope regexp="false">example.org</ns4:Scope><ns2:UIInfo><ns2:DisplayName xml:lang="en">Example IdP</ns2:DisplayName></ns2:UIInfo></ns0:Extensions>"#,
            r#"<ns0:KeyDescriptor use="signing"><ns3:KeyInfo><ns3:KeyName>k</ns3:KeyName></ns3:KeyInfo></ns0:KeyDescriptor>"#,
            r#"</ns0:IDPSSODescriptor></ns0:EntityDescriptor>"#,
            r#"<ns0:EntityDescriptor xmlns:ns0="urn:oasis:names:tc:SAML:2.0:metadata" xmlns:ns1="urn:oasis:names:tc:SAML:metadata:attribute" xmlns:ns2="urn:oasis:names:tc:SAML:2.0:assertion" xmlns:ns3="urn:oasis:names:tc:SAML:metadata:rpi" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" entityID="https://sp.example.org/sp">"#,
            r#"<ns0:Extensions><ns3:RegistrationInfo registrationAuthority="https://fed.example.org/"/><ns1:EntityAttributes><ns2:Attribute Name="ec"><ns2:AttributeValue xsi:type="xs:string">rs</ns2:AttributeValue></ns2:Attribute></ns1:EntityAttributes></ns0:Extensions>"#,
            r#"<ns0:ContactPerson xmlns:remd="http://refeds.org/metadata" contactType="other" remd:contactType="sec"><ns0:EmailAddress>mailto:sec@example.org</ns0:EmailAddress></ns0:ContactPerson>"#,
            r#"</ns0:EntityDescriptor></EntitiesDescriptor>"#
        );
        let src = Parser::new().parse(src_xml).unwrap();
        let entities = src.children(src.document_element().unwrap());
        assert_eq!(entities.len(), 2);

        // Build aggregate root with pyFF's NS first, followed by entity namespaces
        // (matching `entitiesdescriptor()` in pyFF).
        let root_decls = [
            ("md", md),
            ("ds", ds),
            ("mdui", mdui),
            ("mdattr", mdattr),
            ("mdrpi", mdrpi),
            ("shibmd", shibmd),
            ("saml", saml),
            ("xs", xs),
            ("xsi", xsi),
            ("unused_pyff", "urn:example:unused-pyff"),
            ("", md),
            ("ns0", md),
            ("ns1", mdattr),
            ("ns2", saml),
            ("ns3", mdrpi),
            ("ns4", shibmd),
        ];

        let mut agg = Document::create_compact_root_element(
            "EntitiesDescriptor",
            Some(md),
            Some("md"),
            &root_decls,
        );
        let agg_root = agg.document_element().unwrap();
        for &e in &entities {
            agg.import_subtree_with_ns(&src, e, true, Some(agg_root))
                .unwrap();
        }
        assert!(agg.is_compact());
        let pre_xml = agg.to_xml();
        assert!(pre_xml.contains("ns0:EntityDescriptor"));

        assert!(agg.cleanup_namespaces(agg_root, &[], &["xs"]));
        assert!(agg.is_compact());
        assert!(compact_tree(&agg).compact_serializable);

        let cleaned = agg.to_xml();
        assert!(!cleaned.contains("ns0"));
        assert!(!cleaned.contains("ns1"));
        assert!(!cleaned.contains("ns2"));
        assert!(!cleaned.contains("ns3"));
        assert!(!cleaned.contains("ns4"));
        assert!(!cleaned.contains("unused_pyff"));
        assert!(cleaned.starts_with("<md:EntitiesDescriptor "));
        assert!(cleaned.contains("<md:EntityDescriptor "));
        assert!(cleaned.contains("<mdrpi:RegistrationInfo "));
        assert!(cleaned.contains("<mdui:UIInfo>"));
        assert!(cleaned.contains("<ds:KeyInfo>"));
        assert!(cleaned.contains("<shibmd:Scope "));
        assert!(cleaned.contains("<mdattr:EntityAttributes>"));
        assert!(cleaned.contains("<saml:AttributeValue xsi:type=\"xs:string\">"));
        // Root keeps xs (via keep_ns_prefixes) and xsi (via xsi:type).
        let mut root_decls_after: Vec<(&str, &str)> = Vec::new();
        agg.for_each_ns_decl(agg_root, |p, u| root_decls_after.push((p, u)));
        assert_eq!(
            root_decls_after,
            vec![
                ("md", md),
                ("ds", ds),
                ("mdui", mdui),
                ("mdattr", mdattr),
                ("mdrpi", mdrpi),
                ("shibmd", shibmd),
                ("saml", saml),
                ("xs", xs),
                ("xsi", xsi),
            ]
        );
        // Only ContactPerson below root still declares a namespace (`remd`).
        assert!(cleaned.contains(r#"<md:ContactPerson xmlns:remd="http://refeds.org/metadata""#));

        // Verify parity against Mutable path on the same pre-cleaned XML.
        let mut_out = assert_cleanup_parity(&pre_xml, &[], &["xs"]);
        assert_eq!(cleaned, mut_out);
    }

    #[test]
    fn cleanup_namespaces_nested_redundant_and_unused_declarations() {
        let xml = concat!(
            r#"<md:EntitiesDescriptor xmlns:md="urn:md" xmlns:ds="urn:ds" xmlns:mdrpi="urn:rpi" xmlns:unused="urn:unused">"#,
            r#"<md:EntityDescriptor>"#,
            r#"<md:Extensions xmlns:unused2="urn:u2">"#,
            r#"<mdrpi:RegistrationInfo xmlns:mdrpi="urn:rpi"/>"#,
            r#"<x:RegistrationInfo xmlns:x="urn:rpi"/>"#,
            r#"</md:Extensions>"#,
            r#"<ds:KeyInfo xmlns:ds="urn:ds"><ds:KeyName>k</ds:KeyName></ds:KeyInfo>"#,
            r#"<md:ContactPerson xmlns:remd="urn:remd" remd:type="sec"/>"#,
            r#"</md:EntityDescriptor></md:EntitiesDescriptor>"#
        );
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(
            out,
            concat!(
                r#"<md:EntitiesDescriptor xmlns:md="urn:md" xmlns:ds="urn:ds" xmlns:mdrpi="urn:rpi">"#,
                r#"<md:EntityDescriptor>"#,
                r#"<md:Extensions>"#,
                r#"<mdrpi:RegistrationInfo/>"#,
                r#"<mdrpi:RegistrationInfo/>"#,
                r#"</md:Extensions>"#,
                r#"<ds:KeyInfo><ds:KeyName>k</ds:KeyName></ds:KeyInfo>"#,
                r#"<md:ContactPerson xmlns:remd="urn:remd" remd:type="sec"/>"#,
                r#"</md:EntityDescriptor></md:EntitiesDescriptor>"#
            )
        );
    }

    #[test]
    fn cleanup_namespaces_keep_ns_prefixes_qnames_and_shadowing() {
        // Case 1: keep `xs`, prune genuinely unused `xsd`, drop redundant `xs` on child.
        let xml1 = concat!(
            r#"<md:Root xmlns:md="urn:md" xmlns:xs="urn:xs" xmlns:xsd="urn:xs" xmlns:xsi="urn:xsi">"#,
            r#"<md:Val xmlns:xs="urn:xs" xmlns:xsi="urn:xsi" xsi:type="xs:string">a</md:Val>"#,
            r#"</md:Root>"#
        );
        let out1 = assert_cleanup_parity(xml1, &[], &["xs"]);
        assert_eq!(
            out1,
            r#"<md:Root xmlns:md="urn:md" xmlns:xs="urn:xs" xmlns:xsi="urn:xsi"><md:Val xsi:type="xs:string">a</md:Val></md:Root>"#
        );

        // Case 2: keep `xsd` on root and `local` on child; prune unused `xs` on root.
        let xml2 = concat!(
            r#"<md:Root xmlns:md="urn:md" xmlns:xs="urn:xs" xmlns:xsd="urn:xs" xmlns:xsi="urn:xsi">"#,
            r#"<md:Val xsi:type="xsd:string">a</md:Val>"#,
            r#"<md:Val xmlns:local="urn:xs" xsi:type="local:string">b</md:Val>"#,
            r#"</md:Root>"#
        );
        let out2 = assert_cleanup_parity(xml2, &[], &["xsd", "local"]);
        assert_eq!(
            out2,
            concat!(
                r#"<md:Root xmlns:md="urn:md" xmlns:xsd="urn:xs" xmlns:xsi="urn:xsi">"#,
                r#"<md:Val xsi:type="xsd:string">a</md:Val>"#,
                r#"<md:Val xmlns:local="urn:xs" xsi:type="local:string">b</md:Val>"#,
                r#"</md:Root>"#
            )
        );

        // Case 3: kept prefix shadowed with a different URI on descendant.
        let xml3 = r#"<r xmlns:p="urn:one"><c xmlns:p="urn:two"><v/></c></r>"#;
        let out3 = assert_cleanup_parity(xml3, &[], &["p"]);
        assert_eq!(out3, xml3);
    }

    #[test]
    fn cleanup_namespaces_prefix_conflicts_and_shadowing() {
        // Conflicting prefixes across sibling entities consolidated onto root.
        let xml = concat!(
            r#"<md:Root xmlns:md="urn:md" xmlns:p="urn:two" xmlns:q="urn:two" xmlns:r="urn:one">"#,
            r#"<md:E1 xmlns:p="urn:one" xmlns:q="urn:two"><p:One q:attr="1"/><q:Two/></md:E1>"#,
            r#"<md:E2 xmlns:p="urn:two" xmlns:r="urn:one"><p:Two/><r:One p:attr="2"/></md:E2>"#,
            r#"</md:Root>"#
        );
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(
            out,
            concat!(
                r#"<md:Root xmlns:md="urn:md" xmlns:p="urn:two" xmlns:r="urn:one">"#,
                r#"<md:E1><r:One p:attr="1"/><p:Two/></md:E1>"#,
                r#"<md:E2><p:Two/><r:One p:attr="2"/></md:E2>"#,
                r#"</md:Root>"#
            )
        );

        // Inner shadowing of an ancestor prefix must keep the alternate binding
        // for the shadowed URI inside the inner subtree.
        let shadow_xml = concat!(
            r#"<root xmlns:p="urn:one">"#,
            r#"<p:Before/>"#,
            r#"<child xmlns:p="urn:three"><p:Three/><a:One xmlns:a="urn:one"/></child>"#,
            r#"<p:After/>"#,
            r#"</root>"#
        );
        let shadow_out = assert_cleanup_parity(shadow_xml, &[], &[]);
        assert_eq!(shadow_out, shadow_xml);
    }

    #[test]
    fn cleanup_namespaces_default_namespaces_and_undeclaration() {
        // Local default + prefixed alias below root + `xmlns=""` undeclaration.
        let xml = concat!(
            r#"<md:Root xmlns:md="urn:md" xmlns="urn:md">"#,
            r#"<Entity><Info xmlns="urn:info" xmlns:i="urn:info"><i:Detail kind="x"/><Detail/><bare xmlns=""><child/></bare></Info></Entity>"#,
            r#"</md:Root>"#
        );
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(
            out,
            concat!(
                r#"<md:Root xmlns:md="urn:md">"#,
                r#"<md:Entity><Info xmlns="urn:info" xmlns:i="urn:info"><i:Detail kind="x"/><Detail/><bare xmlns=""><child/></bare></Info></md:Entity>"#,
                r#"</md:Root>"#
            )
        );

        // Unused non-empty default namespace above `<bare xmlns=""/>`: both
        // declarations drop in a single pass.
        let unused_default =
            r#"<p:root xmlns:p="urn:p" xmlns="urn:unused"><bare xmlns=""/></p:root>"#;
        let out_unused = assert_cleanup_parity(unused_default, &[], &[]);
        assert_eq!(out_unused, r#"<p:root xmlns:p="urn:p"><bare/></p:root>"#);

        // Nested default namespaces where middle default is genuinely unused
        // (middle element is in `urn:p`, not `urn:unused`) while outer default
        // is active: middle's `xmlns="urn:unused"` drops, `<bare xmlns=""/>`
        // MUST stay!
        let nested_default = concat!(
            r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
            r#"<p:mid xmlns="urn:unused"><bare xmlns=""/></p:mid>"#,
            r#"</outer>"#
        );
        let out_nested = assert_cleanup_parity(nested_default, &[], &[]);
        assert_eq!(
            out_nested,
            r#"<outer xmlns="urn:outer" xmlns:p="urn:p"><p:mid><bare xmlns=""/></p:mid></outer>"#
        );

        // Sibling default-namespace index reuse: first sibling's default ns is
        // used (so `bare1` MUST keep `xmlns=""`), second sibling's default ns is
        // unused (so `bare2` drops `xmlns=""`).
        let sibling_reuse = concat!(
            r#"<r xmlns:p="urn:p">"#,
            r#"<p:a xmlns="urn:used"><u/><bare1 xmlns=""/></p:a>"#,
            r#"<p:b xmlns="urn:unused"><bare2 xmlns=""/></p:b>"#,
            r#"</r>"#
        );
        let out_sib = assert_cleanup_parity(sibling_reuse, &[], &[]);
        assert_eq!(
            out_sib,
            concat!(
                r#"<r xmlns:p="urn:p">"#,
                r#"<p:a xmlns="urn:used"><u/><bare1 xmlns=""/></p:a>"#,
                r#"<p:b><bare2/></p:b>"#,
                r#"</r>"#
            )
        );

        // Entity hijacking `md` prefix while root uses default namespace for metadata.
        let hijack = concat!(
            r#"<EntitiesDescriptor xmlns="urn:md" xmlns:md="urn:other">"#,
            r#"<EntityDescriptor xmlns="urn:md" xmlns:md="urn:other"><Extensions><md:Other md:attr="1"/></Extensions></EntityDescriptor>"#,
            r#"</EntitiesDescriptor>"#
        );
        let out_hijack = assert_cleanup_parity(hijack, &[], &[]);
        assert_eq!(
            out_hijack,
            concat!(
                r#"<EntitiesDescriptor xmlns="urn:md" xmlns:md="urn:other">"#,
                r#"<EntityDescriptor><Extensions><md:Other md:attr="1"/></Extensions></EntityDescriptor>"#,
                r#"</EntitiesDescriptor>"#
            )
        );
    }

    #[test]
    fn cleanup_namespaces_attributes_never_use_default_namespace() {
        let xml1 = r#"<root xmlns="urn:a" xmlns:a="urn:a" a:k="1"><child xmlns:p="urn:a" p:k="2"/></root>"#;
        let out1 = assert_cleanup_parity(xml1, &[], &[]);
        assert_eq!(
            out1,
            r#"<root xmlns="urn:a" xmlns:a="urn:a" a:k="1"><child a:k="2"/></root>"#
        );

        let xml2 = r#"<root xmlns="urn:a"><child xmlns:p="urn:a" p:k="2"/></root>"#;
        let out2 = assert_cleanup_parity(xml2, &[], &[]);
        assert_eq!(out2, xml2);
    }

    #[test]
    fn cleanup_namespaces_reserved_xml_and_top_nsmap() {
        // Explicit `xmlns:xml` is pruned while `xml:lang` stays intact.
        let xml = r#"<r xmlns:xml="http://www.w3.org/XML/1998/namespace" xml:lang="en"><c/></r>"#;
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(out, r#"<r xml:lang="en"><c/></r>"#);

        // `top_nsmap` hoists and rewrites generated prefix `ns0` -> `a`, ignores
        // forbidden/invalid bindings, and prunes unused `top_nsmap` entries
        // unless also listed in `keep_ns_prefixes`.
        let hoist = r#"<ns0:root xmlns:ns0="urn:a"><ns0:child/></ns0:root>"#;
        let out_hoist = assert_cleanup_parity(
            hoist,
            &[
                ("a", "urn:a"),
                ("unused", "urn:unused"),
                ("keepme", "urn:keep"),
                ("xmlns", "urn:bad"),
                ("xml", "urn:bad"),
                ("bad pfx", "urn:bad"),
                ("baduri", "http://www.w3.org/2000/xmlns/"),
            ],
            &["keepme"],
        );
        assert_eq!(
            out_hoist,
            r#"<a:root xmlns:a="urn:a" xmlns:keepme="urn:keep"><a:child/></a:root>"#
        );

        // `top_nsmap` colliding with existing prefix on root must NOT silently
        // hijack child elements into the new URI.
        let collide = r#"<root xmlns:a="urn:old"><a:child a:attr="1"/></root>"#;
        let out_collide = assert_cleanup_parity(collide, &[("a", "urn:new")], &["a"]);
        assert_eq!(
            out_collide,
            r#"<root xmlns:a="urn:new"><ns0:child xmlns:ns0="urn:old" ns0:attr="1"/></root>"#
        );

        // `top_nsmap` converting prefixed elements into default namespace while
        // preserving a non-empty prefix for an attribute in the same namespace.
        let to_default = r#"<p:root xmlns:p="urn:a"><p:child p:k="1"/></p:root>"#;
        let out_to_default = assert_cleanup_parity(to_default, &[("", "urn:a")], &[]);
        assert_eq!(
            out_to_default,
            r#"<root xmlns="urn:a" xmlns:p="urn:a"><child p:k="1"/></root>"#
        );
        let to_default_no_attr = r#"<p:root xmlns:p="urn:a"><p:child/></p:root>"#;
        let out_to_default_no_attr =
            assert_cleanup_parity(to_default_no_attr, &[("", "urn:a")], &[]);
        assert_eq!(
            out_to_default_no_attr,
            r#"<root xmlns="urn:a"><child/></root>"#
        );
    }

    #[test]
    fn cleanup_namespaces_preserves_detached_nodes_in_compact_arena() {
        let src = Parser::new()
            .parse(r#"<outer xmlns:d="urn:d"><d:detached/></outer>"#)
            .unwrap();
        let src_detached = src.first_child(src.document_element().unwrap()).unwrap();

        let mut dst = Parser::new()
            .parse(r#"<md:Root xmlns:md="urn:md" xmlns:unused="urn:u"><ns0:C xmlns:ns0="urn:md"/></md:Root>"#)
            .unwrap();
        let root = dst.document_element().unwrap();
        // Import a detached subtree into `dst`'s compact arena (`append_to = None`).
        let detached = dst
            .import_subtree_with_ns(&src, src_detached, true, None)
            .unwrap();
        assert!(dst.is_compact());

        assert!(dst.cleanup_namespaces(root, &[], &[]));
        assert!(dst.is_compact());
        assert_eq!(
            dst.to_xml(),
            r#"<md:Root xmlns:md="urn:md"><md:C/></md:Root>"#
        );
        // Detached node's namespace declaration MUST still be intact!
        let mut decls = Vec::new();
        dst.for_each_ns_decl(detached, |p, u| decls.push((p, u)));
        assert_eq!(decls, vec![("d", "urn:d")]);
        assert_eq!(
            dst.node_to_xml(detached),
            r#"<d:detached xmlns:d="urn:d"/>"#
        );
    }

    #[test]
    fn cleanup_namespaces_preserves_comments_pis_cdata_and_escapes() {
        let xml = concat!(
            r#"<md:Root xmlns:md="urn:md" xmlns:unused="urn:u">"#,
            r#"<!-- a comment -->"#,
            r#"<?pi target-data?>"#,
            r#"<ns0:Item xmlns:ns0="urn:md" attr="a&amp;b&lt;&quot;c&quot;">"#,
            r#"R&amp;D &lt;Smörgåsbord&gt; <![CDATA[<b>bold</b> & ]]>plain"#,
            r#"</ns0:Item>"#,
            r#"</md:Root>"#
        );
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(
            out,
            concat!(
                r#"<md:Root xmlns:md="urn:md">"#,
                r#"<!-- a comment -->"#,
                r#"<?pi target-data?>"#,
                r#"<md:Item attr="a&amp;b&lt;&quot;c&quot;">"#,
                r#"R&amp;D &lt;Smörgåsbord&gt; <![CDATA[<b>bold</b> & ]]>plain"#,
                r#"</md:Item>"#,
                r#"</md:Root>"#
            )
        );
    }

    #[test]
    fn cleanup_namespaces_non_root_subtree_preserves_parent_and_siblings() {
        let xml = concat!(
            r#"<root xmlns:p="urn:p" xmlns:unused_root="urn:ur">"#,
            r#"<sib xmlns:keep_sib="urn:ks"><p:s/></sib>"#,
            r#"<target xmlns:x="urn:p" xmlns:unused_t="urn:ut"><x:child/></target>"#,
            r#"</root>"#
        );
        for use_mutable in [false, true] {
            let mut doc = Parser::new().parse(xml).unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let root = doc.document_element().unwrap();
            let children = doc.children(root);
            let target = children[1];
            assert!(doc.cleanup_namespaces(target, &[], &[]));
            assert_eq!(doc.is_compact(), !use_mutable);
            assert_eq!(
                doc.to_xml(),
                concat!(
                    r#"<root xmlns:p="urn:p" xmlns:unused_root="urn:ur">"#,
                    r#"<sib xmlns:keep_sib="urn:ks"><p:s/></sib>"#,
                    r#"<target><p:child/></target>"#,
                    r#"</root>"#
                )
            );
            // Verify sibling declarations remain searchable via sorted `ns_decl_ranges`.
            let mut sib_decls = Vec::new();
            doc.for_each_ns_decl(children[0], |p, u| sib_decls.push((p, u)));
            assert_eq!(sib_decls, vec![("keep_sib", "urn:ks")]);
        }
    }

    #[test]
    fn cleanup_namespaces_detached_and_programmatic_missing_declarations() {
        // Programmatically built elements missing declarations receive valid
        // local declarations, reusing preferred prefix when free.
        let mut doc = Document::new();
        let root = doc.create_element(QName::full("md", "urn:md", "Root"));
        doc.append_child(doc.root(), root);
        let child = doc.create_element(QName::full("x", "urn:x", "Child"));
        doc.element_mut(child)
            .unwrap()
            .set_attribute(QName::full("y", "urn:y", "id"), Cow::Borrowed("1"));
        let bare = doc.create_element(QName::local("bare"));
        doc.append_child(root, child);
        doc.append_child(child, bare);

        assert!(doc.cleanup_namespaces(root, &[], &[]));
        let xml = doc.to_xml();
        assert_eq!(
            xml,
            r#"<md:Root xmlns:md="urn:md"><x:Child xmlns:x="urn:x" xmlns:y="urn:y" y:id="1"><bare/></x:Child></md:Root>"#
        );
        let reparsed = Parser::new().parse(&xml).unwrap();
        assert_eq!(
            expanded_semantic_snapshot(&reparsed, reparsed.document_element().unwrap()),
            expanded_semantic_snapshot(&doc, root)
        );

        // Non-element node returns false.
        let text = doc.create_text("hello");
        assert!(!doc.cleanup_namespaces(doc.root(), &[], &[]));
        assert!(!doc.cleanup_namespaces(text, &[], &[]));
    }

    #[test]
    fn cleanup_namespaces_xpath_view_cache_and_compact_attr_edit() {
        let xml = r#"<md:Root xmlns:md="urn:md" xmlns:u="urn:u"><ns0:Item xmlns:ns0="urn:md" k="1"/></md:Root>"#;
        let mut doc = Parser::new().parse(xml).unwrap();
        let root = doc.document_element().unwrap();
        let item = doc.first_child(root).unwrap();

        // Populate view_cache, edit an attribute in compact storage, and
        // populate XPath caches before running cleanup_namespaces.
        assert_eq!(
            doc.element(item).unwrap().name.prefix.as_deref(),
            Some("ns0")
        );
        doc.set_attribute_compact(item, "k", None, None, "2")
            .unwrap();
        doc.prepare_xpath();

        assert!(doc.cleanup_namespaces(root, &[], &[]));
        assert!(doc.is_compact());
        // view_cache was invalidated: `element(item)` now reports `md`.
        assert_eq!(
            doc.element(item).unwrap().name.prefix.as_deref(),
            Some("md")
        );
        assert_eq!(
            doc.to_xml(),
            r#"<md:Root xmlns:md="urn:md"><md:Item k="2"/></md:Root>"#
        );
        // XPath works cleanly after cleanup.
        doc.prepare_xpath();
        let mut eval = crate::xpath::XPathEvaluator::new();
        eval.add_namespace("m", "urn:md");
        let val = eval
            .evaluate(&doc, doc.root(), "string(/m:Root/m:Item/@k)")
            .unwrap();
        assert_eq!(val.to_string_value(&doc), "2");
    }

    #[test]
    fn cleanup_namespaces_deep_tree_iterative_no_stack_overflow() {
        let mut xml = String::from(r#"<md:R xmlns:md="urn:md" xmlns:unused="urn:u">"#);
        let depth = 400;
        for _ in 0..depth {
            xml.push_str(r#"<ns0:E xmlns:ns0="urn:md">"#);
        }
        xml.push_str("leaf");
        for _ in 0..depth {
            xml.push_str("</ns0:E>");
        }
        xml.push_str("</md:R>");
        let parser = Parser::new().with_max_depth(512);
        let mut doc = parser.parse(&xml).unwrap();
        let root = doc.document_element().unwrap();
        assert!(doc.cleanup_namespaces(root, &[], &[]));
        assert!(doc.is_compact());
        let out = doc.to_xml();
        assert!(!out.contains("ns0"));
        assert!(!out.contains("unused"));
        assert!(out.contains("<md:E>leaf</md:E>"));
    }

    #[test]
    fn remove_namespace_declaration_basic_and_edges() {
        let mut doc = Parser::new()
            .parse(r#"<root xmlns="urn:d" xmlns:a="urn:a" xmlns:b="urn:b"/>"#)
            .unwrap();
        let root = doc.document_element().unwrap();
        assert!(doc.remove_namespace_declaration(root, Some("a")));
        assert!(!doc.remove_namespace_declaration(root, Some("a")));
        assert!(!doc.remove_namespace_declaration(root, Some("missing")));
        assert!(doc.remove_namespace_declaration(root, None));
        assert!(!doc.remove_namespace_declaration(doc.root(), Some("b")));
        let mut rem = Vec::new();
        doc.for_each_ns_decl(root, |p, u| rem.push((p.to_string(), u.to_string())));
        assert_eq!(rem, vec![("b".to_string(), "urn:b".to_string())]);
    }

    #[test]
    fn import_subtree_with_ns_deduplicates_matching_dst_bindings() {
        let src = Parser::new()
            .parse(
                r#"<md:EntitiesDescriptor xmlns:md="urn:md" xmlns:ds="urn:ds" xmlns:x="urn:x1"><md:EntityDescriptor><ds:KeyInfo/><x:Tag/></md:EntityDescriptor></md:EntitiesDescriptor>"#,
            )
            .unwrap();
        let entity = src.first_child(src.document_element().unwrap()).unwrap();

        // Destination already declares `md -> urn:md` and `ds -> urn:ds`, but
        // binds `x` to a DIFFERENT URI `urn:x2`.
        let mut dst = Document::create_compact_root_element(
            "EntitiesDescriptor",
            Some("urn:md"),
            Some("md"),
            &[("md", "urn:md"), ("ds", "urn:ds"), ("x", "urn:x2")],
        );
        let dst_root = dst.document_element().unwrap();
        let imported = dst
            .import_subtree_with_ns(&src, entity, true, Some(dst_root))
            .unwrap();
        assert!(dst.is_compact());
        let mut decls = Vec::new();
        dst.for_each_ns_decl(imported, |p, u| decls.push((p, u)));
        // `md` and `ds` are omitted (already identically in scope on `dst_root`),
        // while `x -> urn:x1` IS preserved because `dst_root` binds `x -> urn:x2`.
        assert_eq!(decls, vec![("x", "urn:x1")]);

        // Prepend path behaves identically.
        let prepended = dst.import_subtree_prepend(&src, entity, dst_root).unwrap();
        let mut pdecls = Vec::new();
        dst.for_each_ns_decl(prepended, |p, u| pdecls.push((p, u)));
        assert_eq!(pdecls, vec![("x", "urn:x1")]);

        // Reparse confirms exact expanded namespaces.
        let out = dst.to_xml();
        let reparsed = Parser::new().parse(&out).unwrap();
        let r_children = reparsed.children(reparsed.document_element().unwrap());
        assert_eq!(r_children.len(), 2);
        for &c in &r_children {
            assert_eq!(
                expanded_semantic_snapshot(&reparsed, c),
                expanded_semantic_snapshot(&src, entity)
            );
        }
    }

    #[test]
    fn cleanup_namespaces_pr91_removable_empty_binding_guards_undeclaration() {
        // PR #91 review comment 4958803113: `<p:a xmlns="">` is removable and
        // pruned; `<bare xmlns=""/>` must survive because `<outer xmlns="urn:outer">`
        // survives.
        let xml = concat!(
            r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
            r#"<p:a xmlns=""><p:b xmlns="urn:unused"><bare xmlns=""/></p:b></p:a>"#,
            r#"</outer>"#
        );
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(
            out,
            concat!(
                r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
                r#"<p:a><p:b><bare xmlns=""/></p:b></p:a>"#,
                r#"</outer>"#
            )
        );

        // When `<p:a xmlns="">` survives due to a following sibling `<bare_after/>`,
        // `<bare>` drops its now-redundant `xmlns=""`.
        let surviving_empty = concat!(
            r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
            r#"<p:a xmlns=""><p:b xmlns="urn:unused"><bare xmlns=""/></p:b><bare_after/></p:a>"#,
            r#"</outer>"#
        );
        let out_surv = assert_cleanup_parity(surviving_empty, &[], &[]);
        assert_eq!(
            out_surv,
            concat!(
                r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
                r#"<p:a xmlns=""><p:b><bare/></p:b><bare_after/></p:a>"#,
                r#"</outer>"#
            )
        );

        // When outer default is also unused, all empty/unused defaults drop in one pass.
        let all_unused = concat!(
            r#"<p:outer xmlns:p="urn:p" xmlns="urn:u1">"#,
            r#"<p:a xmlns=""><p:b xmlns="urn:u2"><bare xmlns=""/></p:b></p:a>"#,
            r#"</p:outer>"#
        );
        let out_all = assert_cleanup_parity(all_unused, &[], &[]);
        assert_eq!(
            out_all,
            r#"<p:outer xmlns:p="urn:p"><p:a><p:b><bare/></p:b></p:a></p:outer>"#
        );

        // Deeper alternating chain preserves `<bare xmlns=""/>`.
        let deep_chain = concat!(
            r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
            r#"<p:a xmlns=""><p:b xmlns="urn:u1"><p:c xmlns=""><p:d xmlns="urn:u2"><bare xmlns=""/></p:d></p:c></p:b></p:a>"#,
            r#"</outer>"#
        );
        let out_deep = assert_cleanup_parity(deep_chain, &[], &[]);
        assert_eq!(
            out_deep,
            concat!(
                r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
                r#"<p:a><p:b><p:c><p:d><bare xmlns=""/></p:d></p:c></p:b></p:a>"#,
                r#"</outer>"#
            )
        );

        // Non-root subtree cleanup under an immutable outer default keeps `<bare xmlns=""/>`.
        for use_mutable in [false, true] {
            let mut doc = Parser::new().parse(xml).unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let p_a = doc.first_child(doc.document_element().unwrap()).unwrap();
            assert!(doc.cleanup_namespaces(p_a, &[], &[]));
            if !use_mutable {
                assert!(doc.is_compact());
                assert!(compact_tree(&doc).compact_serializable);
            }
            assert_eq!(
                doc.to_xml(),
                concat!(
                    r#"<outer xmlns="urn:outer" xmlns:p="urn:p">"#,
                    r#"<p:a><p:b><bare xmlns=""/></p:b></p:a>"#,
                    r#"</outer>"#
                )
            );
        }
    }

    #[test]
    fn cleanup_namespaces_pr91_unnamespaced_element_rejects_conflicting_default_top_nsmap() {
        // PR #91 review comment 4958803168: `<r/>` is unnamespaced, so
        // `top_nsmap = &[("", "urn:u")]` + `keep_ns_prefixes = &[""]` must NOT
        // emit duplicate `xmlns="urn:u" xmlns=""` or clear `compact_serializable`.
        let out = assert_cleanup_parity("<r/>", &[("", "urn:u")], &[""]);
        assert_eq!(out, "<r/>");

        // Unnamespaced `<r>` with a namespaced child keeps `<r>` unnamespaced
        // and preserves `<a xmlns="urn:u"/>`.
        let out_child =
            assert_cleanup_parity(r#"<r><a xmlns="urn:u"/></r>"#, &[("", "urn:u")], &[""]);
        assert_eq!(out_child, r#"<r><a xmlns="urn:u"/></r>"#);

        // Non-root unnamespaced `<r>` under an active default namespace gets a
        // single `xmlns=""` (no duplicate `xmlns`).
        for use_mutable in [false, true] {
            let mut doc = Parser::new()
                .parse(r#"<outer xmlns="urn:outer"><r xmlns=""/></outer>"#)
                .unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let r = doc.first_child(doc.document_element().unwrap()).unwrap();
            assert!(doc.cleanup_namespaces(r, &[("", "urn:u")], &[""]));
            if !use_mutable {
                assert!(doc.is_compact());
                assert!(compact_tree(&doc).compact_serializable);
            }
            assert_eq!(
                doc.to_xml(),
                r#"<outer xmlns="urn:outer"><r xmlns=""/></outer>"#
            );
        }

        // Control: prefixed namespaced root `<p:r>` CAN hold kept `xmlns="urn:u"`
        // because `<p:r>` itself is prefixed (`p:`), so there is no conflict.
        let out_prefixed =
            assert_cleanup_parity(r#"<p:r xmlns:p="urn:p"/>"#, &[("", "urn:u")], &[""]);
        assert_eq!(out_prefixed, r#"<p:r xmlns="urn:u" xmlns:p="urn:p"/>"#);
    }

    #[test]
    fn cleanup_namespaces_pr91_pruned_shadow_consolidates_in_one_call() {
        // PR #91 review comment 4958803214: pruning an unused shadow `p -> urn:unused`
        // must immediately consolidate `<q:x xmlns:q="urn:one"/>` to `<p:x/>` in
        // a single call (one-pass idempotent).
        let xml =
            r#"<p:r xmlns:p="urn:one"><c xmlns:p="urn:unused"><q:x xmlns:q="urn:one"/></c></p:r>"#;
        let out = assert_cleanup_parity(xml, &[], &[]);
        assert_eq!(out, r#"<p:r xmlns:p="urn:one"><c><p:x/></c></p:r>"#);

        // Multi-level chain of unused shadows consolidates in one call.
        let chain = concat!(
            r#"<p:r xmlns:p="urn:one">"#,
            r#"<a xmlns:p="urn:u1"><b xmlns:p="urn:u2"><q:x xmlns:q="urn:one"/></b></a>"#,
            r#"</p:r>"#
        );
        let out_chain = assert_cleanup_parity(chain, &[], &[]);
        assert_eq!(
            out_chain,
            r#"<p:r xmlns:p="urn:one"><a><b><p:x/></b></a></p:r>"#
        );

        // Unused default-namespace shadow also consolidates in one call.
        let def_shadow = concat!(
            r#"<r xmlns="urn:one">"#,
            r#"<p:c xmlns:p="urn:p" xmlns="urn:unused"><q:x xmlns:q="urn:one"/></p:c>"#,
            r#"</r>"#
        );
        let out_def = assert_cleanup_parity(def_shadow, &[], &[]);
        assert_eq!(
            out_def,
            r#"<r xmlns="urn:one"><p:c xmlns:p="urn:p"><x/></p:c></r>"#
        );

        // Control: when the shadow IS used (`<p:y/>`), `<q:x>` must keep `xmlns:q="urn:one"`.
        let used_shadow = concat!(
            r#"<p:r xmlns:p="urn:one">"#,
            r#"<c xmlns:p="urn:two"><p:y/><q:x xmlns:q="urn:one"/></c>"#,
            r#"</p:r>"#
        );
        let out_used = assert_cleanup_parity(used_shadow, &[], &[]);
        assert_eq!(out_used, used_shadow);

        // Non-root subtree with unused `top_nsmap` shadowing parent's `p`:
        // consolidates in one call and is idempotent on repeat call.
        for use_mutable in [false, true] {
            let mut doc = Parser::new()
                .parse(r#"<p:parent xmlns:p="urn:one"><child><q:x xmlns:q="urn:one"/></child></p:parent>"#)
                .unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let child = doc.first_child(doc.document_element().unwrap()).unwrap();
            assert!(doc.cleanup_namespaces(child, &[("p", "urn:unused")], &[]));
            let first = doc.to_xml();
            assert_eq!(
                first,
                r#"<p:parent xmlns:p="urn:one"><child><p:x/></child></p:parent>"#
            );
            assert!(doc.cleanup_namespaces(child, &[("p", "urn:unused")], &[]));
            assert_eq!(doc.to_xml(), first);
        }
    }

    #[test]
    fn cleanup_namespaces_pr91_later_pass_overflow_is_atomic() {
        // PR #91 review comment 4959308955: if pass 1 prunes an unused shadow
        // and pass 2 overflows a compact limit (255-byte prefix exposed to an
        // attribute exceeds ATTR_COLON_NONE = 255), fallback to Mutable must
        // run against the UNMUTATED original tree and match direct Mutable
        // cleanup byte-for-byte.
        let p255 = "p".repeat(255);
        let xml = format!(
            r#"<r xmlns:{p}="urn:one" xmlns:u="urn:orig"><{p}:keep/><c xmlns:{p}="urn:unused"><x xmlns:q="urn:one" q:a="1"/></c></r>"#,
            p = p255
        );
        let top = [("u", "urn:override"), ("kept", "urn:kept")];
        let keep = ["kept"];

        let mut compact_doc = Parser::new().parse(&xml).unwrap();
        let c_root = compact_doc.document_element().unwrap();
        assert!(compact_doc.is_compact());
        assert!(compact_doc.cleanup_namespaces(c_root, &top, &keep));
        // Pass 2 overflowed compact attribute prefix length and promoted cleanly.
        assert!(!compact_doc.is_compact());

        let mut mutable_doc = Parser::new().parse(&xml).unwrap();
        mutable_doc.ensure_mutable();
        let m_root = mutable_doc.document_element().unwrap();
        assert!(mutable_doc.cleanup_namespaces(m_root, &top, &keep));

        let c_out = compact_doc.to_xml();
        let m_out = mutable_doc.to_xml();
        assert_eq!(c_out, m_out);
        assert_eq!(
            c_out,
            format!(
                r#"<r xmlns:kept="urn:kept" xmlns:{p}="urn:one"><{p}:keep/><c><x {p}:a="1"/></c></r>"#,
                p = p255
            )
        );
        let reparsed = Parser::new().parse(&c_out).unwrap();
        assert_eq!(
            expanded_semantic_snapshot(&reparsed, reparsed.document_element().unwrap()),
            expanded_semantic_snapshot(&mutable_doc, m_root)
        );

        // Non-root subtree where `top_nsmap` itself provides the unused shadow
        // that pass 1 prunes, exposing outer `p255` on pass 2.
        let sub_xml = format!(
            r#"<{p}:outer xmlns:{p}="urn:one"><child><x xmlns:q="urn:one" q:a="1"/></child></{p}:outer>"#,
            p = p255
        );
        let sub_top = [(p255.as_str(), "urn:unused")];
        let mut c_sub = Parser::new().parse(&sub_xml).unwrap();
        let c_child = c_sub
            .first_child(c_sub.document_element().unwrap())
            .unwrap();
        assert!(c_sub.cleanup_namespaces(c_child, &sub_top, &[]));
        assert!(!c_sub.is_compact());

        let mut m_sub = Parser::new().parse(&sub_xml).unwrap();
        m_sub.ensure_mutable();
        let m_child = m_sub
            .first_child(m_sub.document_element().unwrap())
            .unwrap();
        assert!(m_sub.cleanup_namespaces(m_child, &sub_top, &[]));
        assert_eq!(c_sub.to_xml(), m_sub.to_xml());
        assert_eq!(
            c_sub.to_xml(),
            format!(
                r#"<{p}:outer xmlns:{p}="urn:one"><child><x {p}:a="1"/></child></{p}:outer>"#,
                p = p255
            )
        );

        // Contrast control: 254-byte prefix is just below ATTR_COLON_NONE (255),
        // so pass 2 succeeds in-place on compact storage without promoting.
        let p254 = "p".repeat(254);
        let xml_ok = format!(
            r#"<r xmlns:{p}="urn:one"><{p}:keep/><c xmlns:{p}="urn:unused"><x xmlns:q="urn:one" q:a="1"/></c></r>"#,
            p = p254
        );
        let out_ok = assert_cleanup_parity(&xml_ok, &[], &[]);
        assert_eq!(
            out_ok,
            format!(
                r#"<r xmlns:{p}="urn:one"><{p}:keep/><c><x {p}:a="1"/></c></r>"#,
                p = p254
            )
        );
    }

    #[test]
    fn cleanup_namespaces_pr91_guarded_undecls_wide_fanout() {
        // PR #91 review comment 4959309020: wide sibling fan-out of `xmlns=""`
        // under a default namespace must be O(N), not O(N^2), on both Compact
        // and Mutable, whether the outer default survives or is pruned.
        let n = 2000usize;
        let mut kept_xml = String::with_capacity(n * 24 + 64);
        kept_xml.push_str(r#"<r xmlns="urn:r">"#);
        for _ in 0..n {
            kept_xml.push_str(r#"<bare xmlns=""/>"#);
        }
        kept_xml.push_str("</r>");

        let mut dropped_xml = String::with_capacity(n * 24 + 80);
        dropped_xml.push_str(r#"<p:r xmlns:p="urn:p" xmlns="urn:unused">"#);
        for _ in 0..n {
            dropped_xml.push_str(r#"<bare xmlns=""/>"#);
        }
        dropped_xml.push_str("</p:r>");

        let out_kept = assert_cleanup_parity(&kept_xml, &[], &[]);
        assert_eq!(out_kept, kept_xml);

        let out_dropped = assert_cleanup_parity(&dropped_xml, &[], &[]);
        let mut expected_dropped = String::with_capacity(n * 8 + 40);
        expected_dropped.push_str(r#"<p:r xmlns:p="urn:p">"#);
        for _ in 0..n {
            expected_dropped.push_str("<bare/>");
        }
        expected_dropped.push_str("</p:r>");
        assert_eq!(out_dropped, expected_dropped);
    }

    #[test]
    fn cleanup_namespaces_pr91_many_declarations_dedup_and_prune() {
        // PR #91 review comment 4959309081: collecting/deduplicating many
        // declarations on a single element and in `top_nsmap` must be O(D).
        let d = 2000usize;
        let mut xml = String::with_capacity(d * 32 + 64);
        xml.push_str("<p0:r");
        for i in 0..d {
            xml.push_str(&format!(r#" xmlns:p{i}="urn:u{i}""#));
        }
        xml.push_str(r#"><p1999:leaf/></p0:r>"#);

        // `top_nsmap` with many entries including duplicate prefixes (last wins).
        let top_pairs: Vec<(String, String)> = (0..400)
            .map(|i| (format!("t{i}"), format!("urn:t{i}")))
            .chain(std::iter::once((
                "t0".to_string(),
                "urn:t0-override".to_string(),
            )))
            .collect();
        let top_refs: Vec<(&str, &str)> = top_pairs
            .iter()
            .map(|(p, u)| (p.as_str(), u.as_str()))
            .collect();

        let out = assert_cleanup_parity(&xml, &top_refs, &["t0"]);
        assert_eq!(
            out,
            r#"<p0:r xmlns:t0="urn:t0-override" xmlns:p0="urn:u0" xmlns:p1999="urn:u1999"><p1999:leaf/></p0:r>"#
        );

        // Mutable path with duplicate declarations on one element (last wins)
        // and >4095 distinct URIs (exceeding compact's u16 namespace cap).
        let mut doc = Document::new();
        let mut decls: Vec<(Cow<'static, str>, Cow<'static, str>)> = Vec::with_capacity(4502);
        for i in 0..4500 {
            decls.push((Cow::Owned(format!("k{i}")), Cow::Owned(format!("urn:m{i}"))));
        }
        decls.push((Cow::Borrowed("k0"), Cow::Borrowed("urn:m0-final")));
        let root = doc.create_element(QName {
            prefix: Some(Cow::Borrowed("k0")),
            local_name: Cow::Borrowed("r"),
            namespace_uri: Some(Cow::Borrowed("urn:m0-final")),
        });
        doc.element_mut(root).unwrap().namespace_declarations = decls;
        doc.append_child(doc.root(), root);
        assert!(doc.cleanup_namespaces(root, &[], &[]));
        assert_eq!(doc.to_xml(), r#"<k0:r xmlns:k0="urn:m0-final"/>"#);
    }

    #[test]
    fn cleanup_namespaces_pr91_repaired_ancestor_scope() {
        // PR #91 review comment 4959309146: ancestor scope must reflect
        // serializer-repaired bindings on ancestors lacking stored declarations.
        // Build both a non-compact-serializable Compact tree and a Mutable tree
        // with `<outer xmlns:p="urn:one">`, undeclared `<p:parent>` in `urn:two`,
        // and `<child xmlns:p="urn:one" type="p:T"/>`.
        let src = Parser::new()
            .parse(
                r#"<wrap xmlns:p="urn:two"><p:parent><child xmlns:p="urn:one" type="p:T"/></p:parent></wrap>"#,
            )
            .unwrap();
        let src_parent = src.first_child(src.document_element().unwrap()).unwrap();

        for use_mutable in [false, true] {
            let mut doc = Parser::new()
                .parse(r#"<outer xmlns:p="urn:one"/>"#)
                .unwrap();
            let outer = doc.document_element().unwrap();
            let parent = doc
                .import_subtree_with_ns(&src, src_parent, false, Some(outer))
                .unwrap();
            if use_mutable {
                doc.ensure_mutable();
            } else {
                assert!(doc.is_compact());
                assert!(!compact_tree(&doc).compact_serializable);
            }
            let child = doc.first_child(parent).unwrap();
            assert!(doc.cleanup_namespaces(child, &[], &["p"]));
            let out = doc.to_xml();
            assert_eq!(
                out,
                r#"<outer xmlns:p="urn:one"><p:parent xmlns:p="urn:two"><child xmlns:p="urn:one" type="p:T"/></p:parent></outer>"#
            );
            let reparsed = Parser::new().parse(&out).unwrap();
            let r_parent = reparsed
                .first_child(reparsed.document_element().unwrap())
                .unwrap();
            let r_child = reparsed.first_child(r_parent).unwrap();
            assert_eq!(
                reparsed
                    .element(r_parent)
                    .unwrap()
                    .name
                    .namespace_uri
                    .as_deref(),
                Some("urn:two")
            );
            let mut child_p = None;
            reparsed.for_each_ns_decl(r_child, |p, u| {
                if p == "p" {
                    child_p = Some(u.to_string());
                }
            });
            assert_eq!(child_p.as_deref(), Some("urn:one"));
        }

        // Descendant `<x:One xmlns:x="urn:one"/>` under repaired `p:parent` in
        // `urn:two` must NOT be hijacked to `<p:One/>`.
        let hijack_src = Parser::new()
            .parse(
                r#"<wrap xmlns:p="urn:two"><p:parent><child><x:One xmlns:x="urn:one"/></child></p:parent></wrap>"#,
            )
            .unwrap();
        let hijack_parent = hijack_src
            .first_child(hijack_src.document_element().unwrap())
            .unwrap();
        for use_mutable in [false, true] {
            let mut doc = Parser::new()
                .parse(r#"<outer xmlns:p="urn:one"/>"#)
                .unwrap();
            let outer = doc.document_element().unwrap();
            let parent = doc
                .import_subtree_with_ns(&hijack_src, hijack_parent, false, Some(outer))
                .unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let child = doc.first_child(parent).unwrap();
            assert!(doc.cleanup_namespaces(child, &[], &[]));
            let out = doc.to_xml();
            assert_eq!(
                out,
                r#"<outer xmlns:p="urn:one"><p:parent xmlns:p="urn:two"><child><x:One xmlns:x="urn:one"/></child></p:parent></outer>"#
            );
            let reparsed = Parser::new().parse(&out).unwrap();
            let r_one = reparsed
                .first_child(
                    reparsed
                        .first_child(
                            reparsed
                                .first_child(reparsed.document_element().unwrap())
                                .unwrap(),
                        )
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(
                reparsed
                    .element(r_one)
                    .unwrap()
                    .name
                    .namespace_uri
                    .as_deref(),
                Some("urn:one")
            );
        }

        // Under repaired `p:parent` in `urn:two`:
        // 1) `<child><p:sub/></child>` reuses `p` cleanly without synthesizing `ns0`.
        // 2) `<child xmlns:p="urn:two" type="p:T"/>` with `keep_ns_prefixes = &["p"]`
        //    retains explicit `xmlns:p="urn:two"` on `child` because parent's binding
        //    is only synthesized (not stored in DOM).
        let same_uri_src = Parser::new()
            .parse(
                r#"<wrap xmlns:p="urn:two"><p:parent><child xmlns:p="urn:two" type="p:T"><p:sub/></child></p:parent></wrap>"#,
            )
            .unwrap();
        let same_uri_parent = same_uri_src
            .first_child(same_uri_src.document_element().unwrap())
            .unwrap();
        for use_mutable in [false, true] {
            let mut doc = Parser::new().parse("<outer/>").unwrap();
            let outer = doc.document_element().unwrap();
            let parent = doc
                .import_subtree_with_ns(&same_uri_src, same_uri_parent, false, Some(outer))
                .unwrap();
            if use_mutable {
                doc.ensure_mutable();
            }
            let child = doc.first_child(parent).unwrap();
            assert!(doc.cleanup_namespaces(child, &[], &["p"]));
            assert_eq!(
                doc.to_xml(),
                r#"<outer><p:parent xmlns:p="urn:two"><child xmlns:p="urn:two" type="p:T"><p:sub/></child></p:parent></outer>"#
            );
            // Without `keep_ns_prefixes`, `<p:sub/>` still reuses `p` (no `ns0`).
            assert!(doc.cleanup_namespaces(child, &[], &[]));
            assert_eq!(
                doc.to_xml(),
                r#"<outer><p:parent xmlns:p="urn:two"><child type="p:T"><p:sub/></child></p:parent></outer>"#
            );
        }

        // Contrast control: when `parent` does NOT rebind `p`, redundant
        // `xmlns:p="urn:one"` on `child` is still removed.
        let mut ctrl = Parser::new()
            .parse(r#"<outer xmlns:p="urn:one"><plain><child xmlns:p="urn:one" type="p:T"/></plain></outer>"#)
            .unwrap();
        let plain = ctrl.first_child(ctrl.document_element().unwrap()).unwrap();
        let ctrl_child = ctrl.first_child(plain).unwrap();
        assert!(ctrl.cleanup_namespaces(ctrl_child, &[], &["p"]));
        assert_eq!(
            ctrl.to_xml(),
            r#"<outer xmlns:p="urn:one"><plain><child type="p:T"/></plain></outer>"#
        );
    }

    #[test]
    fn import_subtree_with_ns_preserves_ns_under_repaired_ancestor() {
        // PR #91 review comment 4959309214: `filter_redundant_inherited_ns` must
        // respect serializer-repaired bindings on destination ancestors.
        let parent_src = Parser::new()
            .parse(r#"<wrap xmlns:p="urn:two"><p:parent/></wrap>"#)
            .unwrap();
        let parent_src_id = parent_src
            .first_child(parent_src.document_element().unwrap())
            .unwrap();

        let child_src = Parser::new()
            .parse(r#"<wrap xmlns:p="urn:one"><child type="p:T"/></wrap>"#)
            .unwrap();
        let child_src_id = child_src
            .first_child(child_src.document_element().unwrap())
            .unwrap();

        let child_src_two = Parser::new()
            .parse(r#"<wrap xmlns:p="urn:two"><child2 type="p:T"/></wrap>"#)
            .unwrap();
        let child_src_two_id = child_src_two
            .first_child(child_src_two.document_element().unwrap())
            .unwrap();

        for use_mutable in [false, true] {
            let mut dst = Parser::new()
                .parse(r#"<outer xmlns:p="urn:one"/>"#)
                .unwrap();
            let outer = dst.document_element().unwrap();
            let parent = dst
                .import_subtree_with_ns(&parent_src, parent_src_id, false, Some(outer))
                .unwrap();
            if use_mutable {
                dst.ensure_mutable();
            } else {
                assert!(dst.is_compact());
                assert!(!compact_tree(&dst).compact_serializable);
            }

            // Append path preserves `xmlns:p="urn:one"` because `p:parent`
            // synthesizes `p -> urn:two`, shadowing `outer`'s `p -> urn:one`.
            let imported = dst
                .import_subtree_with_ns(&child_src, child_src_id, true, Some(parent))
                .unwrap();
            let mut decls = Vec::new();
            dst.for_each_ns_decl(imported, |p, u| decls.push((p, u)));
            assert_eq!(decls, vec![("p", "urn:one")]);

            // Prepend path also preserves `xmlns:p="urn:one"`.
            let prepended = dst
                .import_subtree_prepend(&child_src, child_src_id, parent)
                .unwrap();
            let mut pdecls = Vec::new();
            dst.for_each_ns_decl(prepended, |p, u| pdecls.push((p, u)));
            assert_eq!(pdecls, vec![("p", "urn:one")]);

            // Importing `p -> urn:two` under repaired `p:parent` (unstored
            // `p -> urn:two`) also keeps `xmlns:p="urn:two"` on the child so
            // DOM queries and subtree serialization do not lose it.
            let imported_two = dst
                .import_subtree_with_ns(&child_src_two, child_src_two_id, true, Some(parent))
                .unwrap();
            let mut decls_two = Vec::new();
            dst.for_each_ns_decl(imported_two, |p, u| decls_two.push((p, u)));
            assert_eq!(decls_two, vec![("p", "urn:two")]);

            let out = dst.to_xml();
            assert_eq!(
                out,
                r#"<outer xmlns:p="urn:one"><p:parent xmlns:p="urn:two"><child xmlns:p="urn:one" type="p:T"/><child xmlns:p="urn:one" type="p:T"/><child2 xmlns:p="urn:two" type="p:T"/></p:parent></outer>"#
            );
            let reparsed = Parser::new().parse(&out).unwrap();
            let r_parent = reparsed
                .first_child(reparsed.document_element().unwrap())
                .unwrap();
            assert_eq!(
                reparsed
                    .element(r_parent)
                    .unwrap()
                    .name
                    .namespace_uri
                    .as_deref(),
                Some("urn:two")
            );
        }

        // Contrast control: when destination ancestor does NOT rebind `p`,
        // `xmlns:p="urn:one"` is still deduplicated on both Mutable and Compact.
        for use_mutable in [false, true] {
            let mut dst = Parser::new()
                .parse(r#"<outer xmlns:p="urn:one"><plain/></outer>"#)
                .unwrap();
            if use_mutable {
                dst.ensure_mutable();
            }
            let plain = dst.first_child(dst.document_element().unwrap()).unwrap();
            let imported = dst
                .import_subtree_with_ns(&child_src, child_src_id, true, Some(plain))
                .unwrap();
            let mut decls = Vec::new();
            dst.for_each_ns_decl(imported, |p, u| decls.push((p, u)));
            assert!(decls.is_empty());
        }
    }

    #[test]
    fn cleanup_namespaces_pr91_namespace_unaware_compact_mutable_parity() {
        // PR #91 review comment 4959309280: `Parser::with_namespace_aware(false)`
        // must behave identically on Compact and Mutable storage instead of
        // silently ignoring `top_nsmap` / `keep_ns_prefixes` on Compact.
        type CleanupCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [&'a str], &'a str);
        let cases: &[CleanupCase<'_>] = &[
            ("<r/>", &[("p", "urn:p")], &["p"], r#"<r xmlns:p="urn:p"/>"#),
            ("<r/>", &[("p", "urn:p")], &[], "<r/>"),
            (r#"<r xmlns:unused="urn:u"/>"#, &[], &[], "<r/>"),
            (
                r#"<r xmlns:unused="urn:u"/>"#,
                &[],
                &["unused"],
                r#"<r xmlns:unused="urn:u"/>"#,
            ),
            (
                r#"<r a="1"><c/></r>"#,
                &[("p", "urn:p")],
                &["p"],
                r#"<r xmlns:p="urn:p" a="1"><c/></r>"#,
            ),
        ];
        for &(xml, top, keep, expected) in cases {
            let mut compact_doc = Parser::with_namespace_aware(false).parse(xml).unwrap();
            let c_root = compact_doc.document_element().unwrap();
            assert!(compact_doc.cleanup_namespaces(c_root, top, keep));

            let mut mutable_doc = Parser::with_namespace_aware(false).parse(xml).unwrap();
            mutable_doc.ensure_mutable();
            let m_root = mutable_doc.document_element().unwrap();
            assert!(mutable_doc.cleanup_namespaces(m_root, top, keep));

            assert_eq!(compact_doc.to_xml(), mutable_doc.to_xml(), "xml={xml}");
            assert_eq!(compact_doc.to_xml(), expected, "xml={xml}");
        }
    }

    #[test]
    fn cleanup_namespaces_pr91_shadowed_same_uri_and_cascading_default_chain() {
        // Adversarial complexity regression #1: N kept prefixes all bound to
        // `urn:same`, all shadowed on `<mid>` by `urn:other`, followed by M
        // descendants in `urn:same` (Dancing Links keeps active lookup O(1)).
        let n_pfx = 200usize;
        let m_leaves = 400usize;
        let keep_owned: Vec<String> = (0..n_pfx).map(|i| format!("p{i}")).collect();
        let keep_refs: Vec<&str> = keep_owned.iter().map(String::as_str).collect();
        let mut xml = String::from("<r");
        for i in 0..n_pfx {
            xml.push_str(&format!(r#" xmlns:p{i}="urn:same""#));
        }
        xml.push_str("><mid");
        for i in 0..n_pfx {
            xml.push_str(&format!(r#" xmlns:p{i}="urn:other""#));
        }
        xml.push('>');
        for _ in 0..m_leaves {
            xml.push_str(r#"<x:leaf xmlns:x="urn:same"/>"#);
        }
        xml.push_str("</mid><after><x:leaf xmlns:x=\"urn:same\"/></after></r>");
        let out = assert_cleanup_parity(&xml, &[], &keep_refs);
        // Inside `<mid>`, all `p0..p199` are shadowed, so `<x:leaf>` keeps `x`.
        assert!(out.contains(r#"<x:leaf xmlns:x="urn:same"/>"#));
        // After `</mid>`, Dancing Links restored `p0 -> urn:same`, so `<after>`
        // consolidates `<x:leaf>` back to `<p0:leaf/>`.
        assert!(out.ends_with("<after><p0:leaf/></after></r>"));

        // Adversarial complexity regression #2: cascading default + prefixed
        // shadow chain (`r0 -> m0 -> r1 -> m1 -> a2 -> ... -> aK`) where
        // pass-2 attribute-URI Euler-tour hint collapses the entire chain in
        // 2 passes instead of K+1 passes.
        let k = 30usize;
        let mut chain = String::from(r#"<r0 xmlns:p0="urn:0""#);
        for i in 1..=k {
            chain.push_str(&format!(r#" xmlns:p{i}="urn:{}""#, i * 2));
        }
        chain.push('>');
        for i in 0..=k {
            chain.push_str(&format!("<p{i}:k{i}/>"));
        }
        chain.push_str(r#"<m0 xmlns:p0="urn:unused">"#);
        for i in 1..=k {
            let odd = i * 2 - 1;
            let prev_even = (i - 1) * 2;
            chain.push_str(&format!(
                r#"<r{i} xmlns="urn:{odd}"><e{i}/><m{i} xmlns="urn:{prev_even}"><u{i}/><a{i} xmlns:p{i}="urn:{odd}"><p{i}:v{i}/>"#
            ));
        }
        for i in (1..=k).rev() {
            chain.push_str(&format!("</a{i}></m{i}></r{i}>"));
        }
        chain.push_str("</m0></r0>");
        let out_chain = assert_cleanup_parity(&chain, &[], &[]);
        // Every intermediate `m_i` and `a_i` shadow was pruned cleanly; `e_i`
        // and `v_i` stay in `urn:odd` via `r_i`'s default namespace, and `u_i`
        // consolidated to `p{i-1}:u{i}` via `r0`.
        assert!(!out_chain.contains("urn:unused"));
        assert!(out_chain.contains("<v1/>"));
        assert!(out_chain.contains(&format!("<v{k}/>")));
        assert!(out_chain.contains("<p0:u1/>"));
        assert!(out_chain.contains(&format!("<p{}:u{k}/>", k - 1)));

        // Contrast control: when `a1` DOES have an attribute in `urn:1`, its
        // prefixed `xmlns:p1="urn:1"` MUST survive (attributes cannot use default).
        let with_attr = concat!(
            r#"<r0 xmlns:p0="urn:0" xmlns:p1="urn:2"><p0:k0/><p1:k1/>"#,
            r#"<m0 xmlns:p0="urn:unused">"#,
            r#"<r1 xmlns="urn:1"><e1/><m1 xmlns="urn:0"><u1/>"#,
            r#"<a1 xmlns:p1="urn:1" p1:k="1"><p1:v1/></a1>"#,
            r#"</m1></r1></m0></r0>"#
        );
        let out_attr = assert_cleanup_parity(with_attr, &[], &[]);
        assert_eq!(
            out_attr,
            concat!(
                r#"<r0 xmlns:p0="urn:0" xmlns:p1="urn:2"><p0:k0/><p1:k1/>"#,
                r#"<m0><r1 xmlns="urn:1"><e1/><p0:m1><p0:u1/>"#,
                r#"<p0:a1 xmlns:p1="urn:1" p1:k="1"><v1/></p0:a1>"#,
                r#"</p0:m1></r1></m0></r0>"#
            )
        );
    }

    #[test]
    fn cleanup_namespaces_pr91_unchanged_top_nsmap_does_not_grow_arena() {
        // Repeatedly cleaning with an identical `top_nsmap` (or a rejected
        // conflicting default `top_nsmap` on an unnamespaced root) must be a
        // true no-op with zero `owned_strings` / `namespaces` growth.
        let mut doc = Parser::new().parse(r#"<p:r xmlns:p="urn:p"/>"#).unwrap();
        let root = doc.document_element().unwrap();
        assert!(doc.cleanup_namespaces(root, &[("p", "urn:p")], &[]));
        let owned_after_first = compact_tree(&doc).owned_strings.len();
        let ns_after_first = compact_tree(&doc).namespaces.len();
        for _ in 0..10 {
            assert!(doc.cleanup_namespaces(root, &[("p", "urn:p")], &[]));
            assert!(doc.is_compact());
            assert_eq!(compact_tree(&doc).owned_strings.len(), owned_after_first);
            assert_eq!(compact_tree(&doc).namespaces.len(), ns_after_first);
        }
        assert_eq!(doc.to_xml(), r#"<p:r xmlns:p="urn:p"/>"#);

        // Same check for an unnamespaced root with conflicting default `top_nsmap`.
        let mut bare = Parser::new().parse("<r/>").unwrap();
        let bare_root = bare.document_element().unwrap();
        let bare_owned_0 = compact_tree(&bare).owned_strings.len();
        let bare_ns_0 = compact_tree(&bare).namespaces.len();
        for _ in 0..10 {
            assert!(bare.cleanup_namespaces(bare_root, &[("", "urn:u")], &[""]));
            assert!(bare.is_compact());
            assert_eq!(compact_tree(&bare).owned_strings.len(), bare_owned_0);
            assert_eq!(compact_tree(&bare).namespaces.len(), bare_ns_0);
        }
        assert_eq!(bare.to_xml(), "<r/>");

        // Contrast control: changing the URI or order via `top_nsmap` IS detected.
        let mut changed = Parser::new()
            .parse(r#"<p:r xmlns:p="urn:p" xmlns:q="urn:q"><q:c/></p:r>"#)
            .unwrap();
        let ch_root = changed.document_element().unwrap();
        assert!(changed.cleanup_namespaces(ch_root, &[("q", "urn:q")], &[]));
        assert_eq!(
            changed.to_xml(),
            r#"<p:r xmlns:q="urn:q" xmlns:p="urn:p"><q:c/></p:r>"#
        );
    }
}
