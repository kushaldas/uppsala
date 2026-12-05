//! Streaming Canonical XML 1.0 (Inclusive & Exclusive) directly over
//! [`Document`]'s compact or mutable arena.
//!
//! Emits canonical UTF-8 bytes in 512 KiB chunks via a caller callback without
//! materializing `NodeKind` views or allocating an intermediate whole-document
//! buffer. Includes a specialized direct `CompactTree` walker that bypasses
//! `DocStorage` dispatch, pre-renders namespace declarations, caches prefix
//! lookups in a single cache line, and uses single-pass AVX2/SSE2 escaping.

use crate::compact::{
    CompactTree, COLON_NONE, FLAG_HAS_NS_DECLS, FLAG_OWNED_STR, IDX_NONE, KIND_CDATA, KIND_COMMENT,
    KIND_ELEMENT, KIND_PI, KIND_TEXT, NS_NONE,
};
use crate::dom::{DocStorage, Document, NodeId, NodeKindTag};
use crate::simd::{find_byte, scan_c14n_attr_clean, scan_c14n_text_clean};
use std::collections::HashSet;

pub use crate::simd::{
    scan_c14n_attr_clean as simd_scan_c14n_attr_clean,
    scan_c14n_text_clean as simd_scan_c14n_text_clean,
    scan_name_continuation_and_colon as simd_scan_name_continuation_and_colon,
};

const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";
const CHUNK_CAPACITY: usize = 256 * 1024;
const CHUNK_FLUSH_THRESHOLD: usize = 240 * 1024;
const ATTR_COLON_NONE: u8 = 0xFF;

static TEXT_ESC_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'&' as usize] = 1;
    t[b'<' as usize] = 1;
    t[b'>' as usize] = 1;
    t[b'\r' as usize] = 1;
    t
};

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
    /// First duplicate ID value encountered, if any.
    pub duplicate_id: Option<String>,
}

#[derive(Clone, Copy)]
struct C14nAttr<'a> {
    ns_uri: &'a str,
    prefix: Option<&'a str>,
    local_name: &'a str,
    value: &'a str,
}

impl C14nAttr<'_> {
    #[inline(always)]
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        match (self.ns_uri.is_empty(), other.ns_uri.is_empty()) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => self.local_name.cmp(other.local_name),
            (false, false) => self
                .ns_uri
                .cmp(other.ns_uri)
                .then_with(|| self.local_name.cmp(other.local_name)),
        }
    }
}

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
    } else {
        attrs.sort_unstable_by(|a, b| a.cmp_key(b));
    }
}

#[inline(always)]
fn prefix_hash(pb: &[u8]) -> usize {
    let len = pb.len();
    ((pb[0] as usize).wrapping_mul(17) ^ (pb[len - 1] as usize).wrapping_mul(31) ^ len) & 63
}

fn format_ns_decl_bytes(prefix: &str, uri: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + prefix.len() + uri.len());
    out.extend_from_slice(b" xmlns");
    if !prefix.is_empty() {
        out.push(b':');
        out.extend_from_slice(prefix.as_bytes());
    }
    out.extend_from_slice(b"=\"");
    push_escaped_attr_vec(&mut out, uri);
    out.push(b'"');
    out
}

#[inline]
fn push_escaped_attr_vec(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return;
    }
    let mut pos = 0;
    while pos < bytes.len() {
        let run = scan_c14n_attr_clean(&bytes[pos..], b'"');
        if run > 0 {
            out.extend_from_slice(&bytes[pos..pos + run]);
            pos += run;
            if pos >= bytes.len() {
                break;
            }
        }
        let b = bytes[pos];
        if ATTR_ESC_LUT[b as usize] != 0 {
            out.extend_from_slice(attr_entity(b));
        } else {
            out.push(b);
        }
        pos += 1;
    }
}

type InscopeUndo<'a> = (usize, Option<&'a str>, Option<Vec<u8>>);

