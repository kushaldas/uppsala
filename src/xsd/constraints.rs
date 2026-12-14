//! Schema component constraints checked after composition and type resolution.
//! Unlike XML representation constraints, these need the completed type graph.

use crate::dom::{Document, NodeId};
use crate::error::{XmlError, XmlResult};

use super::builtins::{apply_whitespace_normalization, validate_builtin_value, ValueContext};
use super::types::*;
use super::validation::SubstitutionCheck;
use super::XsdValidator;

#[cfg(test)]
thread_local! {
    pub(super) static MODEL_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0,0)) };
}

impl XsdValidator {
    /// Walk declarations once. Named types are visited through the type map,
    /// never through element references (which may be recursive).
    pub(super) fn check_components(&mut self, doc: &Document, root: NodeId) -> XmlResult<()> {
        let mut identities = std::collections::HashMap::new();
        let mut references = Vec::new();
        let mut context_defaults = false;
        let mut pending = Vec::new();
        let mut declarations: Vec<_> = self.elements.values().collect();
        let mut attrs: Vec<_> = self.global_attributes.values().collect();
        let mut complex = Vec::new();
        // Substitution members can inherit the same anonymous type by Arc.
        // Deduplicate only the model work. Each declaration still contributes
        // its own constraints, defaults and alternatives below.
        let mut seen_inline = std::collections::HashSet::new();
        // An extension checks its whole inherited prefix. Validate each
        // maximal list once, avoiding quadratic walks down long chains.
        let mut models = std::collections::HashMap::new();
        let mut prefixes = std::collections::HashSet::new();
        let rules = self.named_facet_rules(doc, root)?;
        for td in self.types.values() {
            if let TypeDef::Complex(ct) = td {
                complex.push(ct);
            }
        }
        for group in self.attribute_groups.values() {
            attrs.extend(&group.attributes);
        }
        for group in self.model_groups.values() {
            self.check_model(&group.content)?;
            pending.extend(particles(&group.content));
        }

        loop {
            while let Some(ct) = complex.pop() {
                if ct.name.is_none() {
                    self.check_complex_facets(doc, root, ct, &rules)?;
                }
                // ct-props-correct (§3.4.6.1) counts a shared use once
                // even if two group references reach it.
                let mut uses = std::collections::HashMap::new();
                for a in ct.attributes.iter().filter(|a| !a.prohibited) {
                    if let Some(origin) = uses.insert((&a.namespace, &a.name), &a.origin) {
                        if !std::sync::Arc::ptr_eq(origin, &a.origin) {
                            return Err(XmlError::validation(format!(
                                "Duplicate attribute use '{}'",
                                a.name
                            )));
                        }
                    }
                }
                if let Some(base) = ct.base_type.as_ref().and_then(|k| self.types.get(k)) {
                    if let TypeDef::Complex(parent) = base {
                        self.check_particle_restriction(doc, ct, parent)?;
                    }
                    let blocked = match (ct.derived_by_extension, base) {
                        (Some(true), TypeDef::Simple(st)) => st.final_extension,
                        (Some(true), TypeDef::Complex(ct)) => ct.final_extension,
                        (Some(false), TypeDef::Complex(ct)) => ct.final_restriction,
                        _ => false,
                    };
                    if blocked {
                        return Err(XmlError::validation(
                            "Complex type derivation prohibited by final",
                        ));
                    }
                }
                attrs.extend(&ct.attributes);
                let cache = self.cached_type(ct);
                if let Some((list, ordered)) = cache.and_then(|c| {
                    c.effective_particles
                        .as_ref()
                        .map(|list| (list, c.all_min.is_none()))
                }) {
                    models.insert(std::sync::Arc::as_ptr(list), (list, ordered));
                    if let Some(prefix) = list.prefix() {
                        prefixes.insert(std::sync::Arc::as_ptr(prefix));
                    }
                } else {
                    self.check_model(&ct.content)?;
                }
                #[cfg(test)]
                let previous = pending.len();
                pending.extend(particles(&ct.content));
                #[cfg(test)]
                {
                    let (visits, queued) = MODEL_WORK.get();
                    MODEL_WORK.set((visits + 1, queued + (pending.len() - previous)));
                }
            }
            while let Some(p) = pending.pop() {
                match &p.kind {
                    ParticleKind::Element(decl) => declarations.push(decl),
                    ParticleKind::Choice(ps) | ParticleKind::Sequence(ps) => pending.extend(ps),
                    ParticleKind::Any { .. } => {}
                }
            }
            let Some(decl) = declarations.pop() else {
                break;
            };
            for usage in &decl.identity_constraints {
                match usage {
                    IdentityUse::Definition(c) => {
                        // Model group expansion can visit one definition
                        // through several particles. Index the component once.
                        let previous = identities.entry(&c.name).or_insert(c.as_ref());
                        if !std::sync::Arc::ptr_eq(&previous.origin, &c.origin) {
                            return Err(XmlError::validation(format!(
                                "Duplicate identity constraint '{}'",
                                c.name.1
                            )));
                        }
                    }
                    IdentityUse::Reference(name, kind) => references.push((name, kind)),
                }
            }
            for alt in &decl.alternatives {
                if !self.type_substitutable(&alt.ty, decl, SubstitutionCheck::Override) {
                    return Err(XmlError::validation(format!(
                        "Invalid alternative type on '{}'",
                        decl.name
                    )));
                }
            }
            if let Some(value) = &decl.value_constraint {
                self.check_default(doc, root, &decl.name, &decl.type_ref, value, false)?;
            }
            for ty in std::iter::once(&decl.type_ref).chain(decl.alternatives.iter().map(|a| &a.ty))
            {
                if let TypeRef::Inline(td) = ty {
                    match td.as_ref() {
                        TypeDef::Complex(ct) => {
                            if seen_inline.insert(std::ptr::from_ref(ct)) {
                                complex.push(ct);
                            }
                        }
                        TypeDef::Simple(st) => {
                            self.check_simple_facets(doc, root, st, &rules)?;
                        }
                    }
                }
            }
        }

        for (ptr, (model, sequence)) in models {
            if !prefixes.contains(&ptr) {
                self.check_particles(model.segments().iter(), sequence, MaxOccurs::Bounded(1))?;
            }
        }

        // c-props-correct 2 (§3.11.6.1) applies even when no instance
        // selects a row, and refer can point outside the current element.
        for c in identities.values() {
            if let Some(name) = &c.refer {
                if !identities.get(name).is_some_and(|target| {
                    target.kind != IdentityConstraintKind::KeyRef
                        && target.fields.len() == c.fields.len()
                }) {
                    return Err(XmlError::validation(format!(
                        "keyref '{}' must reference a key or unique with the same number of fields",
                        c.name.1
                    )));
                }
            }
        }
        for attr in attrs {
            // The {type definition} of an attribute declaration is simple
            // (§3.2.1), even for attributes without a value constraint.
            if matches!(attr.type_ref, TypeRef::BuiltIn(BuiltInType::AnyType))
                || matches!(self.resolve_type(&attr.type_ref), Some(TypeDef::Complex(_)))
            {
                return Err(XmlError::validation(format!(
                    "Attribute '{}' requires a simple type",
                    attr.name
                )));
            }
            if let TypeRef::Inline(td) = &attr.type_ref {
                if let TypeDef::Simple(st) = td.as_ref() {
                    self.check_simple_facets(doc, root, st, &rules)?;
                }
            }
            context_defaults |= attr.inheritable == Some(true);
            let Some(value) = &attr.value_constraint else {
                continue;
            };
            let global = if attr.is_ref {
                self.lookup_global_attr(attr.namespace.as_deref(), &attr.name)
            } else {
                None
            };
            let ty = &global.unwrap_or(attr).type_ref;
            self.check_default(doc, root, &attr.name, ty, value, true)?;
            context_defaults |= self.id_kind(ty, self.resolve_type(ty)).is_some();

            // au-props-correct 3. A use cannot replace a fixed declaration
            // with a default or a different value. Both QNames use schema bindings.
            if let Some(fixed) = global
                .and_then(|g| g.value_constraint.as_deref())
                .filter(|v| v.is_fixed)
            {
                let kind = self.simple_value_kind(ty, self.resolve_type(ty));
                let same = match &kind {
                    Some(super::validation::SimpleValueKind {
                        base: bt,
                        item,
                        union: None,
                        ..
                    }) if matches!(
                        item.as_ref().unwrap_or(bt),
                        BuiltInType::QName | BuiltInType::NOTATION
                    ) =>
                    {
                        value.qnames == fixed.qnames
                    }
                    _ => self.fixed_value_matches(
                        doc,
                        ValueContext::new(root, Some(value)),
                        &value.text,
                        kind.as_ref(),
                        fixed,
                        kind.as_ref(),
                    ),
                };
                if !value.is_fixed || !same {
                    return Err(XmlError::validation(format!(
                        "Conflicting fixed constraint on attribute '{}'",
                        attr.name
                    )));
                }
            }
        }
        // src-identity-constraint 5 requires the same category, even for
        // key and unique, which have different missing-field semantics.
        for (name, kind) in references {
            let Some(target) = identities.get(name).filter(|c| &c.kind == kind) else {
                return Err(XmlError::validation(format!(
                    "Invalid identity constraint reference '{}'",
                    name.1
                )));
            };
            self.identities
                .entry(name.clone())
                .or_insert_with(|| (*target).clone());
        }
        self.has_context_defaults = context_defaults;
        Ok(())
    }

