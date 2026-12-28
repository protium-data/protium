//! Tokenize modules and parse ASN.1 type definitions without following references.

use std::collections::HashMap;

use crate::{MAX_NESTED_DEPTH, ProtiumError, Result};

use super::{
    Class, Component, Definition, Field, Kind, Module, Prefix, Range, Tag, Tagging, Type,
    schema_error,
};

/// Reserved words that cannot name a type or a component.
const RESERVED: &[&str] = &[
    "ABSENT",
    "ALL",
    "ANY",
    "APPLICATION",
    "AUTOMATIC",
    "BEGIN",
    "BIT",
    "BMPString",
    "BOOLEAN",
    "BY",
    "CHARACTER",
    "CHOICE",
    "CLASS",
    "COMPONENT",
    "COMPONENTS",
    "CONSTRAINED",
    "CONTAINING",
    "DATE",
    "DATE-TIME",
    "DEFAULT",
    "DEFINED",
    "DEFINITIONS",
    "DURATION",
    "EMBEDDED",
    "END",
    "ENUMERATED",
    "EXCEPT",
    "EXPLICIT",
    "EXPORTS",
    "EXTENSIBILITY",
    "EXTERNAL",
    "FALSE",
    "FROM",
    "GeneralString",
    "GeneralizedTime",
    "GraphicString",
    "IA5String",
    "IDENTIFIER",
    "IMPLICIT",
    "IMPLIED",
    "IMPORTS",
    "INCLUDES",
    "INSTANCE",
    "INTEGER",
    "INTERSECTION",
    "ISO646String",
    "MACRO",
    "MAX",
    "MIN",
    "NOTATION",
    "NULL",
    "NumericString",
    "OBJECT",
    "OCTET",
    "OF",
    "OPTIONAL",
    "ObjectDescriptor",
    "PATTERN",
    "PDV",
    "PRESENT",
    "PRIVATE",
    "PrintableString",
    "REAL",
    "RELATIVE-OID",
    "SEQUENCE",
    "SET",
    "SIZE",
    "STRING",
    "SYNTAX",
    "T61String",
    "TAGS",
    "TIME",
    "TIME-OF-DAY",
    "TRUE",
    "TeletexString",
    "UNION",
    "UNIQUE",
    "UNIVERSAL",
    "UTCTime",
    "UTF8String",
    "UniversalString",
    "VideotexString",
    "VisibleString",
    "WITH",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
    /// A name or a reserved word.
    Word(String),
    /// A number without sign, at most `i128::MAX`.
    Number(i128),
    /// A string, such as `"abc"` or `'0F'H`.
    Quoted(String),
    /// `::=`
    Assign,
    /// `..`
    Range,
    /// `...`
    Ellipsis,
    Symbol(char),
}

#[derive(Debug, Clone)]
pub(super) struct Spanned {
    pub(super) token: Token,
    line: usize,
}

pub(super) fn tokenize(text: &str) -> Result<Vec<Spanned>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut tokens = Vec::new();
    let mut line = 1;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let (token, len) = if c.is_whitespace() {
            (None, c.len_utf8())
        } else if rest.starts_with("--") {
            (None, line_comment_len(rest))
        } else if rest.starts_with("/*") {
            let len = block_comment_len(rest).ok_or_else(|| {
                schema_error("<root>", format!("line {line}: the comment does not end"))
            })?;
            (None, len)
        } else if c == '"' || c == '\'' {
            let len = quoted_len(rest, c).ok_or_else(|| {
                schema_error("<root>", format!("line {line}: the string does not end"))
            })?;
            (Some(Token::Quoted(rest[..len].to_string())), len)
        } else if c.is_ascii_digit() {
            let len = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let number = rest[..len].parse().unwrap_or(i128::MAX);
            (Some(Token::Number(number)), len)
        } else if c.is_alphabetic() {
            let len = word_len(rest);
            (Some(Token::Word(rest[..len].to_string())), len)
        } else if rest.starts_with("::=") {
            (Some(Token::Assign), 3)
        } else if rest.starts_with("...") {
            (Some(Token::Ellipsis), 3)
        } else if rest.starts_with("..") {
            (Some(Token::Range), 2)
        } else {
            (Some(Token::Symbol(c)), c.len_utf8())
        };
        if let Some(token) = token {
            tokens.push(Spanned { token, line });
        }
        line += rest[..len].matches('\n').count();
        rest = &rest[len..];
    }
    Ok(tokens)
}

