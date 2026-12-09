//! Simple-type base and list item-type resolution helpers.
//!
//! When a named or inline `<xs:simpleType>` restricts a user-defined base type
//! or declares a `<xs:list itemType="...">` referencing a user-defined simple
//! type (in the same or an imported namespace), the expanded QName is recorded
//! during parsing and resolved after schema composition completes.

use std::collections::{HashMap, HashSet};

use crate::error::{XmlError, XmlResult};

use super::types::{
    AttributeDecl, BuiltInType, ContentModel, Particle, ParticleKind, SimpleTypeDef, TypeDef,
    TypeRef,
};

/// Expanded QName key `(namespace_uri, local_name)`.
pub(super) type TypeKey = (Option<String>, String);

/// Lightweight resolved metadata for a named simple type, used to resolve
/// inline simple types without cloning facet vectors.
pub(super) struct SimpleTypeMeta {
    pub(super) base: BuiltInType,
    pub(super) is_list: bool,
    pub(super) item_type: Option<BuiltInType>,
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

/// Resolve all named `TypeDef::Simple` entries in `types` in dependency order
/// via an iterative post-order DFS with cycle detection.
///
/// - Uses an explicit heap stack so arbitrarily long acyclic simple-type chains
///   cannot exhaust the thread stack.
/// - Propagates scalar metadata (`base`, `is_list`, `item_type`) from resolved
///   base and item types while retaining `base_type_ref` / `item_type_ref`
///   links so validation walks inherited facets without copying ancestor facet
///   vectors into every derived type (avoiding O(N^2) memory growth).
/// - Fails closed on cycles or unresolved `base_type_ref` / `item_type_ref`.
pub(super) fn resolve_named_simple_types(types: &mut HashMap<TypeKey, TypeDef>) -> XmlResult<()> {
    let keys: Vec<TypeKey> = types.keys().cloned().collect();
    let mut visiting = HashSet::new();
    let mut resolved = HashSet::new();
    let mut stack = Vec::new();

    for root_key in keys {
        if resolved.contains(&root_key) {
            continue;
        }
        stack.push(VisitStep::Enter(root_key));

        while let Some(step) = stack.pop() {
            match step {
                VisitStep::Enter(key) => {
                    if resolved.contains(&key) {
                        continue;
                    }
                    if !visiting.insert(key.clone()) {
                        return Err(XmlError::validation(format!(
                            "Circular simpleType derivation involving '{}'",
                            format_qname(&key)
                        )));
                    }

                    let (base_ref, item_ref) = match types.get(&key) {
                        Some(TypeDef::Simple(st)) => {
                            (st.base_type_ref.clone(), st.item_type_ref.clone())
                        }
                        _ => {
                            visiting.remove(&key);
                            resolved.insert(key);
                            continue;
                        }
                    };

                    if let Some(ref base_key) = base_ref {
                        if !matches!(types.get(base_key), Some(TypeDef::Simple(_))) {
                            return Err(XmlError::validation(format!(
                                "Unresolved simpleType base '{}'",
                                format_qname(base_key)
                            )));
                        }
                        if visiting.contains(base_key) {
                            return Err(XmlError::validation(format!(
                                "Circular simpleType derivation involving '{}'",
                                format_qname(base_key)
                            )));
                        }
                    }

                    if let Some(ref item_key) = item_ref {
                        if !matches!(types.get(item_key), Some(TypeDef::Simple(_))) {
                            return Err(XmlError::validation(format!(
                                "Unresolved list itemType '{}'",
                                format_qname(item_key)
                            )));
                        }
                        if visiting.contains(item_key) {
                            return Err(XmlError::validation(format!(
                                "Circular simpleType derivation involving '{}'",
                                format_qname(item_key)
                            )));
                        }
                    }

                    stack.push(VisitStep::Finish(key));
                    if let Some(item_key) = item_ref {
                        if !resolved.contains(&item_key) {
                            stack.push(VisitStep::Enter(item_key));
                        }
                    }
                    if let Some(base_key) = base_ref {
                        if !resolved.contains(&base_key) {
                            stack.push(VisitStep::Enter(base_key));
                        }
                    }
                }
                VisitStep::Finish(key) => {
                    let (base_ref, item_ref) = match types.get(&key) {
                        Some(TypeDef::Simple(st)) => {
                            (st.base_type_ref.clone(), st.item_type_ref.clone())
                        }
                        _ => {
                            visiting.remove(&key);
                            resolved.insert(key);
                            continue;
                        }
                    };

                    if let Some(ref base_key) = base_ref {
                        let (base_bt, base_is_list, base_item_type) = match types.get(base_key) {
                            Some(TypeDef::Simple(base_st)) => (
                                base_st.base.clone(),
                                base_st.is_list,
                                base_st.item_type.clone(),
                            ),
                            _ => unreachable!("verified TypeDef::Simple above"),
                        };
                        if let Some(TypeDef::Simple(st)) = types.get_mut(&key) {
                            st.base = base_bt;
                            if base_is_list {
                                st.is_list = true;
                                if st.item_type.is_none() {
                                    st.item_type = base_item_type;
                                }
                            }
                        }
                    }

                    if let Some(ref item_key) = item_ref {
                        let item_base = match types.get(item_key) {
                            Some(TypeDef::Simple(item_st)) => item_st.base.clone(),
                            _ => unreachable!("verified TypeDef::Simple above"),
                        };
                        if let Some(TypeDef::Simple(st)) = types.get_mut(&key) {
                            st.item_type = Some(item_base);
                        }
                    }

                    visiting.remove(&key);
                    resolved.insert(key);
                }
            }
        }
    }
    Ok(())
}

/// Extract lightweight resolved metadata for all named simple types.
pub(super) fn collect_simple_type_meta(
    types: &HashMap<TypeKey, TypeDef>,
) -> HashMap<TypeKey, SimpleTypeMeta> {
    types
        .iter()
        .filter_map(|(k, td)| match td {
            TypeDef::Simple(st) => Some((
                k.clone(),
                SimpleTypeMeta {
                    base: st.base.clone(),
                    is_list: st.is_list,
                    item_type: st.item_type.clone(),
                },
            )),
            TypeDef::Complex(_) => None,
        })
        .collect()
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
    if let Some(ref base_key) = st.base_type_ref {
        let base_meta = named_simple_meta.get(base_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved simpleType base '{}'",
                format_qname(base_key)
            ))
        })?;
        st.base = base_meta.base.clone();
        if base_meta.is_list {
            st.is_list = true;
            if st.item_type.is_none() {
                st.item_type = base_meta.item_type.clone();
            }
        }
    }

    if let Some(ref item_key) = st.item_type_ref {
        let item_meta = named_simple_meta.get(item_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved list itemType '{}'",
                format_qname(item_key)
            ))
        })?;
        st.item_type = Some(item_meta.base.clone());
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
        ContentModel::All(particles) => {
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
            }
            ParticleKind::Sequence(sub) | ParticleKind::Choice(sub) => {
                resolve_inline_simple_types_in_particles(sub, named_simple_meta)?;
            }
            ParticleKind::Any { .. } => {}
        }
    }
    Ok(())
}
