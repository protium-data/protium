//! ASN.1 modules → Protium [`crate::Schema`].
//!
//! ASN.1 describes the records of many telecom systems, for example the charging
//! records of 3GPP TS 32.298. [`crate::schema::asn1::Asn1Modules`] reads the text of such modules and
//! converts one of their types to a schema: a `SEQUENCE` or `SET` gives a column per
//! component, a `CHOICE` one column. [`crate::schema::asn1::BerDecoder`] reads records of such a type that
//! are encoded with BER or DER.
//!
//! ```
//! use protium::schema::asn1::Asn1Modules;
//!
//! let mut modules = Asn1Modules::new();
//! modules.add(
//!     "Example DEFINITIONS IMPLICIT TAGS ::= BEGIN
//!          Call ::= SET { duration [0] INTEGER, answered [1] BOOLEAN OPTIONAL }
//!      END",
//! )?;
//! let schema = modules.schema("Call")?;
//! assert_eq!(schema.columns.len(), 2);
//! # Ok::<(), protium::ProtiumError>(())
//! ```
//!
//! # Type mapping
//!
//! | ASN.1 | Protium |
//! |---|---|
//! | `SEQUENCE`, `SET` | `Struct`; `Binary` when no components are defined |
//! | `SEQUENCE OF`, `SET OF` | `List` |
//! | `CHOICE` | `Union`; its alternatives are never `Nullable` |
//! | `OPTIONAL`, `DEFAULT`, components of a `SEQUENCE` or `SET` after `...` | `Nullable` |
//! | `BOOLEAN` | `Bool` |
//! | `NULL` | `Bool`, true when present; `NULL OPTIONAL` is not `Nullable` |
//! | `INTEGER` | `I64`; `U64` or `Binary` when its range needs it |
//! | `ENUMERATED` | `I64`, the number and not the name |
//! | `REAL` | `F64` |
//! | `OCTET STRING` | `Binary` |
//! | `BIT STRING` | `Binary`; the first byte is the number of unused bits at the end |
//! | `OBJECT IDENTIFIER`, `RELATIVE-OID` | `Utf8` |
//! | `UTF8String`, `IA5String`, `GraphicString` and similar | `Utf8` |
//! | `TeletexString`, `T61String`, `VideotexString` | `Binary` |
//! | `UTCTime`, `GeneralizedTime`, `DATE`, `TIME-OF-DAY`, `DATE-TIME` | `Utf8` |
//! | the types of 3GPP below | see [Times and numbers](#times-and-numbers) |
//! | `ANY`, `EXTERNAL`, `CLASS.&field` and other open types | `Binary` |
//!
//! Encoders do not always respect the range of an `INTEGER`, so a small range does
//! not give a smaller type. The names of enumerated values are not kept because a
//! record can hold numbers that the module does not list.
//!
//! # Times and numbers
//!
//! 3GPP defines some types as an `OCTET STRING` and describes their digits in a comment.
//! These are recognized by their name, also through types that refer to them:
//!
//! | Type | Value | More columns |
//! |---|---|---|
//! | `TimeStamp` | `Datetime` in UTC, in seconds | `offset`: minutes between local time and UTC |
//! | `IMSI`, `IMEI`, `TBCD-STRING` | `Utf8`, the digits | |
//! | `MSISDN`, `ISDN-AddressString`, `AddressString` | `Utf8`, the digits | `type`: the first byte, 145 for an international number in the plan E.164 |
//! | `BCDDirectoryNumber` | `Utf8`, the digits | `type`, and `presentation`: the byte after it, if present |
//!
//! A component `startTime` gives the columns `startTime` and `startTime_offset`. In a
//! list or a `CHOICE`, the value and what belongs to it are a `Struct` instead. Years
//! are read as 2000 to 2099. Values that do not have this form are an error;
//! [`Asn1Modules::keep_bytes`](crate::schema::asn1::Asn1Modules::keep_bytes) gives the
//! bytes of a type as they are.
//!
//! # Limitations
//!
//! - Definitions are parsed when they are used. Syntax that is not supported matters
//!   only if the converted type needs it.
//! - Types with parameters that are types or sets, selection types (`a < T`) and
//!   recursive types are errors. Parameters that are values only change limits, which
//!   are not used.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::{LogicalType, ProtiumError, Result, Schema};

