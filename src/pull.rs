//! Pull-based XML event parser and the shared tokenizer behind it.
//!
//! The module has three layers:
//!
//! 1. `Tokenizer` (crate-private): the prolog/content/trailing state machine,
//!    start-tag scanning with namespace checks and QName resolution, text-run
//!    scanning, and the open-element stack. It is driven one syntactic unit at
//!    a time and reports each unit to a `TokenSink`.
//! 2. [`PullParser`] (public): drives the tokenizer with a sink that turns
//!    tokens into [`PullEvent`]s, buffered so one tag can yield several events
//!    (namespace bindings, self-closing elements).
//! 3. `DomSink` (crate-private): a sink that allocates arena nodes directly.
//!    [`Parser::parse`](crate::Parser::parse) uses it, so the DOM path never
//!    materializes a `PullEvent`. [`document_from_pull`](crate::pull::document_from_pull)
//!    remains the explicit
//!    event-stream-to-DOM path used by the differential tests.
//!
//! Both sinks share one tokenizer, so well-formedness checks, namespace rules,
//! entity-expansion budgets, and depth limits have a single implementation.
//! See ADR 0019 for why the DOM path does not consume events.

use std::borrow::Cow;
use std::collections::VecDeque;

use crate::dom::{
    Attribute, Document, NodeId, NodeKind, ProcessingInstruction, QName, XmlDeclaration,
};
use crate::error::{XmlError, XmlResult};
use crate::namespace::NamespaceResolver;
use crate::parser::{
    is_xml_char, parse_cdata, parse_comment, parse_doctype, parse_name, parse_pi,
    parse_quoted_value_with_entities, parse_reference_into, parse_xml_declaration, scan_name_fast,
    Cursor, EntityCache, EntityMap, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTITY_EXPANSION,
};

/// A namespace declaration made by a start tag.
#[derive(Debug, Clone, PartialEq)]
pub struct NamespaceDeclaration<'a> {
    /// The declared prefix, or `None` for the default namespace.
    pub prefix: Option<Cow<'a, str>>,
    /// The namespace URI.
    pub uri: Cow<'a, str>,
}

