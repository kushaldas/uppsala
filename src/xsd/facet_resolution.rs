//! Simple-type base and list item-type resolution helpers.
//!
//! When a named or inline `<xs:simpleType>` restricts a user-defined base type
//! or declares a `<xs:list itemType="...">` referencing a user-defined simple
//! type (in the same or an imported namespace), the expanded QName is recorded
//! during parsing and resolved after schema composition completes.

use std::collections::{HashMap, HashSet};

use crate::error::{XmlError, XmlResult};

use super::types::{
    AttributeDecl, BuiltInType, ContentModel, Facet, Particle, ParticleKind, SimpleTypeDef,
    TypeDef, TypeRef, UnionMembers, WhiteSpaceHandling,
};

/// Expanded QName key `(namespace_uri, local_name)`.
pub(super) type TypeKey = (Option<String>, String);

/// Lightweight resolved metadata for a named simple type, used to resolve
/// inline simple types without cloning facet vectors.
pub(super) struct SimpleTypeMeta {
    pub(super) base: BuiltInType,
    pub(super) is_list: bool,
    pub(super) item_type: Option<BuiltInType>,
    union_source: Option<TypeKey>,
    contains_list: bool,
    final_union: bool,
    final_list: bool,
    final_restriction: bool,
}

fn format_qname(key: &TypeKey) -> String {
    match &key.0 {
        Some(ns) if !ns.is_empty() => format!("{{{ns}}}{}", key.1),
        _ => key.1.clone(),
    }
}

enum VisitStep {
    Enter(TypeKey),
    Finish(TypeKey),
}

