//! Follow references and apply tags with bounded recursion and type expansion.

use std::collections::{BTreeMap, BTreeSet};

use crate::{MAX_NESTED_DEPTH, Result};

use super::{
    Asn1Modules, Class, Component, Kind, Known, Node, NodeField, NodeKind, Prefix, Range, Resolved,
    Tag, Tagging, Type, missing_modules, schema_error,
};

/// Types a conversion may visit. References can make a short module expand to an
/// exponential number of columns.
const MAX_TYPES: usize = 100_000;

/// Nested references and types a conversion may follow.
const MAX_DEPTH: usize = 4 * MAX_NESTED_DEPTH;

pub(super) struct Converter<'a> {
    modules: &'a Asn1Modules,
    /// The named types being converted, to find recursion.
    active: Vec<(usize, String)>,
    /// Modules that were not added, and the types needed from them.
    missing: BTreeMap<String, BTreeSet<String>>,
    visited: usize,
}

impl<'a> Converter<'a> {
    pub(super) fn new(modules: &'a Asn1Modules) -> Self {
        Self {
            modules,
            active: Vec::new(),
            missing: BTreeMap::new(),
            visited: 0,
        }
    }

    /// Report every missing module at once.
    pub(super) fn finish(self, type_name: &str) -> Result<()> {
        if self.missing.is_empty() {
            Ok(())
        } else {
            Err(missing_modules(type_name, &self.missing))
        }
    }

    pub(super) fn named(
        &mut self,
        module: usize,
        name: String,
        range: Option<Range>,
        depth: usize,
    ) -> Result<Node> {
        let key = (module, name);
        if self.active.contains(&key) {
            return Err(schema_error(
                &key.1,
                "recursive types are not supported: this type contains itself",
            ));
        }
        let parsed = self.modules.definition(module, &key.1)?;
        self.active.push(key);
        let node = self.convert(module, parsed, range, depth + 1);
        let key = self.active.pop();
        let mut node = node?;
        // The name closest to where the type is used decides.
        if let (NodeKind::Bytes(4) | NodeKind::Known(..), Some((_, name))) = (&node.kind, key) {
            let meaning = match node.kind {
                _ if self.modules.raw.contains(&name) => None,
                NodeKind::Known(known, _) => Some(Known::named(&name).unwrap_or(known)),
                _ => Known::named(&name),
            };
            node.kind = match meaning {
                Some(known) => NodeKind::Known(known, name),
                None => NodeKind::Bytes(4),
            };
        }
        Ok(node)
    }

    /// `outer` is the range given where the type is used; it replaces its own.
    fn convert(
        &mut self,
        module: usize,
        parsed: Type,
        outer: Option<Range>,
        depth: usize,
    ) -> Result<Node> {
        self.visited += 1;
        if self.visited > MAX_TYPES || depth > MAX_DEPTH {
            let name = self.active.last().map_or("<root>", |(_, name)| name);
            return Err(schema_error(name, "the type is too large or too deep"));
        }
        let range = outer.or(parsed.range);
        let kind = match (parsed.kind, parsed.universal) {
            (Kind::Bool, _) => NodeKind::Bool,
            (Kind::Null, _) => NodeKind::Null,
            (Kind::Integer, _) => integer_kind(range),
            (Kind::Enumerated, _) => NodeKind::I64,
            (Kind::Real, _) => NodeKind::Real,
            (Kind::Text, Some(tag)) => NodeKind::Text(tag),
            (Kind::Bytes, Some(tag)) => NodeKind::Bytes(tag),
            (Kind::Text | Kind::Bytes, None) => NodeKind::Open,
            (Kind::Struct(components), _) => {
                NodeKind::Struct(self.fields(module, components, depth)?)
            }
            (Kind::Choice(components), _) => {
                let mut fields = self.fields(module, components, depth)?;
                for field in &mut fields {
                    // `...` means that others can follow. The one in the record has a value.
                    field.nullable = false;
                }
                NodeKind::Choice(fields)
            }
            (Kind::List(inner), _) => {
                NodeKind::List(Box::new(self.convert(module, *inner, None, depth + 1)?))
            }
            (Kind::Reference { module: from, name }, _) => {
                let mut node = match self.modules.resolve(module, from.as_deref(), &name)? {
                    Resolved::Found(target) => self.named(target, name, range, depth)?,
                    Resolved::Missing(source) => {
                        self.missing.entry(source).or_default().insert(name);
                        Node {
                            tags: Vec::new(),
                            kind: NodeKind::Open,
                        }
                    }
                };
                self.add_tags(module, &mut node, &parsed.prefixes)?;
                return Ok(node);
            }
        };
        let own = parsed.universal.map(|number| Tag {
            class: Class::Universal,
            number: Some(number),
        });
        let mut node = Node {
            tags: own.into_iter().collect(),
            kind,
        };
        self.add_tags(module, &mut node, &parsed.prefixes)?;
        Ok(node)
    }

