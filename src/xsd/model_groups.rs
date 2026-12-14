//! Resolve named model groups in dependency order (XSD 1.1 §§3.7.2, 3.8.6.1).
//!
//! A particle currently owns its nested model. Check the cost of expanding
//! references before cloning any particles. A small acyclic graph can otherwise
//! require exponentially many copies, irrespective of declaration order.

use std::collections::HashMap;

use super::builder::SchemaSource;
use crate::error::{XmlError, XmlResult};

use super::parser::{occurrence_bounds, parse_model_group_def, resolve_component_ref};
use super::types::{ContentModel, MaxOccurs, ParticleKind, XsdValidator};
use super::{is_xs_element, SchemaAttributes};

/// Bound total copies across all modules in this model group graph.
/// Bound nesting separately because particle matching and drop are recursive.
const MAX_GROUP_COPIES: usize = 100_000;
const MAX_GROUP_DEPTH: usize = crate::parser::DEFAULT_MAX_DEPTH as usize;

#[derive(Default)]
struct Group {
    dependencies: usize,
    /// One edge per reference, including repeated uses of the same group.
    users: Vec<(usize, usize)>,
    size: usize,
    depth: usize,
}

impl Group {
    fn include(&mut self, size: usize, depth: usize, copies: &mut usize) -> XmlResult<()> {
        *copies = copies.checked_sub(size).ok_or_else(|| {
            XmlError::validation("Model group expansion exceeds the particle limit")
        })?;
        Self::check_depth(depth)?;
        self.size += size;
        self.depth = self.depth.max(depth);
        Ok(())
    }

    fn check_depth(depth: usize) -> XmlResult<()> {
        if depth > MAX_GROUP_DEPTH {
            return Err(XmlError::validation(
                "Model group nesting exceeds the depth limit",
            ));
        }
        Ok(())
    }
}

pub(super) fn build_model_groups(
    sources: &[SchemaSource<'_>],
    validator: &mut XsdValidator,
) -> XmlResult<()> {
    let mut indices = HashMap::new();
    let mut definitions = Vec::new();
    for source in sources {
        let doc = source.doc;
        for (node, replacement) in source.groups("group") {
            let elem = doc.element(node).unwrap();
            let name = elem
                .schema_attribute("name")
                .ok_or_else(|| XmlError::validation("Expected named group"))?;
            let key = (source.target.clone(), name.to_string());
            let original = indices.insert(key.clone(), definitions.len());
            if replacement && original.is_none() {
                return Err(XmlError::validation(format!(
                    "Missing original model group '{name}' in redefine"
                )));
            }
            if !replacement && original.is_some() {
                return Err(XmlError::validation(format!(
                    "Duplicate model group definition: {name}"
                )));
            }
            definitions.push((key, node, source, original));
        }
    }
    if definitions.is_empty() {
        // The parser still rejects references to missing groups.
        return Ok(());
    }
    // One extra entry accounts for uses in the rest of the schema.
    let outside = definitions.len();
    let mut groups: Vec<Group> = (0..=outside).map(|_| Group::default()).collect();
    let mut copies = MAX_GROUP_COPIES;
    // Scan each definition once. References from types and elements
    // use the final version, including declarations in the original file.
    let mut stack = Vec::new();
    for source in sources {
        for parent in std::iter::once(source.root).chain(source.redefines.iter().copied()) {
            stack.push((source, parent, outside, 0));
        }
    }
    for (owner, (_, node, source, original)) in definitions.iter().enumerate() {
        stack.push((*source, *node, owner, 0));
        // Even a replacement with no self-reference must be installed
        // after its original. A zero-depth edge orders without copying.
        if let Some(index) = original {
            groups[owner].dependencies += 1;
            groups[*index].users.push((owner, 0));
        }
    }
    while let Some((source, node, owner, depth)) = stack.pop() {
        let doc = source.doc;
        for child in doc.children_iter(node) {
            let Some(elem) = doc.element(child).filter(|e| is_xs_element(e)) else {
                continue;
            };
            let kind = elem.name.local_name.as_ref();
            if matches!(kind, "annotation" | "redefine" | "override")
                || (kind == "group" && elem.schema_attribute("name").is_some())
            {
                continue;
            }
            let particle = matches!(
                kind,
                "sequence" | "choice" | "all" | "element" | "any" | "group"
            );
            if particle && matches!(occurrence_bounds(elem)?.1, MaxOccurs::Bounded(0)) {
                continue;
            }
            let depth = depth + usize::from(particle);
            // Even an unused definition is materialized recursively.
            if owner != outside {
                Group::check_depth(depth)?;
            }
            groups[owner].size += usize::from(particle);
            groups[owner].depth = groups[owner].depth.max(depth);
            if kind != "group" {
                stack.push((source, child, owner, depth));
                continue;
            }
            let name = elem
                .schema_attribute("ref")
                .ok_or_else(|| XmlError::validation("Missing model group ref"))?;
            let key = resolve_component_ref(doc, child, name, &source.target)?;
            // Only a replacement's self-reference sees its predecessor.
            let dependency = definitions
                .get(owner)
                .filter(|(own, ..)| own == &key)
                .and_then(|(_, _, _, original)| *original)
                .or_else(|| indices.get(&key).copied())
                .ok_or_else(|| XmlError::validation(format!("Unresolved model group '{name}'")))?;
            groups[owner].dependencies += 1;
            groups[dependency].users.push((owner, depth));
        }
    }
    let mut ready: Vec<_> = (0..outside)
        .filter(|&i| groups[i].dependencies == 0)
        .collect();
    let mut next = 0;
    while let Some(&index) = ready.get(next) {
        next += 1;
        let group = std::mem::take(&mut groups[index]);
        for (owner, depth) in group.users {
            if depth != 0 {
                groups[owner].include(group.size, depth + group.depth, &mut copies)?;
            }
            groups[owner].dependencies -= 1;
            if owner != outside && groups[owner].dependencies == 0 {
                ready.push(owner);
            }
        }
    }
    if ready.len() != outside {
        return Err(XmlError::validation("Circular model group dependency"));
    }
    for index in ready {
        let (key, node, source, _) = &definitions[index];
        let mut group = parse_model_group_def(
            source.doc,
            *node,
            &source.local,
            &source.target,
            &validator.attribute_groups,
            &validator.model_groups,
            source.block_extension,
            source.block_restriction,
        )?;
        if source.chameleon {
            super::composition::chameleon_fixup_content_model(&mut group.content, &source.target);
        }
        // Freeze bindings after this author's own chameleon mapping. Even
        // a missing namespace can name an imported, no-namespace type.
        if let ContentModel::Sequence(ps, ..)
        | ContentModel::Choice(ps, ..)
        | ContentModel::All(ps, ..) = &mut group.content
        {
            let mut work = vec![ps];
            while let Some(particles) = work.pop() {
                for p in particles {
                    match &mut p.kind {
                        ParticleKind::Element(e) => e.from_group = true,
                        ParticleKind::Sequence(sub) | ParticleKind::Choice(sub) => work.push(sub),
                        ParticleKind::Any { .. } => {}
                    }
                }
            }
        }
        validator.model_groups.insert(key.clone(), group);
    }
    Ok(())
}
