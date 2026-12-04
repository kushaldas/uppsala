//! Simple-type base and list item-type resolution helpers.
//!
//! When a named or inline `<xs:simpleType>` restricts a user-defined base type
//! or declares a `<xs:list itemType="...">` referencing a user-defined simple
//! type (in the same or an imported namespace), the expanded QName is recorded
//! during parsing and resolved after schema composition completes.

use std::collections::{HashMap, HashSet};

use crate::error::{XmlError, XmlResult};

use super::types::{
    AttributeDecl, ContentModel, Particle, ParticleKind, SimpleTypeDef, TypeDef, TypeRef,
};

/// Expanded QName key `(namespace_uri, local_name)`.
pub(super) type TypeKey = (Option<String>, String);

fn format_qname(key: &TypeKey) -> String {
    match &key.0 {
        Some(ns) if !ns.is_empty() => format!("{{{ns}}}{}", key.1),
        _ => key.1.clone(),
    }
}

/// Resolve all named `TypeDef::Simple` entries in `types` in dependency order
/// via DFS with cycle detection.
///
/// - Follows `base_type_ref` chains (across namespaces) to inherit the root
///   built-in `base`, all ancestor facets, and list metadata (`is_list`,
///   `item_type`, `item_facets`).
/// - Follows `item_type_ref` (across namespaces) to populate `item_type` and
///   `item_facets` from the resolved item simple type.
/// - Fails closed on cycles or unresolved `base_type_ref` / `item_type_ref`.
pub(super) fn resolve_named_simple_types(types: &mut HashMap<TypeKey, TypeDef>) -> XmlResult<()> {
    let keys: Vec<TypeKey> = types.keys().cloned().collect();
    let mut visiting = HashSet::new();
    let mut resolved = HashSet::new();
    for key in keys {
        resolve_named_simple_type_rec(&key, types, &mut visiting, &mut resolved)?;
    }
    Ok(())
}

fn resolve_named_simple_type_rec(
    key: &TypeKey,
    types: &mut HashMap<TypeKey, TypeDef>,
    visiting: &mut HashSet<TypeKey>,
    resolved: &mut HashSet<TypeKey>,
) -> XmlResult<()> {
    if resolved.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key.clone()) {
        return Err(XmlError::validation(format!(
            "Circular simpleType derivation involving '{}'",
            format_qname(key)
        )));
    }

    let (base_ref, item_ref) = match types.get(key) {
        Some(TypeDef::Simple(st)) => (st.base_type_ref.clone(), st.item_type_ref.clone()),
        _ => {
            visiting.remove(key);
            resolved.insert(key.clone());
            return Ok(());
        }
    };

    if let Some(base_key) = base_ref {
        if !matches!(types.get(&base_key), Some(TypeDef::Simple(_))) {
            return Err(XmlError::validation(format!(
                "Unresolved simpleType base '{}'",
                format_qname(&base_key)
            )));
        }
        resolve_named_simple_type_rec(&base_key, types, visiting, resolved)?;
        let (base_bt, base_facets, base_is_list, base_item_type, base_item_facets) =
            match types.get(&base_key) {
                Some(TypeDef::Simple(base_st)) => (
                    base_st.base.clone(),
                    base_st.facets.clone(),
                    base_st.is_list,
                    base_st.item_type.clone(),
                    base_st.item_facets.clone(),
                ),
                _ => unreachable!("verified TypeDef::Simple above"),
            };
        if let Some(TypeDef::Simple(st)) = types.get_mut(key) {
            st.base = base_bt;
            if !base_facets.is_empty() {
                let mut combined = base_facets;
                combined.append(&mut st.facets);
                st.facets = combined;
            }
            if base_is_list {
                st.is_list = true;
                if st.item_type.is_none() {
                    st.item_type = base_item_type;
                }
                if st.item_facets.is_empty() {
                    st.item_facets = base_item_facets;
                }
            }
            st.base_type_ref = None;
        }
    }

    if let Some(item_key) = item_ref {
        if !matches!(types.get(&item_key), Some(TypeDef::Simple(_))) {
            return Err(XmlError::validation(format!(
                "Unresolved list itemType '{}'",
                format_qname(&item_key)
            )));
        }
        resolve_named_simple_type_rec(&item_key, types, visiting, resolved)?;
        let (item_base, item_facets) = match types.get(&item_key) {
            Some(TypeDef::Simple(item_st)) => (item_st.base.clone(), item_st.facets.clone()),
            _ => unreachable!("verified TypeDef::Simple above"),
        };
        if let Some(TypeDef::Simple(st)) = types.get_mut(key) {
            st.item_type = Some(item_base);
            if !item_facets.is_empty() {
                let mut combined = item_facets;
                combined.append(&mut st.item_facets);
                st.item_facets = combined;
            }
            st.item_type_ref = None;
        }
    }

    visiting.remove(key);
    resolved.insert(key.clone());
    Ok(())
}

