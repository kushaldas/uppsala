#![no_main]
//! End-to-end differential and property fuzzer for `Document::stream_c14n_chunks`
//! (Inclusive and Exclusive Canonical XML 1.0 over compact and mutable DOMs).
//!
//! Drives three input families from fuzz bytes:
//!   0. Parsed XML documents (compact vs. promoted-mutable differential parity,
//!      DTD rejection, `skip_node` including `> u32::MAX` handles, and options).
//!   1. Hostile programmatic mutable DOMs (invalid NCNames, prefix-only QNames,
//!      XML-forbidden chars in text/attrs/NS URIs/IDs/comments/PIs, markup
//!      injection attempts, duplicate attrs/prefixes, reserved bindings).
//!   2. Compact subtree imports (`import_subtree_prepend`,
//!      `import_subtree_with_ns`) and `create_compact_root_element`, compared
//!      against promoted-mutable clones.
//!
//! Universal oracles asserted on every `Ok` result:
//!   - Every delivered chunk is `<= 256 KiB`.
//!   - Emitted bytes are valid UTF-8 containing only legal XML 1.0 `Char`s.
//!   - When the document element is not skipped, the canonical output reparses
//!     cleanly via `uppsala::parse`.
//!   - One-pass fixpoint: re-canonicalizing the reparsed document yields
//!     byte-identical output and matching `root_id_matched` / `duplicate_id`.
//!   - Compact vs. mutable parity: promoting a compact tree to `Mutable`
//!     produces identical canonical bytes, metadata, and error variants.
use arbitrary::Unstructured;
use libfuzzer_sys::fuzz_target;
use std::borrow::Cow;
use uppsala::{
    parse, Attribute, C14nStreamError, C14nStreamOptions, C14nStreamResult, Document, NodeId, QName,
};

const CHUNK_CAPACITY: usize = 256 * 1024;
const MAX_DEPTH: u32 = 8;
const MAX_NODES: u32 = 120;

const HOSTILE_NAMES: &[&str] = &[
    "",
    "a",
    "b",
    "p",
    "q",
    "z",
    "xml",
    "xmlns",
    "xmlns_",
    "_",
    "__1",
    "ID",
    "id",
    "a:b",
    ":lead",
    "trail:",
    "bad attr",
    "p=\"x\" y",
    "a\0b",
];

const HOSTILE_URIS: &[&str] = &[
    "",
    "urn:a",
    "urn:b",
    "urn:x\0",
    "urn:x\u{FFFE}",
    "urn:x\u{FFFD}",
    "urn:xa",
    "relative",
    "http://www.w3.org/XML/1998/namespace",
    "http://www.w3.org/2000/xmlns/",
];

const HOSTILE_VALUES: &[&str] = &[
    "",
    "v",
    "id-1",
    "id\0",
    "id\u{FFFD}",
    "id\u{FFFE}",
    "a\rb\n\tc",
    "a<>&\"'b",
    "--> <injected/> <!--",
    "?> <injected/> <?p",
    "]]> <injected/>",
    "a--b-",
];

