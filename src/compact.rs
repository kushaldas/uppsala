//! Compact flat-arena DOM storage for parsed XML documents.
//!
//! Parsed documents are stored in contiguous, mostly `Copy` arrays plus a
//! single bump-allocated `String` for entity-expanded text/attributes:
//!
//! - `nodes`: 40-byte [`CompactNode`] entries (vs. 160-byte `NodeData`)
//! - `attrs`: 16-byte [`CompactAttr`] entries (vs. 96-byte `Attribute`, and zero
//!   per-element `Vec` heap allocations)
//! - `ns_decls`: 12-byte [`CompactNsDecl`] entries + sparse `ns_decl_ranges`
//! - `namespaces`: deduplicated/interned namespace URI table indexed by 12-bit `u16`
//! - `owned_strings`: single bump buffer for all entity/CR-normalized strings
//!
//! All read-only DOM queries, tree navigation, text/attribute accessors,
//! XPath preparation, and serialization operate directly on this compact layout.
//! Legacy [`Document::node_kind`] / [`Document::element`] references materialize
//! individual nodes on demand into `view_cache`. Compact attribute edits
//! invalidate the edited element’s view. General DOM mutations can promote
//! the storage to a mutable `Vec<NodeData>`.

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::dom::{
    Attribute, Document, Element, NodeData, NodeId, NodeKind, OptNodeId, ProcessingInstruction,
    QName, XmlDeclaration,
};
use crate::error::XmlError;
use crate::namespace::{XMLNS_NAMESPACE, XML_NAMESPACE};
use crate::parser::{
    is_xml_char, parse_cdata, parse_comment, parse_doctype, parse_name, parse_pi,
    parse_quoted_value_with_entities, parse_reference_into, parse_xml_declaration, scan_name_fast,
    Cursor, EntityCache, EntityMap,
};

pub(crate) const KIND_DOCUMENT: u8 = 0;
pub(crate) const KIND_ELEMENT: u8 = 1;
pub(crate) const KIND_TEXT: u8 = 2;
pub(crate) const KIND_CDATA: u8 = 3;
pub(crate) const KIND_COMMENT: u8 = 4;
pub(crate) const KIND_PI: u8 = 5;
pub(crate) const KIND_ATTRIBUTE: u8 = 6;

pub(crate) const FLAG_OWNED_STR: u8 = 1;
pub(crate) const FLAG_PI_HAS_DATA: u8 = 2;
pub(crate) const FLAG_HAS_NS_DECLS: u8 = 4;
/// Element raw name (or PI target) is stored at `owned_strings[byte_pos..byte_pos+len]`.
pub(crate) const FLAG_NAME_OWNED: u8 = 8;
/// Element/Document has at least one content child (`Element | Comment | PI`).
pub(crate) const FLAG_HAS_CONTENT_CHILD: u8 = 16;

pub(crate) const VAL_OWNED_BIT: u32 = 1u32 << 31;
/// Set in `CompactAttr::val_start` when `VAL_OWNED_BIT` is set in `val_len`
/// and the value lives in `CompactTree::edit_strings` rather than `owned_strings`.
pub(crate) const VAL_EDIT_BIT: u32 = 1u32 << 31;
pub(crate) const ATTR_NAME_OWNED_BIT: u32 = 1u32 << 31;
/// Set in `CompactAttr::name_start` alongside `ATTR_NAME_OWNED_BIT` when the
/// name lives in `CompactTree::edit_strings` rather than `owned_strings`.
pub(crate) const ATTR_NAME_EDIT_BIT: u32 = 1u32 << 30;
/// Exclusive byte limit for `CompactTree::owned_strings` and `edit_strings`
/// (1 GiB, leaving bits 30..31 of `CompactAttr::name_start` for arena tagging).
pub(crate) const OWNED_STR_LIMIT: usize = 1usize << 30;
pub(crate) const NS_PREFIX_OWNED_BIT: u32 = 1u32 << 31;
pub(crate) const PI_DATA_OWNED_BIT: u32 = 1u32 << 31;
/// 12-bit sentinel for "no namespace" (up to 4,095 distinct namespace URIs).
pub(crate) const NS_NONE: u16 = 0x0FFF;
pub(crate) const COLON_NONE: u16 = u16::MAX;
pub(crate) const IDX_NONE: u32 = u32::MAX;

const ATTR_NAME_LEN_MAX: usize = 0x0FFF;
const ATTR_COLON_NONE: u8 = 0xFF;
const ELEM_ATTR_START_MAX: usize = (1 << 22) - 1;
const ELEM_ATTR_LEN_MAX: usize = (1 << 10) - 1;
/// Destination namespace tables up to this size are scanned directly by
/// `intern_namespace_str_cached` instead of consulting the hash cache.
const NS_CACHE_MIN_TABLE: usize = 8;
/// Source of `CompactTree::ns_cache_token` values (0 means "never bound").
static NEXT_NS_CACHE_TOKEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Returns `true` if `(prefix, uri)` is a valid, non-reserved namespace
/// declaration that `cleanup_namespaces` may keep or emit (ADR 0017).
///
/// Reserved bindings (`xmlns` prefix, `xml` prefix, XML namespace URI, XMLNS
/// namespace URI) are always filtered out: `xml:` is implicitly bound by the
/// XML Namespaces specification and never requires an explicit declaration.
pub(crate) fn is_valid_cleanup_ns_decl(prefix: &str, uri: &str) -> bool {
    if prefix == "xmlns" || prefix == "xml" {
        return false;
    }
    if uri == XML_NAMESPACE || uri == XMLNS_NAMESPACE {
        return false;
    }
    if !uri.chars().all(crate::writer::is_xml_char) {
        return false;
    }
    if !prefix.is_empty() && (uri.is_empty() || !crate::writer::is_valid_xml_ncname(prefix)) {
        return false;
    }
    true
}

/// Format `"ns{n}"` into a caller-supplied stack buffer without heap allocation.
pub(crate) fn format_ns_prefix(mut n: usize, buf: &mut [u8; 24]) -> &str {
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    pos -= 2;
    buf[pos] = b'n';
    buf[pos + 1] = b's';
    std::str::from_utf8(&buf[pos..]).expect("ASCII ns prefix")
}

#[derive(Clone, Copy)]
enum CleanupPrefixRef {
    Empty,
    Input { start: u32, len: u32 },
    Owned { start: u32, len: u32 },
    Staged { start: u32, len: u32 },
}

impl CleanupPrefixRef {
    #[inline]
    fn is_empty(self) -> bool {
        matches!(self, CleanupPrefixRef::Empty)
    }

    #[inline]
    fn as_str<'s>(self, input: &'s str, owned: &'s str, staged: &'s str) -> &'s str {
        match self {
            CleanupPrefixRef::Empty => "",
            CleanupPrefixRef::Input { start, len } => {
                let s = start as usize;
                &input[s..s + len as usize]
            }
            CleanupPrefixRef::Owned { start, len } => {
                let s = start as usize;
                &owned[s..s + len as usize]
            }
            CleanupPrefixRef::Staged { start, len } => {
                let s = start as usize;
                &staged[s..s + len as usize]
            }
        }
    }
}

struct CleanupStagedDecl {
    prefix: CleanupPrefixRef,
    ns_id: u16,
    dropped: bool,
    /// Intrusive linked-list pointer for `xmlns=""` entries guarded by the same
    /// ancestor default-namespace slot (`usize::MAX` = end of list).
    next_guarded: usize,
}

struct CleanupElemNameEdit {
    node_idx: usize,
    staged_off: u32,
    name_len: u16,
    colon_off: u16,
}

struct CleanupAttrNameEdit {
    attr_idx: usize,
    staged_off: u32,
    name_len: usize,
    colon_off: u8,
    ns_id: u16,
}

struct CompactCleanupPlan {
    any_changed: bool,
    pruned_shadow: bool,
    parent_idx: Option<usize>,
    is_whole_doc: bool,
    extra_namespaces: Vec<String>,
    staged_strings: String,
    staged_elem_edits: Vec<CleanupElemNameEdit>,
    staged_attr_edits: Vec<CleanupAttrNameEdit>,
    staged_decls: Vec<CleanupStagedDecl>,
    visited_decl_ranges: Vec<(u32, u32, u32)>,
    visited_ids: crate::fasthash::FastHashSet<u32>,
}

impl CompactCleanupPlan {
    fn no_op() -> Self {
        CompactCleanupPlan {
            any_changed: false,
            pruned_shadow: false,
            parent_idx: None,
            is_whole_doc: false,
            extra_namespaces: Vec::new(),
            staged_strings: String::new(),
            staged_elem_edits: Vec::new(),
            staged_attr_edits: Vec::new(),
            staged_decls: Vec::new(),
            visited_decl_ranges: Vec::new(),
            visited_ids: crate::fasthash::FastHashSet::default(),
        }
    }
}

/// A fresh, never reused `ns_cache_token`, or `None` once the counter is
/// exhausted (tokens are never recycled, so a stale cache can never be
/// mistaken for a bound one).
fn next_ns_cache_token() -> Option<u32> {
    use std::sync::atomic::Ordering::Relaxed;
    NEXT_NS_CACHE_TOKEN
        .fetch_update(Relaxed, Relaxed, |v| v.checked_add(1))
        .ok()
}

/// Hash mirror of one destination tree's namespace table, used by
/// `intern_namespace_str_cached` so hits and misses are both O(1).
///
/// The cache is bound to a single tree through `CompactTree::ns_cache_token`
/// and resynchronised lazily (the table is append-only), so a URI absent from
/// a synchronised cache is known to be absent from the table. Using it with a
/// different destination rebinds and reseeds it.
#[derive(Debug, Default)]
pub(crate) struct NsInternCache {
    map: crate::fasthash::FastHashMap<String, u16>,
    /// Number of leading `namespaces` entries mirrored in `map`.
    synced: usize,
    /// `ns_cache_token` of the tree `map` mirrors (0 = unbound).
    token: u32,
}

#[cfg(test)]
impl NsInternCache {
    /// The namespace id cached for `uri`, if any.
    pub(crate) fn cached_id(&self, uri: &str) -> Option<u16> {
        self.map.get(uri).copied()
    }
}

/// Minimum unreferenced attribute-edit bytes before compacting attribute storage.
const ATTR_GC_MIN_DEAD_BYTES: usize = 4096;
/// Minimum abandoned `attrs` slots before compacting attribute storage.
const ATTR_GC_MIN_DEAD_SLOTS: usize = 1024;

/// 40-byte `Copy` node record stored in `CompactTree::nodes`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactNode {
    pub kind: u8,
    pub flags: u8,
    pub ns_id: u16,
    pub parent: u32,
    pub first_child: u32,
    pub last_child: u32,
    pub next_sibling: u32,
    pub prev_sibling: u32,
    pub byte_pos: u32,
    pub byte_end_pos: u32,
    /// - `Element`: low 22 bits = `attr_start`, high 10 bits = `attr_len`.
    /// - `Text`/`CData`/`Comment` (when `FLAG_OWNED_STR`): start offset in `owned_strings`.
    /// - `PI` (when `FLAG_PI_HAS_DATA`): index into `CompactTree::pi_data`.
    /// - `Attribute`: index into `CompactTree::attrs`.
    pub aux1: u32,
    /// - `Element`: low 16 bits = raw name length, high 16 bits = colon offset (`COLON_NONE` if none).
    /// - `Text`/`CData`/`Comment` (when `FLAG_OWNED_STR`): byte length in `owned_strings`.
    /// - `PI`: target byte length (`target_start == byte_pos + 2`).
    pub aux2: u32,
}

const _: () = assert!(std::mem::size_of::<CompactNode>() == 40);

impl CompactNode {
    #[inline(always)]
    pub(crate) fn pack_elem_attrs(start: usize, len: usize) -> u32 {
        (start as u32) | ((len as u32) << 22)
    }

    /// Pack the attribute range of an imported element. An empty range has
    /// no start to record, and the arena length it would otherwise carry may
    /// already be past the packed start limit.
    #[inline(always)]
    fn pack_import_attrs(start: usize, len: usize) -> u32 {
        Self::pack_elem_attrs(if len == 0 { 0 } else { start }, len)
    }

    #[inline(always)]
    pub(crate) fn elem_attr_start(self) -> usize {
        (self.aux1 & 0x003F_FFFF) as usize
    }

    #[inline(always)]
    pub(crate) fn elem_attr_len(self) -> usize {
        (self.aux1 >> 22) as usize
    }

    #[inline(always)]
    pub(crate) fn pack_elem_name(name_len: u16, colon_off: u16) -> u32 {
        (name_len as u32) | ((colon_off as u32) << 16)
    }

    #[inline(always)]
    pub(crate) fn elem_name_start(self) -> usize {
        self.byte_pos as usize + 1
    }

    #[inline(always)]
    pub(crate) fn elem_name_len(self) -> usize {
        (self.aux2 & 0xFFFF) as usize
    }

    #[inline(always)]
    pub(crate) fn elem_colon_off(self) -> u16 {
        (self.aux2 >> 16) as u16
    }

    #[inline(always)]
    pub(crate) fn parent_opt(self) -> Option<NodeId> {
        if self.parent == IDX_NONE {
            None
        } else {
            Some(NodeId(self.parent as usize))
        }
    }

    #[inline(always)]
    pub(crate) fn first_child_opt(self) -> Option<NodeId> {
        if self.first_child == IDX_NONE {
            None
        } else {
            Some(NodeId(self.first_child as usize))
        }
    }

    #[inline(always)]
    pub(crate) fn last_child_opt(self) -> Option<NodeId> {
        if self.last_child == IDX_NONE {
            None
        } else {
            Some(NodeId(self.last_child as usize))
        }
    }

    #[inline(always)]
    pub(crate) fn next_sibling_opt(self) -> Option<NodeId> {
        if self.next_sibling == IDX_NONE {
            None
        } else {
            Some(NodeId(self.next_sibling as usize))
        }
    }

    #[inline(always)]
    pub(crate) fn prev_sibling_opt(self) -> Option<NodeId> {
        if self.prev_sibling == IDX_NONE {
            None
        } else {
            Some(NodeId(self.prev_sibling as usize))
        }
    }
}

/// 16-byte `Copy` attribute record stored in `CompactTree::attrs`.
///
/// Power-of-two size gives `shl 4` indexing and clean 2x `u64` writes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactAttr {
    pub name_start: u32,
    pub val_start: u32,
    /// Low 31 bits = byte length; top bit (`VAL_OWNED_BIT`) = stored in `owned_strings`.
    pub val_len: u32,
    /// Bits `0..12`: `name_len` (0..4095)
    /// Bits `12..20`: `colon_off` (`0..254`, `ATTR_COLON_NONE = 255`)
    /// Bits `20..32`: `ns_id` (`0..4094`, `NS_NONE = 4095`)
    pub meta: u32,
}

const _: () = assert!(std::mem::size_of::<CompactAttr>() == 16);

impl CompactAttr {
    #[inline(always)]
    pub(crate) fn new(
        name_start: u32,
        name_len: usize,
        colon_off: u8,
        val_start: u32,
        val_len: u32,
        ns_id: u16,
    ) -> Self {
        CompactAttr {
            name_start,
            val_start,
            val_len,
            meta: (name_len as u32) | ((colon_off as u32) << 12) | ((ns_id as u32) << 20),
        }
    }

    #[inline(always)]
    pub(crate) fn name_len(self) -> usize {
        (self.meta & 0x0FFF) as usize
    }

    #[inline(always)]
    pub(crate) fn colon_off(self) -> u8 {
        ((self.meta >> 12) & 0xFF) as u8
    }

    #[inline(always)]
    pub(crate) fn ns_id(self) -> u16 {
        (self.meta >> 20) as u16
    }

    #[inline(always)]
    pub(crate) fn set_ns_id(&mut self, ns_id: u16) {
        self.meta = (self.meta & 0x000F_FFFF) | ((ns_id as u32) << 20);
    }

    #[inline(always)]
    pub(crate) fn raw_name_in<'s>(self, input: &'s str, owned: &'s str, edit: &'s str) -> &'s str {
        let len = self.name_len();
        if (self.name_start & ATTR_NAME_OWNED_BIT) == 0 {
            let s = self.name_start as usize;
            &input[s..s + len]
        } else {
            let s = (self.name_start & !(ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)) as usize;
            if (self.name_start & ATTR_NAME_EDIT_BIT) == 0 {
                &owned[s..s + len]
            } else {
                &edit[s..s + len]
            }
        }
    }

    #[inline(always)]
    pub(crate) fn local_name_in<'s>(
        self,
        input: &'s str,
        owned: &'s str,
        edit: &'s str,
    ) -> &'s str {
        let raw = self.raw_name_in(input, owned, edit);
        let c = self.colon_off();
        if c == ATTR_COLON_NONE {
            raw
        } else {
            &raw[c as usize + 1..]
        }
    }

    #[inline(always)]
    pub(crate) fn prefix_in<'s>(
        self,
        input: &'s str,
        owned: &'s str,
        edit: &'s str,
    ) -> Option<&'s str> {
        let c = self.colon_off();
        if c == ATTR_COLON_NONE {
            None
        } else {
            Some(&self.raw_name_in(input, owned, edit)[..c as usize])
        }
    }

    #[inline(always)]
    pub(crate) fn raw_name(self, input: &str) -> &str {
        let s = self.name_start as usize;
        &input[s..s + self.name_len()]
    }

    #[inline(always)]
    pub(crate) fn local_name(self, input: &str) -> &str {
        let raw = self.raw_name(input);
        let c = self.colon_off();
        if c == ATTR_COLON_NONE {
            raw
        } else {
            &raw[c as usize + 1..]
        }
    }

    #[inline(always)]
    pub(crate) fn prefix(self, input: &str) -> Option<&str> {
        let c = self.colon_off();
        if c == ATTR_COLON_NONE {
            None
        } else {
            Some(&self.raw_name(input)[..c as usize])
        }
    }

    #[inline(always)]
    pub(crate) fn value_str<'s>(self, input: &'s str, owned: &'s str, edit: &'s str) -> &'s str {
        let len = (self.val_len & !VAL_OWNED_BIT) as usize;
        if (self.val_len & VAL_OWNED_BIT) == 0 {
            let start = self.val_start as usize;
            &input[start..start + len]
        } else {
            let start = (self.val_start & !VAL_EDIT_BIT) as usize;
            if (self.val_start & VAL_EDIT_BIT) == 0 {
                &owned[start..start + len]
            } else {
                &edit[start..start + len]
            }
        }
    }

    #[inline]
    pub(crate) fn value_cow<'a>(self, input: &'a str, owned: &str, edit: &str) -> Cow<'a, str> {
        let len = (self.val_len & !VAL_OWNED_BIT) as usize;
        if (self.val_len & VAL_OWNED_BIT) == 0 {
            let start = self.val_start as usize;
            Cow::Borrowed(&input[start..start + len])
        } else {
            let start = (self.val_start & !VAL_EDIT_BIT) as usize;
            if (self.val_start & VAL_EDIT_BIT) == 0 {
                Cow::Owned(owned[start..start + len].to_string())
            } else {
                Cow::Owned(edit[start..start + len].to_string())
            }
        }
    }
}

/// 12-byte `Copy` namespace declaration record stored in `CompactTree::ns_decls`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactNsDecl {
    pub prefix_start: u32,
    pub prefix_len: u32,
    /// Index into `CompactTree::namespaces`, or `NS_NONE` for an empty URI (`xmlns=""`).
    pub ns_id: u16,
    pub _pad: u16,
}

impl CompactNsDecl {
    #[inline(always)]
    pub(crate) fn prefix_in<'s>(self, input: &'s str, owned: &'s str) -> &'s str {
        if self.prefix_len == 0 {
            ""
        } else {
            let s = (self.prefix_start & !NS_PREFIX_OWNED_BIT) as usize;
            let len = self.prefix_len as usize;
            if (self.prefix_start & NS_PREFIX_OWNED_BIT) == 0 {
                &input[s..s + len]
            } else {
                &owned[s..s + len]
            }
        }
    }

    #[inline(always)]
    pub(crate) fn prefix(self, input: &str) -> &str {
        if self.prefix_len == 0 {
            ""
        } else {
            let s = self.prefix_start as usize;
            &input[s..s + self.prefix_len as usize]
        }
    }

    #[inline(always)]
    pub(crate) fn prefix_bytes(self, bytes: &[u8]) -> &[u8] {
        if self.prefix_len == 0 {
            b""
        } else {
            let s = self.prefix_start as usize;
            &bytes[s..s + self.prefix_len as usize]
        }
    }
}

/// Sparse side-table entry mapping an element `node_id` to its slice of `ns_decls`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NsDeclRange {
    pub node_id: u32,
    pub start: u32,
    pub len: u32,
}

/// Flat-arena DOM representation created by the fast parser.
#[derive(Debug)]
pub(crate) struct CompactTree<'a> {
    pub nodes: Vec<CompactNode>,
    pub attrs: Vec<CompactAttr>,
    pub ns_decls: Vec<CompactNsDecl>,
    pub ns_decl_ranges: Vec<NsDeclRange>,
    pub pi_data: Vec<(u32, u32)>,
    pub namespaces: Vec<Cow<'a, str>>,
    pub owned_strings: String,
    /// Number of non-attribute tree nodes (excludes virtual XPath attributes
    /// appended by `prepare_xpath()`).
    pub tree_node_len: u32,
    /// True when parsed with `namespace_aware = true` (so unprefixed elements
    /// under a default namespace were qualified during parsing).
    pub namespace_aware: bool,
    /// True when `byte_pos..byte_end_pos` are valid source ranges in `input`.
    pub has_source_ranges: bool,
    /// True when `nodes[0..tree_node_len]` are strictly in pre-order document
    /// order so every subtree is a contiguous slice `id..subtree_end(id)`.
    pub preorder_contiguous: bool,
    /// True when `write_compact_node_to` is guaranteed byte-identical to
    /// `write_node_to` (parsed intact trees and compact-aggregated trees
    /// without conflicting default-namespace scope).
    pub compact_serializable: bool,
    /// Bitmask of miscellaneous node kinds present in this tree:
    /// bit 0 (`1`) = Comment, bit 1 (`2`) = CData, bit 2 (`4`) = ProcessingInstruction.
    pub present_misc_kinds: u8,
    /// Separate arena for strings written exclusively by in-place attribute
    /// edits (`set_attribute_compact`). Boxed lazily so unedited documents
    /// keep `CompactTree` compact (224 bytes); keeping edited attribute
    /// strings out of `owned_strings` ensures imports never seal them, so
    /// replaced or removed values remain reclaimable across any number of
    /// interleaved imports.
    #[allow(clippy::box_collection)]
    pub edit_strings: Option<Box<String>>,
    /// Bytes inside `edit_strings` no live attribute references.
    pub edit_dead_bytes: u32,
    /// `attrs` slots abandoned by attribute relocation or removal.
    pub dead_attr_slots: u32,
    /// Identity token binding an `NsInternCache` to this tree's namespace
    /// table; 0 until a cache is first used with this tree.
    pub ns_cache_token: u32,
    /// On-demand per-node `NodeKind<'a>` view cache for `Document::node_kind`
    /// and `Document::element`. Never allocated unless those methods are called.
    ///
    /// Stored with lifetime erased to `'static` so `CompactTree<'a>` (and thus
    /// `Document<'a>`) remains covariant in `'a` despite `OnceLock`'s internal
    /// `UnsafeCell`. Borrowed slices stored here point into the document's own
    /// `input: &'a str`, are never exposed as `'static`, and are only returned
    /// re-narrowed to `&NodeKind<'a>`.
    pub view_cache: OnceLock<Box<[OnceLock<NodeKind<'static>>]>>,
}

impl<'a> Clone for CompactTree<'a> {
    fn clone(&self) -> Self {
        CompactTree {
            nodes: self.nodes.clone(),
            attrs: self.attrs.clone(),
            ns_decls: self.ns_decls.clone(),
            ns_decl_ranges: self.ns_decl_ranges.clone(),
            pi_data: self.pi_data.clone(),
            namespaces: self.namespaces.clone(),
            owned_strings: self.owned_strings.clone(),
            tree_node_len: self.tree_node_len,
            namespace_aware: self.namespace_aware,
            has_source_ranges: self.has_source_ranges,
            preorder_contiguous: self.preorder_contiguous,
            compact_serializable: self.compact_serializable,
            present_misc_kinds: self.present_misc_kinds,
            edit_strings: self.edit_strings.clone(),
            edit_dead_bytes: self.edit_dead_bytes,
            dead_attr_slots: self.dead_attr_slots,
            // A clone's namespace table diverges from the original's, so it
            // must not share the original's cache binding.
            ns_cache_token: 0,
            view_cache: OnceLock::new(),
        }
    }
}

impl<'a> CompactTree<'a> {
    pub(crate) fn with_capacity(node_cap: usize, attr_cap: usize) -> Self {
        let mut nodes = Vec::new();
        let _ = nodes.try_reserve(node_cap.saturating_add(1));
        nodes.push(CompactNode {
            kind: KIND_DOCUMENT,
            flags: 0,
            ns_id: NS_NONE,
            parent: IDX_NONE,
            first_child: IDX_NONE,
            last_child: IDX_NONE,
            next_sibling: IDX_NONE,
            prev_sibling: IDX_NONE,
            byte_pos: 0,
            byte_end_pos: 0,
            aux1: 0,
            aux2: 0,
        });
        let mut attrs = Vec::new();
        let _ = attrs.try_reserve(attr_cap);
        CompactTree {
            nodes,
            attrs,
            ns_decls: Vec::new(),
            ns_decl_ranges: Vec::new(),
            pi_data: Vec::new(),
            namespaces: Vec::new(),
            owned_strings: String::new(),
            tree_node_len: 1,
            namespace_aware: true,
            has_source_ranges: true,
            preorder_contiguous: true,
            compact_serializable: true,
            present_misc_kinds: 0,
            edit_strings: None,
            edit_dead_bytes: 0,
            dead_attr_slots: 0,
            ns_cache_token: 0,
            view_cache: OnceLock::new(),
        }
    }

    /// Intern a namespace URI from `&str` using an optional caller-owned hash
    /// cache for O(1) lookups during bulk multi-document imports, for repeated
    /// and for previously unseen URIs alike.
    #[inline]
    pub(crate) fn intern_namespace_str_cached(
        &mut self,
        uri: &str,
        cache: &mut Option<&mut NsInternCache>,
    ) -> Option<u16> {
        // A handful of URIs is cheaper to scan than to hash; the cache only
        // pays off once the destination table has grown.
        if self.namespaces.len() <= NS_CACHE_MIN_TABLE {
            return self.intern_namespace_str(uri);
        }
        let Some(cache) = cache.as_deref_mut() else {
            return self.intern_namespace_str(uri);
        };
        if cache.token == 0 || cache.token != self.ns_cache_token {
            // First use with this destination: bind and reseed from scratch.
            if self.ns_cache_token == 0 {
                match next_ns_cache_token() {
                    Some(token) => self.ns_cache_token = token,
                    // No identity left to bind to: scan instead of caching.
                    None => return self.intern_namespace_str(uri),
                }
            }
            cache.map.clear();
            cache.synced = 0;
            cache.token = self.ns_cache_token;
        }
        if let Some(&id) = cache.map.get(uri) {
            return Some(id);
        }
        // Mirror entries added to the table since the last call (by the
        // small-table path above or by uncached interning); each entry is
        // copied once, so this is amortized O(1) per interned URI.
        let len = self.namespaces.len();
        if cache.synced < len {
            for (i, existing) in self.namespaces.iter().enumerate().skip(cache.synced) {
                cache.map.entry(existing.to_string()).or_insert(i as u16);
            }
            cache.synced = len;
            if let Some(&id) = cache.map.get(uri) {
                return Some(id);
            }
        }
        // The cache mirrors the whole table, so `uri` is new: no scan needed.
        if len >= NS_NONE as usize {
            return None;
        }
        self.namespaces.push(Cow::Owned(uri.to_string()));
        cache.map.insert(uri.to_string(), len as u16);
        cache.synced = len + 1;
        Some(len as u16)
    }