struct PrefixTable<'a> {
    prefixes: Vec<&'a str>,
    inscope: Vec<Option<&'a str>>,
    /// Pre-formatted ` xmlns:pfx="escaped_uri"` bytes for the current inscope URI.
    inscope_decl: Vec<Option<Vec<u8>>>,
    rendered: Vec<Option<&'a str>>,
    no_decl_mask: u64,
    /// 64-byte (single cache line) direct-mapped prefix -> slot cache (`0xFF` = empty).
    lookup_cache: [u8; 64],
    inscope_undo: Vec<InscopeUndo<'a>>,
    rendered_undo: Vec<(usize, Option<&'a str>)>,
}

impl<'a> PrefixTable<'a> {
    fn new() -> Self {
        let mut prefixes = Vec::with_capacity(32);
        prefixes.push("");
        let mut inscope = Vec::with_capacity(32);
        inscope.push(None);
        let mut inscope_decl = Vec::with_capacity(32);
        inscope_decl.push(None);
        let mut rendered = Vec::with_capacity(32);
        rendered.push(None);
        Self {
            prefixes,
            inscope,
            inscope_decl,
            rendered,
            no_decl_mask: u64::MAX,
            lookup_cache: [0xFF; 64],
            inscope_undo: Vec::with_capacity(64),
            rendered_undo: Vec::with_capacity(64),
        }
    }