    /// cos-valid-simple-default and cos-valid-default. Use the same lexical
    /// and facet checks as instance validation, with the original QName bindings.
    pub(super) fn check_default(
        &self,
        doc: &Document,
        node: NodeId,
        name: &str,
        ty: &TypeRef,
        value: &ValueConstraint,
        attribute: bool,
    ) -> XmlResult<()> {
        let mode = self
            .simple_value_kind(ty, self.resolve_type(ty))
            .map_or(WhiteSpaceHandling::Preserve, |kind| kind.ws);
        let text = apply_whitespace_normalization(&value.text, &mode);
        let mut ty = ty;
        let mut errors = Vec::new();
        let context = ValueContext::new(node, Some(value));
        for _ in 0..=self.types.len() + 1 {
            match self.resolve_type(ty) {
                Some(TypeDef::Simple(st)) => {
                    self.validate_simple_type_value(&text, st, doc, context, &mut errors)
                }
                Some(TypeDef::Complex(ct)) if !attribute => {
                    if let ContentModel::SimpleContent(base) = &ct.content {
                        if !ct.simple_facets.is_empty() {
                            self.check_content_facets(ct, &text, doc, context, &mut errors);
                        }
                        ty = base;
                        continue;
                    }
                    if self.mixed_and_emptiable(ct) {
                        return Ok(());
                    }
                    break;
                }
                None => {
                    let TypeRef::BuiltIn(bt) = ty else { break };
                    validate_builtin_value(&text, bt, doc, context, &mut errors, self.lenient);
                }
                _ => break,
            }
            return match errors.first() {
                Some(err) => Err(XmlError::validation(format!(
                    "Invalid value constraint on '{name}': {}",
                    err.message
                ))),
                None => Ok(()),
            };
        }
        Err(XmlError::validation(format!(
            "Type of '{name}' does not permit a value constraint"
        )))
    }