    /// Return the in-scope default namespace ID (`xmlns="..."`) active on `pid`
    /// (walking up element ancestors), or `NS_NONE` if none is bound or it was
    /// reset with `xmlns=""`.
    #[inline]
    fn active_default_ns(&self, pid: usize) -> u16 {
        let mut cur = pid;
        while cur < self.nodes.len() && self.nodes[cur].kind == KIND_ELEMENT {
            let n = self.nodes[cur];
            if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
                for &d in self.elem_ns_decls(cur as u32, n) {
                    if d.prefix_len == 0 {
                        return d.ns_id;
                    }
                }
            }
            if n.parent == IDX_NONE {
                break;
            }
            cur = n.parent as usize;
        }
        NS_NONE
    }

    /// Return a `(nodes, attrs, ns_decls, ns_ranges, owned_bytes)` size
    /// estimate for importing `src_id` into another `CompactTree`.
    #[inline]
    pub(crate) fn subtree_import_size_hint(
        &self,
        src_input: &str,
        src_id: usize,
    ) -> Option<(usize, usize, usize, usize, usize)> {
        let end = self.subtree_end(src_id)?;
        let count = end - src_id;
        if count == 0 {
            return None;
        }
        let src_root = self.nodes[src_id];
        if src_id == 1 && end == self.nodes.len() && self.tree_node_len as usize == self.nodes.len()
        {
            // Appends invalidate tree-wide source ranges but leave the parsed
            // root's original span intact. WholeOwned also copies those
            // input-backed names and values alongside the imported strings.
            let owned_bytes = if src_root.kind == KIND_ELEMENT
                && (src_root.flags & FLAG_NAME_OWNED) == 0
                && (src_root.byte_end_pos as usize) >= (src_root.byte_pos as usize)
                && (src_root.byte_end_pos as usize) <= src_input.len()
            {
                // SourceRange copies the original XML plus decoded values
                // (e.g. entity references) already stored outside that span.
                ((src_root.byte_end_pos - src_root.byte_pos) as usize)
                    .saturating_add(self.owned_strings.len())
            } else {
                self.owned_strings.len()
            };
            let live_edits = self.edit_str().len() - self.edit_dead_bytes as usize;
            let owned_bytes = owned_bytes.saturating_add(live_edits);
            return Some((
                count,
                self.attrs.len() - self.dead_attr_slots as usize,
                self.ns_decls.len(),
                self.ns_decl_ranges.len(),
                owned_bytes,
            ));
        }
        let owned_bytes = if self.has_source_ranges
            && src_root.kind == KIND_ELEMENT
            && (src_root.flags & FLAG_NAME_OWNED) == 0
            && (src_root.byte_end_pos as usize) >= (src_root.byte_pos as usize)
            && (src_root.byte_end_pos as usize) <= src_input.len()
        {
            (src_root.byte_end_pos - src_root.byte_pos) as usize
        } else {
            count * 24
        };
        Some((count, count, 2, 1, owned_bytes))
    }

    /// Intern a namespace URI from `&str`, allocating an owned `String` ONLY
    /// on a miss. Eliminates thousands of throwaway heap allocations during
    /// cross-document `import_subtree_from` calls.
    #[inline]
    pub(crate) fn intern_namespace_str(&mut self, uri: &str) -> Option<u16> {
        let ub = uri.as_bytes();
        for (i, existing) in self.namespaces.iter().enumerate() {
            let eb = existing.as_bytes();
            if eb.len() == ub.len() && eq_same_len(eb, ub) {
                return Some(i as u16);
            }
        }
        let idx = self.namespaces.len();
        if idx >= NS_NONE as usize {
            return None;
        }
        if self.namespaces.capacity() == 0 {
            self.namespaces.reserve(8);
        }
        self.namespaces.push(Cow::Owned(uri.to_string()));
        Some(idx as u16)
    }

    /// Intern a namespace URI, returning its 12-bit `u16` index, or `None` if
    /// the table has reached `NS_NONE` (4,095) distinct URIs.
    #[inline]
    pub(crate) fn intern_namespace(&mut self, uri: Cow<'a, str>) -> Option<u16> {
        let ub = uri.as_bytes();
        for (i, existing) in self.namespaces.iter().enumerate() {
            let eb = existing.as_bytes();
            if eb.len() == ub.len() && eq_same_len(eb, ub) {
                return Some(i as u16);
            }
        }
        let idx = self.namespaces.len();
        if idx >= NS_NONE as usize {
            return None;
        }
        if self.namespaces.capacity() == 0 {
            self.namespaces.reserve(8);
        }
        self.namespaces.push(uri);
        Some(idx as u16)
    }

    #[inline(always)]
    pub(crate) fn ensure_owned_capacity(&mut self, hint: usize) {
        if self.owned_strings.capacity() == 0 {
            self.owned_strings.reserve(hint.clamp(256, 4096));
        }
    }

    #[inline(always)]
    pub(crate) fn find_namespace_id(&self, uri: &str) -> Option<u16> {
        let ub = uri.as_bytes();
        for (i, existing) in self.namespaces.iter().enumerate() {
            if existing.as_bytes() == ub {
                return Some(i as u16);
            }
        }
        None
    }

    #[inline(always)]
    pub(crate) fn ns_uri_cow(&self, ns_id: u16) -> Option<Cow<'a, str>> {
        if ns_id == NS_NONE {
            None
        } else {
            self.namespaces.get(ns_id as usize).cloned()
        }
    }

    #[inline(always)]
    pub(crate) fn elem_raw_name<'s>(&'s self, node: CompactNode, input: &'s str) -> &'s str {
        let len = node.elem_name_len();
        if (node.flags & FLAG_NAME_OWNED) == 0 {
            let start = node.elem_name_start();
            &input[start..start + len]
        } else {
            let start = node.byte_pos as usize;
            &self.owned_strings[start..start + len]
        }
    }

    #[inline(always)]
    pub(crate) fn elem_local_name<'s>(&'s self, node: CompactNode, input: &'s str) -> &'s str {
        let raw = self.elem_raw_name(node, input);
        let colon = node.elem_colon_off();
        if colon == COLON_NONE {
            raw
        } else {
            &raw[colon as usize + 1..]
        }
    }

    #[inline(always)]
    pub(crate) fn elem_prefix<'s>(&'s self, node: CompactNode, input: &'s str) -> Option<&'s str> {
        let colon = node.elem_colon_off();
        if colon == COLON_NONE {
            None
        } else {
            Some(&self.elem_raw_name(node, input)[..colon as usize])
        }
    }

    #[inline(always)]
    pub(crate) fn pi_target_str<'s>(&'s self, node: CompactNode, input: &'s str) -> &'s str {
        let len = node.aux2 as usize;
        if (node.flags & FLAG_NAME_OWNED) == 0 {
            let ts = node.byte_pos as usize + 2;
            &input[ts..ts + len]
        } else {
            let ts = node.byte_pos as usize;
            &self.owned_strings[ts..ts + len]
        }
    }

    #[inline(always)]
    pub(crate) fn pi_data_str<'s>(&'s self, node: CompactNode, input: &'s str) -> Option<&'s str> {
        if (node.flags & FLAG_PI_HAS_DATA) == 0 {
            return None;
        }
        let (ds, dl) = self.pi_data[node.aux1 as usize];
        let start = (ds & !PI_DATA_OWNED_BIT) as usize;
        let len = dl as usize;
        if (ds & PI_DATA_OWNED_BIT) == 0 {
            Some(&input[start..start + len])
        } else {
            Some(&self.owned_strings[start..start + len])
        }
    }

    #[inline(always)]
    pub(crate) fn text_str<'s>(&'s self, node: CompactNode, input: &'s str) -> &'s str {
        if (node.flags & FLAG_OWNED_STR) != 0 {
            let start = node.aux1 as usize;
            let len = node.aux2 as usize;
            &self.owned_strings[start..start + len]
        } else if node.kind == KIND_TEXT {
            &input[node.byte_pos as usize..node.byte_end_pos as usize]
        } else if node.kind == KIND_CDATA {
            &input[node.byte_pos as usize + 9..node.byte_end_pos as usize - 3]
        } else {
            &input[node.byte_pos as usize + 4..node.byte_end_pos as usize - 3]
        }
    }

    #[inline(always)]
    pub(crate) fn elem_attrs(&self, node: CompactNode) -> &[CompactAttr] {
        let len = node.elem_attr_len();
        if len == 0 {
            return &[];
        }
        let start = node.elem_attr_start();
        &self.attrs[start..start + len]
    }

    #[inline(always)]
    pub(crate) fn elem_ns_decls(&self, node_id: u32, node: CompactNode) -> &[CompactNsDecl] {
        if (node.flags & FLAG_HAS_NS_DECLS) == 0 {
            return &[];
        }
        if let Ok(pos) = self
            .ns_decl_ranges
            .binary_search_by_key(&node_id, |r| r.node_id)
        {
            let r = self.ns_decl_ranges[pos];
            let s = r.start as usize;
            return &self.ns_decls[s..s + r.len as usize];
        }
        &[]
    }

    /// Return the exclusive end index of `idx`'s contiguous pre-order subtree
    /// in `self.nodes`, or `None` if `self` is not pre-order contiguous or
    /// `idx` is out of bounds / an attribute node.
    #[inline]
    pub(crate) fn subtree_end(&self, idx: usize) -> Option<usize> {
        let tlen = self.tree_node_len as usize;
        if !self.preorder_contiguous || idx >= tlen {
            return None;
        }
        if idx == 0 {
            return Some(tlen);
        }
        let mut cur = idx as u32;
        loop {
            let n = self.nodes[cur as usize];
            if n.next_sibling != IDX_NONE {
                let ns = n.next_sibling as usize;
                return if ns > idx && ns <= tlen {
                    Some(ns)
                } else {
                    None
                };
            }
            if n.parent == IDX_NONE {
                return Some(tlen);
            }
            cur = n.parent;
        }
    }

    #[inline(always)]
    pub(crate) fn edit_str(&self) -> &str {
        self.edit_strings.as_deref().map_or("", String::as_str)
    }

    #[inline(always)]
    fn edit_strings_mut(&mut self) -> &mut String {
        self.edit_strings
            .get_or_insert_with(|| Box::new(String::new()))
    }

    #[inline(always)]
    fn trim_edit_capacity(&mut self) {
        if let Some(edit) = self.edit_strings.as_deref_mut() {
            if edit.capacity() > ATTR_GC_MIN_DEAD_BYTES && edit.len() <= edit.capacity() / 4 {
                if edit.is_empty() {
                    self.edit_strings = None;
                } else {
                    edit.shrink_to_fit();
                }
            }
        }
    }

    fn invalidate_attribute_view(&mut self, id: usize) {
        if let Some(cache) = self.view_cache.get_mut() {
            cache[id].take();
        }
    }

    /// Repack once attribute edits have left enough unreferenced storage behind
    /// that an `O(nodes + attrs)` compaction pass is amortized `O(1)` per edit.
    #[inline]
    fn collect_attr_storage_if_due(&mut self, limit: usize) {
        let dead_bytes = self.edit_dead_bytes as usize;
        let dead_slots = self.dead_attr_slots as usize;
        if dead_bytes < ATTR_GC_MIN_DEAD_BYTES && dead_slots < ATTR_GC_MIN_DEAD_SLOTS {
            return;
        }
        let records = self.nodes.len() + self.attrs.len();
        let region = self.edit_str().len();
        let strings_due = dead_bytes >= ATTR_GC_MIN_DEAD_BYTES
            && dead_bytes >= records.saturating_mul(2)
            && dead_bytes.saturating_mul(2) >= region;
        if strings_due
            || (dead_slots >= ATTR_GC_MIN_DEAD_SLOTS && dead_slots.saturating_mul(4) >= records)
        {
            self.repack_attrs(limit, strings_due);
        }
    }

    /// Reclaim storage abandoned by in-place attribute edits: drop dead
    /// `attrs` slots and unreferenced bytes of `edit_strings`. Node ids are
    /// unchanged. Returns `false` (and changes nothing) when virtual XPath
    /// attribute nodes index into `attrs`.
    #[cfg(test)]
    pub(crate) fn compact_attr_storage(&mut self) -> bool {
        self.compact_attr_storage_with_limit(ELEM_ATTR_START_MAX)
    }

    /// `compact_attr_storage` with an explicit largest usable `attrs` start
    /// index, so the choice of repacking order is unit-testable.
    pub(crate) fn compact_attr_storage_with_limit(&mut self, attr_start_limit: usize) -> bool {
        self.repack_attrs(attr_start_limit, self.edit_dead_bytes != 0)
    }

    fn repack_attrs(&mut self, attr_start_limit: usize, compact_strings: bool) -> bool {
        if self.tree_node_len as usize != self.nodes.len() {
            return false;
        }
        let live_attrs: usize = self
            .nodes
            .iter()
            .map(|n| {
                if n.kind == KIND_ELEMENT {
                    n.elem_attr_len()
                } else {
                    0
                }
            })
            .sum();
        // Repacking in node order puts the last range at most at
        // `live_attrs - 1`. Past the packed start limit that order is not
        // safe: a range may start at the limit and extend beyond it, and if
        // an early node owns it, later ranges would be pushed past the limit.
        // Repacking in physical order instead never moves a range to a higher
        // start, so every start stays representable.
        let physical_order: Option<Vec<u32>> = if live_attrs.saturating_sub(1) <= attr_start_limit {
            None
        } else {
            let mut order: Vec<u32> = (0..self.nodes.len() as u32)
                .filter(|&i| {
                    let n = self.nodes[i as usize];
                    n.kind == KIND_ELEMENT && n.elem_attr_len() != 0
                })
                .collect();
            order.sort_unstable_by_key(|&i| self.nodes[i as usize].elem_attr_start());
            Some(order)
        };
        let mut new_attrs: Vec<CompactAttr> = Vec::with_capacity(live_attrs);
        let old_edit = self.edit_strings.as_deref().map_or("", String::as_str);
        let mut new_edit = compact_strings
            .then(|| String::with_capacity(old_edit.len() - self.edit_dead_bytes as usize));
        let node_count = self.nodes.len();
        let steps = physical_order.as_ref().map_or(node_count, |o| o.len());
        for step in 0..steps {
            let i = match &physical_order {
                Some(order) => order[step] as usize,
                None => step,
            };
            let n = self.nodes[i];
            if n.kind != KIND_ELEMENT {
                continue;
            }
            let len = n.elem_attr_len();
            if len == 0 {
                self.nodes[i].aux1 = CompactNode::pack_elem_attrs(0, 0);
                continue;
            }
            let start = n.elem_attr_start();
            let new_start = new_attrs.len();
            debug_assert!(new_start <= attr_start_limit);
            self.nodes[i].aux1 = CompactNode::pack_elem_attrs(new_start, len);
            new_attrs.extend_from_slice(&self.attrs[start..start + len]);
            // Slot pressure alone never requires moving any payload bytes.
            let Some(new_edit) = &mut new_edit else {
                continue;
            };
            for a in &mut new_attrs[new_start..] {
                if (a.name_start & (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT))
                    == (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)
                {
                    let off = (a.name_start & !(ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)) as usize;
                    let moved = new_edit.len();
                    new_edit.push_str(&old_edit[off..off + a.name_len()]);
                    a.name_start = (moved as u32) | ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT;
                }
                if (a.val_len & VAL_OWNED_BIT) != 0 && (a.val_start & VAL_EDIT_BIT) != 0 {
                    let vlen = (a.val_len & !VAL_OWNED_BIT) as usize;
                    if vlen == 0 {
                        // Empty values never point into the reclaimable tail.
                        a.val_start = VAL_EDIT_BIT;
                    } else {
                        let off = (a.val_start & !VAL_EDIT_BIT) as usize;
                        let moved = new_edit.len();
                        new_edit.push_str(&old_edit[off..off + vlen]);
                        a.val_start = (moved as u32) | VAL_EDIT_BIT;
                    }
                }
            }
        }
        if physical_order.is_some() {
            for n in &mut self.nodes {
                if n.kind == KIND_ELEMENT && n.elem_attr_len() == 0 {
                    n.aux1 = CompactNode::pack_elem_attrs(0, 0);
                }
            }
        }
        self.attrs = new_attrs;
        if let Some(new_edit) = new_edit {
            self.edit_strings = (!new_edit.is_empty()).then(|| Box::new(new_edit));
            self.edit_dead_bytes = 0;
        }
        self.dead_attr_slots = 0;
        // Materialized views own all strings copied from the edit arena.
        true
    }

    /// Set or update an unnamespaced attribute on compact element `id` without
    /// promoting the tree to `Mutable`. Returns `Err(())` if the attribute
    /// requires mutable fallback (namespaced, invalid NCName, `xmlns`,
    /// forbidden XML chars, virtual XPath attrs present, or compact overflow).
    ///
    /// Storage stays proportional to the live attributes under repeated
    /// edits (including across interleaved imports): a replaced value reuses
    /// its own bytes when it is the tail of `edit_strings` or the new value
    /// fits, and storage abandoned by edits is compacted once it dominates and
    /// again before reporting overflow.
    pub(crate) fn set_attribute_compact(
        &mut self,
        id: usize,
        input: &str,
        local_name: &str,
        namespace_uri: Option<&str>,
        prefix: Option<&str>,
        value: &str,
    ) -> Result<Option<String>, ()> {
        self.set_attribute_compact_with_limits(
            id,
            input,
            local_name,
            namespace_uri,
            prefix,
            value,
            OWNED_STR_LIMIT,
            ELEM_ATTR_START_MAX,
        )
    }

    /// `set_attribute_compact` with explicit arena limits (`edit_limit` is
    /// the exclusive `edit_strings` byte limit, `attr_start_limit` the largest
    /// usable `attrs` start index) so overflow handling is unit-testable.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_attribute_compact_with_limits(
        &mut self,
        id: usize,
        input: &str,
        local_name: &str,
        namespace_uri: Option<&str>,
        prefix: Option<&str>,
        value: &str,
        edit_limit: usize,
        attr_start_limit: usize,
    ) -> Result<Option<String>, ()> {
        if namespace_uri.is_some()
            || prefix.is_some()
            || self.tree_node_len as usize != self.nodes.len()
            || id >= self.nodes.len()
            || self.nodes[id].kind != KIND_ELEMENT
        {
            return Err(());
        }
        if local_name.is_empty()
            || local_name.len() > 0xFFF
            || local_name == "xmlns"
            || !crate::writer::is_valid_xml_ncname(local_name)
        {
            return Err(());
        }
        // Keep compact_serializable airtight: reject forbidden XML chars here
        // so they route through the mutable/sanitizing path.
        if !value.is_ascii() {
            if !value.chars().all(crate::writer::is_xml_char) {
                return Err(());
            }
        } else if value
            .as_bytes()
            .iter()
            .any(|&b| b < 0x20 && b != b'\t' && b != b'\n' && b != b'\r')
        {
            return Err(());
        }

        let res = match self.set_attribute_compact_once(
            id,
            input,
            local_name,
            value,
            edit_limit,
            attr_start_limit,
        ) {
            Ok(old) => Ok(old),
            // Out of compact storage: reclaim what earlier edits abandoned and
            // retry once before reporting overflow.
            Err(()) if self.edit_dead_bytes != 0 || self.dead_attr_slots != 0 => {
                if !self.compact_attr_storage_with_limit(attr_start_limit) {
                    return Err(());
                }
                self.set_attribute_compact_once(
                    id,
                    input,
                    local_name,
                    value,
                    edit_limit,
                    attr_start_limit,
                )
            }
            Err(()) => Err(()),
        };
        if res.is_ok() {
            self.collect_attr_storage_if_due(attr_start_limit);
        }
        res
    }

    /// One attempt at `set_attribute_compact` after argument validation.
    /// Returns `Err(())` without modifying the tree when an arena limit would
    /// be exceeded.
    fn set_attribute_compact_once(
        &mut self,
        id: usize,
        input: &str,
        local_name: &str,
        value: &str,
        edit_limit: usize,
        attr_start_limit: usize,
    ) -> Result<Option<String>, ()> {
        let node = self.nodes[id];
        let attr_start = node.elem_attr_start();
        let attr_len = node.elem_attr_len();

        // Update existing matching unnamespaced attribute in place.
        for pos in attr_start..attr_start + attr_len {
            let a = self.attrs[pos];
            if a.ns_id() == NS_NONE
                && a.colon_off() == ATTR_COLON_NONE
                && a.raw_name_in(input, &self.owned_strings, self.edit_str()) == local_name
            {
                let old = a
                    .value_str(input, &self.owned_strings, self.edit_str())
                    .to_string();
                let old_len = (a.val_len & !VAL_OWNED_BIT) as usize;
                let exclusive = (a.val_len & VAL_OWNED_BIT) != 0
                    && (a.val_start & VAL_EDIT_BIT) != 0
                    && old_len != 0;
                let old_start = (a.val_start & !VAL_EDIT_BIT) as usize;
                let edit_len = self.edit_str().len();
                if value.is_empty() {
                    // An empty value must not point at the arena tail: a
                    // later truncation would leave its offset out of bounds.
                    if exclusive {
                        if old_start + old_len == edit_len {
                            self.edit_strings_mut().truncate(old_start);
                            self.trim_edit_capacity();
                        } else {
                            self.edit_dead_bytes =
                                self.edit_dead_bytes.saturating_add(old_len as u32);
                        }
                    }
                    self.attrs[pos].val_start = VAL_EDIT_BIT;
                } else if exclusive && old_start + old_len == edit_len {
                    // The old value is the buffer tail: replace it in place.
                    if old_start
                        .checked_add(value.len())
                        .is_none_or(|e| e >= edit_limit)
                    {
                        return Err(());
                    }
                    let edit = self.edit_strings_mut();
                    edit.truncate(old_start);
                    edit.push_str(value);
                    self.trim_edit_capacity();
                } else if exclusive && value.len() <= old_len {
                    // The new value fits in the old value's own bytes.
                    // SAFETY: `old_start..old_start + old_len` holds one whole
                    // `str` (so both ends are char boundaries); it is replaced
                    // by the complete UTF-8 of `value` followed by ASCII
                    // padding, which keeps `edit_strings` valid UTF-8.
                    unsafe {
                        let bytes = self.edit_strings_mut().as_bytes_mut();
                        bytes[old_start..old_start + value.len()].copy_from_slice(value.as_bytes());
                        bytes[old_start + value.len()..old_start + old_len].fill(b' ');
                    }
                    self.edit_dead_bytes = self
                        .edit_dead_bytes
                        .saturating_add((old_len - value.len()) as u32);
                    self.attrs[pos].val_len = (value.len() as u32) | VAL_OWNED_BIT;
                    self.invalidate_attribute_view(id);
                    return Ok(Some(old));
                } else {
                    if edit_len
                        .checked_add(value.len())
                        .is_none_or(|e| e >= edit_limit)
                    {
                        return Err(());
                    }
                    self.edit_strings_mut().push_str(value);
                    if exclusive {
                        self.edit_dead_bytes = self.edit_dead_bytes.saturating_add(old_len as u32);
                    }
                    self.attrs[pos].val_start = (edit_len as u32) | VAL_EDIT_BIT;
                }
                self.attrs[pos].val_len = (value.len() as u32) | VAL_OWNED_BIT;
                self.invalidate_attribute_view(id);
                return Ok(Some(old));
            }
        }

        // Append a brand-new attribute to `id`.
        let new_len = attr_len + 1;
        if new_len > ELEM_ATTR_LEN_MAX {
            return Err(());
        }
        let needed_str = local_name.len().checked_add(value.len()).ok_or(())?;
        if self
            .edit_str()
            .len()
            .checked_add(needed_str)
            .is_none_or(|e| e >= edit_limit)
        {
            return Err(());
        }
        let at_tail = attr_len > 0 && attr_start + attr_len == self.attrs.len();
        let new_start = if at_tail {
            attr_start
        } else {
            self.attrs.len()
        };
        if new_start > attr_start_limit {
            return Err(());
        }

        let edit = self.edit_strings_mut();
        let noff = edit.len() as u32;
        edit.push_str(local_name);
        // An empty value is stored at offset 0, never at the arena tail.
        let voff = if value.is_empty() {
            0
        } else {
            edit.len() as u32
        };
        edit.push_str(value);

        if !at_tail && attr_len > 0 {
            self.attrs.reserve(new_len);
            for i in 0..attr_len {
                let existing = self.attrs[attr_start + i];
                self.attrs.push(existing);
            }
            self.dead_attr_slots = self.dead_attr_slots.saturating_add(attr_len as u32);
        }
        self.attrs.push(CompactAttr::new(
            noff | ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT,
            local_name.len(),
            ATTR_COLON_NONE,
            voff | VAL_EDIT_BIT,
            (value.len() as u32) | VAL_OWNED_BIT,
            NS_NONE,
        ));
        self.nodes[id].aux1 = CompactNode::pack_elem_attrs(new_start, new_len);
        self.invalidate_attribute_view(id);
        Ok(None)
    }

    /// Remove an attribute from compact element `id` without promoting to
    /// `Mutable`. Returns `Err(())` only if virtual XPath attrs are present or
    /// `id` is not an element.
    pub(crate) fn remove_attribute_compact(
        &mut self,
        id: usize,
        input: &str,
        local_name: &str,
        namespace_uri: Option<&str>,
    ) -> Result<Option<String>, ()> {
        if self.tree_node_len as usize != self.nodes.len()
            || id >= self.nodes.len()
            || self.nodes[id].kind != KIND_ELEMENT
        {
            return Err(());
        }
        let node = self.nodes[id];
        let attr_start = node.elem_attr_start();
        let attr_len = node.elem_attr_len();
        let mut found_pos = None;
        for pos in attr_start..attr_start + attr_len {
            let a = self.attrs[pos];
            let a_ns = a.ns_id();
            let ns_matches = match namespace_uri {
                None => a_ns == NS_NONE,
                Some(want) => a_ns != NS_NONE && self.namespaces[a_ns as usize].as_ref() == want,
            };
            if ns_matches
                && a.local_name_in(input, &self.owned_strings, self.edit_str()) == local_name
            {
                found_pos = Some(pos);
                break;
            }
        }
        let Some(pos) = found_pos else {
            return Ok(None);
        };
        let removed = self.attrs[pos];
        let old = removed
            .value_str(input, &self.owned_strings, self.edit_str())
            .to_string();

        // Give back the removed attribute's own bytes in `edit_strings`:
        // truncate them when they are at the tail (value, then the name
        // `set_attribute_compact` wrote just before it), else count them as
        // reclaimable by `compact_attr_storage`.
        let vlen = (removed.val_len & !VAL_OWNED_BIT) as usize;
        if (removed.val_len & VAL_OWNED_BIT) != 0
            && (removed.val_start & VAL_EDIT_BIT) != 0
            && vlen != 0
        {
            let vstart = (removed.val_start & !VAL_EDIT_BIT) as usize;
            if vstart + vlen == self.edit_str().len() {
                self.edit_strings_mut().truncate(vstart);
            } else {
                self.edit_dead_bytes = self.edit_dead_bytes.saturating_add(vlen as u32);
            }
        }
        if (removed.name_start & (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT))
            == (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)
        {
            let nstart =
                (removed.name_start & !(ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)) as usize;
            if nstart + removed.name_len() == self.edit_str().len() {
                self.edit_strings_mut().truncate(nstart);
            } else {
                self.edit_dead_bytes = self
                    .edit_dead_bytes
                    .saturating_add(removed.name_len() as u32);
            }
        }
        self.trim_edit_capacity();

        let end = attr_start + attr_len;
        for i in pos..end - 1 {
            self.attrs[i] = self.attrs[i + 1];
        }
        let new_len = attr_len - 1;
        if end == self.attrs.len() {
            // Reclaim the freed tail slot so repeated set/remove cycles on the
            // tail element stay constant-size (`elem_attrs` short-circuits
            // `len == 0` so empty attribute ranges never index the old tail).
            self.attrs.pop();
        } else {
            self.dead_attr_slots = self.dead_attr_slots.saturating_add(1);
        }
        let new_start = if new_len == 0 { 0 } else { attr_start };
        self.nodes[id].aux1 = CompactNode::pack_elem_attrs(new_start, new_len);
        self.invalidate_attribute_view(id);
        self.collect_attr_storage_if_due(ELEM_ATTR_START_MAX);
        Ok(Some(old))
    }

    /// Create a compact tree containing a single root element attached to the
    /// document node (node 1), with all strings stored in `owned_strings`.
    pub(crate) fn new_single_element(
        local_name: &str,
        namespace_uri: Option<&str>,
        prefix: Option<&str>,
        ns_decls: &[(&str, &str)],
    ) -> Option<CompactTree<'static>> {
        let mut tree = CompactTree::with_capacity(4, 0);
        tree.has_source_ranges = false;
        tree.namespace_aware = true;
        tree.preorder_contiguous = true;

        let name_start = tree.owned_strings.len();
        let (colon_off, name_len) = match prefix {
            Some(p) if !p.is_empty() => {
                if p.len() >= COLON_NONE as usize {
                    return None;
                }
                tree.owned_strings.push_str(p);
                tree.owned_strings.push(':');
                tree.owned_strings.push_str(local_name);
                (p.len() as u16, p.len() + 1 + local_name.len())
            }
            _ => {
                tree.owned_strings.push_str(local_name);
                (COLON_NONE, local_name.len())
            }
        };
        if name_len > u16::MAX as usize {
            return None;
        }
        let ns_id = match namespace_uri {
            Some(uri) if !uri.is_empty() => tree.intern_namespace(Cow::Owned(uri.to_string()))?,
            _ => NS_NONE,
        };

        let mut flags = FLAG_NAME_OWNED;
        if !ns_decls.is_empty() {
            let decl_start = tree.ns_decls.len() as u32;
            for &(pfx, uri) in ns_decls {
                let (pstart, plen) = if pfx.is_empty() {
                    (0u32, 0u32)
                } else {
                    let s = tree.owned_strings.len();
                    tree.owned_strings.push_str(pfx);
                    ((s as u32) | NS_PREFIX_OWNED_BIT, pfx.len() as u32)
                };
                let dns_id = if uri.is_empty() {
                    NS_NONE
                } else {
                    tree.intern_namespace(Cow::Owned(uri.to_string()))?
                };
                tree.ns_decls.push(CompactNsDecl {
                    prefix_start: pstart,
                    prefix_len: plen,
                    ns_id: dns_id,
                    _pad: 0,
                });
            }
            flags |= FLAG_HAS_NS_DECLS;
            tree.ns_decl_ranges.push(NsDeclRange {
                node_id: 1,
                start: decl_start,
                len: ns_decls.len() as u32,
            });
        }

        let node = CompactNode {
            kind: KIND_ELEMENT,
            flags,
            ns_id,
            parent: 0,
            first_child: IDX_NONE,
            last_child: IDX_NONE,
            next_sibling: IDX_NONE,
            prev_sibling: IDX_NONE,
            byte_pos: name_start as u32,
            byte_end_pos: 0,
            aux1: 0,
            aux2: CompactNode::pack_elem_name(name_len as u16, colon_off),
        };
        tree.push_child(0, node);
        tree.tree_node_len = tree.nodes.len() as u32;
        tree.compact_serializable = !tree.subtree_needs_ns_repair(1, None, "");
        Some(tree)
    }

    /// Returns `true` if any element, attribute, or namespace declaration in the
    /// subtree rooted at `root_idx` requires namespace repair or sanitization
    /// (unbound/conflicting prefix, unprefixed element whose namespace URI does
    /// not match the in-scope default namespace, prefixless namespaced attribute,
    /// ordinary `xmlns` attribute, invalid/reserved namespace binding, duplicate
    /// declaration prefix on an element, or invalid NCName).
    pub(crate) fn subtree_needs_ns_repair(
        &self,
        root_idx: usize,
        parent_idx: Option<usize>,
        dst_input: &str,
    ) -> bool {
        if root_idx >= self.nodes.len() || self.nodes[root_idx].kind != KIND_ELEMENT {
            return false;
        }
        let owned = self.owned_strings.as_str();
        let mut scope_map: crate::fasthash::FastHashMap<&str, u16> =
            crate::fasthash::FastHashMap::default();
        let mut scope_undo: Vec<(&str, Option<u16>)> = Vec::new();
        let mut elem_seen_pfx: std::collections::HashSet<&str> = std::collections::HashSet::new();

        // Populate destination ancestor scope outermost-first so innermost
        // bindings overwrite outer ones in `scope_map`.
        if let Some(pid) = parent_idx {
            let mut ancestors = Vec::new();
            let mut cur = pid;
            while cur < self.nodes.len() && self.nodes[cur].kind == KIND_ELEMENT {
                ancestors.push(cur);
                let p = self.nodes[cur].parent;
                if p == IDX_NONE {
                    break;
                }
                cur = p as usize;
            }
            for &anc in ancestors.iter().rev() {
                for &d in self.elem_ns_decls(anc as u32, self.nodes[anc]) {
                    scope_map.insert(d.prefix_in(dst_input, owned), d.ns_id);
                }
            }
        }

        #[inline]
        fn resolve(scope_map: &crate::fasthash::FastHashMap<&str, u16>, pfx: &str) -> u16 {
            scope_map.get(pfx).copied().unwrap_or(NS_NONE)
        }

        enum Step {
            Enter(usize),
            Exit(usize),
        }

        // Cache XML-char validity per interned namespace ID so repeated
        // elements/attributes sharing a large namespace URI scan it at most once:
        // 0 = unchecked, 1 = valid, 2 = invalid.
        let mut ns_char_valid = vec![0u8; self.namespaces.len()];
        let mut is_ns_chars_valid = |ns_id: u16| -> bool {
            if ns_id == NS_NONE {
                return true;
            }
            let idx = ns_id as usize;
            match ns_char_valid[idx] {
                1 => true,
                2 => false,
                _ => {
                    let ok = self.namespaces[idx].chars().all(crate::writer::is_xml_char);
                    ns_char_valid[idx] = if ok { 1 } else { 2 };
                    ok
                }
            }
        };

        let mut stack: Vec<Step> = Vec::with_capacity(16);
        stack.push(Step::Enter(root_idx));

        while let Some(step) = stack.pop() {
            match step {
                Step::Exit(mark) => {
                    while scope_undo.len() > mark {
                        let (pfx, prev) = scope_undo.pop().unwrap();
                        if let Some(ns) = prev {
                            scope_map.insert(pfx, ns);
                        } else {
                            scope_map.remove(pfx);
                        }
                    }
                }
                Step::Enter(nid) => {
                    let n = self.nodes[nid];
                    if n.kind != KIND_ELEMENT {
                        continue;
                    }
                    let mark = scope_undo.len();

                    if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
                        let decls = self.elem_ns_decls(nid as u32, n);
                        let use_set = decls.len() > 8;
                        if use_set {
                            elem_seen_pfx.clear();
                            elem_seen_pfx.reserve(decls.len());
                        }
                        for &d in decls {
                            let pfx = d.prefix_in(dst_input, owned);
                            let uri = if d.ns_id == NS_NONE {
                                ""
                            } else {
                                self.namespaces[d.ns_id as usize].as_ref()
                            };
                            if pfx == "xmlns"
                                || (pfx == "xml" && uri != XML_NAMESPACE)
                                || (uri == XML_NAMESPACE && pfx != "xml")
                                || uri == XMLNS_NAMESPACE
                                || !is_ns_chars_valid(d.ns_id)
                            {
                                return true;
                            }
                            if !pfx.is_empty()
                                && (uri.is_empty() || !crate::writer::is_valid_xml_ncname(pfx))
                            {
                                return true;
                            }
                            let dup = if use_set {
                                !elem_seen_pfx.insert(pfx)
                            } else {
                                scope_undo[mark..].iter().any(|&(p, _)| p == pfx)
                            };
                            if dup {
                                return true;
                            }
                            let prev = scope_map.insert(pfx, d.ns_id);
                            scope_undo.push((pfx, prev));
                        }
                    }

                    // Validate element QName against current scope.
                    if !is_ns_chars_valid(n.ns_id) {
                        return true;
                    }
                    let raw = self.elem_raw_name(n, dst_input);
                    let colon = n.elem_colon_off();
                    if colon == COLON_NONE {
                        if !crate::writer::is_valid_xml_ncname(raw) {
                            return true;
                        }
                        if n.ns_id != resolve(&scope_map, "") {
                            return true;
                        }
                    } else {
                        let pfx = &raw[..colon as usize];
                        let local = &raw[colon as usize + 1..];
                        if !crate::writer::is_valid_xml_ncname(pfx)
                            || !crate::writer::is_valid_xml_ncname(local)
                        {
                            return true;
                        }
                        if pfx == "xml" {
                            if n.ns_id == NS_NONE
                                || self.namespaces[n.ns_id as usize].as_ref() != XML_NAMESPACE
                            {
                                return true;
                            }
                        } else if pfx == "xmlns"
                            || n.ns_id == NS_NONE
                            || resolve(&scope_map, pfx) != n.ns_id
                        {
                            return true;
                        }
                    }

                    // Validate attribute QNames against current scope.
                    for &a in self.elem_attrs(n) {
                        let a_ns = a.ns_id();
                        let a_raw = a.raw_name_in(dst_input, owned, self.edit_str());
                        let a_colon = a.colon_off();
                        if a_ns == NS_NONE {
                            if a_colon == ATTR_COLON_NONE {
                                if a_raw == "xmlns" || !crate::writer::is_valid_xml_ncname(a_raw) {
                                    return true;
                                }
                            } else {
                                let a_pfx = &a_raw[..a_colon as usize];
                                let a_local = &a_raw[a_colon as usize + 1..];
                                if a_pfx == "xml"
                                    || a_pfx == "xmlns"
                                    || !crate::writer::is_valid_xml_ncname(a_pfx)
                                    || !crate::writer::is_valid_xml_ncname(a_local)
                                {
                                    return true;
                                }
                            }
                        } else {
                            if !is_ns_chars_valid(a_ns) {
                                return true;
                            }
                            let a_uri = self.namespaces[a_ns as usize].as_ref();
                            if a_uri == XML_NAMESPACE {
                                if a_colon == ATTR_COLON_NONE
                                    || &a_raw[..a_colon as usize] != "xml"
                                    || !crate::writer::is_valid_xml_ncname(
                                        &a_raw[a_colon as usize + 1..],
                                    )
                                {
                                    return true;
                                }
                            } else if a_uri == XMLNS_NAMESPACE || a_colon == ATTR_COLON_NONE {
                                return true;
                            } else {
                                let a_pfx = &a_raw[..a_colon as usize];
                                let a_local = &a_raw[a_colon as usize + 1..];
                                if a_pfx == "xml"
                                    || a_pfx == "xmlns"
                                    || !crate::writer::is_valid_xml_ncname(a_pfx)
                                    || !crate::writer::is_valid_xml_ncname(a_local)
                                    || resolve(&scope_map, a_pfx) != a_ns
                                {
                                    return true;
                                }
                            }
                        }
                    }

                    stack.push(Step::Exit(mark));
                    let mut cid = n.first_child;
                    while cid != IDX_NONE {
                        let cn = self.nodes[cid as usize];
                        if cn.kind == KIND_ELEMENT {
                            stack.push(Step::Enter(cid as usize));
                        }
                        cid = cn.next_sibling;
                    }
                }
            }
        }

        false
    }

    /// Import a contiguous compact subtree `src_id..end` from `src` into `self`,
    /// optionally appending `extra_root_ns` declarations onto the imported root
    /// Import a subtree from another `CompactTree` into `self` without
    /// promoting either tree to `Mutable`, linking the imported root as the
    /// last child (`prepend == false`) or first child (`prepend == true`) of
    /// `link_parent`.
    /// Returns the new root's `NodeId` index in `self`, or `None` if compact
    /// import is not applicable (overflow, non-contiguous, virtual attrs present).
    pub(crate) fn import_subtree_from(
        &mut self,
        src: &CompactTree<'_>,
        src_input: &str,
        src_id: usize,
        extra_root_ns: &[(&str, &str)],
        append_to: Option<usize>,
        dst_input: &str,
    ) -> Option<usize> {
        self.import_subtree_from_mode(
            src,
            src_input,
            src_id,
            extra_root_ns,
            append_to,
            false,
            dst_input,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn import_subtree_from_mode(
        &mut self,
        src: &CompactTree<'_>,
        src_input: &str,
        src_id: usize,
        extra_root_ns: &[(&str, &str)],
        link_parent: Option<usize>,
        prepend: bool,
        dst_input: &str,
    ) -> Option<usize> {
        self.import_subtree_from_mode_cached(
            src,
            src_input,
            src_id,
            extra_root_ns,
            link_parent,
            prepend,
            dst_input,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn import_subtree_from_mode_cached(
        &mut self,
        src: &CompactTree<'_>,
        src_input: &str,
        src_id: usize,
        extra_root_ns: &[(&str, &str)],
        link_parent: Option<usize>,
        prepend: bool,
        dst_input: &str,
        ns_cache: Option<&mut NsInternCache>,
        trusted_inherited_clone: bool,
    ) -> Option<usize> {
        // Virtual XPath attribute nodes sit at the tail of `self.nodes`.
        if self.tree_node_len as usize != self.nodes.len() {
            return None;
        }
        let end = src.subtree_end(src_id)?;
        let count = end - src_id;
        if count == 0 {
            return None;
        }
        let src_root = src.nodes[src_id];
        if src_root.kind == KIND_DOCUMENT || src_root.kind == KIND_ATTRIBUTE {
            return None;
        }
        let dst_base = self.nodes.len();
        if dst_base.checked_add(count)? >= IDX_NONE as usize {
            return None;
        }
        if let Some(pid) = link_parent {
            if pid >= dst_base || !matches!(self.nodes[pid].kind, KIND_DOCUMENT | KIND_ELEMENT) {
                return None;
            }
        }

        // Count attributes and accumulate misc-kind bitmask from copied nodes only.
        // O(1) when importing an entire standalone compact document root (`1..nodes.len()`).
        let mut last_attr_len = 0usize;
        let (total_attrs, copied_misc_kinds) = if src_id == 1
            && end == src.nodes.len()
            && src.tree_node_len as usize == src.nodes.len()
        {
            (
                src.attrs.len() - src.dead_attr_slots as usize,
                src.present_misc_kinds,
            )
        } else {
            let mut ta = 0usize;
            let mut cm: u8 = 0;
            for sn in &src.nodes[src_id..end] {
                match sn.kind {
                    KIND_ELEMENT => {
                        let len = sn.elem_attr_len();
                        ta += len;
                        if len != 0 {
                            last_attr_len = len;
                        }
                    }
                    KIND_COMMENT => cm |= 1,
                    KIND_CDATA => cm |= 2,
                    KIND_PI => cm |= 4,
                    _ => {}
                }
            }
            (ta, cm)
        };
        if total_attrs != 0 && last_attr_len == 0 {
            // Whole-document path: the last non-empty range is usually near the end.
            last_attr_len = src.nodes[src_id..end]
                .iter()
                .rev()
                .filter(|sn| sn.kind == KIND_ELEMENT)
                .map(|sn| sn.elem_attr_len())
                .find(|&len| len != 0)
                .unwrap_or(1);
        }
        self.ensure_import_attr_capacity(total_attrs, last_attr_len, ELEM_ATTR_START_MAX)?;
        self.nodes.reserve(count);
        self.attrs.reserve(total_attrs);
        let saved_nodes = self.nodes.len();
        let saved_attrs = self.attrs.len();
        let saved_ns_decls = self.ns_decls.len();
        let saved_ns_ranges = self.ns_decl_ranges.len();
        let saved_owned = self.owned_strings.len();
        let saved_pi = self.pi_data.len();
        let saved_namespaces = self.namespaces.len();
        let res = self.import_subtree_from_inner(
            src,
            src_input,
            src_id..end,
            copied_misc_kinds,
            extra_root_ns,
            link_parent,
            prepend,
            dst_input,
            ns_cache,
            trusted_inherited_clone,
        );
        if res.is_none() {
            self.nodes.truncate(saved_nodes);
            self.attrs.truncate(saved_attrs);
            self.ns_decls.truncate(saved_ns_decls);
            self.ns_decl_ranges.truncate(saved_ns_ranges);
            self.owned_strings.truncate(saved_owned);
            self.pi_data.truncate(saved_pi);
            if self.namespaces.len() != saved_namespaces {
                self.namespaces.truncate(saved_namespaces);
                self.ns_cache_token = 0;
            }
        }
        res
    }

    /// Repack scattered attribute ranges only when their abandoned slots
    /// would prevent an otherwise representable import.
    ///
    /// `limit` bounds where a range may *start*. The import appends
    /// `incoming` slots and its last non-empty range holds `last_len` of
    /// them, so the highest start it packs is `incoming - last_len` past the
    /// current end. An import without attributes packs no start at all.
    fn ensure_import_attr_capacity(
        &mut self,
        incoming: usize,
        last_len: usize,
        limit: usize,
    ) -> Option<()> {
        if incoming == 0 {
            return Some(());
        }
        let available_start = limit.checked_sub(incoming - last_len.min(incoming))?;
        if self.attrs.len() <= available_start {
            return Some(());
        }
        let live = self.attrs.len() - self.dead_attr_slots as usize;
        (live <= available_start && self.repack_attrs(limit, false)).then_some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn import_subtree_from_inner(
        &mut self,
        src: &CompactTree<'_>,
        src_input: &str,
        subtree: std::ops::Range<usize>,
        copied_misc_kinds: u8,
        extra_root_ns: &[(&str, &str)],
        append_to: Option<usize>,
        prepend: bool,
        dst_input: &str,
        mut ns_cache: Option<&mut NsInternCache>,
        trusted_inherited_clone: bool,
    ) -> Option<usize> {
        let src_id = subtree.start;
        let end = subtree.end;
        let src_root = src.nodes[src_id];
        let dst_base = self.nodes.len();

        // A small subtree can use just one URI out of thousands in the
        // source. Cache only IDs encountered during the copy, keeping the
        // common low IDs on the stack. NS_NONE is never an interned ID.
        let mut low = [NS_NONE; 32];
        let mut high = crate::fasthash::FastHashMap::default();
        let mut remap_ns = |dst: &mut Self, id: u16, cache: &mut Option<&mut NsInternCache>| {
            if id == NS_NONE {
                return Some(NS_NONE);
            }
            let slot = if let Some(slot) = low.get_mut(id as usize) {
                slot
            } else {
                high.entry(id).or_insert(NS_NONE)
            };
            if *slot == NS_NONE {
                *slot = dst.intern_namespace_str_cached(&src.namespaces[id as usize], cache)?;
            }
            Some(*slot)
        };

        // Determine if we can bulk-copy a single contiguous string slice.
        // Fast path 1: `src` is a parsed tree with valid source ranges covering the subtree.
        // Fast path 2: `src` is an already-owned standalone clone (`src_id == 1 && end == tree_node_len`).
        enum BulkMode {
            SourceRange {
                src_byte_base: usize,
                src_byte_end: usize,
                dst_str_base: usize,
            },
            WholeOwned {
                dst_str_base: usize,
            },
            PerString,
        }

        let bulk_mode = if src.has_source_ranges
            && src_root.kind == KIND_ELEMENT
            && (src_root.flags & FLAG_NAME_OWNED) == 0
            && (src_root.byte_end_pos as usize) >= (src_root.byte_pos as usize)
            && (src_root.byte_end_pos as usize) <= src_input.len()
        {
            let sbase = src_root.byte_pos as usize;
            let send = src_root.byte_end_pos as usize;
            let needed = send - sbase;
            if self.owned_strings.len().checked_add(needed)? >= OWNED_STR_LIMIT {
                return None;
            }
            let dst_str_base = self.owned_strings.len();
            self.owned_strings.push_str(&src_input[sbase..send]);
            BulkMode::SourceRange {
                src_byte_base: sbase,
                src_byte_end: send,
                dst_str_base,
            }
        } else if !src.has_source_ranges && src_id == 1 && end == src.tree_node_len as usize {
            let needed = src.owned_strings.len();
            if self.owned_strings.len().checked_add(needed)? >= OWNED_STR_LIMIT {
                return None;
            }
            let dst_str_base = self.owned_strings.len();
            self.owned_strings.push_str(&src.owned_strings);
            BulkMode::WholeOwned { dst_str_base }
        } else {
            BulkMode::PerString
        };

        let idx_delta = (dst_base as u32).wrapping_sub(src_id as u32);
        let idx_rebase = |v: u32| -> u32 {
            if v == IDX_NONE {
                IDX_NONE
            } else {
                v.wrapping_add(idx_delta)
            }
        };

        // Pre-locate `src.ns_decl_ranges` for this subtree (sorted by node_id).
        let mut ns_range_pos = src
            .ns_decl_ranges
            .partition_point(|r| (r.node_id as usize) < src_id);

        // Helper to push an individual string into `self.owned_strings`.
        let push_owned = |buf: &mut String, s: &str| -> Option<u32> {
            let start = buf.len();
            if start.checked_add(s.len())? >= OWNED_STR_LIMIT {
                return None;
            }
            buf.push_str(s);
            Some(start as u32)
        };

        // A processing instruction can mix a borrowed target with normalized
        // owned data. Rebase each part already included in the bulk copy, so
        // the import hint also covers large PIs and repeated owned clones.
        let copy_pi_part =
            |dst: &mut String, text: &str, owned: bool, offset: usize| match bulk_mode {
                BulkMode::WholeOwned { dst_str_base } if owned => {
                    Some((dst_str_base + offset) as u32)
                }
                BulkMode::SourceRange {
                    src_byte_base,
                    src_byte_end,
                    dst_str_base,
                } if !owned && offset >= src_byte_base && offset + text.len() <= src_byte_end => {
                    Some((dst_str_base + (offset - src_byte_base)) as u32)
                }
                _ => push_owned(dst, text),
            };
        let copy_pi = |dst: &mut Self, sn: CompactNode| -> Option<(u32, u8, u32)> {
            let owned = sn.flags & FLAG_NAME_OWNED != 0;
            let target_start = sn.byte_pos as usize + if owned { 0 } else { 2 };
            let target = copy_pi_part(
                &mut dst.owned_strings,
                src.pi_target_str(sn, src_input),
                owned,
                target_start,
            )?;
            let Some(data) = src.pi_data_str(sn, src_input) else {
                return Some((target, FLAG_NAME_OWNED, 0));
            };
            let (start, len) = src.pi_data[sn.aux1 as usize];
            let offset = copy_pi_part(
                &mut dst.owned_strings,
                data,
                start & PI_DATA_OWNED_BIT != 0,
                (start & !PI_DATA_OWNED_BIT) as usize,
            )?;
            let idx = dst.pi_data.len() as u32;
            dst.pi_data.push((offset | PI_DATA_OWNED_BIT, len));
            Some((target, FLAG_NAME_OWNED | FLAG_PI_HAS_DATA, idx))
        };

        // Fast specialized path 1: `BulkMode::WholeOwned` (e.g. `agg.append(deepcopy(e))`),
        // offsets into the bulk-copied arena can be rebased directly. Strings
        // from the input or edit arena are copied individually.
        if let BulkMode::WholeOwned { dst_str_base } = bulk_mode {
            let str_delta = dst_str_base as u32;
            for i in src_id..end {
                let sn = src.nodes[i];
                let new_nid = (i as u32).wrapping_add(idx_delta);
                let (parent, next_sib, prev_sib) = if i == src_id {
                    (IDX_NONE, IDX_NONE, IDX_NONE)
                } else {
                    (
                        idx_rebase(sn.parent),
                        idx_rebase(sn.next_sibling),
                        idx_rebase(sn.prev_sibling),
                    )
                };
                let first_child = idx_rebase(sn.first_child);
                let last_child = idx_rebase(sn.last_child);
                match sn.kind {
                    KIND_ELEMENT => {
                        let name_off = if (sn.flags & FLAG_NAME_OWNED) != 0 {
                            sn.byte_pos.wrapping_add(str_delta)
                        } else {
                            push_owned(&mut self.owned_strings, src.elem_raw_name(sn, src_input))?
                        };
                        let dst_attr_start = self.attrs.len();
                        let src_attrs = src.elem_attrs(sn);
                        for &sa in src_attrs {
                            let a_name_start = if (sa.name_start
                                & (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT))
                                == ATTR_NAME_OWNED_BIT
                            {
                                ((sa.name_start & !ATTR_NAME_OWNED_BIT).wrapping_add(str_delta))
                                    | ATTR_NAME_OWNED_BIT
                            } else {
                                push_owned(
                                    &mut self.owned_strings,
                                    sa.raw_name_in(src_input, &src.owned_strings, src.edit_str()),
                                )? | ATTR_NAME_OWNED_BIT
                            };
                            let (a_val_start, a_val_len) = if (sa.val_len & VAL_OWNED_BIT) != 0
                                && (sa.val_start & VAL_EDIT_BIT) == 0
                            {
                                (sa.val_start.wrapping_add(str_delta), sa.val_len)
                            } else {
                                let v = sa.value_str(src_input, &src.owned_strings, src.edit_str());
                                (
                                    push_owned(&mut self.owned_strings, v)?,
                                    (v.len() as u32) | VAL_OWNED_BIT,
                                )
                            };
                            let ns = sa.ns_id();
                            let meta = if ns == NS_NONE {
                                sa.meta
                            } else {
                                (sa.meta & 0x000F_FFFF)
                                    | ((remap_ns(self, ns, &mut ns_cache)? as u32) << 20)
                            };
                            self.attrs.push(CompactAttr {
                                name_start: a_name_start,
                                val_start: a_val_start,
                                val_len: a_val_len,
                                meta,
                            });
                        }
                        let mut flags = FLAG_NAME_OWNED | (sn.flags & FLAG_HAS_CONTENT_CHILD);
                        let add_extra = i == src_id && !extra_root_ns.is_empty();
                        if (sn.flags & FLAG_HAS_NS_DECLS) != 0 || add_extra {
                            let dstart = self.ns_decls.len() as u32;
                            if (sn.flags & FLAG_HAS_NS_DECLS) != 0 {
                                while ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) < i
                                {
                                    ns_range_pos += 1;
                                }
                                if ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) == i
                                {
                                    let r = src.ns_decl_ranges[ns_range_pos];
                                    ns_range_pos += 1;
                                    for &d in &src.ns_decls
                                        [r.start as usize..r.start as usize + r.len as usize]
                                    {
                                        let pstart = if d.prefix_len == 0 {
                                            0
                                        } else if (d.prefix_start & NS_PREFIX_OWNED_BIT) != 0 {
                                            ((d.prefix_start & !NS_PREFIX_OWNED_BIT)
                                                .wrapping_add(str_delta))
                                                | NS_PREFIX_OWNED_BIT
                                        } else {
                                            push_owned(
                                                &mut self.owned_strings,
                                                d.prefix_in(src_input, &src.owned_strings),
                                            )? | NS_PREFIX_OWNED_BIT
                                        };
                                        let mapped_ns = remap_ns(self, d.ns_id, &mut ns_cache)?;
                                        self.ns_decls.push(CompactNsDecl {
                                            prefix_start: pstart,
                                            prefix_len: d.prefix_len,
                                            ns_id: mapped_ns,
                                            _pad: 0,
                                        });
                                    }
                                }
                            }
                            if add_extra {
                                for &(pfx, uri) in extra_root_ns {
                                    let (pstart, plen) = if pfx.is_empty() {
                                        (0u32, 0u32)
                                    } else {
                                        (
                                            push_owned(&mut self.owned_strings, pfx)?
                                                | NS_PREFIX_OWNED_BIT,
                                            pfx.len() as u32,
                                        )
                                    };
                                    let dns = if uri.is_empty() {
                                        NS_NONE
                                    } else {
                                        self.intern_namespace_str_cached(uri, &mut ns_cache)?
                                    };
                                    self.ns_decls.push(CompactNsDecl {
                                        prefix_start: pstart,
                                        prefix_len: plen,
                                        ns_id: dns,
                                        _pad: 0,
                                    });
                                }
                            }
                            let dlen = self.ns_decls.len() as u32 - dstart;
                            if dlen > 0 {
                                flags |= FLAG_HAS_NS_DECLS;
                                self.ns_decl_ranges.push(NsDeclRange {
                                    node_id: new_nid,
                                    start: dstart,
                                    len: dlen,
                                });
                            }
                        }
                        let mapped_ns = remap_ns(self, sn.ns_id, &mut ns_cache)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_ELEMENT,
                            flags,
                            ns_id: mapped_ns,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: name_off,
                            byte_end_pos: 0,
                            aux1: CompactNode::pack_import_attrs(dst_attr_start, src_attrs.len()),
                            aux2: sn.aux2,
                        });
                    }
                    KIND_TEXT | KIND_CDATA | KIND_COMMENT => {
                        let (toff, tlen) = if (sn.flags & FLAG_OWNED_STR) != 0 {
                            (sn.aux1.wrapping_add(str_delta), sn.aux2)
                        } else {
                            let s = src.text_str(sn, src_input);
                            (push_owned(&mut self.owned_strings, s)?, s.len() as u32)
                        };
                        self.nodes.push(CompactNode {
                            kind: sn.kind,
                            flags: FLAG_OWNED_STR,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: 0,
                            byte_end_pos: 0,
                            aux1: toff,
                            aux2: tlen,
                        });
                    }
                    KIND_PI => {
                        let (toff, flags, aux1) = copy_pi(self, sn)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_PI,
                            flags,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: toff,
                            byte_end_pos: 0,
                            aux1,
                            aux2: sn.aux2,
                        });
                    }
                    _ => return None,
                }
            }
        } else if let BulkMode::SourceRange {
            src_byte_base,
            src_byte_end,
            dst_str_base,
        } = bulk_mode
        {
            // Fast specialized path 2: `BulkMode::SourceRange` (handles BOTH
            // in-range slices via `str_delta` addition AND rare entity-expanded
            // `FLAG_OWNED_STR`/`VAL_OWNED_BIT` strings inline without ever bailing out!).
            let str_delta = (dst_str_base as u32).wrapping_sub(src_byte_base as u32);
            for i in src_id..end {
                let sn = src.nodes[i];
                let new_nid = (i as u32).wrapping_add(idx_delta);
                let (parent, next_sib, prev_sib) = if i == src_id {
                    (IDX_NONE, IDX_NONE, IDX_NONE)
                } else {
                    (
                        idx_rebase(sn.parent),
                        idx_rebase(sn.next_sibling),
                        idx_rebase(sn.prev_sibling),
                    )
                };
                let first_child = idx_rebase(sn.first_child);
                let last_child = idx_rebase(sn.last_child);
                match sn.kind {
                    KIND_ELEMENT => {
                        let name_s = sn.elem_name_start();
                        let name_off = if (sn.flags & FLAG_NAME_OWNED) == 0
                            && name_s >= src_byte_base
                            && name_s + sn.elem_name_len() <= src_byte_end
                        {
                            (name_s as u32).wrapping_add(str_delta)
                        } else {
                            push_owned(&mut self.owned_strings, src.elem_raw_name(sn, src_input))?
                        };
                        let dst_attr_start = self.attrs.len();
                        let src_attrs = src.elem_attrs(sn);
                        for &sa in src_attrs {
                            let a_name_len = sa.name_len();
                            let a_name_start = if (sa.name_start & ATTR_NAME_OWNED_BIT) == 0
                                && (sa.name_start as usize) >= src_byte_base
                                && (sa.name_start as usize) + a_name_len <= src_byte_end
                            {
                                sa.name_start.wrapping_add(str_delta) | ATTR_NAME_OWNED_BIT
                            } else {
                                push_owned(
                                    &mut self.owned_strings,
                                    sa.raw_name_in(src_input, &src.owned_strings, src.edit_str()),
                                )? | ATTR_NAME_OWNED_BIT
                            };
                            let vlen = (sa.val_len & !VAL_OWNED_BIT) as usize;
                            let a_val_start = if (sa.val_len & VAL_OWNED_BIT) == 0
                                && (sa.val_start as usize) >= src_byte_base
                                && (sa.val_start as usize) + vlen <= src_byte_end
                            {
                                sa.val_start.wrapping_add(str_delta)
                            } else {
                                push_owned(
                                    &mut self.owned_strings,
                                    sa.value_str(src_input, &src.owned_strings, src.edit_str()),
                                )?
                            };
                            let ns = sa.ns_id();
                            let meta = if ns == NS_NONE {
                                sa.meta
                            } else {
                                (sa.meta & 0x000F_FFFF)
                                    | ((remap_ns(self, ns, &mut ns_cache)? as u32) << 20)
                            };
                            self.attrs.push(CompactAttr {
                                name_start: a_name_start,
                                val_start: a_val_start,
                                val_len: (vlen as u32) | VAL_OWNED_BIT,
                                meta,
                            });
                        }
                        let mut flags = FLAG_NAME_OWNED | (sn.flags & FLAG_HAS_CONTENT_CHILD);
                        let add_extra = i == src_id && !extra_root_ns.is_empty();
                        if (sn.flags & FLAG_HAS_NS_DECLS) != 0 || add_extra {
                            let dstart = self.ns_decls.len() as u32;
                            if (sn.flags & FLAG_HAS_NS_DECLS) != 0 {
                                while ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) < i
                                {
                                    ns_range_pos += 1;
                                }
                                if ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) == i
                                {
                                    let r = src.ns_decl_ranges[ns_range_pos];
                                    ns_range_pos += 1;
                                    for &d in &src.ns_decls
                                        [r.start as usize..r.start as usize + r.len as usize]
                                    {
                                        let pstart = if d.prefix_len == 0 {
                                            0
                                        } else if (d.prefix_start & NS_PREFIX_OWNED_BIT) == 0
                                            && (d.prefix_start as usize) >= src_byte_base
                                            && (d.prefix_start as usize) + (d.prefix_len as usize)
                                                <= src_byte_end
                                        {
                                            d.prefix_start.wrapping_add(str_delta)
                                                | NS_PREFIX_OWNED_BIT
                                        } else {
                                            push_owned(
                                                &mut self.owned_strings,
                                                d.prefix_in(src_input, &src.owned_strings),
                                            )? | NS_PREFIX_OWNED_BIT
                                        };
                                        let mapped_ns = remap_ns(self, d.ns_id, &mut ns_cache)?;
                                        self.ns_decls.push(CompactNsDecl {
                                            prefix_start: pstart,
                                            prefix_len: d.prefix_len,
                                            ns_id: mapped_ns,
                                            _pad: 0,
                                        });
                                    }
                                }
                            }
                            if add_extra {
                                for &(pfx, uri) in extra_root_ns {
                                    let (pstart, plen) = if pfx.is_empty() {
                                        (0u32, 0u32)
                                    } else {
                                        (
                                            push_owned(&mut self.owned_strings, pfx)?
                                                | NS_PREFIX_OWNED_BIT,
                                            pfx.len() as u32,
                                        )
                                    };
                                    let dns = if uri.is_empty() {
                                        NS_NONE
                                    } else {
                                        self.intern_namespace_str_cached(uri, &mut ns_cache)?
                                    };
                                    self.ns_decls.push(CompactNsDecl {
                                        prefix_start: pstart,
                                        prefix_len: plen,
                                        ns_id: dns,
                                        _pad: 0,
                                    });
                                }
                            }
                            let dlen = self.ns_decls.len() as u32 - dstart;
                            if dlen > 0 {
                                flags |= FLAG_HAS_NS_DECLS;
                                self.ns_decl_ranges.push(NsDeclRange {
                                    node_id: new_nid,
                                    start: dstart,
                                    len: dlen,
                                });
                            }
                        }
                        let mapped_ns = remap_ns(self, sn.ns_id, &mut ns_cache)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_ELEMENT,
                            flags,
                            ns_id: mapped_ns,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: name_off,
                            byte_end_pos: 0,
                            aux1: CompactNode::pack_import_attrs(dst_attr_start, src_attrs.len()),
                            aux2: sn.aux2,
                        });
                    }
                    KIND_TEXT => {
                        let (toff, tlen) = if (sn.flags & FLAG_OWNED_STR) == 0 {
                            let ts = sn.byte_pos as usize;
                            let te = sn.byte_end_pos as usize;
                            if ts >= src_byte_base && te <= src_byte_end && te >= ts {
                                ((ts as u32).wrapping_add(str_delta), (te - ts) as u32)
                            } else {
                                let s = src.text_str(sn, src_input);
                                (push_owned(&mut self.owned_strings, s)?, s.len() as u32)
                            }
                        } else {
                            let s = src.text_str(sn, src_input);
                            (push_owned(&mut self.owned_strings, s)?, s.len() as u32)
                        };
                        self.nodes.push(CompactNode {
                            kind: KIND_TEXT,
                            flags: FLAG_OWNED_STR,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: 0,
                            byte_end_pos: 0,
                            aux1: toff,
                            aux2: tlen,
                        });
                    }
                    KIND_CDATA | KIND_COMMENT => {
                        let (toff, tlen) = if (sn.flags & FLAG_OWNED_STR) == 0 {
                            let (so, et) = if sn.kind == KIND_CDATA {
                                (9, 3)
                            } else {
                                (4, 3)
                            };
                            let ts = sn.byte_pos as usize + so;
                            let te = (sn.byte_end_pos as usize).saturating_sub(et);
                            if ts >= src_byte_base && te <= src_byte_end && te >= ts {
                                ((ts as u32).wrapping_add(str_delta), (te - ts) as u32)
                            } else {
                                let s = src.text_str(sn, src_input);
                                (push_owned(&mut self.owned_strings, s)?, s.len() as u32)
                            }
                        } else {
                            let s = src.text_str(sn, src_input);
                            (push_owned(&mut self.owned_strings, s)?, s.len() as u32)
                        };
                        self.nodes.push(CompactNode {
                            kind: sn.kind,
                            flags: FLAG_OWNED_STR,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: 0,
                            byte_end_pos: 0,
                            aux1: toff,
                            aux2: tlen,
                        });
                    }
                    KIND_PI => {
                        let (toff, flags, aux1) = copy_pi(self, sn)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_PI,
                            flags,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: toff,
                            byte_end_pos: 0,
                            aux1,
                            aux2: sn.aux2,
                        });
                    }
                    _ => return None,
                }
            }
        } else {
            // Fallback path 3: `BulkMode::PerString`.
            for i in src_id..end {
                let sn = src.nodes[i];
                let new_nid = (i as u32).wrapping_add(idx_delta);
                let (parent, next_sib, prev_sib) = if i == src_id {
                    (IDX_NONE, IDX_NONE, IDX_NONE)
                } else {
                    (
                        idx_rebase(sn.parent),
                        idx_rebase(sn.next_sibling),
                        idx_rebase(sn.prev_sibling),
                    )
                };
                let first_child = idx_rebase(sn.first_child);
                let last_child = idx_rebase(sn.last_child);
                match sn.kind {
                    KIND_ELEMENT => {
                        let name_off =
                            push_owned(&mut self.owned_strings, src.elem_raw_name(sn, src_input))?;
                        let dst_attr_start = self.attrs.len();
                        let src_attrs = src.elem_attrs(sn);
                        for &sa in src_attrs {
                            let a_name_off = push_owned(
                                &mut self.owned_strings,
                                sa.raw_name_in(src_input, &src.owned_strings, src.edit_str()),
                            )?;
                            let v = sa.value_str(src_input, &src.owned_strings, src.edit_str());
                            let a_val_off = push_owned(&mut self.owned_strings, v)?;
                            let mapped_ns = remap_ns(self, sa.ns_id(), &mut ns_cache)?;
                            self.attrs.push(CompactAttr::new(
                                a_name_off | ATTR_NAME_OWNED_BIT,
                                sa.name_len(),
                                sa.colon_off(),
                                a_val_off,
                                (v.len() as u32) | VAL_OWNED_BIT,
                                mapped_ns,
                            ));
                        }
                        let mut flags = FLAG_NAME_OWNED | (sn.flags & FLAG_HAS_CONTENT_CHILD);
                        let add_extra = i == src_id && !extra_root_ns.is_empty();
                        if (sn.flags & FLAG_HAS_NS_DECLS) != 0 || add_extra {
                            let dstart = self.ns_decls.len() as u32;
                            if (sn.flags & FLAG_HAS_NS_DECLS) != 0 {
                                while ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) < i
                                {
                                    ns_range_pos += 1;
                                }
                                if ns_range_pos < src.ns_decl_ranges.len()
                                    && (src.ns_decl_ranges[ns_range_pos].node_id as usize) == i
                                {
                                    let r = src.ns_decl_ranges[ns_range_pos];
                                    ns_range_pos += 1;
                                    for &d in &src.ns_decls
                                        [r.start as usize..r.start as usize + r.len as usize]
                                    {
                                        let pstart = if d.prefix_len == 0 {
                                            0
                                        } else {
                                            push_owned(
                                                &mut self.owned_strings,
                                                d.prefix_in(src_input, &src.owned_strings),
                                            )? | NS_PREFIX_OWNED_BIT
                                        };
                                        let mapped_ns = remap_ns(self, d.ns_id, &mut ns_cache)?;
                                        self.ns_decls.push(CompactNsDecl {
                                            prefix_start: pstart,
                                            prefix_len: d.prefix_len,
                                            ns_id: mapped_ns,
                                            _pad: 0,
                                        });
                                    }
                                }
                            }
                            if add_extra {
                                for &(pfx, uri) in extra_root_ns {
                                    let (pstart, plen) = if pfx.is_empty() {
                                        (0u32, 0u32)
                                    } else {
                                        (
                                            push_owned(&mut self.owned_strings, pfx)?
                                                | NS_PREFIX_OWNED_BIT,
                                            pfx.len() as u32,
                                        )
                                    };
                                    let dns = if uri.is_empty() {
                                        NS_NONE
                                    } else {
                                        self.intern_namespace_str_cached(uri, &mut ns_cache)?
                                    };
                                    self.ns_decls.push(CompactNsDecl {
                                        prefix_start: pstart,
                                        prefix_len: plen,
                                        ns_id: dns,
                                        _pad: 0,
                                    });
                                }
                            }
                            let dlen = self.ns_decls.len() as u32 - dstart;
                            if dlen > 0 {
                                flags |= FLAG_HAS_NS_DECLS;
                                self.ns_decl_ranges.push(NsDeclRange {
                                    node_id: new_nid,
                                    start: dstart,
                                    len: dlen,
                                });
                            }
                        }
                        let mapped_ns = remap_ns(self, sn.ns_id, &mut ns_cache)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_ELEMENT,
                            flags,
                            ns_id: mapped_ns,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: name_off,
                            byte_end_pos: 0,
                            aux1: CompactNode::pack_import_attrs(dst_attr_start, src_attrs.len()),
                            aux2: sn.aux2,
                        });
                    }
                    KIND_TEXT | KIND_CDATA | KIND_COMMENT => {
                        let tstr = src.text_str(sn, src_input);
                        let toff = push_owned(&mut self.owned_strings, tstr)?;
                        self.nodes.push(CompactNode {
                            kind: sn.kind,
                            flags: FLAG_OWNED_STR,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: 0,
                            byte_end_pos: 0,
                            aux1: toff,
                            aux2: tstr.len() as u32,
                        });
                    }
                    KIND_PI => {
                        let (toff, flags, aux1) = copy_pi(self, sn)?;
                        self.nodes.push(CompactNode {
                            kind: KIND_PI,
                            flags,
                            ns_id: NS_NONE,
                            parent,
                            first_child,
                            last_child,
                            next_sibling: next_sib,
                            prev_sibling: prev_sib,
                            byte_pos: toff,
                            byte_end_pos: 0,
                            aux1,
                            aux2: sn.aux2,
                        });
                    }
                    _ => return None,
                }
            }
        }

        // Link under `append_to` if requested (as first child if `prepend`, else last child).
        if let Some(pid) = append_to {
            let new_root = dst_base as u32;
            if prepend {
                let first = self.nodes[pid].first_child;
                if first != IDX_NONE {
                    self.preorder_contiguous = false;
                } else if self.preorder_contiguous {
                    let mut cur = pid as u32;
                    while cur != IDX_NONE {
                        if self.nodes[cur as usize].next_sibling != IDX_NONE {
                            self.preorder_contiguous = false;
                            break;
                        }
                        cur = self.nodes[cur as usize].parent;
                    }
                }
                self.nodes[pid].first_child = new_root;
                if first == IDX_NONE {
                    self.nodes[pid].last_child = new_root;
                } else {
                    self.nodes[first as usize].prev_sibling = new_root;
                    self.nodes[dst_base].next_sibling = first;
                }
                self.nodes[dst_base].parent = pid as u32;
                self.nodes[dst_base].prev_sibling = IDX_NONE;
            } else {
                // Check whether `pid` lies on the rightmost spine (preserves pre-order contiguity).
                if self.preorder_contiguous {
                    let mut cur = pid as u32;
                    while cur != IDX_NONE {
                        if self.nodes[cur as usize].next_sibling != IDX_NONE {
                            self.preorder_contiguous = false;
                            break;
                        }
                        cur = self.nodes[cur as usize].parent;
                    }
                }
                let prev = self.nodes[pid].last_child;
                self.nodes[pid].last_child = new_root;
                if prev == IDX_NONE {
                    self.nodes[pid].first_child = new_root;
                } else {
                    self.nodes[prev as usize].next_sibling = new_root;
                }
                self.nodes[dst_base].parent = pid as u32;
                self.nodes[dst_base].prev_sibling = prev;
            }
            if matches!(src_root.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                self.nodes[pid].flags |= FLAG_HAS_CONTENT_CHILD;
            }
        } else {
            self.preorder_contiguous = dst_base == 1;
        }

        self.present_misc_kinds |= copied_misc_kinds;
        self.tree_node_len = self.nodes.len() as u32;
        if !src.compact_serializable {
            self.compact_serializable = false;
        } else if self.compact_serializable {
            // Whole-document clone of an already-serializable tree under the
            // document node with no extra declarations needs no repair scan.
            let is_whole_root_clone = src_id == 1
                && extra_root_ns.is_empty()
                && append_to.is_none_or(|pid| self.nodes[pid].kind != KIND_ELEMENT);
            // Importing a self-contained namespace-aware document element
            // (`src_id == 1`, `src.nodes[1].parent == 0`, `extra_root_ns.is_empty()`)
            // under an element `pid` cannot introduce any namespace conflict if
            // either (a) the imported root itself declares a default namespace
            // (`xmlns="..."` or `xmlns=""`), shadowing any ancestor default NS,
            // or (b) `pid` has no active default namespace. Prefixed ancestor
            // bindings on `pid` are always shadowed by declarations inside `src`.
            let self_contained_no_default_conflict = !is_whole_root_clone
                && src.namespace_aware
                && src_id == 1
                && (src.nodes[1].parent == 0 || src.nodes[1].parent == IDX_NONE)
                && extra_root_ns.is_empty()
                && append_to.is_some_and(|pid| {
                    let dst_root = self.nodes[dst_base];
                    if (dst_root.flags & FLAG_HAS_NS_DECLS) != 0
                        && self
                            .elem_ns_decls(dst_base as u32, dst_root)
                            .iter()
                            .any(|d| d.prefix_len == 0)
                    {
                        return true;
                    }
                    self.active_default_ns(pid) == NS_NONE
                });
            if !trusted_inherited_clone
                && !is_whole_root_clone
                && !self_contained_no_default_conflict
                && self.subtree_needs_ns_repair(dst_base, append_to, dst_input)
            {
                self.compact_serializable = false;
            }
        }
        if !src.namespace_aware {
            self.namespace_aware = false;
        }
        self.has_source_ranges = false;
        // Clear any stale view_cache since `nodes.len()` grew.
        self.view_cache = OnceLock::new();
        Some(dst_base)
    }

    /// Clean up unused and redundant namespace declarations in the subtree
    /// rooted at `root_idx`, consolidating descendant prefixes to in-scope
    /// ancestor declarations and optional `top_nsmap` bindings.
    ///
    /// Operates directly on the compact arena without promoting to `Mutable`.
    /// All mutations across all passes are staged and validated against compact
    /// arena bounds before committing to `self`, so returning `None` leaves
    /// `self` completely untouched and allows the caller to promote to
    /// `Mutable` and retry with the original arguments.
    pub(crate) fn cleanup_namespaces(
        &mut self,
        root_idx: usize,
        input: &str,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
        effective_ancestors: Option<&[(String, String, bool)]>,
    ) -> Option<bool> {
        let plan = self.plan_cleanup_pass(
            root_idx,
            input,
            top_nsmap,
            keep_ns_prefixes,
            effective_ancestors,
            false,
        )?;
        if !plan.pruned_shadow {
            let changed = plan.any_changed;
            if changed {
                self.commit_cleanup_plan(root_idx, input, plan);
            }
            return Some(changed);
        }
        // Multi-pass path (rare: an unused declaration shadowed an active outer
        // binding and was pruned). Apply all passes to a scratch clone so any
        // later-pass compact bound overflow returns `None` with `self` untouched.
        let mut working = self.clone();
        let mut any_changed = plan.any_changed;
        if plan.any_changed {
            working.commit_cleanup_plan(root_idx, input, plan);
        }
        loop {
            let next = working.plan_cleanup_pass(
                root_idx,
                input,
                &[],
                keep_ns_prefixes,
                effective_ancestors,
                true,
            )?;
            let changed = next.any_changed;
            let more = next.pruned_shadow;
            any_changed |= changed;
            if changed {
                working.commit_cleanup_plan(root_idx, input, next);
            }
            if !more {
                *self = working;
                return Some(any_changed);
            }
        }
    }

    fn plan_cleanup_pass(
        &self,
        root_idx: usize,
        input: &str,
        top_nsmap: &[(&str, &str)],
        keep_ns_prefixes: &[&str],
        effective_ancestors: Option<&[(String, String, bool)]>,
        use_attr_hint: bool,
    ) -> Option<CompactCleanupPlan> {
        if root_idx >= self.tree_node_len as usize || self.nodes[root_idx].kind != KIND_ELEMENT {
            return Some(CompactCleanupPlan::no_op());
        }
        // Delegate namespace-unaware documents to the Mutable path so requested
        // `top_nsmap` / `keep_ns_prefixes` bindings behave identically across
        // compact and mutable storage.
        if !self.namespace_aware {
            return None;
        }

        struct ScopeEntry {
            prefix: CleanupPrefixRef,
            prefix_id: u32,
            ns_id: u16,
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

        enum WalkStep {
            Enter { node_idx: usize, depth: u32 },
            Exit { node_idx: usize, scope_mark: usize },
        }

        // Prefix string interner local to this cleanup pass (`0` is always `""`).
        let mut prefix_to_id: crate::fasthash::FastHashMap<String, u32> =
            crate::fasthash::FastHashMap::default();
        prefix_to_id.insert(String::new(), 0);
        let mut prefix_to_top: Vec<Option<usize>> = vec![None];
        let mut kept_prefix_flags: Vec<bool> = vec![false];
        let mut cand_slot: Vec<u32> = vec![u32::MAX];
        let mut top_prefix_flags: Vec<bool> = vec![false];

        let intern_prefix = |pfx: &str,
                             prefix_to_id: &mut crate::fasthash::FastHashMap<String, u32>,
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

        // Namespace URI interner (borrows `self.namespaces`, stages any new URIs
        // introduced by `top_nsmap` or repaired ancestors so `self` stays
        // untouched on overflow).
        let base_ns_len = self.namespaces.len();
        let mut extra_namespaces: Vec<String> = Vec::new();
        let mut ns_uri_map: crate::fasthash::FastHashMap<String, u16> =
            crate::fasthash::FastHashMap::default();
        let mut xml_ns_id: Option<u16> = None;
        let mut xmlns_ns_id: Option<u16> = None;
        for (i, u) in self.namespaces.iter().enumerate() {
            let s = u.as_ref();
            ns_uri_map.insert(s.to_string(), i as u16);
            if s == XML_NAMESPACE {
                xml_ns_id = Some(i as u16);
            } else if s == XMLNS_NAMESPACE {
                xmlns_ns_id = Some(i as u16);
            }
        }
        let mut ns_active: Vec<(usize, usize)> = vec![(usize::MAX, usize::MAX); base_ns_len];

        let intern_ns_uri = |uri: &str,
                             ns_uri_map: &mut crate::fasthash::FastHashMap<String, u16>,
                             extra_namespaces: &mut Vec<String>,
                             ns_active: &mut Vec<(usize, usize)>|
         -> Option<u16> {
            if uri.is_empty() {
                return Some(NS_NONE);
            }
            if let Some(&existing) = ns_uri_map.get(uri) {
                return Some(existing);
            }
            let next_id = base_ns_len + extra_namespaces.len();
            if next_id >= NS_NONE as usize {
                return None;
            }
            let id = next_id as u16;
            extra_namespaces.push(uri.to_string());
            ns_uri_map.insert(uri.to_string(), id);
            ns_active.push((usize::MAX, usize::MAX));
            Some(id)
        };

        let compact_decl_prefix_ref = |d: CompactNsDecl| -> CleanupPrefixRef {
            if d.prefix_len == 0 {
                CleanupPrefixRef::Empty
            } else if (d.prefix_start & NS_PREFIX_OWNED_BIT) == 0 {
                CleanupPrefixRef::Input {
                    start: d.prefix_start,
                    len: d.prefix_len,
                }
            } else {
                CleanupPrefixRef::Owned {
                    start: d.prefix_start & !NS_PREFIX_OWNED_BIT,
                    len: d.prefix_len,
                }
            }
        };

        let synthesize_compact_prefix =
            |preferred: &str,
             staged_strings: &mut String,
             gen_counter: &mut usize,
             prefix_to_id: &mut crate::fasthash::FastHashMap<String, u32>,
             prefix_to_top: &mut Vec<Option<usize>>,
             kept_prefix_flags: &mut Vec<bool>,
             cand_slot: &mut Vec<u32>,
             top_prefix_flags: &mut Vec<bool>|
             -> (CleanupPrefixRef, u32) {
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
                        let start = staged_strings.len();
                        staged_strings.push_str(preferred);
                        return (
                            CleanupPrefixRef::Staged {
                                start: start as u32,
                                len: preferred.len() as u32,
                            },
                            pid,
                        );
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
                        let start = staged_strings.len();
                        staged_strings.push_str(cand);
                        return (
                            CleanupPrefixRef::Staged {
                                start: start as u32,
                                len: cand.len() as u32,
                            },
                            pid,
                        );
                    }
                }
            };

        let owned = self.owned_strings.as_str();
        let edit_str = self.edit_str();
        let mut staged_strings = String::new();
        let mut staged_elem_edits: Vec<CleanupElemNameEdit> = Vec::new();
        let mut staged_attr_edits: Vec<CleanupAttrNameEdit> = Vec::new();
        let mut staged_decls: Vec<CleanupStagedDecl> = Vec::new();
        let mut visited_decl_ranges: Vec<(u32, u32, u32)> = Vec::new();
        let mut decls_changed = false;
        let mut pruned_shadow = false;

        let mut scope_stack: Vec<ScopeEntry> = Vec::with_capacity(16);

        let push_scope = |scope_stack: &mut Vec<ScopeEntry>,
                          prefix_to_top: &mut [Option<usize>],
                          ns_active: &mut [(usize, usize)],
                          prefix: CleanupPrefixRef,
                          prefix_id: u32,
                          ns_id: u16,
                          owner_depth: u32,
                          used: bool,
                          guards_default: Option<usize>,
                          is_synthesized: bool|
         -> usize {
            let idx = scope_stack.len();
            let prev = prefix_to_top[prefix_id as usize];
            prefix_to_top[prefix_id as usize] = Some(idx);
            // Unlink any shadowed binding from `ns_active` (Dancing Links) so
            // `ns_active[ns]` holds only active bindings in outermost-first order.
            if let Some(prev_idx) = prev {
                let pns = scope_stack[prev_idx].ns_id;
                if pns != NS_NONE {
                    let pl = scope_stack[prev_idx].prev_in_ns;
                    let pr = scope_stack[prev_idx].next_in_ns;
                    if pl == usize::MAX {
                        ns_active[pns as usize].0 = pr;
                    } else {
                        scope_stack[pl].next_in_ns = pr;
                    }
                    if pr == usize::MAX {
                        ns_active[pns as usize].1 = pl;
                    } else {
                        scope_stack[pr].prev_in_ns = pl;
                    }
                }
            }
            let prev_in_ns = if ns_id != NS_NONE {
                let (head, tail) = ns_active[ns_id as usize];
                if head == usize::MAX {
                    ns_active[ns_id as usize] = (idx, idx);
                    usize::MAX
                } else {
                    scope_stack[tail].next_in_ns = idx;
                    ns_active[ns_id as usize].1 = idx;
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

        let active_elem_binding = |ns_id: u16, ns_active: &[(usize, usize)]| -> Option<usize> {
            if ns_id == NS_NONE {
                return None;
            }
            let head = ns_active[ns_id as usize].0;
            if head == usize::MAX {
                None
            } else {
                Some(head)
            }
        };

        let active_attr_binding = |ns_id: u16,
                                   ns_active: &[(usize, usize)],
                                   scope_stack: &[ScopeEntry]|
         -> Option<usize> {
            if ns_id == NS_NONE {
                return None;
            }
            let head = ns_active[ns_id as usize].0;
            if head == usize::MAX {
                return None;
            }
            if !scope_stack[head].prefix.is_empty() {
                return Some(head);
            }
            // At most one unshadowed default binding (`prefix_id == 0`) can
            // exist in `ns_active[ns_id]`, so `next_in_ns` is guaranteed
            // prefixed when present.
            let next = scope_stack[head].next_in_ns;
            if next == usize::MAX {
                None
            } else {
                Some(next)
            }
        };

        // Pre-intern URIs and prefixes from `top_nsmap` in O(T) using
        // `cand_slot` for O(1) duplicate-prefix deduplication (last wins).
        let mut resolved_top: Vec<(&str, u32, u16)> = Vec::with_capacity(top_nsmap.len());
        for &(pfx, uri) in top_nsmap {
            if !is_valid_cleanup_ns_decl(pfx, uri) {
                continue;
            }
            let ns_id = intern_ns_uri(uri, &mut ns_uri_map, &mut extra_namespaces, &mut ns_active)?;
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
                resolved_top.push((pfx, pfx_id, ns_id));
                top_prefix_flags[pfx_id as usize] = true;
            }
        }
        for &(_, pfx_id, _) in &resolved_top {
            cand_slot[pfx_id as usize] = u32::MAX;
        }

        // Seed ancestor scope above `root_idx` (outermost-first).
        let parent_idx = {
            let p = self.nodes[root_idx].parent;
            if p != IDX_NONE && self.nodes[p as usize].kind == KIND_ELEMENT {
                Some(p as usize)
            } else {
                None
            }
        };
        if let Some(anc_decls) = effective_ancestors {
            for (pfx_str, uri_str, is_synthesized) in anc_decls {
                if !is_valid_cleanup_ns_decl(pfx_str, uri_str) {
                    continue;
                }
                let ns_id = intern_ns_uri(
                    uri_str,
                    &mut ns_uri_map,
                    &mut extra_namespaces,
                    &mut ns_active,
                )?;
                let pfx_id = intern_prefix(
                    pfx_str,
                    &mut prefix_to_id,
                    &mut prefix_to_top,
                    &mut kept_prefix_flags,
                    &mut cand_slot,
                    &mut top_prefix_flags,
                );
                let pfx_ref = if pfx_str.is_empty() {
                    CleanupPrefixRef::Empty
                } else {
                    let start = staged_strings.len();
                    staged_strings.push_str(pfx_str);
                    CleanupPrefixRef::Staged {
                        start: start as u32,
                        len: pfx_str.len() as u32,
                    }
                };
                push_scope(
                    &mut scope_stack,
                    &mut prefix_to_top,
                    &mut ns_active,
                    pfx_ref,
                    pfx_id,
                    ns_id,
                    0,
                    true,
                    None,
                    *is_synthesized,
                );
            }
        } else if let Some(pid) = parent_idx {
            let mut ancestors: Vec<usize> = Vec::new();
            let mut cur = pid;
            while cur < self.nodes.len() && self.nodes[cur].kind == KIND_ELEMENT {
                ancestors.push(cur);
                let p = self.nodes[cur].parent;
                if p == IDX_NONE {
                    break;
                }
                cur = p as usize;
            }
            for &anc in ancestors.iter().rev() {
                let an = self.nodes[anc];
                if (an.flags & FLAG_HAS_NS_DECLS) == 0 {
                    continue;
                }
                for &d in self.elem_ns_decls(anc as u32, an) {
                    let pfx_ref = compact_decl_prefix_ref(d);
                    let pfx_str = pfx_ref.as_str(input, owned, &staged_strings);
                    let uri_str = if d.ns_id == NS_NONE {
                        ""
                    } else {
                        self.namespaces[d.ns_id as usize].as_ref()
                    };
                    if !is_valid_cleanup_ns_decl(pfx_str, uri_str) {
                        continue;
                    }
                    let pfx_id = intern_prefix(
                        pfx_str,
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
                        pfx_ref,
                        pfx_id,
                        d.ns_id,
                        0,
                        true,
                        None,
                        false,
                    );
                }
            }
        }

        // Determine if `root_idx` is the sole element subtree of this document
        // (including no detached elements sitting elsewhere in the arena) so we
        // can skip tracking a visited-ID set when rebuilding `ns_decl_ranges`.
        let is_whole_doc = self.preorder_contiguous
            && root_idx == 1
            && self.nodes[1].parent == 0
            && self.subtree_end(1) == Some(self.tree_node_len as usize);
        let mut visited_ids: crate::fasthash::FastHashSet<u32> =
            crate::fasthash::FastHashSet::default();

        // On follow-up passes (`use_attr_hint`), precompute DFS intervals and
        // per-namespace attribute positions in O(subtree) so prefixed
        // declarations under an ancestor default namespace are skipped up front
        // when no attribute in the subtree uses that URI (preventing cascading
        // multi-pass chains).
        let mut attr_node_span: crate::fasthash::FastHashMap<usize, (u32, u32)> =
            crate::fasthash::FastHashMap::default();
        let mut attr_ns_tins: Vec<Vec<u32>> = Vec::new();
        if use_attr_hint {
            attr_ns_tins.resize_with(base_ns_len + extra_namespaces.len(), Vec::new);
            let mut dfs: Vec<(usize, bool)> = vec![(root_idx, false)];
            let mut ch_tmp: Vec<usize> = Vec::new();
            let mut timer: u32 = 0;
            while let Some((nid, exiting)) = dfs.pop() {
                if exiting {
                    if let Some(span) = attr_node_span.get_mut(&nid) {
                        span.1 = timer;
                    }
                    continue;
                }
                let node = self.nodes[nid];
                if node.kind != KIND_ELEMENT {
                    continue;
                }
                let tin = timer;
                timer += 1;
                attr_node_span.insert(nid, (tin, tin));
                let astart = node.elem_attr_start();
                let alen = node.elem_attr_len();
                for ai in astart..astart + alen {
                    let a_ns = self.attrs[ai].ns_id();
                    if a_ns != NS_NONE && xml_ns_id != Some(a_ns) && xmlns_ns_id != Some(a_ns) {
                        let list = &mut attr_ns_tins[a_ns as usize];
                        if list.last().copied() != Some(tin) {
                            list.push(tin);
                        }
                    }
                }
                dfs.push((nid, true));
                ch_tmp.clear();
                let mut c = node.first_child;
                while c != IDX_NONE {
                    let ci = c as usize;
                    if self.nodes[ci].kind == KIND_ELEMENT {
                        ch_tmp.push(ci);
                    }
                    c = self.nodes[ci].next_sibling;
                }
                for &ci in ch_tmp.iter().rev() {
                    dfs.push((ci, false));
                }
            }
        }

        // Scratch buffers reused per element to avoid per-node allocations.
        let mut candidates: Vec<(CleanupPrefixRef, u32, u16)> = Vec::new();
        let mut children_buf: Vec<usize> = Vec::new();
        let mut stack: Vec<WalkStep> = Vec::with_capacity(32);
        stack.push(WalkStep::Enter {
            node_idx: root_idx,
            depth: 1,
        });

        let mut gen_counter: usize = 0;

        while let Some(step) = stack.pop() {
            match step {
                WalkStep::Exit {
                    node_idx,
                    scope_mark,
                } => {
                    let decl_start = staged_decls.len() as u32;
                    for idx in scope_mark..scope_stack.len() {
                        let entry_used = scope_stack[idx].used;
                        let entry_prefix = scope_stack[idx].prefix;
                        let entry_ns_id = scope_stack[idx].ns_id;
                        let prev_same_prefix = scope_stack[idx].prev_same_prefix;
                        let entry_guards_default = scope_stack[idx].guards_default;
                        let g_head = scope_stack[idx].guarded_head;
                        let g_tail = scope_stack[idx].guarded_tail;
                        scope_stack[idx].guarded_head = usize::MAX;
                        scope_stack[idx].guarded_tail = usize::MAX;

                        if !entry_used
                            && prev_same_prefix.is_some_and(|p| scope_stack[p].ns_id != NS_NONE)
                        {
                            // Pruning an unused declaration that shadowed an
                            // active outer binding can expose that binding for
                            // descendant consolidation on a follow-up pass.
                            pruned_shadow = true;
                        }
                        if entry_prefix.is_empty() && g_head != usize::MAX {
                            let is_empty_binding = entry_ns_id == NS_NONE;
                            if entry_used {
                                if is_empty_binding {
                                    let mut cur = g_head;
                                    while cur != usize::MAX {
                                        staged_decls[cur].dropped = true;
                                        cur = staged_decls[cur].next_guarded;
                                    }
                                    decls_changed = true;
                                }
                            } else {
                                match prev_same_prefix {
                                    Some(outer_idx) if scope_stack[outer_idx].owner_depth > 0 => {
                                        if scope_stack[outer_idx].guarded_head == usize::MAX {
                                            scope_stack[outer_idx].guarded_head = g_head;
                                            scope_stack[outer_idx].guarded_tail = g_tail;
                                        } else {
                                            let otail = scope_stack[outer_idx].guarded_tail;
                                            staged_decls[otail].next_guarded = g_head;
                                            scope_stack[outer_idx].guarded_tail = g_tail;
                                        }
                                    }
                                    Some(outer_idx) if scope_stack[outer_idx].ns_id != NS_NONE => {}
                                    _ => {
                                        let mut cur = g_head;
                                        while cur != usize::MAX {
                                            staged_decls[cur].dropped = true;
                                            cur = staged_decls[cur].next_guarded;
                                        }
                                        decls_changed = true;
                                    }
                                }
                            }
                        }
                        if entry_used {
                            let staged_pos = staged_decls.len();
                            staged_decls.push(CleanupStagedDecl {
                                prefix: entry_prefix,
                                ns_id: entry_ns_id,
                                dropped: false,
                                next_guarded: usize::MAX,
                            });
                            if let Some(guarded_idx) = entry_guards_default {
                                if scope_stack[guarded_idx].guarded_head == usize::MAX {
                                    scope_stack[guarded_idx].guarded_head = staged_pos;
                                    scope_stack[guarded_idx].guarded_tail = staged_pos;
                                } else {
                                    let tail = scope_stack[guarded_idx].guarded_tail;
                                    staged_decls[tail].next_guarded = staged_pos;
                                    scope_stack[guarded_idx].guarded_tail = staged_pos;
                                }
                            }
                        }
                    }
                    let decl_len = staged_decls.len() as u32 - decl_start;

                    // Detect whether this element's kept declarations differ
                    // from its original declarations.
                    if !decls_changed {
                        let orig = self.elem_ns_decls(node_idx as u32, self.nodes[node_idx]);
                        if orig.len() != decl_len as usize {
                            decls_changed = true;
                        } else {
                            for (o, s) in orig.iter().zip(
                                &staged_decls
                                    [decl_start as usize..decl_start as usize + decl_len as usize],
                            ) {
                                if o.ns_id != s.ns_id
                                    || o.prefix_in(input, owned)
                                        != s.prefix.as_str(input, owned, &staged_strings)
                                {
                                    decls_changed = true;
                                    break;
                                }
                            }
                        }
                    }
                    if decl_len > 0 {
                        visited_decl_ranges.push((node_idx as u32, decl_start, decl_len));
                    }

                    // Pop scope entries in LIFO order to restore `prefix_to_top`
                    // and Dancing Links `ns_active`.
                    while scope_stack.len() > scope_mark {
                        let entry = scope_stack.pop().expect("scope_stack.len() > scope_mark");
                        prefix_to_top[entry.prefix_id as usize] = entry.prev_same_prefix;
                        if entry.ns_id != NS_NONE {
                            let pl = entry.prev_in_ns;
                            let pr = entry.next_in_ns;
                            if pl == usize::MAX {
                                ns_active[entry.ns_id as usize].0 = pr;
                            } else {
                                scope_stack[pl].next_in_ns = pr;
                            }
                            if pr == usize::MAX {
                                ns_active[entry.ns_id as usize].1 = pl;
                            } else {
                                scope_stack[pr].prev_in_ns = pl;
                            }
                        }
                        if let Some(prev_idx) = entry.prev_same_prefix {
                            let pns = scope_stack[prev_idx].ns_id;
                            if pns != NS_NONE {
                                let pl = scope_stack[prev_idx].prev_in_ns;
                                let pr = scope_stack[prev_idx].next_in_ns;
                                if pl == usize::MAX {
                                    ns_active[pns as usize].0 = prev_idx;
                                } else {
                                    scope_stack[pl].next_in_ns = prev_idx;
                                }
                                if pr == usize::MAX {
                                    ns_active[pns as usize].1 = prev_idx;
                                } else {
                                    scope_stack[pr].prev_in_ns = prev_idx;
                                }
                            }
                        }
                    }
                }
                WalkStep::Enter { node_idx, depth } => {
                    let n = self.nodes[node_idx];
                    if n.kind != KIND_ELEMENT {
                        continue;
                    }
                    if !is_whole_doc {
                        visited_ids.insert(node_idx as u32);
                    }
                    let scope_mark = scope_stack.len();

                    // 1. Collect deduplicated valid candidate declarations for
                    // this element in O(decls) using `cand_slot` (`top_nsmap`
                    // first when `node_idx == root_idx`).
                    candidates.clear();
                    if node_idx == root_idx {
                        for &(pfx, pfx_id, ns_id) in &resolved_top {
                            let pfx_ref = if pfx.is_empty() {
                                CleanupPrefixRef::Empty
                            } else {
                                let start = staged_strings.len();
                                staged_strings.push_str(pfx);
                                CleanupPrefixRef::Staged {
                                    start: start as u32,
                                    len: pfx.len() as u32,
                                }
                            };
                            cand_slot[pfx_id as usize] = candidates.len() as u32;
                            candidates.push((pfx_ref, pfx_id, ns_id));
                        }
                    }
                    if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
                        for &d in self.elem_ns_decls(node_idx as u32, n) {
                            let pfx_ref = compact_decl_prefix_ref(d);
                            let pfx_str = pfx_ref.as_str(input, owned, &staged_strings);
                            let uri_str = if d.ns_id == NS_NONE {
                                ""
                            } else {
                                self.namespaces[d.ns_id as usize].as_ref()
                            };
                            if !is_valid_cleanup_ns_decl(pfx_str, uri_str) {
                                decls_changed = true;
                                continue;
                            }
                            let pfx_id = intern_prefix(
                                pfx_str,
                                &mut prefix_to_id,
                                &mut prefix_to_top,
                                &mut kept_prefix_flags,
                                &mut cand_slot,
                                &mut top_prefix_flags,
                            );
                            if node_idx == root_idx && top_prefix_flags[pfx_id as usize] {
                                // `top_nsmap` overrides the same prefix on root;
                                // the original-vs-staged comparison on exit
                                // detects whether declarations actually changed.
                                continue;
                            }
                            let slot = cand_slot[pfx_id as usize];
                            if slot != u32::MAX {
                                // Duplicate prefix on one element: last wins.
                                let entry = &mut candidates[slot as usize];
                                entry.0 = pfx_ref;
                                entry.2 = d.ns_id;
                                decls_changed = true;
                            } else {
                                cand_slot[pfx_id as usize] = candidates.len() as u32;
                                candidates.push((pfx_ref, pfx_id, d.ns_id));
                            }
                        }
                    }
                    for &(_, pfx_id, _) in &candidates {
                        cand_slot[pfx_id as usize] = u32::MAX;
                    }

                    // 2. Push non-redundant candidate declarations onto scope.
                    let elem_ns = n.ns_id;
                    for &(pfx_ref, pfx_id, ns_id) in &candidates {
                        let is_kept = kept_prefix_flags[pfx_id as usize];
                        if pfx_ref.is_empty() && ns_id != NS_NONE && elem_ns == NS_NONE {
                            // An unnamespaced element cannot carry a non-empty
                            // default namespace declaration without changing
                            // its own expanded name or colliding with `xmlns=""`.
                            // Exit comparison detects if an original decl dropped.
                            continue;
                        }
                        // Check if an identical `(prefix, ns_id)` binding is
                        // already active in scope. Keep explicit declarations
                        // for `keep_ns_prefixes` when the ancestor binding was
                        // only serializer-synthesized (not stored in DOM).
                        if let Some(active_idx) = prefix_to_top[pfx_id as usize] {
                            if scope_stack[active_idx].ns_id == ns_id
                                && !(is_kept && scope_stack[active_idx].is_synthesized)
                            {
                                continue;
                            }
                        }
                        if ns_id == NS_NONE {
                            // `xmlns=""`: only meaningful if a non-empty
                            // default namespace is currently active in scope.
                            if let Some(def_idx) = prefix_to_top[0] {
                                if scope_stack[def_idx].ns_id != NS_NONE {
                                    let guards = if scope_stack[def_idx].owner_depth > 0 {
                                        Some(def_idx)
                                    } else {
                                        None
                                    };
                                    push_scope(
                                        &mut scope_stack,
                                        &mut prefix_to_top,
                                        &mut ns_active,
                                        CleanupPrefixRef::Empty,
                                        0,
                                        NS_NONE,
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
                            // Prefix is explicitly protected (e.g. QName value):
                            // keep it even if another prefix binds the same URI.
                            push_scope(
                                &mut scope_stack,
                                &mut prefix_to_top,
                                &mut ns_active,
                                pfx_ref,
                                pfx_id,
                                ns_id,
                                depth,
                                true,
                                None,
                                false,
                            );
                            continue;
                        }
                        if pfx_ref.is_empty() {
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
                                                let list = &attr_ns_tins[ns_id as usize];
                                                let pos = list.partition_point(|&t| t < tin);
                                                pos < list.len() && list[pos] < tout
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
                            pfx_ref,
                            pfx_id,
                            ns_id,
                            depth,
                            false,
                            None,
                            false,
                        );
                    }

                    // 3. Resolve this element's own QName.
                    let elem_raw = self.elem_raw_name(n, input);
                    let elem_colon = n.elem_colon_off();
                    let (cur_elem_pfx, elem_local) = if elem_colon == COLON_NONE {
                        ("", elem_raw)
                    } else {
                        (
                            &elem_raw[..elem_colon as usize],
                            &elem_raw[elem_colon as usize + 1..],
                        )
                    };

                    if elem_ns == NS_NONE {
                        // Unnamespaced element: ensure it is not captured by an
                        // active non-empty default namespace.
                        if let Some(def_idx) = prefix_to_top[0] {
                            if scope_stack[def_idx].ns_id == NS_NONE {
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
                                    CleanupPrefixRef::Empty,
                                    0,
                                    NS_NONE,
                                    depth,
                                    true,
                                    guards,
                                    false,
                                );
                            }
                        }
                    } else if xml_ns_id == Some(elem_ns) {
                        if cur_elem_pfx != "xml" {
                            let new_len = 4usize.checked_add(elem_local.len())?;
                            if new_len > u16::MAX as usize {
                                return None;
                            }
                            let staged_off = staged_strings.len() as u32;
                            staged_strings.push_str("xml:");
                            staged_strings.push_str(elem_local);
                            staged_elem_edits.push(CleanupElemNameEdit {
                                node_idx,
                                staged_off,
                                name_len: new_len as u16,
                                colon_off: 3,
                            });
                        }
                    } else if xmlns_ns_id != Some(elem_ns) {
                        let chosen_idx =
                            if let Some(first_idx) = active_elem_binding(elem_ns, &ns_active) {
                                // Preserve intentional local aliasing on descendants
                                // below `root` (e.g. `<Info xmlns="u" xmlns:i="u">`).
                                let owner_d = scope_stack[first_idx].owner_depth;
                                if owner_d > 1 {
                                    prefix_to_id
                                        .get(cur_elem_pfx)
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
                                // Unbound in active scope (e.g. detached subtree or
                                // `top_nsmap` collision): synthesize a declaration.
                                let (pfx_ref, pfx_id) = synthesize_compact_prefix(
                                    cur_elem_pfx,
                                    &mut staged_strings,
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
                                    pfx_ref,
                                    pfx_id,
                                    elem_ns,
                                    depth,
                                    true,
                                    None,
                                    false,
                                )
                            };
                        scope_stack[chosen_idx].used = true;
                        let target_ref = scope_stack[chosen_idx].prefix;
                        let (target_len, differs) = {
                            let target_pfx = target_ref.as_str(input, owned, &staged_strings);
                            (target_pfx.len(), target_pfx != cur_elem_pfx)
                        };
                        if differs {
                            let (new_len, new_colon) = if target_len == 0 {
                                (elem_local.len(), COLON_NONE)
                            } else {
                                if target_len >= COLON_NONE as usize {
                                    return None;
                                }
                                (
                                    target_len.checked_add(1)?.checked_add(elem_local.len())?,
                                    target_len as u16,
                                )
                            };
                            if new_len > u16::MAX as usize {
                                return None;
                            }
                            let staged_off = staged_strings.len() as u32;
                            if target_len > 0 {
                                staged_strings.reserve(target_len + 1 + elem_local.len());
                                match target_ref {
                                    CleanupPrefixRef::Empty => {}
                                    CleanupPrefixRef::Input { start, len } => {
                                        let s = start as usize;
                                        staged_strings.push_str(&input[s..s + len as usize]);
                                    }
                                    CleanupPrefixRef::Owned { start, len } => {
                                        let s = start as usize;
                                        staged_strings.push_str(&owned[s..s + len as usize]);
                                    }
                                    CleanupPrefixRef::Staged { start, len } => {
                                        let s = start as usize;
                                        let len = len as usize;
                                        if len <= 64 {
                                            let mut tmp = [0u8; 64];
                                            tmp[..len].copy_from_slice(
                                                &staged_strings.as_bytes()[s..s + len],
                                            );
                                            let p = std::str::from_utf8(&tmp[..len])
                                                .expect("staged prefix is valid UTF-8");
                                            staged_strings.push_str(p);
                                        } else {
                                            let p = staged_strings[s..s + len].to_string();
                                            staged_strings.push_str(&p);
                                        }
                                    }
                                }
                                staged_strings.push(':');
                            }
                            staged_strings.push_str(elem_local);
                            staged_elem_edits.push(CleanupElemNameEdit {
                                node_idx,
                                staged_off,
                                name_len: new_len as u16,
                                colon_off: new_colon,
                            });
                        }
                    }

                    // 4. Resolve attributes on this element.
                    let attr_start = n.elem_attr_start();
                    let attr_len = n.elem_attr_len();
                    for attr_idx in attr_start..attr_start + attr_len {
                        let a = self.attrs[attr_idx];
                        let a_ns = a.ns_id();
                        if a_ns == NS_NONE || xmlns_ns_id == Some(a_ns) {
                            continue;
                        }
                        let a_raw = a.raw_name_in(input, owned, edit_str);
                        let a_colon = a.colon_off();
                        let (cur_a_pfx, a_local) = if a_colon == ATTR_COLON_NONE {
                            ("", a_raw)
                        } else {
                            (&a_raw[..a_colon as usize], &a_raw[a_colon as usize + 1..])
                        };

                        if xml_ns_id == Some(a_ns) {
                            if cur_a_pfx != "xml" {
                                let new_len = 4usize.checked_add(a_local.len())?;
                                if new_len > ATTR_NAME_LEN_MAX {
                                    return None;
                                }
                                let staged_off = staged_strings.len() as u32;
                                staged_strings.push_str("xml:");
                                staged_strings.push_str(a_local);
                                staged_attr_edits.push(CleanupAttrNameEdit {
                                    attr_idx,
                                    staged_off,
                                    name_len: new_len,
                                    colon_off: 3,
                                    ns_id: a_ns,
                                });
                            }
                            continue;
                        }

                        let chosen_idx = if let Some(first_idx) =
                            active_attr_binding(a_ns, &ns_active, &scope_stack)
                        {
                            first_idx
                        } else {
                            let (pfx_ref, pfx_id) = synthesize_compact_prefix(
                                cur_a_pfx,
                                &mut staged_strings,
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
                                pfx_ref,
                                pfx_id,
                                a_ns,
                                depth,
                                true,
                                None,
                                false,
                            )
                        };
                        scope_stack[chosen_idx].used = true;
                        let target_ref = scope_stack[chosen_idx].prefix;
                        let (target_len, differs) = {
                            let target_pfx = target_ref.as_str(input, owned, &staged_strings);
                            (target_pfx.len(), target_pfx != cur_a_pfx)
                        };
                        if differs {
                            if target_len >= ATTR_COLON_NONE as usize {
                                return None;
                            }
                            let new_len = target_len.checked_add(1)?.checked_add(a_local.len())?;
                            if new_len > ATTR_NAME_LEN_MAX {
                                return None;
                            }
                            let staged_off = staged_strings.len() as u32;
                            staged_strings.reserve(target_len + 1 + a_local.len());
                            match target_ref {
                                CleanupPrefixRef::Empty => {}
                                CleanupPrefixRef::Input { start, len } => {
                                    let s = start as usize;
                                    staged_strings.push_str(&input[s..s + len as usize]);
                                }
                                CleanupPrefixRef::Owned { start, len } => {
                                    let s = start as usize;
                                    staged_strings.push_str(&owned[s..s + len as usize]);
                                }
                                CleanupPrefixRef::Staged { start, len } => {
                                    let s = start as usize;
                                    let len = len as usize;
                                    if len <= 64 {
                                        let mut tmp = [0u8; 64];
                                        tmp[..len].copy_from_slice(
                                            &staged_strings.as_bytes()[s..s + len],
                                        );
                                        let p = std::str::from_utf8(&tmp[..len])
                                            .expect("staged prefix is valid UTF-8");
                                        staged_strings.push_str(p);
                                    } else {
                                        let p = staged_strings[s..s + len].to_string();
                                        staged_strings.push_str(&p);
                                    }
                                }
                            }
                            staged_strings.push(':');
                            staged_strings.push_str(a_local);
                            staged_attr_edits.push(CleanupAttrNameEdit {
                                attr_idx,
                                staged_off,
                                name_len: new_len,
                                colon_off: target_len as u8,
                                ns_id: a_ns,
                            });
                        }
                    }

                    // Push Exit before children (reversed) so children execute
                    // in document order before post-order scope unwinding.
                    stack.push(WalkStep::Exit {
                        node_idx,
                        scope_mark,
                    });
                    if (n.flags & FLAG_HAS_CONTENT_CHILD) != 0 {
                        children_buf.clear();
                        let mut c = n.first_child;
                        while c != IDX_NONE {
                            let ci = c as usize;
                            if self.nodes[ci].kind == KIND_ELEMENT {
                                children_buf.push(ci);
                            }
                            c = self.nodes[ci].next_sibling;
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
        }

        let any_change =
            decls_changed || !staged_elem_edits.is_empty() || !staged_attr_edits.is_empty();
        if !any_change {
            return Some(CompactCleanupPlan {
                any_changed: false,
                pruned_shadow,
                parent_idx,
                is_whole_doc,
                extra_namespaces: Vec::new(),
                staged_strings: String::new(),
                staged_elem_edits: Vec::new(),
                staged_attr_edits: Vec::new(),
                staged_decls: Vec::new(),
                visited_decl_ranges: Vec::new(),
                visited_ids: crate::fasthash::FastHashSet::default(),
            });
        }

        // Verify `owned_strings` capacity before returning the commit plan.
        if self.owned_strings.len().checked_add(staged_strings.len())? >= OWNED_STR_LIMIT {
            return None;
        }

        Some(CompactCleanupPlan {
            any_changed: true,
            pruned_shadow,
            parent_idx,
            is_whole_doc,
            extra_namespaces,
            staged_strings,
            staged_elem_edits,
            staged_attr_edits,
            staged_decls,
            visited_decl_ranges,
            visited_ids,
        })
    }

    fn commit_cleanup_plan(&mut self, root_idx: usize, input: &str, plan: CompactCleanupPlan) {
        let str_base = self.owned_strings.len();
        if !plan.extra_namespaces.is_empty() {
            let owned_extra: Vec<Cow<'a, str>> =
                plan.extra_namespaces.into_iter().map(Cow::Owned).collect();
            self.namespaces.extend(owned_extra);
            self.ns_cache_token = 0;
        }
        self.owned_strings.push_str(&plan.staged_strings);
        let str_base_u32 = str_base as u32;

        for edit in plan.staged_elem_edits {
            let node = &mut self.nodes[edit.node_idx];
            node.byte_pos = str_base_u32 + edit.staged_off;
            node.byte_end_pos = 0;
            node.flags |= FLAG_NAME_OWNED;
            node.aux2 = CompactNode::pack_elem_name(edit.name_len, edit.colon_off);
        }

        for edit in plan.staged_attr_edits {
            let attr = &mut self.attrs[edit.attr_idx];
            if (attr.name_start & (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT))
                == (ATTR_NAME_OWNED_BIT | ATTR_NAME_EDIT_BIT)
            {
                self.edit_dead_bytes = self.edit_dead_bytes.saturating_add(attr.name_len() as u32);
            }
            attr.name_start = (str_base_u32 + edit.staged_off) | ATTR_NAME_OWNED_BIT;
            attr.meta = (edit.name_len as u32)
                | ((edit.colon_off as u32) << 12)
                | ((edit.ns_id as u32) << 20);
        }

        // Rebuild `ns_decls` and `ns_decl_ranges` (sorted by `node_id`).
        let mut final_ns_decls: Vec<CompactNsDecl> = Vec::with_capacity(plan.staged_decls.len());
        let mut final_ns_ranges: Vec<NsDeclRange> =
            Vec::with_capacity(plan.visited_decl_ranges.len());

        if !plan.is_whole_doc {
            for &r in &self.ns_decl_ranges {
                if !plan.visited_ids.contains(&r.node_id) {
                    let start = final_ns_decls.len() as u32;
                    final_ns_decls.extend_from_slice(
                        &self.ns_decls[r.start as usize..r.start as usize + r.len as usize],
                    );
                    final_ns_ranges.push(NsDeclRange {
                        node_id: r.node_id,
                        start,
                        len: r.len,
                    });
                }
            }
            for &nid in &plan.visited_ids {
                self.nodes[nid as usize].flags &= !FLAG_HAS_NS_DECLS;
            }
        } else {
            for node in &mut self.nodes[..self.tree_node_len as usize] {
                if node.kind == KIND_ELEMENT {
                    node.flags &= !FLAG_HAS_NS_DECLS;
                }
            }
        }

        for (nid, sstart, slen) in plan.visited_decl_ranges {
            let start = final_ns_decls.len() as u32;
            for d in &plan.staged_decls[sstart as usize..sstart as usize + slen as usize] {
                if d.dropped {
                    continue;
                }
                let (pstart, plen) = match d.prefix {
                    CleanupPrefixRef::Empty => (0u32, 0u32),
                    CleanupPrefixRef::Input { start, len } => (start, len),
                    CleanupPrefixRef::Owned { start, len } => (start | NS_PREFIX_OWNED_BIT, len),
                    CleanupPrefixRef::Staged { start, len } => {
                        ((str_base_u32 + start) | NS_PREFIX_OWNED_BIT, len)
                    }
                };
                final_ns_decls.push(CompactNsDecl {
                    prefix_start: pstart,
                    prefix_len: plen,
                    ns_id: d.ns_id,
                    _pad: 0,
                });
            }
            let len = final_ns_decls.len() as u32 - start;
            if len > 0 {
                self.nodes[nid as usize].flags |= FLAG_HAS_NS_DECLS;
                final_ns_ranges.push(NsDeclRange {
                    node_id: nid,
                    start,
                    len,
                });
            }
        }

        if !final_ns_ranges
            .windows(2)
            .all(|w| w[0].node_id < w[1].node_id)
        {
            final_ns_ranges.sort_unstable_by_key(|r| r.node_id);
        }

        self.ns_decls = final_ns_decls;
        self.ns_decl_ranges = final_ns_ranges;
        self.has_source_ranges = false;
        self.view_cache = OnceLock::new();
        if self.compact_serializable {
            self.compact_serializable =
                !self.subtree_needs_ns_repair(root_idx, plan.parent_idx, input);
        }
    }

    #[cold]
    #[inline(never)]
    fn grow_nodes(&mut self, additional: usize) {
        self.nodes.reserve(additional);
    }

    #[cold]
    #[inline(never)]
    fn grow_attrs(&mut self) {
        self.attrs.reserve(1);
    }

    #[inline(always)]
    pub(crate) fn push_attr(&mut self, attr: CompactAttr) {
        let len = self.attrs.len();
        if len == self.attrs.capacity() {
            self.grow_attrs();
        }
        // SAFETY: `len < self.attrs.capacity()` after `grow_attrs`.
        unsafe {
            self.attrs.as_mut_ptr().add(len).write(attr);
            self.attrs.set_len(len + 1);
        }
    }

    /// Link and append a new `CompactNode` under `parent` in one shot.
    #[inline(always)]
    pub(crate) fn push_child(&mut self, parent: u32, mut node: CompactNode) -> u32 {
        let len = self.nodes.len();
        if len == self.nodes.capacity() {
            self.grow_nodes(1);
        }
        let id = len as u32;
        // SAFETY: `parent` is always a valid existing node index (< len),
        // `prev` (if not IDX_NONE) is < len, and `len < capacity`.
        unsafe {
            let base = self.nodes.as_mut_ptr();
            let p = &mut *base.add(parent as usize);
            let prev = p.last_child;
            p.last_child = id;
            if prev == IDX_NONE {
                p.first_child = id;
            } else {
                (*base.add(prev as usize)).next_sibling = id;
            }
            if matches!(node.kind, KIND_ELEMENT | KIND_COMMENT | KIND_PI) {
                p.flags |= FLAG_HAS_CONTENT_CHILD;
            }
            node.parent = parent;
            node.prev_sibling = prev;
            base.add(len).write(node);
            self.nodes.set_len(len + 1);
        }
        id
    }

    /// Link and append an element node AND its first text child in one shot
    /// (1 capacity check, 2 sequential writes, zero parent-reload for the text child).
    #[inline(always)]
    pub(crate) fn push_elem_and_text(
        &mut self,
        parent: u32,
        mut elem: CompactNode,
        text_start: u32,
        text_end: u32,
    ) -> u32 {
        let len = self.nodes.len();
        if len + 2 > self.nodes.capacity() {
            self.grow_nodes(2);
        }
        let elem_id = len as u32;
        let text_id = elem_id + 1;
        // SAFETY: `parent < len`, `prev < len` if != IDX_NONE, and `len + 2 <= capacity`.
        unsafe {
            let base = self.nodes.as_mut_ptr();
            let p = &mut *base.add(parent as usize);
            let prev = p.last_child;
            p.last_child = elem_id;
            if prev == IDX_NONE {
                p.first_child = elem_id;
            } else {
                (*base.add(prev as usize)).next_sibling = elem_id;
            }
            p.flags |= FLAG_HAS_CONTENT_CHILD;
            elem.parent = parent;
            elem.prev_sibling = prev;
            elem.first_child = text_id;
            elem.last_child = text_id;
            base.add(len).write(elem);
            base.add(len + 1).write(CompactNode {
                kind: KIND_TEXT,
                flags: 0,
                ns_id: NS_NONE,
                parent: elem_id,
                first_child: IDX_NONE,
                last_child: IDX_NONE,
                next_sibling: IDX_NONE,
                prev_sibling: IDX_NONE,
                byte_pos: text_start,
                byte_end_pos: text_end,
                aux1: 0,
                aux2: 0,
            });
            self.nodes.set_len(len + 2);
        }
        elem_id
    }

    /// Look up or materialize the `NodeKind<'a>` for a single node index `idx`.
    #[inline]
    pub(crate) fn get_node_kind(&self, input: &'a str, idx: usize) -> Option<&NodeKind<'a>> {
        if idx >= self.nodes.len() {
            return None;
        }
        let cache = self.view_cache.get_or_init(|| {
            let mut v = Vec::with_capacity(self.nodes.len());
            v.resize_with(self.nodes.len(), OnceLock::new);
            v.into_boxed_slice()
        });
        let entry: &NodeKind<'static> = cache[idx].get_or_init(|| {
            let kind: NodeKind<'a> = self.materialize_node_kind(input, idx);
            // SAFETY: `NodeKind<'a>` and `NodeKind<'static>` have identical
            // memory layout. Any borrowed slices inside `kind` live for `'a`,
            // which outlives `self`; `Drop` of `Cow::Borrowed` does not read
            // the referent, and we only ever hand out `&NodeKind<'a>` below.
            unsafe { std::mem::transmute::<NodeKind<'a>, NodeKind<'static>>(kind) }
        });
        // SAFETY: re-narrow the lifetime back to `'a` before exposing to callers.
        Some(unsafe { std::mem::transmute::<&NodeKind<'static>, &NodeKind<'a>>(entry) })
    }

    /// Short-lived view for namespace repair. Even imported and edited
    /// strings borrow from the tree. Never store this view in the node cache.
    pub(crate) fn serialization_view<'s>(&'s self, input: &'s str, idx: usize) -> NodeKind<'s> {
        let n = self.nodes[idx];
        let uri = |id: u16| {
            self.namespaces
                .get(id as usize)
                .map(|s| Cow::Borrowed(s.as_ref()))
        };
        match n.kind {
            KIND_ELEMENT => {
                let owned = &self.owned_strings;
                let edit = self.edit_str();
                let attributes = self
                    .elem_attrs(n)
                    .iter()
                    .map(|a| Attribute {
                        name: QName {
                            namespace_uri: uri(a.ns_id()),
                            prefix: a.prefix_in(input, owned, edit).map(Cow::Borrowed),
                            local_name: Cow::Borrowed(a.local_name_in(input, owned, edit)),
                        },
                        value: Cow::Borrowed(a.value_str(input, owned, edit)),
                    })
                    .collect();
                let namespace_declarations = self
                    .elem_ns_decls(idx as u32, n)
                    .iter()
                    .map(|d| {
                        (
                            Cow::Borrowed(d.prefix_in(input, owned)),
                            uri(d.ns_id).unwrap_or(Cow::Borrowed("")),
                        )
                    })
                    .collect();
                NodeKind::Element(Element {
                    name: QName {
                        namespace_uri: uri(n.ns_id),
                        prefix: self.elem_prefix(n, input).map(Cow::Borrowed),
                        local_name: Cow::Borrowed(self.elem_local_name(n, input)),
                    },
                    attributes,
                    namespace_declarations,
                })
            }
            KIND_TEXT => NodeKind::Text(Cow::Borrowed(self.text_str(n, input))),
            KIND_CDATA => NodeKind::CData(Cow::Borrowed(self.text_str(n, input))),
            KIND_COMMENT => NodeKind::Comment(Cow::Borrowed(self.text_str(n, input))),
            KIND_PI => NodeKind::ProcessingInstruction(ProcessingInstruction {
                target: Cow::Borrowed(self.pi_target_str(n, input)),
                data: self.pi_data_str(n, input).map(Cow::Borrowed),
            }),
            // Document and virtual attribute nodes have no serialized payload.
            _ => NodeKind::Document,
        }
    }

    /// Materialize one `CompactNode` into a full [`NodeKind<'a>`].
    pub(crate) fn materialize_node_kind(&self, input: &'a str, idx: usize) -> NodeKind<'a> {
        let node = self.nodes[idx];
        match node.kind {
            KIND_DOCUMENT => NodeKind::Document,
            KIND_ELEMENT => {
                let (prefix, local_name) = if (node.flags & FLAG_NAME_OWNED) == 0 {
                    let start = node.elem_name_start();
                    let raw = &input[start..start + node.elem_name_len()];
                    let colon = node.elem_colon_off();
                    if colon == COLON_NONE {
                        (None, Cow::Borrowed(raw))
                    } else {
                        (
                            Some(Cow::Borrowed(&raw[..colon as usize])),
                            Cow::Borrowed(&raw[colon as usize + 1..]),
                        )
                    }
                } else {
                    (
                        self.elem_prefix(node, input)
                            .map(|s| Cow::Owned(s.to_string())),
                        Cow::Owned(self.elem_local_name(node, input).to_string()),
                    )
                };
                let name = QName {
                    namespace_uri: self.ns_uri_cow(node.ns_id),
                    prefix,
                    local_name,
                };
                let compact_attrs = self.elem_attrs(node);
                let mut attributes = Vec::with_capacity(compact_attrs.len());
                for &a in compact_attrs {
                    let (apfx, alocal) = if (a.name_start & ATTR_NAME_OWNED_BIT) == 0 {
                        (
                            a.prefix(input).map(Cow::Borrowed),
                            Cow::Borrowed(a.local_name(input)),
                        )
                    } else {
                        (
                            a.prefix_in(input, &self.owned_strings, self.edit_str())
                                .map(|s| Cow::Owned(s.to_string())),
                            Cow::Owned(
                                a.local_name_in(input, &self.owned_strings, self.edit_str())
                                    .to_string(),
                            ),
                        )
                    };
                    attributes.push(Attribute {
                        name: QName {
                            namespace_uri: self.ns_uri_cow(a.ns_id()),
                            prefix: apfx,
                            local_name: alocal,
                        },
                        value: a.value_cow(input, &self.owned_strings, self.edit_str()),
                    });
                }
                let compact_decls = self.elem_ns_decls(idx as u32, node);
                let mut namespace_declarations = Vec::with_capacity(compact_decls.len());
                for &d in compact_decls {
                    let uri = if d.ns_id == NS_NONE {
                        Cow::Borrowed("")
                    } else {
                        self.namespaces[d.ns_id as usize].clone()
                    };
                    let pfx = if d.prefix_len == 0 {
                        Cow::Borrowed("")
                    } else if (d.prefix_start & NS_PREFIX_OWNED_BIT) == 0 {
                        Cow::Borrowed(d.prefix(input))
                    } else {
                        Cow::Owned(d.prefix_in(input, &self.owned_strings).to_string())
                    };
                    namespace_declarations.push((pfx, uri));
                }
                NodeKind::Element(Element {
                    name,
                    attributes,
                    namespace_declarations,
                })
            }
            KIND_TEXT => NodeKind::Text(self.materialize_text_cow(node, input)),
            KIND_CDATA => NodeKind::CData(self.materialize_text_cow(node, input)),
            KIND_COMMENT => NodeKind::Comment(self.materialize_text_cow(node, input)),
            KIND_PI => {
                let target = if (node.flags & FLAG_NAME_OWNED) == 0 {
                    let ts = node.byte_pos as usize + 2;
                    Cow::Borrowed(&input[ts..ts + node.aux2 as usize])
                } else {
                    Cow::Owned(self.pi_target_str(node, input).to_string())
                };
                let data = if (node.flags & FLAG_PI_HAS_DATA) != 0 {
                    let (ds, dl) = self.pi_data[node.aux1 as usize];
                    let start = (ds & !PI_DATA_OWNED_BIT) as usize;
                    let len = dl as usize;
                    if (ds & PI_DATA_OWNED_BIT) == 0 {
                        Some(Cow::Borrowed(&input[start..start + len]))
                    } else {
                        Some(Cow::Owned(
                            self.owned_strings[start..start + len].to_string(),
                        ))
                    }
                } else {
                    None
                };
                NodeKind::ProcessingInstruction(ProcessingInstruction { target, data })
            }
            KIND_ATTRIBUTE => {
                let a = self.attrs[node.aux1 as usize];
                let (apfx, alocal) = if (a.name_start & ATTR_NAME_OWNED_BIT) == 0 {
                    (
                        a.prefix(input).map(Cow::Borrowed),
                        Cow::Borrowed(a.local_name(input)),
                    )
                } else {
                    (
                        a.prefix_in(input, &self.owned_strings, self.edit_str())
                            .map(|s| Cow::Owned(s.to_string())),
                        Cow::Owned(
                            a.local_name_in(input, &self.owned_strings, self.edit_str())
                                .to_string(),
                        ),
                    )
                };
                let qname = QName {
                    namespace_uri: self.ns_uri_cow(a.ns_id()),
                    prefix: apfx,
                    local_name: alocal,
                };
                NodeKind::Attribute(
                    qname,
                    a.value_cow(input, &self.owned_strings, self.edit_str()),
                )
            }
            _ => NodeKind::Document,
        }
    }

    #[inline]
    fn materialize_text_cow(&self, node: CompactNode, input: &'a str) -> Cow<'a, str> {
        if (node.flags & FLAG_OWNED_STR) != 0 {
            let start = node.aux1 as usize;
            let len = node.aux2 as usize;
            Cow::Owned(self.owned_strings[start..start + len].to_string())
        } else if node.kind == KIND_TEXT {
            Cow::Borrowed(&input[node.byte_pos as usize..node.byte_end_pos as usize])
        } else if node.kind == KIND_CDATA {
            Cow::Borrowed(&input[node.byte_pos as usize + 9..node.byte_end_pos as usize - 3])
        } else {
            Cow::Borrowed(&input[node.byte_pos as usize + 4..node.byte_end_pos as usize - 3])
        }
    }

    /// Convert the entire compact tree into a mutable `Vec<NodeData<'a>>`
    /// preserving every `NodeId` 1-for-1.
    pub(crate) fn into_mutable(self, input: &'a str) -> Vec<NodeData<'a>> {
        let mut out = Vec::with_capacity(self.nodes.len());
        for i in 0..self.nodes.len() {
            let cn = self.nodes[i];
            let kind = self.materialize_node_kind(input, i);
            let to_opt = |v: u32| {
                if v == IDX_NONE {
                    OptNodeId::NONE
                } else {
                    OptNodeId::some(NodeId(v as usize))
                }
            };
            let (byte_pos, byte_end_pos) = if self.has_source_ranges {
                (cn.byte_pos as usize, cn.byte_end_pos as usize)
            } else {
                (0, 0)
            };
            out.push(NodeData {
                kind,
                parent: to_opt(cn.parent),
                first_child: to_opt(cn.first_child),
                last_child: to_opt(cn.last_child),
                next_sibling: to_opt(cn.next_sibling),
                prev_sibling: to_opt(cn.prev_sibling),
                byte_pos,
                byte_end_pos,
            });
        }
        out
    }
}

// ─── Fast direct-to-compact-arena parser ────────────────────────

/// Inline fast byte-slice equality for equal-length slices, avoiding libc
/// `memcmp` PLT calls for the 2-32 byte tag names and prefixes common in SAML.
#[inline(always)]
fn eq_same_len(a: &[u8], b: &[u8]) -> bool {
    debug_assert_eq!(a.len(), b.len());
    let len = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    // SAFETY: both slices have length `len`, so every unaligned read stays
    // strictly within `0..len`.
    unsafe {
        if len <= 32 {
            if len >= 16 {
                return (pa as *const u128).read_unaligned()
                    == (pb as *const u128).read_unaligned()
                    && (pa.add(len - 16) as *const u128).read_unaligned()
                        == (pb.add(len - 16) as *const u128).read_unaligned();
            }
            if len >= 8 {
                return (pa as *const u64).read_unaligned() == (pb as *const u64).read_unaligned()
                    && (pa.add(len - 8) as *const u64).read_unaligned()
                        == (pb.add(len - 8) as *const u64).read_unaligned();
            }
            if len >= 4 {
                return (pa as *const u32).read_unaligned() == (pb as *const u32).read_unaligned()
                    && (pa.add(len - 4) as *const u32).read_unaligned()
                        == (pb.add(len - 4) as *const u32).read_unaligned();
            }
            if len >= 2 {
                return (pa as *const u16).read_unaligned() == (pb as *const u16).read_unaligned()
                    && *pa.add(len - 1) == *pb.add(len - 1);
            }
            return len == 0 || *pa == *pb;
        }
    }
    a == b
}

/// 16-byte open-element frame stored as two `u64` words to eliminate Intel
/// store-to-load forwarding stalls.
#[repr(C)]
#[derive(Clone, Copy)]
struct CompactOpen {
    /// Low 32 bits = `node_id`, high 32 bits = `parent_id`.
    id_parent: u64,
    /// Low 32 bits = `name_start`, bits 32..48 = `name_len`, bit 63 = `pushed_ns`.
    name_meta: u64,
}

const OPEN_NS_BIT_64: u64 = 1u64 << 63;

impl CompactOpen {
    const ZERO: Self = CompactOpen {
        id_parent: 0,
        name_meta: 0,
    };

    #[inline(always)]
    fn node_id(self) -> u32 {
        self.id_parent as u32
    }

    #[inline(always)]
    fn parent_id(self) -> u32 {
        (self.id_parent >> 32) as u32
    }

    #[inline(always)]
    fn name_start(self) -> usize {
        (self.name_meta as u32) as usize
    }

    #[inline(always)]
    fn name_len(self) -> usize {
        ((self.name_meta >> 32) & 0xFFFF) as usize
    }

    #[inline(always)]
    fn pushed_ns(self) -> bool {
        (self.name_meta as i64) < 0
    }
}

struct InlineStack<T: Copy, const N: usize> {
    inline: [T; N],
    len: usize,
    overflow: Vec<T>,
}

impl<T: Copy, const N: usize> InlineStack<T, N> {
    #[inline(always)]
    fn new(default: T) -> Self {
        InlineStack {
            inline: [default; N],
            len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline(always)]
    fn push(&mut self, val: T) {
        if self.len < N {
            self.inline[self.len] = val;
            self.len += 1;
        } else {
            self.push_overflow(val);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_overflow(&mut self, val: T) {
        self.overflow.push(val);
        self.len += 1;
    }

    #[inline(always)]
    fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        if self.len <= N {
            self.len -= 1;
            Some(self.inline[self.len])
        } else {
            self.pop_overflow()
        }
    }

    #[cold]
    #[inline(never)]
    fn pop_overflow(&mut self) -> Option<T> {
        self.len -= 1;
        self.overflow.pop()
    }
}

impl InlineStack<CompactOpen, 16> {
    #[inline(always)]
    fn push_open(
        &mut self,
        node_id: u32,
        parent_id: u32,
        name_start: u32,
        name_len: u16,
        pushed_ns: bool,
    ) {
        let id_parent = (node_id as u64) | ((parent_id as u64) << 32);
        let name_meta = (name_start as u64)
            | ((name_len as u64) << 32)
            | if pushed_ns { OPEN_NS_BIT_64 } else { 0 };
        let len = self.len;
        if len < 16 {
            let slot = &mut self.inline[len];
            slot.id_parent = id_parent;
            slot.name_meta = name_meta;
            self.len = len + 1;
        } else {
            self.push_overflow(CompactOpen {
                id_parent,
                name_meta,
            });
        }
    }
}

#[derive(Clone, Copy)]
struct NsBinding<'a> {
    prefix: &'a [u8],
    ns_id: u16,
}

impl<'a> NsBinding<'a> {
    const EMPTY: Self = NsBinding {
        prefix: b"",
        ns_id: NS_NONE,
    };
}

/// Outcome of attempting a compact parse: either a finished `Document`, a real
/// XML error, or `Overflow` (input/table exceeded compact bounds, signaling the
/// caller to re-parse with the unbounded mutable DOM builder).
#[allow(clippy::large_enum_variant)]
pub(crate) enum CompactOutcome<'a> {
    Ok(Document<'a>),
    Err(XmlError),
    Overflow,
}

#[derive(Clone, Copy)]
enum FastErr {
    Xml,
    Overflow,
}

struct CompactParser<'a> {
    cursor: Cursor<'a>,
    tree: CompactTree<'a>,
    xml_declaration: Option<XmlDeclaration<'a>>,
    doctype: Option<Cow<'a, str>>,
    ns_aware: bool,
    max_depth: u32,
    forbid_dtd: bool,
    forbid_entities: bool,
    seen_doctype: bool,
    entities: EntityMap,
    entity_cache: EntityCache,
    entity_budget: usize,
    /// Current parent node id (`0` = Document root when `open` is empty).
    cur_parent: u32,
    /// Open element stack (inline for depth <= 16 -> 0 heap allocs on SAML).
    open: InlineStack<CompactOpen, 16>,
    /// Compact namespace bindings stack (inline for <= 16 bindings -> 0 heap allocs!).
    ns_bindings: InlineStack<NsBinding<'a>, 16>,
    ns_scope_marks: InlineStack<u32, 16>,
    default_ns_id: u16,
    default_ns_stack: InlineStack<u16, 16>,
    /// 1-entry MRU prefix cache: `(prefix_bytes, ns_id)` (byte slice avoids UTF-8 boundary checks!).
    cache_prefix: &'a [u8],
    cache_ns_id: u16,
    last_error: Option<XmlError>,
}

impl<'a> CompactParser<'a> {
    #[cold]
    #[inline(never)]
    fn fail<T>(&mut self, err: XmlError) -> Result<T, FastErr> {
        self.last_error = Some(err);
        Err(FastErr::Xml)
    }

    #[cold]
    #[inline(never)]
    fn fail_parse<T>(&mut self, msg: &str) -> Result<T, FastErr> {
        let err = XmlError::parse(msg, self.cursor.line(), self.cursor.column());
        self.last_error = Some(err);
        Err(FastErr::Xml)
    }

    #[cold]
    #[inline(never)]
    fn fail_wf<T>(&mut self, msg: &str) -> Result<T, FastErr> {
        let err = XmlError::well_formedness(msg, self.cursor.line(), self.cursor.column());
        self.last_error = Some(err);
        Err(FastErr::Xml)
    }

    #[cold]
    #[inline(never)]
    fn fail_eof<T>(&mut self) -> Result<T, FastErr> {
        self.last_error = Some(XmlError::UnexpectedEof);
        Err(FastErr::Xml)
    }

    /// Clear `tree.compact_serializable` when a leniently accepted element or
    /// attribute QName is not a valid Namespaces in XML 1.0 QName: leading
    /// colon (`:foo`), trailing colon (`foo:`), multiple colons (`a:b:c`), or
    /// a local part whose first character is a `NameChar` but not an
    /// `NCNameStartChar` (e.g. `xml:-s`, `p:0`, `p:.a`, `p:·a`).
    /// This ensures both `to_xml()` and C14N route through the full
    /// NCName-sanitizing / namespace-reconciling path (ADR 0015).
    #[inline(always)]
    fn mark_if_anomalous_qname(&mut self, bytes: &[u8], start: usize, len: usize, colon_off: u16) {
        if colon_off == COLON_NONE {
            if len > 0 && (bytes[start] == b':' || bytes[start + len - 1] == b':') {
                self.tree.compact_serializable = false;
            }
        } else {
            let local_start = start + colon_off as usize + 1;
            if local_start >= start + len {
                self.tree.compact_serializable = false;
                return;
            }
            let first = bytes[local_start];
            let local_start_ok = if first < 0x80 {
                (first | 0x20).wrapping_sub(b'a') < 26 || first == b'_'
            } else {
                self.cursor.input[local_start..]
                    .chars()
                    .next()
                    .is_some_and(crate::writer::is_ncname_start_char)
            };
            if !local_start_ok
                || crate::simd::find_byte(&bytes[local_start + 1..start + len], b':').is_some()
            {
                self.tree.compact_serializable = false;
            }
        }
    }

    #[inline(always)]
    fn current_parent(&self) -> u32 {
        self.cur_parent
    }

    #[inline(always)]
    fn resolve_prefix(&mut self, pb: &'a [u8], err_pos: usize) -> Result<u16, FastErr> {
        let cb = self.cache_prefix;
        if pb.len() == cb.len() && !cb.is_empty() && eq_same_len(pb, cb) {
            return Ok(self.cache_ns_id);
        }
        self.resolve_prefix_miss(pb, err_pos, true)
    }

    #[inline(always)]
    fn resolve_attr_prefix(&mut self, pb: &'a [u8], err_pos: usize) -> Result<u16, FastErr> {
        let cb = self.cache_prefix;
        if pb.len() == cb.len() && !cb.is_empty() && eq_same_len(pb, cb) {
            return Ok(self.cache_ns_id);
        }
        self.resolve_prefix_miss(pb, err_pos, false)
    }

    #[inline(never)]
    fn resolve_prefix_miss(
        &mut self,
        pb: &'a [u8],
        err_pos: usize,
        update_cache: bool,
    ) -> Result<u16, FastErr> {
        let len = self.ns_bindings.len();
        if len > 16 {
            for b in self.ns_bindings.overflow.iter().rev() {
                if b.prefix.len() == pb.len() && eq_same_len(b.prefix, pb) {
                    if update_cache {
                        self.cache_prefix = pb;
                        self.cache_ns_id = b.ns_id;
                    }
                    return Ok(b.ns_id);
                }
            }
            for i in (0..16).rev() {
                let b = self.ns_bindings.inline[i];
                if b.prefix.len() == pb.len() && eq_same_len(b.prefix, pb) {
                    if update_cache {
                        self.cache_prefix = pb;
                        self.cache_ns_id = b.ns_id;
                    }
                    return Ok(b.ns_id);
                }
            }
        } else {
            for i in (0..len).rev() {
                let b = self.ns_bindings.inline[i];
                if b.prefix.len() == pb.len() && eq_same_len(b.prefix, pb) {
                    if update_cache {
                        self.cache_prefix = pb;
                        self.cache_ns_id = b.ns_id;
                    }
                    return Ok(b.ns_id);
                }
            }
        }
        if pb == b"xml" {
            let id = self
                .tree
                .intern_namespace(Cow::Borrowed(XML_NAMESPACE))
                .ok_or(FastErr::Overflow)?;
            if update_cache {
                self.cache_prefix = pb;
                self.cache_ns_id = id;
            }
            return Ok(id);
        }
        if pb == b"xmlns" {
            // An element or attribute with the reserved `xmlns:` prefix must
            // go through namespace reconciliation (ADR 0015 / ADR 0017) rather
            // than the raw compact serialization / C14N fast path.
            self.tree.compact_serializable = false;
            let id = self
                .tree
                .intern_namespace(Cow::Borrowed(XMLNS_NAMESPACE))
                .ok_or(FastErr::Overflow)?;
            if update_cache {
                self.cache_prefix = pb;
                self.cache_ns_id = id;
            }
            return Ok(id);
        }
        self.cursor.pos = err_pos;
        let pfx_str = std::str::from_utf8(pb).unwrap_or("");
        let err = XmlError::namespace(
            format!("Undeclared namespace prefix: {}", pfx_str),
            self.cursor.line(),
            self.cursor.column(),
        );
        self.fail(err)
    }

    #[inline(always)]
    fn pop_ns_scope(&mut self) {
        let Some(mark) = self.ns_scope_marks.pop() else {
            return;
        };
        let mark = mark as usize;
        let old_len = self.ns_bindings.len();
        let cb = self.cache_prefix;
        if !cb.is_empty() {
            let mut invalidated = false;
            for i in mark..old_len {
                let b = if i < 16 {
                    self.ns_bindings.inline[i]
                } else {
                    self.ns_bindings.overflow[i - 16]
                };
                if b.prefix.len() == cb.len() && eq_same_len(b.prefix, cb) {
                    invalidated = true;
                    break;
                }
            }
            if invalidated {
                self.cache_prefix = b"";
                self.cache_ns_id = NS_NONE;
            }
        }
        self.ns_bindings.len = mark;
        if mark <= 16 {
            if !self.ns_bindings.overflow.is_empty() {
                self.ns_bindings.overflow.clear();
            }
        } else {
            self.ns_bindings.overflow.truncate(mark - 16);
        }
        self.default_ns_id = self.default_ns_stack.pop().unwrap_or(NS_NONE);
    }

    #[cold]
    #[inline(never)]
    fn handle_xmlns_compact(
        &mut self,
        attr_name: &'a str,
        attr_name_start: usize,
        attr_value: Cow<'a, str>,
        ns_decl_start: usize,
    ) -> Result<(), FastErr> {
        let input = self.cursor.input;
        if attr_name.len() == 5 {
            for d in &self.tree.ns_decls[ns_decl_start..] {
                if d.prefix_len == 0 {
                    let err = XmlError::well_formedness(
                        format!("Duplicate attribute: {}", attr_name),
                        self.cursor.line(),
                        self.cursor.column(),
                    );
                    return self.fail(err);
                }
            }
            if &*attr_value == XML_NAMESPACE || &*attr_value == XMLNS_NAMESPACE {
                let err = XmlError::namespace(
                    "Reserved namespace must not be declared as the default namespace",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            let ns_id = if attr_value.is_empty() {
                NS_NONE
            } else {
                self.tree
                    .intern_namespace(attr_value)
                    .ok_or(FastErr::Overflow)?
            };
            if self.tree.ns_decls.capacity() == 0 {
                self.tree.ns_decls.reserve(16);
            }
            self.tree.ns_decls.push(CompactNsDecl {
                prefix_start: 0,
                prefix_len: 0,
                ns_id,
                _pad: 0,
            });
            Ok(())
        } else {
            let prefix = &attr_name[6..];
            if prefix == "xmlns" {
                let err = XmlError::namespace(
                    "The prefix 'xmlns' must not be declared",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if !crate::writer::is_valid_xml_ncname(prefix) {
                let err = XmlError::namespace(
                    format!("Invalid namespace declaration name: {}", attr_name),
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if prefix == "xml" && &*attr_value != XML_NAMESPACE {
                let err = XmlError::namespace(
                    "The prefix 'xml' must not be bound to any other namespace",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if prefix != "xml" && &*attr_value == XML_NAMESPACE {
                let err = XmlError::namespace(
                    "The XML namespace must not be bound to another prefix",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if &*attr_value == XMLNS_NAMESPACE {
                let err = XmlError::namespace(
                    "The xmlns namespace must not be declared",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if attr_value.is_empty() {
                let err = XmlError::namespace(
                    format!(
                        "Namespace prefix '{}' must not be bound to an empty URI",
                        prefix
                    ),
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            for d in &self.tree.ns_decls[ns_decl_start..] {
                if d.prefix(input) == prefix {
                    let err = XmlError::well_formedness(
                        format!("Duplicate attribute: {}", attr_name),
                        self.cursor.line(),
                        self.cursor.column(),
                    );
                    return self.fail(err);
                }
            }
            let ns_id = self
                .tree
                .intern_namespace(attr_value)
                .ok_or(FastErr::Overflow)?;
            if self.tree.ns_decls.capacity() == 0 {
                self.tree
                    .ns_decls
                    .reserve((input.len() / 512).clamp(16, 128));
            }
            self.tree.ns_decls.push(CompactNsDecl {
                prefix_start: (attr_name_start + 6) as u32,
                prefix_len: prefix.len() as u32,
                ns_id,
                _pad: 0,
            });
            Ok(())
        }
    }

    /// Cold path for resolving prefixed attributes and checking duplicates when
    /// at least one attribute on the element has a namespace prefix.
    #[cold]
    #[inline(never)]
    fn resolve_and_dedup_prefixed_attrs(
        &mut self,
        attr_start: usize,
        attr_end: usize,
        byte_end: usize,
        pushed_ns: bool,
    ) -> Result<(), FastErr> {
        let input = self.cursor.input;
        let bytes = input.as_bytes();
        for i in attr_start..attr_end {
            let mut a = self.tree.attrs[i];
            let a_colon = a.colon_off();
            let a_ns_id = if self.ns_aware && a_colon != ATTR_COLON_NONE {
                let ns = a.name_start as usize;
                let pfx = &bytes[ns..ns + a_colon as usize];
                match self.resolve_attr_prefix(pfx, byte_end) {
                    Ok(id) => {
                        a.set_ns_id(id);
                        self.tree.attrs[i] = a;
                        id
                    }
                    Err(e) => {
                        if pushed_ns {
                            self.pop_ns_scope();
                        }
                        return Err(e);
                    }
                }
            } else {
                NS_NONE
            };

            let (a_loc_start, a_loc_len) = if self.ns_aware && a_colon != ATTR_COLON_NONE {
                (
                    a.name_start as usize + a_colon as usize + 1,
                    a.name_len() - a_colon as usize - 1,
                )
            } else {
                (a.name_start as usize, a.name_len())
            };

            for j in attr_start..i {
                let ex = self.tree.attrs[j];
                if ex.ns_id() == a_ns_id {
                    let ex_colon = ex.colon_off();
                    let (ex_loc_start, ex_loc_len) = if self.ns_aware && ex_colon != ATTR_COLON_NONE
                    {
                        (
                            ex.name_start as usize + ex_colon as usize + 1,
                            ex.name_len() - ex_colon as usize - 1,
                        )
                    } else {
                        (ex.name_start as usize, ex.name_len())
                    };
                    if ex_loc_len == a_loc_len
                        && eq_same_len(
                            &bytes[ex_loc_start..ex_loc_start + ex_loc_len],
                            &bytes[a_loc_start..a_loc_start + a_loc_len],
                        )
                    {
                        if pushed_ns {
                            self.pop_ns_scope();
                        }
                        self.cursor.pos = byte_end;
                        let err_qname = QName {
                            namespace_uri: self.tree.ns_uri_cow(a_ns_id),
                            prefix: if self.ns_aware && a_colon != ATTR_COLON_NONE {
                                Some(Cow::Borrowed(
                                    &input[a.name_start as usize
                                        ..a.name_start as usize + a_colon as usize],
                                ))
                            } else {
                                None
                            },
                            local_name: Cow::Borrowed(&input[a_loc_start..a_loc_start + a_loc_len]),
                        };
                        let err = XmlError::well_formedness(
                            format!("Duplicate attribute: {}", err_qname),
                            self.cursor.line(),
                            self.cursor.column(),
                        );
                        return self.fail(err);
                    }
                }
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn fail_dup_unprefixed_attr<T>(
        &mut self,
        name_start: usize,
        name_len: usize,
        byte_end: usize,
        pushed_ns: bool,
    ) -> Result<T, FastErr> {
        if pushed_ns {
            self.pop_ns_scope();
        }
        self.cursor.pos = byte_end;
        let name = &self.cursor.input[name_start..name_start + name_len];
        let err = XmlError::well_formedness(
            format!("Duplicate attribute: {}", name),
            self.cursor.line(),
            self.cursor.column(),
        );
        self.fail(err)
    }

    #[inline(always)]
    fn scan_start_element_generic(&mut self) -> Result<(), FastErr> {
        let mut pos = self.cursor.pos;
        let res = self.scan_start_element_impl_generic(&mut pos);
        self.cursor.pos = pos;
        res
    }

    #[cold]
    #[inline(never)]
    fn scan_end_element_slow(&mut self, open: CompactOpen) -> Result<(), FastErr> {
        if let Err(e) = self.cursor.expect("</") {
            return self.fail(e);
        }
        let end_tag_name = match parse_name(&mut self.cursor) {
            Ok(n) => n,
            Err(e) => return self.fail(e),
        };
        self.cursor.skip_whitespace();
        if let Err(e) = self.cursor.expect(">") {
            return self.fail(e);
        }
        let exp_start = open.name_start();
        let expected = &self.cursor.input[exp_start..exp_start + open.name_len()];
        if &*end_tag_name != expected {
            let err = XmlError::well_formedness(
                format!(
                    "Mismatched end tag: expected </{}>, found </{}>",
                    expected, end_tag_name
                ),
                self.cursor.line(),
                self.cursor.column(),
            );
            return self.fail(err);
        }
        self.tree.nodes[open.node_id() as usize].byte_end_pos = self.cursor.pos as u32;
        if open.pushed_ns() {
            self.pop_ns_scope();
        }
        Ok(())
    }

    /// Slow text path (entities `&`, `\r`, `]`, or non-ASCII): resumes directly
    /// at `first_clean_end` (skipping the already-verified clean ASCII prefix
    /// `first_start..first_clean_end`), handles predefined entities inline, and
    /// appends into `self.tree.owned_strings` with ZERO per-node allocation.
    #[inline(never)]
    fn scan_text_slow(
        &mut self,
        first_start: usize,
        first_clean_end: usize,
    ) -> Result<(), FastErr> {
        let mut mode: u8 = if first_clean_end > first_start { 1 } else { 0 };
        let mut node_start: usize = first_start;
        let mut owned_start: usize = 0;
        self.cursor.pos = first_clean_end;
        let mut skip_first_scan = true;

        loop {
            let bytes = self.cursor.input.as_bytes();
            if !skip_first_scan {
                if self.cursor.pos >= bytes.len() {
                    return self.fail_eof();
                }
                let scan_start = self.cursor.pos;
                let (adv, is_lt) = crate::simd::scan_content_clean(&bytes[scan_start..]);
                let i = scan_start + adv;
                if adv > 0 {
                    match mode {
                        0 => {
                            mode = 1;
                            node_start = scan_start;
                        }
                        1 => {}
                        _ => {
                            self.tree
                                .owned_strings
                                .push_str(&self.cursor.input[scan_start..i]);
                        }
                    }
                    self.cursor.pos = i;
                }
                if is_lt {
                    // `bytes[self.cursor.pos] == b'<'` is guaranteed!
                    let end = self.cursor.pos;
                    match mode {
                        1 if node_start < end => {
                            let parent = self.current_parent();
                            self.tree.push_child(
                                parent,
                                CompactNode {
                                    kind: KIND_TEXT,
                                    flags: 0,
                                    ns_id: NS_NONE,
                                    parent: IDX_NONE,
                                    first_child: IDX_NONE,
                                    last_child: IDX_NONE,
                                    next_sibling: IDX_NONE,
                                    prev_sibling: IDX_NONE,
                                    byte_pos: node_start as u32,
                                    byte_end_pos: end as u32,
                                    aux1: 0,
                                    aux2: 0,
                                },
                            );
                        }
                        2 => {
                            let owned_end = self.tree.owned_strings.len();
                            if owned_end > owned_start {
                                if owned_end >= OWNED_STR_LIMIT {
                                    return Err(FastErr::Overflow);
                                }
                                let parent = self.current_parent();
                                self.tree.push_child(
                                    parent,
                                    CompactNode {
                                        kind: KIND_TEXT,
                                        flags: FLAG_OWNED_STR,
                                        ns_id: NS_NONE,
                                        parent: IDX_NONE,
                                        first_child: IDX_NONE,
                                        last_child: IDX_NONE,
                                        next_sibling: IDX_NONE,
                                        prev_sibling: IDX_NONE,
                                        byte_pos: node_start as u32,
                                        byte_end_pos: end as u32,
                                        aux1: owned_start as u32,
                                        aux2: (owned_end - owned_start) as u32,
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                    return Ok(());
                }
            }
            skip_first_scan = false;

            if self.cursor.pos >= bytes.len() {
                return self.fail_eof();
            }

            match bytes[self.cursor.pos] {
                b'<' => {
                    let end = self.cursor.pos;
                    match mode {
                        1 if node_start < end => {
                            let parent = self.current_parent();
                            self.tree.push_child(
                                parent,
                                CompactNode {
                                    kind: KIND_TEXT,
                                    flags: 0,
                                    ns_id: NS_NONE,
                                    parent: IDX_NONE,
                                    first_child: IDX_NONE,
                                    last_child: IDX_NONE,
                                    next_sibling: IDX_NONE,
                                    prev_sibling: IDX_NONE,
                                    byte_pos: node_start as u32,
                                    byte_end_pos: end as u32,
                                    aux1: 0,
                                    aux2: 0,
                                },
                            );
                        }
                        2 => {
                            let owned_end = self.tree.owned_strings.len();
                            if owned_end > owned_start {
                                if owned_end >= OWNED_STR_LIMIT {
                                    return Err(FastErr::Overflow);
                                }
                                let parent = self.current_parent();
                                self.tree.push_child(
                                    parent,
                                    CompactNode {
                                        kind: KIND_TEXT,
                                        flags: FLAG_OWNED_STR,
                                        ns_id: NS_NONE,
                                        parent: IDX_NONE,
                                        first_child: IDX_NONE,
                                        last_child: IDX_NONE,
                                        next_sibling: IDX_NONE,
                                        prev_sibling: IDX_NONE,
                                        byte_pos: node_start as u32,
                                        byte_end_pos: end as u32,
                                        aux1: owned_start as u32,
                                        aux2: (owned_end - owned_start) as u32,
                                    },
                                );
                            }
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                b'&' => {
                    let before_pos = self.cursor.pos;
                    if mode == 0 {
                        mode = 2;
                        node_start = before_pos;
                        self.tree.ensure_owned_capacity(bytes.len() / 16);
                        owned_start = self.tree.owned_strings.len();
                    } else if mode == 1 {
                        mode = 2;
                        self.tree.ensure_owned_capacity(bytes.len() / 16);
                        owned_start = self.tree.owned_strings.len();
                        self.tree
                            .owned_strings
                            .push_str(&self.cursor.input[node_start..before_pos]);
                    }
                    let rem = &bytes[before_pos + 1..];
                    if rem.len() >= 3 {
                        match rem[0] {
                            b'a' if rem.starts_with(b"amp;") => {
                                self.cursor.pos = before_pos + 5;
                                self.tree.owned_strings.push('&');
                                continue;
                            }
                            b'l' if rem.starts_with(b"lt;") => {
                                self.cursor.pos = before_pos + 4;
                                self.tree.owned_strings.push('<');
                                continue;
                            }
                            b'g' if rem.starts_with(b"gt;") => {
                                self.cursor.pos = before_pos + 4;
                                self.tree.owned_strings.push('>');
                                continue;
                            }
                            b'q' if rem.starts_with(b"quot;") => {
                                self.cursor.pos = before_pos + 6;
                                self.tree.owned_strings.push('"');
                                continue;
                            }
                            b'a' if rem.starts_with(b"apos;") => {
                                self.cursor.pos = before_pos + 6;
                                self.tree.owned_strings.push('\'');
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Err(e) = parse_reference_into(
                        &mut self.cursor,
                        &self.entities,
                        &mut self.entity_cache,
                        &mut self.entity_budget,
                        &mut self.tree.owned_strings,
                    ) {
                        return self.fail(e);
                    }
                }
                b'\r' => {
                    let before_pos = self.cursor.pos;
                    self.cursor.pos += 1;
                    if self.cursor.peek_byte() == Some(b'\n') {
                        self.cursor.pos += 1;
                    }
                    if mode == 0 {
                        mode = 2;
                        node_start = before_pos;
                        self.tree.ensure_owned_capacity(bytes.len() / 16);
                        owned_start = self.tree.owned_strings.len();
                    } else if mode == 1 {
                        mode = 2;
                        self.tree.ensure_owned_capacity(bytes.len() / 16);
                        owned_start = self.tree.owned_strings.len();
                        self.tree
                            .owned_strings
                            .push_str(&self.cursor.input[node_start..before_pos]);
                    }
                    self.tree.owned_strings.push('\n');
                }
                b']' => {
                    if self.cursor.starts_with("]]>") {
                        return self.fail_wf("']]>' not allowed in element content");
                    }
                    match mode {
                        0 => {
                            mode = 1;
                            node_start = self.cursor.pos;
                        }
                        1 => {}
                        _ => self.tree.owned_strings.push(']'),
                    }
                    self.cursor.pos += 1;
                }
                _ => {
                    let Some(tail) = self.cursor.input.get(self.cursor.pos..) else {
                        return self.fail_wf(
                            "Parser stopped at a non-character boundary while scanning text",
                        );
                    };
                    let Some(ch) = tail.chars().next() else {
                        return self.fail_eof();
                    };
                    if !is_xml_char(ch) {
                        self.cursor.pos = node_start;
                        let msg = format!("Invalid XML character U+{:04X}", ch as u32);
                        return self.fail_wf(&msg);
                    }
                    let before_pos = self.cursor.pos;
                    self.cursor.pos += ch.len_utf8();
                    match mode {
                        0 => {
                            mode = 1;
                            node_start = before_pos;
                        }
                        1 => {}
                        _ => self.tree.owned_strings.push(ch),
                    }
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn scan_comment(&mut self) -> Result<(), FastErr> {
        let start = self.cursor.pos;
        let content = match parse_comment(&mut self.cursor) {
            Ok(c) => c,
            Err(e) => return self.fail(e),
        };
        let end = self.cursor.pos;
        let (a1, a2, flags) = match content {
            Cow::Borrowed(_) => (0u32, 0u32, 0u8),
            Cow::Owned(s) => {
                self.tree.ensure_owned_capacity(256);
                let off = self.tree.owned_strings.len();
                if off.saturating_add(s.len()) >= OWNED_STR_LIMIT {
                    return Err(FastErr::Overflow);
                }
                self.tree.owned_strings.push_str(&s);
                (off as u32, s.len() as u32, FLAG_OWNED_STR)
            }
        };
        let parent = self.current_parent();
        self.tree.present_misc_kinds |= 1;
        self.tree.push_child(
            parent,
            CompactNode {
                kind: KIND_COMMENT,
                flags,
                ns_id: NS_NONE,
                parent: IDX_NONE,
                first_child: IDX_NONE,
                last_child: IDX_NONE,
                next_sibling: IDX_NONE,
                prev_sibling: IDX_NONE,
                byte_pos: start as u32,
                byte_end_pos: end as u32,
                aux1: a1,
                aux2: a2,
            },
        );
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn scan_cdata(&mut self) -> Result<(), FastErr> {
        let start = self.cursor.pos;
        let content = match parse_cdata(&mut self.cursor) {
            Ok(c) => c,
            Err(e) => return self.fail(e),
        };
        let end = self.cursor.pos;
        let (a1, a2, flags) = match content {
            Cow::Borrowed(_) => (0u32, 0u32, 0u8),
            Cow::Owned(s) => {
                self.tree.ensure_owned_capacity(256);
                let off = self.tree.owned_strings.len();
                if off.saturating_add(s.len()) >= OWNED_STR_LIMIT {
                    return Err(FastErr::Overflow);
                }
                self.tree.owned_strings.push_str(&s);
                (off as u32, s.len() as u32, FLAG_OWNED_STR)
            }
        };
        let parent = self.current_parent();
        self.tree.present_misc_kinds |= 2;
        self.tree.push_child(
            parent,
            CompactNode {
                kind: KIND_CDATA,
                flags,
                ns_id: NS_NONE,
                parent: IDX_NONE,
                first_child: IDX_NONE,
                last_child: IDX_NONE,
                next_sibling: IDX_NONE,
                prev_sibling: IDX_NONE,
                byte_pos: start as u32,
                byte_end_pos: end as u32,
                aux1: a1,
                aux2: a2,
            },
        );
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn scan_pi(&mut self) -> Result<(), FastErr> {
        let start = self.cursor.pos;
        let pi = match parse_pi(&mut self.cursor) {
            Ok(p) => p,
            Err(e) => return self.fail(e),
        };
        let end = self.cursor.pos;
        let base = self.cursor.input.as_ptr() as usize;
        let tl = match pi.target {
            Cow::Borrowed(s) => {
                // Per Namespaces in XML 1.0 §6, PI targets must be NCNames
                // (no `:`). If a colon-bearing target was leniently accepted,
                // force the reconciling serializer / C14N path so target
                // sanitization stays consistent across compact and mutable DOMs.
                if crate::simd::find_byte(s.as_bytes(), b':').is_some() {
                    self.tree.compact_serializable = false;
                }
                s.len() as u32
            }
            Cow::Owned(_) => return Err(FastErr::Overflow),
        };
        let (flags, a1) = match pi.data {
            Some(Cow::Borrowed(s)) => {
                let idx = self.tree.pi_data.len() as u32;
                self.tree
                    .pi_data
                    .push(((s.as_ptr() as usize - base) as u32, s.len() as u32));
                (FLAG_PI_HAS_DATA, idx)
            }
            Some(Cow::Owned(s)) => {
                self.tree.ensure_owned_capacity(256);
                let off = self.tree.owned_strings.len();
                if off.saturating_add(s.len()) >= OWNED_STR_LIMIT {
                    return Err(FastErr::Overflow);
                }
                self.tree.owned_strings.push_str(&s);
                let idx = self.tree.pi_data.len() as u32;
                self.tree
                    .pi_data
                    .push(((off as u32) | PI_DATA_OWNED_BIT, s.len() as u32));
                (FLAG_PI_HAS_DATA, idx)
            }
            None => (0u8, 0u32),
        };
        let parent = self.current_parent();
        self.tree.present_misc_kinds |= 4;
        self.tree.push_child(
            parent,
            CompactNode {
                kind: KIND_PI,
                flags,
                ns_id: NS_NONE,
                parent: IDX_NONE,
                first_child: IDX_NONE,
                last_child: IDX_NONE,
                next_sibling: IDX_NONE,
                prev_sibling: IDX_NONE,
                byte_pos: start as u32,
                byte_end_pos: end as u32,
                aux1: a1,
                aux2: tl,
            },
        );
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn scan_bang(&mut self) -> Result<(), FastErr> {
        if self.cursor.starts_with("<![CDATA[") {
            self.scan_cdata()
        } else if self.cursor.starts_with("<!--") {
            self.scan_comment()
        } else {
            self.scan_start_element_generic()
        }
    }

    fn run(&mut self) -> Result<(), FastErr> {
        // 1. Start: BOM + optional XML declaration
        self.cursor.skip_bom();
        if self.cursor.starts_with("<?xml ")
            || self.cursor.starts_with("<?xml\t")
            || self.cursor.starts_with("<?xml\r")
            || self.cursor.starts_with("<?xml\n")
        {
            match parse_xml_declaration(&mut self.cursor) {
                Ok(decl) => self.xml_declaration = Some(decl),
                Err(e) => return self.fail(e),
            }
        }

        // 2. Prolog: whitespace, comments, PIs, DOCTYPE, root start element
        loop {
            self.cursor.skip_whitespace();
            if self.cursor.is_eof() {
                return self.fail(XmlError::well_formedness(
                    "Document must have a root element",
                    0,
                    0,
                ));
            }
            let bytes = self.cursor.input.as_bytes();
            if bytes[self.cursor.pos] == b'<' {
                match bytes.get(self.cursor.pos + 1).copied() {
                    Some(b'!') => {
                        if self.cursor.starts_with("<!--") {
                            self.scan_comment()?;
                            continue;
                        }
                        if self.cursor.starts_with("<!DOCTYPE") {
                            if self.forbid_dtd {
                                return self.fail_parse(
                                    "DOCTYPE declarations are not allowed (forbid_dtd)",
                                );
                            }
                            if self.seen_doctype {
                                return self.fail_wf("Only one DOCTYPE declaration is allowed");
                            }
                            let start = self.cursor.pos;
                            if let Err(e) = parse_doctype(
                                &mut self.cursor,
                                &mut self.entities,
                                &mut self.entity_budget,
                                self.forbid_entities,
                                self.max_depth,
                            ) {
                                return self.fail(e);
                            }
                            self.seen_doctype = true;
                            self.doctype =
                                Some(Cow::Borrowed(&self.cursor.input[start..self.cursor.pos]));
                            continue;
                        }
                    }
                    Some(b'?') => {
                        self.scan_pi()?;
                        continue;
                    }
                    _ => {}
                }
                break;
            }
            return self.fail_wf("Content found outside of root element");
        }

        // 3. Root start element + Tight Content loop
        self.scan_start_element_generic()?;
        #[cfg(target_arch = "x86_64")]
        {
            #[cfg(all(
                target_feature = "avx2",
                target_feature = "bmi1",
                target_feature = "bmi2"
            ))]
            {
                // SAFETY: AVX2 + BMI1 + BMI2 enabled at compile time.
                unsafe { self.run_content_avx2()? };
            }
            #[cfg(not(all(
                target_feature = "avx2",
                target_feature = "bmi1",
                target_feature = "bmi2"
            )))]
            {
                if std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("bmi1")
                    && std::arch::is_x86_feature_detected!("bmi2")
                {
                    // SAFETY: AVX2 + BMI1 + BMI2 detected at runtime.
                    unsafe { self.run_content_avx2()? };
                } else {
                    self.run_content_generic()?;
                }
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            self.run_content_generic()?;
        }

        // 4. Trailing: whitespace, comments, PIs until EOF
        loop {
            self.cursor.skip_whitespace();
            if self.cursor.is_eof() {
                break;
            }
            if self.cursor.starts_with("<!--") {
                self.scan_comment()?;
                continue;
            }
            if self.cursor.starts_with("<?") {
                self.scan_pi()?;
                continue;
            }
            if self.cursor.starts_with("<") {
                return self.fail_wf("Only one root element is allowed");
            }
            return self.fail_wf("Content found outside of root element");
        }

        if !self.open.is_empty() {
            return self.fail_eof();
        }
        self.tree.nodes[0].byte_end_pos = self.cursor.input.len() as u32;
        Ok(())
    }
}

/// Fast ASCII name-start byte check (`A-Z`, `a-z`, `_`, `:`).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn is_ascii_name_start(b: u8) -> bool {
    (b | 0x20).wrapping_sub(b'a') < 26 || b == b'_' || b == b':'
}

/// Generic fallback scanner helpers (used on non-AVX2 CPUs and cold paths).
#[inline(always)]
fn scan_tag_name_generic(cursor: &mut Cursor<'_>, name_start: usize) -> (usize, u16) {
    cursor.pos = name_start;
    let (end, colon) = scan_name_fast(cursor);
    let colon_u16 = if colon == usize::MAX {
        COLON_NONE
    } else {
        colon as u16
    };
    (end, colon_u16)
}

/// Fast ASCII NCName scan for generic path.
#[inline(always)]
fn scan_ncname_generic(data: &[u8]) -> usize {
    crate::simd::scan_ncname_continuation(data)
}

#[inline(always)]
fn scan_attr_dquote_generic(data: &[u8]) -> Option<usize> {
    crate::simd::scan_attr_clean(data, b'"')
}

macro_rules! impl_compact_hot_paths {
    (
        $(#[$meta:meta])*
        [$($qual:ident)?],
        $run_root_fn:ident,
        $run_fn:ident,
        $start_fn:ident,
        $attrs_fn:ident,
        $scan_tag_name:expr,
        $scan_ncname:expr,
        $scan_attr_dquote:expr,
        $scan_attr_any:expr,
        $scan_content:expr
    ) => {
        impl<'a> CompactParser<'a> {
            $(#[$meta])*
            #[allow(dead_code)]
            #[inline(never)]
            $($qual)? fn $run_root_fn(&mut self) -> Result<(), FastErr> {
                let mut pos = self.cursor.pos;
                self.$start_fn(&mut pos)?;
                self.cursor.pos = pos;
                self.$run_fn()
            }

            $(#[$meta])*
            #[inline]
            $($qual)? fn $start_fn(&mut self, pos_ref: &mut usize) -> Result<(), FastErr> {
                let depth = self.open.len() as u32;
                if depth >= self.max_depth {
                    self.cursor.pos = *pos_ref;
                    let err = XmlError::parse(
                        format!(
                            "Element nesting exceeds maximum depth of {}",
                            self.max_depth
                        ),
                        self.cursor.line(),
                        self.cursor.column(),
                    );
                    return self.fail(err);
                }

                let bytes = self.cursor.input.as_bytes();
                let start_pos = *pos_ref;
                let name_start = start_pos + 1;

                let (name_end, raw_tag_colon_u16) = $scan_tag_name(&mut self.cursor, name_start);
                if name_end == 0 {
                    self.cursor.pos = name_start;
                    return self.fail_parse("Expected XML name");
                }
                let name_len = name_end - name_start;
                if name_len > u16::MAX as usize {
                    return Err(FastErr::Overflow);
                }
                let tag_colon_u16 = if self.ns_aware {
                    self.mark_if_anomalous_qname(bytes, name_start, name_len, raw_tag_colon_u16);
                    raw_tag_colon_u16
                } else {
                    COLON_NONE
                };
                let pos = name_end;

                // Super-fast path for attribute-less elements (`<saml:Subject>`,
                // `<saml:Issuer>`, `<saml:AttributeStatement>`, `<ds:KeyInfo>`, ...).
                if pos < bytes.len() {
                    let nb = bytes[pos];
                    if nb == b'>' {
                        let byte_end = pos + 1;
                        let ns_id = if self.ns_aware {
                            if tag_colon_u16 != COLON_NONE {
                                self.resolve_prefix(
                                    &bytes[name_start..name_start + tag_colon_u16 as usize],
                                    byte_end,
                                )?
                            } else {
                                self.default_ns_id
                            }
                        } else {
                            NS_NONE
                        };
                        let parent = self.cur_parent;

                        // Fused leaf-element & immediate-text fast path!
                        if byte_end < bytes.len() && bytes[byte_end] != b'<' {
                            let (adv, is_lt) = $scan_content(&bytes[byte_end..]);
                            let text_end = byte_end + adv;
                            if is_lt {
                                let close_after_name = text_end + 2 + name_len;
                                if close_after_name < bytes.len()
                                    && bytes[text_end + 1] == b'/'
                                    && bytes[close_after_name] == b'>'
                                    && eq_same_len(
                                        &bytes[text_end + 2..close_after_name],
                                        &bytes[name_start..name_start + name_len],
                                    )
                                {
                                    // Fused `<tag>clean_text</tag>` — never touches `self.open`!
                                    let close_end = close_after_name + 1;
                                    self.tree.push_elem_and_text(
                                        parent,
                                        CompactNode {
                                            kind: KIND_ELEMENT,
                                            flags: 0,
                                            ns_id,
                                            parent: IDX_NONE,
                                            first_child: IDX_NONE,
                                            last_child: IDX_NONE,
                                            next_sibling: IDX_NONE,
                                            prev_sibling: IDX_NONE,
                                            byte_pos: start_pos as u32,
                                            byte_end_pos: close_end as u32,
                                            aux1: 0,
                                            aux2: CompactNode::pack_elem_name(
                                                name_len as u16,
                                                tag_colon_u16,
                                            ),
                                        },
                                        byte_end as u32,
                                        text_end as u32,
                                    );
                                    *pos_ref = close_end;
                                    return Ok(());
                                }
                                // Clean text followed by child `<...>` (e.g. `\n    <child>`).
                                let nid = self.tree.push_elem_and_text(
                                    parent,
                                    CompactNode {
                                        kind: KIND_ELEMENT,
                                        flags: 0,
                                        ns_id,
                                        parent: IDX_NONE,
                                        first_child: IDX_NONE,
                                        last_child: IDX_NONE,
                                        next_sibling: IDX_NONE,
                                        prev_sibling: IDX_NONE,
                                        byte_pos: start_pos as u32,
                                        byte_end_pos: 0,
                                        aux1: 0,
                                        aux2: CompactNode::pack_elem_name(
                                            name_len as u16,
                                            tag_colon_u16,
                                        ),
                                    },
                                    byte_end as u32,
                                    text_end as u32,
                                );
                                self.open.push_open(
                                    nid,
                                    parent,
                                    name_start as u32,
                                    name_len as u16,
                                    false,
                                );
                                self.cur_parent = nid;
                                *pos_ref = text_end;
                                return Ok(());
                            } else {
                                let nid = self.tree.push_child(
                                    parent,
                                    CompactNode {
                                        kind: KIND_ELEMENT,
                                        flags: 0,
                                        ns_id,
                                        parent: IDX_NONE,
                                        first_child: IDX_NONE,
                                        last_child: IDX_NONE,
                                        next_sibling: IDX_NONE,
                                        prev_sibling: IDX_NONE,
                                        byte_pos: start_pos as u32,
                                        byte_end_pos: 0,
                                        aux1: 0,
                                        aux2: CompactNode::pack_elem_name(
                                            name_len as u16,
                                            tag_colon_u16,
                                        ),
                                    },
                                );
                                self.open.push_open(
                                    nid,
                                    parent,
                                    name_start as u32,
                                    name_len as u16,
                                    false,
                                );
                                self.cur_parent = nid;
                                self.scan_text_slow(byte_end, text_end)?;
                                *pos_ref = self.cursor.pos;
                                return Ok(());
                            }
                        }

                        let nid = self.tree.push_child(
                            parent,
                            CompactNode {
                                kind: KIND_ELEMENT,
                                flags: 0,
                                ns_id,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: start_pos as u32,
                                byte_end_pos: 0,
                                aux1: 0,
                                aux2: CompactNode::pack_elem_name(
                                    name_len as u16,
                                    tag_colon_u16,
                                ),
                            },
                        );
                        self.open.push_open(
                            nid,
                            parent,
                            name_start as u32,
                            name_len as u16,
                            false,
                        );
                        self.cur_parent = nid;
                        *pos_ref = byte_end;
                        return Ok(());
                    }
                    if nb == b' ' {
                        let next_pos = self.$attrs_fn(
                            start_pos,
                            name_start,
                            name_len,
                            tag_colon_u16,
                            pos + 1,
                        )?;
                        *pos_ref = next_pos;
                        return Ok(());
                    }
                    if nb == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
                        let byte_end = pos + 2;
                        let ns_id = if self.ns_aware {
                            if tag_colon_u16 != COLON_NONE {
                                self.resolve_prefix(
                                    &bytes[name_start..name_start + tag_colon_u16 as usize],
                                    byte_end,
                                )?
                            } else {
                                self.default_ns_id
                            }
                        } else {
                            NS_NONE
                        };
                        let parent = self.cur_parent;
                        self.tree.push_child(
                            parent,
                            CompactNode {
                                kind: KIND_ELEMENT,
                                flags: 0,
                                ns_id,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: start_pos as u32,
                                byte_end_pos: byte_end as u32,
                                aux1: 0,
                                aux2: CompactNode::pack_elem_name(
                                    name_len as u16,
                                    tag_colon_u16,
                                ),
                            },
                        );
                        *pos_ref = byte_end;
                        return Ok(());
                    }
                }

                let next_pos =
                    self.$attrs_fn(start_pos, name_start, name_len, tag_colon_u16, pos)?;
                *pos_ref = next_pos;
                Ok(())
            }

            $(#[$meta])*
            #[inline(never)]
            $($qual)? fn $attrs_fn(
                &mut self,
                start_pos: usize,
                name_start: usize,
                name_len: usize,
                tag_colon_u16: u16,
                mut pos: usize,
            ) -> Result<usize, FastErr> {
                let input = self.cursor.input;
                let bytes = input.as_bytes();
                let attr_start = self.tree.attrs.len();
                let ns_decl_start = self.tree.ns_decls.len();
                let mut any_prefixed_attr = false;
                // Keep first two unprefixed attribute name spans in registers
                // so 1-attr and 2-attr elements need ZERO `self.tree.attrs` reloads!
                let mut a0_start: usize = 0;
                let mut a0_len: usize = 0;
                let mut a1_start: usize = 0;
                let mut a1_len: usize = 0;
                let mut attr_count: usize = 0;

                loop {
                    if pos >= bytes.len() {
                        self.cursor.pos = pos;
                        return self.fail_eof();
                    }
                    let mut b = bytes[pos];
                    if b <= b' ' {
                        while matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                            pos += 1;
                            if pos >= bytes.len() {
                                self.cursor.pos = pos;
                                return self.fail_eof();
                            }
                            b = bytes[pos];
                        }
                    }
                    if b == b'>' || b == b'/' {
                        break;
                    }

                    let attr_name_start = pos;
                    // Ultra-fast path for 99% of SAML attributes:
                    // unprefixed ASCII NCName immediately followed by `="clean_ascii"`!
                    if (b | 0x20).wrapping_sub(b'a') < 26 || b == b'_' {
                        let cont_len = $scan_ncname(&bytes[attr_name_start + 1..]);
                        let attr_name_end = attr_name_start + 1 + cont_len;
                        if attr_name_end + 1 < bytes.len()
                            && bytes[attr_name_end] == b'='
                            && bytes[attr_name_end + 1] == b'"'
                        {
                            let attr_name_len = 1 + cont_len;
                            if attr_name_len > ATTR_NAME_LEN_MAX {
                                return Err(FastErr::Overflow);
                            }
                            let val_start = attr_name_end + 2;
                            if let Some(adv) = $scan_attr_dquote(&bytes[val_start..]) {
                                let val_end = val_start + adv;
                                pos = val_end + 1;
                                if b == b'x'
                                    && attr_name_len == 5
                                    && &bytes[attr_name_start..attr_name_start + 5] == b"xmlns"
                                {
                                    self.cursor.pos = pos;
                                    self.handle_xmlns_compact(
                                        &input[attr_name_start..attr_name_end],
                                        attr_name_start,
                                        Cow::Borrowed(&input[val_start..val_end]),
                                        ns_decl_start,
                                    )?;
                                } else {
                                    if attr_count == 0 {
                                        a0_start = attr_name_start;
                                        a0_len = attr_name_len;
                                    } else if attr_count == 1 {
                                        a1_start = attr_name_start;
                                        a1_len = attr_name_len;
                                    }
                                    attr_count += 1;
                                    self.tree.push_attr(CompactAttr::new(
                                        attr_name_start as u32,
                                        attr_name_len,
                                        ATTR_COLON_NONE,
                                        val_start as u32,
                                        adv as u32,
                                        NS_NONE,
                                    ));
                                }
                                if pos < bytes.len() {
                                    let nb = bytes[pos];
                                    if nb == b' ' {
                                        pos += 1;
                                        continue;
                                    } else if nb == b'>' || nb == b'/' {
                                        break;
                                    } else if nb != b'\t' && nb != b'\n' && nb != b'\r' {
                                        self.cursor.pos = pos;
                                        return self.fail_wf(
                                            "Expected whitespace between attributes",
                                        );
                                    }
                                }
                                continue;
                            }
                        }
                    }

                    // General attribute path (prefixed `xmlns:*` / `xsi:type`,
                    // single-quoted `'...'`, spaces around `=`, entities, or Unicode).
                    let (attr_name_end, attr_colon_u16) =
                        $scan_tag_name(&mut self.cursor, attr_name_start);
                    if attr_name_end == 0 {
                        self.cursor.pos = attr_name_start;
                        return self.fail_parse("Expected XML name");
                    }
                    let attr_name_len = attr_name_end - attr_name_start;
                    if attr_name_len > ATTR_NAME_LEN_MAX {
                        return Err(FastErr::Overflow);
                    }
                    let attr_colon_u8 = if !self.ns_aware || attr_colon_u16 == COLON_NONE {
                        if self.ns_aware {
                            self.mark_if_anomalous_qname(
                                bytes,
                                attr_name_start,
                                attr_name_len,
                                COLON_NONE,
                            );
                        }
                        ATTR_COLON_NONE
                    } else if (attr_colon_u16 as usize) < (ATTR_COLON_NONE as usize) {
                        self.mark_if_anomalous_qname(
                            bytes,
                            attr_name_start,
                            attr_name_len,
                            attr_colon_u16,
                        );
                        attr_colon_u16 as u8
                    } else {
                        return Err(FastErr::Overflow);
                    };
                    pos = attr_name_end;

                    if pos < bytes.len() && bytes[pos] == b'=' {
                        pos += 1;
                    } else {
                        while pos < bytes.len()
                            && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r')
                        {
                            pos += 1;
                        }
                        if pos >= bytes.len() || bytes[pos] != b'=' {
                            self.cursor.pos = pos;
                            return self.fail_parse("Expected '='");
                        }
                        pos += 1;
                        while pos < bytes.len()
                            && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r')
                        {
                            pos += 1;
                        }
                    }

                    if pos < bytes.len() && bytes[pos] != b'"' && bytes[pos] != b'\'' {
                        while pos < bytes.len()
                            && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r')
                        {
                            pos += 1;
                        }
                    }

                    let quote = match bytes.get(pos).copied() {
                        Some(b'"') => b'"',
                        Some(b'\'') => b'\'',
                        _ => {
                            self.cursor.pos = pos;
                            return self.fail_parse("Expected quote character");
                        }
                    };
                    let val_start = pos + 1;

                    let is_xmlns = b == b'x'
                        && attr_name_len >= 5
                        && &bytes[attr_name_start..attr_name_start + 5] == b"xmlns"
                        && (attr_name_len == 5 || bytes[attr_name_start + 5] == b':');

                    if let Some(adv) = $scan_attr_any(&bytes[val_start..], quote) {
                        let val_end = val_start + adv;
                        pos = val_end + 1;
                        if is_xmlns {
                            self.cursor.pos = pos;
                            self.handle_xmlns_compact(
                                &input[attr_name_start..attr_name_end],
                                attr_name_start,
                                Cow::Borrowed(&input[val_start..val_end]),
                                ns_decl_start,
                            )?;
                        } else {
                            if attr_colon_u8 != ATTR_COLON_NONE {
                                any_prefixed_attr = true;
                            } else if attr_count == 0 {
                                a0_start = attr_name_start;
                                a0_len = attr_name_len;
                            } else if attr_count == 1 {
                                a1_start = attr_name_start;
                                a1_len = attr_name_len;
                            }
                            attr_count += 1;
                            self.tree.push_attr(CompactAttr::new(
                                attr_name_start as u32,
                                attr_name_len,
                                attr_colon_u8,
                                val_start as u32,
                                adv as u32,
                                NS_NONE,
                            ));
                        }
                    } else {
                        self.cursor.pos = pos;
                        let v = match parse_quoted_value_with_entities(
                            &mut self.cursor,
                            &self.entities,
                            &mut self.entity_cache,
                            &mut self.entity_budget,
                        ) {
                            Ok(v) => v,
                            Err(e) => return self.fail(e),
                        };
                        pos = self.cursor.pos;
                        if is_xmlns {
                            self.handle_xmlns_compact(
                                &input[attr_name_start..attr_name_end],
                                attr_name_start,
                                v,
                                ns_decl_start,
                            )?;
                        } else {
                            let (vs, vl) = match v {
                                Cow::Borrowed(s) => {
                                    let off = s.as_ptr() as usize - input.as_ptr() as usize;
                                    (off as u32, s.len() as u32)
                                }
                                Cow::Owned(s) => {
                                    self.tree.ensure_owned_capacity(input.len() / 16);
                                    let off = self.tree.owned_strings.len();
                                    let slen = s.len();
                                    if off.saturating_add(slen) >= OWNED_STR_LIMIT {
                                        return Err(FastErr::Overflow);
                                    }
                                    self.tree.owned_strings.push_str(&s);
                                    (off as u32, (slen as u32) | VAL_OWNED_BIT)
                                }
                            };
                            if attr_colon_u8 != ATTR_COLON_NONE {
                                any_prefixed_attr = true;
                            } else if attr_count == 0 {
                                a0_start = attr_name_start;
                                a0_len = attr_name_len;
                            } else if attr_count == 1 {
                                a1_start = attr_name_start;
                                a1_len = attr_name_len;
                            }
                            attr_count += 1;
                            self.tree.push_attr(CompactAttr::new(
                                attr_name_start as u32,
                                attr_name_len,
                                attr_colon_u8,
                                vs,
                                vl,
                                NS_NONE,
                            ));
                        }
                    }

                    if pos < bytes.len() {
                        let nb = bytes[pos];
                        if nb == b' ' {
                            pos += 1;
                        } else if nb == b'>' || nb == b'/' {
                            break;
                        } else if nb != b'\t' && nb != b'\n' && nb != b'\r' {
                            self.cursor.pos = pos;
                            return self.fail_wf("Expected whitespace between attributes");
                        }
                    }
                }

                // Consume `>` or `/>`
                let self_closing = if bytes[pos] == b'>' {
                    pos += 1;
                    false
                } else if pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
                    pos += 2;
                    true
                } else {
                    self.cursor.pos = pos;
                    return self.fail_parse("Expected '/>'");
                };
                let byte_end = pos;

                let attr_end = self.tree.attrs.len();
                let ns_decl_end = self.tree.ns_decls.len();
                let ns_decl_count = ns_decl_end - ns_decl_start;
                if attr_start > ELEM_ATTR_START_MAX || attr_count > ELEM_ATTR_LEN_MAX {
                    return Err(FastErr::Overflow);
                }

                // Push namespace scope if any xmlns declarations were present
                let pushed_ns = self.ns_aware && ns_decl_count > 0;
                if pushed_ns {
                    self.ns_scope_marks.push(self.ns_bindings.len() as u32);
                    self.default_ns_stack.push(self.default_ns_id);
                    for i in ns_decl_start..ns_decl_end {
                        let d = self.tree.ns_decls[i];
                        let pfx = d.prefix_bytes(bytes);
                        if pfx.is_empty() {
                            self.default_ns_id = d.ns_id;
                        } else {
                            if !self.cache_prefix.is_empty()
                                && pfx.len() == self.cache_prefix.len()
                                && eq_same_len(pfx, self.cache_prefix)
                            {
                                self.cache_prefix = b"";
                                self.cache_ns_id = NS_NONE;
                            }
                            self.ns_bindings.push(NsBinding {
                                prefix: pfx,
                                ns_id: d.ns_id,
                            });
                        }
                    }
                }

                // Resolve element namespace
                let tag_ns_id = if self.ns_aware {
                    if tag_colon_u16 != COLON_NONE {
                        match self.resolve_prefix(
                            &bytes[name_start..name_start + tag_colon_u16 as usize],
                            byte_end,
                        ) {
                            Ok(id) => id,
                            Err(e) => {
                                if pushed_ns {
                                    self.pop_ns_scope();
                                }
                                return Err(e);
                            }
                        }
                    } else {
                        self.default_ns_id
                    }
                } else {
                    NS_NONE
                };

                // Fast-path attribute dedup & namespace resolution:
                // - 0 or 1 unprefixed attr: ZERO work!
                // - 2 unprefixed attrs: 1 register compare (0 memory reloads)!
                // - >2 unprefixed attrs: tight unprefixed loop!
                // - any prefixed attr: cold out-of-line resolver + dedup!
                if any_prefixed_attr {
                    self.resolve_and_dedup_prefixed_attrs(
                        attr_start, attr_end, byte_end, pushed_ns,
                    )?;
                } else if attr_count == 2 {
                    if a0_len == a1_len
                        && eq_same_len(
                            &bytes[a0_start..a0_start + a0_len],
                            &bytes[a1_start..a1_start + a1_len],
                        )
                    {
                        return self.fail_dup_unprefixed_attr(a1_start, a1_len, byte_end, pushed_ns);
                    }
                } else if attr_count > 2 {
                    for i in (attr_start + 1)..attr_end {
                        let a = self.tree.attrs[i];
                        let as_ = a.name_start as usize;
                        let al = a.name_len();
                        for j in attr_start..i {
                            let ex = self.tree.attrs[j];
                            if ex.name_len() == al
                                && eq_same_len(
                                    &bytes[ex.name_start as usize..ex.name_start as usize + al],
                                    &bytes[as_..as_ + al],
                                )
                            {
                                return self.fail_dup_unprefixed_attr(as_, al, byte_end, pushed_ns);
                            }
                        }
                    }
                }

                let parent = self.cur_parent;
                let elem_flags = if ns_decl_count > 0 {
                    FLAG_HAS_NS_DECLS
                } else {
                    0
                };
                let packed_attrs = CompactNode::pack_elem_attrs(attr_start, attr_count);
                let packed_name = CompactNode::pack_elem_name(name_len as u16, tag_colon_u16);

                // Fused attributed leaf `<tag attrs...>text</tag>` fast path
                // (hits `<saml:NameID Format="...">user@example.org</saml:NameID>` etc.)!
                if !self_closing
                    && ns_decl_count == 0
                    && byte_end < bytes.len()
                    && bytes[byte_end] != b'<'
                {
                    let (adv, is_lt) = $scan_content(&bytes[byte_end..]);
                    let text_end = byte_end + adv;
                    if is_lt {
                        let close_after_name = text_end + 2 + name_len;
                        if close_after_name < bytes.len()
                            && bytes[text_end + 1] == b'/'
                            && bytes[close_after_name] == b'>'
                            && eq_same_len(
                                &bytes[text_end + 2..close_after_name],
                                &bytes[name_start..name_start + name_len],
                            )
                        {
                            let close_end = close_after_name + 1;
                            self.tree.push_elem_and_text(
                                parent,
                                CompactNode {
                                    kind: KIND_ELEMENT,
                                    flags: 0,
                                    ns_id: tag_ns_id,
                                    parent: IDX_NONE,
                                    first_child: IDX_NONE,
                                    last_child: IDX_NONE,
                                    next_sibling: IDX_NONE,
                                    prev_sibling: IDX_NONE,
                                    byte_pos: start_pos as u32,
                                    byte_end_pos: close_end as u32,
                                    aux1: packed_attrs,
                                    aux2: packed_name,
                                },
                                byte_end as u32,
                                text_end as u32,
                            );
                            return Ok(close_end);
                        }
                        let nid = self.tree.push_elem_and_text(
                            parent,
                            CompactNode {
                                kind: KIND_ELEMENT,
                                flags: 0,
                                ns_id: tag_ns_id,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: start_pos as u32,
                                byte_end_pos: 0,
                                aux1: packed_attrs,
                                aux2: packed_name,
                            },
                            byte_end as u32,
                            text_end as u32,
                        );
                        self.open.push_open(
                            nid,
                            parent,
                            name_start as u32,
                            name_len as u16,
                            false,
                        );
                        self.cur_parent = nid;
                        return Ok(text_end);
                    } else {
                        let nid = self.tree.push_child(
                            parent,
                            CompactNode {
                                kind: KIND_ELEMENT,
                                flags: 0,
                                ns_id: tag_ns_id,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: start_pos as u32,
                                byte_end_pos: 0,
                                aux1: packed_attrs,
                                aux2: packed_name,
                            },
                        );
                        self.open.push_open(
                            nid,
                            parent,
                            name_start as u32,
                            name_len as u16,
                            false,
                        );
                        self.cur_parent = nid;
                        self.scan_text_slow(byte_end, text_end)?;
                        return Ok(self.cursor.pos);
                    }
                }

                let nid = self.tree.push_child(
                    parent,
                    CompactNode {
                        kind: KIND_ELEMENT,
                        flags: elem_flags,
                        ns_id: tag_ns_id,
                        parent: IDX_NONE,
                        first_child: IDX_NONE,
                        last_child: IDX_NONE,
                        next_sibling: IDX_NONE,
                        prev_sibling: IDX_NONE,
                        byte_pos: start_pos as u32,
                        byte_end_pos: if self_closing { byte_end as u32 } else { 0 },
                        aux1: packed_attrs,
                        aux2: packed_name,
                    },
                );
                if ns_decl_count > 0 {
                    if self.tree.ns_decl_ranges.capacity() == 0 {
            self.tree.ns_decl_ranges.reserve(16);
        }
        self.tree.ns_decl_ranges.push(NsDeclRange {
                        node_id: nid,
                        start: ns_decl_start as u32,
                        len: ns_decl_count as u32,
                    });
                }

                if self_closing {
                    if pushed_ns {
                        self.pop_ns_scope();
                    }
                } else {
                    self.open.push_open(
                        nid,
                        parent,
                        name_start as u32,
                        name_len as u16,
                        pushed_ns,
                    );
                    self.cur_parent = nid;
                }
                Ok(byte_end)
            }

            $(#[$meta])*
            #[allow(dead_code)]
            #[inline(never)]
            $($qual)? fn $run_fn(&mut self) -> Result<(), FastErr> {
                let bytes = self.cursor.input.as_bytes();
                let mut pos = self.cursor.pos;
                while !self.open.is_empty() {
                    if pos >= bytes.len() {
                        self.cursor.pos = pos;
                        return self.fail_eof();
                    }
                    if bytes[pos] != b'<' {
                        let (adv, is_lt) = $scan_content(&bytes[pos..]);
                        let end = pos + adv;
                        if is_lt {
                            if adv > 0 {
                                self.tree.push_child(
                                    self.cur_parent,
                                    CompactNode {
                                        kind: KIND_TEXT,
                                        flags: 0,
                                        ns_id: NS_NONE,
                                        parent: IDX_NONE,
                                        first_child: IDX_NONE,
                                        last_child: IDX_NONE,
                                        next_sibling: IDX_NONE,
                                        prev_sibling: IDX_NONE,
                                        byte_pos: pos as u32,
                                        byte_end_pos: end as u32,
                                        aux1: 0,
                                        aux2: 0,
                                    },
                                );
                            }
                            pos = end;
                        } else {
                            self.scan_text_slow(pos, end)?;
                            pos = self.cursor.pos;
                            continue;
                        }
                    }
                    match bytes.get(pos + 1).copied() {
                        Some(b'/') => {
                            let Some(open) = self.open.pop() else {
                                self.cursor.pos = pos;
                                return self.fail_wf("Unexpected end tag");
                            };
                            self.cur_parent = open.parent_id();
                            let name_pos = pos + 2;
                            let expected_len = open.name_len();
                            let after_name = name_pos + expected_len;
                            let exp_start = open.name_start();
                            if after_name < bytes.len()
                                && bytes[after_name] == b'>'
                                && eq_same_len(
                                    &bytes[name_pos..after_name],
                                    &bytes[exp_start..exp_start + expected_len],
                                )
                            {
                                let byte_end = after_name + 1;
                                pos = byte_end;
                                self.tree.nodes[open.node_id() as usize].byte_end_pos =
                                    byte_end as u32;
                                if open.pushed_ns() {
                                    self.pop_ns_scope();
                                }
                            } else {
                                self.cursor.pos = pos;
                                self.scan_end_element_slow(open)?;
                                pos = self.cursor.pos;
                            }
                        }
                        Some(b'!') => {
                            self.cursor.pos = pos;
                            self.scan_bang()?;
                            pos = self.cursor.pos;
                        }
                        Some(b'?') => {
                            self.cursor.pos = pos;
                            self.scan_pi()?;
                            pos = self.cursor.pos;
                        }
                        Some(_) => {
                            self.$start_fn(&mut pos)?;
                        }
                        None => {
                            self.cursor.pos = pos;
                            return self.fail_eof();
                        }
                    }
                }
                self.cursor.pos = pos;
                Ok(())
            }
        }
    };
}

impl_compact_hot_paths!(
    [],
    run_root_and_content_generic,
    run_content_generic,
    scan_start_element_impl_generic,
    scan_start_element_attrs_generic,
    scan_tag_name_generic,
    scan_ncname_generic,
    scan_attr_dquote_generic,
    crate::simd::scan_attr_clean,
    crate::simd::scan_content_clean
);

#[cfg(target_arch = "x86_64")]
impl<'a> CompactParser<'a> {
    /// Append short clean slices into `owned_strings` without libc `memmove` PLT calls.
    #[inline(always)]
    fn push_owned_bytes(&mut self, src: &[u8]) {
        let s = &mut self.tree.owned_strings;
        let slen = src.len();
        if slen == 0 {
            return;
        }
        // SAFETY: `src` is a valid UTF-8 subslice of `self.cursor.input`.
        unsafe {
            let v = s.as_mut_vec();
            let cur = v.len();
            if cur + slen > v.capacity() {
                v.reserve(slen.max(256));
            }
            let dst = v.as_mut_ptr().add(cur);
            if slen <= 16 {
                let mut i = 0;
                while i + 8 <= slen {
                    (dst.add(i) as *mut u64)
                        .write_unaligned((src.as_ptr().add(i) as *const u64).read_unaligned());
                    i += 8;
                }
                while i < slen {
                    *dst.add(i) = *src.get_unchecked(i);
                    i += 1;
                }
            } else {
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, slen);
            }
            v.set_len(cur + slen);
        }
    }

    /// Block256-accelerated slow text path for predefined entities (`&amp;`,
    /// `&lt;`, `&gt;`, `&quot;`, `&apos;`): loops over any number of predefined
    /// entities in the text node using `Block256` with zero out-of-line SIMD
    /// calls and zero `memmove` PLT overhead.
    #[target_feature(enable = "avx2,bmi1,bmi2")]
    #[inline(never)]
    unsafe fn scan_text_slow_blk(
        &mut self,
        blk: &mut crate::simd::Block64,
        first_start: usize,
        first_clean_end: usize,
    ) -> Result<(), FastErr> {
        let bytes = self.cursor.input.as_bytes();
        if first_clean_end < bytes.len() && bytes[first_clean_end] == b'&' {
            let mut cur = first_clean_end;
            let mut seg_start = first_start;
            let mut started_owned = false;
            let mut owned_start = 0usize;

            loop {
                let rem = &bytes[cur + 1..];
                let (ch, adv_ent): (u8, usize) = if rem.len() >= 3 {
                    match rem[0] {
                        b'a' if rem.starts_with(b"amp;") => (b'&', 5),
                        b'l' if rem.starts_with(b"lt;") => (b'<', 4),
                        b'g' if rem.starts_with(b"gt;") => (b'>', 4),
                        b'q' if rem.starts_with(b"quot;") => (b'"', 6),
                        b'a' if rem.starts_with(b"apos;") => (b'\'', 6),
                        _ => (0, 0),
                    }
                } else {
                    (0, 0)
                };
                if adv_ent == 0 {
                    if started_owned {
                        // Roll back partial owned write and let full `scan_text_slow` handle it.
                        self.tree.owned_strings.truncate(owned_start);
                    }
                    break;
                }
                if !started_owned {
                    self.tree.ensure_owned_capacity(bytes.len() / 16);
                    owned_start = self.tree.owned_strings.len();
                    started_owned = true;
                }
                if cur > seg_start {
                    self.push_owned_bytes(&bytes[seg_start..cur]);
                }
                // SAFETY: `ch` is ASCII (`&`, `<`, `>`, `"`, `'`).
                self.tree.owned_strings.as_mut_vec().push(ch);

                let after_ent = cur + adv_ent;
                let (next_end, is_lt) = blk.scan_content_clean(bytes, after_ent);
                if is_lt {
                    if next_end > after_ent {
                        self.push_owned_bytes(&bytes[after_ent..next_end]);
                    }
                    let owned_end = self.tree.owned_strings.len();
                    if owned_end >= OWNED_STR_LIMIT {
                        return Err(FastErr::Overflow);
                    }
                    self.tree.push_child(
                        self.cur_parent,
                        CompactNode {
                            kind: KIND_TEXT,
                            flags: FLAG_OWNED_STR,
                            ns_id: NS_NONE,
                            parent: IDX_NONE,
                            first_child: IDX_NONE,
                            last_child: IDX_NONE,
                            next_sibling: IDX_NONE,
                            prev_sibling: IDX_NONE,
                            byte_pos: first_start as u32,
                            byte_end_pos: next_end as u32,
                            aux1: owned_start as u32,
                            aux2: (owned_end - owned_start) as u32,
                        },
                    );
                    self.cursor.pos = next_end;
                    return Ok(());
                }
                if next_end < bytes.len() && bytes[next_end] == b'&' {
                    seg_start = after_ent;
                    cur = next_end;
                    continue;
                }
                // Hit `\r`, `]`, non-ASCII, or EOF after a predefined entity: roll back and fall back.
                self.tree.owned_strings.truncate(owned_start);
                break;
            }
        }
        self.scan_text_slow(first_start, first_clean_end)
    }

    /// Fast predefined-entity expander for double-quoted attribute values
    /// (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`), writing directly into
    /// `self.tree.owned_strings` with ZERO per-attribute `String` allocation.
    /// Returns `Some((after_closing_quote, val_start, val_len_with_owned_bit))`
    /// on success, or `None` if a custom/numeric entity or whitespace/control
    /// normalization requires the full general attribute parser.
    #[target_feature(enable = "avx2,bmi1,bmi2")]
    #[inline(never)]
    unsafe fn scan_attr_entities_blk(
        &mut self,
        blk: &mut crate::simd::Block64,
        val_start: usize,
        first_amp: usize,
    ) -> Result<Option<(usize, u32, u32)>, FastErr> {
        let bytes = self.cursor.input.as_bytes();
        if first_amp >= bytes.len() || bytes[first_amp] != b'&' {
            return Ok(None);
        }
        self.tree.ensure_owned_capacity(bytes.len() / 16);
        let owned_start = self.tree.owned_strings.len();
        let mut cur = first_amp;
        let mut seg_start = val_start;
        loop {
            let rem = &bytes[cur + 1..];
            let (ch, adv_ent): (u8, usize) = if rem.len() >= 3 {
                match rem[0] {
                    b'a' if rem.starts_with(b"amp;") => (b'&', 5),
                    b'l' if rem.starts_with(b"lt;") => (b'<', 4),
                    b'g' if rem.starts_with(b"gt;") => (b'>', 4),
                    b'q' if rem.starts_with(b"quot;") => (b'"', 6),
                    b'a' if rem.starts_with(b"apos;") => (b'\'', 6),
                    _ => (0, 0),
                }
            } else {
                (0, 0)
            };
            if adv_ent == 0 {
                self.tree.owned_strings.truncate(owned_start);
                return Ok(None);
            }
            if cur > seg_start {
                self.push_owned_bytes(&bytes[seg_start..cur]);
            }
            self.tree.owned_strings.as_mut_vec().push(ch);

            let after_ent = cur + adv_ent;
            let (next_end, is_dq) = blk.scan_attr_dquote_clean_pos(bytes, after_ent);
            if is_dq {
                if next_end > after_ent {
                    self.push_owned_bytes(&bytes[after_ent..next_end]);
                }
                let owned_end = self.tree.owned_strings.len();
                if owned_end >= OWNED_STR_LIMIT {
                    return Err(FastErr::Overflow);
                }
                let olen = (owned_end - owned_start) as u32;
                return Ok(Some((
                    next_end + 1,
                    owned_start as u32,
                    olen | VAL_OWNED_BIT,
                )));
            }
            if next_end < bytes.len() && bytes[next_end] == b'&' {
                seg_start = after_ent;
                cur = next_end;
                continue;
            }
            self.tree.owned_strings.truncate(owned_start);
            return Ok(None);
        }
    }

    /// Block256-accelerated general attribute scanner for elements that contain
    /// `xmlns:*` declarations or prefixed attributes (`xsi:type="xs:string"`),
    /// common on SAML `<saml:AttributeValue>` elements. Also fuses leaf
    /// `<tag xmlns:... attrs...>text</tag>` elements!
    #[target_feature(enable = "avx2,bmi1,bmi2")]
    #[inline(never)]
    unsafe fn scan_start_element_attrs_blk(
        &mut self,
        blk: &mut crate::simd::Block64,
        start_pos: usize,
        name_start: usize,
        name_len: usize,
        tag_colon_u16: u16,
        mut pos: usize,
    ) -> Result<usize, FastErr> {
        let input = self.cursor.input;
        let bytes = input.as_bytes();
        let attr_start = self.tree.attrs.len();
        let ns_decl_start = self.tree.ns_decls.len();
        let mut any_prefixed_attr = false;
        let mut attr_count = 0usize;

        loop {
            if pos >= bytes.len() {
                self.cursor.pos = pos;
                return self.fail_eof();
            }
            let mut b = bytes[pos];
            if b <= b' ' {
                while matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                    pos += 1;
                    if pos >= bytes.len() {
                        self.cursor.pos = pos;
                        return self.fail_eof();
                    }
                    b = bytes[pos];
                }
            }
            if b == b'>' || b == b'/' {
                break;
            }

            let attr_name_start = pos;
            if is_ascii_name_start(b) {
                let (an_end, cont_colon) = blk.scan_name_and_colon_end(bytes, attr_name_start + 1);
                if an_end + 1 < bytes.len()
                    && (bytes.as_ptr().add(an_end) as *const u16).read_unaligned()
                        == u16::from_ne_bytes(*b"=\"")
                {
                    let an_len = an_end - attr_name_start;
                    if an_len > ATTR_NAME_LEN_MAX {
                        return Err(FastErr::Overflow);
                    }
                    let vs = an_end + 2;
                    if let Some(ve) = blk.scan_attr_dquote_clean(bytes, vs) {
                        pos = ve + 1;
                        let is_xmlns = b == b'x'
                            && an_len >= 5
                            && &bytes[attr_name_start..attr_name_start + 5] == b"xmlns"
                            && (an_len == 5 || bytes[attr_name_start + 5] == b':');
                        if is_xmlns {
                            self.cursor.pos = pos;
                            self.handle_xmlns_compact(
                                &input[attr_name_start..an_end],
                                attr_name_start,
                                Cow::Borrowed(&input[vs..ve]),
                                ns_decl_start,
                            )?;
                        } else {
                            let attr_colon_u8 = if !self.ns_aware
                                || b == b':'
                                || cont_colon == COLON_NONE
                                || (cont_colon as usize + 1 == an_len - 1)
                            {
                                if self.ns_aware && (b == b':' || cont_colon != COLON_NONE) {
                                    self.tree.compact_serializable = false;
                                }
                                ATTR_COLON_NONE
                            } else if ((cont_colon as usize) + 1) < (ATTR_COLON_NONE as usize) {
                                self.mark_if_anomalous_qname(
                                    bytes,
                                    attr_name_start,
                                    an_len,
                                    cont_colon + 1,
                                );
                                any_prefixed_attr = true;
                                (cont_colon + 1) as u8
                            } else {
                                return Err(FastErr::Overflow);
                            };
                            attr_count += 1;
                            self.tree.push_attr(CompactAttr::new(
                                attr_name_start as u32,
                                an_len,
                                attr_colon_u8,
                                vs as u32,
                                (ve - vs) as u32,
                                NS_NONE,
                            ));
                        }
                        if pos < bytes.len() {
                            let nb = bytes[pos];
                            if nb == b' ' {
                                pos += 1;
                                continue;
                            } else if nb == b'>' || nb == b'/' {
                                break;
                            } else if nb != b'\t' && nb != b'\n' && nb != b'\r' {
                                self.cursor.pos = pos;
                                return self.fail_wf("Expected whitespace between attributes");
                            }
                        }
                        continue;
                    }
                }
            }

            // Fallback to full generic attribute scanner for single quotes,
            // spaces around `=`, entities in attr values, or Unicode names.
            self.tree.attrs.truncate(attr_start);
            self.tree.ns_decls.truncate(ns_decl_start);
            return self.scan_start_element_attrs_generic(
                start_pos,
                name_start,
                name_len,
                tag_colon_u16,
                name_start + name_len,
            );
        }

        let self_closing = if bytes[pos] == b'>' {
            pos += 1;
            false
        } else if pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
            pos += 2;
            true
        } else {
            self.cursor.pos = pos;
            return self.fail_parse("Expected '/>'");
        };
        let byte_end = pos;

        let attr_end = self.tree.attrs.len();
        let ns_decl_end = self.tree.ns_decls.len();
        let ns_decl_count = ns_decl_end - ns_decl_start;
        if attr_start > ELEM_ATTR_START_MAX || attr_count > ELEM_ATTR_LEN_MAX {
            return Err(FastErr::Overflow);
        }

        let pushed_ns = self.ns_aware && ns_decl_count > 0;
        if pushed_ns {
            self.ns_scope_marks.push(self.ns_bindings.len() as u32);
            self.default_ns_stack.push(self.default_ns_id);
            for i in ns_decl_start..ns_decl_end {
                let d = self.tree.ns_decls[i];
                let pfx = d.prefix_bytes(bytes);
                if pfx.is_empty() {
                    self.default_ns_id = d.ns_id;
                } else {
                    if !self.cache_prefix.is_empty()
                        && pfx.len() == self.cache_prefix.len()
                        && eq_same_len(pfx, self.cache_prefix)
                    {
                        self.cache_prefix = b"";
                        self.cache_ns_id = NS_NONE;
                    }
                    self.ns_bindings.push(NsBinding {
                        prefix: pfx,
                        ns_id: d.ns_id,
                    });
                }
            }
        }

        let tag_ns_id = if self.ns_aware {
            if tag_colon_u16 != COLON_NONE {
                match self.resolve_prefix(
                    &bytes[name_start..name_start + tag_colon_u16 as usize],
                    byte_end,
                ) {
                    Ok(id) => id,
                    Err(e) => {
                        if pushed_ns {
                            self.pop_ns_scope();
                        }
                        return Err(e);
                    }
                }
            } else {
                self.default_ns_id
            }
        } else {
            NS_NONE
        };

        if any_prefixed_attr {
            self.resolve_and_dedup_prefixed_attrs(attr_start, attr_end, byte_end, pushed_ns)?;
        } else if attr_count > 1 {
            for i in (attr_start + 1)..attr_end {
                let a = self.tree.attrs[i];
                let as_ = a.name_start as usize;
                let al = a.name_len();
                for j in attr_start..i {
                    let ex = self.tree.attrs[j];
                    if ex.name_len() == al
                        && eq_same_len(
                            &bytes[ex.name_start as usize..ex.name_start as usize + al],
                            &bytes[as_..as_ + al],
                        )
                    {
                        return self.fail_dup_unprefixed_attr(as_, al, byte_end, pushed_ns);
                    }
                }
            }
        }

        let parent = self.cur_parent;
        let elem_flags = if ns_decl_count > 0 {
            FLAG_HAS_NS_DECLS
        } else {
            0
        };
        let packed_attrs = CompactNode::pack_elem_attrs(attr_start, attr_count);
        let packed_name = CompactNode::pack_elem_name(name_len as u16, tag_colon_u16);

        // Fused leaf `<tag xmlns:... attrs...>clean_text</tag>` (hits every
        // `<saml:AttributeValue xmlns:xsi="..." xsi:type="xs:string">...</saml:AttributeValue>`!)
        if !self_closing && byte_end < bytes.len() && bytes[byte_end] != b'<' {
            let (text_end, is_lt) = blk.scan_content_clean(bytes, byte_end);
            if is_lt {
                let close_after_name = text_end + 2 + name_len;
                if close_after_name < bytes.len()
                    && bytes[text_end + 1] == b'/'
                    && bytes[close_after_name] == b'>'
                    && eq_same_len(
                        &bytes[text_end + 2..close_after_name],
                        &bytes[name_start..name_start + name_len],
                    )
                {
                    let close_end = close_after_name + 1;
                    let nid = self.tree.push_elem_and_text(
                        parent,
                        CompactNode {
                            kind: KIND_ELEMENT,
                            flags: elem_flags,
                            ns_id: tag_ns_id,
                            parent: IDX_NONE,
                            first_child: IDX_NONE,
                            last_child: IDX_NONE,
                            next_sibling: IDX_NONE,
                            prev_sibling: IDX_NONE,
                            byte_pos: start_pos as u32,
                            byte_end_pos: close_end as u32,
                            aux1: packed_attrs,
                            aux2: packed_name,
                        },
                        byte_end as u32,
                        text_end as u32,
                    );
                    if ns_decl_count > 0 {
                        if self.tree.ns_decl_ranges.capacity() == 0 {
                            self.tree
                                .ns_decl_ranges
                                .reserve((input.len() / 512).clamp(16, 128));
                        }
                        self.tree.ns_decl_ranges.push(NsDeclRange {
                            node_id: nid,
                            start: ns_decl_start as u32,
                            len: ns_decl_count as u32,
                        });
                    }
                    if pushed_ns {
                        self.pop_ns_scope();
                    }
                    return Ok(close_end);
                }
                let nid = self.tree.push_elem_and_text(
                    parent,
                    CompactNode {
                        kind: KIND_ELEMENT,
                        flags: elem_flags,
                        ns_id: tag_ns_id,
                        parent: IDX_NONE,
                        first_child: IDX_NONE,
                        last_child: IDX_NONE,
                        next_sibling: IDX_NONE,
                        prev_sibling: IDX_NONE,
                        byte_pos: start_pos as u32,
                        byte_end_pos: 0,
                        aux1: packed_attrs,
                        aux2: packed_name,
                    },
                    byte_end as u32,
                    text_end as u32,
                );
                if ns_decl_count > 0 {
                    if self.tree.ns_decl_ranges.capacity() == 0 {
                        self.tree
                            .ns_decl_ranges
                            .reserve((input.len() / 512).clamp(16, 128));
                    }
                    self.tree.ns_decl_ranges.push(NsDeclRange {
                        node_id: nid,
                        start: ns_decl_start as u32,
                        len: ns_decl_count as u32,
                    });
                }
                self.open
                    .push_open(nid, parent, name_start as u32, name_len as u16, pushed_ns);
                self.cur_parent = nid;
                return Ok(text_end);
            }
            let nid = self.tree.push_child(
                parent,
                CompactNode {
                    kind: KIND_ELEMENT,
                    flags: elem_flags,
                    ns_id: tag_ns_id,
                    parent: IDX_NONE,
                    first_child: IDX_NONE,
                    last_child: IDX_NONE,
                    next_sibling: IDX_NONE,
                    prev_sibling: IDX_NONE,
                    byte_pos: start_pos as u32,
                    byte_end_pos: 0,
                    aux1: packed_attrs,
                    aux2: packed_name,
                },
            );
            if ns_decl_count > 0 {
                if self.tree.ns_decl_ranges.capacity() == 0 {
                    self.tree.ns_decl_ranges.reserve(16);
                }
                self.tree.ns_decl_ranges.push(NsDeclRange {
                    node_id: nid,
                    start: ns_decl_start as u32,
                    len: ns_decl_count as u32,
                });
            }
            self.open
                .push_open(nid, parent, name_start as u32, name_len as u16, pushed_ns);
            self.cur_parent = nid;
            self.scan_text_slow_blk(blk, byte_end, text_end)?;
            return Ok(self.cursor.pos);
        }

        let nid = self.tree.push_child(
            parent,
            CompactNode {
                kind: KIND_ELEMENT,
                flags: elem_flags,
                ns_id: tag_ns_id,
                parent: IDX_NONE,
                first_child: IDX_NONE,
                last_child: IDX_NONE,
                next_sibling: IDX_NONE,
                prev_sibling: IDX_NONE,
                byte_pos: start_pos as u32,
                byte_end_pos: if self_closing { byte_end as u32 } else { 0 },
                aux1: packed_attrs,
                aux2: packed_name,
            },
        );
        if ns_decl_count > 0 {
            if self.tree.ns_decl_ranges.capacity() == 0 {
                self.tree.ns_decl_ranges.reserve(16);
            }
            self.tree.ns_decl_ranges.push(NsDeclRange {
                node_id: nid,
                start: ns_decl_start as u32,
                len: ns_decl_count as u32,
            });
        }
        if self_closing {
            if pushed_ns {
                self.pop_ns_scope();
            }
        } else {
            self.open
                .push_open(nid, parent, name_start as u32, name_len as u16, pushed_ns);
            self.cur_parent = nid;
        }
        Ok(byte_end)
    }

    /// Unified streaming 256-byte AVX2 bitmask parser loop for x86_64.
    ///
    /// Classifies 256 bytes ONCE in `Block256::load_full_256`, then parses
    /// start tags (0-attr and fast unprefixed attrs sharing one compact post-tag
    /// path), fused `<tag>text</tag>` leaves, text runs, and closing tags using
    /// pure integer `tzcnt`/`bzhi` with zero per-token SIMD calls.
    #[target_feature(enable = "avx2,bmi1,bmi2")]
    #[inline(never)]
    unsafe fn run_content_avx2(&mut self) -> Result<(), FastErr> {
        let bytes = self.cursor.input.as_bytes();
        let mut blk = crate::simd::Block64::EMPTY;
        let mut pos = self.cursor.pos;

        while !self.open.is_empty() {
            if pos >= bytes.len() {
                self.cursor.pos = pos;
                return self.fail_eof();
            }

            if bytes[pos] != b'<' {
                let (end, is_lt) = blk.scan_content_clean(bytes, pos);
                if is_lt {
                    if end > pos {
                        self.tree.push_child(
                            self.cur_parent,
                            CompactNode {
                                kind: KIND_TEXT,
                                flags: 0,
                                ns_id: NS_NONE,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: pos as u32,
                                byte_end_pos: end as u32,
                                aux1: 0,
                                aux2: 0,
                            },
                        );
                    }
                    pos = end;
                } else {
                    self.scan_text_slow_blk(&mut blk, pos, end)?;
                    pos = self.cursor.pos;
                    continue;
                }
            }

            // Here `bytes[pos] == b'<'` is guaranteed.
            let next_b = match bytes.get(pos + 1).copied() {
                Some(b) => b,
                None => {
                    self.cursor.pos = pos;
                    return self.fail_eof();
                }
            };

            match next_b {
                b'/' => {
                    let Some(open) = self.open.pop() else {
                        self.cursor.pos = pos;
                        return self.fail_wf("Unexpected end tag");
                    };
                    self.cur_parent = open.parent_id();
                    let name_pos = pos + 2;
                    let expected_len = open.name_len();
                    let after_name = name_pos + expected_len;
                    let exp_start = open.name_start();
                    if after_name < bytes.len()
                        && bytes[after_name] == b'>'
                        && eq_same_len(
                            &bytes[name_pos..after_name],
                            &bytes[exp_start..exp_start + expected_len],
                        )
                    {
                        let byte_end = after_name + 1;
                        pos = byte_end;
                        self.tree.nodes[open.node_id() as usize].byte_end_pos = byte_end as u32;
                        if open.pushed_ns() {
                            self.pop_ns_scope();
                        }
                    } else {
                        self.cursor.pos = pos;
                        self.scan_end_element_slow(open)?;
                        pos = self.cursor.pos;
                    }
                    continue;
                }
                b'!' => {
                    self.cursor.pos = pos;
                    self.scan_bang()?;
                    pos = self.cursor.pos;
                    continue;
                }
                b'?' => {
                    self.cursor.pos = pos;
                    self.scan_pi()?;
                    pos = self.cursor.pos;
                    continue;
                }
                _ => {}
            }

            // ── Start Element (`<name ...>`) ──────────────────────────────
            if (self.open.len() as u32) >= self.max_depth {
                self.cursor.pos = pos;
                let err = XmlError::parse(
                    format!(
                        "Element nesting exceeds maximum depth of {}",
                        self.max_depth
                    ),
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }

            if !is_ascii_name_start(next_b) {
                self.cursor.pos = pos;
                self.scan_start_element_generic()?;
                pos = self.cursor.pos;
                continue;
            }

            let start_pos = pos;
            let name_start = pos + 1;
            let (name_end, cont_colon) = blk.scan_name_and_colon_end(bytes, name_start + 1);
            let name_len = name_end - name_start;
            if name_len > u16::MAX as usize {
                return Err(FastErr::Overflow);
            }

            let Some(&nb) = bytes.get(name_end) else {
                self.cursor.pos = pos;
                self.scan_start_element_generic()?;
                pos = self.cursor.pos;
                continue;
            };

            if nb != b'>' && nb != b' ' && nb != b'/' {
                self.cursor.pos = pos;
                self.scan_start_element_generic()?;
                pos = self.cursor.pos;
                continue;
            }

            let tag_colon_u16 = if !self.ns_aware
                || next_b == b':'
                || cont_colon == COLON_NONE
                || (cont_colon as usize + 1 == name_len - 1)
            {
                if self.ns_aware && (next_b == b':' || cont_colon != COLON_NONE) {
                    self.tree.compact_serializable = false;
                }
                COLON_NONE
            } else {
                self.mark_if_anomalous_qname(bytes, name_start, name_len, cont_colon + 1);
                cont_colon + 1
            };

            let byte_end: usize;
            let self_closing: bool;
            let packed_attrs: u32;

            if nb == b'>' {
                byte_end = name_end + 1;
                self_closing = false;
                packed_attrs = 0;
            } else if nb == b' ' {
                let first_attr_pos = name_end + 1;
                let mut apos = first_attr_pos;
                let attr_start = self.tree.attrs.len();
                let mut attr_avail = self.tree.attrs.capacity() - attr_start;
                let mut attrs_ptr = self.tree.attrs.as_mut_ptr().add(attr_start);
                let mut attr_count = 0usize;
                let mut fast_ok = true;

                loop {
                    if apos >= bytes.len() {
                        fast_ok = false;
                        break;
                    }
                    let mut ab = bytes[apos];
                    if ab == b' ' {
                        while apos < bytes.len() && bytes[apos] == b' ' {
                            apos += 1;
                        }
                        if apos >= bytes.len() {
                            fast_ok = false;
                            break;
                        }
                        ab = bytes[apos];
                    }
                    if ab == b'>' || ab == b'/' {
                        break;
                    }
                    if ab == b'x' || !((ab | 0x20).wrapping_sub(b'a') < 26 || ab == b'_') {
                        fast_ok = false;
                        break;
                    }
                    let an_end = blk.scan_ncname_end(bytes, apos + 1);
                    if an_end + 1 >= bytes.len()
                        || (bytes.as_ptr().add(an_end) as *const u16).read_unaligned()
                            != u16::from_ne_bytes(*b"=\"")
                    {
                        fast_ok = false;
                        break;
                    }
                    let an_len = an_end - apos;
                    if an_len > ATTR_NAME_LEN_MAX {
                        return Err(FastErr::Overflow);
                    }
                    let vs = an_end + 2;
                    let (ve, is_dq) = blk.scan_attr_dquote_clean_pos(bytes, vs);
                    let (stored_vs, stored_vl, next_apos) = if is_dq {
                        (vs as u32, (ve - vs) as u32, ve + 1)
                    } else if let Some((na, svs, svl)) =
                        self.scan_attr_entities_blk(&mut blk, vs, ve)?
                    {
                        (svs, svl, na)
                    } else {
                        fast_ok = false;
                        break;
                    };
                    if attr_count == attr_avail {
                        self.tree.attrs.set_len(attr_start + attr_count);
                        self.tree.grow_attrs();
                        attr_avail = self.tree.attrs.capacity() - attr_start;
                        attrs_ptr = self.tree.attrs.as_mut_ptr().add(attr_start);
                    }
                    attrs_ptr.add(attr_count).write(CompactAttr::new(
                        apos as u32,
                        an_len,
                        ATTR_COLON_NONE,
                        stored_vs,
                        stored_vl,
                        NS_NONE,
                    ));
                    attr_count += 1;
                    apos = next_apos;
                    if apos >= bytes.len() {
                        fast_ok = false;
                        break;
                    }
                    let after = bytes[apos];
                    if after == b' ' {
                        apos += 1;
                    } else if after == b'>' || after == b'/' {
                        break;
                    } else {
                        fast_ok = false;
                        break;
                    }
                }
                self.tree.attrs.set_len(attr_start + attr_count);

                if !fast_ok {
                    self.tree.attrs.truncate(attr_start);
                    pos = self.scan_start_element_attrs_blk(
                        &mut blk,
                        start_pos,
                        name_start,
                        name_len,
                        tag_colon_u16,
                        first_attr_pos,
                    )?;
                    continue;
                }

                if bytes[apos] == b'>' {
                    byte_end = apos + 1;
                    self_closing = false;
                } else if apos + 1 < bytes.len() && bytes[apos + 1] == b'>' {
                    byte_end = apos + 2;
                    self_closing = true;
                } else {
                    self.tree.attrs.truncate(attr_start);
                    pos = self.scan_start_element_attrs_blk(
                        &mut blk,
                        start_pos,
                        name_start,
                        name_len,
                        tag_colon_u16,
                        first_attr_pos,
                    )?;
                    continue;
                }

                if attr_start > ELEM_ATTR_START_MAX || attr_count > ELEM_ATTR_LEN_MAX {
                    return Err(FastErr::Overflow);
                }

                if attr_count == 2 {
                    let a0 = self.tree.attrs[attr_start];
                    let a1 = self.tree.attrs[attr_start + 1];
                    let l0 = a0.name_len();
                    if l0 == a1.name_len()
                        && eq_same_len(
                            &bytes[a0.name_start as usize..a0.name_start as usize + l0],
                            &bytes[a1.name_start as usize..a1.name_start as usize + l0],
                        )
                    {
                        return self.fail_dup_unprefixed_attr(
                            a1.name_start as usize,
                            l0,
                            byte_end,
                            false,
                        );
                    }
                } else if attr_count > 2 {
                    let attr_end = attr_start + attr_count;
                    for i in (attr_start + 1)..attr_end {
                        let a = self.tree.attrs[i];
                        let as_ = a.name_start as usize;
                        let al = a.name_len();
                        for j in attr_start..i {
                            let ex = self.tree.attrs[j];
                            if ex.name_len() == al
                                && eq_same_len(
                                    &bytes[ex.name_start as usize..ex.name_start as usize + al],
                                    &bytes[as_..as_ + al],
                                )
                            {
                                return self.fail_dup_unprefixed_attr(as_, al, byte_end, false);
                            }
                        }
                    }
                }

                packed_attrs = CompactNode::pack_elem_attrs(attr_start, attr_count);
            } else {
                // `nb == b'/'`
                if name_end + 1 < bytes.len() && bytes[name_end + 1] == b'>' {
                    byte_end = name_end + 2;
                    self_closing = true;
                    packed_attrs = 0;
                } else {
                    self.cursor.pos = name_end;
                    return self.fail_parse("Expected '/>'");
                }
            }

            // ── Shared post-start-tag path (0-attr AND attributed elements!) ──
            let tag_ns_id = if self.ns_aware {
                if tag_colon_u16 != COLON_NONE {
                    self.resolve_prefix(
                        &bytes[name_start..name_start + tag_colon_u16 as usize],
                        byte_end,
                    )?
                } else {
                    self.default_ns_id
                }
            } else {
                NS_NONE
            };

            let parent = self.cur_parent;
            let packed_name = CompactNode::pack_elem_name(name_len as u16, tag_colon_u16);

            if !self_closing && byte_end < bytes.len() && bytes[byte_end] != b'<' {
                let (text_end, is_lt) = blk.scan_content_clean(bytes, byte_end);
                if is_lt {
                    let close_after_name = text_end + 2 + name_len;
                    if close_after_name < bytes.len()
                        && bytes[text_end + 1] == b'/'
                        && bytes[close_after_name] == b'>'
                        && eq_same_len(
                            &bytes[text_end + 2..close_after_name],
                            &bytes[name_start..name_start + name_len],
                        )
                    {
                        let close_end = close_after_name + 1;
                        self.tree.push_elem_and_text(
                            parent,
                            CompactNode {
                                kind: KIND_ELEMENT,
                                flags: 0,
                                ns_id: tag_ns_id,
                                parent: IDX_NONE,
                                first_child: IDX_NONE,
                                last_child: IDX_NONE,
                                next_sibling: IDX_NONE,
                                prev_sibling: IDX_NONE,
                                byte_pos: start_pos as u32,
                                byte_end_pos: close_end as u32,
                                aux1: packed_attrs,
                                aux2: packed_name,
                            },
                            byte_end as u32,
                            text_end as u32,
                        );
                        pos = close_end;
                        continue;
                    }
                    let nid = self.tree.push_elem_and_text(
                        parent,
                        CompactNode {
                            kind: KIND_ELEMENT,
                            flags: 0,
                            ns_id: tag_ns_id,
                            parent: IDX_NONE,
                            first_child: IDX_NONE,
                            last_child: IDX_NONE,
                            next_sibling: IDX_NONE,
                            prev_sibling: IDX_NONE,
                            byte_pos: start_pos as u32,
                            byte_end_pos: 0,
                            aux1: packed_attrs,
                            aux2: packed_name,
                        },
                        byte_end as u32,
                        text_end as u32,
                    );
                    self.open
                        .push_open(nid, parent, name_start as u32, name_len as u16, false);
                    self.cur_parent = nid;
                    pos = text_end;
                    continue;
                } else {
                    let nid = self.tree.push_child(
                        parent,
                        CompactNode {
                            kind: KIND_ELEMENT,
                            flags: 0,
                            ns_id: tag_ns_id,
                            parent: IDX_NONE,
                            first_child: IDX_NONE,
                            last_child: IDX_NONE,
                            next_sibling: IDX_NONE,
                            prev_sibling: IDX_NONE,
                            byte_pos: start_pos as u32,
                            byte_end_pos: 0,
                            aux1: packed_attrs,
                            aux2: packed_name,
                        },
                    );
                    self.open
                        .push_open(nid, parent, name_start as u32, name_len as u16, false);
                    self.cur_parent = nid;
                    self.scan_text_slow_blk(&mut blk, byte_end, text_end)?;
                    pos = self.cursor.pos;
                    continue;
                }
            }

            let nid = self.tree.push_child(
                parent,
                CompactNode {
                    kind: KIND_ELEMENT,
                    flags: 0,
                    ns_id: tag_ns_id,
                    parent: IDX_NONE,
                    first_child: IDX_NONE,
                    last_child: IDX_NONE,
                    next_sibling: IDX_NONE,
                    prev_sibling: IDX_NONE,
                    byte_pos: start_pos as u32,
                    byte_end_pos: if self_closing { byte_end as u32 } else { 0 },
                    aux1: packed_attrs,
                    aux2: packed_name,
                },
            );
            if !self_closing {
                self.open
                    .push_open(nid, parent, name_start as u32, name_len as u16, false);
                self.cur_parent = nid;
            }
            pos = byte_end;
        }
        self.cursor.pos = pos;
        Ok(())
    }
}

/// Parse an XML document directly into a flat, low-allocation [`CompactTree`].
/// Returns [`CompactOutcome::Overflow`] only if the input exceeds compact
/// index bounds (`>= 2 GiB`, `> 1023` attrs on one element, etc.).
pub(crate) fn parse_compact<'a>(
    input: &'a str,
    namespace_aware: bool,
    max_depth: u32,
    max_entity_expansion: usize,
    forbid_dtd: bool,
    forbid_entities: bool,
) -> CompactOutcome<'a> {
    if input.len() >= (VAL_OWNED_BIT as usize) {
        return CompactOutcome::Overflow;
    }
    let node_cap = if input.len() >= 256 * 1024 {
        input.len() / 14
    } else {
        (input.len() / 28).max(16)
    };
    let attr_cap = (input.len() / 40).max(8);
    let mut parser = CompactParser {
        cursor: Cursor::new(input),
        tree: CompactTree::with_capacity(node_cap, attr_cap),
        xml_declaration: None,
        doctype: None,
        ns_aware: namespace_aware,
        max_depth,
        forbid_dtd,
        forbid_entities,
        seen_doctype: false,
        entities: EntityMap::default(),
        entity_cache: EntityCache::default(),
        entity_budget: max_entity_expansion,
        cur_parent: 0,
        open: InlineStack::new(CompactOpen::ZERO),
        ns_bindings: InlineStack::new(NsBinding::EMPTY),
        ns_scope_marks: InlineStack::new(0),
        default_ns_id: NS_NONE,
        default_ns_stack: InlineStack::new(NS_NONE),
        cache_prefix: b"",
        cache_ns_id: NS_NONE,
        last_error: None,
    };

    match parser.run() {
        Ok(()) => {
            parser.tree.tree_node_len = parser.tree.nodes.len() as u32;
            parser.tree.namespace_aware = namespace_aware;
            if !namespace_aware {
                parser.tree.compact_serializable = false;
            }
            let doc =
                Document::from_compact(input, parser.tree, parser.xml_declaration, parser.doctype);
            if doc.document_element().is_none() {
                return CompactOutcome::Err(XmlError::well_formedness(
                    "Document must have a root element",
                    0,
                    0,
                ));
            }
            CompactOutcome::Ok(doc)
        }
        Err(FastErr::Xml) => {
            CompactOutcome::Err(parser.last_error.take().unwrap_or(XmlError::UnexpectedEof))
        }
        Err(FastErr::Overflow) => CompactOutcome::Overflow,
    }
}

#[cfg(test)]
mod attribute_storage_tests {
    use super::*;

    fn root_tree() -> CompactTree<'static> {
        CompactTree::new_single_element("root", None, None, &[]).unwrap()
    }

    fn set(tree: &mut CompactTree<'_>, id: usize, name: &str, value: &str) {
        tree.set_attribute_compact(id, "", name, None, None, value)
            .unwrap();
    }

    #[test]
    fn slot_pressure_preserves_the_edit_arena() {
        let mut tree = root_tree();
        let other = tree
            .import_subtree_from(&root_tree(), "", 1, &[], Some(1), "")
            .unwrap();
        set(&mut tree, 1, "big", &"x".repeat(1 << 20));
        tree.edit_strings_mut().reserve(65536);
        let start = tree.edit_str().as_ptr();
        // Alternate nodes so each added attribute abandons a range.
        // Leave a few dead string bytes below the string GC threshold.
        set(&mut tree, 1, "small", "old");
        set(&mut tree, other, "anchor", "x");
        set(&mut tree, 1, "small", "longer");
        let mut collected = false;
        for i in 0..64 {
            let before = tree.dead_attr_slots;
            set(&mut tree, 1, &format!("a{i}"), "x");
            set(&mut tree, other, &format!("b{i}"), "y");
            collected |= tree.dead_attr_slots < before;
        }
        assert!(collected);
        assert_eq!(tree.edit_str().as_ptr(), start);
        assert_eq!(tree.edit_dead_bytes, 3);
    }

    #[test]
    fn large_tail_attribute_releases_capacity_after_shrink_and_removal() {
        let mut tree = root_tree();
        set(&mut tree, 1, "keep", "x");
        let large = "q".repeat(65536);
        set(&mut tree, 1, "tail", &large);
        set(&mut tree, 1, "tail", "z");
        assert!(tree.edit_strings.as_ref().unwrap().capacity() < 4096);
        set(&mut tree, 1, "tail", &large);
        tree.remove_attribute_compact(1, "", "tail", None).unwrap();
        assert!(tree.edit_strings.as_ref().unwrap().capacity() < 4096);
        assert_eq!(tree.edit_str(), "keepx");
    }

    #[test]
    fn attribute_cache_invalidation_is_local_even_after_repacking() {
        let mut tree = root_tree();
        let other = tree
            .import_subtree_from(&root_tree(), "", 1, &[], Some(1), "")
            .unwrap();
        set(&mut tree, other, "keep", "original");
        tree.get_node_kind("", other).unwrap();
        for value in ["one", "two", "z", "", "three"] {
            tree.get_node_kind("", 1).unwrap();
            set(&mut tree, 1, "edit", value);
            assert!(tree.compact_attr_storage());
            let cache = tree.view_cache.get().unwrap();
            assert!(cache[1].get().is_none());
            let Some(NodeKind::Element(element)) = cache[other].get() else {
                panic!("unmodified element lost its cached view");
            };
            assert_eq!(element.attributes[0].value, "original");
            let Some(NodeKind::Element(root)) = tree.get_node_kind("", 1) else {
                panic!("missing element");
            };
            assert_eq!(root.attributes[0].value, value);
        }
        tree.remove_attribute_compact(1, "", "edit", None).unwrap();
        let cache = tree.view_cache.get().unwrap();
        assert!(cache[1].get().is_none());
        assert!(cache[other].get().is_some());
    }

    #[test]
    fn failed_import_rolls_back_namespace_ids_and_rebinds_cache() {
        let mut tree = root_tree();
        tree.namespaces = (0..NS_NONE - 1)
            .map(|i| Cow::Owned(format!("urn:{i}")))
            .collect();
        let mut cache = NsInternCache::default();
        let source = root_tree();
        let before = tree.namespaces.len();
        let result = tree.import_subtree_from_mode_cached(
            &source,
            "",
            1,
            &[("a", "urn:first"), ("b", "urn:second")],
            Some(1),
            false,
            "",
            Some(&mut cache),
            false,
        );
        assert_eq!(result, None);
        assert_eq!(tree.namespaces.len(), before);
        assert_eq!(tree.nodes.len(), 2);
        let mut cache = Some(&mut cache);
        assert_eq!(
            tree.intern_namespace_str_cached("urn:replacement", &mut cache),
            Some(before as u16)
        );
        assert_eq!(
            tree.intern_namespace_str_cached("urn:first", &mut cache),
            None
        );
    }

    #[test]
    fn compact_import_reclaims_dead_destination_records_at_capacity() {
        let mut tree = root_tree();
        set(&mut tree, 1, "a", "1");
        let mut source = root_tree();
        set(&mut source, 1, "b", "2");
        tree.import_subtree_from(&source, "", 1, &[], Some(1), "")
            .unwrap();
        set(&mut tree, 1, "c", "3");
        assert_eq!(tree.attrs.len(), 4);
        assert_eq!(tree.dead_attr_slots, 1);
        assert_eq!(tree.ensure_import_attr_capacity(usize::MAX, 1, 4), None);
        assert_eq!(tree.ensure_import_attr_capacity(3, 1, 4), None);
        assert_eq!(tree.attrs.len(), 4);
        tree.ensure_import_attr_capacity(2, 1, 4).unwrap();
        assert_eq!(tree.attrs.len(), 3);
        tree.import_subtree_from(&source, "", 1, &[], Some(1), "")
            .unwrap();
        assert_eq!(tree.attrs.len(), 4);
        assert_eq!(tree.elem_attrs(tree.nodes[1]).len(), 2);
    }
    #[test]
    fn compact_import_capacity_checks_range_starts_not_slot_counts() {
        let mut tree = root_tree();
        set(&mut tree, 1, "a", "1");
        set(&mut tree, 1, "b", "2");
        set(&mut tree, 1, "c", "3");
        let live = tree.attrs.len() - tree.dead_attr_slots as usize;
        assert_eq!(live, 3);
        let len = tree.attrs.len();

        // No attributes: nothing is packed, however full the arena is.
        tree.ensure_import_attr_capacity(0, 0, 0).unwrap();
        // One range may start exactly at the limit and extend past it.
        tree.ensure_import_attr_capacity(5, 5, len).unwrap();
        // Two ranges: the second starts past the limit.
        assert_eq!(tree.ensure_import_attr_capacity(5, 2, live), None);
        tree.ensure_import_attr_capacity(5, 2, live + 3).unwrap();
        assert_eq!(tree.attrs.len(), live);

        // An imported element without attributes records start 0.
        let mut source = root_tree();
        let child = tree
            .import_subtree_from(&source, "", 1, &[], Some(1), "")
            .unwrap();
        assert_eq!(tree.nodes[child].elem_attr_start(), 0);
        assert_eq!(tree.nodes[child].elem_attr_len(), 0);
        assert!(tree.elem_attrs(tree.nodes[child]).is_empty());
        // One with attributes still records the arena position.
        set(&mut source, 1, "d", "4");
        let child = tree
            .import_subtree_from(&source, "", 1, &[], Some(1), "")
            .unwrap();
        assert_eq!(tree.nodes[child].elem_attr_start(), live);
        assert_eq!(tree.elem_attrs(tree.nodes[child]).len(), 1);
    }
}