    #[inline(always)]
    fn lookup(&self, prefix: &str) -> Option<usize> {
        if prefix.is_empty() {
            return Some(0);
        }
        let pb = prefix.as_bytes();
        let h = prefix_hash(pb);
        let cached = self.lookup_cache[h] as usize;
        if cached < self.prefixes.len() && self.prefixes[cached].as_bytes() == pb {
            return Some(cached);
        }
        let plen = pb.len();
        let p0 = pb[0];
        for (idx, &p) in self.prefixes.iter().enumerate().skip(1) {
            let b = p.as_bytes();
            if b.len() == plen && b[0] == p0 && b == pb {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn intern(&mut self, prefix: &'a str) -> usize {
        if let Some(slot) = self.lookup(prefix) {
            return slot;
        }
        let slot = self.prefixes.len();
        self.prefixes.push(prefix);
        self.inscope.push(None);
        self.inscope_decl.push(None);
        self.rendered.push(None);
        if slot < 255 && !prefix.is_empty() {
            let h = prefix_hash(prefix.as_bytes());
            if self.lookup_cache[h] == 0xFF {
                self.lookup_cache[h] = slot as u8;
            }
        }
        self.update_mask_bit(slot);
        slot
    }

    #[inline(always)]
    fn update_mask_bit(&mut self, slot: usize) {
        if slot >= 64 {
            return;
        }
        let no_decl = if self.prefixes[slot] == "xml" {
            true
        } else {
            match self.inscope[slot] {
                Some(uri) => self.rendered[slot] == Some(uri),
                None => {
                    if slot == 0 {
                        !self.rendered[0].is_some_and(|u| !u.is_empty())
                    } else {
                        true
                    }
                }
            }
        };
        if no_decl {
            self.no_decl_mask |= 1u64 << slot;
        } else {
            self.no_decl_mask &= !(1u64 << slot);
        }
    }

    #[inline]
    fn push_inscope(&mut self, prefix: &'a str, uri: &'a str) {
        if prefix == "xml" {
            return;
        }
        let slot = self.intern(prefix);
        let new_val = if uri.is_empty() { None } else { Some(uri) };
        let new_decl = new_val.map(|u| format_ns_decl_bytes(prefix, u));
        let prev = self.inscope[slot];
        let prev_decl = std::mem::replace(&mut self.inscope_decl[slot], new_decl);
        self.inscope_undo.push((slot, prev, prev_decl));
        self.inscope[slot] = new_val;
        self.update_mask_bit(slot);
    }

    #[inline]
    fn pop_inscope(&mut self, mark: usize) {
        while self.inscope_undo.len() > mark {
            if let Some((slot, prev, prev_decl)) = self.inscope_undo.pop() {
                self.inscope[slot] = prev;
                self.inscope_decl[slot] = prev_decl;
                self.update_mask_bit(slot);
            }
        }
    }

    #[inline(always)]
    fn push_rendered(&mut self, slot: usize, uri: &'a str) {
        let prev = self.rendered[slot];
        self.rendered_undo.push((slot, prev));
        self.rendered[slot] = Some(uri);
        self.update_mask_bit(slot);
    }

    #[inline(always)]
    fn pop_rendered(&mut self, mark: usize) {
        while self.rendered_undo.len() > mark {
            if let Some((slot, prev)) = self.rendered_undo.pop() {
                self.rendered[slot] = prev;
                self.update_mask_bit(slot);
            }
        }
    }

    #[inline(always)]
    fn needed_decl(&self, slot: usize) -> Option<(&'a str, &'a str)> {
        if slot < 64 && (self.no_decl_mask & (1u64 << slot)) != 0 {
            return None;
        }
        if self.prefixes[slot] == "xml" {
            return None;
        }
        match self.inscope[slot] {
            Some(uri) => (self.rendered[slot] != Some(uri)).then_some((self.prefixes[slot], uri)),
            None if slot == 0 => self.rendered[0]
                .is_some_and(|u| !u.is_empty())
                .then_some(("", "")),
            None => None,
        }
    }

    #[inline(always)]
    fn decl_bytes(&self, slot: usize, uri: &str) -> &[u8] {
        if uri.is_empty() {
            b" xmlns=\"\""
        } else {
            self.inscope_decl[slot]
                .as_deref()
                .expect("pre-formatted decl present for non-empty inscope URI")
        }
    }
}

trait ChunkSink {
    type Error;
    fn emit_chunk(&mut self, chunk: &[u8]) -> Result<(), Self::Error>;
}

struct FnChunkSink<F, E>(F, std::marker::PhantomData<fn() -> E>);

impl<E, F: FnMut(&[u8]) -> Result<(), E>> ChunkSink for FnChunkSink<F, E> {
    type Error = E;
    #[inline(always)]
    fn emit_chunk(&mut self, chunk: &[u8]) -> Result<(), E> {
        (self.0)(chunk)
    }
}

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
            self.on_chunk.emit_chunk(&self.buf)?;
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

    #[inline(always)]
    fn push_bytes_streaming(&mut self, bytes: &[u8]) -> Result<(), S::Error> {
        if bytes.len() >= CHUNK_FLUSH_THRESHOLD {
            self.flush()?;
            self.on_chunk.emit_chunk(bytes)?;
        } else {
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
            pos += 1;
        }
        Ok(())
    }

    #[inline(always)]
    fn push_escaped_attr(&mut self, s: &str) {
        push_escaped_attr_vec(&mut self.buf, s);
    }

    #[inline]
    fn push_escaped_pi(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let mut last = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\r' {
                if i > last {
                    self.buf.extend_from_slice(&bytes[last..i]);
                }
                self.buf.extend_from_slice(b"&#xD;");
                last = i + 1;
            }
        }
        if last < bytes.len() {
            self.buf.extend_from_slice(&bytes[last..]);
        }
    }
}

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
    /// 512 KiB chunks without materializing `NodeKind` views or allocating a
    /// whole-document byte buffer.
    pub fn stream_c14n_chunks<E>(
        &self,
        opts: &C14nStreamOptions<'_>,
        on_chunk: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<C14nStreamResult, E> {
        let mut incl: Vec<&str> = Vec::with_capacity(opts.inclusive_prefixes.len());
        if opts.exclusive {
            for &p in opts.inclusive_prefixes {
                if p == "#default" {
                    incl.push("");
                } else if p != "xml" {
                    incl.push(p);
                }
            }
        }

        let mut id_first_bytes = [false; 256];
        for &name in opts.id_attrs {
            if let Some(&b) = name.as_bytes().first() {
                id_first_bytes[b as usize] = true;
            }
        }

        let mut seen_ids: HashSet<&str> = HashSet::new();
        let mut duplicate_id: Option<String> = None;
        for &id_val in opts.initial_ids {
            if !seen_ids.insert(id_val) && duplicate_id.is_none() {
                duplicate_id = Some(id_val.to_owned());
            }
        }

        let mut walker = C14nWalker {
            doc: self,
            exclusive: opts.exclusive,
            with_comments: opts.with_comments,
            include_top_level_misc: opts.include_top_level_misc,
            inclusive_prefixes: &incl,
            skip_node: opts.skip_node,
            skip_idx: opts.skip_node.map_or(IDX_NONE, |n| n.0 as u32),
            id_attrs: opts.id_attrs,
            track_ids: !opts.id_attrs.is_empty(),
            id_first_bytes,
            expected_root_id: opts.expected_root_id,
            seen_ids,
            root_elem: self.document_element(),
            root_ns_decls: Vec::new(),
            root_id_matched: false,
            root_has_xml_attrs: false,
            duplicate_id,
            ns: PrefixTable::new(),
            ns_decls_buf: Vec::with_capacity(16),
            attrs_buf: Vec::with_capacity(16),
            out: ChunkBuf::new(FnChunkSink(on_chunk, std::marker::PhantomData)),
        };

        match &self.storage {
            DocStorage::Compact(t) => walker.visit_compact_root(t, self.input)?,
            DocStorage::Mutable(_) => walker.visit_root()?,
        }
        walker.out.flush()?;

        Ok(C14nStreamResult {
            root_ns_decls: walker.root_ns_decls,
            root_id_matched: walker.root_id_matched,
            root_has_xml_attrs: walker.root_has_xml_attrs,
            duplicate_id: walker.duplicate_id,
        })
    }
}

