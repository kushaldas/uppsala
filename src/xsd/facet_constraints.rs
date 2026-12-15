//! Datatypes §4.3. Check each restriction against its immediate base after
//! composition. Retain one effective value per single-valued facet while
//! walking named types, without copying ancestor patterns or enumerations.

use super::builtins::{
    compare_facet_values, validate_builtin_value, whitespace_for_type, ValueContext,
};
use super::facet_resolution::TypeKey;
use super::identity::AtomicKey;
use super::types::*;
use super::XsdValidator;
use crate::{Document, NodeId, XmlError, XmlResult};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::Arc,
};

type NamedRules<'a> = HashMap<&'a TypeKey, Rules<'a>>;
type EnumKey = Vec<AtomicKey>;

/// Summary of the most recent validated enumeration set along a chain of
/// consecutive enumeration-only restrictions.
///
/// Each valid enumeration restriction is a subset of its parent in value space.
/// Validating a descendant literal therefore needs only:
/// 1. Lexical/non-enumeration validation against `lexical_base` (or the
///    facet-free base datatype when `None`), and
/// 2. O(1) membership in `allowed` under `ws`.
///
/// Any non-enumeration facet step invalidates this summary.
#[derive(Clone)]
struct EnumSummary<'a> {
    lexical_base: Option<&'a TypeKey>,
    ws: WhiteSpaceHandling,
    allowed: Arc<HashSet<EnumKey>>,
}

#[derive(Clone, Default)]
pub(super) struct Rules<'a> {
    length: Option<Limit<usize>>,
    min_length: Option<Limit<usize>>,
    max_length: Option<Limit<usize>>,
    total: Option<Limit<usize>>,
    fraction: Option<Limit<usize>>,
    whitespace: Option<Limit<WhiteSpaceHandling>>,
    lower: Option<Bound<'a>>,
    upper: Option<Bound<'a>>,
    // The strongest endpoint governs the range. Fixed applies only
    // to the named facet, indexed by side and inclusivity (§3.16.6.4).
    fixed_bounds: [[bool; 2]; 2],
    // These can exclude a bound even if it is in range.
    check_value: bool,
    // Shared summary for consecutive enumeration-only restrictions.
    enum_summary: Option<EnumSummary<'a>>,
}

#[derive(Clone, Copy)]
struct Limit<T> {
    value: T,
    fixed: bool,
}
#[derive(Clone, Copy)]
struct Bound<'a> {
    text: &'a str,
    inclusive: bool,
}

fn invalid(name: &str) -> XmlError {
    XmlError::validation(format!("Invalid {name} facet restriction"))
}

fn restrict<T: Copy + Ord>(
    slot: &mut Option<Limit<T>>,
    name: &str,
    value: T,
    order: Ordering,
    fixed: bool,
) -> XmlResult<()> {
    if let Some(old) = slot {
        if old.value != value && (old.fixed || value.cmp(&old.value) != order) {
            return Err(invalid(name));
        }
    }
    *slot = Some(Limit {
        value,
        fixed: fixed || slot.is_some_and(|x| x.fixed),
    });
    Ok(())
}