/// A comment ends at the end of the line or at the next `--`.
fn line_comment_len(rest: &str) -> usize {
    let end = rest.find('\n').unwrap_or(rest.len());
    let line = &rest[..end];
    // A line of dashes is a separator, whatever their number.
    if line.trim_end().bytes().all(|b| b == b'-') {
        return end;
    }
    let Some(close) = line[2..].find("--").map(|i| i + 2) else {
        return end;
    };
    // `--- text ---`: the odd dash belongs to the comment.
    let dashes = line[close..].bytes().take_while(|b| *b == b'-').count();
    close + 2 + dashes % 2
}

/// Block comments can contain others.
fn block_comment_len(rest: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = 0;
    loop {
        let next = at + rest[at..].find(['/', '*'])?;
        if rest[next..].starts_with("/*") {
            depth += 1;
            at = next + 2;
        } else if rest[next..].starts_with("*/") {
            depth -= 1;
            at = next + 2;
            if depth == 0 {
                return Some(at);
            }
        } else {
            at = next + 1;
        }
    }
}

/// Length of a string with its quotes. `""` inside a string is a quote.
fn quoted_len(rest: &str, quote: char) -> Option<usize> {
    let mut at = 1;
    loop {
        at += rest[at..].find(quote)? + 1;
        if quote == '"' && rest[at..].starts_with('"') {
            at += 1;
        } else {
            return Some(at);
        }
    }
}

/// Letters, digits and single hyphens; a hyphen is not the last character.
fn word_len(rest: &str) -> usize {
    let mut len = 0;
    let mut chars = rest.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next_continues = chars
            .peek()
            .is_some_and(|(_, n)| n.is_alphanumeric() || *n == '_');
        if c.is_alphanumeric() || c == '_' || (c == '-' && next_continues) {
            len = at + c.len_utf8();
        } else {
            break;
        }
    }
    len
}