mod ber;
mod known;
mod mapping;
mod parse;
mod resolve;
mod source;

pub use ber::{BerDecoder, BerReader};
use known::Known;
use mapping::{alternative_schemas, node_schema, part_name};
use parse::{Reader, Spanned, Token, read_module, tokenize};
use resolve::Converter;

/// A set of ASN.1 modules that can refer to each other.
#[derive(Debug, Clone, Default)]
pub struct Asn1Modules {
    modules: Vec<Module>,
    /// Types that [`Known`] does not apply to.
    raw: BTreeSet<String>,
}

impl Asn1Modules {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the modules in `text`. Adding the same module again has no effect.
    ///
    /// # Errors
    ///
    /// [`ProtiumError::Schema`] if `text` holds no complete module, or a module that
    /// differs from one with the same name in the set.
    pub fn add(&mut self, text: &str) -> Result<()> {
        let tokens = tokenize(text)?;
        let mut added: Vec<Module> = Vec::new();
        let mut reader = Reader::new("<root>", "", &tokens, 0);
        while reader.peek().is_some() {
            let module = read_module(&mut reader)?;
            match self
                .modules
                .iter()
                .chain(&added)
                .find(|m| m.name == module.name)
            {
                None => added.push(module),
                Some(known) if known.same_text(&module) => {}
                Some(_) => {
                    return Err(schema_error(
                        &module.name,
                        "two different modules have this name",
                    ));
                }
            }
        }
        if added.is_empty() && tokens.is_empty() {
            return Err(schema_error("<root>", "the text contains no ASN.1 module"));
        }
        self.modules.extend(added);
        Ok(())
    }

    /// Give the values of a type as bytes, although it is known to be a time or a number.
    /// Types that refer to it by another name are not changed if their own name is known
    /// as well: `MSISDN` stays a number after `keep_bytes("AddressString")`.
    ///
    /// # Errors
    ///
    /// [`ProtiumError::Schema`] if no module defines the type. Add the modules first.
    pub fn keep_bytes(&mut self, type_name: &str) -> Result<()> {
        let (_, name) = self.find(type_name)?;
        self.raw.insert(name);
        Ok(())
    }

    /// Convert a type to a schema: a column per component of a `SEQUENCE` or `SET`, or
    /// one column with the name of the type for a `CHOICE`.
    ///
    /// `type_name` is `Type` or `Module.Type`. Without a module, the first added
    /// module that defines the type is used.
    ///
    /// # Errors
    ///
    /// [`ProtiumError::Schema`] if the type is unknown or of another kind, if it needs
    /// a module that was not added, or if it uses unsupported syntax.
    pub fn schema(&self, type_name: &str) -> Result<Schema> {
        node_schema(type_name, &self.node(type_name)?)
    }

    /// Convert any type to a [`LogicalType`]. See [`Asn1Modules::schema`] for
    /// `type_name` and the errors.
    pub fn logical_type(&self, type_name: &str) -> Result<LogicalType> {
        Ok(self.node(type_name)?.logical_type())
    }

    /// A decoder for records of a type, encoded with BER or DER. See
    /// [`Asn1Modules::schema`] for `type_name` and the errors.
    pub fn ber_decoder(&self, type_name: &str) -> Result<BerDecoder> {
        BerDecoder::new(type_name, &self.node(type_name)?)
    }

