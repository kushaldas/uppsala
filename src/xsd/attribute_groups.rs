//! Attribute group definitions form a graph. XSD 1.1 §3.6.2.1 requires
//! transitive closure even for a cycle of references.

use std::collections::{HashMap, HashSet};

use super::builder::SchemaSource;
use crate::error::{XmlError, XmlResult};

use super::parser::{parse_attribute_group_def, resolve_component_ref};
use super::types::{AttributeGroupDef, AttributeWildcard, QNameKey, XsdValidator};
use super::{is_xs_element, SchemaAttributes};

/// Collect local declarations before expanding any references. This also
/// makes groups available to model groups appearing earlier in the document.
pub(super) fn build_attribute_groups(
    sources: &[SchemaSource<'_>],
    validator: &mut XsdValidator,
) -> XmlResult<()> {
    let mut definitions: HashMap<QNameKey, AttributeGroupDef> = HashMap::new();
    let mut order = Vec::new();
    for source in sources {
        let doc = source.doc;
        for (node, replacement) in source.groups("attributeGroup") {
            let group = doc.element(node).unwrap();
            let name = group
                .schema_attribute("name")
                .ok_or_else(|| XmlError::validation("Top-level attributeGroup requires a name"))?;
            let key = (source.target.clone(), name.to_string());
            // A replacement's own reference denotes the previous version.
            // NUL keeps saved versions outside the XML name space.
            let original = if replacement {
                let previous = definitions.remove(&key).ok_or_else(|| {
                    XmlError::validation(format!(
                        "Missing original attributeGroup '{name}' in redefine"
                    ))
                })?;
                let saved = (source.target.clone(), format!("{name}\0{}", order.len()));
                definitions.insert(saved.clone(), previous);
                order.push(saved.clone());
                Some(saved)
            } else {
                if definitions.contains_key(&key) {
                    return Err(XmlError::validation(format!(
                        "Duplicate attributeGroup definition: {name}"
                    )));
                }
                order.push(key.clone());
                None
            };
            let mut references = Vec::new();
            for child in doc.children_iter(node) {
                let Some(elem) = doc
                    .element(child)
                    .filter(|e| is_xs_element(e) && e.name.local_name == "attributeGroup")
                else {
                    continue;
                };
                let reference = elem
                    .schema_attribute("ref")
                    .ok_or_else(|| XmlError::validation("Nested attributeGroup requires a ref"))?;
                let mut dependency = resolve_component_ref(doc, child, reference, &source.target)?;
                if let Some(saved) = &original {
                    if dependency == key {
                        dependency = saved.clone();
                    }
                }
                references.push(dependency);
            }
            // Resolve wildcard tokens in the effective namespace, before
            // intersecting with any referenced group's constraint.
            let mut local =
                parse_attribute_group_def(doc, node, &source.target, &validator.global_attributes)?;
            if source.chameleon {
                super::composition::chameleon_fixup_attribute_decls(
                    &mut local.attributes,
                    &source.target,
                );
            }
            local.references = references;
            local.attributes.retain(|a| !a.prohibited);
            for attr in &mut local.attributes {
                attr.from_group = true;
            }
            definitions.insert(key, local);
        }
    }

    // Iterative Kosaraju traversal. Finish dependencies first and
    // identify precisely the groups that can reach one another. Only
    // within a cycle can the first wildcard depend on the entry point.
    let mut reverse: HashMap<_, Vec<_>> = HashMap::new();
    let mut finished = Vec::new();
    let mut seen = HashSet::new();
    for root in &order {
        let mut stack = vec![(root, false)];
        while let Some((key, exit)) = stack.pop() {
            if exit {
                finished.push(key);
            } else if seen.insert(key) {
                stack.push((key, true));
                for dep in &definitions[key].references {
                    if definitions.contains_key(dep) {
                        reverse.entry(dep).or_default().push(key);
                        stack.push((dep, false));
                    }
                }
            }
        }
    }
    let mut component = HashMap::new();
    let mut component_order = Vec::new();
    for (id, &root) in finished.iter().enumerate().rev() {
        let mut stack = vec![root];
        while let Some(key) = stack.pop() {
            if let std::collections::hash_map::Entry::Vacant(slot) = component.entry(key) {
                slot.insert(id);
                component_order.push(key);
                stack.extend(reverse.get(key).into_iter().flatten().copied());
            }
        }
    }

    // ag-props-correct clause 2 applies even to unused groups. Only
    // names declared more than once can collide. Walk reverse paths for
    // those names, checking each ancestor once per name. The same use
    // reaching an ancestor through two paths is still one component.
    let mut owners = HashMap::<_, Vec<_>>::new();
    for (key, def) in &definitions {
        for attr in &def.attributes {
            owners
                .entry((&attr.namespace, &attr.name))
                .or_default()
                .push(key);
        }
    }
    for ((_, name), uses) in owners {
        if uses.len() < 2 {
            continue;
        }
        let mut reached = HashMap::new();
        for (index, owner) in uses.into_iter().enumerate() {
            let mut work = vec![owner];
            while let Some(key) = work.pop() {
                match reached.insert(key, index) {
                    Some(old) if old != index => {
                        return Err(XmlError::validation(format!(
                            "Duplicate attribute use '{name}' in attributeGroup '{}'",
                            key.1
                        )))
                    }
                    Some(_) => continue,
                    None => work.extend(reverse.get(key).into_iter().flatten().copied()),
                }
            }
        }
    }

    // Finish whole components in dependency order. A vertex inside
    // a cycle may have finished earlier than an outgoing dependency.
    // Members of one component are contiguous and reach the same set of
    // wildcards. Absence is independent of the entry point. For a nonempty
    // set the first wildcard (and thus processContents) can still differ.
    let mut empty_component = None;
    for root in component_order.into_iter().rev() {
        let mut wildcard: Option<AttributeWildcard> = None;
        let mut visited = HashSet::new();
        let id = component[root];
        let mut pending = Vec::new();
        if empty_component != Some(id) {
            pending.push(root);
        }
        while let Some(key) = pending.pop() {
            if !visited.insert(key) {
                continue;
            }
            #[cfg(test)]
            GROUP_VISITS.with(|n| n.set(n.get() + 1));
            let group = if component.get(key) == component.get(root) {
                let def = &definitions[key];
                pending.extend(def.references.iter().rev());
                def
            } else {
                validator.attribute_groups.get(key).ok_or_else(|| {
                    XmlError::validation(format!("Unresolved attributeGroup reference '{}'", key.1))
                })?
            };

            if let Some(next) = &group.wildcard {
                // §3.6.2.2 retains processContents from the local wildcard
                // or the first referenced wildcard, in document order.
                if let Some(current) = &mut wildcard {
                    current.intersect_with(next);
                } else {
                    wildcard = Some(next.clone());
                }
            }
        }
        if wildcard.is_none() {
            empty_component = Some(id);
        }
        let local = &definitions[root];
        validator.attribute_groups.insert(
            root.clone(),
            AttributeGroupDef {
                attributes: local.attributes.clone(),
                references: local.references.clone(),
                wildcard,
            },
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static GROUP_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn acyclic_attribute_groups_visit_each_dependency_once() {
    use std::fmt::Write;
    let mut xml = String::from("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>");
    const N: usize = 1024;
    for i in 1..N {
        write!(
            xml,
            "<xs:attributeGroup name='g{i}'><xs:attributeGroup ref='g{}'/></xs:attributeGroup>",
            i - 1
        )
        .unwrap();
    }
    xml.push_str("<xs:attributeGroup name='g0'/></xs:schema>");
    GROUP_VISITS.with(|n| n.set(0));
    XsdValidator::from_schema(&crate::parse(&xml).unwrap()).unwrap();
    // Count work, independent of host CPU load.
    assert_eq!(GROUP_VISITS.with(|n| n.get()), N + (N - 1));
}

#[test]
fn review_attribute_group_chains_store_only_local_uses() {
    let mut measurements = Vec::new();
    for n in [32, 64, 128] {
        let mut body = String::new();
        for i in 0..n {
            body.push_str(&format!("<xs:attributeGroup name='g{i}'>"));
            if i > 0 {
                body.push_str(&format!("<xs:attributeGroup ref='g{}'/>", i - 1));
            }
            body.push_str(&format!(
                "<xs:attribute name='a{i}' type='xs:int'/></xs:attributeGroup>"
            ));
        }
        body.push_str(&format!(
            "<xs:element name='r'><xs:complexType>
                <xs:attributeGroup ref='g{}'/>
            </xs:complexType></xs:element>",
            n - 1
        ));
        GROUP_VISITS.with(|v| v.set(0));
        let schema =
            format!("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>{body}</xs:schema>");
        let v = XsdValidator::from_schema(&crate::parse(&schema).unwrap()).unwrap();
        let visits = GROUP_VISITS.with(|v| v.get());
        assert_eq!(v.attribute_groups.len(), n);
        let good = format!("<r a0='1' a{}='2'/>", n - 1);
        assert!(v.validate(&crate::parse(&good).unwrap()).is_empty());
        assert!(!v
            .validate(&crate::parse("<r a0='bad'/>").unwrap())
            .is_empty());
        let stored = v
            .attribute_groups
            .values()
            .map(|g| g.attributes.len())
            .sum::<usize>();
        println!("groups={n} visits={visits} group_use_entries={stored}");
        let edges = v
            .attribute_groups
            .values()
            .map(|g| g.references.len())
            .sum::<usize>();
        assert_eq!((edges, stored), (n - 1, n));
        measurements.push((n, visits));
    }
    assert!(
        measurements.iter().all(|&(n, v)| v == 2 * n - 1),
        "{measurements:?}"
    );
}

#[test]
fn review_r16_wildcard_free_cycles() {
    for n in [32, 64, 128] {
        for populated in [false, true] {
            let mut xml = String::from("<xs:schema xmlns:xs='http://www.w3.org/2001/XMLSchema'>");
            for i in 0..n {
                xml.push_str(&format!(
                    "<xs:attributeGroup name='g{i}'><xs:attributeGroup ref='g{}'/>",
                    (i + 1) % n
                ));
                if populated {
                    xml.push_str(&format!("<xs:attribute name='a{i}' type='xs:int'/>"));
                }
                xml.push_str("</xs:attributeGroup>");
            }
            xml.push_str("<xs:element name='r'><xs:complexType><xs:attributeGroup ref='g0'/></xs:complexType></xs:element></xs:schema>");
            GROUP_VISITS.with(|v| v.set(0));
            let v = XsdValidator::from_schema(&crate::parse(&xml).unwrap()).unwrap();
            let visits = GROUP_VISITS.with(|v| v.get());
            assert_eq!(visits, n, "one wildcard search for the entire cycle");
            assert_eq!(
                v.attribute_groups
                    .values()
                    .map(|g| g.attributes.len())
                    .sum::<usize>(),
                if populated { n } else { 0 }
            );
            let xml = format!("<r a{}='42'/>", n - 1);
            assert_eq!(
                v.validate(&crate::parse(&xml).unwrap()).is_empty(),
                populated
            );
        }
    }
}