fn is_type_name(word: &str) -> bool {
    word.starts_with(char::is_uppercase) && !RESERVED.contains(&word)
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

pub(super) struct Reader<'a> {
    /// The definition and module being read, for errors.
    definition: &'a str,
    module: &'a str,
    tokens: &'a [Spanned],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(
        definition: &'a str,
        module: &'a str,
        tokens: &'a [Spanned],
        at: usize,
    ) -> Self {
        Self {
            definition,
            module,
            tokens,
            at,
        }
    }

    pub(super) fn error(&self, reason: impl std::fmt::Display) -> ProtiumError {
        let line = self
            .tokens
            .get(self.at)
            .or(self.tokens.last())
            .map_or(1, |t| t.line);
        let place = if self.module.is_empty() {
            format!("line {line}")
        } else {
            format!("module {}, line {line}", self.module)
        };
        schema_error(self.definition, format!("{place}: {reason}"))
    }

    fn peek_at(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.at + offset).map(|t| &t.token)
    }

    pub(super) fn peek(&self) -> Option<&'a Token> {
        self.peek_at(0)
    }

    fn is_symbol(&self, symbol: char) -> bool {
        self.peek() == Some(&Token::Symbol(symbol))
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(w)) if w == word)
    }

    fn take_symbol(&mut self, symbol: char) -> bool {
        let found = self.is_symbol(symbol);
        self.at += usize::from(found);
        found
    }

    fn take_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        self.at += usize::from(found);
        found
    }

    fn expect_symbol(&mut self, symbol: char) -> Result<()> {
        if self.take_symbol(symbol) {
            Ok(())
        } else {
            Err(self.error(format!("expected '{symbol}'")))
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.take_word(word) {
            Ok(())
        } else {
            Err(self.error(format!("expected {word}")))
        }
    }

    fn name(&mut self, what: &str) -> Result<&'a str> {
        match self.peek() {
            Some(Token::Word(word)) if !RESERVED.contains(&word.as_str()) => {
                self.at += 1;
                Ok(word)
            }
            _ => Err(self.error(format!("expected {what}"))),
        }
    }

    /// Skip a bracket and everything up to the one that closes it. Returns what is
    /// between them.
    fn skip_brackets(&mut self) -> Result<&'a [Spanned]> {
        let start = self.at;
        let mut depth = 0usize;
        while let Some(token) = self.peek() {
            match token {
                Token::Symbol('{' | '(' | '[') => depth += 1,
                Token::Symbol('}' | ')' | ']') => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.at += 1;
            if depth == 0 {
                return Ok(self.tokens.get(start + 1..self.at - 1).unwrap_or(&[]));
            }
        }
        self.at = start;
        Err(self.error("the bracket is not closed"))
    }

    /// Skip a value or an exception mark, up to the end of the component.
    fn skip_component_rest(&mut self) -> Result<()> {
        while let Some(token) = self.peek() {
            match token {
                Token::Symbol(',' | '}' | ']') => break,
                Token::Symbol('{' | '(' | '[') => {
                    self.skip_brackets()?;
                }
                _ => self.at += 1,
            }
        }
        Ok(())
    }

    pub(super) fn read_type(&mut self, depth: usize) -> Result<Type> {
        if depth > MAX_NESTED_DEPTH {
            return Err(self.error("the type is nested too deeply"));
        }
        let mut prefixes = Vec::new();
        while self.is_symbol('[') {
            let tag = read_tag(self.skip_brackets()?);
            let explicit = if self.take_word("EXPLICIT") {
                Some(true)
            } else if self.take_word("IMPLICIT") {
                Some(false)
            } else {
                None
            };
            prefixes.push(Prefix { tag, explicit });
        }
        let Some(Token::Word(word)) = self.peek() else {
            return Err(self.error("expected a type"));
        };
        self.at += 1;
        let kind = match word.as_str() {
            "BOOLEAN" => Kind::Bool,
            "NULL" => Kind::Null,
            "REAL" => Kind::Real,
            "INTEGER" => {
                if self.is_symbol('{') {
                    self.skip_brackets()?;
                }
                Kind::Integer
            }
            "ENUMERATED" => {
                if !self.is_symbol('{') {
                    return Err(self.error("expected '{'"));
                }
                self.skip_brackets()?;
                Kind::Enumerated
            }
            "BIT" => {
                self.expect_word("STRING")?;
                if self.is_symbol('{') {
                    self.skip_brackets()?;
                }
                Kind::Bytes
            }
            "OCTET" => {
                self.expect_word("STRING")?;
                Kind::Bytes
            }
            "CHARACTER" => {
                self.expect_word("STRING")?;
                Kind::Bytes
            }
            "EMBEDDED" => {
                self.expect_word("PDV")?;
                Kind::Bytes
            }
            "OBJECT" => {
                self.expect_word("IDENTIFIER")?;
                Kind::Text
            }
            "ANY" => {
                if self.take_word("DEFINED") {
                    self.expect_word("BY")?;
                    self.name("a component name")?;
                }
                Kind::Bytes
            }
            "INSTANCE" => {
                self.expect_word("OF")?;
                self.name("a class name")?;
                Kind::Bytes
            }
            "EXTERNAL" | "TeletexString" | "T61String" | "VideotexString" => Kind::Bytes,
            "RELATIVE-OID" | "UTF8String" | "IA5String" | "PrintableString" | "VisibleString"
            | "ISO646String" | "NumericString" | "GraphicString" | "GeneralString"
            | "BMPString" | "UniversalString" | "ObjectDescriptor" | "UTCTime"
            | "GeneralizedTime" | "DATE" | "TIME-OF-DAY" | "DATE-TIME" | "TIME" | "DURATION" => {
                Kind::Text
            }
            "SEQUENCE" | "SET" if self.is_symbol('{') => Kind::Struct(self.components(depth)?),
            "SEQUENCE" | "SET" => {
                // SEQUENCE (SIZE (1..5)) OF, or without the outer brackets.
                self.take_word("SIZE");
                if self.is_symbol('(') {
                    self.skip_brackets()?;
                }
                self.expect_word("OF")?;
                // The element can have a name.
                if let (Some(Token::Word(name)), Some(Token::Word(_) | Token::Symbol('['))) =
                    (self.peek(), self.peek_at(1))
                    && name.starts_with(char::is_lowercase)
                {
                    self.at += 1;
                }
                Kind::List(Box::new(self.read_type(depth + 1)?))
            }
            "CHOICE" => {
                if !self.is_symbol('{') {
                    return Err(self.error("expected '{'"));
                }
                Kind::Choice(self.components(depth)?)
            }
            name if is_type_name(name) => self.reference(name)?,
            other => {
                self.at -= 1;
                return Err(self.error(format!("'{other}' is not a supported type")));
            }
        };
        let mut range = None;
        while self.is_symbol('(') {
            range = read_range(self.skip_brackets()?).or(range);
        }
        // `CLASS.&field` starts with a type name and has no tag.
        let universal = universal_tag(word);
        Ok(Type {
            prefixes,
            kind,
            universal,
            range,
        })
    }

    /// The rest of a reference: `Type`, `Module.Type` or `CLASS.&field`.
    fn reference(&mut self, first: &str) -> Result<Kind> {
        let mut module = None;
        let mut name = first.to_string();
        if self.take_symbol('.') {
            if self.take_symbol('&') {
                // The type depends on another component of the record.
                self.name("a field name")?;
                while self.take_symbol('.') {
                    self.expect_symbol('&')?;
                    self.name("a field name")?;
                }
                return Ok(Kind::Bytes);
            }
            module = Some(name);
            name = self.name("a type name")?.to_string();
        }
        // Arguments. The definition says whether they matter.
        if self.is_symbol('{') {
            self.skip_brackets()?;
        }
        Ok(Kind::Reference { module, name })
    }

    /// The components of a `SEQUENCE`, `SET` or `CHOICE`, with their brackets.
    fn components(&mut self, depth: usize) -> Result<Vec<Component>> {
        self.expect_symbol('{')?;
        let mut components = Vec::new();
        let mut extension = false;
        if self.take_symbol('}') {
            return Ok(components);
        }
        loop {
            // [[ ... ]] holds the components that one version added.
            let group = self.is_symbol('[');
            if group {
                self.expect_symbol('[')?;
                self.expect_symbol('[')?;
                if matches!(self.peek(), Some(Token::Number(_))) {
                    self.at += 1;
                    self.expect_symbol(':')?;
                }
            }
            loop {
                if self.peek() == Some(&Token::Ellipsis) {
                    self.at += 1;
                    extension = !extension;
                    self.skip_component_rest()?;
                } else if self.take_word("COMPONENTS") {
                    self.expect_word("OF")?;
                    components.push(Component::Of(self.read_type(depth + 1)?));
                } else {
                    let name = self.name("a component name")?.to_string();
                    let field_type = self.read_type(depth + 1)?;
                    let optional = self.take_word("OPTIONAL");
                    let default = !optional && self.take_word("DEFAULT");
                    if default {
                        self.skip_component_rest()?;
                    }
                    components.push(Component::Field(Field {
                        name,
                        field_type,
                        optional: optional || default,
                        extension,
                    }));
                }
                if !(group && self.take_symbol(',')) {
                    break;
                }
            }
            if group {
                self.expect_symbol(']')?;
                self.expect_symbol(']')?;
            }
            if self.take_symbol('}') {
                return Ok(components);
            }
            if !self.take_symbol(',') {
                return Err(self.error("expected ',' or '}'"));
            }
        }
    }
}