    /// The `SEQUENCE`, `SET` and `CHOICE` types of the first module that no other type
    /// uses: usually what a file contains.
    pub fn file_types(&self) -> Vec<String> {
        let Some(first) = self.modules.first() else {
            return Vec::new();
        };
        let mut used = HashSet::new();
        let mut found = Vec::new();
        for (index, module) in self.modules.iter().enumerate() {
            for (name, definition) in &module.definitions {
                let Ok(parsed) = self.definition(index, name) else {
                    continue;
                };
                parsed.kind.references(&mut |other| {
                    // A type that contains itself can still be the outer one.
                    if other != name {
                        used.insert(other.to_string());
                    }
                });
                if index == 0 && matches!(parsed.kind, Kind::Struct(_) | Kind::Choice(_)) {
                    found.push((definition.start, name));
                }
            }
        }
        found.sort();
        found
            .into_iter()
            .filter(|(_, name)| first.definitions.contains_key(*name) && !used.contains(*name))
            .map(|(_, name)| name.clone())
            .collect()
    }

    fn node(&self, type_name: &str) -> Result<Node> {
        let (module, name) = self.find(type_name)?;
        let mut converter = Converter::new(self);
        let node = converter.named(module, name, None, 0)?;
        converter.finish(type_name)?;
        Ok(node)
    }

    fn find(&self, type_name: &str) -> Result<(usize, String)> {
        let (module, name) = match type_name.split_once('.') {
            Some((module, name)) => (Some(module), name),
            None => (None, type_name),
        };
        self.modules
            .iter()
            .position(|m| {
                module.is_none_or(|wanted| wanted == m.name) && m.definitions.contains_key(name)
            })
            .map(|i| (i, name.to_string()))
            .ok_or_else(|| schema_error(type_name, "no module defines this type"))
    }

    /// The module that defines a type `module` refers to.
    fn resolve(&self, module: usize, from: Option<&str>, name: &str) -> Result<Resolved> {
        let mut current = module;
        let mut from = from.map(str::to_string);
        // An imported module can import the type itself.
        for _ in 0..=self.modules.len() {
            let here = self.module(current)?;
            if from.is_none() && here.definitions.contains_key(name) {
                return Ok(Resolved::Found(current));
            }
            let Some(source) = from.take().or_else(|| here.imports.get(name).cloned()) else {
                return Err(schema_error(
                    name,
                    format!("module {} neither defines nor imports this type", here.name),
                ));
            };
            match self.modules.iter().position(|m| m.name == source) {
                Some(next) => current = next,
                None => return Ok(Resolved::Missing(source)),
            }
        }
        Err(schema_error(
            name,
            "the modules import this type in a circle",
        ))
    }

    fn module(&self, index: usize) -> Result<&Module> {
        self.modules
            .get(index)
            .ok_or_else(|| schema_error("<root>", "unknown module"))
    }

    fn definition(&self, module: usize, name: &str) -> Result<Type> {
        let module = self.module(module)?;
        let Some(definition) = module.definitions.get(name) else {
            return Err(schema_error(name, "no module defines this type"));
        };
        if definition.repeated {
            return Err(schema_error(
                name,
                format!("module {} defines this type twice", module.name),
            ));
        }
        let mut reader = Reader::new(name, &module.name, &module.tokens, definition.start);
        if definition.type_parameters {
            return Err(reader.error("types with type parameters are not supported"));
        }
        let parsed = reader.read_type(0)?;
        // The next definition, or the end of the module, must follow.
        match reader.peek() {
            None | Some(Token::Word(_)) => Ok(parsed),
            Some(_) => Err(reader.error("unexpected text after the type")),
        }
    }
}

enum Resolved {
    Found(usize),
    Missing(String),
}

fn schema_error(column: &str, reason: impl Into<String>) -> ProtiumError {
    ProtiumError::Schema {
        column: column.to_string(),
        reason: reason.into(),
    }
}

fn missing_modules(type_name: &str, missing: &BTreeMap<String, BTreeSet<String>>) -> ProtiumError {
    let list: Vec<String> = missing
        .iter()
        .map(|(module, types)| {
            let types: Vec<&str> = types.iter().map(String::as_str).collect();
            format!("{module} (for {})", types.join(", "))
        })
        .collect();
    schema_error(
        type_name,
        format!("these imported modules are missing: {}", list.join("; ")),
    )
}

// ---------------------------------------------------------------------------
// Syntax tree
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Module {
    name: String,
    tagging: Tagging,
    /// Imported name → module it comes from.
    imports: HashMap<String, String>,
    definitions: HashMap<String, Definition>,
    /// The text between `BEGIN` and `END`.
    tokens: Vec<Spanned>,
}