impl<'a> Rules<'a> {
    fn apply(
        &mut self,
        facets: &'a FacetSet,
        base: &BuiltInType,
        mut literal: impl FnMut(
            usize,
            &str,
            &ValueConstraint,
            Option<&EnumSummary<'a>>,
            bool,
        ) -> XmlResult<Option<EnumKey>>,
        mut builtin: impl FnMut(&str, &str) -> XmlResult<()>,
        summary_context: impl Fn(
            usize,
            Option<&EnumSummary<'a>>,
            Option<WhiteSpaceHandling>,
        ) -> Option<(Option<&'a TypeKey>, WhiteSpaceHandling)>,
    ) -> XmlResult<()> {
        use Facet::*;
        if super::facet_resolution::list_builtin(base) {
            self.min_length.get_or_insert(Limit {
                value: 1,
                fixed: false,
            });
        }
        let (min, max) = super::builtins::integer_bounds(base);
        let inclusive = |text| Bound {
            text,
            inclusive: true,
        };
        self.lower = self.lower.or_else(|| min.map(inclusive));
        self.upper = self.upper.or_else(|| max.map(inclusive));
        for (i, step) in facets.steps.iter().enumerate() {
            let end = facets.steps.get(i + 1).map_or(facets.len(), |s| s.start);
            let step_facets = &facets[step.start..end];
            let fixed = |name: &str| step.fixed.iter().any(|f| f == name);
            let inherited = self.clone();
            let mut enum_count = 0usize;
            let mut has_non_enum = false;
            for facet in step_facets {
                if matches!(facet, Enumeration(_)) {
                    enum_count += 1;
                } else {
                    has_non_enum = true;
                }
            }
            let summary_meta = if enum_count == 1 && !has_non_enum {
                summary_context(
                    step.start,
                    inherited.enum_summary.as_ref(),
                    inherited.whitespace.map(|w| w.value),
                )
            } else {
                None
            };
            let mut next_allowed: Option<HashSet<EnumKey>> = None;
            let mut seen = [false; 2];
            for facet in step_facets {
                match facet {
                    Enumeration(values) => {
                        let collect = summary_meta.is_some();
                        let mut keys = if collect {
                            HashSet::with_capacity(values.len())
                        } else {
                            HashSet::new()
                        };
                        for v in values {
                            if let Some(key) = literal(
                                step.start,
                                "enumeration",
                                v,
                                inherited.enum_summary.as_ref(),
                                collect,
                            )? {
                                keys.insert(key);
                            }
                        }
                        if collect {
                            next_allowed = Some(keys);
                        }
                        self.check_value = true;
                    }
                    Pattern(_) => self.check_value = true,
                    Length(n) => restrict(
                        &mut self.length,
                        "length",
                        *n,
                        Ordering::Equal,
                        fixed("length"),
                    )?,
                    MinLength(n) => restrict(
                        &mut self.min_length,
                        "minLength",
                        *n,
                        Ordering::Greater,
                        fixed("minLength"),
                    )?,
                    MaxLength(n) => restrict(
                        &mut self.max_length,
                        "maxLength",
                        *n,
                        Ordering::Less,
                        fixed("maxLength"),
                    )?,
                    WhiteSpace(mode) => {
                        if *mode < whitespace_for_type(base) {
                            return Err(invalid("whiteSpace"));
                        }
                        restrict(
                            &mut self.whitespace,
                            "whiteSpace",
                            *mode,
                            Ordering::Greater,
                            fixed("whiteSpace"),
                        )?;
                    }
                    TotalDigits(n) => {
                        self.check_value = true;
                        restrict(
                            &mut self.total,
                            "totalDigits",
                            *n,
                            Ordering::Less,
                            fixed("totalDigits"),
                        )?;
                    }
                    FractionDigits(n) => {
                        self.check_value = true;
                        restrict(
                            &mut self.fraction,
                            "fractionDigits",
                            *n,
                            Ordering::Less,
                            fixed("fractionDigits"),
                        )?;
                    }
                    MinInclusive(text) | MaxInclusive(text) | MinExclusive(text)
                    | MaxExclusive(text) => {
                        let (name, lower, inclusive) = match facet {
                            MinInclusive(_) => ("minInclusive", true, true),
                            MinExclusive(_) => ("minExclusive", true, false),
                            MaxInclusive(_) => ("maxInclusive", false, true),
                            _ => ("maxExclusive", false, false),
                        };
                        if std::mem::replace(&mut seen[lower as usize], true) {
                            return Err(invalid(name));
                        }
                        builtin(name, text)?;
                        // An exclusive endpoint must be strictly inside the
                        // opposite inherited limit (§§4.3.8.4 and 4.3.9.4).
                        // A sibling endpoint is checked after the whole step.
                        let opposite = if lower {
                            inherited.upper
                        } else {
                            inherited.lower
                        };
                        if let Some(other) = opposite {
                            let expected = if lower {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            };
                            if !inclusive
                                && compare_facet_values(text, other.text, base) != Some(expected)
                            {
                                return Err(invalid(name));
                            }
                        }
                        let slot = if lower {
                            &mut self.lower
                        } else {
                            &mut self.upper
                        };
                        let was_fixed = &mut self.fixed_bounds[lower as usize][inclusive as usize];
                        let mut unchanged = false;
                        if let Some(old) = slot {
                            let order = compare_facet_values(text, old.text, base)
                                .ok_or_else(|| invalid(name))?;
                            unchanged = order.is_eq() && inclusive == old.inclusive;
                            if (!unchanged && *was_fixed)
                                || (order.is_eq() && inclusive && !old.inclusive)
                                || (if lower { order.is_lt() } else { order.is_gt() })
                            {
                                return Err(invalid(name));
                            }
                        }
                        // A repeated exclusive limit need not itself be a
                        // member of the restricted value space (§§4.3.8–9).
                        if inherited.check_value && (!unchanged || inclusive) {
                            literal(
                                step.start,
                                name,
                                &ValueConstraint {
                                    text: text.to_owned(),
                                    bindings: Default::default(),
                                    is_fixed: false,
                                },
                                inherited.enum_summary.as_ref(),
                                false,
                            )?;
                        }
                        // Switching back after a tighter intervening facet
                        // cannot restore the old fixed value without widening.
                        *was_fixed |= fixed(name);
                        *slot = Some(Bound { text, inclusive });
                    }
                }
            }
            if let (Some((lexical_base, ws)), Some(allowed)) = (summary_meta, next_allowed) {
                self.enum_summary = Some(EnumSummary {
                    lexical_base,
                    ws,
                    allowed: Arc::new(allowed),
                });
            } else if has_non_enum || enum_count != 0 {
                // Any non-enumeration facet or unsummarizable enumeration step
                // can change lexical or value membership; invalidate summary.
                self.enum_summary = None;
            }
            if let (Some(lo), Some(hi)) = (self.lower, self.upper) {
                match compare_facet_values(lo.text, hi.text, base) {
                    Some(Ordering::Less) => {}
                    // Inclusive siblings define a singleton. Exclusive
                    // siblings can define an empty interval (§4.3.8.4).
                    Some(Ordering::Equal) if lo.inclusive == hi.inclusive => {}
                    _ => {
                        return Err(invalid(
                            "minInclusive/minExclusive and maxInclusive/maxExclusive",
                        ))
                    }
                }
            }
            if matches!((self.fraction, self.total), (Some(f), Some(t)) if f.value > t.value) {
                return Err(invalid("fractionDigits and totalDigits"));
            }
            if matches!((self.min_length, self.max_length), (Some(m), Some(n)) if m.value > n.value)
            {
                return Err(invalid("minLength and maxLength"));
            }
            // A length may coexist only with a compatible min/max
            // already specified on an ancestor without length (§4.3.1.4).
            if let Some(len) = self.length {
                for (limit, old, min) in [
                    (self.min_length, inherited.min_length, true),
                    (self.max_length, inherited.max_length, false),
                ] {
                    if let Some(n) = limit {
                        if old.is_none_or(|o| o.value != n.value)
                            || (if min {
                                n.value > len.value
                            } else {
                                n.value < len.value
                            })
                        {
                            return Err(invalid("length with minLength or maxLength"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn bound_validator<'a>(
    doc: &'a Document,
    node: NodeId,
    base: &'a BuiltInType,
) -> impl Fn(&str, &str) -> XmlResult<()> + 'a {
    move |name, text| {
        let mut errors = Vec::new();
        validate_builtin_value(
            text,
            base,
            doc,
            ValueContext::new(node, None),
            &mut errors,
            false,
        );
        if errors.is_empty() {
            Ok(())
        } else {
            Err(invalid(name))
        }
    }
}

impl XsdValidator {
    pub(super) fn named_facet_rules(
        &self,
        doc: &Document,
        node: NodeId,
    ) -> XmlResult<NamedRules<'_>> {
        let mut rules = HashMap::new();
        let mut chain = Vec::new();
        for key in self.types.keys() {
            let mut next = Some(key);
            while let Some(k) = next {
                if rules.contains_key(k) {
                    break;
                }
                let Some(td) = self.types.get(k) else { break };
                chain.push((k, td));
                if chain.len() > self.types.len() {
                    return Err(XmlError::validation("Circular facet derivation"));
                }
                next = match td {
                    TypeDef::Simple(st) => st.base_type_ref.as_ref(),
                    TypeDef::Complex(ct) if ct.explicit_simple_content => ct.base_type.as_ref(),
                    _ => None,
                };
            }
            while let Some((k, td)) = chain.pop() {
                let state = match td {
                    TypeDef::Simple(st) => self.check_simple_facets(doc, node, st, &rules)?,
                    TypeDef::Complex(ct) => self.check_complex_facets(doc, node, ct, &rules)?,
                };
                rules.insert(k, state);
            }
        }
        Ok(rules)
    }

    pub(super) fn check_simple_facets<'a>(
        &'a self,
        doc: &Document,
        node: NodeId,
        st: &'a SimpleTypeDef,
        rules: &NamedRules<'a>,
    ) -> XmlResult<Rules<'a>> {
        if let Some(item) = &st.inline_item {
            self.check_simple_facets(doc, node, item, rules)?;
        }
        if let Some(UnionMembers::Local(members)) = st.union_members.as_deref() {
            for member in members.iter() {
                if let TypeRef::Inline(td) = member {
                    if let TypeDef::Simple(inner) = td.as_ref() {
                        self.check_simple_facets(doc, node, inner, rules)?;
                    }
                }
            }
        }
        let mut state = st
            .base_type_ref
            .as_ref()
            .and_then(|k| rules.get(k))
            .cloned()
            .unwrap_or_default();
        let effective_ws = |inherited_ws: Option<WhiteSpaceHandling>| {
            if st.is_list {
                WhiteSpaceHandling::Collapse
            } else {
                inherited_ws.unwrap_or_else(|| whitespace_for_type(&st.base))
            }
        };
        // Only the preceding steps constrain the literal. In particular,
        // never validate an enumeration against itself or a sibling pattern.
        let mut prefix = None;
        let mut lexical_stub: Option<SimpleTypeDef> = None;
        let mut cached_kind: Option<(WhiteSpaceHandling, super::validation::SimpleValueKind)> =
            None;
        let inherited_ws_initial = state.whitespace.map(|w| w.value);
        state.apply(
            &st.facets,
            &st.base,
            |start, name, value, summary, collect_key| {
                // QName syntax and prefix binding were checked during resolution.
                // Declaration lookup needs the complete composed symbol space.
                if st.base == BuiltInType::NOTATION
                    && !st.is_list
                    && st.union_members.is_none()
                    && !ValueContext::new(node, Some(value))
                        .expanded_name(value.text.trim_matches(crate::parser::is_xml_whitespace))
                        .is_some_and(|(ns, local)| {
                            self.notations
                                .contains(&(ns.map(str::to_owned), local.to_owned()))
                        })
                {
                    return Err(XmlError::validation(format!(
                        "Undeclared NOTATION '{}' in enumeration facet",
                        value.text
                    )));
                }
                let ctx = ValueContext::new(node, Some(value));
                if let Some(summary) = summary {
                    // Fast O(1) path for consecutive enumeration-only steps:
                    // validate lexical/non-enum rules against `lexical_base`
                    // (or the facet-free base datatype) and check value-space
                    // membership in the immediately preceding enumeration set.
                    let mut errors = Vec::new();
                    match summary.lexical_base {
                        Some(lex_key) => {
                            let Some(TypeDef::Simple(lex_st)) = self.types.get(lex_key) else {
                                return Err(invalid(name));
                            };
                            if st.base == BuiltInType::NOTATION {
                                let stub = lexical_stub.get_or_insert_with(|| {
                                    let mut b = lex_st.clone();
                                    b.base = BuiltInType::QName;
                                    b
                                });
                                self.validate_simple_type_value(
                                    &value.text,
                                    stub,
                                    doc,
                                    ctx,
                                    &mut errors,
                                );
                            } else {
                                self.validate_simple_type_value(
                                    &value.text,
                                    lex_st,
                                    doc,
                                    ctx,
                                    &mut errors,
                                );
                            }
                        }
                        None => {
                            let stub = lexical_stub.get_or_insert_with(|| {
                                let mut b = st.clone();
                                b.base_type_ref = None;
                                if b.base == BuiltInType::NOTATION {
                                    b.base = BuiltInType::QName;
                                }
                                b.facets.values.clear();
                                b
                            });
                            self.validate_simple_type_value(
                                &value.text,
                                stub,
                                doc,
                                ctx,
                                &mut errors,
                            );
                        }
                    }
                    if !errors.is_empty() {
                        return Err(invalid(name));
                    }
                    let kind = match &cached_kind {
                        Some((ws, k)) if *ws == summary.ws => k,
                        _ => {
                            cached_kind =
                                Some((summary.ws, self.kind_with_whitespace(st, summary.ws)));
                            &cached_kind.as_ref().unwrap().1
                        }
                    };
                    let Some(key) = self.typed_value(doc, ctx, &value.text, kind) else {
                        return Err(invalid(name));
                    };
                    if !summary.allowed.contains(&key) {
                        return Err(invalid(name));
                    }
                    return Ok(collect_key.then_some(key));
                }

                let base = prefix.get_or_insert_with(|| {
                    let mut b = st.clone();
                    // The enumeration literal itself is the one exception
                    // to the enumeration prerequisite (Datatypes §3.3.19).
                    if b.base == BuiltInType::NOTATION {
                        b.base = BuiltInType::QName;
                    }
                    b.facets.values.clear();
                    b
                });
                let from = base.facets.len();
                base.facets
                    .values
                    .extend_from_slice(&st.facets[from..start]);
                let mut errors = Vec::new();
                self.validate_simple_type_value(&value.text, base, doc, ctx, &mut errors);
                if !errors.is_empty() {
                    return Err(invalid(name));
                }
                if collect_key {
                    let ws = effective_ws(inherited_ws_initial);
                    let kind = match &cached_kind {
                        Some((k_ws, k)) if *k_ws == ws => k,
                        _ => {
                            cached_kind = Some((ws, self.kind_with_whitespace(st, ws)));
                            &cached_kind.as_ref().unwrap().1
                        }
                    };
                    let key = self
                        .typed_value(doc, ctx, &value.text, kind)
                        .ok_or_else(|| invalid(name))?;
                    Ok(Some(key))
                } else {
                    Ok(None)
                }
            },
            bound_validator(doc, node, &st.base),
            |start, inherited_summary, inherited_ws| {
                // Only build/propagate a summary when all preceding facets
                // are accounted for by `inherited_summary` or `base_type_ref`.
                if let Some(summary) = inherited_summary {
                    Some((summary.lexical_base, summary.ws))
                } else if start == 0 {
                    // Only named simple bases (or direct built-in bases without
                    // inline list item facets that descendants do not copy) can
                    // serve as `lexical_base`.
                    let lexical_base = match st.base_type_ref.as_ref() {
                        Some(k) if matches!(self.types.get(k), Some(TypeDef::Simple(_))) => Some(k),
                        Some(_) => return None,
                        None if st.item_type_ref.is_some() || st.inline_item.is_some() => {
                            return None;
                        }
                        None => None,
                    };
                    Some((lexical_base, effective_ws(inherited_ws)))
                } else {
                    None
                }
            },
        )?;
        Ok(state)
    }

    pub(super) fn check_complex_facets<'a>(
        &'a self,
        doc: &Document,
        node: NodeId,
        ct: &'a ComplexTypeDef,
        rules: &NamedRules<'a>,
    ) -> XmlResult<Rules<'a>> {
        let mut state = ct
            .base_type
            .as_ref()
            .and_then(|k| rules.get(k))
            .cloned()
            .unwrap_or_default();
        if !ct.simple_facets.is_empty() {
            let ContentModel::SimpleContent(base) = &ct.content else {
                return Err(invalid("simpleContent"));
            };
            let kind = self
                .simple_value_kind(base, self.resolve_type(base))
                .ok_or_else(|| invalid("simpleContent"))?;
            state.apply(
                &ct.simple_facets,
                &kind.base,
                |_, name, value, summary, collect_key| {
                    if let Some(summary) = summary {
                        let ctx = ValueContext::new(node, Some(value));
                        let mut errors = Vec::new();
                        match summary.lexical_base {
                            Some(lex_key) => {
                                let Some(TypeDef::Simple(lex_st)) = self.types.get(lex_key) else {
                                    self.check_default(doc, node, name, base, value, false)?;
                                    return Ok(None);
                                };
                                if kind.base == BuiltInType::NOTATION {
                                    let mut stub = lex_st.clone();
                                    stub.base = BuiltInType::QName;
                                    self.validate_simple_type_value(
                                        &value.text,
                                        &stub,
                                        doc,
                                        ctx,
                                        &mut errors,
                                    );
                                } else {
                                    self.validate_simple_type_value(
                                        &value.text,
                                        lex_st,
                                        doc,
                                        ctx,
                                        &mut errors,
                                    );
                                }
                            }
                            None => {
                                // Validate lexical rules of the base without re-walking enumerations.
                                if let Some(item_bt) = &kind.item {
                                    let norm = super::builtins::apply_whitespace_normalization(
                                        &value.text,
                                        &summary.ws,
                                    );
                                    let mut any_token = false;
                                    for token in crate::parser::xml_tokens(&norm) {
                                        any_token = true;
                                        if let Some(members) = &kind.union {
                                            self.validate_union(
                                                token,
                                                members,
                                                doc,
                                                ctx,
                                                &mut errors,
                                            );
                                        } else {
                                            validate_builtin_value(
                                                token,
                                                item_bt,
                                                doc,
                                                ctx,
                                                &mut errors,
                                                self.lenient,
                                            );
                                        }
                                    }
                                    if !any_token
                                        && super::facet_resolution::list_builtin(&kind.base)
                                    {
                                        validate_builtin_value(
                                            &norm,
                                            &kind.base,
                                            doc,
                                            ctx,
                                            &mut errors,
                                            self.lenient,
                                        );
                                    }
                                } else if let Some(members) = &kind.union {
                                    self.validate_union(
                                        &value.text,
                                        members,
                                        doc,
                                        ctx,
                                        &mut errors,
                                    );
                                } else {
                                    let bt = if kind.base == BuiltInType::NOTATION {
                                        &BuiltInType::QName
                                    } else {
                                        &kind.base
                                    };
                                    validate_builtin_value(
                                        &value.text,
                                        bt,
                                        doc,
                                        ctx,
                                        &mut errors,
                                        self.lenient,
                                    );
                                }
                            }
                        }
                        if !errors.is_empty() {
                            return Err(invalid(name));
                        }
                        let mut check_kind = kind.clone();
                        check_kind.ws = summary.ws;
                        let Some(key) = self.typed_value(doc, ctx, &value.text, &check_kind) else {
                            return Err(invalid(name));
                        };
                        if !summary.allowed.contains(&key) {
                            return Err(invalid(name));
                        }
                        return Ok(collect_key.then_some(key));
                    }
                    self.check_default(doc, node, name, base, value, false)?;
                    Ok(None)
                },
                bound_validator(doc, node, &kind.base),
                |start, inherited_summary, _| {
                    if start == 0 {
                        inherited_summary.map(|s| (s.lexical_base, s.ws))
                    } else {
                        None
                    }
                },
            )?;
        }
        Ok(state)
    }
}
