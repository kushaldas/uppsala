//! Streaming Canonical XML 1.0 (Inclusive & Exclusive) directly over
//! [`Document`]'s compact or mutable arena.
//!
//! Implements W3C Canonical XML Version 1.0 (`REC-xml-c14n-20010315`) and W3C
//! Exclusive XML Canonicalization Version 1.0 (`REC-xml-exc-c14n-20020718`).
//!
//! Emits canonical UTF-8 bytes in bounded chunks (at most 256 KiB) via a caller
//! callback without materializing `NodeKind` views or allocating an
//! intermediate whole-document buffer. Includes:
//!
//! - A specialized direct `CompactTree` walker (`visit_compact_root`) for
//!   parser-validated, namespace-clean documents that bypasses `DocStorage`
//!   dispatch, streams namespace declarations, caches prefix lookups in a
//!   single cache line, and uses single-pass AVX2/SSE2 escaping.
//! - A reconciling generic walker (`visit_root`) for mutable DOMs and leniently
//!   parsed documents with anomalous QNames, enforcing XML 1.0 / Namespaces 1.0
//!   sanitization and prefix reconciliation before emitting canonical bytes.

use crate::compact::{
    CompactTree, COLON_NONE, FLAG_HAS_NS_DECLS, FLAG_OWNED_STR, IDX_NONE, KIND_CDATA, KIND_COMMENT,
    KIND_ELEMENT, KIND_PI, KIND_TEXT, NS_NONE,
};
use crate::dom::{DocStorage, Document, NodeId, NodeKindTag};
use crate::simd::{find_byte, scan_c14n_attr_clean, scan_c14n_text_clean};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

pub use crate::simd::{
    scan_c14n_attr_clean as simd_scan_c14n_attr_clean,
    scan_c14n_text_clean as simd_scan_c14n_text_clean,
    scan_name_continuation_and_colon as simd_scan_name_continuation_and_colon,
};

/// The reserved XML namespace URI (`xml:` prefix, implicitly bound).
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
/// The reserved XMLNS namespace URI (never declarable per Namespaces 1.0 §3).
const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";
/// UTF-8 encoding of U+FFFD REPLACEMENT CHARACTER used to sanitize XML 1.0
/// forbidden characters in programmatically constructed DOMs.
const UTF8_REPLACEMENT: &[u8] = "\u{FFFD}".as_bytes();
/// Maximum size (in bytes) of any single chunk delivered to the caller callback.
const CHUNK_CAPACITY: usize = 256 * 1024;
/// Soft flush watermark leaving 16 KiB of headroom below [`CHUNK_CAPACITY`] so
/// short markup delimiters never overflow the chunk cap.
const CHUNK_FLUSH_THRESHOLD: usize = 240 * 1024;
/// Sentinel `CompactAttr::colon_off` indicating an unprefixed attribute name.
const ATTR_COLON_NONE: u8 = 0xFF;

/// Lookup table of bytes that must be entity-escaped in C14N text nodes
/// (W3C C14N 1.0 §2.3: `&`, `<`, `>`, and `#xD`).
static TEXT_ESC_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 1;
    t[b'>' as usize] = 1;
    t[b'\r' as usize] = 1;
    t
};

/// Lookup table of bytes that must be entity-escaped in C14N attribute values
/// (W3C C14N 1.0 §2.3: `&`, `<`, `"`, `#x9`, `#xA`, and `#xD`).
static ATTR_ESC_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 1;
    t[b'"' as usize] = 1;
    t[b'\t' as usize] = 1;
    t[b'\n' as usize] = 1;
    t[b'\r' as usize] = 1;
    t
};

/// Options for [`Document::stream_c14n_chunks`].
#[derive(Debug, Clone)]
pub struct C14nStreamOptions<'a> {
    /// `true` for Exclusive C14N 1.0, `false` for Inclusive C14N 1.0.
    pub exclusive: bool,
    /// Whether to emit comment nodes.
    pub with_comments: bool,
    /// Whether to emit comments/PIs outside the document element.
    pub include_top_level_misc: bool,
    /// InclusiveNamespaces PrefixList (used only when `exclusive == true`).
    pub inclusive_prefixes: &'a [&'a str],
    /// Optional subtree root to exclude (e.g. an enveloped `<ds:Signature>`).
    pub skip_node: Option<NodeId>,
    /// Unqualified ID attribute local names to check for duplicates (in
    /// addition to `xml:id`). Empty disables duplicate-ID checking.
    pub id_attrs: &'a [&'a str],
    /// Pre-existing ID values (e.g. from a skipped `<ds:Signature>`) seeded
    /// into the duplicate-ID detector.
    pub initial_ids: &'a [&'a str],
    /// Optional expected ID value on the document element.
    pub expected_root_id: Option<&'a str>,
}

/// Summary metadata gathered during [`Document::stream_c14n_chunks`].
#[derive(Debug, Clone)]
pub struct C14nStreamResult {
    /// Document element's own namespace declarations `(prefix, uri)`.
    pub root_ns_decls: Vec<(String, String)>,
    /// Whether the document element carried an ID matching `expected_root_id`.
    pub root_id_matched: bool,
    /// Whether the document element carried any `xml:*` attributes.
    pub root_has_xml_attrs: bool,
    /// First duplicate ID value encountered in canonical attribute order, if any.
    pub duplicate_id: Option<String>,
}

/// Error returned by [`Document::stream_c14n_chunks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum C14nStreamError<E> {
    /// Canonical XML 1.0 forbids relative namespace URIs (W3C C14N 1.0 §2.1, §4.7).
    RelativeNamespaceUri(String),
    /// Canonical XML 1.0 requires DTD processing (default attributes, tokenized
    /// attribute normalization, external subsets, and markup-producing entity
    /// expansions) that Uppsala's non-validating parser does not preserve in
    /// the DOM.
    UnsupportedDtd,
    /// Error returned by the caller-supplied chunk callback.
    Callback(E),
}

impl<E: std::fmt::Display> std::fmt::Display for C14nStreamError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RelativeNamespaceUri(uri) => {
                write!(f, "Canonical XML 1.0 forbids relative namespace URI: {uri}")
            }
            Self::UnsupportedDtd => {
                write!(
                    f,
                    "Canonical XML 1.0 over documents with a DOCTYPE/DTD is unsupported"
                )
            }
            Self::Callback(err) => std::fmt::Display::fmt(err, f),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for C14nStreamError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RelativeNamespaceUri(_) | Self::UnsupportedDtd => None,
            Self::Callback(err) => Some(err),
        }
    }
}

/// Normalize an attribute/ID value by replacing XML 1.0 forbidden characters
/// (`!writer::is_xml_char`) with U+FFFD, borrowing `s` with zero allocation
/// when all characters are valid XML 1.0 characters.
#[inline]
fn sanitize_xml_value<'a>(s: &'a str) -> Cow<'a, str> {
    if s.bytes()
        .all(|b| (0x20..0x80).contains(&b) || b == b'\t' || b == b'\n' || b == b'\r')
        || s.chars().all(crate::writer::is_xml_char)
    {
        return Cow::Borrowed(s);
    }
    Cow::Owned(s.chars().map(crate::writer::sanitized_xml_char).collect())
}

/// Returns `true` if `uri` is a non-empty relative namespace URI (i.e. lacks an
/// RFC 3986 scheme `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":"`).
///
/// Empty strings represent default-namespace undeclaration (`xmlns=""`) and are
/// valid.
#[inline]
fn is_relative_namespace_uri(uri: &str) -> bool {
    let bytes = uri.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !bytes[0].is_ascii_alphabetic() {
        return true;
    }
    for &b in &bytes[1..] {
        if b == b':' {
            return false;
        }
        if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.') {
            return true;
        }
    }
    true
}

/// Returns `true` for namespace declarations that violate XML Namespaces 1.0
/// reserved-binding or empty-prefix-binding rules:
/// - declaring the `xmlns` prefix (`xmlns:xmlns="..."`),
/// - binding `xml` to any URI other than the XML namespace,
/// - binding any prefix other than `xml` to the XML namespace,
/// - binding any prefix (or the default namespace) to the XMLNS namespace, or
/// - binding a non-empty prefix to an empty URI (`xmlns:p=""`, forbidden in
///   XML Namespaces 1.0 §2.1 / §3; only the default `xmlns=""` may be empty).
#[inline(always)]
fn is_reserved_invalid_ns_decl(pfx: &str, uri: &str) -> bool {
    pfx == "xmlns"
        || (pfx == "xml" && uri != XML_NS)
        || (uri == XML_NS && pfx != "xml")
        || uri == XMLNS_NS
        || (!pfx.is_empty() && uri.is_empty())
}

/// Effective namespace declarations on the document element, supporting O(1)
/// direct appends on the validated compact path and lazily indexed O(1)
/// deduplication on the reconciling mutable path.
struct RootNsDecls<'a> {
    decls: Vec<(String, Option<NsUri<'a>>)>,
    /// Lazily populated prefix -> index map once `decls.len() > 16`.
    index: Option<HashMap<String, usize>>,
}

impl<'a> RootNsDecls<'a> {
    #[inline]
    fn new() -> Self {
        Self {
            decls: Vec::new(),
            index: None,
        }
    }

    /// Append a validated compact declaration. The implicit XML binding and
    /// empty default declaration are omitted from the metadata.
    #[inline]
    fn push_unique(&mut self, prefix: &str, uri: &'a str) {
        if prefix != "xml" && !uri.is_empty() {
            self.decls
                .push((prefix.to_owned(), Some(NsUri::Borrowed(uri))));
        }
    }

    /// Record the current root binding while preserving declaration order.
    /// A cleared default binding is stored as a tombstone until collection.
    fn record(&mut self, prefix: &str, uri: Option<NsUri<'a>>) {
        if prefix == "xml" {
            return;
        }
        let existing = match &self.index {
            Some(map) => map.get(prefix).copied(),
            None => self.decls.iter().position(|(p, _)| p == prefix),
        };
        if let Some(idx) = existing {
            self.decls[idx].1 = uri;
            return;
        }
        if uri.is_none() {
            return;
        }
        if let Some(map) = &mut self.index {
            map.insert(prefix.to_owned(), self.decls.len());
        }
        self.decls.push((prefix.to_owned(), uri));
        if self.index.is_none() && self.decls.len() > 16 {
            self.index = Some(
                self.decls
                    .iter()
                    .enumerate()
                    .map(|(i, (p, _))| (p.clone(), i))
                    .collect(),
            );
        }
    }

    fn into_vec(self, ns: &PrefixTable<'a>) -> Vec<(String, String)> {
        self.decls
            .into_iter()
            .filter_map(|(prefix, uri)| uri.map(|uri| (prefix, ns.uri_str(uri).to_owned())))
            .collect()
    }
}

/// A namespace URI borrowed on the compact path or interned by normalized
/// value on the reconciling path.
#[derive(Clone, Copy)]
enum NsUri<'a> {
    Borrowed(&'a str),
    Interned(usize),
}

/// Fast O(1) identity key for [`NsUri`] caching (avoids hashing large URIs).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NsUriIdentity {
    Borrowed(usize, usize),
    Interned(usize),
}

impl NsUri<'_> {
    #[inline(always)]
    fn identity(self) -> NsUriIdentity {
        match self {
            NsUri::Borrowed(s) => NsUriIdentity::Borrowed(s.as_ptr() as usize, s.len()),
            NsUri::Interned(idx) => NsUriIdentity::Interned(idx),
        }
    }
}

#[inline(always)]
fn resolve_uri_str<'b>(normalized_uris: &'b [Cow<'b, str>], u: NsUri<'b>) -> &'b str {
    match u {
        NsUri::Borrowed(s) => s,
        NsUri::Interned(idx) => normalized_uris[idx].as_ref(),
    }
}

#[inline(always)]
fn uri_opt_eq(
    normalized_uris: &[Cow<'_, str>],
    a: Option<NsUri<'_>>,
    b: Option<NsUri<'_>>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(NsUri::Borrowed(sa)), Some(NsUri::Borrowed(sb))) => {
            (sa.as_ptr() == sb.as_ptr() && sa.len() == sb.len()) || sa == sb
        }
        (Some(NsUri::Interned(ia)), Some(NsUri::Interned(ib))) => ia == ib,
        (Some(ua), Some(ub)) => {
            resolve_uri_str(normalized_uris, ua) == resolve_uri_str(normalized_uris, ub)
        }
        _ => false,
    }
}

/// Zero-copy attribute representation used on the compact C14N fast path.
#[derive(Clone, Copy)]
struct C14nAttr<'a> {
    ns_uri: &'a str,
    prefix: Option<&'a str>,
    local_name: &'a str,
    value: &'a str,
}

impl C14nAttr<'_> {
    /// Compare two attributes in W3C C14N 1.0 §2.2 canonical order:
    /// unqualified attributes precede qualified attributes, with namespace URI
    /// as primary key and local name as secondary key (UTF-8 / UCS codepoint
    /// order).
    #[inline(always)]
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        match (self.ns_uri.is_empty(), other.ns_uri.is_empty()) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => self.local_name.cmp(other.local_name),
            (false, false) => {
                let ns_ord = if self.ns_uri.as_ptr() == other.ns_uri.as_ptr()
                    && self.ns_uri.len() == other.ns_uri.len()
                {
                    std::cmp::Ordering::Equal
                } else {
                    self.ns_uri.cmp(other.ns_uri)
                };
                ns_ord.then_with(|| self.local_name.cmp(other.local_name))
            }
        }
    }
}

/// Rank distinct URI slices once so sorting many attributes in the same few
/// namespaces does not repeatedly compare long, shared URI prefixes.
fn namespace_sort_ranks<'a>(
    uris: impl Iterator<Item = &'a str> + Clone,
) -> Option<HashMap<(usize, usize), usize>> {
    if !uris.clone().any(|uri| uri.len() >= 64) {
        return None;
    }
    let mut ranks = HashMap::new();
    let mut distinct = Vec::new();
    for uri in uris {
        ranks.entry(slice_identity(uri)).or_insert_with(|| {
            distinct.push(uri);
            0
        });
    }
    if distinct.len() <= 1 {
        return None;
    }
    distinct.sort_unstable();
    let mut previous = "";
    let mut rank = 0;
    for uri in distinct {
        if uri != previous {
            rank += 1;
            previous = uri;
        }
        *ranks.get_mut(&slice_identity(uri)).unwrap() = rank;
    }
    Some(ranks)
}

#[inline]
fn slice_identity(value: &str) -> (usize, usize) {
    (value.as_ptr() as usize, value.len())
}

/// Sort attributes into W3C C14N 1.0 §2.2 canonical order, using insertion
/// sort for small slices (`<= 8`) to avoid pdqsort setup overhead.
#[inline]
fn sort_attrs(attrs: &mut [C14nAttr<'_>]) {
    let len = attrs.len();
    if len <= 1 {
        return;
    }
    if len <= 8 {
        for i in 1..len {
            let mut j = i;
            while j > 0 && attrs[j].cmp_key(&attrs[j - 1]) == std::cmp::Ordering::Less {
                attrs.swap(j, j - 1);
                j -= 1;
            }
        }
    } else if let Some(ranks) = namespace_sort_ranks(attrs.iter().map(|a| a.ns_uri)) {
        attrs.sort_unstable_by_key(|attr| (ranks[&slice_identity(attr.ns_uri)], attr.local_name));
    } else {
        attrs.sort_unstable_by(|a, b| a.cmp_key(b));
    }
}

/// Effective prefix chosen for an element or attribute on the reconciling
/// generic walker path.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ResolvedPrefix {
    /// Unprefixed name (either no namespace or element in default namespace).
    None,
    /// Implicit `xml:` prefix (`http://www.w3.org/XML/1998/namespace`).
    Xml,
    /// Prefix interned at the given slot index in [`PrefixTable`].
    Slot(usize),
}

/// Reconciled attribute record buffered on the generic/mutable C14N path before
/// collision disambiguation and canonical sorting.
struct MutableC14nAttr<'a> {
    ns_uri: NsUri<'a>,
    prefix: ResolvedPrefix,
    local_name: Cow<'a, str>,
    value: &'a str,
    /// `true` when `local_name` was synthesized or repaired from an invalid
    /// programmatic name, giving non-repaired names priority during collision
    /// disambiguation.
    repaired_name: bool,
}

impl<'a> MutableC14nAttr<'a> {
    /// Compare two reconciled attributes in W3C C14N 1.0 §2.2 canonical order.
    #[inline(always)]
    fn cmp_key(&self, other: &Self, ns: &PrefixTable<'a>) -> std::cmp::Ordering {
        let a_ns = ns.uri_str(self.ns_uri);
        let b_ns = ns.uri_str(other.ns_uri);
        match (a_ns.is_empty(), b_ns.is_empty()) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => self.local_name.as_ref().cmp(other.local_name.as_ref()),
            (false, false) => {
                let ns_ord = if a_ns.as_ptr() == b_ns.as_ptr() && a_ns.len() == b_ns.len() {
                    std::cmp::Ordering::Equal
                } else {
                    a_ns.cmp(b_ns)
                };
                ns_ord.then_with(|| self.local_name.as_ref().cmp(other.local_name.as_ref()))
            }
        }
    }
}

/// Sort reconciled attributes into W3C C14N 1.0 §2.2 canonical order.
#[inline]
fn sort_mutable_attrs<'a>(attrs: &mut [MutableC14nAttr<'a>], ns: &PrefixTable<'a>) {
    let len = attrs.len();
    if len <= 1 {
        return;
    }
    if len <= 8 {
        for i in 1..len {
            let mut j = i;
            while j > 0 && attrs[j].cmp_key(&attrs[j - 1], ns) == std::cmp::Ordering::Less {
                attrs.swap(j, j - 1);
                j -= 1;
            }
        }
    } else if let Some(ranks) = namespace_sort_ranks(attrs.iter().map(|a| ns.uri_str(a.ns_uri))) {
        attrs.sort_unstable_by(|a, b| {
            let a_rank = ranks[&slice_identity(ns.uri_str(a.ns_uri))];
            let b_rank = ranks[&slice_identity(ns.uri_str(b.ns_uri))];
            a_rank
                .cmp(&b_rank)
                .then_with(|| a.local_name.cmp(&b.local_name))
        });
    } else {
        attrs.sort_unstable_by(|a, b| a.cmp_key(b, ns));
    }
}

/// Fast 6-bit hash for indexing [`PrefixTable::lookup_cache`] (64 slots).
/// Caller must ensure `pb` is non-empty.
#[inline(always)]
fn prefix_hash(pb: &[u8]) -> usize {
    let len = pb.len();
    ((pb[0] as usize).wrapping_mul(17) ^ (pb[len - 1] as usize).wrapping_mul(31) ^ len) & 63
}

/// Generation-tagged per-slot membership set with O(1) clear, insert, and lookup.
struct SlotSet {
    seen: Vec<u32>,
    epoch: u32,
}

impl SlotSet {
    fn new() -> Self {
        Self {
            seen: Vec::new(),
            epoch: 1,
        }
    }

    #[inline(always)]
    fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.seen.fill(0);
            self.epoch = 1;
        }
    }

    /// Mark `slot` present in the current epoch. Returns `true` if newly added.
    #[inline(always)]
    fn insert(&mut self, slot: usize) -> bool {
        if slot >= self.seen.len() {
            self.seen.resize(slot + 1, 0);
        }
        if self.seen[slot] == self.epoch {
            return false;
        }
        self.seen[slot] = self.epoch;
        true
    }

    #[inline(always)]
    fn contains(&self, slot: usize) -> bool {
        self.seen.get(slot).copied() == Some(self.epoch)
    }
}

/// Undo record `(slot, previous_inscope_uri, previous_preformatted_decl)`
/// pushed onto [`PrefixTable::inscope_undo`] when entering an element scope.
type InscopeUndo<'a> = (usize, Option<NsUri<'a>>);

/// Active non-empty prefix slots currently bound to a given namespace URI.
///
/// Both vectors support O(1) swap-remove via parallel per-slot position arrays
/// in [`UriIndex`], so lookup, bind, unbind, and rendered-state transitions
/// stay O(1) even when thousands of prefixes share the same URI.
struct UriSlotEntry {
    /// Non-empty, non-reserved slots with `inscope[slot] == Some(uri)`.
    inscope: Vec<usize>,
    /// Subset of `inscope` slots that also have `rendered[slot] == Some(uri)`.
    rendered: Vec<usize>,
}

/// Lazily initialized scoped URI -> active-prefix index for [`PrefixTable`].
struct UriIndex {
    map: HashMap<NsUriIdentity, UriSlotEntry>,
    /// Index of `slot` inside its `inscope` vec (`u32::MAX` if absent).
    inscope_pos: Vec<u32>,
    /// Index of `slot` inside its `rendered` vec (`u32::MAX` if absent).
    rendered_pos: Vec<u32>,
}