struct C14nWalker<'a, 'doc, 'p, F> {
    doc: &'a Document<'doc>,
    exclusive: bool,
    with_comments: bool,
    include_top_level_misc: bool,
    inclusive_prefixes: &'p [&'p str],
    skip_node: Option<NodeId>,
    skip_idx: u32,
    id_attrs: &'p [&'p str],
    track_ids: bool,
    id_first_bytes: [bool; 256],
    expected_root_id: Option<&'p str>,
    seen_ids: HashSet<&'p str>,
    root_elem: Option<NodeId>,
    root_ns_decls: Vec<(String, String)>,
    root_id_matched: bool,
    root_has_xml_attrs: bool,
    duplicate_id: Option<String>,
    ns: PrefixTable<'a>,
    ns_decls_buf: Vec<(usize, &'a str, &'a str)>,
    attrs_buf: Vec<C14nAttr<'a>>,
    out: ChunkBuf<F>,
}

impl<'a, 'doc, 'p, F: ChunkSink> C14nWalker<'a, 'doc, 'p, F>
where
    'a: 'p,
{
    #[inline(always)]
    fn maybe_add_decl(&mut self, prefix: &str) {
        if prefix == "xml" {
            return;
        }
        let Some(slot) = self.ns.lookup(prefix) else {
            return;
        };
        if let Some((pfx, uri)) = self.ns.needed_decl(slot) {
            if !self.ns_decls_buf.iter().any(|&(s, _, _)| s == slot) {
                self.ns_decls_buf.push((slot, pfx, uri));
            }
        }
    }

    #[inline(always)]
    fn record_id_attr(&mut self, ns_uri: &str, attr_local: &str, value: &'a str, is_root: bool) {
        let is_id = if ns_uri.is_empty() {
            let b0 = attr_local.as_bytes().first().copied().unwrap_or(0);
            self.id_first_bytes[b0 as usize] && self.id_attrs.contains(&attr_local)
        } else if ns_uri == XML_NS {
            attr_local == "id"
        } else {
            false
        };
        if is_id {
            if is_root && self.expected_root_id == Some(value) {
                self.root_id_matched = true;
            }
            if !self.seen_ids.insert(value) && self.duplicate_id.is_none() {
                self.duplicate_id = Some(value.to_owned());
            }
        }
    }

    #[inline]
    fn collect_inclusive_decls(&mut self) {
        let count = self.ns.prefixes.len();
        if count > 64 || self.ns.no_decl_mask != u64::MAX {
            let mut pending = !self.ns.no_decl_mask;
            while pending != 0 {
                let slot = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                if slot < count {
                    if let Some((pfx, uri)) = self.ns.needed_decl(slot) {
                        self.ns_decls_buf.push((slot, pfx, uri));
                    }
                }
            }
            for slot in 64..count {
                if let Some((pfx, uri)) = self.ns.needed_decl(slot) {
                    self.ns_decls_buf.push((slot, pfx, uri));
                }
            }
        }
    }

    #[inline(always)]
    fn emit_ns_decls(&mut self) {
        if self.ns_decls_buf.is_empty() {
            return;
        }
        if self.ns_decls_buf.len() > 1 {
            self.ns_decls_buf.sort_unstable_by(|a, b| a.1.cmp(b.1));
        }
        for i in 0..self.ns_decls_buf.len() {
            let (slot, _pfx, uri) = self.ns_decls_buf[i];
            let decl = self.ns.decl_bytes(slot, uri);
            self.out.push_bytes(decl);
            self.ns.push_rendered(slot, uri);
        }
    }

    // =========================================================================
    // Direct CompactTree fast path (zero DocStorage dispatch, zero attr sorting
    // on 0/1-attr elements, single-byte `>` scan for unowned text)
    // =========================================================================

    fn visit_compact_root(
        &mut self,
        t: &'a CompactTree<'doc>,
        input: &'a str,
    ) -> Result<(), F::Error> {
        let mut seen_root_elem = false;
        let root_elem_idx = self.root_elem.map_or(IDX_NONE, |r| r.0 as u32);
        let mut cid = t.nodes[0].first_child;
        while cid != IDX_NONE {
            let n = t.nodes[cid as usize];
            let next = n.next_sibling;
            if cid == self.skip_idx {
                cid = next;
                continue;
            }
            match n.kind {
                KIND_ELEMENT => {
                    seen_root_elem = true;
                    self.visit_compact_element(t, input, cid, cid == root_elem_idx)?;
                }
                KIND_COMMENT if self.include_top_level_misc && self.with_comments => {
                    let text = t.text_str(n, input);
                    if seen_root_elem {
                        self.out.push_byte(b'\n');
                    }
                    self.out.push_bytes(b"<!--");
                    self.out.push_bytes(text.as_bytes());
                    self.out.push_bytes(b"-->");
                    if !seen_root_elem && root_elem_idx != IDX_NONE {
                        self.out.push_byte(b'\n');
                    }
                }
                KIND_PI if self.include_top_level_misc => {
                    let target = t.pi_target_str(n, input);
                    let data = t.pi_data_str(n, input);
                    if seen_root_elem {
                        self.out.push_byte(b'\n');
                    }
                    self.out.push_bytes(b"<?");
                    self.out.push_bytes(target.as_bytes());
                    if let Some(v) = data {
                        if !v.is_empty() {
                            self.out.push_byte(b' ');
                            self.out.push_escaped_pi(v);
                        }
                    }
                    self.out.push_bytes(b"?>");
                    if !seen_root_elem && root_elem_idx != IDX_NONE {
                        self.out.push_byte(b'\n');
                    }
                }
                _ => {}
            }
            cid = next;
        }
        Ok(())
    }

    fn visit_compact_element(
        &mut self,
        t: &'a CompactTree<'doc>,
        input: &'a str,
        idx: u32,
        is_root: bool,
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
                if is_root {
                    self.root_ns_decls.push((pfx.to_owned(), uri.to_owned()));
                }
                self.ns.push_inscope(pfx, uri);
            }
        }

        let raw_name = t.elem_raw_name(n, input);
        let colon = n.elem_colon_off();
        let elem_prefix = if colon == COLON_NONE {
            ""
        } else {
            &raw_name[..colon as usize]
        };

        let attr_len = n.elem_attr_len();
        let rendered_mark = self.ns.rendered_undo.len();

        if attr_len == 0 {
            // Ultra-fast path: 0 attributes (50%+ of SAML elements)
            self.ns_decls_buf.clear();
            if self.exclusive {
                self.maybe_add_decl(elem_prefix);
                for &p in self.inclusive_prefixes {
                    self.maybe_add_decl(p);
                }
            } else {
                self.collect_inclusive_decls();
            }

            self.out.push_byte(b'<');
            self.out.push_bytes(raw_name.as_bytes());
            self.emit_ns_decls();
            self.out.push_byte(b'>');
        } else if attr_len == 1 {
            // Fast path: 1 attribute (no sorting or Vec push needed!)
            let a = t.attrs[n.elem_attr_start()];
            let ns_id = a.ns_id();
            let ns_uri = if ns_id == NS_NONE {
                ""
            } else {
                t.namespaces[ns_id as usize].as_ref()
            };
            let a_raw = a.raw_name_in(input, owned);
            let a_colon = a.colon_off();
            let a_local = if a_colon == ATTR_COLON_NONE {
                a_raw
            } else {
                &a_raw[a_colon as usize + 1..]
            };
            let a_val = a.value_str(input, owned);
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

            if self.track_ids {
                self.record_id_attr(ns_uri, a_local, a_val, is_root);
            }

            self.ns_decls_buf.clear();
            if self.exclusive {
                self.maybe_add_decl(elem_prefix);
                if let Some(p) = a_pfx {
                    if p != "xml" {
                        self.maybe_add_decl(p);
                    }
                }
                for &p in self.inclusive_prefixes {
                    self.maybe_add_decl(p);
                }
            } else {
                self.collect_inclusive_decls();
            }

            self.out.push_byte(b'<');
            self.out.push_bytes(raw_name.as_bytes());
            self.emit_ns_decls();
            self.out.push_byte(b' ');
            if let Some(p) = a_pfx {
                self.out.push_bytes(p.as_bytes());
                self.out.push_byte(b':');
            }
            self.out.push_bytes(a_local.as_bytes());
            self.out.push_bytes(b"=\"");
            self.out.push_escaped_attr(a_val);
            self.out.push_bytes(b"\">");
        } else {
            // General path: >= 2 attributes
            self.ns_decls_buf.clear();
            self.attrs_buf.clear();

            for &a in t.elem_attrs(n) {
                let ns_id = a.ns_id();
                let ns_uri = if ns_id == NS_NONE {
                    ""
                } else {
                    t.namespaces[ns_id as usize].as_ref()
                };
                let a_raw = a.raw_name_in(input, owned);
                let a_colon = a.colon_off();
                let a_local = if a_colon == ATTR_COLON_NONE {
                    a_raw
                } else {
                    &a_raw[a_colon as usize + 1..]
                };
                let a_val = a.value_str(input, owned);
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

                if self.track_ids {
                    self.record_id_attr(ns_uri, a_local, a_val, is_root);
                }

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
                for &p in self.inclusive_prefixes {
                    self.maybe_add_decl(p);
                }
            } else {
                self.collect_inclusive_decls();
            }

            sort_attrs(&mut self.attrs_buf);

            self.out.push_byte(b'<');
            self.out.push_bytes(raw_name.as_bytes());
            self.emit_ns_decls();

            for i in 0..self.attrs_buf.len() {
                let attr = self.attrs_buf[i];
                self.out.push_byte(b' ');
                if let Some(p) = attr.prefix {
                    self.out.push_bytes(p.as_bytes());
                    self.out.push_byte(b':');
                }
                self.out.push_bytes(attr.local_name.as_bytes());
                self.out.push_bytes(b"=\"");
                self.out.push_escaped_attr(attr.value);
                self.out.push_byte(b'"');
            }
            self.out.push_byte(b'>');
        }

        // Visit children directly through `t.nodes` in a single streaming pass
        // so downstream consumers (e.g. hardware SHA-NI hashing on a dedicated
        // thread) overlap 100% with C14N with zero intermediate buffering.
        let mut res = Ok(());
        let mut cid = n.first_child;
        while cid != IDX_NONE {
            let cn = t.nodes[cid as usize];
            let next = cn.next_sibling;
            if cid == self.skip_idx {
                cid = next;
                continue;
            }
            if let Err(e) = self.visit_compact_child(t, input, cid, cn) {
                res = Err(e);
                break;
            }
            cid = next;
        }

        self.ns.pop_rendered(rendered_mark);
        self.ns.pop_inscope(inscope_mark);
        res?;

        // Close tag
        self.out.push_bytes(b"</");
        self.out.push_bytes(raw_name.as_bytes());
        self.out.push_byte(b'>');
        self.out.maybe_flush()?;
        Ok(())
    }

    #[inline(always)]
    fn visit_compact_child(
        &mut self,
        t: &'a CompactTree<'doc>,
        input: &'a str,
        cid: u32,
        cn: crate::compact::CompactNode,
    ) -> Result<(), F::Error> {
        match cn.kind {
            KIND_ELEMENT => self.visit_compact_element(t, input, cid, false),
            KIND_TEXT => {
                let text = t.text_str(cn, input);
                if (cn.flags & FLAG_OWNED_STR) == 0 {
                    self.out.push_unowned_text(text)
                } else {
                    self.out.push_escaped_text(text)
                }
            }
            KIND_CDATA => {
                let text = t.text_str(cn, input);
                self.out.push_escaped_text(text)
            }
            KIND_COMMENT if self.with_comments => {
                let text = t.text_str(cn, input);
                self.out.push_bytes(b"<!--");
                self.out.push_bytes_streaming(text.as_bytes())?;
                self.out.push_bytes(b"-->");
                Ok(())
            }
            KIND_PI => {
                let target = t.pi_target_str(cn, input);
                let data = t.pi_data_str(cn, input);
                self.out.push_bytes(b"<?");
                self.out.push_bytes(target.as_bytes());
                if let Some(v) = data {
                    if !v.is_empty() {
                        self.out.push_byte(b' ');
                        self.out.push_escaped_pi(v);
                    }
                }
                self.out.push_bytes(b"?>");
                Ok(())
            }
            _ => Ok(()),
        }
    }

    // =========================================================================
    // Generic Mutable-arena path
    // =========================================================================

    fn visit_root(&mut self) -> Result<(), F::Error> {
        let mut seen_root_elem = false;
        let root_id = self.doc.root();
        let mut child = self.doc.first_child(root_id);
        while let Some(cid) = child {
            let next = self.doc.next_sibling(cid);
            if self.skip_node == Some(cid) {
                child = next;
                continue;
            }
            match self.doc.node_kind_tag_of(cid) {
                Some(NodeKindTag::Element) => {
                    seen_root_elem = true;
                    self.visit_element(cid, Some(cid) == self.root_elem)?;
                }
                Some(NodeKindTag::Comment) if self.include_top_level_misc && self.with_comments => {
                    if let Some(text) = self.doc.comment_text(cid) {
                        if seen_root_elem {
                            self.out.push_byte(b'\n');
                        }
                        self.out.push_bytes(b"<!--");
                        self.out.push_bytes(text.as_bytes());
                        self.out.push_bytes(b"-->");
                        if !seen_root_elem && self.root_elem.is_some() {
                            self.out.push_byte(b'\n');
                        }
                    }
                }
                Some(NodeKindTag::ProcessingInstruction) if self.include_top_level_misc => {
                    if let Some((target, data)) = self.doc.pi_parts(cid) {
                        if seen_root_elem {
                            self.out.push_byte(b'\n');
                        }
                        self.out.push_bytes(b"<?");
                        self.out.push_bytes(target.as_bytes());
                        if let Some(v) = data {
                            if !v.is_empty() {
                                self.out.push_byte(b' ');
                                self.out.push_escaped_pi(v);
                            }
                        }
                        self.out.push_bytes(b"?>");
                        if !seen_root_elem && self.root_elem.is_some() {
                            self.out.push_byte(b'\n');
                        }
                    }
                }
                _ => {}
            }
            child = next;
        }
        Ok(())
    }

    fn visit_element(&mut self, id: NodeId, is_root: bool) -> Result<(), F::Error> {
        let inscope_mark = self.ns.inscope_undo.len();
        if self.doc.has_own_ns_decls(id) {
            self.doc.for_each_ns_decl(id, |pfx, uri| {
                if is_root {
                    self.root_ns_decls.push((pfx.to_owned(), uri.to_owned()));
                }
                self.ns.push_inscope(pfx, uri);
            });
        }

        let Some((_, elem_prefix, local_name)) = self.doc.element_qname_parts(id) else {
            self.ns.pop_inscope(inscope_mark);
            return Ok(());
        };

        self.ns_decls_buf.clear();
        self.attrs_buf.clear();

        if self.doc.has_attributes(id) {
            let track_ids = self.track_ids;
            let id_attrs = self.id_attrs;
            let id_first_bytes = &self.id_first_bytes;
            let expected_root_id = self.expected_root_id;
            self.doc
                .for_each_attribute_full(id, |ns_uri, prefix, attr_local, value| {
                    let effective_prefix = if let Some(uri) = ns_uri {
                        if uri == XML_NS {
                            if is_root {
                                self.root_has_xml_attrs = true;
                            }
                            Some("xml")
                        } else {
                            prefix.filter(|p| !p.is_empty())
                        }
                    } else {
                        None
                    };

                    if track_ids {
                        let is_id = match ns_uri {
                            None => {
                                let b0 = attr_local.as_bytes().first().copied().unwrap_or(0);
                                id_first_bytes[b0 as usize] && id_attrs.contains(&attr_local)
                            }
                            Some(XML_NS) => attr_local == "id",
                            Some(_) => false,
                        };
                        if is_id {
                            if is_root && expected_root_id == Some(value) {
                                self.root_id_matched = true;
                            }
                            if !self.seen_ids.insert(value) && self.duplicate_id.is_none() {
                                self.duplicate_id = Some(value.to_owned());
                            }
                        }
                    }

                    self.attrs_buf.push(C14nAttr {
                        ns_uri: ns_uri.unwrap_or(""),
                        prefix: effective_prefix,
                        local_name: attr_local,
                        value,
                    });
                });
        }

        if self.exclusive {
            self.maybe_add_decl(elem_prefix.unwrap_or(""));
            for i in 0..self.attrs_buf.len() {
                if let Some(p) = self.attrs_buf[i].prefix {
                    if p != "xml" {
                        self.maybe_add_decl(p);
                    }
                }
            }
            for &p in self.inclusive_prefixes {
                self.maybe_add_decl(p);
            }
        } else {
            self.collect_inclusive_decls();
        }

        sort_attrs(&mut self.attrs_buf);

        // Emit start tag
        self.out.push_byte(b'<');
        if let Some(p) = elem_prefix {
            self.out.push_bytes(p.as_bytes());
            self.out.push_byte(b':');
        }
        self.out.push_bytes(local_name.as_bytes());

        let rendered_mark = self.ns.rendered_undo.len();
        self.emit_ns_decls();

        for i in 0..self.attrs_buf.len() {
            let attr = self.attrs_buf[i];
            self.out.push_byte(b' ');
            if let Some(p) = attr.prefix {
                self.out.push_bytes(p.as_bytes());
                self.out.push_byte(b':');
            }
            self.out.push_bytes(attr.local_name.as_bytes());
            self.out.push_bytes(b"=\"");
            self.out.push_escaped_attr(attr.value);
            self.out.push_byte(b'"');
        }
        self.out.push_byte(b'>');

        // Visit children
        let mut res = Ok(());
        let mut child = self.doc.first_child(id);
        while let Some(cid) = child {
            let next = self.doc.next_sibling(cid);
            if self.skip_node == Some(cid) {
                child = next;
                continue;
            }
            match self.doc.node_kind_tag_of(cid) {
                Some(NodeKindTag::Element) => {
                    if let Err(e) = self.visit_element(cid, false) {
                        res = Err(e);
                        break;
                    }
                }
                Some(NodeKindTag::Text) | Some(NodeKindTag::CData) => {
                    if let Some(text) = self.doc.text_content(cid) {
                        if let Err(e) = self.out.push_escaped_text(text) {
                            res = Err(e);
                            break;
                        }
                    }
                }
                Some(NodeKindTag::Comment) if self.with_comments => {
                    if let Some(text) = self.doc.comment_text(cid) {
                        self.out.push_bytes(b"<!--");
                        if let Err(e) = self.out.push_bytes_streaming(text.as_bytes()) {
                            res = Err(e);
                            break;
                        }
                        self.out.push_bytes(b"-->");
                    }
                }
                Some(NodeKindTag::ProcessingInstruction) => {
                    if let Some((target, data)) = self.doc.pi_parts(cid) {
                        self.out.push_bytes(b"<?");
                        self.out.push_bytes(target.as_bytes());
                        if let Some(v) = data {
                            if !v.is_empty() {
                                self.out.push_byte(b' ');
                                self.out.push_escaped_pi(v);
                            }
                        }
                        self.out.push_bytes(b"?>");
                    }
                }
                _ => {}
            }
            child = next;
        }

        self.ns.pop_rendered(rendered_mark);
        self.ns.pop_inscope(inscope_mark);
        res?;

        // Close tag
        self.out.push_bytes(b"</");
        if let Some(p) = elem_prefix {
            self.out.push_bytes(p.as_bytes());
            self.out.push_byte(b':');
        }
        self.out.push_bytes(local_name.as_bytes());
        self.out.push_byte(b'>');
        self.out.maybe_flush()?;
        Ok(())
    }
}