/// Resolve base-type and list item-type references on a single inline
/// `SimpleTypeDef` against the already-resolved named simple types map.
fn resolve_inline_simple_type(
    st: &mut SimpleTypeDef,
    named_simple_types: &HashMap<TypeKey, SimpleTypeDef>,
) -> XmlResult<()> {
    if let Some(base_key) = st.base_type_ref.take() {
        let base_st = named_simple_types.get(&base_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved simpleType base '{}'",
                format_qname(&base_key)
            ))
        })?;
        st.base = base_st.base.clone();
        if !base_st.facets.is_empty() {
            let mut combined = base_st.facets.clone();
            combined.append(&mut st.facets);
            st.facets = combined;
        }
        if base_st.is_list {
            st.is_list = true;
            if st.item_type.is_none() {
                st.item_type = base_st.item_type.clone();
            }
            if st.item_facets.is_empty() {
                st.item_facets = base_st.item_facets.clone();
            }
        }
    }

    if let Some(item_key) = st.item_type_ref.take() {
        let item_st = named_simple_types.get(&item_key).ok_or_else(|| {
            XmlError::validation(format!(
                "Unresolved list itemType '{}'",
                format_qname(&item_key)
            ))
        })?;
        st.item_type = Some(item_st.base.clone());
        if !item_st.facets.is_empty() {
            let mut combined = item_st.facets.clone();
            combined.append(&mut st.item_facets);
            st.item_facets = combined;
        }
    }

    Ok(())
}

/// Resolve inline simple types within a `TypeRef` (recursing into inline
/// complex types' attributes and content models).
pub(super) fn resolve_inline_simple_types_in_type_ref(
    type_ref: &mut TypeRef,
    named_simple_types: &HashMap<TypeKey, SimpleTypeDef>,
) -> XmlResult<()> {
    if let TypeRef::Inline(td) = type_ref {
        match td.as_mut() {
            TypeDef::Simple(st) => resolve_inline_simple_type(st, named_simple_types)?,
            TypeDef::Complex(ct) => {
                resolve_inline_simple_types_in_attributes(&mut ct.attributes, named_simple_types)?;
                resolve_inline_simple_types_in_content_model(&mut ct.content, named_simple_types)?;
            }
        }
    }
    Ok(())
}

/// Resolve inline simple types in a slice of attribute declarations.
pub(super) fn resolve_inline_simple_types_in_attributes(
    attributes: &mut [AttributeDecl],
    named_simple_types: &HashMap<TypeKey, SimpleTypeDef>,
) -> XmlResult<()> {
    for attr in attributes {
        resolve_inline_simple_types_in_type_ref(&mut attr.type_ref, named_simple_types)?;
    }
    Ok(())
}

/// Resolve inline simple types in all particles within a content model.
pub(super) fn resolve_inline_simple_types_in_content_model(
    content: &mut ContentModel,
    named_simple_types: &HashMap<TypeKey, SimpleTypeDef>,
) -> XmlResult<()> {
    match content {
        ContentModel::Sequence(particles, _, _) | ContentModel::Choice(particles, _, _) => {
            resolve_inline_simple_types_in_particles(particles, named_simple_types)?;
        }
        ContentModel::All(particles) => {
            resolve_inline_simple_types_in_particles(particles, named_simple_types)?;
        }
        ContentModel::SimpleContent(type_ref) => {
            resolve_inline_simple_types_in_type_ref(type_ref, named_simple_types)?;
        }
        ContentModel::Empty | ContentModel::Any => {}
    }
    Ok(())
}

/// Resolve inline simple types in all particles recursively.
fn resolve_inline_simple_types_in_particles(
    particles: &mut [Particle],
    named_simple_types: &HashMap<TypeKey, SimpleTypeDef>,
) -> XmlResult<()> {
    for particle in particles.iter_mut() {
        match &mut particle.kind {
            ParticleKind::Element(decl) => {
                resolve_inline_simple_types_in_type_ref(&mut decl.type_ref, named_simple_types)?;
            }
            ParticleKind::Sequence(sub) | ParticleKind::Choice(sub) => {
                resolve_inline_simple_types_in_particles(sub, named_simple_types)?;
            }
            ParticleKind::Any { .. } => {}
        }
    }
    Ok(())
}