    fn mixed_and_emptiable(&self, ct: &ComplexTypeDef) -> bool {
        let Some(cache) = self.cached_type(ct) else {
            return false;
        };
        cache.content_kind == ContentKind::Mixed && Self::content_emptiable(ct, cache)
    }

    /// Check the effective particle, including inherited extension segments.
    pub(super) fn content_emptiable(ct: &ComplexTypeDef, cache: &ComplexTypeCache) -> bool {
        if let Some(merged) = &cache.effective_particles {
            return cache.all_min == Some(0)
                || merged.segments().iter().all(Self::particle_is_nullable);
        }
        // A compositor-free extension of anyType inherits its wildcard.
        Self::model_emptiable(&ct.content)
            || (matches!(ct.content, ContentModel::SimpleContent(_))
                && cache.content_kind == ContentKind::Mixed)
    }

    pub(super) fn model_emptiable(content: &ContentModel) -> bool {
        match content {
            ContentModel::Choice(ps, min, _) => *min == 0 || Self::choice_is_nullable(ps),
            ContentModel::Sequence(ps, min, _) | ContentModel::All(ps, min) => {
                *min == 0 || ps.iter().all(Self::particle_is_nullable)
            }
            ContentModel::Empty | ContentModel::Any => true,
            ContentModel::SimpleContent(_) => false,
        }
    }
}