/// One event from the XML pull parser.
#[derive(Debug, Clone, PartialEq)]
pub enum PullEvent<'a> {
    /// XML declaration from the prolog.
    XmlDeclaration(XmlDeclaration<'a>),
    /// Raw `<!DOCTYPE ...>` declaration text.
    Doctype(Cow<'a, str>),
    /// Namespace binding that comes into scope on the next `StartElement`.
    StartNamespace {
        /// The declared prefix, or `None` for the default namespace.
        prefix: Option<Cow<'a, str>>,
        /// The namespace URI.
        uri: Cow<'a, str>,
    },
    /// Namespace binding leaving scope after an `EndElement`.
    EndNamespace,
    /// Element start tag.
    StartElement {
        /// Resolved element name.
        name: QName<'a>,
        /// Resolved non-namespace attributes.
        attributes: Vec<Attribute<'a>>,
        /// Namespace declarations carried on this element.
        namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
        /// Byte offset of the opening `<`.
        byte_start: usize,
        /// Byte offset immediately after the start tag (`>` or `/>`).
        byte_end: usize,
        /// Element depth, with the document element at depth 0.
        depth: u32,
    },
    /// Element end tag, or the synthetic end corresponding to `/>`.
    EndElement {
        /// Resolved element name.
        name: QName<'a>,
        /// Byte offset of the opening `<` of the end tag. For `/>`, this is the
        /// opening `<` of the self-closing start tag.
        byte_start: usize,
        /// Byte offset immediately after the end tag.
        byte_end: usize,
        /// Element depth, with the document element at depth 0.
        depth: u32,
    },
    /// Character data after entity and line-ending normalization.
    Text {
        /// Text content.
        content: Cow<'a, str>,
        /// Source byte offset where this text run starts.
        byte_start: usize,
        /// Source byte offset where this text run ends.
        byte_end: usize,
    },
    /// CDATA section content.
    CData {
        /// CDATA content.
        content: Cow<'a, str>,
        /// Source byte offset of `<![CDATA[`.
        byte_start: usize,
        /// Source byte offset immediately after `]]>`.
        byte_end: usize,
    },
    /// Comment content.
    Comment {
        /// Comment text, without delimiters.
        content: Cow<'a, str>,
        /// Source byte offset of `<!--`.
        byte_start: usize,
        /// Source byte offset immediately after `-->`.
        byte_end: usize,
    },
    /// Processing instruction.
    ProcessingInstruction {
        /// Parsed PI.
        pi: ProcessingInstruction<'a>,
        /// Source byte offset of `<?`.
        byte_start: usize,
        /// Source byte offset immediately after `?>`.
        byte_end: usize,
    },
}

/// Receiver for the syntactic units produced by [`Tokenizer::step`].
///
/// One [`Tokenizer::step`] makes zero, one, or two sink calls:
///
/// - zero when the step only changes phase (skipping the BOM, entering the
///   prolog, leaving content for the trailing section) or when a text run
///   expands to nothing (an entity with empty replacement text);
/// - one for every ordinary unit (declaration, DOCTYPE, start tag, end tag,
///   text, CDATA, comment, PI);
/// - two for a self-closing tag: `start_element` immediately followed by
///   `end_element`.
///
/// Drivers must not infer from `step` returning `Ok(true)` that a token was
/// delivered. Sinks never fail: structural errors are the tokenizer's job,
/// and end-of-document checks belong to whoever drives the tokenizer to
/// completion.
pub(crate) trait TokenSink<'a> {
    fn xml_declaration(&mut self, decl: XmlDeclaration<'a>);
    fn doctype(&mut self, raw: Cow<'a, str>);
    #[allow(clippy::too_many_arguments)]
    fn start_element(
        &mut self,
        namespace_uri: Option<Cow<'a, str>>,
        prefix: Option<Cow<'a, str>>,
        local_name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
        byte_start: usize,
        byte_end: usize,
        depth: u32,
    );
    fn end_element(&mut self, byte_start: usize, byte_end: usize, depth: u32);
    fn text(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize);
    fn cdata(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize);
    fn comment(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize);
    fn processing_instruction(
        &mut self,
        pi: ProcessingInstruction<'a>,
        byte_start: usize,
        byte_end: usize,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    Prolog,
    Content,
    Trailing,
    Done,
}

const NS_SCOPE_BIT: usize = 1usize << (usize::BITS - 1);

/// Compact open-element record: 16 bytes, `Copy`, zero `Drop` glue.
/// Stores the byte offset and length of the raw tag name in `input` plus a
/// 1-bit flag recording whether this element pushed a namespace scope.
#[derive(Debug, Clone, Copy)]
struct OpenElement {
    name_start: usize,
    len_and_ns: usize,
}

impl OpenElement {
    const ZERO: Self = OpenElement {
        name_start: 0,
        len_and_ns: 0,
    };

    #[inline(always)]
    fn new(name_start: usize, name_len: usize, pushed_ns_scope: bool) -> Self {
        debug_assert!(name_len < NS_SCOPE_BIT);
        OpenElement {
            name_start,
            len_and_ns: name_len | if pushed_ns_scope { NS_SCOPE_BIT } else { 0 },
        }
    }

    #[inline(always)]
    fn name_len(self) -> usize {
        self.len_and_ns & !NS_SCOPE_BIT
    }

    #[inline(always)]
    fn pushed_ns_scope(self) -> bool {
        (self.len_and_ns & NS_SCOPE_BIT) != 0
    }

    #[inline(always)]
    fn raw_name(self, input: &str) -> &str {
        &input[self.name_start..self.name_start + self.name_len()]
    }
}

/// Fixed-capacity inline stack with heap overflow for deep documents.
/// Avoids heap allocation for nesting depth <= 16 (covers typical SAML/SOAP/Atom XML).
struct SmallStack<T: Copy> {
    inline: [T; 16],
    len: usize,
    overflow: Vec<T>,
}

impl<T: Copy> SmallStack<T> {
    #[inline(always)]
    fn new(default: T) -> Self {
        SmallStack {
            inline: [default; 16],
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
        if self.len < 16 {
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
        if self.len <= 16 {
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

    #[inline(always)]
    fn last(&self) -> Option<T> {
        if self.len == 0 {
            None
        } else if self.len <= 16 {
            Some(self.inline[self.len - 1])
        } else {
            self.overflow.last().copied()
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        self.overflow.clear();
    }
}

/// Copy-only raw attribute entry collected while scanning a start tag.
/// When `val_len == usize::MAX`, `val_start` indexes into `owned_attr_vals`.
/// Being `Copy` eliminates per-element drop loops on `attr_scratch.clear()`
/// and `std::mem::replace` overhead during resolution.
#[derive(Clone, Copy)]
struct RawAttr {
    name_start: usize,
    name_len: usize,
    colon: usize,
    val_start: usize,
    val_len: usize,
}

type FastResult<T> = Result<T, ()>;

/// Shared XML tokenizer: one syntactic unit per [`Tokenizer::step`], reported
/// to a [`TokenSink`]. Fuses to the done state after any error.
pub(crate) struct Tokenizer<'a> {
    cursor: Cursor<'a>,
    max_depth: u32,
    forbid_dtd: bool,
    forbid_entities: bool,
    seen_doctype: bool,
    ns_resolver: Option<NamespaceResolver<'a>>,
    /// Single-entry MRU cache for the most recently resolved namespace prefix.
    /// In SAML documents where consecutive tags share a prefix (`saml`, `md`,
    /// `ds`), this resolves prefixes in a couple of instructions without
    /// scanning the scope bindings.
    ns_cache_prefix: &'a str,
    ns_cache_uri: Option<Cow<'a, str>>,
    entities: EntityMap,
    entity_cache: EntityCache,
    entity_budget: usize,
    stack: SmallStack<OpenElement>,
    /// Reusable attribute buffer cleared per start tag to eliminate per-element
    /// temporary `Vec` allocations.
    attr_scratch: Vec<RawAttr>,
    /// Side buffer for attribute values that required entity expansion (owned `String`).
    owned_attr_vals: Vec<String>,
    /// Stored error for cold-path propagation without passing 56-byte
    /// `XmlError` values through hot internal call frames.
    last_error: Option<XmlError>,
    phase: Phase,
}

impl<'a> Tokenizer<'a> {
    pub(crate) fn new(input: &'a str, namespace_aware: bool) -> Self {
        Tokenizer {
            cursor: Cursor::new(input),
            max_depth: DEFAULT_MAX_DEPTH,
            forbid_dtd: false,
            forbid_entities: false,
            seen_doctype: false,
            ns_resolver: namespace_aware.then(NamespaceResolver::new),
            ns_cache_prefix: "",
            ns_cache_uri: None,
            entities: EntityMap::default(),
            entity_cache: EntityCache::default(),
            entity_budget: DEFAULT_MAX_ENTITY_EXPANSION,
            stack: SmallStack::new(OpenElement::ZERO),
            attr_scratch: Vec::new(),
            owned_attr_vals: Vec::new(),
            last_error: None,
            phase: Phase::Start,
        }
    }

    pub(crate) fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.max_depth = max_depth;
        self
    }

    pub(crate) fn with_max_entity_expansion(mut self, max_bytes: usize) -> Self {
        self.entity_budget = max_bytes;
        self
    }

    pub(crate) fn with_forbid_dtd(mut self, forbid: bool) -> Self {
        self.forbid_dtd = forbid;
        self
    }

    pub(crate) fn with_forbid_entities(mut self, forbid: bool) -> Self {
        self.forbid_entities = forbid;
        self
    }

    #[cold]
    #[inline(never)]
    fn fail<T>(&mut self, err: XmlError) -> FastResult<T> {
        self.last_error = Some(err);
        Err(())
    }

    #[cold]
    #[inline(never)]
    fn fail_parse<T>(&mut self, msg: &str) -> FastResult<T> {
        let err = XmlError::parse(msg, self.cursor.line(), self.cursor.column());
        self.last_error = Some(err);
        Err(())
    }

    #[cold]
    #[inline(never)]
    fn fail_wf<T>(&mut self, msg: &str) -> FastResult<T> {
        let err = XmlError::well_formedness(msg, self.cursor.line(), self.cursor.column());
        self.last_error = Some(err);
        Err(())
    }

    #[cold]
    #[inline(never)]
    fn fail_eof<T>(&mut self) -> FastResult<T> {
        self.last_error = Some(XmlError::UnexpectedEof);
        Err(())
    }

    #[cold]
    #[inline(never)]
    fn fail_undeclared_prefix<T>(&mut self, p: &str) -> FastResult<T> {
        let err = XmlError::namespace(
            format!("Undeclared namespace prefix: {}", p),
            self.cursor.line(),
            self.cursor.column(),
        );
        self.last_error = Some(err);
        Err(())
    }

    #[cold]
    #[inline(never)]
    fn take_error(&mut self) -> XmlError {
        self.phase = Phase::Done;
        self.stack.clear();
        self.last_error.take().unwrap_or(XmlError::UnexpectedEof)
    }

    #[inline(always)]
    fn pop_ns_scope(&mut self) {
        if let Some(resolver) = self.ns_resolver.as_mut() {
            if resolver.pop_scope_invalidates(self.ns_cache_prefix) {
                self.ns_cache_prefix = "";
                self.ns_cache_uri = None;
            }
        }
    }

    /// Resolve a non-empty prefix using the 1-entry MRU cache before falling
    /// back to `NamespaceResolver::resolve`.
    #[inline(always)]
    fn resolve_prefix_cached(&mut self, prefix: &'a str) -> FastResult<Cow<'a, str>> {
        if !self.ns_cache_prefix.is_empty() && self.ns_cache_prefix.as_bytes() == prefix.as_bytes()
        {
            if let Some(uri) = self.ns_cache_uri.as_ref() {
                return Ok(uri.clone());
            }
        }
        self.resolve_prefix_miss(prefix)
    }

    #[inline(never)]
    fn resolve_prefix_miss(&mut self, prefix: &'a str) -> FastResult<Cow<'a, str>> {
        let Some(resolver) = self.ns_resolver.as_ref() else {
            return self.fail_undeclared_prefix(prefix);
        };
        let Some(uri) = resolver.resolve(prefix) else {
            return self.fail_undeclared_prefix(prefix);
        };
        let cloned = uri.clone();
        self.ns_cache_prefix = prefix;
        self.ns_cache_uri = Some(cloned.clone());
        Ok(cloned)
    }

    /// Consume one syntactic unit and report it to `sink`.
    ///
    /// Returns `Ok(true)` while more input may follow and `Ok(false)` once the
    /// document is complete. `Ok(true)` does not mean a token was delivered:
    /// a step may make zero sink calls (phase changes, empty text runs) or
    /// two (self-closing tag); see [`TokenSink`]. After an error the
    /// tokenizer is fused: further calls return `Ok(false)`.
    #[inline]
    pub(crate) fn step<S: TokenSink<'a>>(&mut self, sink: &mut S) -> XmlResult<bool> {
        if self.phase == Phase::Done {
            return Ok(false);
        }
        match self.step_inner(sink) {
            Ok(more) => Ok(more),
            Err(()) => Err(self.take_error()),
        }
    }

    /// Drive the tokenizer to completion directly into `sink`, staying in a
    /// tight content loop while elements are open instead of re-dispatching
    /// `Phase` on every token.
    pub(crate) fn parse_all<S: TokenSink<'a>>(&mut self, sink: &mut S) -> XmlResult<()> {
        // Start + Prolog until Content
        loop {
            match self.phase {
                Phase::Start | Phase::Prolog => match self.step_inner(sink) {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(()) => return Err(self.take_error()),
                },
                Phase::Content => break,
                Phase::Trailing | Phase::Done => break,
            }
        }

        // Tight Content loop
        if self.phase == Phase::Content {
            let bytes = self.cursor.input.as_bytes();
            while !self.stack.is_empty() {
                let pos = self.cursor.pos;
                if pos < bytes.len() && bytes[pos] == b'<' {
                    let next = bytes.get(pos + 1).copied();
                    let res = match next {
                        Some(b'/') => self.scan_end_element_fast(sink),
                        Some(b'!') => self.scan_bang(sink),
                        Some(b'?') => self.scan_pi_fast(sink),
                        Some(_) => self.scan_start_element_fast(sink),
                        None => self.fail_eof(),
                    };
                    if res.is_err() {
                        return Err(self.take_error());
                    }
                } else if self.scan_text_fast(sink).is_err() {
                    return Err(self.take_error());
                }
            }
            self.phase = Phase::Trailing;
        }

        // Trailing
        while self.phase != Phase::Done {
            match self.step_inner(sink) {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(()) => return Err(self.take_error()),
            }
        }
        Ok(())
    }

    fn step_inner<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<bool> {
        match self.phase {
            Phase::Start => {
                self.cursor.skip_bom();
                self.phase = Phase::Prolog;
                if self.cursor.starts_with("<?xml ")
                    || self.cursor.starts_with("<?xml\t")
                    || self.cursor.starts_with("<?xml\r")
                    || self.cursor.starts_with("<?xml\n")
                {
                    let decl = match parse_xml_declaration(&mut self.cursor) {
                        Ok(d) => d,
                        Err(e) => return self.fail(e),
                    };
                    sink.xml_declaration(decl);
                }
                Ok(true)
            }
            Phase::Prolog => {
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
                                self.scan_comment_fast(sink)?;
                                return Ok(true);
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
                                sink.doctype(Cow::Borrowed(
                                    &self.cursor.input[start..self.cursor.pos],
                                ));
                                return Ok(true);
                            }
                        }
                        Some(b'?') => {
                            self.scan_pi_fast(sink)?;
                            return Ok(true);
                        }
                        _ => {}
                    }
                    self.scan_start_element_fast(sink)?;
                    self.phase = Phase::Content;
                    return Ok(true);
                }
                self.fail_wf("Content found outside of root element")
            }
            Phase::Content => {
                if self.stack.is_empty() {
                    self.phase = Phase::Trailing;
                    return Ok(true);
                }
                let bytes = self.cursor.input.as_bytes();
                let pos = self.cursor.pos;
                if pos < bytes.len() && bytes[pos] == b'<' {
                    match bytes.get(pos + 1).copied() {
                        Some(b'/') => self.scan_end_element_fast(sink)?,
                        Some(b'!') => self.scan_bang(sink)?,
                        Some(b'?') => self.scan_pi_fast(sink)?,
                        Some(_) => self.scan_start_element_fast(sink)?,
                        None => return self.fail_eof(),
                    }
                } else {
                    self.scan_text_fast(sink)?;
                }
                Ok(true)
            }
            Phase::Trailing => {
                self.cursor.skip_whitespace();
                if self.cursor.is_eof() {
                    self.phase = Phase::Done;
                    return Ok(false);
                }
                if self.cursor.starts_with("<!--") {
                    self.scan_comment_fast(sink)?;
                    return Ok(true);
                }
                if self.cursor.starts_with("<?") {
                    self.scan_pi_fast(sink)?;
                    return Ok(true);
                }
                if self.cursor.starts_with("<") {
                    return self.fail_wf("Only one root element is allowed");
                }
                self.fail_wf("Content found outside of root element")
            }
            Phase::Done => Ok(false),
        }
    }

    #[cold]
    #[inline(never)]
    fn scan_bang<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        if self.cursor.starts_with("<![CDATA[") {
            self.scan_cdata_fast(sink)
        } else if self.cursor.starts_with("<!--") {
            self.scan_comment_fast(sink)
        } else {
            self.scan_start_element_fast(sink)
        }
    }

    #[cold]
    #[inline(never)]
    fn scan_comment_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let start = self.cursor.pos;
        let content = match parse_comment(&mut self.cursor) {
            Ok(c) => c,
            Err(e) => return self.fail(e),
        };
        sink.comment(content, start, self.cursor.pos);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn scan_pi_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let start = self.cursor.pos;
        let pi = match parse_pi(&mut self.cursor) {
            Ok(p) => p,
            Err(e) => return self.fail(e),
        };
        sink.processing_instruction(pi, start, self.cursor.pos);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn scan_cdata_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let start = self.cursor.pos;
        let content = match parse_cdata(&mut self.cursor) {
            Ok(c) => c,
            Err(e) => return self.fail(e),
        };
        sink.cdata(content, start, self.cursor.pos);
        Ok(())
    }

    #[inline(always)]
    fn scan_text_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let bytes = self.cursor.input.as_bytes();
        let scan_start = self.cursor.pos;
        if scan_start >= bytes.len() {
            return self.fail_eof();
        }
        let (advance, has_non_ascii_or_control) =
            crate::simd::scan_content_delimiters(&bytes[scan_start..]);
        let i = scan_start + advance;
        if i < bytes.len() && bytes[i] == b'<' && !has_non_ascii_or_control {
            self.cursor.pos = i;
            if i > scan_start {
                sink.text(
                    Cow::Borrowed(&self.cursor.input[scan_start..i]),
                    scan_start,
                    i,
                );
            }
            return Ok(());
        }
        self.scan_text_slow(sink, scan_start, i, has_non_ascii_or_control)
    }

    #[inline(never)]
    fn scan_text_slow<S: TokenSink<'a>>(
        &mut self,
        sink: &mut S,
        first_start: usize,
        first_end: usize,
        first_needs_val: bool,
    ) -> FastResult<()> {
        enum TextBuf {
            Empty,
            Borrowed { start: usize },
            Owned { start: usize, text: String },
        }

        impl TextBuf {
            #[inline]
            fn switch_to_owned_mut(&mut self, input: &str, end_pos: usize) -> &mut String {
                match self {
                    TextBuf::Empty => {
                        *self = TextBuf::Owned {
                            start: end_pos,
                            text: String::with_capacity(32),
                        };
                    }
                    TextBuf::Borrowed { start } => {
                        let owned_start = *start;
                        let prefix = &input[owned_start..end_pos];
                        let mut text = String::with_capacity(prefix.len().saturating_add(32));
                        text.push_str(prefix);
                        *self = TextBuf::Owned {
                            start: owned_start,
                            text,
                        };
                    }
                    TextBuf::Owned { .. } => {}
                }
                match self {
                    TextBuf::Owned { text, .. } => text,
                    _ => unreachable!(),
                }
            }

            #[inline]
            fn into_parts<'b>(
                self,
                input: &'b str,
                end_pos: usize,
            ) -> Option<(Cow<'b, str>, usize)> {
                match self {
                    TextBuf::Empty => None,
                    TextBuf::Borrowed { start } if start < end_pos => {
                        Some((Cow::Borrowed(&input[start..end_pos]), start))
                    }
                    TextBuf::Owned { start, text } if !text.is_empty() => {
                        Some((Cow::Owned(text), start))
                    }
                    _ => None,
                }
            }
        }

        let mut text_buf = TextBuf::Empty;
        let mut scan_start = first_start;
        let mut i = first_end;
        let mut has_non_ascii_or_control = first_needs_val;
        let mut first_iter = true;

        loop {
            let bytes = self.cursor.input.as_bytes();
            if !first_iter {
                if self.cursor.pos >= bytes.len() {
                    return self.fail_eof();
                }
                scan_start = self.cursor.pos;
                let (advance, flag) = crate::simd::scan_content_delimiters(&bytes[scan_start..]);
                i = scan_start + advance;
                has_non_ascii_or_control = flag;
            }
            first_iter = false;

            if i > scan_start {
                if has_non_ascii_or_control {
                    let chunk = &self.cursor.input[scan_start..i];
                    for c in chunk.chars() {
                        if !is_xml_char(c) {
                            let msg = format!("Invalid XML character U+{:04X}", c as u32);
                            return self.fail_wf(&msg);
                        }
                    }
                }
                match &mut text_buf {
                    TextBuf::Empty => text_buf = TextBuf::Borrowed { start: scan_start },
                    TextBuf::Borrowed { .. } => {}
                    TextBuf::Owned { text, .. } => {
                        text.push_str(&self.cursor.input[scan_start..i]);
                    }
                }
                self.cursor.pos = i;
            }

            if self.cursor.pos >= bytes.len() {
                return self.fail_eof();
            }

            match bytes[self.cursor.pos] {
                b'<' => {
                    let end = self.cursor.pos;
                    if let Some((content, start)) = text_buf.into_parts(self.cursor.input, end) {
                        sink.text(content, start, end);
                    }
                    return Ok(());
                }
                b'&' => {
                    let before_pos = self.cursor.pos;
                    let out = text_buf.switch_to_owned_mut(self.cursor.input, before_pos);
                    if let Err(e) = parse_reference_into(
                        &mut self.cursor,
                        &self.entities,
                        &mut self.entity_cache,
                        &mut self.entity_budget,
                        out,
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
                    let out = text_buf.switch_to_owned_mut(self.cursor.input, before_pos);
                    out.push('\n');
                }
                b']' => {
                    if self.cursor.starts_with("]]>") {
                        return self.fail_wf("']]>' not allowed in element content");
                    }
                    match &mut text_buf {
                        TextBuf::Empty => {
                            text_buf = TextBuf::Borrowed {
                                start: self.cursor.pos,
                            };
                        }
                        TextBuf::Borrowed { .. } => {}
                        TextBuf::Owned { text, .. } => text.push(']'),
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
                        let msg = format!("Invalid XML character U+{:04X}", ch as u32);
                        return self.fail_wf(&msg);
                    }
                    let before_pos = self.cursor.pos;
                    self.cursor.pos += ch.len_utf8();
                    let out = text_buf.switch_to_owned_mut(self.cursor.input, before_pos);
                    out.push(ch);
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn parse_attr_value_slow(&mut self) -> FastResult<Cow<'a, str>> {
        match parse_quoted_value_with_entities(
            &mut self.cursor,
            &self.entities,
            &mut self.entity_cache,
            &mut self.entity_budget,
        ) {
            Ok(v) => Ok(v),
            Err(e) => self.fail(e),
        }
    }

    #[cold]
    #[inline(never)]
    fn handle_xmlns_attr(
        &mut self,
        attr_name: &'a str,
        attr_value: Cow<'a, str>,
        ns_decls: &mut Vec<(Cow<'a, str>, Cow<'a, str>)>,
    ) -> FastResult<()> {
        if attr_name.len() == 5 {
            // "xmlns"
            if ns_decls.iter().any(|(p, _)| p.is_empty()) {
                let err = XmlError::well_formedness(
                    format!("Duplicate attribute: {}", attr_name),
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if &*attr_value == crate::namespace::XML_NAMESPACE
                || &*attr_value == crate::namespace::XMLNS_NAMESPACE
            {
                let err = XmlError::namespace(
                    "Reserved namespace must not be declared as the default namespace",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            ns_decls.push((Cow::Borrowed(""), attr_value));
            Ok(())
        } else {
            // "xmlns:<prefix>"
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
            if prefix == "xml" && &*attr_value != crate::namespace::XML_NAMESPACE {
                let err = XmlError::namespace(
                    "The prefix 'xml' must not be bound to any other namespace",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if prefix != "xml" && &*attr_value == crate::namespace::XML_NAMESPACE {
                let err = XmlError::namespace(
                    "The XML namespace must not be bound to another prefix",
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            if &*attr_value == crate::namespace::XMLNS_NAMESPACE {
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
            if ns_decls.iter().any(|(p, _)| &**p == prefix) {
                let err = XmlError::well_formedness(
                    format!("Duplicate attribute: {}", attr_name),
                    self.cursor.line(),
                    self.cursor.column(),
                );
                return self.fail(err);
            }
            ns_decls.push((Cow::Borrowed(prefix), attr_value));
            Ok(())
        }
    }

    #[allow(clippy::type_complexity)]
    #[inline(always)]
    fn resolve_tag_ns(
        &mut self,
        tag_name: &'a str,
        tag_colon: usize,
    ) -> FastResult<(Option<Cow<'a, str>>, Option<Cow<'a, str>>, Cow<'a, str>)> {
        if self.ns_resolver.is_some() {
            if tag_colon != usize::MAX {
                let prefix = &tag_name[..tag_colon];
                let local = &tag_name[tag_colon + 1..];
                let ns_uri = self.resolve_prefix_cached(prefix)?;
                Ok((
                    Some(ns_uri),
                    Some(Cow::Borrowed(prefix)),
                    Cow::Borrowed(local),
                ))
            } else {
                let ns = self
                    .ns_resolver
                    .as_ref()
                    .and_then(|r| r.resolve_default())
                    .cloned();
                Ok((ns, None, Cow::Borrowed(tag_name)))
            }
        } else {
            Ok((None, None, Cow::Borrowed(tag_name)))
        }
    }

    #[inline]
    fn scan_start_element_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let depth = self.stack.len() as u32;
        if depth >= self.max_depth {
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

        let input = self.cursor.input;
        let bytes = input.as_bytes();
        let start_pos = self.cursor.pos;
        if bytes.get(start_pos) != Some(&b'<') {
            return self.fail_parse("Expected '<'");
        }
        let name_start = start_pos + 1;
        self.cursor.pos = name_start;

        let (name_end, tag_colon) = scan_name_fast(&mut self.cursor);
        if name_end == 0 {
            return self.fail_parse("Expected XML name");
        }
        let tag_name = &input[name_start..name_end];
        let mut pos = name_end;

        // Super-fast path for elements with NO attributes (nearly half of all SAML elements!):
        // `<saml:Subject>`, `<saml:Issuer>`, `<saml:AttributeStatement>`, `<ds:KeyInfo>`, etc.
        if pos < bytes.len() {
            let next_b = bytes[pos];
            if next_b == b'>' {
                let byte_end = pos + 1;
                self.cursor.pos = byte_end;
                let (ns_uri, prefix, local) = self.resolve_tag_ns(tag_name, tag_colon)?;
                sink.start_element(
                    ns_uri,
                    prefix,
                    local,
                    Vec::new(),
                    Vec::new(),
                    start_pos,
                    byte_end,
                    depth,
                );
                self.stack
                    .push(OpenElement::new(name_start, name_end - name_start, false));
                return Ok(());
            }
            if next_b == b'/' && pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
                let byte_end = pos + 2;
                self.cursor.pos = byte_end;
                let (ns_uri, prefix, local) = self.resolve_tag_ns(tag_name, tag_colon)?;
                sink.start_element(
                    ns_uri,
                    prefix,
                    local,
                    Vec::new(),
                    Vec::new(),
                    start_pos,
                    byte_end,
                    depth,
                );
                sink.end_element(start_pos, byte_end, depth);
                return Ok(());
            }
        }

        self.attr_scratch.clear();
        if !self.owned_attr_vals.is_empty() {
            self.owned_attr_vals.clear();
        }
        let mut ns_decls: Vec<(Cow<'a, str>, Cow<'a, str>)> = Vec::new();

        loop {
            // Fast inline whitespace skip
            while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
                pos += 1;
            }
            if pos >= bytes.len() {
                self.cursor.pos = pos;
                return self.fail_eof();
            }
            let b = bytes[pos];
            if b == b'>' || b == b'/' {
                break;
            }

            // Scan attribute name + colon
            let attr_name_start = pos;
            self.cursor.pos = pos;
            let (attr_name_end, attr_colon) = scan_name_fast(&mut self.cursor);
            if attr_name_end == 0 {
                return self.fail_parse("Expected XML name");
            }
            let attr_name = &input[attr_name_start..attr_name_end];
            pos = attr_name_end;

            // Expect '=' (fast path: no whitespace around '=')
            if pos < bytes.len() && bytes[pos] == b'=' {
                pos += 1;
            } else {
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
                    pos += 1;
                }
                if pos >= bytes.len() || bytes[pos] != b'=' {
                    self.cursor.pos = pos;
                    return self.fail_parse("Expected '='");
                }
                pos += 1;
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
                    pos += 1;
                }
            }

            // Skip optional whitespace before quote if not immediately a quote
            if pos < bytes.len() && bytes[pos] != b'"' && bytes[pos] != b'\'' {
                while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r') {
                    pos += 1;
                }
            }

            // Scan quoted attribute value (fast path: ASCII, no entities)
            let quote = match bytes.get(pos).copied() {
                Some(b'"') => b'"',
                Some(b'\'') => b'\'',
                _ => {
                    self.cursor.pos = pos;
                    return self.fail_parse("Expected quote character");
                }
            };
            let val_start = pos + 1;
            let ab = attr_name.as_bytes();
            let is_xmlns = ab.len() >= 5
                && ab[0] == b'x'
                && ab.starts_with(b"xmlns")
                && (ab.len() == 5 || ab[5] == b':');

            // Fast path: `scan_attr_clean` only succeeds when the attribute
            // value is pure printable ASCII (no `&`, `<`, `\t`, `\n`, `\r`,
            // control chars, or non-ASCII), so literal whitespace always falls
            // through to XML 1.0 §3.3.3 normalization.
            if let Some(adv) = crate::simd::scan_attr_clean(&bytes[val_start..], quote) {
                let val_end = val_start + adv;
                pos = val_end + 1;
                if is_xmlns {
                    self.cursor.pos = pos;
                    self.handle_xmlns_attr(
                        attr_name,
                        Cow::Borrowed(&input[val_start..val_end]),
                        &mut ns_decls,
                    )?;
                } else {
                    self.attr_scratch.push(RawAttr {
                        name_start: attr_name_start,
                        name_len: attr_name_end - attr_name_start,
                        colon: attr_colon,
                        val_start,
                        val_len: val_end - val_start,
                    });
                }
            } else {
                self.cursor.pos = pos;
                let v = self.parse_attr_value_slow()?;
                pos = self.cursor.pos;
                if is_xmlns {
                    self.handle_xmlns_attr(attr_name, v, &mut ns_decls)?;
                } else {
                    match v {
                        Cow::Borrowed(s) => {
                            let off = s.as_ptr() as usize - input.as_ptr() as usize;
                            self.attr_scratch.push(RawAttr {
                                name_start: attr_name_start,
                                name_len: attr_name_end - attr_name_start,
                                colon: attr_colon,
                                val_start: off,
                                val_len: s.len(),
                            });
                        }
                        Cow::Owned(s) => {
                            let owned_idx = self.owned_attr_vals.len();
                            self.owned_attr_vals.push(s);
                            self.attr_scratch.push(RawAttr {
                                name_start: attr_name_start,
                                name_len: attr_name_end - attr_name_start,
                                colon: attr_colon,
                                val_start: owned_idx,
                                val_len: usize::MAX,
                            });
                        }
                    }
                }
            }

            // Separator check after closing quote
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
        self.cursor.pos = byte_end;

        // Push namespace scope if any xmlns declarations were present
        let pushed_ns_scope = self.ns_resolver.is_some() && !ns_decls.is_empty();
        if pushed_ns_scope {
            if let Some(resolver) = self.ns_resolver.as_mut() {
                resolver.push_scope();
                for (prefix, uri) in &ns_decls {
                    if !self.ns_cache_prefix.is_empty()
                        && prefix.as_bytes() == self.ns_cache_prefix.as_bytes()
                    {
                        self.ns_cache_prefix = "";
                        self.ns_cache_uri = None;
                    }
                    resolver.declare_validated(prefix.clone(), uri.clone());
                }
            }
        }

        // Resolve element and attribute QNames, unwinding the pushed namespace
        // scope on any error so `push_scope`/`pop_scope` always stay balanced.
        let (tag_ns_uri, tag_prefix, tag_local) = match self.resolve_tag_ns(tag_name, tag_colon) {
            Ok(parts) => parts,
            Err(()) => {
                if pushed_ns_scope {
                    self.pop_ns_scope();
                }
                return Err(());
            }
        };

        let ns_aware = self.ns_resolver.is_some();
        let attr_count = self.attr_scratch.len();
        let mut resolved_attrs: Vec<Attribute<'a>> = if attr_count == 0 {
            Vec::new()
        } else {
            Vec::with_capacity(attr_count)
        };

        let out_ptr = resolved_attrs.as_mut_ptr();
        for idx in 0..attr_count {
            let raw = self.attr_scratch[idx];
            let raw_name = &input[raw.name_start..raw.name_start + raw.name_len];

            let (a_ns_uri, a_prefix, a_local) = if ns_aware && raw.colon != usize::MAX {
                let p = &raw_name[..raw.colon];
                let local = &raw_name[raw.colon + 1..];
                let ns_uri = match self.resolve_prefix_cached(p) {
                    Ok(u) => u,
                    Err(()) => {
                        if pushed_ns_scope {
                            self.pop_ns_scope();
                        }
                        return Err(());
                    }
                };
                (Some(ns_uri), Some(Cow::Borrowed(p)), local)
            } else {
                (None, None, raw_name)
            };

            // Duplicate check on resolved (namespace_uri, local_name).
            // Strictly subsumes raw-name duplicate checks!
            let existing_slice = unsafe { std::slice::from_raw_parts(out_ptr, idx) };
            for existing in existing_slice {
                if existing.name.local_name.as_bytes() == a_local.as_bytes()
                    && existing.name.namespace_uri.as_deref() == a_ns_uri.as_deref()
                {
                    if pushed_ns_scope {
                        self.pop_ns_scope();
                    }
                    let err_qname = QName {
                        namespace_uri: a_ns_uri,
                        prefix: a_prefix,
                        local_name: Cow::Borrowed(a_local),
                    };
                    let err = XmlError::well_formedness(
                        format!("Duplicate attribute: {}", err_qname),
                        self.cursor.line(),
                        self.cursor.column(),
                    );
                    return self.fail(err);
                }
            }

            let attr_value = if raw.val_len != usize::MAX {
                Cow::Borrowed(&input[raw.val_start..raw.val_start + raw.val_len])
            } else {
                Cow::Owned(std::mem::take(&mut self.owned_attr_vals[raw.val_start]))
            };

            // SAFETY: `resolved_attrs` has capacity >= `attr_count` and `idx < attr_count`.
            // Writing each field directly into `out_ptr.add(idx)` eliminates the
            // 96-byte stack temporary and overlapping YMM store-forwarding stalls.
            unsafe {
                let slot = out_ptr.add(idx);
                std::ptr::addr_of_mut!((*slot).name.namespace_uri).write(a_ns_uri);
                std::ptr::addr_of_mut!((*slot).name.prefix).write(a_prefix);
                std::ptr::addr_of_mut!((*slot).name.local_name).write(Cow::Borrowed(a_local));
                std::ptr::addr_of_mut!((*slot).value).write(attr_value);
                resolved_attrs.set_len(idx + 1);
            }
        }

        sink.start_element(
            tag_ns_uri,
            tag_prefix,
            tag_local,
            resolved_attrs,
            ns_decls,
            start_pos,
            byte_end,
            depth,
        );

        if self_closing {
            sink.end_element(start_pos, byte_end, depth);
            if pushed_ns_scope {
                self.pop_ns_scope();
            }
        } else {
            self.stack.push(OpenElement::new(
                name_start,
                name_end - name_start,
                pushed_ns_scope,
            ));
        }
        Ok(())
    }

    #[inline(always)]
    fn scan_end_element_fast<S: TokenSink<'a>>(&mut self, sink: &mut S) -> FastResult<()> {
        let Some(open) = self.stack.pop() else {
            return self.fail_wf("Unexpected end tag");
        };
        let start = self.cursor.pos;
        let bytes = self.cursor.input.as_bytes();
        let name_pos = start + 2;
        let expected_len = open.name_len();
        let after_name = name_pos + expected_len;

        // Ultra-fast path: `</expected_name>` with no trailing whitespace.
        // `expected` was already validated as a legal XML Name on the start tag,
        // and `>` cannot be part of a Name, so a byte-exact match is 100% spec-exact.
        if after_name < bytes.len()
            && bytes[after_name] == b'>'
            && bytes[name_pos..after_name] == bytes[open.name_start..open.name_start + expected_len]
        {
            let byte_end = after_name + 1;
            self.cursor.pos = byte_end;
            sink.end_element(start, byte_end, self.stack.len() as u32);
            if open.pushed_ns_scope() {
                self.pop_ns_scope();
            }
            return Ok(());
        }

        self.scan_end_element_slow(sink, open, start)
    }

    #[cold]
    #[inline(never)]
    fn scan_end_element_slow<S: TokenSink<'a>>(
        &mut self,
        sink: &mut S,
        open: OpenElement,
        start: usize,
    ) -> FastResult<()> {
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
        let expected = open.raw_name(self.cursor.input);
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

        sink.end_element(start, self.cursor.pos, self.stack.len() as u32);
        if open.pushed_ns_scope() {
            self.pop_ns_scope();
        }
        Ok(())
    }
}

/// Sink that turns tokens into buffered [`PullEvent`]s.
struct EventSink<'a> {
    namespace_aware: bool,
    pending: VecDeque<PullEvent<'a>>,
    /// Resolved name and namespace-declaration count per open element, so
    /// `EndElement` can carry the name and the matching `EndNamespace` count.
    open: Vec<(QName<'a>, usize)>,
}

impl<'a> TokenSink<'a> for EventSink<'a> {
    fn xml_declaration(&mut self, decl: XmlDeclaration<'a>) {
        self.pending.push_back(PullEvent::XmlDeclaration(decl));
    }

    fn doctype(&mut self, raw: Cow<'a, str>) {
        self.pending.push_back(PullEvent::Doctype(raw));
    }

    fn start_element(
        &mut self,
        namespace_uri: Option<Cow<'a, str>>,
        prefix: Option<Cow<'a, str>>,
        local_name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
        byte_start: usize,
        byte_end: usize,
        depth: u32,
    ) {
        let name = QName {
            namespace_uri,
            prefix,
            local_name,
        };
        if self.namespace_aware {
            for (prefix, uri) in &namespace_declarations {
                self.pending.push_back(PullEvent::StartNamespace {
                    prefix: if prefix.is_empty() {
                        None
                    } else {
                        Some(prefix.clone())
                    },
                    uri: uri.clone(),
                });
            }
        }
        self.open.push((name.clone(), namespace_declarations.len()));
        self.pending.push_back(PullEvent::StartElement {
            name,
            attributes,
            namespace_declarations,
            byte_start,
            byte_end,
            depth,
        });
    }

    fn end_element(&mut self, byte_start: usize, byte_end: usize, depth: u32) {
        // The tokenizer only reports an end for an element it reported a
        // start for, so the stack is never empty here; if it ever were, there
        // is no name to report and the event is dropped rather than invented.
        let Some((name, namespace_count)) = self.open.pop() else {
            return;
        };
        self.pending.push_back(PullEvent::EndElement {
            name,
            byte_start,
            byte_end,
            depth,
        });
        if self.namespace_aware {
            for _ in 0..namespace_count {
                self.pending.push_back(PullEvent::EndNamespace);
            }
        }
    }

    fn text(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        self.pending.push_back(PullEvent::Text {
            content,
            byte_start,
            byte_end,
        });
    }

    fn cdata(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        self.pending.push_back(PullEvent::CData {
            content,
            byte_start,
            byte_end,
        });
    }

    fn comment(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        self.pending.push_back(PullEvent::Comment {
            content,
            byte_start,
            byte_end,
        });
    }

    fn processing_instruction(
        &mut self,
        pi: ProcessingInstruction<'a>,
        byte_start: usize,
        byte_end: usize,
    ) {
        self.pending.push_back(PullEvent::ProcessingInstruction {
            pi,
            byte_start,
            byte_end,
        });
    }
}

/// XML pull parser over a complete decoded string.
pub struct PullParser<'a> {
    core: Tokenizer<'a>,
    sink: EventSink<'a>,
}

impl<'a> PullParser<'a> {
    /// Create a new pull parser with namespace awareness enabled and default
    /// safety limits.
    pub fn new(input: &'a str) -> Self {
        Self::with_namespace_aware(input, true)
    }

    /// Create a new pull parser with configurable namespace awareness.
    pub fn with_namespace_aware(input: &'a str, namespace_aware: bool) -> Self {
        PullParser {
            core: Tokenizer::new(input, namespace_aware),
            sink: EventSink {
                namespace_aware,
                pending: VecDeque::new(),
                open: Vec::new(),
            },
        }
    }

    /// Override the maximum element-nesting depth.
    pub fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.core = self.core.with_max_depth(max_depth);
        self
    }

    /// Override the maximum total bytes of entity expansion.
    pub fn with_max_entity_expansion(mut self, max_bytes: usize) -> Self {
        self.core = self.core.with_max_entity_expansion(max_bytes);
        self
    }

    /// Reject any `<!DOCTYPE` declaration at parse time.
    pub fn with_forbid_dtd(mut self, forbid: bool) -> Self {
        self.core = self.core.with_forbid_dtd(forbid);
        self
    }

    /// Reject `<!ENTITY>` declarations inside a DTD.
    pub fn with_forbid_entities(mut self, forbid: bool) -> Self {
        self.core = self.core.with_forbid_entities(forbid);
        self
    }

    /// Return the next event, or `Ok(None)` at end of document.
    ///
    /// Fused after any error: once an error is returned, later calls return
    /// `Ok(None)`.
    pub fn next_event(&mut self) -> XmlResult<Option<PullEvent<'a>>> {
        loop {
            if let Some(event) = self.sink.pending.pop_front() {
                return Ok(Some(event));
            }
            match self.core.step(&mut self.sink) {
                Ok(true) => continue,
                Ok(false) => return Ok(None),
                Err(err) => {
                    self.sink.pending.clear();
                    self.sink.open.clear();
                    return Err(err);
                }
            }
        }
    }
}