/// The tag that a type has by itself.
fn universal_tag(word: &str) -> Option<u32> {
    Some(match word {
        "BOOLEAN" => 1,
        "INTEGER" => 2,
        "BIT" => 3,
        "OCTET" => 4,
        "NULL" => 5,
        "OBJECT" => 6,
        "ObjectDescriptor" => 7,
        "EXTERNAL" | "INSTANCE" => 8,
        "REAL" => 9,
        "ENUMERATED" => 10,
        "EMBEDDED" => 11,
        "UTF8String" => 12,
        "RELATIVE-OID" => 13,
        "TIME" => 14,
        "SEQUENCE" => 16,
        "SET" => 17,
        "NumericString" => 18,
        "PrintableString" => 19,
        "TeletexString" | "T61String" => 20,
        "VideotexString" => 21,
        "IA5String" => 22,
        "UTCTime" => 23,
        "GeneralizedTime" => 24,
        "GraphicString" => 25,
        "VisibleString" | "ISO646String" => 26,
        "GeneralString" => 27,
        "UniversalString" => 28,
        "CHARACTER" => 29,
        "BMPString" => 30,
        "DATE" => 31,
        "TIME-OF-DAY" => 32,
        "DATE-TIME" => 33,
        "DURATION" => 34,
        _ => return None,
    })
}