fn particles(content: &ContentModel) -> &[Particle] {
    match content {
        ContentModel::Sequence(ps, ..)
        | ContentModel::Choice(ps, ..)
        | ContentModel::All(ps, ..) => ps,
        _ => &[],
    }
}

impl XsdValidator {
    /// Section 3.3.2 and e-props-correct 5. Finish heads before their
    /// members so forward references inherit the first head's declared type.
    pub(super) fn resolve_substitution_groups(&mut self) -> XmlResult<()> {
        use std::collections::HashSet;
        let mut done = HashSet::new();
        let mut active = HashSet::new();
        let mut work: Vec<_> = self
            .elements
            .iter()
            .filter(|(_, d)| !d.substitution_heads.is_empty())
            .map(|(key, _)| (key.clone(), false))
            .collect();
        while let Some((key, finish)) = work.pop() {
            if done.contains(&key) {
                continue;
            }
            let Some(decl) = self.elements.get(&key) else {
                return Err(XmlError::validation(format!(
                    "Unknown substitution group head '{}'",
                    key.1
                )));
            };
            if finish {
                if decl.inherit_head_type {
                    let ty = self.elements[&decl.substitution_heads[0]].type_ref.clone();
                    self.elements.get_mut(&key).unwrap().type_ref = ty;
                }
                active.remove(&key);
                done.insert(key);
            } else {
                if !active.insert(key.clone()) {
                    return Err(XmlError::validation(format!(
                        "Circular substitution group for '{}'",
                        key.1
                    )));
                }
                work.push((key, true));
                work.extend(
                    decl.substitution_heads
                        .iter()
                        .map(|head| (head.clone(), false)),
                );
            }
        }

        Ok(())
    }

    /// Only a particle referencing a global head can consume substitutions.
    /// Keep direct affiliations for all declarations and expand the reverse
    /// graph once per referenced head, independent of the number of paths.
    pub(super) fn index_substitution_members(
        &mut self,
        heads: std::collections::HashSet<QNameKey>,
    ) {
        self.substitution_groups.clear();
        if heads.is_empty() {
            return;
        }
        let mut direct = std::collections::HashMap::<_, Vec<_>>::new();
        for (key, decl) in &self.elements {
            for head in &decl.substitution_heads {
                direct.entry(head).or_default().push(key);
            }
        }
        for head in heads {
            let Some(children) = direct.get(&head) else {
                continue;
            };
            let mut work = children.clone();
            let mut seen = std::collections::HashSet::new();
            while let Some(key) = work.pop() {
                if seen.insert(key) {
                    if let Some(next) = direct.get(key) {
                        work.extend(next);
                    }
                }
            }
            self.substitution_groups
                .insert(head, seen.into_iter().cloned().collect());
        }
    }

    /// The affiliation graph includes even heads which block substitution.
    /// Filter the transitive membership table separately (section 3.3.6.3).
    pub(super) fn check_substitutions(&mut self) -> XmlResult<()> {
        for decl in self.elements.values() {
            for head in &decl.substitution_heads {
                if !self.type_substitutable(
                    &decl.type_ref,
                    &self.elements[head],
                    SubstitutionCheck::Affiliation,
                ) {
                    return Err(XmlError::validation(format!(
                        "Type of '{}' cannot substitute for '{}'",
                        decl.name, head.1
                    )));
                }
            }
        }
        let mut groups = std::mem::take(&mut self.substitution_groups);
        for (key, members) in &mut groups {
            let head = &self.elements[key];
            members.retain(|member| {
                !head.block_substitution
                    && self.type_substitutable(
                        &self.elements[member].type_ref,
                        head,
                        SubstitutionCheck::Member,
                    )
            });
        }
        self.substitution_groups = groups;
        debug_log!("substitution_groups: {:?}", self.substitution_groups);
        Ok(())
    }
}
