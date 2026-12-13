//! Resolve named model groups in dependency order (XSD 1.1 §§3.7.2, 3.8.6.1).
//!
//! A particle currently owns its nested model. Check the cost of expanding
//! references before cloning any particles. A small acyclic graph can otherwise
//! require exponentially many copies, irrespective of declaration order.

use std::collections::HashMap;

use super::builder::SchemaSource;
use crate::error::{XmlError, XmlResult};

use super::parser::{occurrence_bounds, parse_model_group_def, resolve_group_name};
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
        if depth > MAX_GROUP_DEPTH {
            return Err(XmlError::validation(
                "Model group nesting exceeds the depth limit",
            ));
        }
        self.size += size;
        self.depth = self.depth.max(depth);
        Ok(())
    }
}

/// Imported groups already contain their expanded particles.
fn measure(model: &ContentModel) -> (usize, usize) {
    let (ContentModel::All(ps, _) | ContentModel::Sequence(ps, ..) | ContentModel::Choice(ps, ..)) =
        model
    else {
        return (0, 0);
    };
    let mut stack = vec![(ps, 1)];
    let (mut size, mut depth) = (0, 0);
    while let Some((particles, level)) = stack.pop() {
        size += particles.len();
        depth = depth.max(level);
        for p in particles {
            if let ParticleKind::Sequence(inner) | ParticleKind::Choice(inner) = &p.kind {
                stack.push((inner, level + 1));
            }
        }
    }
    (size, depth)
}

pub(super) fn build_model_groups(
    sources: &[SchemaSource<'_>],
    validator: &mut XsdValidator,
) -> XmlResult<()> {
    let mut indices = HashMap::new();
    let mut definitions = Vec::new();
    for source in sources {
        let doc = source.doc;
        for node in doc.children_iter(source.root) {
            let Some(elem) = doc
                .element(node)
                .filter(|e| is_xs_element(e) && e.name.local_name == "group")
            else {
                continue;
            };
            let name = elem
                .schema_attribute("name")
                .ok_or_else(|| XmlError::validation("Expected named group"))?;
            let key = (source.target.clone(), name.to_string());
            if indices.insert(key.clone(), definitions.len()).is_some()
                || validator.model_groups.contains_key(&key)
            {
                return Err(XmlError::validation(format!(
                    "Duplicate model group definition: {name}"
                )));
            }
            definitions.push((key, node, source));
        }
    }
    if definitions.is_empty() && validator.model_groups.is_empty() {
        // The parser still rejects references to missing groups.
        return Ok(());
    }
    // One extra entry accounts for uses in the rest of the schema.
    let outside = definitions.len();
    let mut groups: Vec<Group> = (0..=outside).map(|_| Group::default()).collect();
    let mut copies = MAX_GROUP_COPIES;
    for source in sources {
        let doc = source.doc;
        let root = source.root;
        let mut stack = vec![(root, outside, 0)];
        while let Some((node, owner, depth)) = stack.pop() {
            for child in doc.children_iter(node) {
                let Some(elem) = doc.element(child).filter(|e| is_xs_element(e)) else {
                    continue;
                };
                let kind = elem.name.local_name.as_ref();
                if matches!(kind, "annotation" | "redefine" | "override") {
                    continue;
                }
                if node == root && kind == "group" {
                    let key = (
                        source.target.clone(),
                        elem.schema_attribute("name").unwrap().to_string(),
                    );
                    stack.push((child, indices[&key], 0));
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
                groups[owner].size += usize::from(particle);
                groups[owner].depth = groups[owner].depth.max(depth);
                if kind != "group" {
                    stack.push((child, owner, depth));
                    continue;
                }
                let name = elem
                    .schema_attribute("ref")
                    .ok_or_else(|| XmlError::validation("Missing model group ref"))?;
                let key = resolve_group_name(doc, child, name, &source.target)?;
                if let Some(&dependency) = indices.get(&key) {
                    groups[owner].dependencies += 1;
                    groups[dependency].users.push((owner, depth));
                } else if let Some(group) = validator.model_groups.get(&key) {
                    let (size, nested) = measure(&group.content);
                    groups[owner].include(size, depth + nested, &mut copies)?;
                } else {
                    return Err(XmlError::validation(format!(
                        "Unresolved model group '{name}'"
                    )));
                }
            }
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
            groups[owner].include(group.size, depth + group.depth, &mut copies)?;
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
        let (key, node, source) = &definitions[index];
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
        validator.model_groups.insert(key.clone(), group);
    }
    Ok(())
}