/// Read what is between the brackets of a tag, such as `APPLICATION 5`.
fn read_tag(tokens: &[Spanned]) -> Tag {
    let class = match tokens.first().map(|t| &t.token) {
        Some(Token::Word(w)) if w == "UNIVERSAL" => Class::Universal,
        Some(Token::Word(w)) if w == "APPLICATION" => Class::Application,
        Some(Token::Word(w)) if w == "PRIVATE" => Class::Private,
        _ => Class::Context,
    };
    let number = match tokens.last().map(|t| &t.token) {
        Some(Token::Number(n)) => u32::try_from(*n).ok(),
        _ => None,
    };
    Tag { class, number }
}

/// The range of a constraint such as `0..255` or `1 | 5..MAX`. `None` for all others,
/// also when more values can be added (`...`).
fn read_range(tokens: &[Spanned]) -> Option<Range> {
    let mut bounds: Vec<Option<i128>> = Vec::new();
    let mut negative = false;
    let (mut low_open, mut high_open) = (false, false);
    for spanned in tokens {
        match &spanned.token {
            Token::Symbol('-') => {
                negative = true;
                continue;
            }
            Token::Number(n) => bounds.push(Some(if negative { -*n } else { *n })),
            Token::Word(w) if w == "MIN" => low_open = true,
            Token::Word(w) if w == "MAX" => high_open = true,
            Token::Word(w) if w == "UNION" => {}
            Token::Range | Token::Symbol('|') => {}
            _ => return None,
        }
        negative = false;
    }
    let numbers: Vec<i128> = bounds.into_iter().flatten().collect();
    Some((
        numbers.iter().min().copied().filter(|_| !low_open),
        numbers.iter().max().copied().filter(|_| !high_open),
    ))
}

/// Read `Name { ... } DEFINITIONS ... ::= BEGIN ... END`.
pub(super) fn read_module(reader: &mut Reader<'_>) -> Result<Module> {
    let name = reader.name("a module name")?.to_string();
    if reader.is_symbol('{') {
        reader.skip_brackets()?;
    }
    reader.expect_word("DEFINITIONS")?;
    let mut tagging = Tagging::Explicit;
    while let Some(Token::Word(word)) = reader.peek() {
        match word.as_str() {
            "IMPLICIT" => tagging = Tagging::Implicit,
            "AUTOMATIC" => tagging = Tagging::Automatic,
            _ => {}
        }
        reader.at += 1;
    }
    if reader.peek() != Some(&Token::Assign) {
        return Err(reader.error("expected '::='"));
    }
    reader.at += 1;
    reader.expect_word("BEGIN")?;
    let start = reader.at;
    // Macros have their own BEGIN and END.
    let mut depth = 1usize;
    while depth > 0 {
        match reader.peek() {
            Some(Token::Word(w)) if w == "BEGIN" => depth += 1,
            Some(Token::Word(w)) if w == "END" => depth -= 1,
            Some(_) => {}
            None => return Err(reader.error(format!("module {name} has no END"))),
        }
        reader.at += 1;
    }
    let tokens = reader
        .tokens
        .get(start..reader.at - 1)
        .unwrap_or(&[])
        .to_vec();

    let mut body = Reader::new("<root>", &name, &tokens, 0);
    if body.take_word("EXPORTS") {
        while !body.take_symbol(';') {
            if body.peek().is_none() {
                return Err(body.error("EXPORTS does not end with ';'"));
            }
            body.at += 1;
        }
    }
    let imports = if body.take_word("IMPORTS") {
        read_imports(&mut body)?
    } else {
        HashMap::new()
    };
    let definitions = find_definitions(&tokens, body.at);
    Ok(Module {
        name,
        tagging,
        imports,
        definitions,
        tokens,
    })
}