impl<'a> Iterator for PullParser<'a> {
    type Item = XmlResult<PullEvent<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_event() {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}

/// Sink that allocates arena nodes directly: each token becomes exactly one
/// `NodeData` move into the arena, with no intermediate event value.
struct DomSink<'a> {
    doc: Document<'a>,
    stack: SmallStack<NodeId>,
}

impl<'a> DomSink<'a> {
    fn new(input: &'a str) -> Self {
        // Pre-allocate based on input size. Markup-heavy documents such as
        // plist files can be closer to 14 bytes per node once whitespace text
        // nodes are included, so larger inputs use a denser estimate to avoid
        // repeated arena growth during parsing.
        //
        // Uses `try_reserve` (not `reserve`) inside `with_input_and_capacity`
        // so a hostile or huge input cannot trigger an aborting upfront
        // allocation via the global allocation-error handler.
        let dense = if input.len() >= 256 * 1024 {
            input.len() / 14
        } else {
            input.len() / 40
        };
        let sparse = input.len() / 40;
        let doc = Document::with_input_and_capacity(input, dense, sparse);
        let root = doc.root();
        let mut stack = SmallStack::new(root);
        stack.push(root);
        DomSink { doc, stack }
    }

    #[inline(always)]
    fn parent(&self) -> NodeId {
        match self.stack.last() {
            Some(id) => id,
            None => self.doc.root(),
        }
    }