fn is_xml_char(c: char) -> bool {
    matches!(
        c as u32,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

fn pick_str(u: &mut Unstructured<'_>, table: &[&'static str]) -> String {
    if u.arbitrary().unwrap_or(true) {
        let idx = u.int_in_range(0..=table.len() - 1).unwrap_or(0);
        table[idx].to_owned()
    } else {
        u.arbitrary().unwrap_or_default()
    }
}

fn pick_qname(u: &mut Unstructured<'_>) -> QName<'static> {
    let local = pick_str(u, HOSTILE_NAMES);
    match u.int_in_range(0u8..=3).unwrap_or(0) {
        0 => QName::local(local),
        1 => QName {
            prefix: Some(pick_str(u, HOSTILE_NAMES).into()),
            namespace_uri: None,
            local_name: local.into(),
        },
        2 => QName {
            prefix: None,
            namespace_uri: Some(pick_str(u, HOSTILE_URIS).into()),
            local_name: local.into(),
        },
        _ => QName::full(pick_str(u, HOSTILE_NAMES), pick_str(u, HOSTILE_URIS), local),
    }
}

struct OwnedOpts {
    exclusive: bool,
    with_comments: bool,
    include_top_level_misc: bool,
    inclusive_prefixes: Vec<String>,
    id_attrs: Vec<String>,
    initial_ids: Vec<String>,
    expected_root_id: Option<String>,
}

impl OwnedOpts {
    fn from_unstructured(u: &mut Unstructured<'_>) -> Self {
        let exclusive = u.arbitrary().unwrap_or(false);
        let with_comments = u.arbitrary().unwrap_or(false);
        let include_top_level_misc = u.arbitrary().unwrap_or(true);

        let n_incl = u.int_in_range(0usize..=4).unwrap_or(0);
        let mut inclusive_prefixes = Vec::with_capacity(n_incl);
        for _ in 0..n_incl {
            if u.arbitrary().unwrap_or(false) {
                inclusive_prefixes.push("#default".to_owned());
            } else {
                inclusive_prefixes.push(pick_str(u, HOSTILE_NAMES));
            }
        }

        let id_attrs = match u.int_in_range(0u8..=3).unwrap_or(0) {
            0 => Vec::new(),
            1 => vec!["ID".to_owned()],
            2 => vec!["id".to_owned(), "ID".to_owned()],
            _ => vec![pick_str(u, HOSTILE_NAMES)],
        };

        let n_init = u.int_in_range(0usize..=3).unwrap_or(0);
        let mut initial_ids = Vec::with_capacity(n_init);
        for _ in 0..n_init {
            initial_ids.push(pick_str(u, HOSTILE_VALUES));
        }

        let expected_root_id = if u.arbitrary().unwrap_or(false) {
            Some(pick_str(u, HOSTILE_VALUES))
        } else {
            None
        };

        Self {
            exclusive,
            with_comments,
            include_top_level_misc,
            inclusive_prefixes,
            id_attrs,
            initial_ids,
            expected_root_id,
        }
    }

    fn as_stream_opts<'a>(
        &'a self,
        incl_refs: &'a [&'a str],
        id_refs: &'a [&'a str],
        init_refs: &'a [&'a str],
        skip_node: Option<NodeId>,
    ) -> C14nStreamOptions<'a> {
        C14nStreamOptions {
            exclusive: self.exclusive,
            with_comments: self.with_comments,
            include_top_level_misc: self.include_top_level_misc,
            inclusive_prefixes: incl_refs,
            skip_node,
            id_attrs: id_refs,
            initial_ids: init_refs,
            expected_root_id: self.expected_root_id.as_deref(),
        }
    }
}