impl Module {
    fn same_text(&self, other: &Self) -> bool {
        self.tagging == other.tagging
            && self.tokens.len() == other.tokens.len()
            && self
                .tokens
                .iter()
                .zip(&other.tokens)
                .all(|(a, b)| a.token == b.token)
    }
}

#[derive(Debug, Clone)]
struct Definition {
    /// Index of the first token after `::=`.
    start: usize,
    /// Has parameters that can change the type.
    type_parameters: bool,
    repeated: bool,
}

/// Lowest and highest value of an `INTEGER`; `None` is unlimited.
type Range = (Option<i128>, Option<i128>);

/// How a tag without `IMPLICIT` or `EXPLICIT` applies in a module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tagging {
    Explicit,
    Implicit,
    Automatic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Universal,
    Application,
    Context,
    Private,
}

/// `number` is `None` if the module gives the name of a value instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tag {
    class: Class,
    number: Option<u32>,
}

/// A tag in front of a type, such as `[1] IMPLICIT`.
#[derive(Debug, Clone, Copy)]
struct Prefix {
    tag: Tag,
    explicit: Option<bool>,
}

#[derive(Debug, Clone)]
struct Type {
    /// From the outside to the inside.
    prefixes: Vec<Prefix>,
    kind: Kind,
    /// The number of its own tag. `None` for types that have no own tag.
    universal: Option<u32>,
    range: Option<Range>,
}

#[derive(Debug, Clone)]
enum Kind {
    Bool,
    Null,
    Integer,
    Enumerated,
    Real,
    Text,
    Bytes,
    Struct(Vec<Component>),
    Choice(Vec<Component>),
    List(Box<Type>),
    Reference {
        module: Option<String>,
        name: String,
    },
}

impl Kind {
    /// Call `visit` with every type name in the type.
    fn references(&self, visit: &mut dyn FnMut(&str)) {
        match self {
            Kind::Reference { name, .. } => visit(name),
            Kind::List(inner) => inner.kind.references(visit),
            Kind::Struct(components) | Kind::Choice(components) => {
                for component in components {
                    let inner = match component {
                        Component::Field(field) => &field.field_type,
                        Component::Of(inner) => inner,
                    };
                    inner.kind.references(visit);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone)]
enum Component {
    Field(Field),
    /// `COMPONENTS OF Type`
    Of(Type),
}

#[derive(Debug, Clone)]
struct Field {
    name: String,
    field_type: Type,
    /// `OPTIONAL` or `DEFAULT`.
    optional: bool,
    /// Follows `...`, so records of an older version do not have it.
    extension: bool,
}

// ---------------------------------------------------------------------------
// Types with all references followed
// ---------------------------------------------------------------------------

/// The source of both the Protium type and the decoder, so that they agree.
#[derive(Debug)]
struct Node {
    /// From the outside to the inside. The last one belongs to the content itself,
    /// except for `Choice` and `Open`, which have no tag of their own.
    tags: Vec<Tag>,
    kind: NodeKind,
}

#[derive(Debug)]
enum NodeKind {
    Bool,
    Null,
    I64,
    U64,
    /// An `INTEGER` of any size.
    BigInteger,
    Real,
    /// With the universal tag of its type.
    Text(u32),
    /// With the universal tag of its type.
    Bytes(u32),
    /// Bytes with a known meaning, and the name of their type.
    Known(Known, String),
    /// Any type; its whole encoding is the value.
    Open,
    Struct(Vec<NodeField>),
    Choice(Vec<NodeField>),
    List(Box<Node>),
}

#[derive(Debug)]
struct NodeField {
    name: String,
    node: Node,
    nullable: bool,
    extension: bool,
}

impl Node {
    fn add_tag(&mut self, tag: Tag, explicit: bool) {
        match self.tags.first_mut() {
            Some(outer) if !explicit => *outer = tag,
            // A type without a tag has none to replace.
            _ => self.tags.insert(0, tag),
        }
    }
}