    #[inline(always)]
    fn append_leaf(&mut self, kind: NodeKind<'a>, byte_start: usize, byte_end: usize) {
        let parent = self.parent();
        self.doc.push_leaf_fast(parent, kind, byte_start, byte_end);
    }

    fn finish(self, input: &'a str) -> XmlResult<Document<'a>> {
        let DomSink { mut doc, stack } = self;
        if stack.len() != 1 {
            return Err(XmlError::UnexpectedEof);
        }
        if doc.document_element().is_none() {
            return Err(XmlError::well_formedness(
                "Document must have a root element",
                0,
                0,
            ));
        }
        let root = doc.root();
        doc.set_byte_end_pos(root, input.len());
        // Building the arena went through mutators that clear the flag; the
        // finished tree is an exact image of `input`, so source ranges may
        // size serialization buffers until the first edit.
        doc.mark_source_hint_valid();
        Ok(doc)
    }
}

impl<'a> TokenSink<'a> for DomSink<'a> {
    #[inline]
    fn xml_declaration(&mut self, decl: XmlDeclaration<'a>) {
        self.doc.xml_declaration = Some(decl);
    }

    #[inline]
    fn doctype(&mut self, raw: Cow<'a, str>) {
        self.doc.doctype = Some(raw);
    }

    #[inline(always)]
    fn start_element(
        &mut self,
        namespace_uri: Option<Cow<'a, str>>,
        prefix: Option<Cow<'a, str>>,
        local_name: Cow<'a, str>,
        attributes: Vec<Attribute<'a>>,
        namespace_declarations: Vec<(Cow<'a, str>, Cow<'a, str>)>,
        byte_start: usize,
        _byte_end: usize,
        _depth: u32,
    ) {
        let parent = self.parent();
        let id = self.doc.push_element_fast(
            parent,
            namespace_uri,
            prefix,
            local_name,
            attributes,
            namespace_declarations,
            byte_start,
        );
        self.stack.push(id);
    }