    fn add_tags(&self, module: usize, node: &mut Node, prefixes: &[Prefix]) -> Result<()> {
        let default = self.modules.module(module)?.tagging == Tagging::Explicit;
        for prefix in prefixes.iter().rev() {
            node.add_tag(prefix.tag, prefix.explicit.unwrap_or(default));
        }
        Ok(())
    }

    /// The components of a `SEQUENCE`, `SET` or `CHOICE`.
    fn fields(
        &mut self,
        module: usize,
        components: Vec<Component>,
        depth: usize,
    ) -> Result<Vec<NodeField>> {
        let automatic = self.modules.module(module)?.tagging == Tagging::Automatic
            && !components
                .iter()
                .any(|c| matches!(c, Component::Field(f) if !f.field_type.prefixes.is_empty()));
        let mut fields = self.untagged_fields(module, components, depth)?;
        if automatic {
            // Components after `...` are numbered last, also if others follow them.
            let (last, first): (Vec<_>, Vec<_>) = fields.iter_mut().partition(|f| f.extension);
            for (field, number) in first.into_iter().chain(last).zip(0..) {
                let tag = Tag {
                    class: Class::Context,
                    number: Some(number),
                };
                field.node.add_tag(tag, false);
            }
        }
        Ok(fields)
    }

    /// The components without the tags that `AUTOMATIC TAGS` gives them.
    fn untagged_fields(
        &mut self,
        module: usize,
        components: Vec<Component>,
        depth: usize,
    ) -> Result<Vec<NodeField>> {
        let mut fields = Vec::with_capacity(components.len());
        for component in components {
            match component {
                Component::Field(field) => {
                    let node = self.convert(module, field.field_type, None, depth + 1)?;
                    fields.push(NodeField {
                        name: field.name,
                        nullable: (field.optional || field.extension)
                            && !matches!(node.kind, NodeKind::Null),
                        node,
                        extension: field.extension,
                    });
                }
                Component::Of(source) => {
                    fields.extend(self.components_of(module, source, depth)?);
                }
            }
        }
        Ok(fields)
    }

    /// The components that `COMPONENTS OF` copies: all but those after `...`.
    fn components_of(
        &mut self,
        module: usize,
        source: Type,
        depth: usize,
    ) -> Result<Vec<NodeField>> {
        self.visited += 1;
        if self.visited > MAX_TYPES || depth > MAX_DEPTH {
            return Err(schema_error(
                "COMPONENTS OF",
                "the type is too large or too deep",
            ));
        }
        match source.kind {
            Kind::Struct(mut components) => {
                components.retain(|c| !matches!(c, Component::Field(f) if f.extension));
                self.untagged_fields(module, components, depth + 1)
            }
            Kind::Reference { module: from, name } => {
                match self.modules.resolve(module, from.as_deref(), &name)? {
                    Resolved::Found(target) => {
                        let parsed = self.modules.definition(target, &name)?;
                        self.components_of(target, parsed, depth + 1)
                    }
                    Resolved::Missing(source) => {
                        self.missing.entry(source).or_default().insert(name);
                        Ok(Vec::new())
                    }
                }
            }
            _ => Err(schema_error(
                "COMPONENTS OF",
                "only the components of a SEQUENCE or SET can be copied",
            )),
        }
    }
}

fn integer_kind(range: Option<Range>) -> NodeKind {
    let (low, high) = range.unwrap_or((None, None));
    let above = high.is_some_and(|v| v > i128::from(i64::MAX));
    let below = low.is_some_and(|v| v < i128::from(i64::MIN));
    if !above && !below {
        NodeKind::I64
    } else if low.is_some_and(|v| v >= 0) && high.is_some_and(|v| v <= i128::from(u64::MAX)) {
        NodeKind::U64
    } else {
        NodeKind::BigInteger
    }
}