/// Resolve named simple types in post-order. Include references nested in
/// anonymous union members in the same graph as restriction and list edges,
/// so indirect cycles fail during schema construction (§3.16.6.2).
pub(super) fn resolve_named_simple_types(
    types: &mut super::types::QNameMap<TypeDef>,
) -> XmlResult<HashMap<TypeKey, SimpleTypeMeta>> {
    let keys: Vec<_> = types
        .iter()
        .filter(|(_, td)| matches!(td, TypeDef::Simple(_)))
        .map(|(key, _)| key.clone())
        .collect();
    let mut visiting = HashSet::new();
    let mut resolved = HashMap::new();
    let mut stack = Vec::new();

    for root_key in keys {
        stack.push(VisitStep::Enter(root_key));
        while let Some(step) = stack.pop() {
            match step {
                VisitStep::Enter(key) => {
                    if resolved.contains_key(&key) {
                        continue;
                    }
                    let Some(TypeDef::Simple(st)) = types.get(&key) else {
                        // The referring component reports the specific missing type.
                        continue;
                    };
                    if !visiting.insert(key.clone()) {
                        return Err(XmlError::validation(format!(
                            "Circular simpleType derivation involving '{}'",
                            format_qname(&key)
                        )));
                    }
                    stack.push(VisitStep::Finish(key));
                    let mut pending = vec![st];
                    while let Some(st) = pending.pop() {
                        pending.extend(st.inline_item.as_deref());
                        for reference in
                            [&st.base_type_ref, &st.item_type_ref].into_iter().flatten()
                        {
                            stack.push(VisitStep::Enter(reference.clone()));
                        }
                        if let Some(UnionMembers::Local(members)) = st.union_members.as_deref() {
                            for member in members.iter() {
                                match member {
                                    TypeRef::Named(ns, name) => {
                                        stack.push(VisitStep::Enter((ns.clone(), name.clone())))
                                    }
                                    TypeRef::Inline(td) => {
                                        if let TypeDef::Simple(inner) = td.as_ref() {
                                            pending.push(inner);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                VisitStep::Finish(key) => {
                    let Some(TypeDef::Simple(st)) = types.get_mut(&key) else {
                        unreachable!()
                    };
                    resolve_inline_simple_type(st, &resolved)?;
                    visiting.remove(&key);
                    let union_source = st.union_members.as_deref().map(|members| match members {
                        UnionMembers::Local(_) => key.clone(),
                        UnionMembers::Named(source) => source.clone(),
                    });
                    resolved.insert(
                        key,
                        SimpleTypeMeta {
                            base: st.base.clone(),
                            is_list: st.is_list,
                            item_type: st.item_type.clone(),
                            union_source,
                            contains_list: st.contains_list,
                            final_union: st.final_union,
                            final_list: st.final_list,
                            final_restriction: st.final_restriction,
                        },
                    );
                }
            }
        }
    }
    Ok(resolved)
}

pub(super) fn list_builtin(bt: &BuiltInType) -> bool {
    matches!(
        bt,
        BuiltInType::NMTOKENS | BuiltInType::IDREFS | BuiltInType::ENTITIES
    )
}

/// Resolve base-type and list item-type references on a single inline
/// `SimpleTypeDef` against the already-resolved named simple-type metadata.
///
/// Retains `base_type_ref` and `item_type_ref` links so validation walks
/// inherited facets without cloning them into every inline type.
fn resolve_inline_simple_type(
    st: &mut SimpleTypeDef,
    named_simple_meta: &HashMap<TypeKey, SimpleTypeMeta>,
) -> XmlResult<()> {
    // Structures §3.16.1 reserves the complex base for xs:anySimpleType itself.
    if st.base == BuiltInType::AnyType {
        return Err(XmlError::validation(
            "Invalid simpleType base xs:anyType (complex type)",
        ));
    }
    if let Some(UnionMembers::Local(members)) = st.union_members.as_deref_mut() {
        for member in std::sync::Arc::make_mut(members) {
            let has_list = match member {
                TypeRef::BuiltIn(BuiltInType::AnyType | BuiltInType::AnySimpleType) => {
                    return Err(XmlError::validation("Invalid special union member type"))
                }
                TypeRef::BuiltIn(bt) => list_builtin(bt),
                TypeRef::Named(ns, name) => {
                    let key = (ns.clone(), name.clone());
                    let meta = named_simple_meta.get(&key).ok_or_else(|| {
                        XmlError::validation(format!(
                            "Unresolved union member '{}'",
                            format_qname(&key)
                        ))
                    })?;
                    if meta.final_union {
                        return Err(XmlError::validation("Union membership blocked by final"));
                    }
                    meta.contains_list
                }
                TypeRef::Inline(td) => {
                    let TypeDef::Simple(inner) = std::sync::Arc::make_mut(td) else {
                        return Err(XmlError::validation("Union members must be simple types"));
                    };
                    resolve_inline_simple_type(inner, named_simple_meta)?;
                    if inner.final_union {
                        return Err(XmlError::validation("Union membership blocked by final"));
                    }
                    inner.contains_list
                }
            };
            if st.is_list && has_list {
                return Err(XmlError::validation(
                    "A list item union cannot contain a list",
                ));
            }
            st.contains_list |= has_list;
        }
    }
    if let Some(ref base_key) = st.base_type_ref {
        let base_meta = named_simple_meta.get(base_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved simpleType base '{}'",
                format_qname(base_key)
            ))
        })?;
        if base_meta.final_restriction {
            return Err(XmlError::validation(
                "Simple type restriction blocked by final",
            ));
        }
        st.union_members = base_meta
            .union_source
            .clone()
            .map(|key| Box::new(UnionMembers::Named(key)));
        st.contains_list = base_meta.contains_list;
        st.base = base_meta.base.clone();
        if base_meta.is_list {
            st.is_list = true;
            if st.item_type.is_none() {
                st.item_type = base_meta.item_type.clone();
            }
        }
    }

    if let Some(item) = &mut st.inline_item {
        resolve_inline_simple_type(item, named_simple_meta)?;
        if item.contains_list || item.final_list {
            return Err(XmlError::validation("Invalid inline list item type"));
        }
        st.item_type = Some(item.base.clone());
        st.union_members = item.union_members.clone();
    }

    if let Some(ref item_key) = st.item_type_ref {
        let item_meta = named_simple_meta.get(item_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved list itemType '{}'",
                format_qname(item_key)
            ))
        })?;
        if item_meta.contains_list || item_meta.final_list {
            return Err(XmlError::validation("Invalid list item type"));
        }
        st.union_members = item_meta
            .union_source
            .clone()
            .map(|key| Box::new(UnionMembers::Named(key)));
        st.item_type = Some(item_meta.base.clone());
    }

    if st.item_type.as_ref().is_some_and(|bt| {
        list_builtin(bt) || matches!(bt, BuiltInType::AnyType | BuiltInType::AnySimpleType)
    }) {
        return Err(XmlError::validation("Invalid built-in list item type"));
    }
    check_facets(
        &st.facets,
        &st.base,
        st.item_type.as_ref(),
        st.union_members.is_some(),
    )
}

/// Check the resolved variety (Datatypes §§2.4.1.2–3, 3.3–4). A list
/// whose items form a union still has the facets of a list.
pub(super) fn check_facets(
    facets: &[Facet],
    base: &BuiltInType,
    item: Option<&BuiltInType>,
    union: bool,
) -> XmlResult<()> {
    use BuiltInType::*;
    let list = item.is_some();
    let atomic = !list && !union;
    let decimal = atomic
        && matches!(
            base,
            Decimal
                | Integer
                | Long
                | Int
                | Short
                | Byte
                | NonNegativeInteger
                | PositiveInteger
                | NonPositiveInteger
                | NegativeInteger
                | UnsignedLong
                | UnsignedInt
                | UnsignedShort
                | UnsignedByte
        );
    let ordered = decimal
        || atomic
            && matches!(
                base,
                Float
                    | Double
                    | Duration
                    | DateTime
                    | Date
                    | Time
                    | GYear
                    | GYearMonth
                    | GMonth
                    | GMonthDay
                    | GDay
            );
    let length = list
        || atomic
            && matches!(
                base,
                String
                    | NormalizedString
                    | Token
                    | Language
                    | Name
                    | NCName
                    | NMTOKEN
                    | ID
                    | IDREF
                    | ENTITY
                    | HexBinary
                    | Base64Binary
                    | AnyURI
                    | QName
                    | NOTATION
            );
    for facet in facets {
        let (name, allowed) = match facet {
            Facet::Pattern(_) => continue,
            Facet::Enumeration(values) => {
                if atomic && *base == Boolean {
                    return Err(XmlError::validation(
                        "Invalid enumeration facet for boolean",
                    ));
                }
                // A union can select a non-QName member for an unbound token.
                if !union && matches!(item.unwrap_or(base), QName | NOTATION) {
                    for value in values {
                        let mut tokens = crate::parser::xml_tokens(&value.text);
                        if (!list && crate::parser::xml_tokens(&value.text).count() != 1)
                            || tokens.any(|token| {
                                !crate::writer::is_valid_xml_qname(token)
                                    || value
                                        .namespace(token.split_once(':').map_or("", |(p, _)| p))
                                        .is_none()
                            })
                        {
                            return Err(XmlError::validation(format!(
                                "Invalid QName or unbound prefix in enumeration '{}'",
                                value.text
                            )));
                        }
                    }
                }
                continue;
            }
            Facet::Length(_) => ("length", length),
            Facet::MinLength(_) => ("minLength", length),
            Facet::MaxLength(_) => ("maxLength", length),
            Facet::MinInclusive(_) => ("minInclusive", ordered),
            Facet::MaxInclusive(_) => ("maxInclusive", ordered),
            Facet::MinExclusive(_) => ("minExclusive", ordered),
            Facet::MaxExclusive(_) => ("maxExclusive", ordered),
            Facet::TotalDigits(n) => ("totalDigits", decimal && *n > 0),
            Facet::FractionDigits(n) => {
                ("fractionDigits", decimal && (*n == 0 || *base == Decimal))
            }
            Facet::WhiteSpace(mode) => (
                "whiteSpace",
                atomic || list && *mode == WhiteSpaceHandling::Collapse,
            ),
        };
        if !allowed {
            let variety = if list {
                "list"
            } else if union {
                "union"
            } else {
                "atomic"
            };
            return Err(XmlError::validation(format!(
                "Invalid {name} facet for {variety} type ({base:?})"
            )));
        }
    }
    Ok(())
}

/// Resolve inline simple types within a `TypeRef` (recursing into inline
/// complex types' attributes and content models).
pub(super) fn resolve_inline_simple_types_in_type_ref(
    type_ref: &mut TypeRef,
    named_simple_meta: &HashMap<TypeKey, SimpleTypeMeta>,
) -> XmlResult<()> {
    if let TypeRef::Inline(td) = type_ref {
        match std::sync::Arc::make_mut(td) {
            TypeDef::Simple(st) => resolve_inline_simple_type(st, named_simple_meta)?,
            TypeDef::Complex(ct) => {
                resolve_inline_simple_types_in_attributes(&mut ct.attributes, named_simple_meta)?;
                resolve_inline_simple_types_in_content_model(&mut ct.content, named_simple_meta)?;
            }
        }
    }
    Ok(())
}

/// Resolve inline simple types in a slice of attribute declarations.
pub(super) fn resolve_inline_simple_types_in_attributes(
    attributes: &mut [AttributeDecl],
    named_simple_meta: &HashMap<TypeKey, SimpleTypeMeta>,
) -> XmlResult<()> {
    for attr in attributes {
        resolve_inline_simple_types_in_type_ref(&mut attr.type_ref, named_simple_meta)?;
    }
    Ok(())
}

/// Resolve inline simple types in all particles within a content model.
pub(super) fn resolve_inline_simple_types_in_content_model(
    content: &mut ContentModel,
    named_simple_meta: &HashMap<TypeKey, SimpleTypeMeta>,
) -> XmlResult<()> {
    match content {
        ContentModel::Sequence(particles, _, _) | ContentModel::Choice(particles, _, _) => {
            resolve_inline_simple_types_in_particles(particles, named_simple_meta)?;
        }
        ContentModel::All(particles, _) => {
            resolve_inline_simple_types_in_particles(particles, named_simple_meta)?;
        }
        ContentModel::SimpleContent(type_ref) => {
            resolve_inline_simple_types_in_type_ref(type_ref, named_simple_meta)?;
        }
        ContentModel::Empty | ContentModel::Any => {}
    }
    Ok(())
}

/// Resolve inline simple types in all particles recursively.
fn resolve_inline_simple_types_in_particles(
    particles: &mut [Particle],
    named_simple_meta: &HashMap<TypeKey, SimpleTypeMeta>,
) -> XmlResult<()> {
    for particle in particles.iter_mut() {
        match &mut particle.kind {
            ParticleKind::Element(decl) => {
                resolve_inline_simple_types_in_type_ref(&mut decl.type_ref, named_simple_meta)?;
                for alt in &mut decl.alternatives {
                    resolve_inline_simple_types_in_type_ref(&mut alt.ty, named_simple_meta)?;
                }
            }
            ParticleKind::Sequence(sub) | ParticleKind::Choice(sub) => {
                resolve_inline_simple_types_in_particles(sub, named_simple_meta)?;
            }
            ParticleKind::Any { .. } => {}
        }
    }
    Ok(())
}