    #[inline(always)]
    fn end_element(&mut self, _byte_start: usize, byte_end: usize, _depth: u32) {
        // Never pop the document root: the tokenizer only reports an end for
        // an element it reported a start for, so this guard is belt-and-braces.
        if self.stack.len() > 1 {
            if let Some(id) = self.stack.pop() {
                self.doc.set_byte_end_pos(id, byte_end);
            }
        }
    }

    #[inline(always)]
    fn text(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        let parent = self.parent();
        self.doc
            .push_text_fast(parent, content, byte_start, byte_end);
    }

    #[inline]
    fn cdata(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        self.append_leaf(NodeKind::CData(content), byte_start, byte_end);
    }

    #[inline]
    fn comment(&mut self, content: Cow<'a, str>, byte_start: usize, byte_end: usize) {
        self.append_leaf(NodeKind::Comment(content), byte_start, byte_end);
    }

    #[inline]
    fn processing_instruction(
        &mut self,
        pi: ProcessingInstruction<'a>,
        byte_start: usize,
        byte_end: usize,
    ) {
        self.append_leaf(NodeKind::ProcessingInstruction(pi), byte_start, byte_end);
    }
}

/// Build a DOM by driving `tokenizer` straight into the arena. This is the
/// path behind [`Parser::parse`](crate::Parser::parse): no `PullEvent` is
/// constructed, buffered, or destructured per node.
pub(crate) fn build_document<'a>(
    input: &'a str,
    mut tokenizer: Tokenizer<'a>,
) -> XmlResult<Document<'a>> {
    let mut sink = DomSink::new(input);
    tokenizer.parse_all(&mut sink)?;
    sink.finish(input)
}