impl UriIndex {
    fn from_active(
        prefixes: &[Cow<'_, str>],
        inscope: &[Option<NsUri<'_>>],
        rendered: &[Option<NsUri<'_>>],
        normalized_uris: &[Cow<'_, str>],
        active_slots: &[usize],
    ) -> Self {
        let mut idx = Self {
            map: HashMap::new(),
            inscope_pos: vec![u32::MAX; prefixes.len()],
            rendered_pos: vec![u32::MAX; prefixes.len()],
        };
        idx.map.reserve(active_slots.len());
        for &slot in active_slots {
            if !PrefixTable::is_indexable_slot(prefixes, slot) {
                continue;
            }
            if let Some(u) = inscope[slot] {
                let is_rendered = uri_opt_eq(normalized_uris, rendered[slot], Some(u));
                idx.insert_inscope(slot, u, is_rendered);
            }
        }
        idx
    }

    #[inline(always)]
    fn push_slot(&mut self) {
        self.inscope_pos.push(u32::MAX);
        self.rendered_pos.push(u32::MAX);
    }

    #[inline(always)]
    fn lookup(&self, uri: NsUri<'_>) -> Option<usize> {
        let entry = self.map.get(&uri.identity())?;
        entry
            .rendered
            .first()
            .copied()
            .or_else(|| entry.inscope.first().copied())
    }

    fn insert_inscope(&mut self, slot: usize, uri: NsUri<'_>, is_rendered: bool) {
        debug_assert!(matches!(uri, NsUri::Interned(_)));
        if let Some(entry) = self.map.get_mut(&uri.identity()) {
            self.inscope_pos[slot] = entry.inscope.len() as u32;
            entry.inscope.push(slot);
            if is_rendered {
                self.rendered_pos[slot] = entry.rendered.len() as u32;
                entry.rendered.push(slot);
            }
        } else {
            self.inscope_pos[slot] = 0;
            let rendered_vec = if is_rendered {
                self.rendered_pos[slot] = 0;
                vec![slot]
            } else {
                Vec::new()
            };
            self.map.insert(
                uri.identity(),
                UriSlotEntry {
                    inscope: vec![slot],
                    rendered: rendered_vec,
                },
            );
        }
    }

    fn remove_inscope(&mut self, slot: usize, old_uri: NsUri<'_>) {
        let pos = self.inscope_pos[slot];
        if pos == u32::MAX {
            return;
        }
        let key = old_uri.identity();
        let remove_entry = if let Some(entry) = self.map.get_mut(&key) {
            self.inscope_pos[slot] = u32::MAX;
            let last = entry.inscope.pop().unwrap();
            if (pos as usize) < entry.inscope.len() {
                entry.inscope[pos as usize] = last;
                self.inscope_pos[last] = pos;
            }
            let rpos = self.rendered_pos[slot];
            if rpos != u32::MAX {
                self.rendered_pos[slot] = u32::MAX;
                let rlast = entry.rendered.pop().unwrap();
                if (rpos as usize) < entry.rendered.len() {
                    entry.rendered[rpos as usize] = rlast;
                    self.rendered_pos[rlast] = rpos;
                }
            }
            debug_assert!(!entry.inscope.is_empty() || entry.rendered.is_empty());
            entry.inscope.is_empty()
        } else {
            false
        };
        if remove_entry {
            self.map.remove(&key);
        }
    }

    fn update_inscope(
        &mut self,
        normalized_uris: &[Cow<'_, str>],
        slot: usize,
        old_inscope: Option<NsUri<'_>>,
        new_inscope: Option<NsUri<'_>>,
        rendered: Option<NsUri<'_>>,
    ) {
        if uri_opt_eq(normalized_uris, old_inscope, new_inscope) {
            return;
        }
        if let Some(old_u) = old_inscope {
            self.remove_inscope(slot, old_u);
        }
        if let Some(new_u) = new_inscope {
            let is_rendered = uri_opt_eq(normalized_uris, rendered, Some(new_u));
            self.insert_inscope(slot, new_u, is_rendered);
        }
    }

    fn update_rendered(
        &mut self,
        normalized_uris: &[Cow<'_, str>],
        slot: usize,
        inscope: Option<NsUri<'_>>,
        new_rendered: Option<NsUri<'_>>,
    ) {
        let Some(ins_u) = inscope else {
            return;
        };
        let was_rendered = self.rendered_pos[slot] != u32::MAX;
        let now_rendered = uri_opt_eq(normalized_uris, Some(ins_u), new_rendered);
        if was_rendered == now_rendered {
            return;
        }
        let key = ins_u.identity();
        if let Some(entry) = self.map.get_mut(&key) {
            if was_rendered {
                let rpos = self.rendered_pos[slot];
                self.rendered_pos[slot] = u32::MAX;
                let rlast = entry.rendered.pop().unwrap();
                if (rpos as usize) < entry.rendered.len() {
                    entry.rendered[rpos as usize] = rlast;
                    self.rendered_pos[rlast] = rpos;
                }
            } else {
                self.rendered_pos[slot] = entry.rendered.len() as u32;
                entry.rendered.push(slot);
            }
        }
    }
}

/// Scoped namespace binding and rendered-declaration tracker for Inclusive and
/// Exclusive C14N 1.0.
///
/// Slot `0` always represents the default namespace (`""`). Non-empty prefixes
/// are interned into monotonically increasing slots `>= 1`.
///
/// Tracks two parallel views per slot using undo stacks (O(1) enter/exit with
/// zero per-element map cloning):
/// - `inscope[slot]`: namespace URI currently in scope at the element being visited.
/// - `rendered[slot]`: namespace URI last emitted on an ancestor element
///   (`ns_rendered` in W3C Exc-C14N 1.0 §3).
///
/// `no_decl_mask` (slots `0..64`) and `pending_high` (slots `>= 64`) track
/// bindings that need a declaration. Inclusive C14N tracks every prefix.
/// Exclusive C14N tracks PrefixList entries and checks visibly utilized
/// prefixes directly as it encounters them.
struct PrefixTable<'a> {
    prefixes: Vec<Cow<'a, str>>,
    inscope: Vec<Option<NsUri<'a>>>,
    rendered: Vec<Option<NsUri<'a>>>,
    /// URI interner for the reconciling path. Valid URI values borrow their
    /// storage from the document.
    normalized_uris: Vec<Cow<'a, str>>,
    normalized_uri_ids: HashMap<Cow<'a, str>, usize>,
    /// Single-entry MRU cache of `(ptr, len) -> normalized NsUri` so elements
    /// sharing one namespace URI validate it once with zero map lookups.
    last_norm_uri: Option<((usize, usize), NsUri<'a>)>,
    /// Multi-URI cache keyed by stable `'a`-lived slice identity `(ptr, len)`
    /// (lazily created when more than one distinct URI is normalized).
    norm_uri_cache: Option<HashMap<(usize, usize), NsUri<'a>>>,
    exclusive: bool,
    /// In Exclusive C14N, only PrefixList slots use the pending-declaration set.
    inclusive_slots: SlotSet,
    no_decl_mask: u64,
    /// Sparse list of slots `>= 64` that currently need a declaration emitted.
    pending_high: Vec<usize>,
    /// Index into `pending_high` for `slot >= 64` (`u32::MAX` if absent).
    high_pending_pos: Vec<u32>,
    /// Sparse list of non-empty prefix slots (`>= 1`) currently bound in scope.
    active_slots: Vec<usize>,
    /// Index into `active_slots` for each slot (`u32::MAX` if absent).
    active_pos: Vec<u32>,
    /// Lazily initialized O(1) URI -> active prefix slot index (populated when
    /// `prefix_for_uri` is called with more than 8 active prefixes).
    uri_index: Option<UriIndex>,
    /// Single-entry MRU cache for repeated `prefix_for_uri` lookups of the same
    /// URI (cleared whenever any indexable slot changes inscope/rendered state).
    last_uri_lookup: Option<(NsUriIdentity, usize)>,
    /// 64-byte (single cache line) direct-mapped prefix -> slot cache (`0xFF` = empty).
    lookup_cache: [u8; 64],
    /// Lazily populated O(1) prefix lookup map once `prefixes.len() > 32`.
    lookup_overflow: Option<HashMap<String, usize>>,
    /// All `nsN` prefixes below this number are currently bound.
    next_unbound_ns: usize,
    inscope_undo: Vec<InscopeUndo<'a>>,
    rendered_undo: Vec<(usize, Option<NsUri<'a>>)>,
}

impl<'a> PrefixTable<'a> {
    fn new(exclusive: bool, inclusive_prefixes: &[&str]) -> Self {
        let mut prefixes = Vec::with_capacity(32);
        prefixes.push(Cow::Borrowed(""));
        let mut inscope = Vec::with_capacity(32);
        inscope.push(None);
        let mut rendered = Vec::with_capacity(32);
        rendered.push(None);
        let mut active_pos = Vec::with_capacity(32);
        active_pos.push(u32::MAX);
        let mut table = Self {
            prefixes,
            inscope,
            rendered,
            normalized_uris: Vec::new(),
            normalized_uri_ids: HashMap::new(),
            last_norm_uri: None,
            norm_uri_cache: None,
            exclusive,
            inclusive_slots: SlotSet::new(),
            no_decl_mask: u64::MAX,
            pending_high: Vec::new(),
            high_pending_pos: Vec::new(),
            active_slots: Vec::with_capacity(16),
            active_pos,
            uri_index: None,
            last_uri_lookup: None,
            lookup_cache: [0xFF; 64],
            lookup_overflow: None,
            next_unbound_ns: 0,
            inscope_undo: Vec::with_capacity(64),
            rendered_undo: Vec::with_capacity(64),
        };
        if exclusive {
            for &prefix in inclusive_prefixes {
                let slot = if matches!(prefix, "" | "#default") {
                    0
                } else if matches!(prefix, "xml" | "xmlns")
                    || !crate::writer::is_valid_xml_ncname(prefix)
                {
                    continue;
                } else if let Some(slot) = table.lookup(prefix) {
                    slot
                } else {
                    table.intern_cow(Cow::Owned(prefix.to_owned()))
                };
                table.inclusive_slots.insert(slot);
            }
        }
        table
    }

    #[inline(always)]
    fn is_indexable_slot(prefixes: &[Cow<'a, str>], slot: usize) -> bool {
        if slot == 0 {
            return false;
        }
        let pfx = prefixes[slot].as_ref();
        pfx != "xml" && pfx != "xmlns"
    }

    #[inline(always)]
    fn attr_uri_group(&self, uri: NsUri<'a>) -> Option<NsUriIdentity> {
        (!self.uri_is_empty(uri)).then(|| uri.identity())
    }

    #[inline(always)]
    fn uri_str(&self, u: NsUri<'a>) -> &str {
        resolve_uri_str(&self.normalized_uris, u)
    }

    #[inline(always)]
    fn uri_is_empty(&self, u: NsUri<'a>) -> bool {
        self.uri_str(u).is_empty()
    }

    #[inline(always)]
    fn uri_eq(&self, a: Option<NsUri<'a>>, b: Option<NsUri<'a>>) -> bool {
        uri_opt_eq(&self.normalized_uris, a, b)
    }

    /// Reject relative namespace URIs and intern the normalized value before
    /// binding, collision detection, and canonical sorting.
    ///
    /// Results are cached by stable `'a`-lived slice identity `(ptr, len)` so
    /// shared namespace URIs across many elements/attributes are validated once.
    #[inline]
    fn normalize_uri(&mut self, uri: &'a str) -> Option<NsUri<'a>> {
        let key = slice_identity(uri);
        if let Some((last_key, last_val)) = self.last_norm_uri {
            if last_key == key {
                return Some(last_val);
            }
        }
        if let Some(ref map) = self.norm_uri_cache {
            if let Some(&cached) = map.get(&key) {
                self.last_norm_uri = Some((key, cached));
                return Some(cached);
            }
        }

        if is_relative_namespace_uri(uri) {
            return None;
        }
        let normalized = sanitize_xml_value(uri);
        let id = self.normalized_uris.len();
        let res = NsUri::Interned(
            *self
                .normalized_uri_ids
                .entry(normalized)
                .or_insert_with_key(|value| {
                    self.normalized_uris.push(value.clone());
                    id
                }),
        );

        if let Some(ref mut map) = self.norm_uri_cache {
            map.insert(key, res);
        } else if let Some((prev_key, prev_val)) = self.last_norm_uri {
            let mut map = HashMap::new();
            map.insert(prev_key, prev_val);
            map.insert(key, res);
            self.norm_uri_cache = Some(map);
        }
        self.last_norm_uri = Some((key, res));
        Some(res)
    }

    /// Look up the interned slot index for `prefix` (`""` -> `Some(0)`).
    #[inline(always)]
    fn lookup(&self, prefix: &str) -> Option<usize> {
        if prefix.is_empty() {
            return Some(0);
        }
        let pb = prefix.as_bytes();
        let h = prefix_hash(pb);
        let cached = self.lookup_cache[h] as usize;
        if cached != 0xFF && cached < self.prefixes.len() && self.prefixes[cached].as_bytes() == pb
        {
            return Some(cached);
        }
        if let Some(ref map) = self.lookup_overflow {
            return map.get(prefix).copied();
        }
        let plen = pb.len();
        let p0 = pb[0];
        for (idx, p) in self.prefixes.iter().enumerate().skip(1) {
            let b = p.as_bytes();
            if b.len() == plen && b[0] == p0 && b == pb {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn intern_cow(&mut self, prefix: Cow<'a, str>) -> usize {
        debug_assert!(
            prefix.is_empty() || crate::writer::is_valid_xml_ncname(prefix.as_ref()),
            "cannot intern invalid XML NCName prefix"
        );
        let slot = self.prefixes.len();
        let update_cache = slot < 255 && !prefix.is_empty();
        let h = if update_cache {
            prefix_hash(prefix.as_bytes())
        } else {
            0
        };
        self.prefixes.push(prefix);
        self.inscope.push(None);
        self.rendered.push(None);
        self.active_pos.push(u32::MAX);
        if let Some(ref mut idx) = self.uri_index {
            idx.push_slot();
        }
        if slot >= 64 {
            self.high_pending_pos.push(u32::MAX);
        }
        if update_cache && self.lookup_cache[h] == 0xFF {
            self.lookup_cache[h] = slot as u8;
        }
        if let Some(ref mut map) = self.lookup_overflow {
            map.insert(self.prefixes[slot].as_ref().to_owned(), slot);
        } else if self.prefixes.len() > 32 {
            let mut map = HashMap::new();
            map.reserve(self.prefixes.len());
            for (idx, p) in self.prefixes.iter().enumerate().skip(1) {
                map.insert(p.as_ref().to_owned(), idx);
            }
            self.lookup_overflow = Some(map);
        }
        self.update_mask_bit(slot);
        slot
    }

    #[inline]
    fn intern(&mut self, prefix: &'a str) -> usize {
        if let Some(slot) = self.lookup(prefix) {
            return slot;
        }
        self.intern_cow(Cow::Borrowed(prefix))
    }

    #[inline]
    fn intern_owned(&mut self, prefix: String) -> usize {
        if let Some(slot) = self.lookup(&prefix) {
            return slot;
        }
        self.intern_cow(Cow::Owned(prefix))
    }

    #[inline(always)]
    fn set_inscope_active(&mut self, slot: usize, active: bool) {
        if slot == 0 {
            return;
        }
        let pos = self.active_pos[slot];
        if active {
            if pos == u32::MAX {
                self.active_pos[slot] = self.active_slots.len() as u32;
                self.active_slots.push(slot);
            }
        } else if pos != u32::MAX {
            self.active_pos[slot] = u32::MAX;
            let last = self.active_slots.pop().unwrap();
            if (pos as usize) < self.active_slots.len() {
                self.active_slots[pos as usize] = last;
                self.active_pos[last] = pos;
            }
        }
    }

    #[inline(always)]
    fn update_mask_bit(&mut self, slot: usize) {
        if self.exclusive && !self.inclusive_slots.contains(slot) {
            return;
        }
        let no_decl = if self.prefixes[slot].as_ref() == "xml" {
            true
        } else {
            match self.inscope[slot] {
                Some(uri) => self.uri_eq(self.rendered[slot], Some(uri)),
                None => {
                    if slot == 0 {
                        !self.rendered[0].is_some_and(|u| !self.uri_is_empty(u))
                    } else {
                        true
                    }
                }
            }
        };
        if slot < 64 {
            if no_decl {
                self.no_decl_mask |= 1u64 << slot;
            } else {
                self.no_decl_mask &= !(1u64 << slot);
            }
        } else {
            let hi = slot - 64;
            let pos = self.high_pending_pos[hi];
            if no_decl {
                if pos != u32::MAX {
                    self.high_pending_pos[hi] = u32::MAX;
                    let last = self.pending_high.pop().unwrap();
                    if (pos as usize) < self.pending_high.len() {
                        self.pending_high[pos as usize] = last;
                        self.high_pending_pos[last - 64] = pos;
                    }
                }
            } else if pos == u32::MAX {
                self.high_pending_pos[hi] = self.pending_high.len() as u32;
                self.pending_high.push(slot);
            }
        }
    }

    #[inline]
    fn push_inscope_slot(&mut self, slot: usize, uri: NsUri<'a>) {
        if self.prefixes[slot].as_ref() == "xml" {
            return;
        }
        let new_val = if self.uri_is_empty(uri) {
            None
        } else {
            Some(uri)
        };
        let prev = self.inscope[slot];
        if self.uri_eq(prev, new_val) {
            return;
        }
        self.inscope_undo.push((slot, prev));
        self.inscope[slot] = new_val;
        self.set_inscope_active(slot, new_val.is_some());
        if Self::is_indexable_slot(&self.prefixes, slot) {
            self.last_uri_lookup = None;
            if let Some(ref mut idx) = self.uri_index {
                idx.update_inscope(
                    &self.normalized_uris,
                    slot,
                    prev,
                    new_val,
                    self.rendered[slot],
                );
            }
        }
        self.update_mask_bit(slot);
    }

    #[inline]
    fn push_inscope(&mut self, prefix: &'a str, uri: &'a str) {
        if prefix == "xml" {
            return;
        }
        let slot = self.intern(prefix);
        self.push_inscope_slot(slot, NsUri::Borrowed(uri));
    }

    #[inline]
    fn push_inscope_uri(&mut self, prefix: &'a str, uri: NsUri<'a>) -> Option<usize> {
        if prefix == "xml" {
            return None;
        }
        let slot = self.intern(prefix);
        self.push_inscope_slot(slot, uri);
        Some(slot)
    }

    /// Find an existing non-empty valid NCName prefix currently bound to `uri`
    /// in scope, preferring one that is already rendered.
    fn prefix_for_uri(&mut self, uri: NsUri<'a>) -> Option<usize> {
        let id = uri.identity();
        if let Some((cached_id, slot)) = self.last_uri_lookup {
            if cached_id == id {
                return Some(slot);
            }
        }
        if self.uri_index.is_none() && self.active_slots.len() > 8 {
            self.uri_index = Some(UriIndex::from_active(
                &self.prefixes,
                &self.inscope,
                &self.rendered,
                &self.normalized_uris,
                &self.active_slots,
            ));
        }
        let found = if let Some(ref idx) = self.uri_index {
            idx.lookup(uri)
        } else {
            let mut fallback = None;
            let mut chosen = None;
            for &slot in &self.active_slots {
                if !self.uri_eq(self.inscope[slot], Some(uri)) {
                    continue;
                }
                if !Self::is_indexable_slot(&self.prefixes, slot) {
                    continue;
                }
                if self.uri_eq(self.rendered[slot], Some(uri)) {
                    chosen = Some(slot);
                    break;
                }
                if fallback.is_none() {
                    fallback = Some(slot);
                }
            }
            chosen.or(fallback)
        };
        if let Some(slot) = found {
            self.last_uri_lookup = Some((id, slot));
        }
        found
    }

    /// Allocate the lowest-numbered `nsN` prefix available in scope.
    fn alloc_ns_prefix(&mut self) -> usize {
        loop {
            let candidate = format!("ns{}", self.next_unbound_ns);
            match self.lookup(&candidate) {
                Some(slot) if self.inscope[slot].is_some() => self.next_unbound_ns += 1,
                Some(slot) => return slot,
                None => return self.intern_cow(Cow::Owned(candidate)),
            }
        }
    }

    /// Rewind the allocator only when a numbered prefix becomes unbound.
    fn release_numbered_prefix(&mut self, slot: usize) {
        if self.next_unbound_ns == 0 {
            return;
        }
        let Some(number) = self.prefixes[slot].strip_prefix("ns") else {
            return;
        };
        if number.len() > 1 && number.starts_with('0') {
            return;
        }
        if let Ok(number) = number.parse::<usize>() {
            self.next_unbound_ns = self.next_unbound_ns.min(number);
        }
    }

    /// Reuse an existing in-scope prefix bound to `uri`, or allocate a fresh
    /// non-conflicting `nsN` prefix and bind it on the current element.
    fn prefix_for_or_alloc(
        &mut self,
        pinned_slots: &mut SlotSet,
        uri: NsUri<'a>,
        is_root: bool,
        root_ns_decls: &mut RootNsDecls<'a>,
    ) -> usize {
        if let Some(slot) = self.prefix_for_uri(uri) {
            return slot;
        }
        let slot = self.alloc_ns_prefix();
        self.push_inscope_slot(slot, uri);
        if !self.uri_is_empty(uri) {
            self.last_uri_lookup = Some((uri.identity(), slot));
        }
        pinned_slots.insert(slot);
        if is_root {
            root_ns_decls.record(self.prefixes[slot].as_ref(), Some(uri));
        }
        slot
    }

    /// Ensure `desired_prefix` (empty string = default namespace, or a valid
    /// XML NCName) resolves to `uri` on the current element. Returns the slot
    /// to use (`0` for default namespace, or a non-zero slot if prefixed /
    /// reassigned on conflict).
    fn ensure_binding(
        &mut self,
        pinned_slots: &mut SlotSet,
        desired_prefix: &'a str,
        uri: NsUri<'a>,
        is_root: bool,
        root_ns_decls: &mut RootNsDecls<'a>,
    ) -> usize {
        if let Some(slot) = self.lookup(desired_prefix) {
            if self.uri_eq(self.inscope[slot], Some(uri)) {
                return slot;
            }
            if pinned_slots.contains(slot) {
                return self.prefix_for_or_alloc(pinned_slots, uri, is_root, root_ns_decls);
            }
            self.push_inscope_slot(slot, uri);
            pinned_slots.insert(slot);
            if is_root {
                root_ns_decls.record(desired_prefix, Some(uri));
            }
            return slot;
        }
        let slot = self.intern(desired_prefix);
        self.push_inscope_slot(slot, uri);
        pinned_slots.insert(slot);
        if is_root {
            root_ns_decls.record(desired_prefix, Some(uri));
        }
        slot
    }

    #[inline]
    fn pop_inscope(&mut self, mark: usize) {
        while self.inscope_undo.len() > mark {
            if let Some((slot, prev)) = self.inscope_undo.pop() {
                let cur = self.inscope[slot];
                self.inscope[slot] = prev;
                if prev.is_none() {
                    self.release_numbered_prefix(slot);
                }
                self.set_inscope_active(slot, prev.is_some());
                if Self::is_indexable_slot(&self.prefixes, slot) {
                    self.last_uri_lookup = None;
                    if let Some(ref mut idx) = self.uri_index {
                        idx.update_inscope(
                            &self.normalized_uris,
                            slot,
                            cur,
                            prev,
                            self.rendered[slot],
                        );
                    }
                }
                self.update_mask_bit(slot);
            }
        }
    }

    #[inline(always)]
    fn push_rendered(&mut self, slot: usize, uri: NsUri<'a>) {
        let prev = self.rendered[slot];
        self.rendered_undo.push((slot, prev));
        self.rendered[slot] = Some(uri);
        if Self::is_indexable_slot(&self.prefixes, slot) {
            self.last_uri_lookup = None;
            if let Some(ref mut idx) = self.uri_index {
                idx.update_rendered(&self.normalized_uris, slot, self.inscope[slot], Some(uri));
            }
        }
        self.update_mask_bit(slot);
    }

    #[inline(always)]
    fn pop_rendered(&mut self, mark: usize) {
        while self.rendered_undo.len() > mark {
            if let Some((slot, prev)) = self.rendered_undo.pop() {
                self.rendered[slot] = prev;
                if Self::is_indexable_slot(&self.prefixes, slot) {
                    self.last_uri_lookup = None;
                    if let Some(ref mut idx) = self.uri_index {
                        idx.update_rendered(&self.normalized_uris, slot, self.inscope[slot], prev);
                    }
                }
                self.update_mask_bit(slot);
            }
        }
    }

    #[inline(always)]
    fn needed_decl(&self, slot: usize) -> Option<NsUri<'a>> {
        if slot < 64 && !self.exclusive && (self.no_decl_mask & (1u64 << slot)) != 0 {
            return None;
        }
        if self.prefixes[slot].as_ref() == "xml" {
            return None;
        }
        match self.inscope[slot] {
            Some(uri) => (!self.uri_eq(self.rendered[slot], Some(uri))).then_some(uri),
            None if slot == 0 => self.rendered[0]
                .is_some_and(|u| !self.uri_is_empty(u))
                .then_some(NsUri::Borrowed("")),
            None => None,
        }
    }
}

/// Output sink abstraction decoupling [`ChunkBuf`] from the caller closure
/// error type.
trait ChunkSink {
    /// Error type returned when emission fails or a C14N constraint is violated.
    type Error;
    /// Deliver a bounded UTF-8 canonical XML byte slice to the consumer.
    fn emit_chunk(&mut self, chunk: &[u8]) -> Result<(), Self::Error>;
    /// Construct the error representing a forbidden relative namespace URI
    /// (W3C C14N 1.0 §2.1, §4.7).
    fn relative_ns_error(uri: String) -> Self::Error;
}

/// [`ChunkSink`] adapter wrapping a caller-supplied `FnMut(&[u8]) -> Result<(), E>`.
struct FnChunkSink<F, E>(F, std::marker::PhantomData<fn() -> E>);

impl<E, F: FnMut(&[u8]) -> Result<(), E>> ChunkSink for FnChunkSink<F, E> {
    type Error = C14nStreamError<E>;
    #[inline(always)]
    fn emit_chunk(&mut self, chunk: &[u8]) -> Result<(), C14nStreamError<E>> {
        (self.0)(chunk).map_err(C14nStreamError::Callback)
    }
    #[cold]
    fn relative_ns_error(uri: String) -> C14nStreamError<E> {
        C14nStreamError::RelativeNamespaceUri(uri)
    }
}

/// Bounded streaming byte buffer that batches canonical XML bytes up to
/// [`CHUNK_FLUSH_THRESHOLD`] and guarantees every chunk emitted to `on_chunk`
/// is at most [`CHUNK_CAPACITY`] bytes.
struct ChunkBuf<S> {
    buf: Vec<u8>,
    on_chunk: S,
}

impl<S: ChunkSink> ChunkBuf<S> {
    fn new(on_chunk: S) -> Self {
        Self {
            buf: Vec::with_capacity(CHUNK_CAPACITY),
            on_chunk,
        }
    }

    #[inline]
    fn flush(&mut self) -> Result<(), S::Error> {
        if !self.buf.is_empty() {
            let mut slice = self.buf.as_slice();
            while slice.len() > CHUNK_CAPACITY {
                let (head, tail) = slice.split_at(CHUNK_CAPACITY);
                self.on_chunk.emit_chunk(head)?;
                slice = tail;
            }
            if !slice.is_empty() {
                self.on_chunk.emit_chunk(slice)?;
            }
            self.buf.clear();
        }
        Ok(())
    }

    #[inline(always)]
    fn maybe_flush(&mut self) -> Result<(), S::Error> {
        if self.buf.len() >= CHUNK_FLUSH_THRESHOLD {
            self.flush()?;
        }
        Ok(())
    }

    #[inline(always)]
    fn push_byte(&mut self, b: u8) {
        self.buf.push(b);
    }

    #[inline(always)]
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Append a tag/prefix/attribute name while guaranteeing `self.buf` never
    /// exceeds `CHUNK_CAPACITY` even for unusually large names.
    #[inline(always)]
    fn push_name(&mut self, bytes: &[u8]) -> Result<(), S::Error> {
        if self.buf.len() + bytes.len() <= CHUNK_FLUSH_THRESHOLD {
            self.buf.extend_from_slice(bytes);
            Ok(())
        } else {
            self.push_bytes_streaming(bytes)
        }
    }

    #[inline(always)]
    fn push_bytes_streaming(&mut self, mut bytes: &[u8]) -> Result<(), S::Error> {
        if bytes.len() >= CHUNK_FLUSH_THRESHOLD {
            self.flush()?;
            while bytes.len() > CHUNK_CAPACITY {
                let (head, tail) = bytes.split_at(CHUNK_CAPACITY);
                self.on_chunk.emit_chunk(head)?;
                bytes = tail;
            }
            if bytes.len() >= CHUNK_FLUSH_THRESHOLD {
                self.on_chunk.emit_chunk(bytes)?;
            } else if !bytes.is_empty() {
                self.buf.extend_from_slice(bytes);
            }
        } else {
            if !self.buf.is_empty() && self.buf.len() + bytes.len() > CHUNK_CAPACITY {
                self.flush()?;
            }
            self.buf.extend_from_slice(bytes);
            if self.buf.len() >= CHUNK_FLUSH_THRESHOLD {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// Ultra-fast path for unowned `CompactTree` text slices directly from raw
    /// XML input (guaranteed free of `<`, `&`, `\r`): only `>` can require escaping.
    #[inline(always)]
    fn push_unowned_text(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        if let Some(first_gt) = find_byte(bytes, b'>') {
            self.push_unowned_text_with_gt(bytes, first_gt)
        } else {
            self.push_bytes_streaming(bytes)
        }
    }

    #[cold]
    fn push_unowned_text_with_gt(&mut self, bytes: &[u8], first_gt: usize) -> Result<(), S::Error> {
        let mut pos = 0;
        let mut gt = first_gt;
        loop {
            if gt > pos {
                self.push_bytes_streaming(&bytes[pos..gt])?;
            }
            self.buf.extend_from_slice(b"&gt;");
            self.maybe_flush()?;
            pos = gt + 1;
            if pos >= bytes.len() {
                break;
            }
            match find_byte(&bytes[pos..], b'>') {
                Some(rel) => gt = pos + rel,
                None => {
                    self.push_bytes_streaming(&bytes[pos..])?;
                    break;
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn push_escaped_text(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        while pos < bytes.len() {
            let run = scan_c14n_text_clean(&bytes[pos..]);
            if run > 0 {
                self.push_bytes_streaming(&bytes[pos..pos + run])?;
                pos += run;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if TEXT_ESC_LUT[b as usize] != 0 {
                self.buf.extend_from_slice(text_entity(b));
            } else {
                self.buf.push(b);
            }
            self.maybe_flush()?;
            pos += 1;
        }
        Ok(())
    }

    #[inline]
    fn push_escaped_attr(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        while pos < bytes.len() {
            let run = scan_c14n_attr_clean(&bytes[pos..], b'"');
            if run > 0 {
                self.push_bytes_streaming(&bytes[pos..pos + run])?;
                pos += run;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if ATTR_ESC_LUT[b as usize] != 0 {
                self.buf.extend_from_slice(attr_entity(b));
            } else {
                self.buf.push(b);
            }
            self.maybe_flush()?;
            pos += 1;
        }
        Ok(())
    }

    /// Stream bytes while escaping only `\r` as `&#xD;` (used by parser-validated
    /// compact comments and processing instruction data).
    #[inline]
    fn push_escaped_cr_only(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        while let Some(rel) = find_byte(&bytes[pos..], b'\r') {
            if rel > 0 {
                self.push_bytes_streaming(&bytes[pos..pos + rel])?;
            }
            self.buf.extend_from_slice(b"&#xD;");
            self.maybe_flush()?;
            pos += rel + 1;
            if pos >= bytes.len() {
                return Ok(());
            }
        }
        if pos < bytes.len() {
            self.push_bytes_streaming(&bytes[pos..])?;
        }
        Ok(())
    }

    /// Stream C14N text while replacing XML 1.0 forbidden characters
    /// (`!writer::is_xml_char`) with U+FFFD (used by the generic/mutable walker).
    #[inline]
    fn push_escaped_text_sanitized(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        while pos < bytes.len() {
            let start = pos;
            while pos < bytes.len() {
                let b = bytes[pos];
                if (b < 0x20 && b != b'\t' && b != b'\n')
                    || b >= 0x80
                    || TEXT_ESC_LUT[b as usize] != 0
                {
                    break;
                }
                pos += 1;
            }
            if pos > start {
                self.push_bytes_streaming(&bytes[start..pos])?;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if TEXT_ESC_LUT[b as usize] != 0 {
                self.buf.extend_from_slice(text_entity(b));
                self.maybe_flush()?;
                pos += 1;
            } else if b < 0x20 {
                self.buf.extend_from_slice(UTF8_REPLACEMENT);
                self.maybe_flush()?;
                pos += 1;
            } else {
                let c = s[pos..].chars().next().unwrap();
                let clen = c.len_utf8();
                if crate::writer::is_xml_char(c) {
                    self.buf.extend_from_slice(&bytes[pos..pos + clen]);
                } else {
                    self.buf.extend_from_slice(UTF8_REPLACEMENT);
                }
                self.maybe_flush()?;
                pos += clen;
            }
        }
        Ok(())
    }

    /// Stream a C14N attribute value while replacing XML 1.0 forbidden
    /// characters (`!writer::is_xml_char`) with U+FFFD.
    #[inline]
    fn push_escaped_attr_sanitized(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        while pos < bytes.len() {
            let start = pos;
            while pos < bytes.len() {
                let b = bytes[pos];
                if !(0x20..0x80).contains(&b) || ATTR_ESC_LUT[b as usize] != 0 {
                    break;
                }
                pos += 1;
            }
            if pos > start {
                self.push_bytes_streaming(&bytes[start..pos])?;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if ATTR_ESC_LUT[b as usize] != 0 {
                self.buf.extend_from_slice(attr_entity(b));
                self.maybe_flush()?;
                pos += 1;
            } else if b < 0x20 {
                self.buf.extend_from_slice(UTF8_REPLACEMENT);
                self.maybe_flush()?;
                pos += 1;
            } else {
                let c = s[pos..].chars().next().unwrap();
                let clen = c.len_utf8();
                if crate::writer::is_xml_char(c) {
                    self.buf.extend_from_slice(&bytes[pos..pos + clen]);
                } else {
                    self.buf.extend_from_slice(UTF8_REPLACEMENT);
                }
                self.maybe_flush()?;
                pos += clen;
            }
        }
        Ok(())
    }

    /// Stream comment content matching `writer::sanitize_comment_content`
    /// (separating `--`, padding trailing `-`, replacing forbidden XML chars
    /// with U+FFFD) plus C14N `\r` -> `&#xD;` escaping, with O(1) memory.
    #[inline]
    fn push_sanitized_comment(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        let mut prev_was_dash = false;
        while pos < bytes.len() {
            let start = pos;
            while pos < bytes.len() {
                let b = bytes[pos];
                if (b < 0x20 && b != b'\t' && b != b'\n') || b >= 0x80 || b == b'-' {
                    break;
                }
                pos += 1;
            }
            if pos > start {
                prev_was_dash = false;
                self.push_bytes_streaming(&bytes[start..pos])?;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if b == b'-' {
                if prev_was_dash {
                    self.buf.push(b' ');
                }
                self.buf.push(b'-');
                prev_was_dash = true;
                self.maybe_flush()?;
                pos += 1;
            } else if b == b'\r' {
                prev_was_dash = false;
                self.buf.extend_from_slice(b"&#xD;");
                self.maybe_flush()?;
                pos += 1;
            } else if b < 0x20 {
                prev_was_dash = false;
                self.buf.extend_from_slice(UTF8_REPLACEMENT);
                self.maybe_flush()?;
                pos += 1;
            } else {
                prev_was_dash = false;
                let c = s[pos..].chars().next().unwrap();
                let clen = c.len_utf8();
                if crate::writer::is_xml_char(c) {
                    self.buf.extend_from_slice(&bytes[pos..pos + clen]);
                } else {
                    self.buf.extend_from_slice(UTF8_REPLACEMENT);
                }
                self.maybe_flush()?;
                pos += clen;
            }
        }
        if prev_was_dash {
            self.buf.push(b' ');
            self.maybe_flush()?;
        }
        Ok(())
    }

    /// Stream PI data matching `writer::sanitize_pi_data` (breaking `?>` into
    /// `? >`, replacing forbidden XML chars with U+FFFD) plus C14N `\r` -> `&#xD;`
    /// escaping, with O(1) memory.
    #[inline]
    fn push_sanitized_pi_data(&mut self, s: &str) -> Result<(), S::Error> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(());
        }
        let mut pos = 0;
        let mut prev_was_qmark = false;
        while pos < bytes.len() {
            let start = pos;
            while pos < bytes.len() {
                let b = bytes[pos];
                if (b < 0x20 && b != b'\t' && b != b'\n')
                    || b >= 0x80
                    || b == b'?'
                    || (prev_was_qmark && b == b'>')
                {
                    break;
                }
                prev_was_qmark = false;
                pos += 1;
            }
            if pos > start {
                prev_was_qmark = false;
                self.push_bytes_streaming(&bytes[start..pos])?;
                if pos >= bytes.len() {
                    break;
                }
            }
            let b = bytes[pos];
            if b == b'?' {
                self.buf.push(b'?');
                prev_was_qmark = true;
                self.maybe_flush()?;
                pos += 1;
            } else if b == b'>' && prev_was_qmark {
                self.buf.push(b' ');
                self.buf.push(b'>');
                prev_was_qmark = false;
                self.maybe_flush()?;
                pos += 1;
            } else if b == b'\r' {
                prev_was_qmark = false;
                self.buf.extend_from_slice(b"&#xD;");
                self.maybe_flush()?;
                pos += 1;
            } else if b < 0x20 {
                prev_was_qmark = false;
                self.buf.extend_from_slice(UTF8_REPLACEMENT);
                self.maybe_flush()?;
                pos += 1;
            } else {
                prev_was_qmark = false;
                let c = s[pos..].chars().next().unwrap();
                let clen = c.len_utf8();
                if crate::writer::is_xml_char(c) {
                    self.buf.extend_from_slice(&bytes[pos..pos + clen]);
                } else {
                    self.buf.extend_from_slice(UTF8_REPLACEMENT);
                }
                self.maybe_flush()?;
                pos += clen;
            }
        }
        Ok(())
    }
}

/// Return the C14N 1.0 §2.3 entity replacement bytes for an escapable text byte.
#[inline(always)]
fn text_entity(b: u8) -> &'static [u8] {
    match b {
        b'&' => b"&amp;",
        b'<' => b"&lt;",
        b'>' => b"&gt;",
        b'\r' => b"&#xD;",
        _ => unreachable!(),
    }
}

/// Return the C14N 1.0 §2.3 entity replacement bytes for an escapable attribute byte.
#[inline(always)]
fn attr_entity(b: u8) -> &'static [u8] {
    match b {
        b'&' => b"&amp;",
        b'<' => b"&lt;",
        b'"' => b"&quot;",
        b'\t' => b"&#x9;",
        b'\n' => b"&#xA;",
        b'\r' => b"&#xD;",
        _ => unreachable!(),
    }
}

impl<'doc> Document<'doc> {
    /// Stream Canonical XML 1.0 (Inclusive or Exclusive) for this document in
    /// bounded chunks (at most 256 KiB) without materializing `NodeKind` views
    /// or allocating a whole-document byte buffer. Callback chunks form one UTF-8
    /// byte stream and may split a code point. A later error can occur after
    /// chunks have been delivered, so callers should use output only on success.
    ///
    /// Returns [`C14nStreamError::UnsupportedDtd`] if the document carries a
    /// DOCTYPE/DTD declaration (whose default attributes, attribute types,
    /// external subsets, or markup-producing entities are not preserved in the
    /// DOM), [`C14nStreamError::RelativeNamespaceUri`] if the document contains
    /// a relative namespace URI, including in an excluded subtree, or
    /// [`C14nStreamError::Callback`] if `on_chunk` returns an error.
    pub fn stream_c14n_chunks<E>(
        &self,
        opts: &C14nStreamOptions<'_>,
        on_chunk: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<C14nStreamResult, C14nStreamError<E>> {
        if self.doctype.is_some() {
            return Err(C14nStreamError::UnsupportedDtd);
        }

        let mut id_first_bytes = [false; 256];
        for &name in opts.id_attrs {
            if let Some(&b) = name.as_bytes().first() {
                id_first_bytes[b as usize] = true;
            }
        }

        let track_ids = !opts.id_attrs.is_empty();
        let mut seen_ids: HashSet<Cow<'_, str>> = HashSet::new();
        let mut duplicate_id: Option<String> = None;
        if track_ids {
            for &id_val in opts.initial_ids {
                let norm = sanitize_xml_value(id_val);
                if seen_ids.contains(&norm) {
                    if duplicate_id.is_none() {
                        duplicate_id = Some(norm.into_owned());
                    }
                } else {
                    seen_ids.insert(norm);
                }
            }
        }

        let mut walker = C14nWalker {
            doc: self,
            exclusive: opts.exclusive,
            with_comments: opts.with_comments,
            include_top_level_misc: opts.include_top_level_misc,
            skip_node: opts.skip_node,
            skip_idx: opts
                .skip_node
                .and_then(|n| u32::try_from(n.0).ok())
                .unwrap_or(IDX_NONE),
            id_attrs: opts.id_attrs.iter().copied().collect(),
            track_ids,
            id_first_bytes,
            expected_root_id: opts.expected_root_id,
            seen_ids,
            root_elem: self.document_element(),
            root_ns_decls: RootNsDecls::new(),
            root_id_matched: false,
            root_has_xml_attrs: false,
            duplicate_id,
            ns: PrefixTable::new(opts.exclusive, opts.inclusive_prefixes),
            ns_decls_buf: Vec::with_capacity(16),
            ns_decl_seen: SlotSet::new(),
            attrs_buf: Vec::with_capacity(16),
            mutable_attrs_buf: Vec::new(),
            pinned_slots: SlotSet::new(),
            out: ChunkBuf::new(FnChunkSink(on_chunk, std::marker::PhantomData)),
        };

        match &self.storage {
            DocStorage::Compact(t) if t.compact_serializable => {
                walker.visit_compact_root(t, self.input)?
            }
            DocStorage::Compact(_) | DocStorage::Mutable(_) => walker.visit_root()?,
        }
        walker.out.flush()?;

        Ok(C14nStreamResult {
            root_ns_decls: walker.root_ns_decls.into_vec(&walker.ns),
            root_id_matched: walker.root_id_matched,
            root_has_xml_attrs: walker.root_has_xml_attrs,
            duplicate_id: walker.duplicate_id,
        })
    }
}

/// Explicit heap-allocated traversal frame for the iterative `CompactTree`
/// C14N walker (prevents call-stack overflow on deeply nested documents).
struct CompactFrame<'a> {
    next_child: u32,
    raw_name: &'a str,
    inscope_mark: usize,
    rendered_mark: usize,
}

/// Explicit heap-allocated traversal frame for the iterative reconciling
/// generic C14N walker.
struct GenericFrame<'a> {
    next_child: Option<NodeId>,
    effective_prefix: ResolvedPrefix,
    effective_local: Cow<'a, str>,
    inscope_mark: usize,
    rendered_mark: usize,
}

/// Stateful streaming C14N walker holding namespace scope tables, reusable
/// per-element sorting scratch buffers, ID tracking state, and the output
/// [`ChunkBuf`].
struct C14nWalker<'a, 'doc, 'p, F> {
    doc: &'a Document<'doc>,
    exclusive: bool,
    with_comments: bool,
    include_top_level_misc: bool,
    skip_node: Option<NodeId>,
    skip_idx: u32,
    id_attrs: HashSet<&'p str>,
    track_ids: bool,
    id_first_bytes: [bool; 256],
    expected_root_id: Option<&'p str>,
    seen_ids: HashSet<Cow<'p, str>>,
    root_elem: Option<NodeId>,
    root_ns_decls: RootNsDecls<'a>,
    root_id_matched: bool,
    root_has_xml_attrs: bool,
    duplicate_id: Option<String>,
    ns: PrefixTable<'a>,
    ns_decls_buf: Vec<(usize, NsUri<'a>)>,
    /// Generation-tagged per-slot membership set for O(1) deduplication in
    /// `maybe_add_decl_slot` during Exclusive C14N.
    ns_decl_seen: SlotSet,
    attrs_buf: Vec<C14nAttr<'a>>,
    mutable_attrs_buf: Vec<MutableC14nAttr<'a>>,
    /// Generation-tagged per-slot membership set tracking all slots declared,
    /// bound, or pinned on the current element in `enter_generic_element`.
    pinned_slots: SlotSet,
    out: ChunkBuf<F>,
}

impl<'a, 'doc, 'p, F: ChunkSink> C14nWalker<'a, 'doc, 'p, F>
where
    'a: 'p,
{
    #[inline(always)]
    fn clear_ns_decls(&mut self) {
        self.ns_decls_buf.clear();
        self.ns_decl_seen.clear();
    }

    #[inline(always)]
    fn maybe_add_decl_slot(&mut self, slot: usize) {
        if let Some(uri) = self.ns.needed_decl(slot) {
            if !self.exclusive || self.ns_decl_seen.insert(slot) {
                self.ns_decls_buf.push((slot, uri));
            }
        }
    }

    #[inline(always)]
    fn maybe_add_decl(&mut self, prefix: &str) {
        if prefix == "xml" {
            return;
        }
        let Some(slot) = self.ns.lookup(prefix) else {
            return;
        };
        self.maybe_add_decl_slot(slot);
    }

    #[inline(always)]
    fn record_id_value(&mut self, value: &'a str, is_root: bool) {
        let norm = sanitize_xml_value(value);
        if is_root && self.expected_root_id == Some(norm.as_ref()) {
            self.root_id_matched = true;
        }
        if self.track_ids {
            if self.seen_ids.contains(&norm) {
                if self.duplicate_id.is_none() {
                    self.duplicate_id = Some(norm.into_owned());
                }
            } else {
                self.seen_ids.insert(norm);
            }
        }
    }

    #[inline(always)]
    fn is_id_attr(&self, ns_uri: &str, attr_local: &str) -> bool {
        if ns_uri.is_empty() {
            let b0 = attr_local.as_bytes().first().copied().unwrap_or(0);
            self.id_first_bytes[b0 as usize] && self.id_attrs.contains(attr_local)
        } else {
            ns_uri == XML_NS && attr_local == "id"
        }
    }

    #[inline(always)]
    fn record_id_attr(&mut self, ns_uri: &str, attr_local: &str, value: &'a str, is_root: bool) {
        if self.is_id_attr(ns_uri, attr_local) {
            self.record_id_value(value, is_root);
        }
    }

    #[inline]
    fn collect_inclusive_decls(&mut self) {
        let count = self.ns.prefixes.len();
        if self.ns.no_decl_mask != u64::MAX {
            let mut pending = !self.ns.no_decl_mask;
            while pending != 0 {
                let slot = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                if slot < count {
                    self.maybe_add_decl_slot(slot);
                }
            }
        }
        for i in 0..self.ns.pending_high.len() {
            let slot = self.ns.pending_high[i];
            self.maybe_add_decl_slot(slot);
        }
    }

    #[inline(always)]
    fn emit_ns_decls(&mut self) -> Result<(), F::Error> {
        if self.ns_decls_buf.is_empty() {
            return Ok(());
        }
        if self.ns_decls_buf.len() > 1 {
            let prefixes = &self.ns.prefixes;
            self.ns_decls_buf
                .sort_unstable_by(|a, b| prefixes[a.0].as_ref().cmp(prefixes[b.0].as_ref()));
        }
        for i in 0..self.ns_decls_buf.len() {
            let (slot, uri) = self.ns_decls_buf[i];
            let prefix = self.ns.prefixes[slot].as_ref();
            self.out.push_bytes(b" xmlns");
            if !prefix.is_empty() {
                self.out.push_byte(b':');
                self.out.push_name(prefix.as_bytes())?;
            }
            self.out.push_bytes(b"=\"");
            self.out.push_escaped_attr(self.ns.uri_str(uri))?;
            self.out.push_byte(b'"');
            self.out.maybe_flush()?;
            self.ns.push_rendered(slot, uri);
        }
        Ok(())
    }

    #[inline(always)]
    fn write_resolved_prefix(&mut self, prefix: ResolvedPrefix) -> Result<(), F::Error> {
        match prefix {
            ResolvedPrefix::None => {}
            ResolvedPrefix::Xml => {
                self.out.push_bytes(b"xml:");
            }
            ResolvedPrefix::Slot(slot) => {
                let p = self.ns.prefixes[slot].as_ref();
                if !p.is_empty() {
                    self.out.push_name(p.as_bytes())?;
                    self.out.push_byte(b':');
                }
            }
        }
        Ok(())
    }

    /// Exclusion affects output, while C14N 1.0 §2.1 requires rejection of
    /// relative namespace URIs anywhere in the input document.
    fn validate_excluded_namespaces(&self, root: NodeId) -> Result<(), F::Error> {
        let mut long_uris = HashSet::new();
        let mut is_relative = |uri: &str| {
            (uri.len() < 64 || long_uris.insert(slice_identity(uri)))
                && is_relative_namespace_uri(uri)
        };
        let mut node = root;
        loop {
            if let Some((element_uri, _, _)) = self.doc.element_qname_parts(node) {
                let mut relative = None;
                self.doc.for_each_ns_decl(node, |prefix, uri| {
                    if relative.is_none()
                        && !is_reserved_invalid_ns_decl(prefix, uri)
                        && is_relative(uri)
                    {
                        relative = Some(uri);
                    }
                });
                relative = relative.or(element_uri.filter(|uri| is_relative(uri)));
                if relative.is_none() {
                    self.doc.for_each_attribute_full(node, |uri, _, _, _| {
                        if relative.is_none() {
                            relative = uri.filter(|uri| is_relative(uri));
                        }
                    });
                }
                if let Some(uri) = relative {
                    return Err(F::relative_ns_error(uri.to_owned()));
                }
            }

            if let Some(child) = self.doc.first_child(node) {
                node = child;
                continue;
            }
            loop {
                if node == root {
                    return Ok(());
                }
                if let Some(sibling) = self.doc.next_sibling(node) {
                    node = sibling;
                    break;
                }
                node = self
                    .doc
                    .parent(node)
                    .expect("excluded subtree child has a parent");
            }
        }
    }

    // =========================================================================
    // Direct CompactTree fast path (iterative heap-backed frames, zero
    // DocStorage dispatch, zero attr sorting on 0/1-attr elements, single-byte
    // `>` scan for unowned text)
    // =========================================================================

    fn visit_compact_root(
        &mut self,
        t: &'a CompactTree<'doc>,
        input: &'a str,
    ) -> Result<(), F::Error> {
        if self.skip_node == Some(self.doc.root()) {
            return self.validate_excluded_namespaces(self.doc.root());
        }
        let mut seen_root_elem = false;
        let root_elem_idx = self
            .root_elem
            .and_then(|id| u32::try_from(id.0).ok())
            .unwrap_or(IDX_NONE);
        let mut stack: Vec<CompactFrame<'a>> = Vec::with_capacity(32);
        let mut cid = t.nodes[0].first_child;
        while cid != IDX_NONE {
            let n = t.nodes[cid as usize];
            let next = n.next_sibling;
            // Track document order relative to the document element even when
            // the document element itself is excluded by `skip_node` (W3C C14N
            // 1.0 §2.3: top-level misc before the document element gets a
            // trailing LF; top-level misc after it gets a leading LF).
            if cid == root_elem_idx {
                seen_root_elem = true;
            }
            if cid == self.skip_idx {
                self.validate_excluded_namespaces(NodeId::new(cid as usize))?;
                cid = next;
                continue;
            }
            match n.kind {
                KIND_ELEMENT => {
                    seen_root_elem = true;
                    self.enter_compact_element(t, input, cid, cid == root_elem_idx, &mut stack)?;
                    while let Some(frame) = stack.last_mut() {
                        let child_id = frame.next_child;
                        if child_id == IDX_NONE {
                            let done = stack.pop().unwrap();
                            self.ns.pop_rendered(done.rendered_mark);
                            self.ns.pop_inscope(done.inscope_mark);
                            self.out.push_bytes(b"</");
                            self.out.push_name(done.raw_name.as_bytes())?;
                            self.out.push_byte(b'>');
                            self.out.maybe_flush()?;
                            continue;
                        }
                        let cn = t.nodes[child_id as usize];
                        frame.next_child = cn.next_sibling;
                        if child_id == self.skip_idx {
                            self.validate_excluded_namespaces(NodeId::new(child_id as usize))?;
                            continue;
                        }
                        match cn.kind {
                            KIND_ELEMENT => {
                                self.enter_compact_element(t, input, child_id, false, &mut stack)?;
                            }
                            KIND_TEXT => {
                                let text = t.text_str(cn, input);
                                if (cn.flags & FLAG_OWNED_STR) == 0 {
                                    self.out.push_unowned_text(text)?;
                                } else {
                                    self.out.push_escaped_text(text)?;
                                }
                            }
                            KIND_CDATA => {
                                let text = t.text_str(cn, input);
                                self.out.push_escaped_text(text)?;
                            }
                            KIND_COMMENT if self.with_comments => {
                                let text = t.text_str(cn, input);
                                self.out.push_bytes(b"<!--");
                                self.out.push_escaped_cr_only(text)?;
                                self.out.push_bytes(b"-->");
                                self.out.maybe_flush()?;
                            }
                            KIND_PI => {
                                let target = t.pi_target_str(cn, input);
                                let data = t.pi_data_str(cn, input);
                                self.out.push_bytes(b"<?");
                                self.out.push_bytes_streaming(target.as_bytes())?;
                                if let Some(v) = data {
                                    if !v.is_empty() {
                                        self.out.push_byte(b' ');
                                        self.out.push_escaped_cr_only(v)?;
                                    }
                                }
                                self.out.push_bytes(b"?>");
                                self.out.maybe_flush()?;
                            }
                            _ => {}
                        }
                    }
                }
                KIND_COMMENT if self.include_top_level_misc && self.with_comments => {
                    let text = t.text_str(n, input);
                    if seen_root_elem {
                        self.out.push_byte(b'\n');
                    }
                    self.out.push_bytes(b"<!--");
                    self.out.push_escaped_cr_only(text)?;
                    self.out.push_bytes(b"-->");
                    if !seen_root_elem && root_elem_idx != IDX_NONE {
                        self.out.push_byte(b'\n');
                    }
                    self.out.maybe_flush()?;
                }
                KIND_PI if self.include_top_level_misc => {
                    let target = t.pi_target_str(n, input);
                    let data = t.pi_data_str(n, input);
                    if seen_root_elem {
                        self.out.push_byte(b'\n');
                    }
                    self.out.push_bytes(b"<?");
                    self.out.push_bytes_streaming(target.as_bytes())?;
                    if let Some(v) = data {
                        if !v.is_empty() {
                            self.out.push_byte(b' ');
                            self.out.push_escaped_cr_only(v)?;
                        }
                    }
                    self.out.push_bytes(b"?>");
                    if !seen_root_elem && root_elem_idx != IDX_NONE {
                        self.out.push_byte(b'\n');
                    }
                    self.out.maybe_flush()?;
                }
                _ => {}
            }
            cid = next;
        }
        Ok(())
    }

    fn enter_compact_element(
        &mut self,
        t: &'a CompactTree<'doc>,
        input: &'a str,
        idx: u32,
        is_root: bool,
        stack: &mut Vec<CompactFrame<'a>>,
    ) -> Result<(), F::Error> {
        let n = t.nodes[idx as usize];
        let owned = t.owned_strings.as_str();

        let inscope_mark = self.ns.inscope_undo.len();
        if (n.flags & FLAG_HAS_NS_DECLS) != 0 {
            for &d in t.elem_ns_decls(idx, n) {
                let pfx = d.prefix_in(input, owned);
                let uri = if d.ns_id == NS_NONE {
                    ""
                } else {
                    t.namespaces[d.ns_id as usize].as_ref()
                };
                if is_reserved_invalid_ns_decl(pfx, uri) {
                    continue;
                }
                if is_relative_namespace_uri(uri) {
                    self.ns.pop_inscope(inscope_mark);
                    return Err(F::relative_ns_error(uri.to_owned()));
                }
                if is_root {
                    self.root_ns_decls.push_unique(pfx, uri);
                }
                self.ns.push_inscope(pfx, uri);
            }
        }

        let raw_name = t.elem_raw_name(n, input);
        let colon = n.elem_colon_off();
        let elem_prefix = if colon == COLON_NONE {
            // Reconcile unprefixed elements against any inherited default
            // namespace (e.g. a no-namespace element prepended into a tree
            // with an active default namespace must clear slot 0 so `xmlns=""`
            // is emitted).
            if n.ns_id == NS_NONE {
                if self.ns.inscope[0].is_some() {
                    self.ns.push_inscope("", "");
                }
            } else {
                let elem_ns = t.namespaces[n.ns_id as usize].as_ref();
                if !self
                    .ns
                    .uri_eq(self.ns.inscope[0], Some(NsUri::Borrowed(elem_ns)))
                {
                    if is_relative_namespace_uri(elem_ns) {
                        self.ns.pop_inscope(inscope_mark);
                        return Err(F::relative_ns_error(elem_ns.to_owned()));
                    }
                    self.ns.push_inscope("", elem_ns);
                }
            }
            ""
        } else {
            &raw_name[..colon as usize]
        };

        let attr_len = n.elem_attr_len();
        let rendered_mark = self.ns.rendered_undo.len();
        let check_ids = self.track_ids || (is_root && self.expected_root_id.is_some());

        if attr_len == 0 {
            // Ultra-fast path: 0 attributes (50%+ of SAML elements)
            self.clear_ns_decls();
            if self.exclusive {
                self.maybe_add_decl(elem_prefix);
            }
            self.collect_inclusive_decls();

            self.out.push_byte(b'<');
            self.out.push_name(raw_name.as_bytes())?;
            self.emit_ns_decls()?;
            self.out.push_byte(b'>');
            self.out.maybe_flush()?;
        } else if attr_len == 1 {
            // Fast path: 1 attribute (no sorting or Vec push needed!)
            let a = t.attrs[n.elem_attr_start()];
            let ns_id = a.ns_id();
            let ns_uri = if ns_id == NS_NONE {
                ""
            } else {
                t.namespaces[ns_id as usize].as_ref()
            };
            let a_raw = a.raw_name_in(input, owned, t.edit_str());
            let a_colon = a.colon_off();
            let a_local = if a_colon == ATTR_COLON_NONE {
                a_raw
            } else {
                &a_raw[a_colon as usize + 1..]
            };
            let a_val = a.value_str(input, owned, t.edit_str());
            let a_pfx = if ns_id != NS_NONE {
                if ns_uri == XML_NS {
                    if is_root {
                        self.root_has_xml_attrs = true;
                    }
                    Some("xml")
                } else if a_colon != ATTR_COLON_NONE {
                    let p = &a_raw[..a_colon as usize];
                    (!p.is_empty()).then_some(p)
                } else {
                    None
                }
            } else {
                None
            };

            if check_ids {
                self.record_id_attr(ns_uri, a_local, a_val, is_root);
            }

            self.clear_ns_decls();
            if self.exclusive {
                self.maybe_add_decl(elem_prefix);
                if let Some(p) = a_pfx {
                    if p != "xml" {
                        self.maybe_add_decl(p);
                    }
                }
            }
            self.collect_inclusive_decls();

            self.out.push_byte(b'<');
            self.out.push_name(raw_name.as_bytes())?;
            self.emit_ns_decls()?;
            self.out.push_byte(b' ');
            if let Some(p) = a_pfx {
                self.out.push_name(p.as_bytes())?;
                self.out.push_byte(b':');
            }
            self.out.push_name(a_local.as_bytes())?;
            self.out.push_bytes(b"=\"");
            self.out.push_escaped_attr(a_val)?;
            self.out.push_bytes(b"\">");
            self.out.maybe_flush()?;
        } else {
            // General path: >= 2 attributes
            self.clear_ns_decls();
            self.attrs_buf.clear();

            for &a in t.elem_attrs(n) {
                let ns_id = a.ns_id();
                let ns_uri = if ns_id == NS_NONE {
                    ""
                } else {
                    t.namespaces[ns_id as usize].as_ref()
                };
                let a_raw = a.raw_name_in(input, owned, t.edit_str());
                let a_colon = a.colon_off();
                let a_local = if a_colon == ATTR_COLON_NONE {
                    a_raw
                } else {
                    &a_raw[a_colon as usize + 1..]
                };
                let a_val = a.value_str(input, owned, t.edit_str());
                let a_pfx = if ns_id != NS_NONE {
                    if ns_uri == XML_NS {
                        if is_root {
                            self.root_has_xml_attrs = true;
                        }
                        Some("xml")
                    } else if a_colon != ATTR_COLON_NONE {
                        let p = &a_raw[..a_colon as usize];
                        (!p.is_empty()).then_some(p)
                    } else {
                        None
                    }
                } else {
                    None
                };

                self.attrs_buf.push(C14nAttr {
                    ns_uri,
                    prefix: a_pfx,
                    local_name: a_local,
                    value: a_val,
                });
            }

            if self.exclusive {
                self.maybe_add_decl(elem_prefix);
                for i in 0..self.attrs_buf.len() {
                    if let Some(p) = self.attrs_buf[i].prefix {
                        if p != "xml" {
                            self.maybe_add_decl(p);
                        }
                    }
                }
            }
            self.collect_inclusive_decls();

            sort_attrs(&mut self.attrs_buf);

            // Check ID attributes in canonical sorted order so `duplicate_id`
            // is deterministic across attribute permutations and reparsing.
            if check_ids {
                for i in 0..self.attrs_buf.len() {
                    let attr = self.attrs_buf[i];
                    self.record_id_attr(attr.ns_uri, attr.local_name, attr.value, is_root);
                }
            }

            self.out.push_byte(b'<');
            self.out.push_name(raw_name.as_bytes())?;
            self.emit_ns_decls()?;

            for i in 0..self.attrs_buf.len() {
                let attr = self.attrs_buf[i];
                self.out.push_byte(b' ');
                if let Some(p) = attr.prefix {
                    self.out.push_name(p.as_bytes())?;
                    self.out.push_byte(b':');
                }
                self.out.push_name(attr.local_name.as_bytes())?;
                self.out.push_bytes(b"=\"");
                self.out.push_escaped_attr(attr.value)?;
                self.out.push_byte(b'"');
                self.out.maybe_flush()?;
            }
            self.out.push_byte(b'>');
            self.out.maybe_flush()?;
        }

        if n.first_child == IDX_NONE {
            // Leaf element: close immediately without pushing a frame.
            self.ns.pop_rendered(rendered_mark);
            self.ns.pop_inscope(inscope_mark);
            self.out.push_bytes(b"</");
            self.out.push_name(raw_name.as_bytes())?;
            self.out.push_byte(b'>');
            self.out.maybe_flush()?;
        } else {
            stack.push(CompactFrame {
                next_child: n.first_child,
                raw_name,
                inscope_mark,
                rendered_mark,
            });
        }
        Ok(())
    }

    // =========================================================================
    // Generic Mutable / reconciling path (iterative heap-backed frames +
    // full XML 1.0 & Namespaces 1.0 sanitization)
    // =========================================================================

    fn visit_root(&mut self) -> Result<(), F::Error> {
        let root_id = self.doc.root();
        if self.skip_node == Some(root_id) {
            return self.validate_excluded_namespaces(root_id);
        }
        let mut seen_root_elem = false;
        let mut stack: Vec<GenericFrame<'a>> = Vec::with_capacity(32);
        let mut child = self.doc.first_child(root_id);
        while let Some(cid) = child {
            let next = self.doc.next_sibling(cid);
            // Track document order relative to the document element even if
            // `skip_node` excludes it (W3C C14N 1.0 §2.3).
            if Some(cid) == self.root_elem {
                seen_root_elem = true;
            }
            if self.skip_node == Some(cid) {
                self.validate_excluded_namespaces(cid)?;
                child = next;
                continue;
            }
            match self.doc.node_kind_tag_of(cid) {
                Some(NodeKindTag::Element) => {
                    seen_root_elem = true;
                    self.enter_element(cid, Some(cid) == self.root_elem, &mut stack)?;
                    while let Some(frame) = stack.last_mut() {
                        let Some(child_id) = frame.next_child else {
                            let done = stack.pop().unwrap();
                            self.ns.pop_rendered(done.rendered_mark);
                            self.ns.pop_inscope(done.inscope_mark);
                            self.out.push_bytes(b"</");
                            self.write_resolved_prefix(done.effective_prefix)?;
                            self.out.push_name(done.effective_local.as_bytes())?;
                            self.out.push_byte(b'>');
                            self.out.maybe_flush()?;
                            continue;
                        };
                        frame.next_child = self.doc.next_sibling(child_id);
                        if self.skip_node == Some(child_id) {
                            self.validate_excluded_namespaces(child_id)?;
                            continue;
                        }
                        match self.doc.node_kind_tag_of(child_id) {
                            Some(NodeKindTag::Element) => {
                                self.enter_element(child_id, false, &mut stack)?;
                            }
                            Some(NodeKindTag::Text) | Some(NodeKindTag::CData) => {
                                if let Some(text) = self.doc.text_content(child_id) {
                                    self.out.push_escaped_text_sanitized(text)?;
                                }
                            }
                            Some(NodeKindTag::Comment) if self.with_comments => {
                                if let Some(text) = self.doc.comment_text(child_id) {
                                    self.out.push_bytes(b"<!--");
                                    self.out.push_sanitized_comment(text)?;
                                    self.out.push_bytes(b"-->");
                                    self.out.maybe_flush()?;
                                }
                            }
                            Some(NodeKindTag::ProcessingInstruction) => {
                                if let Some((raw_target, data)) = self.doc.pi_parts(child_id) {
                                    let target = crate::writer::sanitize_pi_target(raw_target);
                                    self.out.push_bytes(b"<?");
                                    self.out.push_bytes_streaming(target.as_bytes())?;
                                    if let Some(v) = data {
                                        let v = v.trim_start_matches([' ', '\t', '\n']);
                                        if !v.is_empty() {
                                            self.out.push_byte(b' ');
                                            self.out.push_sanitized_pi_data(v)?;
                                        }
                                    }
                                    self.out.push_bytes(b"?>");
                                    self.out.maybe_flush()?;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some(NodeKindTag::Comment) if self.include_top_level_misc && self.with_comments => {
                    if let Some(text) = self.doc.comment_text(cid) {
                        if seen_root_elem {
                            self.out.push_byte(b'\n');
                        }
                        self.out.push_bytes(b"<!--");
                        self.out.push_sanitized_comment(text)?;
                        self.out.push_bytes(b"-->");
                        if !seen_root_elem && self.root_elem.is_some() {
                            self.out.push_byte(b'\n');
                        }
                        self.out.maybe_flush()?;
                    }
                }
                Some(NodeKindTag::ProcessingInstruction) if self.include_top_level_misc => {
                    if let Some((raw_target, data)) = self.doc.pi_parts(cid) {
                        let target = crate::writer::sanitize_pi_target(raw_target);
                        if seen_root_elem {
                            self.out.push_byte(b'\n');
                        }
                        self.out.push_bytes(b"<?");
                        self.out.push_bytes_streaming(target.as_bytes())?;
                        if let Some(v) = data {
                            let v = v.trim_start_matches([' ', '\t', '\n']);
                            if !v.is_empty() {
                                self.out.push_byte(b' ');
                                self.out.push_sanitized_pi_data(v)?;
                            }
                        }
                        self.out.push_bytes(b"?>");
                        if !seen_root_elem && self.root_elem.is_some() {
                            self.out.push_byte(b'\n');
                        }
                        self.out.maybe_flush()?;
                    }
                }
                _ => {}
            }
            child = next;
        }
        Ok(())
    }

    /// Disambiguate colliding attribute names in `mutable_attrs_buf` so that
    /// no two emitted attributes share either a QName `(prefix, local)` or an
    /// expanded name `(ns_uri, local)` (XML 1.0 §3.1 / Namespaces 1.0 §6.3).
    ///
    /// Non-repaired attributes keep their original names while colliding
    /// repaired/duplicate attributes receive deterministic `_1`, `_2`, ...
    /// suffixes.
    fn disambiguate_mutable_attrs(&mut self) {
        let len = self.mutable_attrs_buf.len();
        if len <= 1 {
            return;
        }

        let ns = &self.ns;
        let attrs = &mut self.mutable_attrs_buf;

        // Fast check: detect whether any two attributes collide on either
        // emitted QName `(prefix, local)` or expanded name `(ns_uri, local)`.
        let has_collision = if len <= 8 {
            let mut dup = false;
            'outer: for i in 0..len {
                let pi = attrs[i].prefix;
                let li = attrs[i].local_name.as_ref();
                let ni = ns.attr_uri_group(attrs[i].ns_uri);
                for other in &attrs[i + 1..] {
                    let pj = other.prefix;
                    let lj = other.local_name.as_ref();
                    let nj = ns.attr_uri_group(other.ns_uri);
                    if li == lj && (pi == pj || (ni.is_some() && ni == nj)) {
                        dup = true;
                        break 'outer;
                    }
                }
            }
            dup
        } else {
            let mut seen_qname: HashSet<(ResolvedPrefix, &str)> = HashSet::with_capacity(len);
            let mut seen_expanded: HashSet<(NsUriIdentity, &str)> = HashSet::new();
            let mut dup = false;
            for attr in attrs.iter() {
                let p = attr.prefix;
                let l = attr.local_name.as_ref();
                let n_gid = ns.attr_uri_group(attr.ns_uri);
                if !seen_qname.insert((p, l))
                    || n_gid.is_some_and(|gid| !seen_expanded.insert((gid, l)))
                {
                    dup = true;
                    break;
                }
            }
            dup
        };

        if !has_collision {
            return;
        }

        // Reserve non-repaired attributes first so existing valid names (e.g.
        // `xmlns_`) take precedence over repaired fallbacks (e.g. `xmlns` -> `xmlns_`).
        let mut used_qnames: HashSet<(ResolvedPrefix, String)> = HashSet::with_capacity(len);
        let mut used_expanded: HashSet<(NsUriIdentity, String)> = HashSet::new();
        let mut needs_rename = vec![false; len];

        for pass in 0..2 {
            for (i, rename_slot) in needs_rename.iter_mut().enumerate().take(len) {
                let is_repaired = attrs[i].repaired_name;
                if (pass == 0 && is_repaired) || (pass == 1 && !is_repaired) {
                    continue;
                }
                let p = attrs[i].prefix;
                let l = attrs[i].local_name.as_ref().to_owned();
                let n_gid = ns.attr_uri_group(attrs[i].ns_uri);
                let qkey = (p, l.clone());
                let ekey = n_gid.map(|gid| (gid, l));
                let clash = used_qnames.contains(&qkey)
                    || ekey.as_ref().is_some_and(|k| used_expanded.contains(k));
                if clash {
                    *rename_slot = true;
                } else {
                    used_qnames.insert(qkey);
                    if let Some(ek) = ekey {
                        used_expanded.insert(ek);
                    }
                }
            }
        }

        // Track the next candidate suffix per QName group `(prefix, base)` and
        // per expanded-name group `(ns_uri_gid, base)` so colliding runs assign
        // suffixes in O(1) amortized time instead of restarting from 1.
        let mut next_qname_suffix: HashMap<(ResolvedPrefix, String), usize> = HashMap::new();
        let mut next_expanded_suffix: HashMap<(NsUriIdentity, String), usize> = HashMap::new();

        for (i, &rename) in needs_rename.iter().enumerate() {
            if !rename {
                continue;
            }
            let p = attrs[i].prefix;
            let base = attrs[i].local_name.as_ref().to_owned();
            let n_gid = ns.attr_uri_group(attrs[i].ns_uri);
            let q_group = (p, base.clone());
            let mut suffix = next_qname_suffix.get(&q_group).copied().unwrap_or(1);
            let e_group = n_gid.map(|gid| {
                let eg = (gid, base.clone());
                if let Some(&es) = next_expanded_suffix.get(&eg) {
                    suffix = suffix.max(es);
                }
                eg
            });
            loop {
                let cand = format!("{base}_{suffix}");
                let qkey = (p, cand.clone());
                let ekey = n_gid.map(|gid| (gid, cand.clone()));
                if !used_qnames.contains(&qkey)
                    && !ekey.as_ref().is_some_and(|k| used_expanded.contains(k))
                {
                    used_qnames.insert(qkey);
                    if let Some(ek) = ekey {
                        used_expanded.insert(ek);
                    }
                    let next = suffix + 1;
                    next_qname_suffix.insert(q_group, next);
                    if let Some(eg) = e_group {
                        next_expanded_suffix.insert(eg, next);
                    }
                    attrs[i].local_name = Cow::Owned(cand);
                    break;
                }
                suffix += 1;
            }
        }
    }

    fn enter_element(
        &mut self,
        id: NodeId,
        is_root: bool,
        stack: &mut Vec<GenericFrame<'a>>,
    ) -> Result<(), F::Error> {
        let inscope_mark = self.ns.inscope_undo.len();
        self.pinned_slots.clear();
        let mut rel_uri_err: Option<String> = None;
        if self.doc.has_own_ns_decls(id) {
            // `self.pinned_slots` tracks all slots declared on this element in
            // O(1) while a monotonically advancing `__N` suffix counter keeps
            // sanitizing large invalid declaration lists O(n).
            let mut next_sanitized_suffix = 1usize;
            self.doc.for_each_ns_decl(id, |pfx, uri| {
                if rel_uri_err.is_some() || is_reserved_invalid_ns_decl(pfx, uri) {
                    return;
                }
                let Some(norm_uri) = self.ns.normalize_uri(uri) else {
                    rel_uri_err = Some(uri.to_owned());
                    return;
                };
                if pfx.is_empty() || crate::writer::is_valid_xml_ncname(pfx) {
                    if is_root {
                        self.root_ns_decls
                            .record(pfx, (!uri.is_empty()).then_some(norm_uri));
                    }
                    if let Some(slot) = self.ns.push_inscope_uri(pfx, norm_uri) {
                        self.pinned_slots.insert(slot);
                    }
                } else {
                    // Programmatic invalid declaration prefix: sanitize to a
                    // valid XML NCName (`_`, disambiguating collisions on this
                    // element with `__1`, `__2`, ...) before interning.
                    let base = crate::writer::safe_xml_ncname(pfx);
                    let cand = if !self
                        .ns
                        .lookup(base.as_ref())
                        .is_some_and(|s| self.pinned_slots.contains(s))
                    {
                        base.into_owned()
                    } else {
                        loop {
                            let candidate = format!("__{next_sanitized_suffix}");
                            next_sanitized_suffix += 1;
                            if !self
                                .ns
                                .lookup(&candidate)
                                .is_some_and(|s| self.pinned_slots.contains(s))
                            {
                                break candidate;
                            }
                        }
                    };
                    if is_root {
                        self.root_ns_decls.record(&cand, Some(norm_uri));
                    }
                    let slot = self.ns.intern_owned(cand);
                    self.ns.push_inscope_slot(slot, norm_uri);
                    self.pinned_slots.insert(slot);
                }
            });
        }
        if let Some(uri) = rel_uri_err {
            self.ns.pop_inscope(inscope_mark);
            return Err(F::relative_ns_error(uri));
        }

        let Some((raw_elem_ns, raw_elem_prefix, raw_local_name)) = self.doc.element_qname_parts(id)
        else {
            self.ns.pop_inscope(inscope_mark);
            return Ok(());
        };

        let elem_ns = raw_elem_ns.filter(|u| !u.is_empty());
        let elem_prefix = raw_elem_prefix.filter(|p| !p.is_empty());
        let safe_elem_local = crate::writer::safe_xml_ncname(raw_local_name);

        self.clear_ns_decls();
        self.mutable_attrs_buf.clear();

        // Reconcile the element's QName with the in-scope namespace bindings
        // (matching `plan_element_namespaces` and name sanitization in `src/dom.rs`).
        let effective_elem_prefix: ResolvedPrefix = match (elem_prefix, elem_ns) {
            (None, None) => {
                if self.ns.inscope[0].is_some() {
                    self.ns.push_inscope("", "");
                    self.pinned_slots.insert(0);
                    if is_root {
                        self.root_ns_decls.record("", None);
                    }
                }
                ResolvedPrefix::None
            }
            (Some("xml"), None) | (_, Some(XML_NS)) => ResolvedPrefix::Xml,
            (Some("xmlns"), None) => {
                if self.ns.inscope[0].is_some() {
                    self.ns.push_inscope("", "");
                    self.pinned_slots.insert(0);
                    if is_root {
                        self.root_ns_decls.record("", None);
                    }
                }
                ResolvedPrefix::None
            }
            (Some(p), None) => {
                if crate::writer::is_valid_xml_ncname(p) {
                    if let Some(slot) = self
                        .ns
                        .lookup(p)
                        .filter(|&slot| self.ns.inscope[slot].is_some())
                    {
                        self.pinned_slots.insert(slot);
                        ResolvedPrefix::Slot(slot)
                    } else {
                        if self.ns.inscope[0].is_some() {
                            self.ns.push_inscope("", "");
                            self.pinned_slots.insert(0);
                            if is_root {
                                self.root_ns_decls.record("", None);
                            }
                        }
                        ResolvedPrefix::None
                    }
                } else {
                    if self.ns.inscope[0].is_some() {
                        self.ns.push_inscope("", "");
                        self.pinned_slots.insert(0);
                        if is_root {
                            self.root_ns_decls.record("", None);
                        }
                    }
                    ResolvedPrefix::None
                }
            }
            (_, Some(u)) if u == XMLNS_NS => {
                if self.ns.inscope[0].is_some() {
                    self.ns.push_inscope("", "");
                    self.pinned_slots.insert(0);
                    if is_root {
                        self.root_ns_decls.record("", None);
                    }
                }
                ResolvedPrefix::None
            }
            (Some("xml"), Some(u)) | (Some("xmlns"), Some(u)) => {
                let Some(norm_u) = self.ns.normalize_uri(u) else {
                    self.ns.pop_inscope(inscope_mark);
                    return Err(F::relative_ns_error(u.to_owned()));
                };
                let slot = self.ns.prefix_for_or_alloc(
                    &mut self.pinned_slots,
                    norm_u,
                    is_root,
                    &mut self.root_ns_decls,
                );
                self.pinned_slots.insert(slot);
                ResolvedPrefix::Slot(slot)
            }
            (Some(p), Some(u)) => {
                let Some(norm_u) = self.ns.normalize_uri(u) else {
                    self.ns.pop_inscope(inscope_mark);
                    return Err(F::relative_ns_error(u.to_owned()));
                };
                let slot = if crate::writer::is_valid_xml_ncname(p) {
                    self.ns.ensure_binding(
                        &mut self.pinned_slots,
                        p,
                        norm_u,
                        is_root,
                        &mut self.root_ns_decls,
                    )
                } else {
                    self.ns.prefix_for_or_alloc(
                        &mut self.pinned_slots,
                        norm_u,
                        is_root,
                        &mut self.root_ns_decls,
                    )
                };
                self.pinned_slots.insert(slot);
                ResolvedPrefix::Slot(slot)
            }
            (None, Some(u)) => {
                let Some(norm_u) = self.ns.normalize_uri(u) else {
                    self.ns.pop_inscope(inscope_mark);
                    return Err(F::relative_ns_error(u.to_owned()));
                };
                let slot = self.ns.ensure_binding(
                    &mut self.pinned_slots,
                    "",
                    norm_u,
                    is_root,
                    &mut self.root_ns_decls,
                );
                if slot == 0 {
                    ResolvedPrefix::None
                } else {
                    self.pinned_slots.insert(slot);
                    ResolvedPrefix::Slot(slot)
                }
            }
        };

        let check_ids = self.track_ids || (is_root && self.expected_root_id.is_some());
        if self.doc.has_attributes(id) {
            self.doc
                .for_each_attribute_full(id, |raw_ns_uri, raw_prefix, attr_local, value| {
                    if rel_uri_err.is_some() {
                        return;
                    }
                    let attr_ns = raw_ns_uri.filter(|u| !u.is_empty());
                    let attr_pfx = raw_prefix.filter(|p| !p.is_empty());
                    let (effective_prefix, eff_ns_uri, eff_local, repaired_name): (
                        ResolvedPrefix,
                        NsUri<'a>,
                        Cow<'a, str>,
                        bool,
                    ) = match (attr_pfx, attr_ns) {
                        (None, None) if attr_local == "xmlns" => (
                            ResolvedPrefix::None,
                            NsUri::Borrowed(""),
                            Cow::Borrowed("xmlns_"),
                            true,
                        ),
                        (None, None) => {
                            let safe = crate::writer::safe_xml_ncname(attr_local);
                            let repaired = safe.as_ref() != attr_local;
                            (ResolvedPrefix::None, NsUri::Borrowed(""), safe, repaired)
                        }
                        (Some("xml"), None) | (_, Some(XML_NS)) => {
                            if is_root {
                                self.root_has_xml_attrs = true;
                            }
                            let safe = crate::writer::safe_xml_ncname(attr_local);
                            let repaired = safe.as_ref() != attr_local;
                            (ResolvedPrefix::Xml, NsUri::Borrowed(XML_NS), safe, repaired)
                        }
                        (Some("xmlns"), None) => {
                            if attr_local == "xmlns" {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    Cow::Borrowed("xmlns_"),
                                    true,
                                )
                            } else {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    crate::writer::safe_xml_ncname(attr_local),
                                    true,
                                )
                            }
                        }
                        (Some(p), None) => {
                            if crate::writer::is_valid_xml_ncname(p) {
                                if let Some((slot, bound_uri)) = self
                                    .ns
                                    .lookup(p)
                                    .and_then(|slot| self.ns.inscope[slot].map(|u| (slot, u)))
                                {
                                    self.pinned_slots.insert(slot);
                                    let safe = crate::writer::safe_xml_ncname(attr_local);
                                    let repaired = safe.as_ref() != attr_local;
                                    (ResolvedPrefix::Slot(slot), bound_uri, safe, repaired)
                                } else if attr_local == "xmlns" {
                                    (
                                        ResolvedPrefix::None,
                                        NsUri::Borrowed(""),
                                        Cow::Borrowed("xmlns_"),
                                        true,
                                    )
                                } else {
                                    (
                                        ResolvedPrefix::None,
                                        NsUri::Borrowed(""),
                                        crate::writer::safe_xml_ncname(attr_local),
                                        true,
                                    )
                                }
                            } else if attr_local == "xmlns" {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    Cow::Borrowed("xmlns_"),
                                    true,
                                )
                            } else {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    crate::writer::safe_xml_ncname(attr_local),
                                    true,
                                )
                            }
                        }
                        (_, Some(u)) if u == XMLNS_NS => {
                            if attr_local == "xmlns" {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    Cow::Borrowed("xmlns_"),
                                    true,
                                )
                            } else {
                                (
                                    ResolvedPrefix::None,
                                    NsUri::Borrowed(""),
                                    crate::writer::safe_xml_ncname(attr_local),
                                    true,
                                )
                            }
                        }
                        (Some("xml"), Some(u)) | (Some("xmlns"), Some(u)) => {
                            let Some(norm_u) = self.ns.normalize_uri(u) else {
                                rel_uri_err = Some(u.to_owned());
                                return;
                            };
                            let slot = self.ns.prefix_for_or_alloc(
                                &mut self.pinned_slots,
                                norm_u,
                                is_root,
                                &mut self.root_ns_decls,
                            );
                            self.pinned_slots.insert(slot);
                            let safe = crate::writer::safe_xml_ncname(attr_local);
                            let repaired = safe.as_ref() != attr_local;
                            (ResolvedPrefix::Slot(slot), norm_u, safe, repaired)
                        }
                        (Some(p), Some(u)) => {
                            let Some(norm_u) = self.ns.normalize_uri(u) else {
                                rel_uri_err = Some(u.to_owned());
                                return;
                            };
                            let slot = if crate::writer::is_valid_xml_ncname(p) {
                                self.ns.ensure_binding(
                                    &mut self.pinned_slots,
                                    p,
                                    norm_u,
                                    is_root,
                                    &mut self.root_ns_decls,
                                )
                            } else {
                                self.ns.prefix_for_or_alloc(
                                    &mut self.pinned_slots,
                                    norm_u,
                                    is_root,
                                    &mut self.root_ns_decls,
                                )
                            };
                            self.pinned_slots.insert(slot);
                            let safe = crate::writer::safe_xml_ncname(attr_local);
                            let repaired = safe.as_ref() != attr_local;
                            (ResolvedPrefix::Slot(slot), norm_u, safe, repaired)
                        }
                        (None, Some(u)) => {
                            let Some(norm_u) = self.ns.normalize_uri(u) else {
                                rel_uri_err = Some(u.to_owned());
                                return;
                            };
                            let slot = self.ns.prefix_for_or_alloc(
                                &mut self.pinned_slots,
                                norm_u,
                                is_root,
                                &mut self.root_ns_decls,
                            );
                            self.pinned_slots.insert(slot);
                            let safe = crate::writer::safe_xml_ncname(attr_local);
                            let repaired = safe.as_ref() != attr_local;
                            (ResolvedPrefix::Slot(slot), norm_u, safe, repaired)
                        }
                    };

                    self.mutable_attrs_buf.push(MutableC14nAttr {
                        ns_uri: eff_ns_uri,
                        prefix: effective_prefix,
                        local_name: eff_local,
                        value,
                        repaired_name,
                    });
                });
        }
        if let Some(uri) = rel_uri_err {
            self.ns.pop_inscope(inscope_mark);
            return Err(F::relative_ns_error(uri));
        }

        self.disambiguate_mutable_attrs();

        if self.exclusive {
            match effective_elem_prefix {
                ResolvedPrefix::None => self.maybe_add_decl_slot(0),
                ResolvedPrefix::Xml => {}
                ResolvedPrefix::Slot(slot) => self.maybe_add_decl_slot(slot),
            }
            for i in 0..self.mutable_attrs_buf.len() {
                match self.mutable_attrs_buf[i].prefix {
                    ResolvedPrefix::None | ResolvedPrefix::Xml => {}
                    ResolvedPrefix::Slot(slot) => self.maybe_add_decl_slot(slot),
                }
            }
        }
        self.collect_inclusive_decls();

        sort_mutable_attrs(&mut self.mutable_attrs_buf, &self.ns);

        // Check ID attributes after disambiguation and canonical sorting so
        // renamed duplicate attributes (e.g. `ID` -> `ID_1`) are not
        // misclassified as IDs and `duplicate_id` is deterministic across
        // attribute permutations and reparsing.
        if check_ids {
            for i in 0..self.mutable_attrs_buf.len() {
                let attr = &self.mutable_attrs_buf[i];
                if self.is_id_attr(self.ns.uri_str(attr.ns_uri), &attr.local_name) {
                    self.record_id_value(attr.value, is_root);
                }
            }
        }

        // Emit start tag
        self.out.push_byte(b'<');
        self.write_resolved_prefix(effective_elem_prefix)?;
        self.out.push_name(safe_elem_local.as_bytes())?;

        let rendered_mark = self.ns.rendered_undo.len();
        self.emit_ns_decls()?;

        for i in 0..self.mutable_attrs_buf.len() {
            let prefix = self.mutable_attrs_buf[i].prefix;
            let value = self.mutable_attrs_buf[i].value;
            self.out.push_byte(b' ');
            self.write_resolved_prefix(prefix)?;
            self.out
                .push_name(self.mutable_attrs_buf[i].local_name.as_bytes())?;
            self.out.push_bytes(b"=\"");
            self.out.push_escaped_attr_sanitized(value)?;
            self.out.push_byte(b'"');
            self.out.maybe_flush()?;
        }
        self.out.push_byte(b'>');
        self.out.maybe_flush()?;

        match self.doc.first_child(id) {
            None => {
                // Leaf element: close immediately without pushing a frame.
                self.ns.pop_rendered(rendered_mark);
                self.ns.pop_inscope(inscope_mark);
                self.out.push_bytes(b"</");
                self.write_resolved_prefix(effective_elem_prefix)?;
                self.out.push_name(safe_elem_local.as_bytes())?;
                self.out.push_byte(b'>');
                self.out.maybe_flush()?;
            }
            Some(first_child) => {
                stack.push(GenericFrame {
                    next_child: Some(first_child),
                    effective_prefix: effective_elem_prefix,
                    effective_local: safe_elem_local,
                    inscope_mark,
                    rendered_mark,
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::{Attribute, QName};

    fn default_opts<'a>() -> C14nStreamOptions<'a> {
        C14nStreamOptions {
            exclusive: false,
            with_comments: false,
            include_top_level_misc: true,
            inclusive_prefixes: &[],
            skip_node: None,
            id_attrs: &[],
            initial_ids: &[],
            expected_root_id: None,
        }
    }

    fn c14n_string(doc: &Document<'_>, opts: &C14nStreamOptions<'_>) -> (String, C14nStreamResult) {
        let mut out = Vec::new();
        let res = doc
            .stream_c14n_chunks(opts, |chunk| -> Result<(), ()> {
                out.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
        (String::from_utf8(out).unwrap(), res)
    }

    #[test]
    fn canonicalize_compact_edits_before_and_after_import() {
        let mut src = crate::parse("<item original='old'/>").unwrap();
        let item = src.document_element().unwrap();
        src.set_attribute_compact(item, "original", None, None, "<new>")
            .unwrap();
        let expected_single = r#"<item original="&lt;new>"></item>"#;
        assert_eq!(c14n_string(&src, &default_opts()).0, expected_single);

        src.set_attribute_compact(item, "added", None, None, "A&B")
            .unwrap();
        let expected_item = r#"<item added="A&amp;B" original="&lt;new>"></item>"#;
        assert_eq!(c14n_string(&src, &default_opts()).0, expected_item);
        let mut dst = crate::parse("<outer/>").unwrap();
        let outer = dst.document_element().unwrap();
        dst.import_subtree_with_ns(&src, item, true, Some(outer))
            .unwrap();
        src.remove_attribute_compact(item, "added", None).unwrap();
        assert_eq!(
            c14n_string(&dst, &default_opts()).0,
            format!("<outer>{expected_item}</outer>")
        );
        assert_eq!(c14n_string(&src, &default_opts()).0, expected_single);
    }

    // -------------------------------------------------------------------------
    // Issue 1: Reset inherited default namespace for no-namespace compact elems
    // -------------------------------------------------------------------------

    #[test]
    fn compact_prepended_no_ns_element_resets_inherited_default_ns() {
        let mut dst = crate::parse(r#"<root xmlns="urn:dst"><a/></root>"#).unwrap();
        let src = crate::parse(r#"<item><sub/></item>"#).unwrap();
        let dst_root = dst.document_element().unwrap();
        let src_root = src.document_element().unwrap();
        dst.import_subtree_prepend(&src, src_root, dst_root);
        assert!(
            matches!(dst.storage, DocStorage::Compact(_)),
            "document should stay in compact storage"
        );

        let expected = r#"<root xmlns="urn:dst"><item xmlns=""><sub></sub></item><a></a></root>"#;

        let (inc, _) = c14n_string(&dst, &default_opts());
        assert_eq!(inc, expected);

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&dst, &exc_opts);
        assert_eq!(exc, expected);
    }

    #[test]
    fn compact_prepended_prefixed_wrapper_with_no_ns_descendant_resets_default_ns() {
        let mut dst = crate::parse(r#"<root xmlns="urn:dst"><a/></root>"#).unwrap();
        let src = crate::parse(r#"<x:wrap xmlns:x="urn:x"><item/></x:wrap>"#).unwrap();
        let dst_root = dst.document_element().unwrap();
        let src_root = src.document_element().unwrap();
        dst.import_subtree_prepend(&src, src_root, dst_root);
        assert!(matches!(dst.storage, DocStorage::Compact(_)));

        let expected = r#"<root xmlns="urn:dst"><x:wrap xmlns:x="urn:x"><item xmlns=""></item></x:wrap><a></a></root>"#;

        let (inc, _) = c14n_string(&dst, &default_opts());
        assert_eq!(inc, expected);

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&dst, &exc_opts);
        assert_eq!(exc, expected);
    }

    #[test]
    fn compact_exclusive_c14n_skips_xmlns_reset_when_default_ns_not_rendered() {
        let mut dst = crate::parse(r#"<r:root xmlns:r="urn:r" xmlns="urn:dst"/>"#).unwrap();
        let src = crate::parse(r#"<item/>"#).unwrap();
        let dst_root = dst.document_element().unwrap();
        let src_root = src.document_element().unwrap();
        dst.import_subtree_prepend(&src, src_root, dst_root);
        assert!(matches!(dst.storage, DocStorage::Compact(_)));

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&dst, &exc_opts);
        assert_eq!(exc, r#"<r:root xmlns:r="urn:r"><item></item></r:root>"#);

        exc_opts.inclusive_prefixes = &["#default"];
        let (exc_incl, _) = c14n_string(&dst, &exc_opts);
        assert_eq!(
            exc_incl,
            r#"<r:root xmlns="urn:dst" xmlns:r="urn:r"><item xmlns=""></item></r:root>"#
        );
    }

    // -------------------------------------------------------------------------
    // Issue 2: Mutable C14N QName namespace reconciliation
    // -------------------------------------------------------------------------

    #[test]
    fn mutable_reconciles_undeclared_element_and_attribute_qnames() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let foo = doc.create_element(QName::full("p", "urn:foo", "Foo"));
        doc.append_child(root_id, foo);

        // Child with unprefixed default namespace, no stored ns_decls
        let def = doc.create_element(QName::with_namespace("urn:def", "Def"));
        doc.append_child(foo, def);

        // Child in no namespace under `urn:def` -> must emit `xmlns=""`
        let plain = doc.create_element(QName::local("Plain"));
        doc.append_child(def, plain);

        // Child with prefixed undeclared attribute + prefixless namespaced attribute
        let child = doc.create_element(QName::local("Child"));
        doc.append_child(foo, child);
        if let Some(elem) = doc.element_mut(child) {
            elem.attributes.push(Attribute {
                name: QName::full("a", "urn:a", "one"),
                value: "1".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::with_namespace("urn:b", "two"),
                value: "2".into(),
            });
            // Attribute reusing already-in-scope prefix `p` (`urn:foo`) without a prefix
            elem.attributes.push(Attribute {
                name: QName::with_namespace("urn:foo", "three"),
                value: "3".into(),
            });
        }

        let expected = concat!(
            r#"<p:Foo xmlns:p="urn:foo">"#,
            r#"<Def xmlns="urn:def"><Plain xmlns=""></Plain></Def>"#,
            r#"<Child xmlns:a="urn:a" xmlns:ns0="urn:b" a:one="1" ns0:two="2" p:three="3"></Child>"#,
            r#"</p:Foo>"#,
        );

        let (inc, res) = c14n_string(&doc, &default_opts());
        assert_eq!(inc, expected);
        assert_eq!(
            res.root_ns_decls,
            vec![("p".to_string(), "urn:foo".to_string())]
        );

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, expected);

        // Re-parse canonical output to confirm namespace-well-formedness and fidelity.
        let reparsed = crate::parse(&inc).unwrap();
        let r_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(r_root),
            Some((Some("urn:foo"), Some("p"), "Foo"))
        );
    }

    #[test]
    fn mutable_reconciles_prefix_collisions_without_hijacking_element_or_attrs() {
        let mut doc = Document::new();
        let root_id = doc.root();
        // Root binds `p` -> `urn:one` and `ns0` -> `urn:taken`
        let root = doc.create_element(QName::full("p", "urn:one", "Root"));
        doc.append_child(root_id, root);
        if let Some(elem) = doc.element_mut(root) {
            elem.namespace_declarations
                .push(("ns0".into(), "urn:taken".into()));
        }

        // Child inherits `p` -> `urn:one` on its own element QName,
        // carries a conflicting attribute `p:x` in `urn:two`,
        // and carries a prefixless attribute in `urn:three`.
        // Since `p` is pinned by the element and `ns0` is taken in scope,
        // the attributes must allocate `ns1` and `ns2` without overwriting `p`.
        let child = doc.create_element(QName::full("p", "urn:one", "Child"));
        doc.append_child(root, child);
        if let Some(elem) = doc.element_mut(child) {
            elem.attributes.push(Attribute {
                name: QName::full("p", "urn:two", "x"),
                value: "vx".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::with_namespace("urn:three", "y"),
                value: "vy".into(),
            });
        }

        let (inc, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            inc,
            concat!(
                r#"<p:Root xmlns:ns0="urn:taken" xmlns:p="urn:one">"#,
                r#"<p:Child xmlns:ns1="urn:two" xmlns:ns2="urn:three" ns2:y="vy" ns1:x="vx"></p:Child>"#,
                r#"</p:Root>"#,
            )
        );

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(
            exc,
            concat!(
                r#"<p:Root xmlns:p="urn:one">"#,
                r#"<p:Child xmlns:ns1="urn:two" xmlns:ns2="urn:three" ns2:y="vy" ns1:x="vx"></p:Child>"#,
                r#"</p:Root>"#,
            )
        );

        // Verify re-parsed QNames preserve exact namespaces for element and both attributes.
        let reparsed = crate::parse(&inc).unwrap();
        let r_child = reparsed
            .first_child(reparsed.document_element().unwrap())
            .unwrap();
        assert_eq!(
            reparsed.element_qname_parts(r_child),
            Some((Some("urn:one"), Some("p"), "Child"))
        );
        let mut attrs = Vec::new();
        reparsed.for_each_attribute_full(r_child, |ns, _, local, val| {
            attrs.push((ns.map(str::to_owned), local.to_owned(), val.to_owned()));
        });
        assert_eq!(
            attrs,
            vec![
                (Some("urn:three".into()), "y".into(), "vy".into()),
                (Some("urn:two".into()), "x".into(), "vx".into()),
            ]
        );
    }

    #[test]
    fn mutable_reconciles_prefixless_attribute_in_default_namespace() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let root = doc.create_element(QName::with_namespace("urn:def", "Root"));
        doc.append_child(root_id, root);
        if let Some(elem) = doc.element_mut(root) {
            // Attributes are never in the default namespace, so this must get a non-empty prefix.
            elem.attributes.push(Attribute {
                name: QName::with_namespace("urn:def", "attr"),
                value: "v".into(),
            });
        }

        let (inc, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            inc,
            r#"<Root xmlns="urn:def" xmlns:ns0="urn:def" ns0:attr="v"></Root>"#
        );

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(
            exc,
            r#"<Root xmlns="urn:def" xmlns:ns0="urn:def" ns0:attr="v"></Root>"#
        );
    }

    // -------------------------------------------------------------------------
    // Issue 3: Escape CR in comments (mutable + top-level + child)
    // -------------------------------------------------------------------------

    #[test]
    fn comments_escape_cr_only_without_escaping_other_chars() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let top_before = doc.create_comment("top\r<before>&\"'");
        let elem = doc.create_element(QName::local("r"));
        let inner = doc.create_comment("a\rb\r\nc<&>");
        let top_after = doc.create_comment("after\r");
        doc.append_child(root_id, top_before);
        doc.append_child(root_id, elem);
        doc.append_child(elem, inner);
        doc.append_child(root_id, top_after);

        let mut opts = default_opts();
        opts.with_comments = true;
        let (out, _) = c14n_string(&doc, &opts);
        assert_eq!(
            out,
            "<!--top&#xD;<before>&\"'-->\n<r><!--a&#xD;b&#xD;\nc<&>--></r>\n<!--after&#xD;-->"
        );

        // Large CR-heavy comment streams incrementally in bounded chunks and propagates errors.
        let mut large_doc = Document::new();
        let lroot = large_doc.root();
        let lr = large_doc.create_element(QName::local("r"));
        let cr_payload = "\r".repeat(200 * 1024);
        let lcomment = large_doc.create_comment(&cr_payload);
        large_doc.append_child(lroot, lr);
        large_doc.append_child(lr, lcomment);
        let mut c_chunks = 0usize;
        let mut c_max = 0usize;
        large_doc
            .stream_c14n_chunks(&opts, |chunk| -> Result<(), ()> {
                c_chunks += 1;
                c_max = c_max.max(chunk.len());
                Ok(())
            })
            .unwrap();
        assert!(c_chunks >= 4);
        assert!(c_max <= CHUNK_CAPACITY);

        let err = large_doc.stream_c14n_chunks(&opts, |_| -> Result<(), &'static str> {
            Err("comment_abort")
        });
        assert_eq!(err.unwrap_err(), C14nStreamError::Callback("comment_abort"));
    }

    // -------------------------------------------------------------------------
    // Issues 4, 5, 6: Bounded streaming for escaped text, attributes, comments, PIs
    // -------------------------------------------------------------------------

    #[test]
    fn streaming_bounds_chunk_size_for_consecutive_escapable_text_compact_and_mutable() {
        // 1 MiB of `>` -> 4 MiB of `&gt;`: must flush incrementally instead of buffering 4 MiB.
        let payload = ">".repeat(1024 * 1024);
        let xml = format!("<r>{}</r>", payload);

        // Compact unowned fast path (`push_unowned_text_with_gt`)
        let compact_doc = crate::parse(&xml).unwrap();
        assert!(matches!(compact_doc.storage, DocStorage::Compact(_)));
        let mut chunk_count = 0usize;
        let mut max_chunk = 0usize;
        let mut total_bytes = 0usize;
        compact_doc
            .stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
                chunk_count += 1;
                max_chunk = max_chunk.max(chunk.len());
                total_bytes += chunk.len();
                Ok(())
            })
            .unwrap();
        assert!(
            chunk_count > 4,
            "expected incremental flushing, got {chunk_count} chunks"
        );
        assert!(
            max_chunk <= CHUNK_CAPACITY,
            "chunk exceeded capacity: {max_chunk}"
        );
        assert_eq!(total_bytes, 3 + 4 * 1024 * 1024 + 4);

        // Callback error must abort early before processing the whole node.
        let mut err_chunks = 0usize;
        let err =
            compact_doc.stream_c14n_chunks(&default_opts(), |_| -> Result<(), &'static str> {
                err_chunks += 1;
                if err_chunks == 2 {
                    return Err("stop");
                }
                Ok(())
            });
        assert_eq!(err.unwrap_err(), C14nStreamError::Callback("stop"));
        assert_eq!(err_chunks, 2);

        // Mutable path (`push_escaped_text`)
        let mut mutable_doc = Document::new();
        let r = mutable_doc.create_element(QName::local("r"));
        let root_id = mutable_doc.root();
        mutable_doc.append_child(root_id, r);
        let t = mutable_doc.create_text(&payload);
        mutable_doc.append_child(r, t);
        let mut m_chunks = 0usize;
        let mut m_max = 0usize;
        mutable_doc
            .stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
                m_chunks += 1;
                m_max = m_max.max(chunk.len());
                Ok(())
            })
            .unwrap();
        assert!(m_chunks > 4);
        assert!(m_max <= CHUNK_CAPACITY);
    }

    #[test]
    fn streaming_bounds_large_attribute_values_and_propagates_errors() {
        // 1) Large escapable attribute value (all `"` -> `&quot;`, ~3 MiB output)
        let esc_val = "\"".repeat(512 * 1024);
        let mut mdoc = Document::new();
        let root_id = mdoc.root();
        let r = mdoc.create_element(QName::local("r"));
        mdoc.append_child(root_id, r);
        if let Some(elem) = mdoc.element_mut(r) {
            elem.attributes.push(Attribute {
                name: QName::local("a"),
                value: esc_val.into(),
            });
        }

        let mut chunks = 0usize;
        let mut max_chunk = 0usize;
        let mut total = 0usize;
        mdoc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            chunks += 1;
            max_chunk = max_chunk.max(chunk.len());
            total += chunk.len();
            Ok(())
        })
        .unwrap();
        assert!(
            chunks > 4,
            "expected multiple streamed chunks for large attribute, got {chunks}"
        );
        assert!(
            max_chunk <= CHUNK_CAPACITY,
            "attribute chunk exceeded capacity: {max_chunk}"
        );
        assert_eq!(total, b"<r a=\"".len() + 6 * 512 * 1024 + b"\"></r>".len());

        // Callback error propagates during attribute streaming
        let err = mdoc.stream_c14n_chunks(&default_opts(), |_| -> Result<(), &'static str> {
            Err("attr_abort")
        });
        assert_eq!(err.unwrap_err(), C14nStreamError::Callback("attr_abort"));

        // 2) Compact path with 1 large clean attribute (streams directly without buffering)
        let clean_val = "x".repeat(600 * 1024);
        let xml = format!(r#"<r a="{clean_val}"/>"#);
        let cdoc = crate::parse(&xml).unwrap();
        assert!(matches!(cdoc.storage, DocStorage::Compact(_)));
        let mut c_chunks = 0usize;
        let mut c_out = Vec::new();
        cdoc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            c_chunks += 1;
            c_out.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert!(
            c_chunks >= 2,
            "expected direct streaming for large clean attr"
        );
        assert_eq!(c_out, format!(r#"<r a="{clean_val}"></r>"#).as_bytes());
    }

    #[test]
    fn streaming_bounds_large_and_many_pis_with_cr_escaping_and_error_propagation() {
        // 1) Large PI with CRs in mutable doc
        let pi_data = "a\r".repeat(200 * 1024); // 200 KiB * 6 bytes ("a&#xD;") = 1.2 MiB
        let mut doc = Document::new();
        let root_id = doc.root();
        let top_pi = doc.create_processing_instruction("top", Some(Cow::Owned(pi_data)));
        let r = doc.create_element(QName::local("r"));
        let child_pi = doc.create_processing_instruction("inner", Some(Cow::Borrowed("x\ry")));
        doc.append_child(root_id, top_pi);
        doc.append_child(root_id, r);
        doc.append_child(r, child_pi);

        let mut chunks = 0usize;
        let mut max_chunk = 0usize;
        let mut out = Vec::new();
        doc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            chunks += 1;
            max_chunk = max_chunk.max(chunk.len());
            out.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert!(
            chunks >= 4,
            "expected streamed chunks for large PI, got {chunks}"
        );
        assert!(max_chunk <= CHUNK_CAPACITY);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("<?top a&#xD;a&#xD;"));
        assert!(s.ends_with("?>\n<r><?inner x&#xD;y?></r>"));

        // Callback error propagates during PI emission
        let err = doc.stream_c14n_chunks(&default_opts(), |_| -> Result<(), &'static str> {
            Err("pi_abort")
        });
        assert_eq!(err.unwrap_err(), C14nStreamError::Callback("pi_abort"));

        // 2) Many small top-level PIs before document element stay bounded
        let mut many_xml = String::new();
        for _ in 0..40_000 {
            many_xml.push_str("<?p x?>");
        }
        many_xml.push_str("<r/>");
        let cdoc = crate::parse(&many_xml).unwrap();
        assert!(matches!(cdoc.storage, DocStorage::Compact(_)));
        let mut many_chunks = 0usize;
        let mut many_max = 0usize;
        cdoc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            many_chunks += 1;
            many_max = many_max.max(chunk.len());
            Ok(())
        })
        .unwrap();
        assert!(
            many_chunks >= 2,
            "many top-level PIs should flush incrementally"
        );
        assert!(many_max <= CHUNK_CAPACITY);
    }

    // -------------------------------------------------------------------------
    // Issue 7: Match root IDs independently of duplicate-ID tracking
    // -------------------------------------------------------------------------

    #[test]
    fn root_id_matched_works_with_empty_id_attrs_on_compact_and_mutable() {
        // 1-attr compact element
        let compact_one = crate::parse(r#"<r xml:id="target"><c xml:id="target"/></r>"#).unwrap();
        assert!(matches!(compact_one.storage, DocStorage::Compact(_)));
        let mut opts = default_opts();
        opts.expected_root_id = Some("target");
        opts.id_attrs = &[];

        let (_, res) = c14n_string(&compact_one, &opts);
        assert!(
            res.root_id_matched,
            "xml:id should match root even when id_attrs is empty"
        );
        assert_eq!(
            res.duplicate_id, None,
            "duplicate-ID detection must remain disabled when id_attrs is empty"
        );
        assert!(res.root_has_xml_attrs);

        // >= 2 attrs compact element
        let compact_two =
            crate::parse(r#"<r a="1" xml:id="target"><c xml:id="target"/></r>"#).unwrap();
        assert!(matches!(compact_two.storage, DocStorage::Compact(_)));
        let (_, res2) = c14n_string(&compact_two, &opts);
        assert!(res2.root_id_matched);
        assert_eq!(res2.duplicate_id, None);

        // Non-matching root ID returns false
        opts.expected_root_id = Some("other");
        let (_, res_miss) = c14n_string(&compact_one, &opts);
        assert!(!res_miss.root_id_matched);

        // Mutable document with empty id_attrs
        let mut mutable = Document::new();
        let root_id = mutable.root();
        let r = mutable.create_element(QName::local("r"));
        let c = mutable.create_element(QName::local("c"));
        mutable.append_child(root_id, r);
        mutable.append_child(r, c);
        if let Some(elem) = mutable.element_mut(r) {
            elem.attributes.push(Attribute {
                name: QName::full("xml", XML_NS, "id"),
                value: "target".into(),
            });
        }
        if let Some(elem) = mutable.element_mut(c) {
            elem.attributes.push(Attribute {
                name: QName::full("xml", XML_NS, "id"),
                value: "target".into(),
            });
        }
        opts.expected_root_id = Some("target");
        let (_, mres) = c14n_string(&mutable, &opts);
        assert!(mres.root_id_matched);
        assert_eq!(mres.duplicate_id, None);
        assert!(mres.root_has_xml_attrs);

        // Enabling duplicate-ID checking still detects duplicates AND matches root ID
        opts.id_attrs = &["ID"];
        let (_, mres_dup) = c14n_string(&mutable, &opts);
        assert!(mres_dup.root_id_matched);
        assert_eq!(mres_dup.duplicate_id.as_deref(), Some("target"));
    }

    // -------------------------------------------------------------------------
    // Review round 3 regressions (6 new issues)
    // -------------------------------------------------------------------------

    #[test]
    fn compact_root_unbound_and_conflicting_qnames_are_reconciled() {
        // Unbound prefix on compact root element
        let doc = Document::create_compact_root_element("r", Some("urn:p"), Some("p"), &[]);
        assert!(matches!(doc.storage, DocStorage::Compact(_)));

        let (inc, _) = c14n_string(&doc, &default_opts());
        assert_eq!(inc, r#"<p:r xmlns:p="urn:p"></p:r>"#);

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, r#"<p:r xmlns:p="urn:p"></p:r>"#);

        // Conflicting declaration on compact root element must reconcile both start & close tags
        let conflict =
            Document::create_compact_root_element("r", Some("urn:a"), Some("p"), &[("p", "urn:b")]);
        assert!(matches!(conflict.storage, DocStorage::Compact(_)));
        let (c_inc, _) = c14n_string(&conflict, &default_opts());
        assert_eq!(
            c_inc,
            r#"<ns0:r xmlns:ns0="urn:a" xmlns:p="urn:b"></ns0:r>"#
        );
        let (c_exc, _) = c14n_string(&conflict, &exc_opts);
        assert_eq!(c_exc, r#"<ns0:r xmlns:ns0="urn:a"></ns0:r>"#);

        // Compact subtree imported without inherited namespaces retains namespaced attributes
        // and unprefixed element namespaces without losing their bindings.
        let src =
            crate::parse(r#"<s xmlns="urn:src" xmlns:p="urn:p"><item p:a="1"/></s>"#).unwrap();
        let src_item = src.first_child(src.document_element().unwrap()).unwrap();
        let mut dst = crate::parse(r#"<root xmlns="urn:dst"/>"#).unwrap();
        let dst_root = dst.document_element().unwrap();
        dst.import_subtree_with_ns(&src, src_item, false, Some(dst_root))
            .unwrap();
        assert!(matches!(dst.storage, DocStorage::Compact(_)));

        let (imp_inc, _) = c14n_string(&dst, &default_opts());
        assert_eq!(
            imp_inc,
            r#"<root xmlns="urn:dst"><item xmlns="urn:src" xmlns:p="urn:p" p:a="1"></item></root>"#
        );
        let (imp_exc, _) = c14n_string(&dst, &exc_opts);
        assert_eq!(
            imp_exc,
            r#"<root xmlns="urn:dst"><item xmlns="urn:src" xmlns:p="urn:p" p:a="1"></item></root>"#
        );
        // Standalone `clone_subtree_as_document(..., false)` invalidates compact_serializable
        // so standalone serialization also repairs unbound element and attribute bindings.
        let (cloned, cloned_root) = src.clone_subtree_as_document(src_item, false).unwrap();
        assert!(matches!(cloned.storage, DocStorage::Compact(_)));
        let mut standalone = Vec::new();
        cloned.write_node_standalone_bytes(
            cloned_root,
            &crate::XmlWriteOptions::default(),
            false,
            &mut standalone,
        );
        assert_eq!(
            String::from_utf8(standalone).unwrap(),
            r#"<item xmlns="urn:src" xmlns:p="urn:p" p:a="1"/>"#
        );

        // Importing into a compact root created with `create_compact_root_element` stays compact
        // and streams repaired declarations in C14N.
        let mut dst2 = Document::create_compact_root_element("wrap", None, None, &[]);
        let dst2_root = dst2.document_element().unwrap();
        dst2.import_subtree_with_ns(&src, src_item, false, Some(dst2_root))
            .unwrap();
        assert!(matches!(dst2.storage, DocStorage::Compact(_)));
        let (cl_inc, _) = c14n_string(&dst2, &default_opts());
        assert_eq!(
            cl_inc,
            r#"<wrap><item xmlns="urn:src" xmlns:p="urn:p" p:a="1"></item></wrap>"#
        );
    }

    #[test]
    fn mutable_ordinary_xmlns_attribute_is_repaired_and_sorted_by_effective_name() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(elem) = doc.element_mut(r) {
            // `xmlns0` < `xmlns_` ('0'=0x30 < '_'=0x5F) < `xmlnsa` ('a'=0x61)
            elem.attributes.push(Attribute {
                name: QName::local("xmlnsa"),
                value: "after".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("xmlns"),
                value: "urn:other".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("xmlns0"),
                value: "before".into(),
            });
        }

        let (out, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            out,
            r#"<r xmlns0="before" xmlns_="urn:other" xmlnsa="after"></r>"#
        );
        // Re-parsing keeps `<r>` in no namespace and preserves the repaired ordinary attribute.
        let reparsed = crate::parse(&out).unwrap();
        let r_elem = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(r_elem),
            Some((None, None, "r"))
        );

        // Collision with an existing `xmlns_` attribute is disambiguated so XML remains well-formed.
        let mut coll_doc = Document::new();
        let croot = coll_doc.root();
        let cr = coll_doc.create_element(QName::local("r"));
        coll_doc.append_child(croot, cr);
        if let Some(elem) = coll_doc.element_mut(cr) {
            elem.attributes.push(Attribute {
                name: QName::local("xmlns_"),
                value: "existing".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("xmlns"),
                value: "repaired".into(),
            });
        }
        let (coll_out, _) = c14n_string(&coll_doc, &default_opts());
        assert_eq!(coll_out, r#"<r xmlns_="existing" xmlns__1="repaired"></r>"#);
        assert!(crate::parse(&coll_out).is_ok());
    }

    #[test]
    fn relative_namespace_uris_return_error_in_inclusive_and_exclusive_c14n() {
        for xml in [
            r#"<r xmlns="relative"/>"#,
            r#"<r xmlns="./foo"/>"#,
            r#"<r xmlns="../bar"/>"#,
            r#"<r xmlns="/abs/path"/>"#,
            r#"<r xmlns="//example.org/netpath"/>"#,
            r#"<r xmlns:p="relative"/>"#,
            r#"<r xmlns:p="foo/bar:baz"/>"#,
            r#"<r xmlns:p="1scheme:foo"/>"#,
        ] {
            let doc = crate::parse(xml).unwrap();
            let inc_err = doc
                .stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> { Ok(()) })
                .unwrap_err();
            assert!(
                matches!(inc_err, C14nStreamError::RelativeNamespaceUri(_)),
                "expected RelativeNamespaceUri for {xml} (inclusive), got {inc_err:?}"
            );

            let mut exc_opts = default_opts();
            exc_opts.exclusive = true;
            let exc_err = doc
                .stream_c14n_chunks(&exc_opts, |_| -> Result<(), ()> { Ok(()) })
                .unwrap_err();
            assert!(
                matches!(exc_err, C14nStreamError::RelativeNamespaceUri(_)),
                "expected RelativeNamespaceUri for {xml} (exclusive), got {exc_err:?}"
            );
        }

        // Mutable QName with relative namespace URI (element and attribute) must also fail.
        let mut mdoc = Document::new();
        let root_id = mdoc.root();
        let r = mdoc.create_element(QName::full("p", "relative", "r"));
        mdoc.append_child(root_id, r);
        let err = mdoc
            .stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> { Ok(()) })
            .unwrap_err();
        assert_eq!(
            err,
            C14nStreamError::RelativeNamespaceUri("relative".to_string())
        );

        let mut adoc = Document::new();
        let aroot = adoc.root();
        let ar = adoc.create_element(QName::local("r"));
        adoc.append_child(aroot, ar);
        if let Some(elem) = adoc.element_mut(ar) {
            elem.attributes.push(Attribute {
                name: QName::with_namespace("./rel-attr", "a"),
                value: "1".into(),
            });
        }
        let aerr = adoc
            .stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> { Ok(()) })
            .unwrap_err();
        assert_eq!(
            aerr,
            C14nStreamError::RelativeNamespaceUri("./rel-attr".to_string())
        );

        // Empty default-namespace undeclaration (`xmlns=""`) and valid RFC 3986 schemes succeed.
        let valid = crate::parse(
            r#"<r xmlns="http://example.org" xmlns:u="urn:foo" xmlns:s="a+b-c.1:x"><c xmlns=""/></r>"#,
        )
        .unwrap();
        let (out, _) = c14n_string(&valid, &default_opts());
        assert_eq!(
            out,
            r#"<r xmlns="http://example.org" xmlns:s="a+b-c.1:x" xmlns:u="urn:foo"><c xmlns=""></c></r>"#
        );
    }

    #[test]
    fn relative_namespace_in_excluded_subtree_is_rejected() {
        let compact =
            crate::parse(r#"<r><excluded><child xmlns:p="relative"/></excluded><keep/></r>"#)
                .unwrap();
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        for doc in [&compact, &mutable] {
            let root = doc.document_element().unwrap();
            let excluded = doc.first_child(root).unwrap();
            for skip in [doc.root(), root, excluded] {
                for exclusive in [false, true] {
                    let mut opts = default_opts();
                    opts.exclusive = exclusive;
                    opts.skip_node = Some(skip);
                    let result = doc.stream_c14n_chunks(&opts, |_| Ok::<_, ()>(()));
                    assert!(
                        matches!(result, Err(C14nStreamError::RelativeNamespaceUri(uri)) if uri == "relative")
                    );
                }
            }
        }
    }

    #[test]
    fn streaming_splits_large_clean_runs_and_flushes_before_threshold_overflow() {
        // 1) 2 MiB plain clean text run must be split into chunks <= CHUNK_CAPACITY.
        let plain_text = "a".repeat(2 * 1024 * 1024);
        let xml = format!("<r>{plain_text}</r>");
        let doc = crate::parse(&xml).unwrap();
        assert!(matches!(doc.storage, DocStorage::Compact(_)));

        let mut chunks = 0usize;
        let mut max_chunk = 0usize;
        let mut out = Vec::new();
        doc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            assert!(
                !chunk.is_empty() && chunk.len() <= CHUNK_CAPACITY,
                "clean text chunk length {} out of bounds (max {})",
                chunk.len(),
                CHUNK_CAPACITY
            );
            chunks += 1;
            max_chunk = max_chunk.max(chunk.len());
            out.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert!(
            chunks >= 8,
            "expected >= 8 chunks for 2 MiB text, got {chunks}"
        );
        assert!(max_chunk <= CHUNK_CAPACITY);
        assert_eq!(out, format!("<r>{plain_text}</r>").as_bytes());

        // 2) Two adjacent 200 KiB clean runs separated by `>` must flush before
        //    appending the second run so chunk size never jumps to ~400 KiB.
        let run = "b".repeat(200 * 1024);
        let two_runs_xml = format!("<r>{run}&gt;{run}</r>");
        let doc2 = crate::parse(&two_runs_xml).unwrap();
        let mut max2 = 0usize;
        let mut out2 = Vec::new();
        doc2.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            assert!(chunk.len() <= CHUNK_CAPACITY);
            max2 = max2.max(chunk.len());
            out2.extend_from_slice(chunk);
            Ok(())
        })
        .unwrap();
        assert!(max2 <= CHUNK_CAPACITY);
        assert_eq!(out2, format!("<r>{run}&gt;{run}</r>").as_bytes());

        // 3) 2 MiB clean attribute value must also be split into chunks <= CHUNK_CAPACITY.
        let attr_val = "v".repeat(2 * 1024 * 1024);
        let attr_xml = format!(r#"<r a="{attr_val}"/>"#);
        let attr_doc = crate::parse(&attr_xml).unwrap();
        let mut attr_chunks = 0usize;
        let mut attr_out = Vec::new();
        attr_doc
            .stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
                assert!(
                    !chunk.is_empty() && chunk.len() <= CHUNK_CAPACITY,
                    "clean attr chunk length {} exceeded {}",
                    chunk.len(),
                    CHUNK_CAPACITY
                );
                attr_chunks += 1;
                attr_out.extend_from_slice(chunk);
                Ok(())
            })
            .unwrap();
        assert!(attr_chunks >= 8);
        assert_eq!(attr_out, format!(r#"<r a="{attr_val}"></r>"#).as_bytes());
    }

    #[test]
    fn compact_rejects_reserved_namespace_bindings() {
        let doc = Document::create_compact_root_element(
            "r",
            None,
            None,
            &[
                ("p", XMLNS_NS),
                ("xmlns", "urn:forbidden"),
                ("xml", "urn:not-xml"),
                ("bad", XML_NS),
            ],
        );
        assert!(matches!(doc.storage, DocStorage::Compact(_)));

        let (inc, res) = c14n_string(&doc, &default_opts());
        assert_eq!(inc, "<r></r>");
        assert!(res.root_ns_decls.is_empty());

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, "<r></r>");
    }

    // -------------------------------------------------------------------------
    // Review round 4 regressions (7 security / DoS / complexity findings)
    // -------------------------------------------------------------------------

    #[test]
    fn programmatic_invalid_ns_prefixes_are_sanitized_consistently() {
        // 1) Invalid declaration prefix with matching element QName cannot inject attributes
        let mut doc = Document::new();
        let root_id = doc.root();
        let bad_pfx = r#"p="urn:safe" injected"#;
        let r = doc.create_element(QName::full(bad_pfx, "urn:good", "r"));
        doc.declare_namespace(r, Some(bad_pfx), "urn:good");
        doc.append_child(root_id, r);

        let (inc, res) = c14n_string(&doc, &default_opts());
        assert_eq!(inc, r#"<_:r xmlns:_="urn:good"></_:r>"#);
        assert_eq!(res.root_ns_decls, vec![("_".into(), "urn:good".into())]);
        let reparsed = crate::parse(&inc).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(rp_root),
            Some((Some("urn:good"), Some("_"), "r"))
        );
        assert!(!reparsed.has_attributes(rp_root));

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, r#"<_:r xmlns:_="urn:good"></_:r>"#);

        // 2) Multiple colliding invalid declaration prefixes disambiguate cleanly
        let mut multi = Document::new();
        let mroot = multi.root();
        let mr = multi.create_element(QName::local("r"));
        multi.declare_namespace(mr, Some("bad 1"), "urn:one");
        multi.declare_namespace(mr, Some("bad 2"), "urn:two");
        multi.append_child(mroot, mr);
        let (minc, _) = c14n_string(&multi, &default_opts());
        assert_eq!(minc, r#"<r xmlns:_="urn:one" xmlns:__1="urn:two"></r>"#);
        assert!(crate::parse(&minc).is_ok());

        // 3) Invalid prefix via `create_compact_root_element` also routes through sanitization
        let compact_bad =
            Document::create_compact_root_element("r", None, None, &[(bad_pfx, "urn:good")]);
        assert!(matches!(compact_bad.storage, DocStorage::Compact(_)));
        let (cinc, _) = c14n_string(&compact_bad, &default_opts());
        assert_eq!(cinc, r#"<r xmlns:_="urn:good"></r>"#);
        assert!(crate::parse(&cinc).is_ok());
    }

    #[test]
    fn deeply_nested_compact_and_mutable_doms_do_not_overflow_stack() {
        // 1) 8,000-level deep mutable DOM
        let depth = 8_000usize;
        let mut mdoc = Document::new();
        let mut parent = mdoc.root();
        for _ in 0..depth {
            let el = mdoc.create_element(QName::local("a"));
            mdoc.append_child(parent, el);
            parent = el;
        }
        let mut total = 0usize;
        mdoc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            assert!(chunk.len() <= CHUNK_CAPACITY);
            total += chunk.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(total, depth * (b"<a>".len() + b"</a>".len()));

        // 2) 4,000-level deep CompactTree built via repeated `import_subtree_prepend`
        let mut cdoc = crate::parse("<a/>").unwrap();
        let mut inner = cdoc.document_element().unwrap();
        let unit = crate::parse("<a/>").unwrap();
        let unit_root = unit.document_element().unwrap();
        let cdepth = 4_000usize;
        for _ in 1..cdepth {
            inner = cdoc
                .import_subtree_prepend(&unit, unit_root, inner)
                .unwrap();
        }
        assert!(matches!(cdoc.storage, DocStorage::Compact(_)));
        let mut ctotal = 0usize;
        cdoc.stream_c14n_chunks(&default_opts(), |chunk| -> Result<(), ()> {
            assert!(chunk.len() <= CHUNK_CAPACITY);
            ctotal += chunk.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(ctotal, cdepth * (b"<a>".len() + b"</a>".len()));
    }

    #[test]
    fn programmatic_invalid_element_and_attribute_qnames_are_sanitized_and_deduped() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("bad> <evil"));
        doc.append_child(root_id, r);
        if let Some(elem) = doc.element_mut(r) {
            elem.attributes.push(Attribute {
                name: QName::local(r#"a="x" injected"#),
                value: "v1".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("bad\tattr"),
                value: "v2".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("z"),
                value: "vz".into(),
            });
            elem.attributes.push(Attribute {
                name: QName::local("a"),
                value: "va".into(),
            });
            // Invalid local name with valid namespace must sanitize local name, keep namespace
            elem.attributes.push(Attribute {
                name: QName::full("p", "urn:ns", "x=\"y\" smuggle"),
                value: "vp".into(),
            });
            // Colon in unprefixed local name cannot masquerade as xmlns declaration
            elem.attributes.push(Attribute {
                name: QName::local("xmlns:evil"),
                value: "urn:evil".into(),
            });
        }

        let (out, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            out,
            r#"<_ xmlns:p="urn:ns" _="v1" __1="v2" __2="urn:evil" a="va" z="vz" p:_="vp"></_>"#
        );
        // Must re-parse cleanly as a single element with no injected attributes or elements.
        let reparsed = crate::parse(&out).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(rp_root),
            Some((None, None, "_"))
        );
        assert!(reparsed.first_child(rp_root).is_none());
        let mut count = 0usize;
        reparsed.for_each_attribute_full(rp_root, |_, _, _, _| count += 1);
        assert_eq!(count, 6);
    }

    #[test]
    fn programmatic_comments_are_sanitized_against_markup_injection() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let top = doc.create_comment("top --> <evil/> <!--end-");
        let r = doc.create_element(QName::local("r"));
        let inner = doc.create_comment("safe --> <injected/> <!--trailing\r--");
        doc.append_child(root_id, top);
        doc.append_child(root_id, r);
        doc.append_child(r, inner);

        let mut opts = default_opts();
        opts.with_comments = true;
        let (out, _) = c14n_string(&doc, &opts);
        assert_eq!(
            out,
            "<!--top - -> <evil/> <!- -end- -->\n<r><!--safe - -> <injected/> <!- -trailing&#xD;- - --></r>"
        );
        // Must re-parse with zero injected `<evil/>` or `<injected/>` elements!
        let reparsed = crate::parse(&out).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(rp_root),
            Some((None, None, "r"))
        );
        let mut child_elems = 0usize;
        let mut c = reparsed.first_child(rp_root);
        while let Some(cid) = c {
            if reparsed.node_kind_tag_of(cid) == Some(NodeKindTag::Element) {
                child_elems += 1;
            }
            c = reparsed.next_sibling(cid);
        }
        assert_eq!(child_elems, 0);
    }

    #[test]
    fn programmatic_pis_are_sanitized_against_markup_injection() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let top_xml =
            doc.create_processing_instruction("xml", Some(Cow::Borrowed("version=\"1.0\"")));
        let top_bad = doc.create_processing_instruction(
            "bad?><evil/><?x",
            Some(Cow::Borrowed("a?><injected/><?tail\rb")),
        );
        let r = doc.create_element(QName::local("r"));
        let child_pi =
            doc.create_processing_instruction("pi", Some(Cow::Borrowed("x?><smuggled/>??>\ry")));
        doc.append_child(root_id, top_xml);
        doc.append_child(root_id, top_bad);
        doc.append_child(root_id, r);
        doc.append_child(r, child_pi);

        let (out, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            out,
            "<?_xml version=\"1.0\"?>\n<?_ a? ><injected/><?tail&#xD;b?>\n<r><?pi x? ><smuggled/>?? >&#xD;y?></r>"
        );
        // Must re-parse cleanly with no injected elements!
        let reparsed = crate::parse(&out).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed.element_qname_parts(rp_root),
            Some((None, None, "r"))
        );
        assert_eq!(
            reparsed.node_kind_tag_of(reparsed.first_child(rp_root).unwrap()),
            Some(NodeKindTag::ProcessingInstruction)
        );
    }

    #[test]
    fn xml_forbidden_chars_are_sanitized_in_text_attrs_ns_uris_comments_and_pis() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::full("p", "urn:ns\0\u{FFFE}x", "r"));
        doc.declare_namespace(r, Some("p"), "urn:ns\0\u{FFFE}x");
        if let Some(elem) = doc.element_mut(r) {
            elem.attributes.push(Attribute {
                name: QName::local("a"),
                value: "v\0\x01\x0B\x0C\u{FFFE}\u{FFFF}ok".into(),
            });
        }
        let t = doc.create_text("t\0\x08\x1F\u{FFFE}\u{FFFF}\t\n\rok");
        let c = doc.create_comment("c\0\u{FFFE}ok");
        let pi = doc.create_processing_instruction("p", Some(Cow::Borrowed("d\0\u{FFFF}ok")));
        doc.append_child(root_id, r);
        doc.append_child(r, t);
        doc.append_child(r, c);
        doc.append_child(r, pi);

        let mut opts = default_opts();
        opts.with_comments = true;
        let (out, _) = c14n_string(&doc, &opts);
        assert_eq!(
            out,
            concat!(
                "<p:r xmlns:p=\"urn:ns\u{FFFD}\u{FFFD}x\" ",
                "a=\"v\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}ok\">",
                "t\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\t\n&#xD;ok",
                "<!--c\u{FFFD}\u{FFFD}ok-->",
                "<?p d\u{FFFD}\u{FFFD}ok?>",
                "</p:r>",
            )
        );
        // Every emitted character must be a valid XML 1.0 char and re-parse cleanly.
        assert!(out.chars().all(crate::writer::is_xml_char));
        assert!(crate::parse(&out).is_ok());

        // `create_compact_root_element` with NUL in namespace URI also sanitizes.
        let cdoc = Document::create_compact_root_element(
            "r",
            Some("urn:a\0b"),
            Some("p"),
            &[("p", "urn:a\0b")],
        );
        let (cout, _) = c14n_string(&cdoc, &default_opts());
        assert_eq!(cout, "<p:r xmlns:p=\"urn:a\u{FFFD}b\"></p:r>");
        assert!(crate::parse(&cout).is_ok());
    }

    #[test]
    fn many_distinct_sibling_prefixes_above_64_stay_linear_and_exact() {
        // 2,000 flat sibling elements each declaring a unique prefix (slot >= 64).
        let n = 2_000usize;
        let mut xml = String::with_capacity(n * 48);
        xml.push_str("<root>");
        for i in 0..n {
            use std::fmt::Write;
            let _ = write!(xml, r#"<p{i}:e xmlns:p{i}="urn:ns:{i}"/>"#);
        }
        xml.push_str("</root>");

        let doc = crate::parse(&xml).unwrap();
        assert!(matches!(doc.storage, DocStorage::Compact(_)));

        let (inc, _) = c14n_string(&doc, &default_opts());
        assert!(inc.starts_with(r#"<root><p0:e xmlns:p0="urn:ns:0"></p0:e>"#));
        assert!(inc.ends_with(r#"<p1999:e xmlns:p1999="urn:ns:1999"></p1999:e></root>"#));

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, inc);
    }

    // -------------------------------------------------------------------------
    // XML 1.0 / Namespaces 1.0 / C14N 1.0 specification regressions
    // -------------------------------------------------------------------------

    #[test]
    fn attr_forbidden_xml_chars_before_entity_ref_are_rejected() {
        // XML 1.0 §2.2 Char production forbids U+0000, U+0001..=U+0008,
        // U+000B, U+000C, U+000E..=U+001F, U+FFFE, and U+FFFF anywhere in an
        // attribute value — including in the prefix before an entity reference
        // that triggers the slow attribute-value parser path.
        for bad in [
            "<r a=\"\0&amp;\"/>",
            "<r a=\"ok\x01&amp;tail\"/>",
            "<r a=\"\x0B&lt;\"/>",
            "<r a=\"\u{FFFE}&amp;\"/>",
            "<r a=\"\u{FFFF}&quot;\"/>",
            "<r a='\x08&amp;'/>",
        ] {
            assert!(
                crate::parse(bad).is_err(),
                "DOM parser must reject forbidden XML char before entity in attribute: {bad:?}"
            );
            let pull_err = crate::PullParser::new(bad).any(|ev| ev.is_err());
            assert!(
                pull_err,
                "PullParser must reject forbidden XML char before entity in attribute: {bad:?}"
            );
        }
    }

    #[test]
    fn attr_value_normalization_and_entity_lt_wfc_for_c14n() {
        // XML 1.0 §3.3.3 & W3C C14N 1.0 §3.4:
        // - Literal #x9, #xA, #xD#xA (single space!), and standalone #xD in
        //   attribute values normalize to #x20 (' ').
        // - Direct character references &#x9;, &#xA;, &#xD; are preserved and
        //   canonicalized as &#x9;, &#xA;, &#xD;.
        let xml = "<r a=\"a\tb\nc\r\nd\re\" b=\"&#x9;&#xA;&#xD;\t\n\r\n\r&amp;\" c='x\ty\r\nz'/>";
        let doc = crate::parse(xml).unwrap();
        let (out, _) = c14n_string(&doc, &default_opts());
        assert_eq!(
            out,
            r#"<r a="a b c d e" b="&#x9;&#xA;&#xD;    &amp;" c="x y z"></r>"#
        );

        // Pull parser must produce the exact same normalized attribute values.
        let pull_doc = crate::pull::document_from_pull(xml, crate::PullParser::new(xml)).unwrap();
        let (pull_out, _) = c14n_string(&pull_doc, &default_opts());
        assert_eq!(pull_out, out);

        // General entity replacement text referenced in an attribute value is
        // recursively normalized per XML 1.0 §3.3.3: literal whitespace and
        // character references expanded inside the entity declaration become
        // spaces when included in an attribute value.
        let ent_xml = "<!DOCTYPE r [<!ENTITY ws \"x\ty\nz\r\nw&#x9;v\">]><r a=\"&ws;\"/>";
        let ent_doc = crate::parse(ent_xml).unwrap();
        let ent_root = ent_doc.document_element().unwrap();
        assert_eq!(ent_doc.get_attribute(ent_root, "a"), Some("x y z w v"));
        assert_eq!(
            ent_doc
                .stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> { Ok(()) })
                .unwrap_err(),
            C14nStreamError::UnsupportedDtd
        );

        // XML 1.0 §3.1 WFC: No `<` in Attribute Values — custom entities whose
        // replacement text contains literal `<` (directly or via char ref in
        // the entity declaration) must be rejected in attributes, whereas
        // `&lt;`, `&#60;`, and `<!ENTITY safe "&lt;">` remain legal.
        for bad in [
            "<!DOCTYPE r [<!ENTITY tag \"<x/>\">]><r a=\"&tag;\"/>",
            "<!DOCTYPE r [<!ENTITY raw_lt \"&#60;\">]><r a=\"&raw_lt;\"/>",
        ] {
            assert!(
                crate::parse(bad).is_err(),
                "DOM parser must reject '<' from general entity in attribute: {bad}"
            );
            assert!(
                crate::PullParser::new(bad).any(|ev| ev.is_err()),
                "PullParser must reject '<' from general entity in attribute: {bad}"
            );
        }

        let ok_lt = "<!DOCTYPE r [<!ENTITY safe \"&lt;\">]><r a=\"&lt;&#60;&safe;\"/>";
        let ok_doc = crate::parse(ok_lt).unwrap();
        let ok_root = ok_doc.document_element().unwrap();
        assert_eq!(ok_doc.get_attribute(ok_root, "a"), Some("<<<"));
        assert_eq!(
            ok_doc
                .stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> { Ok(()) })
                .unwrap_err(),
            C14nStreamError::UnsupportedDtd
        );
    }

    #[test]
    fn line_endings_in_comments_pis_and_cdata_normalize_to_lf() {
        // XML 1.0 §2.11 End-of-Line Handling: all literal `\r\n` pairs and
        // standalone `\r` bytes in the document entity normalize to `\n` before
        // parsing — including inside comments, processing instructions, and
        // CDATA sections. Therefore parsed comments/PIs/CDATA must emit `\n`
        // (never `&#xD;`) under C14N.
        let xml = "<!--top\r\nline\rend-->\r\n<?toppi a\r\nb\rc?>\r\n\
                   <r><!--in\r\nc\rd--><?inpi x\r\ny\rz?><![CDATA[1\r\n2\r3]]></r>\r\n\
                   <!--after\r\ncr\r-->";
        let doc = crate::parse(xml).unwrap();
        assert!(
            matches!(doc.storage, DocStorage::Compact(_)),
            "normalized PI data should stay in compact storage instead of overflowing"
        );

        let mut opts = default_opts();
        opts.with_comments = true;
        let (out, _) = c14n_string(&doc, &opts);
        assert_eq!(
            out,
            "<!--top\nline\nend-->\n<?toppi a\nb\nc?>\n\
             <r><!--in\nc\nd--><?inpi x\ny\nz?>1\n2\n3</r>\n\
             <!--after\ncr\n-->"
        );

        // Pull parser must agree byte-for-byte.
        let pull_doc = crate::pull::document_from_pull(xml, crate::PullParser::new(xml)).unwrap();
        let (pull_out, _) = c14n_string(&pull_doc, &opts);
        assert_eq!(pull_out, out);
    }

    #[test]
    fn xml_declaration_rejects_character_and_entity_references() {
        // XML 1.0 §2.8 productions [24] VersionInfo, [80] EncodingDecl, and
        // [32] SDDecl are literal strings, not attribute values — character
        // and entity references are forbidden inside XML declaration values.
        for bad in [
            "<?xml version=\"&#49;.0\"?><r/>",
            "<?xml version=\"1.0\" encoding=\"UTF&#45;8\"?><r/>",
            "<?xml version=\"1.0\" standalone=\"&#121;es\"?><r/>",
            "<?xml version='&#x31;.0'?><r/>",
        ] {
            assert!(
                crate::parse(bad).is_err(),
                "DOM parser must reject reference in XML declaration: {bad}"
            );
            assert!(
                crate::PullParser::new(bad).any(|ev| ev.is_err()),
                "PullParser must reject reference in XML declaration: {bad}"
            );
        }
    }

    #[test]
    fn empty_prefixed_xmlns_declaration_is_rejected_and_filtered_in_c14n() {
        // XML Namespaces 1.0 §2.1 / §3: a PrefixedAttName (`xmlns:prefix=""`)
        // MUST NOT have an empty value (only default `xmlns=""` may be empty).
        for bad in [
            r#"<r xmlns:p=""/>"#,
            r#"<r xmlns:p="urn:a"><c xmlns:p=""/></r>"#,
            r#"<r xmlns:p="urn:a"><p:c xmlns:p=""/></r>"#,
        ] {
            let err = crate::parse(bad).expect_err(&format!(
                "DOM parser must reject empty prefixed xmlns declaration: {bad}"
            ));
            assert!(
                matches!(err, crate::XmlError::Namespace(_)),
                "expected Namespace error for {bad}, got {err:?}"
            );
            let pull_err = crate::PullParser::new(bad).find_map(Result::err);
            assert!(
                matches!(pull_err, Some(crate::XmlError::Namespace(_))),
                "PullParser must reject {bad} with Namespace error, got {pull_err:?}"
            );
        }

        // Programmatic mutable DOM carrying an illegal `xmlns:p=""` declaration:
        // C14N must ignore it so it neither pollutes `root_ns_decls` nor
        // unbinds `p` from `inscope` (which cannot be represented in XML 1.0).
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.declare_namespace(r, Some("p"), "urn:a");
        doc.declare_namespace(r, Some("bad"), "");
        let c = doc.create_element(QName::local("c"));
        doc.declare_namespace(c, Some("p"), "");
        // `<d>` carries a prefixless attribute in `urn:a`; since `p` is still
        // bound to `urn:a` in XML 1.0, C14N should reuse `p` rather than
        // thinking `p` was unbound and allocating `ns0`.
        let d = doc.create_element(QName::local("d"));
        if let Some(el) = doc.element_mut(d) {
            el.attributes.push(Attribute {
                name: QName::with_namespace("urn:a", "k"),
                value: "1".into(),
            });
        }
        doc.append_child(root_id, r);
        doc.append_child(r, c);
        doc.append_child(c, d);

        let (inc, res) = c14n_string(&doc, &default_opts());
        assert_eq!(res.root_ns_decls, vec![("p".into(), "urn:a".into())]);
        assert_eq!(inc, r#"<r xmlns:p="urn:a"><c><d p:k="1"></d></c></r>"#);
        assert!(crate::parse(&inc).is_ok());

        // Default namespace undeclaration (`xmlns=""`) must continue to work.
        let def_doc = crate::parse(r#"<r xmlns="urn:a"><c xmlns=""/></r>"#).unwrap();
        let (def_out, _) = c14n_string(&def_doc, &default_opts());
        assert_eq!(def_out, r#"<r xmlns="urn:a"><c xmlns=""></c></r>"#);
    }

    #[test]
    fn compact_c14n_reconciles_anomalous_qnames_xmlns_elements_and_colon_pis() {
        // Leniently parsed documents carrying reserved `xmlns:` element names,
        // multi-colon or leading/trailing-colon QNames, or colon-bearing PI
        // targets (ADR 0015 / ADR 0017) must not bypass namespace/name
        // reconciliation in the compact C14N fast path: compact and mutable
        // C14N must agree byte-for-byte and converge in a single pass.
        for (input, expected) in [
            (
                r#"<r xmlns="urn:x"><xmlns:c/></r>"#,
                r#"<r xmlns="urn:x"><c xmlns=""></c></r>"#,
            ),
            ("<xmlns:xmlns:C/>", "<_></_>"),
            (
                r#"<r xmlns:a="urn:a"><a:b:c/></r>"#,
                r#"<r xmlns:a="urn:a"><a:_></a:_></r>"#,
            ),
            (
                r#"<r xmlns:a="urn:a" a:b:c="1"/>"#,
                r#"<r xmlns:a="urn:a" a:_="1"></r>"#,
            ),
            ("<r><:foo/><foo:/></r>", "<r><_></_><_></_></r>"),
            ("<?a:b data?><r><?x:y z?></r>", "<?_ data?>\n<r><?_ z?></r>"),
        ] {
            let doc = crate::parse(input).unwrap();
            let (compact_out, _) = c14n_string(&doc, &default_opts());
            assert_eq!(compact_out, expected, "compact C14N mismatch for {input:?}");

            // Promoting to mutable storage must produce identical C14N output.
            let mut mutable = doc.clone();
            let _ = mutable.element_mut(mutable.document_element().unwrap());
            assert!(matches!(mutable.storage, DocStorage::Mutable(_)));
            let (mutable_out, _) = c14n_string(&mutable, &default_opts());
            assert_eq!(
                compact_out, mutable_out,
                "compact vs mutable C14N divergence for {input:?}"
            );

            // Re-parsing and canonicalizing again must be a one-pass fixpoint.
            let reparsed = crate::parse(&compact_out).unwrap();
            let (second_out, _) = c14n_string(&reparsed, &default_opts());
            assert_eq!(
                compact_out, second_out,
                "C14N output is not a one-pass fixpoint for {input:?}"
            );
        }
    }

    #[test]
    fn skip_node_handles_document_root_and_skipped_document_element_misc_newlines() {
        let xml = "<!--before--><?p1 x?><r><c/></r><!--after--><?p2 y?>";
        let compact = crate::parse(xml).unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        assert!(matches!(mutable.storage, DocStorage::Mutable(_)));

        for doc in [&compact, &mutable] {
            // 1) Skipping `doc.root()` excludes the entire document tree.
            let mut root_skip_opts = default_opts();
            root_skip_opts.with_comments = true;
            root_skip_opts.skip_node = Some(doc.root());
            let (empty, _) = c14n_string(doc, &root_skip_opts);
            assert_eq!(empty, "", "skip_node = doc.root() must emit empty output");

            // 2) Skipping `doc.document_element()` still preserves document-order
            //    newline rules for top-level comments/PIs (W3C C14N 1.0 §2.3):
            //    nodes before the document element get a trailing `\n`; nodes
            //    after the document element get a leading `\n`.
            let mut elem_skip_opts = default_opts();
            elem_skip_opts.with_comments = true;
            elem_skip_opts.skip_node = doc.document_element();
            let (out, _) = c14n_string(doc, &elem_skip_opts);
            assert_eq!(out, "<!--before-->\n<?p1 x?>\n\n<!--after-->\n<?p2 y?>");
        }

        // Trailing-only misc after skipped document element gets leading `\n` only.
        let trailing = crate::parse("<r/><!--after-->").unwrap();
        let mut opts = default_opts();
        opts.with_comments = true;
        opts.skip_node = trailing.document_element();
        let (out, _) = c14n_string(&trailing, &opts);
        assert_eq!(out, "\n<!--after-->");
    }

    #[test]
    fn root_ns_decls_and_post_disambiguation_id_tracking_are_accurate() {
        // 1) Redundant `xmlns:xml="http://www.w3.org/XML/1998/namespace"` on
        //    root is implicit and never rendered in C14N, so it must not
        //    appear in `root_ns_decls` (compact or mutable).
        let xml = r#"<r xmlns:xml="http://www.w3.org/XML/1998/namespace" xmlns:a="urn:a"/>"#;
        let compact = crate::parse(xml).unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let (cout, cres) = c14n_string(&compact, &default_opts());
        assert_eq!(cout, r#"<r xmlns:a="urn:a"></r>"#);
        assert_eq!(cres.root_ns_decls, vec![("a".into(), "urn:a".into())]);

        let mut mutable_xml = compact.clone();
        let _ = mutable_xml.element_mut(mutable_xml.document_element().unwrap());
        let (mout, mres) = c14n_string(&mutable_xml, &default_opts());
        assert_eq!(mout, cout);
        assert_eq!(mres.root_ns_decls, vec![("a".into(), "urn:a".into())]);

        // 2) Programmatic root with duplicate `xmlns:p` declarations and a
        //    stale default `xmlns="urn:stale"` overridden by a no-namespace
        //    root QName must report only effective root bindings (no duplicates
        //    and no stale default namespace).
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations
                .push(("p".into(), "urn:one".into()));
            el.namespace_declarations
                .push(("p".into(), "urn:two".into()));
            el.namespace_declarations
                .push(("".into(), "urn:stale".into()));
            // Duplicate programmatic `ID` attributes: the second is renamed to
            // `ID_1` by disambiguation and must not trigger a false duplicate ID.
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "id-1".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "id-1".into(),
            });
        }
        let mut opts = default_opts();
        opts.id_attrs = &["ID"];
        opts.expected_root_id = Some("id-1");
        let (out, res) = c14n_string(&doc, &opts);
        assert_eq!(out, r#"<r xmlns:p="urn:two" ID="id-1" ID_1="id-1"></r>"#);
        assert_eq!(res.root_ns_decls, vec![("p".into(), "urn:two".into())]);
        assert!(res.root_id_matched);
        assert_eq!(res.duplicate_id, None);
    }

    #[test]
    fn normalized_namespace_uris_disambiguate_and_sort_consistently() {
        // Attributes whose raw namespace URIs differ only in XML-forbidden
        // characters (`urn:x\0` vs `urn:x\u{FFFE}`) or match an already-valid
        // U+FFFD URI (`urn:x\u{FFFD}`) sanitize to the same emitted URI
        // `urn:x\u{FFFD}`. Normalization must happen before binding,
        // disambiguation, and sorting so:
        // 1) duplicate expanded attribute names are disambiguated,
        // 2) sorting uses the emitted URI (`urn:xa` < `urn:x\u{FFFD}`, even
        //    though raw `urn:x\0` < `urn:xa`),
        // 3) redundant child declarations for the same normalized URI are not
        //    re-emitted, and
        // 4) output parses cleanly and is a one-pass C14N fixpoint.
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations
                .push(("p".into(), "urn:x\0".into()));
            el.namespace_declarations
                .push(("q".into(), "urn:x\u{FFFE}".into()));
            el.namespace_declarations
                .push(("u".into(), "urn:x\u{FFFD}".into()));
            el.namespace_declarations
                .push(("s".into(), "urn:xa".into()));
            el.attributes.push(Attribute {
                name: QName::full("p", "urn:x\0", "a"),
                value: "1".into(),
            });
            el.attributes.push(Attribute {
                name: QName::full("q", "urn:x\u{FFFE}", "a"),
                value: "2".into(),
            });
            el.attributes.push(Attribute {
                name: QName::full("u", "urn:x\u{FFFD}", "a"),
                value: "3".into(),
            });
            el.attributes.push(Attribute {
                name: QName::full("s", "urn:xa", "a"),
                value: "4".into(),
            });
        }
        // Child redeclaring `p` with `urn:x\u{FFFE}` matches parent's normalized
        // `urn:x\u{FFFD}` and must not emit a redundant `xmlns:p`.
        let c = doc.create_element(QName::full("p", "urn:x\u{FFFE}", "c"));
        doc.declare_namespace(c, Some("p"), "urn:x\u{FFFE}");
        doc.append_child(r, c);

        let (out, res) = c14n_string(&doc, &default_opts());
        assert_eq!(
            out,
            concat!(
                "<r xmlns:p=\"urn:x\u{FFFD}\" xmlns:q=\"urn:x\u{FFFD}\" ",
                "xmlns:s=\"urn:xa\" xmlns:u=\"urn:x\u{FFFD}\" ",
                "s:a=\"4\" p:a=\"1\" q:a_1=\"2\" u:a_2=\"3\">",
                "<p:c></p:c></r>"
            )
        );
        assert_eq!(
            res.root_ns_decls,
            vec![
                ("p".into(), "urn:x\u{FFFD}".into()),
                ("q".into(), "urn:x\u{FFFD}".into()),
                ("u".into(), "urn:x\u{FFFD}".into()),
                ("s".into(), "urn:xa".into()),
            ]
        );
        let reparsed = crate::parse(&out).unwrap();
        let (second, _) = c14n_string(&reparsed, &default_opts());
        assert_eq!(out, second, "canonical output must be a one-pass fixpoint");
    }

    #[test]
    fn many_root_ns_decls_compact_and_mutable_stay_linear() {
        use std::fmt::Write;

        // 1) Compact path: 10,000 distinct root declarations + redundant `xml`
        //    (reusing 64 namespace URIs so the tree stays within CompactTree's
        //    12-bit namespace-table cap and actually exercises `visit_compact_root`).
        let n_compact = 10_000usize;
        let mut xml = String::with_capacity(n_compact * 36);
        xml.push_str(r#"<r xmlns:xml="http://www.w3.org/XML/1998/namespace""#);
        for i in 0..n_compact {
            let _ = write!(xml, r#" xmlns:p{i:05}="urn:n{}""#, i % 64);
        }
        xml.push_str("/>");

        let compact = crate::parse(&xml).unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let (cout, cres) = c14n_string(&compact, &default_opts());
        assert_eq!(cres.root_ns_decls.len(), n_compact);
        assert!(cres.root_ns_decls.iter().all(|(p, _)| p != "xml"));
        assert!(cout.starts_with(r#"<r xmlns:p00000="urn:n0""#));
        assert!(cout.ends_with(&format!(
            r#" xmlns:p{:05}="urn:n{}"></r>"#,
            n_compact - 1,
            (n_compact - 1) % 64
        )));

        // 2) Mutable reconciling path: 4,000 root declarations including
        //    duplicate prefix overrides and a stale default namespace cleared
        //    by the unprefixed no-namespace root element.
        let n_mut = 4_000usize;
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations
                .push(("".into(), "urn:stale".into()));
            for i in 0..n_mut {
                el.namespace_declarations
                    .push((format!("p{i:05}").into(), format!("urn:old{i}").into()));
            }
            // Override an early prefix and a late prefix to verify O(1) indexed
            // deduplication updates in place without duplicating entries.
            el.namespace_declarations
                .push(("p00000".into(), "urn:final0".into()));
            el.namespace_declarations
                .push((format!("p{:05}", n_mut - 1).into(), "urn:final_last".into()));
        }
        let (mout, mres) = c14n_string(&doc, &default_opts());
        assert_eq!(mres.root_ns_decls.len(), n_mut);
        assert!(mres.root_ns_decls.iter().all(|(p, _)| !p.is_empty()));
        assert_eq!(
            mres.root_ns_decls[0],
            ("p00000".into(), "urn:final0".into())
        );
        assert_eq!(
            mres.root_ns_decls[n_mut - 1],
            (format!("p{:05}", n_mut - 1), "urn:final_last".into())
        );
        assert!(mout.contains(r#"xmlns:p00000="urn:final0""#));
        assert!(!mout.contains("urn:stale"));
    }

    #[test]
    fn many_colliding_sanitized_attributes_disambiguate_linearly() {
        // 4,000 programmatic attributes whose invalid local names all sanitize
        // to `_` (2,000 unnamespaced + 2,000 across distinct prefixes bound to
        // the same namespace URI) plus a pre-existing valid `_1` attribute.
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.attributes.push(Attribute {
                name: QName::local("__1"),
                value: "keep-valid".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("_1"),
                value: "keep-existing".into(),
            });
            for i in 0..2_000usize {
                el.attributes.push(Attribute {
                    name: QName::local(format!("bad {i}")),
                    value: format!("u{i}").into(),
                });
            }
            el.namespace_declarations
                .push(("a".into(), "urn:shared".into()));
            el.namespace_declarations
                .push(("b".into(), "urn:shared".into()));
            for i in 0..2_000usize {
                let pfx = if i % 2 == 0 { "a" } else { "b" };
                el.attributes.push(Attribute {
                    name: QName::full(pfx, "urn:shared", format!("ns bad {i}")),
                    value: format!("n{i}").into(),
                });
            }
        }

        let (out, _) = c14n_string(&doc, &default_opts());
        assert!(out.contains(r#" _1="keep-existing""#));
        assert!(out.contains(r#" __1="keep-valid""#));
        let reparsed = crate::parse(&out).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(reparsed.element(rp_root).unwrap().attributes.len(), 4_002);
        let (second, _) = c14n_string(&reparsed, &default_opts());
        assert_eq!(out, second);
    }

    #[test]
    fn many_invalid_ns_decl_prefixes_sanitize_linearly() {
        // 4,000 invalid declaration prefixes (which all sanitize to `_`) plus
        // valid `__1` (declared before any invalid prefix) and `__12` (declared
        // mid-stream after `declared_slots` is initialized).
        let n = 4_000usize;
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations
                .push(("__1".into(), "urn:valid1".into()));
            for i in 0..n {
                if i == 10 {
                    el.namespace_declarations
                        .push(("__12".into(), "urn:valid12".into()));
                }
                el.namespace_declarations
                    .push((format!("bad pfx {i}").into(), format!("urn:b{i}").into()));
            }
        }

        let (out, res) = c14n_string(&doc, &default_opts());
        assert_eq!(res.root_ns_decls.len(), n + 2);
        assert!(out.contains(r#"xmlns:__1="urn:valid1""#));
        assert!(out.contains(r#"xmlns:__12="urn:valid12""#));
        assert!(out.contains(r#"xmlns:_="urn:b0""#));
        assert!(out.contains(r#"xmlns:__2="urn:b1""#));
        assert!(out.contains(r#"xmlns:__11="urn:b10""#));
        assert!(out.contains(r#"xmlns:__13="urn:b11""#));
        let reparsed = crate::parse(&out).unwrap();
        let rp_root = reparsed.document_element().unwrap();
        assert_eq!(
            reparsed
                .element(rp_root)
                .unwrap()
                .namespace_declarations
                .len(),
            n + 2
        );
    }

    #[test]
    fn dtd_dependent_documents_are_rejected_in_c14n() {
        for xml in [
            r#"<!DOCTYPE r [<!ATTLIST r a CDATA "v">]><r/>"#,
            r#"<!DOCTYPE r [<!ATTLIST r a NMTOKENS #IMPLIED>]><r a="  x   y  "/>"#,
            r#"<!DOCTYPE r [<!ENTITY e "<child/>">]><r>&e;</r>"#,
            r#"<!DOCTYPE r SYSTEM "ext.dtd"><r/>"#,
        ] {
            let compact = crate::parse(xml).unwrap();
            let mut emitted = false;
            let res = compact.stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> {
                emitted = true;
                Ok(())
            });
            assert_eq!(
                res.unwrap_err(),
                C14nStreamError::UnsupportedDtd,
                "compact C14N must reject DTD-dependent input: {xml}"
            );
            assert!(!emitted, "must not emit bytes before rejecting DTD: {xml}");

            let mut mutable = compact.clone();
            let _ = mutable.element_mut(mutable.document_element().unwrap());
            let mres = mutable.stream_c14n_chunks(&default_opts(), |_| -> Result<(), ()> {
                emitted = true;
                Ok(())
            });
            assert_eq!(
                mres.unwrap_err(),
                C14nStreamError::UnsupportedDtd,
                "mutable C14N must reject DTD-dependent input: {xml}"
            );
            assert!(!emitted);
        }
    }

    #[test]
    fn prefix_only_qnames_resolve_in_scope_namespace_for_sorting_ids_and_unbound() {
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        doc.append_child(root_id, r);
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations.push(("p".into(), "urn:x".into()));
            // Prefix-only attribute with `p` bound in scope (`urn:x`) must sort
            // AFTER unqualified `z`, not as unqualified.
            el.attributes.push(Attribute {
                name: QName {
                    prefix: Some("p".into()),
                    namespace_uri: None,
                    local_name: "a".into(),
                },
                value: "1".into(),
            });
            // Prefix-only `p:ID` resolves to `urn:x`, so it must NOT be treated
            // as an unqualified `ID` attribute.
            el.attributes.push(Attribute {
                name: QName {
                    prefix: Some("p".into()),
                    namespace_uri: None,
                    local_name: "ID".into(),
                },
                value: "not-an-id".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("z"),
                value: "2".into(),
            });
            // Unbound prefix-only attribute must drop the unbound prefix rather
            // than emit unparseable XML.
            el.attributes.push(Attribute {
                name: QName {
                    prefix: Some("unbound".into()),
                    namespace_uri: None,
                    local_name: "b".into(),
                },
                value: "3".into(),
            });
        }
        // Bound and unbound prefix-only child elements under a default namespace.
        let c_bound = doc.create_element(QName {
            prefix: Some("p".into()),
            namespace_uri: None,
            local_name: "bound".into(),
        });
        let c_unbound = doc.create_element(QName {
            prefix: Some("unbound".into()),
            namespace_uri: None,
            local_name: "leaf".into(),
        });
        doc.append_child(r, c_bound);
        doc.append_child(r, c_unbound);

        let mut opts = default_opts();
        opts.id_attrs = &["ID"];
        opts.expected_root_id = Some("not-an-id");

        let (inc, res) = c14n_string(&doc, &opts);
        assert_eq!(
            inc,
            r#"<r xmlns:p="urn:x" b="3" z="2" p:ID="not-an-id" p:a="1"><p:bound></p:bound><leaf></leaf></r>"#
        );
        assert!(
            !res.root_id_matched,
            "namespaced p:ID must not match unqualified id_attrs"
        );

        let reparsed = crate::parse(&inc).unwrap();
        let (second, _) = c14n_string(&reparsed, &default_opts());
        assert_eq!(inc, second, "output must be a one-pass C14N fixpoint");

        // Exclusive C14N must recognize `p` as visibly utilized via prefix-only `p:a`.
        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc, inc);
    }

    #[test]
    fn id_values_with_forbidden_xml_chars_are_normalized_for_duplicates_and_root_match() {
        // 1) Mutable IDs `id\0` and `id\u{FFFD}` both serialize as `id\u{FFFD}`:
        //    duplicate detection must detect the collision, `expected_root_id`
        //    must NOT match raw `"id\0"` (absent from output), and MUST match
        //    the emitted `"id\u{FFFD}"`.
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::local("r"));
        let c = doc.create_element(QName::local("c"));
        if let Some(el) = doc.element_mut(r) {
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "id\0".into(),
            });
        }
        if let Some(el) = doc.element_mut(c) {
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "id\u{FFFD}".into(),
            });
        }
        doc.append_child(root_id, r);
        doc.append_child(r, c);

        let mut raw_opts = default_opts();
        raw_opts.id_attrs = &["ID"];
        raw_opts.expected_root_id = Some("id\0");
        let (out, res_raw) = c14n_string(&doc, &raw_opts);
        assert_eq!(out, "<r ID=\"id\u{FFFD}\"><c ID=\"id\u{FFFD}\"></c></r>");
        assert!(
            !res_raw.root_id_matched,
            "root_id_matched must not match raw value absent from emitted output"
        );
        assert_eq!(res_raw.duplicate_id.as_deref(), Some("id\u{FFFD}"));

        let mut norm_opts = default_opts();
        norm_opts.id_attrs = &["ID"];
        norm_opts.expected_root_id = Some("id\u{FFFD}");
        let (_, res_norm) = c14n_string(&doc, &norm_opts);
        assert!(res_norm.root_id_matched);
        assert_eq!(res_norm.duplicate_id.as_deref(), Some("id\u{FFFD}"));

        // 2) Seeded `initial_ids` containing a forbidden char must also collide
        //    with the normalized ID emitted by the document.
        let mut seed_doc = Document::new();
        let sr = seed_doc.create_element(QName::local("r"));
        if let Some(el) = seed_doc.element_mut(sr) {
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "seed\u{FFFD}".into(),
            });
        }
        seed_doc.append_child(seed_doc.root(), sr);
        let mut seed_opts = default_opts();
        seed_opts.id_attrs = &["ID"];
        seed_opts.initial_ids = &["seed\0"];
        let (_, seed_res) = c14n_string(&seed_doc, &seed_opts);
        assert_eq!(seed_res.duplicate_id.as_deref(), Some("seed\u{FFFD}"));
    }

    #[test]
    fn generic_walker_caches_shared_large_namespace_uri_validation() {
        // 2,000 elements + attributes on the generic/mutable walker sharing one
        // 256 KiB borrowed namespace URI (both valid and forbidden-char variants).
        let big_valid = format!("urn:{}", "a".repeat(256 * 1024));
        let mut doc = Document::new();
        let root_id = doc.root();
        let r = doc.create_element(QName::full("p", big_valid.as_str(), "r"));
        doc.declare_namespace(r, Some("p"), big_valid.as_str());
        doc.append_child(root_id, r);
        for i in 0..2_000usize {
            let e = doc.create_element(QName::full("p", big_valid.as_str(), "e"));
            if let Some(el) = doc.element_mut(e) {
                el.attributes.push(Attribute {
                    name: QName::full("p", big_valid.as_str(), "k"),
                    value: i.to_string().into(),
                });
            }
            doc.append_child(r, e);
        }
        let (out, _) = c14n_string(&doc, &default_opts());
        assert!(out.starts_with("<p:r xmlns:p=\"urn:aaa"));
        assert!(out.ends_with(r#"<p:e p:k="1999"></p:e></p:r>"#));

        let big_bad = format!("urn:{}\0", "b".repeat(128 * 1024));
        let mut bad_doc = Document::new();
        let br = bad_doc.create_element(QName::full("p", big_bad.as_str(), "r"));
        bad_doc.declare_namespace(br, Some("p"), big_bad.as_str());
        bad_doc.append_child(bad_doc.root(), br);
        for _ in 0..500usize {
            let e = bad_doc.create_element(QName::full("p", big_bad.as_str(), "e"));
            bad_doc.append_child(br, e);
        }
        let (bout, _) = c14n_string(&bad_doc, &default_opts());
        assert!(bout.contains("\u{FFFD}\"><p:e>"));
    }

    #[test]
    fn skip_node_above_u32_max_does_not_truncate_and_exclude_compact_nodes() {
        let compact = crate::parse("<r><child/></r>").unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        assert!(matches!(mutable.storage, DocStorage::Mutable(_)));

        #[cfg(target_pointer_width = "64")]
        {
            for raw in [(1usize << 32) + 1, (1usize << 32) + 2, usize::MAX] {
                let mut opts = default_opts();
                opts.skip_node = Some(NodeId::new(raw));
                let (cout, _) = c14n_string(&compact, &opts);
                let (mout, _) = c14n_string(&mutable, &opts);
                assert_eq!(cout, "<r><child></child></r>", "compact skip_node={raw}");
                assert_eq!(
                    cout, mout,
                    "compact vs mutable mismatch for skip_node={raw}"
                );
            }
        }
    }

    #[test]
    fn exclusive_c14n_many_required_prefixes_and_inclusive_list_stay_linear() {
        use std::fmt::Write;

        // Compact path: 5,000 declared prefixes, 500 distinct prefixed
        // attributes (within CompactNode's 10-bit per-element attr cap), plus a
        // 10,000-entry InclusiveNamespaces PrefixList with duplicates.
        let n_decls = 5_000usize;
        let n_attrs = 500usize;
        let mut xml = String::with_capacity(n_decls * 32 + n_attrs * 20);
        xml.push_str("<r");
        for i in 0..n_decls {
            let _ = write!(xml, r#" xmlns:p{i:04}="urn:n{}""#, i % 64);
        }
        for i in 0..n_attrs {
            let _ = write!(xml, r#" p{i:04}:a{i:04}="1""#);
        }
        xml.push_str("/>");

        let compact = crate::parse(&xml).unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());

        let incl_owned: Vec<String> = (0..n_decls).map(|i| format!("p{i:04}")).collect();
        let mut incl_refs: Vec<&str> = incl_owned.iter().map(String::as_str).collect();
        // Repeat prefixes to exercise deduplication across a large PrefixList too.
        incl_refs.extend(incl_owned.iter().map(String::as_str));

        let mut opts = default_opts();
        opts.exclusive = true;
        opts.inclusive_prefixes = &incl_refs;

        let (cout, _) = c14n_string(&compact, &opts);
        let (mout, _) = c14n_string(&mutable, &opts);
        assert_eq!(cout, mout);
        assert!(cout.starts_with(r#"<r xmlns:p0000="urn:n0""#));
        assert!(cout.contains(r#" xmlns:p4999="urn:n7""#));
    }

    #[test]
    fn programmatic_pi_leading_whitespace_trims_to_one_pass_fixpoint() {
        // Found by `fuzz_c14n`: XML 1.0 `S` after `PITarget` is greedy, so
        // programmatic PI data containing only or leading `' '`/`'\t'`/`'\n'`
        // would be swallowed on reparse unless trimmed before emission.
        let mut doc = Document::new();
        let root_id = doc.root();
        let top_ws = doc.create_processing_instruction("p", Some(Cow::Borrowed(" \t\n")));
        let r = doc.create_element(QName::local("r"));
        let in_ws = doc.create_processing_instruction("p", Some(Cow::Borrowed("\n")));
        let in_lead = doc.create_processing_instruction("p", Some(Cow::Borrowed(" \t\nhello")));
        let in_cr = doc.create_processing_instruction("p", Some(Cow::Borrowed("\rhello")));
        doc.append_child(root_id, top_ws);
        doc.append_child(root_id, r);
        doc.append_child(r, in_ws);
        doc.append_child(r, in_lead);
        doc.append_child(r, in_cr);

        let (out, _) = c14n_string(&doc, &default_opts());
        assert_eq!(out, "<?p?>\n<r><?p?><?p hello?><?p &#xD;hello?></r>");
        let reparsed = crate::parse(&out).unwrap();
        let (second, _) = c14n_string(&reparsed, &default_opts());
        assert_eq!(out, second);
    }

    #[test]
    fn duplicate_id_recorded_in_canonical_attribute_order_compact_and_mutable() {
        // Found by `fuzz_c14n`: checking ID attributes before canonical sorting
        // made `duplicate_id` depend on raw input attribute order, breaking
        // one-pass fixpoint parity after reparsing the canonical output.

        // 1) Parsed XML (compact and promoted mutable) with unqualified `id`
        //    before `ID` (canonical order puts `ID` < `id`).
        let compact = crate::parse(r#"<r id="v" ID="a"/>"#).unwrap();
        assert!(matches!(compact.storage, DocStorage::Compact(_)));
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        assert!(matches!(mutable.storage, DocStorage::Mutable(_)));

        let mut opts = default_opts();
        opts.id_attrs = &["id", "ID"];
        opts.initial_ids = &["v", "a"];

        let (cout, cres) = c14n_string(&compact, &opts);
        let (mout, mres) = c14n_string(&mutable, &opts);
        assert_eq!(cout, r#"<r ID="a" id="v"></r>"#);
        assert_eq!(cout, mout);
        assert_eq!(cres.duplicate_id.as_deref(), Some("a"));
        assert_eq!(mres.duplicate_id.as_deref(), Some("a"));

        let reparsed = crate::parse(&cout).unwrap();
        let (rout, rres) = c14n_string(&reparsed, &opts);
        assert_eq!(rout, cout);
        assert_eq!(rres.duplicate_id, cres.duplicate_id);

        // 2) `xml:id` appearing before an unqualified ID attribute in input
        //    order: canonical order places unqualified attributes (empty NS)
        //    before `xml:*` attributes (`XML_NS`).
        let xml_id_compact = crate::parse(r#"<r xml:id="x" id="y"/>"#).unwrap();
        let mut xml_id_mutable = xml_id_compact.clone();
        let _ = xml_id_mutable.element_mut(xml_id_mutable.document_element().unwrap());

        let mut xml_id_opts = default_opts();
        xml_id_opts.id_attrs = &["id"];
        xml_id_opts.initial_ids = &["x", "y"];

        let (xc_out, xc_res) = c14n_string(&xml_id_compact, &xml_id_opts);
        let (xm_out, xm_res) = c14n_string(&xml_id_mutable, &xml_id_opts);
        assert_eq!(xc_out, r#"<r id="y" xml:id="x"></r>"#);
        assert_eq!(xc_out, xm_out);
        assert_eq!(xc_res.duplicate_id.as_deref(), Some("y"));
        assert_eq!(xm_res.duplicate_id.as_deref(), Some("y"));

        let x_reparsed = crate::parse(&xc_out).unwrap();
        let (xr_out, xr_res) = c14n_string(&x_reparsed, &xml_id_opts);
        assert_eq!(xr_out, xc_out);
        assert_eq!(xr_res.duplicate_id, xc_res.duplicate_id);
    }

    #[test]
    fn duplicate_id_programmatic_mutable_unsorted_and_sanitized_fixpoint() {
        // Regression for `fuzz_c14n` crashes where programmatic mutable DOMs
        // had ID attributes in non-canonical order (including colliding
        // sanitized values and disambiguated duplicate attributes).

        // Case A: Child element has `id="v"` before `ID="a--b-"` while parent
        // already defined `ID="a--b-"` and `initial_ids` contains `"v"`.
        let mut doc = Document::new();
        let r = doc.create_element(QName::local("r"));
        if let Some(el) = doc.element_mut(r) {
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "a--b-".into(),
            });
        }
        let c = doc.create_element(QName::local("c"));
        if let Some(el) = doc.element_mut(c) {
            el.attributes.push(Attribute {
                name: QName::local("id"),
                value: "v".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "a--b-".into(),
            });
        }
        doc.append_child(doc.root(), r);
        doc.append_child(r, c);

        let mut opts = default_opts();
        opts.id_attrs = &["id", "ID"];
        opts.initial_ids = &["v"];

        let (out1, res1) = c14n_string(&doc, &opts);
        assert_eq!(out1, r#"<r ID="a--b-"><c ID="a--b-" id="v"></c></r>"#);
        assert_eq!(res1.duplicate_id.as_deref(), Some("a--b-"));

        let reparsed = crate::parse(&out1).unwrap();
        let (out2, res2) = c14n_string(&reparsed, &opts);
        assert_eq!(out1, out2);
        assert_eq!(res1.duplicate_id, res2.duplicate_id);

        // Case B: `xml:id="id\0"` and `id="id\u{FFFE}"` (both normalizing to
        // `"id\u{FFFD}"`) plus a duplicate `id` disambiguated to `id_1`, all
        // placed before `ID=""` with `initial_ids = &[""]`. Canonical order is
        // `ID` < `id` < `id_1` < `xml:id`, so `ID=""` must trigger first.
        let mut doc2 = Document::new();
        let r2 = doc2.create_element(QName::local("_"));
        if let Some(el) = doc2.element_mut(r2) {
            el.attributes.push(Attribute {
                name: QName::full("xml", XML_NS, "id"),
                value: "id\0".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("id"),
                value: "id\u{FFFE}".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("id"),
                value: "renamed".into(),
            });
            el.attributes.push(Attribute {
                name: QName::local("ID"),
                value: "".into(),
            });
        }
        doc2.append_child(doc2.root(), r2);

        let mut opts2 = default_opts();
        opts2.id_attrs = &["id", "ID"];
        opts2.initial_ids = &[""];

        let (out2a, res2a) = c14n_string(&doc2, &opts2);
        assert_eq!(
            out2a,
            "<_ ID=\"\" id=\"id\u{FFFD}\" id_1=\"renamed\" xml:id=\"id\u{FFFD}\"></_>"
        );
        assert_eq!(res2a.duplicate_id.as_deref(), Some(""));

        let reparsed2 = crate::parse(&out2a).unwrap();
        let (out2b, res2b) = c14n_string(&reparsed2, &opts2);
        assert_eq!(out2a, out2b);
        assert_eq!(res2a.duplicate_id, res2b.duplicate_id);
    }

    #[test]
    fn mutable_many_distinct_attribute_prefixes_stay_linear() {
        // Regression for PR #80 round 7: mutable elements with N distinct
        // declared attribute prefixes previously performed O(N^2) linear
        // membership scans over `pinned_slots_buf` and `inscope_undo`.
        let n = 5_000usize;
        let mut doc = Document::new();
        let r = doc.create_element(QName::local("r"));
        if let Some(el) = doc.element_mut(r) {
            for i in 0..n {
                let pfx = format!("p{i:04}");
                let uri = format!("urn:u{i:04}");
                el.namespace_declarations
                    .push((pfx.clone().into(), uri.clone().into()));
                el.attributes.push(Attribute {
                    name: QName::full(pfx, uri, format!("a{i:04}")),
                    value: "1".into(),
                });
            }
            // Add a conflicting prefix binding reusing `p0000` with a new URI
            // so `ensure_binding` + `alloc_ns_prefix` exercise `SlotSet` lookups.
            el.attributes.push(Attribute {
                name: QName::full("p0000", "urn:conflict", "extra"),
                value: "2".into(),
            });
        }
        doc.append_child(doc.root(), r);

        let (out, res) = c14n_string(&doc, &default_opts());
        assert_eq!(res.root_ns_decls.len(), n + 1);
        assert!(out.contains(r#"xmlns:ns0="urn:conflict""#));
        assert!(out.contains(r#"ns0:extra="2""#));
        assert!(out.contains(r#"p4999:a4999="1""#));

        // Verify Exclusive C14N and one-pass fixpoint as well.
        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc_out, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc_out, out);
    }

    #[test]
    fn mutable_shared_large_sanitized_uri_across_many_attributes_avoids_cloning() {
        // Regression for PR #80 round 8: keeping the interned `NsUri` handle in
        // `MutableC14nAttr` instead of calling `uri_cow` avoids cloning a
        // 256 KiB sanitized namespace URI per attribute (~1 GiB for 4,096 attrs).
        let big_dirty_uri = format!("urn:dirty\0{}", "x".repeat(256 * 1024));
        let expected_clean_uri = format!("urn:dirty\u{FFFD}{}", "x".repeat(256 * 1024));
        let n = 4_096usize;

        let mut doc = Document::new();
        let r = doc.create_element(QName::local("r"));
        if let Some(el) = doc.element_mut(r) {
            el.namespace_declarations
                .push(("p".into(), big_dirty_uri.clone().into()));
            for i in 0..n {
                // Mix explicit prefix, prefixless, and duplicate/colliding local names
                // so attribute collection, `prefix_for_or_alloc`, `disambiguate_mutable_attrs`,
                // and `sort_mutable_attrs` all operate on interned handles without cloning.
                let qname = if i % 4 == 0 {
                    QName::with_namespace(big_dirty_uri.as_str(), format!("a{i:04}"))
                } else {
                    QName::full("p", big_dirty_uri.as_str(), format!("a{i:04}"))
                };
                el.attributes.push(Attribute {
                    name: qname,
                    value: "v".into(),
                });
            }
            // Add a colliding duplicate sharing the same 256 KiB sanitized URI
            // to exercise `disambiguate_mutable_attrs`'s collision path too.
            el.attributes.push(Attribute {
                name: QName::full("p", big_dirty_uri.as_str(), "a0000"),
                value: "dup".into(),
            });
        }
        doc.append_child(doc.root(), r);

        let (out, res) = c14n_string(&doc, &default_opts());
        assert!(!out.contains('\0'));
        assert!(out.contains(&expected_clean_uri));
        assert!(out.contains(r#"p:a0000="v""#));
        assert!(out.contains(r#"p:a0000_1="dup""#));
        assert!(out.contains(r#"p:a4095="v""#));
        assert_eq!(res.root_ns_decls.len(), 1);
        assert_eq!(res.root_ns_decls[0].0, "p");
        assert_eq!(res.root_ns_decls[0].1, expected_clean_uri);

        // Cross-representation collision: Borrowed `"urn:mix\u{FFFD}"` and
        // Interned `"urn:mix\0"` (sanitized to `"urn:mix\u{FFFD}"`) must share
        // the same expanded-name group, disambiguate, and reach a 1-pass fixpoint.
        let mut mix_doc = Document::new();
        let mr = mix_doc.create_element(QName::local("r"));
        if let Some(el) = mix_doc.element_mut(mr) {
            el.namespace_declarations
                .push(("a".into(), "urn:mix\u{FFFD}".into()));
            el.namespace_declarations
                .push(("b".into(), "urn:mix\0".into()));
            el.attributes.push(Attribute {
                name: QName::full("a", "urn:mix\u{FFFD}", "k"),
                value: "1".into(),
            });
            el.attributes.push(Attribute {
                name: QName::full("b", "urn:mix\0", "k"),
                value: "2".into(),
            });
        }
        mix_doc.append_child(mix_doc.root(), mr);

        let (mix_out, _) = c14n_string(&mix_doc, &default_opts());
        assert!(
            mix_out.contains(r#"a:k="1""#) && mix_out.contains(r#"b:k_1="2""#),
            "expected expanded-name collision disambiguation across Borrowed/Interned URIs, got: {mix_out}"
        );
        let reparsed = crate::parse(&mix_out).unwrap();
        let (mix_out2, _) = c14n_string(&reparsed, &default_opts());
        assert_eq!(mix_out, mix_out2);
    }

    #[test]
    fn alternating_long_attribute_namespaces_sort_and_reuse_bindings() {
        let common = "u".repeat(256 * 1024);
        let uri_a = format!("urn:{common}:a");
        let uri_b = format!("urn:{common}:b");
        for count in [64, 4_096] {
            let mut doc = Document::new();
            let root = doc.create_element(QName::local("r"));
            let elem = doc.element_mut(root).unwrap();
            elem.namespace_declarations
                .push(("a".into(), uri_a.as_str().into()));
            elem.namespace_declarations
                .push(("b".into(), uri_b.as_str().into()));
            for i in 0..8 {
                elem.namespace_declarations
                    .push((format!("extra{i}").into(), format!("urn:extra:{i}").into()));
            }
            for i in (0..count).rev() {
                let uri = if i % 2 == 0 { &uri_a } else { &uri_b };
                elem.attributes.push(Attribute {
                    name: QName::with_namespace(uri.as_str(), format!("k{i:04}")),
                    value: "v".into(),
                });
            }
            doc.append_child(doc.root(), root);

            let mut expected = format!(r#"<r xmlns:a="{uri_a}" xmlns:b="{uri_b}""#);
            for (prefix, start) in [("a", 0), ("b", 1)] {
                for i in (start..count).step_by(2) {
                    expected.push_str(&format!(r#" {prefix}:k{i:04}="v""#));
                }
            }
            expected.push_str("></r>");

            let mut opts = default_opts();
            opts.exclusive = true;
            let (actual, _) = c14n_string(&doc, &opts);
            assert!(
                actual == expected,
                "attribute order or namespace bindings differ"
            );
            let reparsed = crate::parse(&actual).unwrap();
            if count == 64 {
                assert!(matches!(reparsed.storage, DocStorage::Compact(_)));
            }
            assert!(c14n_string(&reparsed, &opts).0 == actual);
        }
    }

    #[test]
    fn exclusive_prefix_list_tracks_rebinding_and_undeclarations() {
        let declarations: String = (0..96)
            .map(|i| format!(r#" xmlns:p{i}="urn:{i}""#))
            .collect();
        let input = format!(
            r#"<r xmlns="urn:default"{declarations}><p95:x xmlns="" xmlns:p95="urn:local"><leaf/></p95:x><p95:y/></r>"#
        );
        let compact = crate::parse(&input).unwrap();
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        let prefixes: Vec<String> = (0..96).map(|i| format!("p{i}")).collect();
        let refs: Vec<&str> = prefixes
            .iter()
            .map(String::as_str)
            .chain(["#default", "p95", "bad:p"])
            .collect();
        let mut opts = default_opts();
        opts.exclusive = true;
        opts.inclusive_prefixes = &refs;

        let mut expected = String::from(r#"<r xmlns="urn:default""#);
        let mut sorted = prefixes.iter().collect::<Vec<_>>();
        sorted.sort_unstable();
        for prefix in sorted {
            expected.push_str(&format!(r#" xmlns:{prefix}="urn:{}""#, &prefix[1..]));
        }
        expected.push_str(
            r#"><p95:x xmlns="" xmlns:p95="urn:local"><leaf></leaf></p95:x><p95:y></p95:y></r>"#,
        );
        assert_eq!(c14n_string(&compact, &opts).0, expected);
        assert_eq!(c14n_string(&mutable, &opts).0, expected);
    }

    #[test]
    fn numbered_prefix_allocation_reuses_gaps_after_exiting_scope() {
        let mut doc = Document::new();
        let root = doc.create_element(QName::local("r"));
        let elem = doc.element_mut(root).unwrap();
        for i in 0..96 {
            elem.namespace_declarations
                .push((format!("ns{i}").into(), format!("urn:reserved:{i}").into()));
        }
        let first = doc.create_element(QName::local("first"));
        doc.element_mut(first)
            .unwrap()
            .namespace_declarations
            .push(("ns96".into(), "urn:temporary".into()));
        let nested = doc.create_element(QName::local("nested"));
        let second = doc.create_element(QName::local("second"));
        for node in [nested, second] {
            doc.element_mut(node).unwrap().attributes.push(Attribute {
                name: QName::with_namespace("urn:attribute", "a"),
                value: "v".into(),
            });
        }
        doc.append_child(doc.root(), root);
        doc.append_child(root, first);
        doc.append_child(first, nested);
        doc.append_child(root, second);

        let mut opts = default_opts();
        opts.exclusive = true;
        assert_eq!(
            c14n_string(&doc, &opts).0,
            concat!(
                r#"<r><first><nested xmlns:ns97="urn:attribute" ns97:a="v"></nested></first>"#,
                r#"<second xmlns:ns96="urn:attribute" ns96:a="v"></second></r>"#,
            )
        );
    }

    #[test]
    fn prefix_only_xml_qnames_keep_implicit_binding_and_id_metadata() {
        let mut doc = Document::new();
        let xml_name = |local: &'static str| QName {
            prefix: Some("xml".into()),
            namespace_uri: None,
            local_name: local.into(),
        };
        let root = doc.create_element(xml_name("r"));
        for node in [root, doc.create_element(QName::local("child"))] {
            doc.element_mut(node).unwrap().attributes.push(Attribute {
                name: xml_name("id"),
                value: "shared".into(),
            });
            let parent = if node == root { doc.root() } else { root };
            doc.append_child(parent, node);
        }

        let mut opts = default_opts();
        opts.id_attrs = &["ID"];
        opts.expected_root_id = Some("shared");
        for exclusive in [false, true] {
            opts.exclusive = exclusive;
            let (out, res) = c14n_string(&doc, &opts);
            assert_eq!(
                out,
                r#"<xml:r xml:id="shared"><child xml:id="shared"></child></xml:r>"#
            );
            assert!(res.root_has_xml_attrs);
            assert!(res.root_id_matched);
            assert_eq!(res.duplicate_id.as_deref(), Some("shared"));
            let parsed = crate::parse(&out).unwrap();
            let (second, parsed_res) = c14n_string(&parsed, &opts);
            assert_eq!(second, out);
            assert_eq!(parsed_res.duplicate_id, res.duplicate_id);
        }
    }

    #[test]
    fn large_namespace_declarations_stream_escaped_with_bounded_chunks() {
        let value = "\"".repeat(CHUNK_CAPACITY);
        let input = format!(r#"<r xmlns="urn:large:{}"/>"#, value.replace('"', "&quot;"));
        let expected = input.strip_suffix("/>").unwrap().to_owned() + "></r>";
        let compact = crate::parse(&input).unwrap();
        let mut mutable = compact.clone();
        let _ = mutable.element_mut(mutable.document_element().unwrap());
        for doc in [&compact, &mutable] {
            let mut out = Vec::new();
            let mut chunks = 0;
            doc.stream_c14n_chunks(&default_opts(), |chunk| {
                chunks += 1;
                assert!(chunk.len() <= CHUNK_CAPACITY);
                out.extend_from_slice(chunk);
                Ok::<_, ()>(())
            })
            .unwrap();
            assert!(chunks > 1);
            assert!(out == expected.as_bytes());
        }
    }

    #[test]
    fn mutable_many_prefixless_namespaced_attributes_and_uri_index_stay_linear() {
        // Regression for PR #80 round 8:
        // 1) N prefixless attributes in distinct namespaces must stay O(N) via
        //    the scoped URI -> active-prefix index instead of rescanning `active_slots`.
        let n = 3_000usize;
        let mut doc = Document::new();
        let r = doc.create_element(QName::local("r"));
        if let Some(el) = doc.element_mut(r) {
            for i in 0..n {
                el.attributes.push(Attribute {
                    name: QName::with_namespace(format!("urn:attr{i:04}"), format!("k{i:04}")),
                    value: "1".into(),
                });
            }
        }
        doc.append_child(doc.root(), r);

        let (out, res) = c14n_string(&doc, &default_opts());
        assert_eq!(res.root_ns_decls.len(), n);
        assert!(out.contains(r#"xmlns:ns0="urn:attr0000""#));
        assert!(out.contains(r#"ns0:k0000="1""#));
        assert!(out.contains(r#"xmlns:ns2999="urn:attr2999""#));
        assert!(out.contains(r#"ns2999:k2999="1""#));

        let mut exc_opts = default_opts();
        exc_opts.exclusive = true;
        let (exc_out, _) = c14n_string(&doc, &exc_opts);
        assert_eq!(exc_out, out);

        // 2) Many prefixes sharing the SAME URI plus many prefixless attributes
        //    in that URI must remain O(N) on both lookup and scope exit.
        let m = 2_000usize;
        let mut same_doc = Document::new();
        let sr = same_doc.create_element(QName::local("r"));
        if let Some(el) = same_doc.element_mut(sr) {
            for i in 0..m {
                el.namespace_declarations
                    .push((format!("s{i:04}").into(), "urn:same".into()));
            }
            for i in 0..m {
                el.attributes.push(Attribute {
                    name: QName::with_namespace("urn:same", format!("a{i:04}")),
                    value: "1".into(),
                });
            }
        }
        same_doc.append_child(same_doc.root(), sr);
        let (same_out, _) = c14n_string(&same_doc, &default_opts());
        assert!(same_out.contains(r#"s0000:a0000="1""#) || same_out.contains(r#":a0000="1""#));
        assert!(same_out.contains(r#":a1999="1""#));

        // 3) Rendered-prefix preference, shadowing/rebind, scope-exit restoration,
        //    and Borrowed/Interned equivalence with `UriIndex` active (> 8 active slots).
        let mut pref_doc = Document::new();
        let root = pref_doc.create_element(QName::local("root"));
        if let Some(el) = pref_doc.element_mut(root) {
            // > 8 active prefixes so `UriIndex` is activated.
            for i in 0..10usize {
                el.namespace_declarations
                    .push((format!("f{i}").into(), format!("urn:filler{i}").into()));
            }
            el.namespace_declarations
                .push(("ren".into(), "urn:shared".into()));
            el.namespace_declarations
                .push(("pclean".into(), "urn:norm\u{FFFD}".into()));
            // Use `ren` and `pclean` on root so Exclusive C14N renders them on `<root>`.
            el.attributes.push(Attribute {
                name: QName::full("ren", "urn:shared", "seed"),
                value: "0".into(),
            });
            el.attributes.push(Attribute {
                name: QName::full("pclean", "urn:norm\u{FFFD}", "seed"),
                value: "0".into(),
            });
        }
        pref_doc.append_child(pref_doc.root(), root);

        // `<mid>` declares an unrendered alias `unren="urn:shared"` and has a
        // prefixless attr in `urn:shared`: MUST reuse already-rendered `ren`.
        // Also tests prefixless attr with dirty URI `"urn:norm\0"` reusing `pclean`.
        let mid = pref_doc.create_element(QName::local("mid"));
        if let Some(el) = pref_doc.element_mut(mid) {
            el.namespace_declarations
                .push(("unren".into(), "urn:shared".into()));
            el.attributes.push(Attribute {
                name: QName::with_namespace("urn:shared", "a"),
                value: "1".into(),
            });
            el.attributes.push(Attribute {
                name: QName::with_namespace("urn:norm\0", "b"),
                value: "2".into(),
            });
        }
        pref_doc.append_child(root, mid);

        // `<rebind>` rebinds `ren="urn:other"`, leaving only `unren` bound to
        // `urn:shared`, so its prefixless attr MUST switch to `unren`.
        let rebind = pref_doc.create_element(QName::local("rebind"));
        if let Some(el) = pref_doc.element_mut(rebind) {
            el.namespace_declarations
                .push(("ren".into(), "urn:other".into()));
            el.attributes.push(Attribute {
                name: QName::with_namespace("urn:shared", "c"),
                value: "3".into(),
            });
        }
        pref_doc.append_child(mid, rebind);

        // `<after>` is a sibling of `<rebind>` under `<mid>`: after `<rebind>`
        // exits, `ren` is restored as BOTH in-scope and rendered for `urn:shared`,
        // so `<after>` MUST again prefer `ren` over `unren`.
        let after = pref_doc.create_element(QName::local("after"));
        if let Some(el) = pref_doc.element_mut(after) {
            el.attributes.push(Attribute {
                name: QName::with_namespace("urn:shared", "d"),
                value: "4".into(),
            });
        }
        pref_doc.append_child(mid, after);

        let (exc_pref, _) = c14n_string(&pref_doc, &exc_opts);
        assert!(
            exc_pref.contains(r#"<mid pclean:b="2" ren:a="1">"#),
            "expected `<mid>` to prefer rendered `ren` and reuse `pclean` without redeclaring `unren`, got: {exc_pref}"
        );
        assert!(
            exc_pref.contains(r#"<rebind xmlns:unren="urn:shared" unren:c="3"></rebind>"#),
            "expected `<rebind>` to fall back to `unren` when `ren` is rebound, got: {exc_pref}"
        );
        assert!(
            exc_pref.contains(r#"<after ren:d="4"></after>"#),
            "expected `<after>` to prefer restored rendered `ren`, got: {exc_pref}"
        );

        // Reparse + 1-pass fixpoint check for both Inclusive and Exclusive C14N.
        let (inc_pref, _) = c14n_string(&pref_doc, &default_opts());
        let reparsed_inc = crate::parse(&inc_pref).unwrap();
        assert_eq!(c14n_string(&reparsed_inc, &default_opts()).0, inc_pref);
        let reparsed_exc = crate::parse(&exc_pref).unwrap();
        assert_eq!(c14n_string(&reparsed_exc, &exc_opts).0, exc_pref);
    }

    #[test]
    fn compact_c14n_reconciles_prefixed_qnames_with_invalid_local_start_char() {
        // Regression test for fuzz_c14n crashes:
        // - crash-19b5cfdea2851387eb65592da01909b5c823db47 (`<paa xml:-s='An'/>`)
        // - crash-3852abf0b830526d0e9c5323999ab0de8f4d13cb (`<paa xml:.s='An'/>`)
        // XML 1.0 Name scanning leniently accepts prefixed names whose local part
        // starts with a NameChar that is not an NCNameStartChar (e.g. `-`, `.`,
        // `0`-`9`, U+00B7, U+0300..=U+036F, U+203F..=U+2040). Both the AVX2
        // block scanner and generic scanner must clear `compact_serializable` so
        // compact and mutable C14N (and `to_xml()`) agree and reach a one-pass
        // fixpoint.
        let cases = [
            // Exact crash patterns (root elements always parse via generic scanner)
            ("<paa xml:-s='An'/>", r#"<paa xml:_="An"></paa>"#),
            (r#"<paa xml:-s="An"/>"#, r#"<paa xml:_="An"></paa>"#),
            ("<paa xml:.s='An'/>", r#"<paa xml:_="An"></paa>"#),
            // Nested elements and double-quoted attributes under a valid root so
            // the AVX2 block scanner (`run_content_avx2` / `scan_start_element_attrs_blk`)
            // exercises the local-start check on supported CPUs.
            (
                r#"<outer><paa xml:-s="An"/></outer>"#,
                r#"<outer><paa xml:_="An"></paa></outer>"#,
            ),
            (
                r#"<outer><paa xml:.s="An"/></outer>"#,
                r#"<outer><paa xml:_="An"></paa></outer>"#,
            ),
            ("<outer><xml:-e/></outer>", "<outer><xml:_></xml:_></outer>"),
            (
                r#"<outer xmlns:p="urn:p"><p:-e/><paa p:.a="1" p:0b="2"/></outer>"#,
                r#"<outer xmlns:p="urn:p"><p:_></p:_><paa p:_="1" p:__1="2"></paa></outer>"#,
            ),
            // Prefixed attributes with ASCII and Unicode non-NCNameStartChar local starts
            (
                r#"<r xmlns:p="urn:p" p:-a="1"/>"#,
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            (
                r#"<r xmlns:p="urn:p" p:.a="1"/>"#,
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            (
                r#"<r xmlns:p="urn:p" p:0a="1"/>"#,
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            (
                "<r xmlns:p=\"urn:p\" p:\u{00B7}a=\"1\"/>",
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            (
                "<r xmlns:p=\"urn:p\" p:\u{0300}a=\"1\"/>",
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            (
                "<r xmlns:p=\"urn:p\" p:\u{203F}a=\"1\"/>",
                r#"<r xmlns:p="urn:p" p:_="1"></r>"#,
            ),
            // Prefixed elements with ASCII and Unicode non-NCNameStartChar local starts
            ("<xml:-e/>", "<xml:_></xml:_>"),
            (
                r#"<p:-e xmlns:p="urn:p"/>"#,
                r#"<p:_ xmlns:p="urn:p"></p:_>"#,
            ),
            (
                r#"<p:0e xmlns:p="urn:p"/>"#,
                r#"<p:_ xmlns:p="urn:p"></p:_>"#,
            ),
            (
                r#"<p:.e xmlns:p="urn:p"/>"#,
                r#"<p:_ xmlns:p="urn:p"></p:_>"#,
            ),
            (
                "<p:\u{00B7}e xmlns:p=\"urn:p\"/>",
                r#"<p:_ xmlns:p="urn:p"></p:_>"#,
            ),
            (
                "<p:\u{0300}e xmlns:p=\"urn:p\"/>",
                r#"<p:_ xmlns:p="urn:p"></p:_>"#,
            ),
            // Colliding sanitized attribute name alongside an existing `xml:_`
            // preserves the valid `xml:_` and disambiguates the sanitized one.
            (
                r#"<paa xml:-s="1" xml:_="2"/>"#,
                r#"<paa xml:_="2" xml:__1="1"></paa>"#,
            ),
        ];

        for (input, expected) in cases {
            let doc = crate::parse(input).unwrap();
            assert!(matches!(doc.storage, DocStorage::Compact(_)));

            let mut mutable = doc.clone();
            let _ = mutable.element_mut(mutable.document_element().unwrap());
            assert!(matches!(mutable.storage, DocStorage::Mutable(_)));

            // `to_xml()` parity between compact and mutable.
            assert_eq!(
                doc.to_xml(),
                mutable.to_xml(),
                "compact vs mutable to_xml() divergence for {input:?}"
            );

            // Inclusive and Exclusive C14N parity + one-pass fixpoint.
            for exclusive in [false, true] {
                let opts = C14nStreamOptions {
                    exclusive,
                    ..default_opts()
                };
                let (compact_out, compact_res) = c14n_string(&doc, &opts);
                let (mutable_out, mutable_res) = c14n_string(&mutable, &opts);
                assert_eq!(
                    compact_out, mutable_out,
                    "compact vs mutable C14N (exclusive={exclusive}) divergence for {input:?}"
                );
                assert_eq!(compact_res.root_ns_decls, mutable_res.root_ns_decls);
                assert_eq!(
                    compact_res.root_has_xml_attrs,
                    mutable_res.root_has_xml_attrs
                );
                if !exclusive {
                    assert_eq!(
                        compact_out, expected,
                        "unexpected inclusive C14N output for {input:?}"
                    );
                }

                let reparsed = crate::parse(&compact_out).unwrap();
                let (second_out, _) = c14n_string(&reparsed, &opts);
                assert_eq!(
                    compact_out, second_out,
                    "C14N output is not a one-pass fixpoint (exclusive={exclusive}) for {input:?}"
                );
            }
        }
    }
}