/// Read `A, B FROM Module { ... } C FROM Other;`.
fn read_imports(reader: &mut Reader<'_>) -> Result<HashMap<String, String>> {
    let mut imports = HashMap::new();
    loop {
        if reader.take_symbol(';') {
            return Ok(imports);
        }
        let mut names = Vec::new();
        while !reader.take_word("FROM") {
            match reader.peek() {
                Some(Token::Word(word)) => names.push(word.clone()),
                Some(Token::Symbol(',' | '{' | '}')) => {}
                _ => return Err(reader.error("expected FROM or ';' in IMPORTS")),
            }
            reader.at += 1;
        }
        let module = reader.name("a module name")?.to_string();
        // The identifier of the module: { ... } or the name of a value.
        if reader.is_symbol('{') {
            reader.skip_brackets()?;
        } else if let Some(Token::Word(word)) = reader.peek()
            && word.starts_with(char::is_lowercase)
            && !matches!(reader.peek_at(1), Some(Token::Symbol(',')))
            && !matches!(reader.peek_at(1), Some(Token::Word(next)) if next == "FROM")
        {
            reader.at += 1;
        }
        if reader.take_word("WITH") {
            reader.at += 1;
        }
        imports.extend(names.into_iter().map(|name| (name, module.clone())));
    }
}

/// Find where the type definitions start, without parsing them.
fn find_definitions(tokens: &[Spanned], from: usize) -> HashMap<String, Definition> {
    let token = |i: Option<usize>| i.and_then(|i| tokens.get(i)).map(|t| &t.token);
    let mut definitions: HashMap<String, Definition> = HashMap::new();
    let mut depth = 0usize;
    // Where a bracket at the outer level opened last.
    let mut opened = from;
    for (i, spanned) in tokens.iter().enumerate().skip(from) {
        match spanned.token {
            Token::Symbol('{' | '(' | '[') => {
                if depth == 0 {
                    opened = i;
                }
                depth += 1;
                continue;
            }
            Token::Symbol('}' | ')' | ']') => {
                depth = depth.saturating_sub(1);
                continue;
            }
            Token::Assign if depth == 0 => {}
            _ => continue,
        }
        // `Name ::=`, or `Name {Parameter} ::=`.
        let parameters = token(i.checked_sub(1)) == Some(&Token::Symbol('}'));
        let name_at = if parameters {
            opened.checked_sub(1)
        } else {
            i.checked_sub(1)
        };
        let Some(Token::Word(name)) = token(name_at) else {
            continue;
        };
        if !is_type_name(name) || token(Some(i + 1)) == Some(&Token::Symbol('{')) {
            // A value, or a set of values or objects.
            continue;
        }
        // `value Type ::= 5` defines a value. In `a INTEGER ::= b Type ::= ...`,
        // b belongs to the definition before.
        let before = name_at
            .and_then(|i| i.checked_sub(1))
            .filter(|i| *i >= from);
        if let Some(Token::Word(word)) = token(before)
            && word.starts_with(char::is_lowercase)
            && token(before.and_then(|i| i.checked_sub(1))) != Some(&Token::Assign)
        {
            continue;
        }
        definitions
            .entry(name.clone())
            .and_modify(|d| d.repeated = true)
            .or_insert(Definition {
                start: i + 1,
                type_parameters: parameters && has_type_parameters(tokens, opened, i),
                repeated: false,
            });
    }
    definitions
}

/// Whether a parameter list, `{Governor : value, Type}`, has more than values.
fn has_type_parameters(tokens: &[Spanned], start: usize, end: usize) -> bool {
    let list = tokens.get(start..end).unwrap_or(&[]);
    list.iter().enumerate().any(|(i, spanned)| {
        let governor = list.get(i + 1).map(|t| &t.token) == Some(&Token::Symbol(':'));
        matches!(&spanned.token, Token::Word(w) if w.starts_with(char::is_uppercase) && !governor)
    })
}