/// Build a DOM document from a stream of pull events.
///
/// This is the explicit event-stream-to-DOM path, kept for differential
/// testing against `Parser::parse`. `Parser::parse` does not go through
/// events: it drives the same tokenizer straight into the arena
/// (`build_document`, crate-private), so this function is measurably slower
/// and is not the way to parse a document you only want as a DOM.
///
/// `parser` must be unconsumed. Events already taken with `next_event` cannot
/// be recovered: the XML declaration, DOCTYPE, and any open ancestors they
/// carried would be missing from the result. Passing a parser that has
/// produced events returns an error rather than a truncated tree.
pub fn document_from_pull<'a>(
    input: &'a str,
    mut parser: PullParser<'a>,
) -> XmlResult<Document<'a>> {
    if parser.core.phase != Phase::Start {
        return Err(XmlError::parse(
            "document_from_pull requires an unconsumed PullParser: events were already taken from it",
            0,
            0,
        ));
    }
    let mut sink = DomSink::new(input);
    while let Some(event) = parser.next_event()? {
        match event {
            PullEvent::XmlDeclaration(decl) => sink.xml_declaration(decl),
            PullEvent::Doctype(dt) => sink.doctype(dt),
            PullEvent::StartNamespace { .. } | PullEvent::EndNamespace => {}
            PullEvent::StartElement {
                name,
                attributes,
                namespace_declarations,
                byte_start,
                byte_end,
                depth,
            } => sink.start_element(
                name.namespace_uri,
                name.prefix,
                name.local_name,
                attributes,
                namespace_declarations,
                byte_start,
                byte_end,
                depth,
            ),
            PullEvent::EndElement {
                byte_start,
                byte_end,
                depth,
                ..
            } => sink.end_element(byte_start, byte_end, depth),
            PullEvent::Text {
                content,
                byte_start,
                byte_end,
            } => sink.text(content, byte_start, byte_end),
            PullEvent::CData {
                content,
                byte_start,
                byte_end,
            } => sink.cdata(content, byte_start, byte_end),
            PullEvent::Comment {
                content,
                byte_start,
                byte_end,
            } => sink.comment(content, byte_start, byte_end),
            PullEvent::ProcessingInstruction {
                pi,
                byte_start,
                byte_end,
            } => sink.processing_instruction(pi, byte_start, byte_end),
        }
    }
    sink.finish(input)
}