fn run_c14n(
    doc: &Document<'_>,
    opts: &C14nStreamOptions<'_>,
) -> Result<(String, C14nStreamResult), C14nStreamError<()>> {
    let mut out = Vec::new();
    let res = doc.stream_c14n_chunks(opts, |chunk| -> Result<(), ()> {
        assert!(
            chunk.len() <= CHUNK_CAPACITY,
            "chunk exceeded CHUNK_CAPACITY: {} > {}",
            chunk.len(),
            CHUNK_CAPACITY
        );
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    let s = String::from_utf8(out).expect("C14N output must be valid UTF-8");
    assert!(
        s.chars().all(is_xml_char),
        "C14N output contains forbidden XML 1.0 character: {s:?}"
    );
    Ok((s, res))
}

fn assert_result_eq(
    a: &Result<(String, C14nStreamResult), C14nStreamError<()>>,
    b: &Result<(String, C14nStreamResult), C14nStreamError<()>>,
    ctx: &str,
) {
    match (a, b) {
        (Ok((sa, ra)), Ok((sb, rb))) => {
            assert_eq!(sa, sb, "{ctx}: canonical bytes diverged");
            assert_eq!(
                ra.root_ns_decls, rb.root_ns_decls,
                "{ctx}: root_ns_decls diverged"
            );
            assert_eq!(
                ra.root_id_matched, rb.root_id_matched,
                "{ctx}: root_id_matched diverged"
            );
            assert_eq!(
                ra.root_has_xml_attrs, rb.root_has_xml_attrs,
                "{ctx}: root_has_xml_attrs diverged"
            );
            assert_eq!(
                ra.duplicate_id, rb.duplicate_id,
                "{ctx}: duplicate_id diverged"
            );
        }
        (Err(ea), Err(eb)) => {
            assert_eq!(ea, eb, "{ctx}: error variants diverged");
        }
        _ => panic!("{ctx}: Ok vs Err divergence: a={a:?}, b={b:?}"),
    }
}

fn assert_parse_and_fixpoint(
    out: &str,
    first_res: &C14nStreamResult,
    owned_opts: &OwnedOpts,
    incl_refs: &[&str],
    id_refs: &[&str],
    init_refs: &[&str],
    check_metadata: bool,
) {
    let reparsed = parse(out).unwrap_or_else(|e| {
        panic!("C14N output failed to reparse: {e}\noutput: {out:?}");
    });
    let re_opts = owned_opts.as_stream_opts(incl_refs, id_refs, init_refs, None);
    let (second, second_res) = run_c14n(&reparsed, &re_opts).unwrap_or_else(|e| {
        panic!("reparsed C14N output failed second canonicalization: {e:?}\noutput: {out:?}");
    });
    assert_eq!(
        out, second,
        "C14N output is not a one-pass fixpoint:\nfirst:  {out:?}\nsecond: {second:?}"
    );
    if check_metadata {
        assert_eq!(
            first_res.root_id_matched, second_res.root_id_matched,
            "root_id_matched diverged on reparsed fixpoint for {out:?}"
        );
        assert_eq!(
            first_res.duplicate_id, second_res.duplicate_id,
            "duplicate_id diverged on reparsed fixpoint for {out:?}"
        );
    }
}

fn live_nodes(doc: &Document<'_>, cap: usize) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack = vec![doc.root()];
    while let Some(id) = stack.pop() {
        if out.len() >= cap {
            break;
        }
        out.push(id);
        let mut c = doc.first_child(id);
        while let Some(cid) = c {
            stack.push(cid);
            c = doc.next_sibling(cid);
        }
    }
    out
}

fn pick_skip_node(doc: &Document<'_>, u: &mut Unstructured<'_>) -> (Option<NodeId>, bool) {
    let root_elem = doc.document_element();
    match u.int_in_range(0u8..=5).unwrap_or(0) {
        0 | 1 => (None, false),
        2 => (Some(doc.root()), true),
        3 => (root_elem, root_elem.is_some()),
        4 => {
            let nodes = live_nodes(doc, 64);
            let idx = u.int_in_range(0..=nodes.len() - 1).unwrap_or(0);
            let chosen = nodes[idx];
            let skips_doc_elem = chosen == doc.root() || Some(chosen) == root_elem;
            (Some(chosen), skips_doc_elem)
        }
        _ => {
            // Deliberately test out-of-range 64-bit NodeId handles that used
            // to truncate `as u32` on the compact path.
            #[cfg(target_pointer_width = "64")]
            {
                let raw = match u.int_in_range(0u8..=2).unwrap_or(0) {
                    0 => (1usize << 32) + 1,
                    1 => (1usize << 32) + 2,
                    _ => usize::MAX,
                };
                (Some(NodeId::new(raw)), false)
            }
            #[cfg(not(target_pointer_width = "64"))]
            {
                (Some(NodeId::new(usize::MAX)), false)
            }
        }
    }
}

fn verify_compact_vs_mutable(doc: &Document<'_>, u: &mut Unstructured<'_>, ctx: &str) {
    let owned_opts = OwnedOpts::from_unstructured(u);
    let incl_refs: Vec<&str> = owned_opts
        .inclusive_prefixes
        .iter()
        .map(String::as_str)
        .collect();
    let id_refs: Vec<&str> = owned_opts.id_attrs.iter().map(String::as_str).collect();
    let init_refs: Vec<&str> = owned_opts.initial_ids.iter().map(String::as_str).collect();
    let (skip_node, skips_doc_elem) = pick_skip_node(doc, u);
    let opts = owned_opts.as_stream_opts(&incl_refs, &id_refs, &init_refs, skip_node);

    let mut mutable = doc.clone();
    if let Some(root_el) = mutable.document_element() {
        let _ = mutable.element_mut(root_el);
    }

    let compact_res = run_c14n(doc, &opts);
    let mutable_res = run_c14n(&mutable, &opts);

    if doc.doctype.is_some() {
        assert!(
            matches!(compact_res, Err(C14nStreamError::UnsupportedDtd)),
            "{ctx}: compact must reject DOCTYPE, got {compact_res:?}"
        );
        assert!(
            matches!(mutable_res, Err(C14nStreamError::UnsupportedDtd)),
            "{ctx}: mutable must reject DOCTYPE, got {mutable_res:?}"
        );
        return;
    }

    assert_result_eq(&compact_res, &mutable_res, ctx);

    if let Ok((ref out, ref res)) = compact_res {
        if !skips_doc_elem && doc.document_element().is_some() {
            assert_parse_and_fixpoint(
                out,
                res,
                &owned_opts,
                &incl_refs,
                &id_refs,
                &init_refs,
                skip_node.is_none(),
            );
        }
    }
}

fn build_elem_children(
    doc: &mut Document<'static>,
    parent: NodeId,
    u: &mut Unstructured<'_>,
    budget: &mut u32,
    depth: u32,
) {
    while *budget > 0 && !u.is_empty() {
        *budget -= 1;
        match u.int_in_range(0u8..=5).unwrap_or(5) {
            0 if depth < MAX_DEPTH => {
                let el = doc.create_element(pick_qname(u));
                if let Some(e) = doc.element_mut(el) {
                    let n_decls = u.int_in_range(0u8..=4).unwrap_or(0);
                    for _ in 0..n_decls {
                        e.namespace_declarations.push((
                            pick_str(u, HOSTILE_NAMES).into(),
                            pick_str(u, HOSTILE_URIS).into(),
                        ));
                    }
                    let n_attrs = u.int_in_range(0u8..=5).unwrap_or(0);
                    for _ in 0..n_attrs {
                        e.attributes.push(Attribute {
                            name: pick_qname(u),
                            value: pick_str(u, HOSTILE_VALUES).into(),
                        });
                    }
                }
                doc.append_child(parent, el);
                build_elem_children(doc, el, u, budget, depth + 1);
            }
            1 => {
                let n = doc.create_text(pick_str(u, HOSTILE_VALUES));
                doc.append_child(parent, n);
            }
            2 => {
                let n = doc.create_cdata(pick_str(u, HOSTILE_VALUES));
                doc.append_child(parent, n);
            }
            3 => {
                let n = doc.create_comment(pick_str(u, HOSTILE_VALUES));
                doc.append_child(parent, n);
            }
            4 => {
                let tgt = pick_str(u, HOSTILE_NAMES);
                let data: Option<Cow<'static, str>> = if u.arbitrary().unwrap_or(true) {
                    Some(Cow::Owned(pick_str(u, HOSTILE_VALUES)))
                } else {
                    None
                };
                let n = doc.create_processing_instruction(tgt, data);
                doc.append_child(parent, n);
            }
            _ => break,
        }
    }
}

fn fuzz_parsed(u: &mut Unstructured<'_>) {
    let xml: String = u.arbitrary().unwrap_or_default();
    let Ok(doc) = parse(&xml) else {
        return;
    };
    verify_compact_vs_mutable(&doc, u, "parsed");
}

fn fuzz_programmatic_mutable(u: &mut Unstructured<'_>) {
    let mut doc = Document::new();
    let doc_root = doc.root();

    // Optional top-level comments/PIs before the document element.
    if u.arbitrary().unwrap_or(false) {
        let c = doc.create_comment(pick_str(u, HOSTILE_VALUES));
        doc.append_child(doc_root, c);
    }
    if u.arbitrary().unwrap_or(false) {
        let p = doc.create_processing_instruction(
            pick_str(u, HOSTILE_NAMES),
            Some(Cow::Owned(pick_str(u, HOSTILE_VALUES))),
        );
        doc.append_child(doc_root, p);
    }

    let root_el = doc.create_element(pick_qname(u));
    if let Some(e) = doc.element_mut(root_el) {
        let n_decls = u.int_in_range(0u8..=5).unwrap_or(0);
        for _ in 0..n_decls {
            e.namespace_declarations.push((
                pick_str(u, HOSTILE_NAMES).into(),
                pick_str(u, HOSTILE_URIS).into(),
            ));
        }
        let n_attrs = u.int_in_range(0u8..=6).unwrap_or(0);
        for _ in 0..n_attrs {
            e.attributes.push(Attribute {
                name: pick_qname(u),
                value: pick_str(u, HOSTILE_VALUES).into(),
            });
        }
    }
    doc.append_child(doc_root, root_el);

    let mut budget = MAX_NODES;
    build_elem_children(&mut doc, root_el, u, &mut budget, 1);

    // Optional top-level comment/PI after the document element.
    if u.arbitrary().unwrap_or(false) {
        let c = doc.create_comment(pick_str(u, HOSTILE_VALUES));
        doc.append_child(doc_root, c);
    }

    let owned_opts = OwnedOpts::from_unstructured(u);
    let incl_refs: Vec<&str> = owned_opts
        .inclusive_prefixes
        .iter()
        .map(String::as_str)
        .collect();
    let id_refs: Vec<&str> = owned_opts.id_attrs.iter().map(String::as_str).collect();
    let init_refs: Vec<&str> = owned_opts.initial_ids.iter().map(String::as_str).collect();
    let (skip_node, skips_doc_elem) = pick_skip_node(&doc, u);
    let opts = owned_opts.as_stream_opts(&incl_refs, &id_refs, &init_refs, skip_node);

    if let Ok((ref out, ref res)) = run_c14n(&doc, &opts) {
        if !skips_doc_elem {
            assert_parse_and_fixpoint(
                out,
                res,
                &owned_opts,
                &incl_refs,
                &id_refs,
                &init_refs,
                skip_node.is_none(),
            );
        }
    }
}

fn fuzz_compact_import_and_ctor(u: &mut Unstructured<'_>) {
    if u.arbitrary().unwrap_or(false) {
        let local = pick_str(u, HOSTILE_NAMES);
        let ns_uri = if u.arbitrary().unwrap_or(true) {
            Some(pick_str(u, HOSTILE_URIS))
        } else {
            None
        };
        let pfx = if u.arbitrary().unwrap_or(true) {
            Some(pick_str(u, HOSTILE_NAMES))
        } else {
            None
        };
        let n_decls = u.int_in_range(0usize..=4).unwrap_or(0);
        let decls_owned: Vec<(String, String)> = (0..n_decls)
            .map(|_| (pick_str(u, HOSTILE_NAMES), pick_str(u, HOSTILE_URIS)))
            .collect();
        let decl_refs: Vec<(&str, &str)> = decls_owned
            .iter()
            .map(|(p, uri)| (p.as_str(), uri.as_str()))
            .collect();
        let doc = Document::create_compact_root_element(
            &local,
            ns_uri.as_deref(),
            pfx.as_deref(),
            &decl_refs,
        );
        verify_compact_vs_mutable(&doc, u, "create_compact_root_element");
        return;
    }

    let dst_xml: String = u.arbitrary().unwrap_or_default();
    let src_xml: String = u.arbitrary().unwrap_or_default();
    let (Ok(mut dst), Ok(src)) = (parse(&dst_xml), parse(&src_xml)) else {
        return;
    };
    if dst.doctype.is_some() || src.doctype.is_some() {
        return;
    }
    let dst_elems: Vec<NodeId> = live_nodes(&dst, 32)
        .into_iter()
        .filter(|&id| dst.element(id).is_some())
        .collect();
    let src_elems: Vec<NodeId> = live_nodes(&src, 32)
        .into_iter()
        .filter(|&id| src.element(id).is_some())
        .collect();
    if dst_elems.is_empty() || src_elems.is_empty() {
        return;
    }
    let dst_parent = dst_elems[u.int_in_range(0..=dst_elems.len() - 1).unwrap_or(0)];
    let src_sub = src_elems[u.int_in_range(0..=src_elems.len() - 1).unwrap_or(0)];

    match u.int_in_range(0u8..=2).unwrap_or(0) {
        0 => {
            let _ = dst.import_subtree_prepend(&src, src_sub, dst_parent);
        }
        1 => {
            let _ = dst.import_subtree_with_ns(&src, src_sub, true, Some(dst_parent));
        }
        _ => {
            let _ = dst.import_subtree_with_ns(&src, src_sub, false, Some(dst_parent));
        }
    }
    verify_compact_vs_mutable(&dst, u, "compact_import");
}

fuzz_target!(|data: &[u8]| {
    let mut u = Unstructured::new(data);
    match u.int_in_range(0u8..=2).unwrap_or(0) {
        0 => fuzz_parsed(&mut u),
        1 => fuzz_programmatic_mutable(&mut u),
        _ => fuzz_compact_import_and_ctor(&mut u),
    }
});