/// Parse a string into a DOM document using the pull parser defaults.
pub fn parse_document(input: &str) -> XmlResult<Document<'_>> {
    document_from_pull(input, PullParser::new(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_names(xml: &str) -> Vec<&'static str> {
        PullParser::new(xml)
            .map(|e| match e.unwrap() {
                PullEvent::XmlDeclaration(_) => "decl",
                PullEvent::Doctype(_) => "doctype",
                PullEvent::StartNamespace { .. } => "start-ns",
                PullEvent::EndNamespace => "end-ns",
                PullEvent::StartElement { .. } => "start",
                PullEvent::EndElement { .. } => "end",
                PullEvent::Text { .. } => "text",
                PullEvent::CData { .. } => "cdata",
                PullEvent::Comment { .. } => "comment",
                PullEvent::ProcessingInstruction { .. } => "pi",
            })
            .collect()
    }

    #[test]
    fn nested_event_order() {
        assert_eq!(
            event_names("<r>t<a/>u</r>"),
            vec!["start", "text", "start", "end", "text", "end"]
        );
    }

    #[test]
    fn attributes_and_namespaces() {
        let mut p = PullParser::new(r#"<a:r xmlns:a="urn:a" a:k="v"/>"#);
        assert!(matches!(
            p.next_event().unwrap(),
            Some(PullEvent::StartNamespace { .. })
        ));
        match p.next_event().unwrap().unwrap() {
            PullEvent::StartElement {
                name,
                attributes,
                namespace_declarations,
                ..
            } => {
                assert_eq!(name.namespace_uri.as_deref(), Some("urn:a"));
                assert_eq!(attributes.len(), 1);
                assert_eq!(attributes[0].name.namespace_uri.as_deref(), Some("urn:a"));
                assert_eq!(namespace_declarations.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn namespace_balance() {
        assert_eq!(
            event_names(r#"<r xmlns="urn"><a xmlns:p="urn:p"/></r>"#),
            vec!["start-ns", "start", "start-ns", "start", "end", "end-ns", "end", "end-ns"]
        );
    }

    #[test]
    fn end_element_carries_name_and_depth() {
        let events: Vec<_> = PullParser::new(r#"<r><a:b xmlns:a="urn:a"/><c></c></r>"#)
            .map(|e| e.unwrap())
            .collect();
        let ends: Vec<(String, Option<String>, u32)> = events
            .iter()
            .filter_map(|e| match e {
                PullEvent::EndElement { name, depth, .. } => Some((
                    name.local_name.to_string(),
                    name.namespace_uri.as_ref().map(|u| u.to_string()),
                    *depth,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![
                ("b".to_string(), Some("urn:a".to_string()), 1),
                ("c".to_string(), None, 1),
                ("r".to_string(), None, 0),
            ]
        );
    }

    #[test]
    fn text_cdata_comment_pi_events() {
        assert_eq!(
            event_names("<r>t<![CDATA[c]]><!--m--><?pi x?></r>"),
            vec!["start", "text", "cdata", "comment", "pi", "end"]
        );
    }

    #[test]
    fn empty_entity_expansion_is_not_end_of_document() {
        // Regression: an entity expanding to nothing produced a text run with
        // no event, which next_event misread as end-of-document (W3C
        // valid-sa-023/085/086, rmt-e2e-15a).
        assert_eq!(
            event_names(r#"<!DOCTYPE r [<!ENTITY e "">]><r>&e;</r>"#),
            vec!["doctype", "start", "end"]
        );
    }

    #[test]
    fn ns_scope_unwinds_on_resolution_error() {
        // Regression (F-2): a start tag that pushes a namespace scope
        // (`xmlns:a`) and then fails name resolution (undeclared prefix `b` on
        // an attribute) must pop that scope before returning the error, keeping
        // push_scope/pop_scope balanced. Before the fix the scope leaked
        // (depth 2 instead of the baseline 1).
        let mut p = PullParser::new(r#"<r xmlns:a="urn:a" b:k="v"/>"#);
        let mut errored = false;
        loop {
            match p.next_event() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    errored = true;
                    break;
                }
            }
        }
        assert!(errored, "undeclared attribute prefix should error");
        assert_eq!(
            p.core.ns_resolver.as_ref().unwrap().scope_depth(),
            1,
            "namespace scope leaked after a resolution error"
        );
    }

    #[test]
    fn fused_after_error() {
        let mut p = PullParser::new("<r></x><!--ok-->");
        assert!(matches!(
            p.next_event(),
            Ok(Some(PullEvent::StartElement { .. }))
        ));
        assert!(p.next_event().is_err());
        assert!(matches!(p.next_event(), Ok(None)));
        assert!(matches!(p.next_event(), Ok(None)));
    }

    #[test]
    fn rejects_mismatched_end_tag() {
        let err = PullParser::new("<r></x>")
            .collect::<XmlResult<Vec<_>>>()
            .expect_err("mismatched tag should fail");
        assert!(err.to_string().contains("Mismatched end tag"));
    }

    #[test]
    fn rejects_duplicate_doctype() {
        let err = PullParser::new(r#"<!DOCTYPE a SYSTEM "a.dtd"><!DOCTYPE b SYSTEM "b.dtd"><r/>"#)
            .collect::<XmlResult<Vec<_>>>()
            .expect_err("duplicate DOCTYPE should fail");
        assert!(err.to_string().contains("Only one DOCTYPE"));
    }

    #[test]
    fn pull_dom_matches_normal_dom() {
        let xml = r#"<?xml version="1.0"?><!--p--><r a="1"><a>t</a><![CDATA[c]]></r>"#;
        let from_pull = parse_document(xml).unwrap();
        let normal = crate::Parser::new().parse(xml).unwrap();
        assert_eq!(from_pull.to_xml(), normal.to_xml());
        assert_eq!(
            from_pull.node_range(from_pull.document_element().unwrap()),
            normal.node_range(normal.document_element().unwrap())
        );
    }

    #[test]
    fn document_from_pull_rejects_consumed_parser() {
        let xml = "<?xml version=\"1.0\"?><r><a/></r>";
        let mut p = PullParser::new(xml);
        assert!(matches!(
            p.next_event(),
            Ok(Some(PullEvent::XmlDeclaration(_)))
        ));
        let err = document_from_pull(xml, p).expect_err("consumed parser must be rejected");
        assert!(err.to_string().contains("unconsumed"), "{err}");
        // A fresh parser over the same input still builds the full document.
        let from_pull = document_from_pull(xml, PullParser::new(xml)).unwrap();
        let direct = crate::Parser::new().parse(xml).unwrap();
        assert_eq!(from_pull.to_xml(), direct.to_xml());
        assert!(from_pull.xml_declaration.is_some());
    }

    #[test]
    fn direct_dom_sets_ranges_doctype_and_declaration() {
        let xml = "<?xml version=\"1.0\"?><!DOCTYPE r><r><a/>x<!--c--><?p d?></r>";
        let doc = crate::Parser::new().parse(xml).unwrap();
        assert_eq!(doc.xml_declaration.as_ref().unwrap().version, "1.0");
        assert_eq!(doc.doctype.as_deref(), Some("<!DOCTYPE r>"));
        let root = doc.document_element().unwrap();
        assert_eq!(doc.node_source(root), Some("<r><a/>x<!--c--><?p d?></r>"));
        let kids = doc.children(root);
        assert_eq!(doc.node_source(kids[0]), Some("<a/>"));
        assert_eq!(doc.node_source(kids[1]), Some("x"));
        assert_eq!(doc.node_source(kids[2]), Some("<!--c-->"));
        assert_eq!(doc.node_source(kids[3]), Some("<?p d?>"));
        assert_eq!(doc.node_range(doc.root()), Some(0..xml.len()));
    }
}
