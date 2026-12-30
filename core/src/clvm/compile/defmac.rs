//! Preprocessor macros of the strict Chia dialects (`defmac`).
//!
//! A `defmac` body is an ordinary function that runs at compile time on the unevaluated forms
//! of its call, and may call the program's own functions and constants. It is evaluated here on
//! source forms rather than on compiled CLVM so that a string, a symbol and a number with the
//! same bytes stay distinct in the expansion.

use super::conditions::read_form;
use super::tokenizer::{Token, TokenType};
use super::utils::parse_value;
use super::{Compiler, Function};
use crate::clvm::runtime::ClvmRuntime;
use crate::clvm::sexp::SExp;
use crate::constants::{NULL_SEXP, QUOTE_SEXP};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{Error, ErrorKind};

/// A source form: one token, or a list with an optional dotted tail.
#[derive(Debug, Clone, PartialEq)]
pub enum Form<'a> {
    Leaf(Token<'a>),
    List(Vec<Form<'a>>, Option<Box<Form<'a>>>),
}

#[derive(Debug, Clone)]
pub struct Defmac<'a> {
    pub name: Cow<'a, [u8]>,
    pattern: Form<'a>,
    body: Form<'a>,
}

const NIL: Form<'static> = Form::List(Vec::new(), None);

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message.into())
}

fn leaf<'a>(bytes: Vec<u8>) -> Form<'a> {
    Form::Leaf(Token {
        bytes: Cow::Owned(bytes),
        index: 0,
        t_type: TokenType::Expression,
    })
}

/// Read one form from a token stream. `None` when the stream is at a closing paren or its end.
pub(super) fn read<'a>(
    tokens: &mut std::iter::Peekable<impl Iterator<Item = Token<'a>>>,
) -> Result<Option<Form<'a>>, Error> {
    while tokens
        .peek()
        .is_some_and(|token| token.t_type == TokenType::Comment)
    {
        tokens.next();
    }
    let Some(token) = tokens.peek() else {
        return Ok(None);
    };
    match token.t_type {
        TokenType::EndCons | TokenType::DotCons => Ok(None),
        TokenType::Expression => Ok(tokens.next().map(Form::Leaf)),
        _ => {
            tokens.next();
            let mut items = vec![];
            let mut tail = None;
            loop {
                if let Some(item) = read(tokens)? {
                    items.push(item);
                    continue;
                }
                match tokens.next().map(|token| token.t_type) {
                    Some(TokenType::EndCons) => break,
                    Some(TokenType::DotCons) if !items.is_empty() => {
                        tail = Some(Box::new(
                            read(tokens)?
                                .ok_or_else(|| invalid("Expected a form after the dot"))?,
                        ));
                        while tokens
                            .peek()
                            .is_some_and(|token| token.t_type == TokenType::Comment)
                        {
                            tokens.next();
                        }
                        if tokens.next().map(|token| token.t_type) != Some(TokenType::EndCons) {
                            return Err(invalid("Expected the list to close after its tail"));
                        }
                        break;
                    }
                    _ => return Err(Error::new(ErrorKind::UnexpectedEof, "Unclosed list")),
                }
            }
            // `(a . (b c))` is the list `(a b c)`.
            if let Some(Form::List(rest, rest_tail)) = tail.as_deref() {
                items.extend(rest.iter().cloned());
                tail = rest_tail.clone();
            }
            Ok(Some(Form::List(items, tail)))
        }
    }
}

pub(super) fn write<'a>(form: &Form<'a>, tokens: &mut Vec<Token<'a>>) {
    let token = |bytes: &'static [u8], t_type| Token {
        bytes: Cow::Borrowed(bytes),
        index: 0,
        t_type,
    };
    match form {
        Form::Leaf(token) => tokens.push(token.clone()),
        Form::List(items, tail) => {
            tokens.push(token(b"(", TokenType::StartCons));
            for item in items {
                write(item, tokens);
            }
            if let Some(tail) = tail {
                tokens.push(token(b".", TokenType::DotCons));
                write(tail, tokens);
            }
            tokens.push(token(b")", TokenType::EndCons));
        }
    }
}

#[derive(PartialEq)]
enum Kind {
    String,
    Number,
    Symbol,
}

fn kind(bytes: &[u8]) -> Kind {
    if bytes.starts_with(b"\"") || bytes.starts_with(b"'") {
        Kind::String
    } else if bytes.starts_with(b"0x")
        || bytes.starts_with(b"0X")
        || crate::clvm::assemble::handle_int(bytes).is_some()
    {
        Kind::Number
    } else {
        Kind::Symbol
    }
}

fn symbol<'b>(form: &'b Form<'_>) -> Option<&'b [u8]> {
    match form {
        Form::Leaf(token) if kind(&token.bytes) == Kind::Symbol => Some(token.bytes.as_ref()),
        _ => None,
    }
}

fn string_bytes(form: &Form<'_>) -> Result<Vec<u8>, Error> {
    match form {
        Form::Leaf(token) if kind(&token.bytes) == Kind::String => parse_value(&token.bytes)
            .map_err(Error::other)?
            .atom()
            .map(|atom| atom.as_ref().to_vec())
            .map_err(Error::other),
        _ => Err(invalid("string required")),
    }
}

fn quote_string<'a>(bytes: &[u8]) -> Form<'a> {
    // A string that cannot be written between quotes is written as the bytes it holds.
    if bytes
        .iter()
        .all(|byte| (b' '..=b'~').contains(byte) && !b"\"\\".contains(byte))
    {
        let mut text = vec![b'"'];
        text.extend_from_slice(bytes);
        text.push(b'"');
        leaf(text)
    } else {
        atom_form(bytes)
    }
}

fn atom_form<'a>(bytes: &[u8]) -> Form<'a> {
    let number = num_bigint::BigInt::from_signed_bytes_be(bytes);
    if bytes.is_empty() {
        NIL
    } else if crate::formatting::bigint_to_bytes(&number, true) == bytes {
        // Bytes that are the shortest form of a number are that number.
        leaf(number.to_string().into_bytes())
    } else {
        leaf(format!("0x{}", hex::encode(bytes)).into_bytes())
    }
}

fn to_sexp(form: &Form<'_>) -> Result<SExp<'static>, Error> {
    Ok(match form {
        Form::Leaf(token) => parse_value(&token.bytes).map_err(Error::other)?,
        Form::List(items, tail) => {
            let mut value = match tail {
                Some(tail) => to_sexp(tail)?,
                None => NULL_SEXP,
            };
            for item in items.iter().rev() {
                value = to_sexp(item)?.cons(value);
            }
            value
        }
    })
}

fn from_sexp<'a>(value: &SExp<'_>) -> Form<'a> {
    match value {
        SExp::Atom(atom) => atom_form(atom.as_ref()),
        SExp::Pair(_) => {
            let mut items = vec![];
            let mut rest = value;
            while let SExp::Pair(pair) = rest {
                items.push(from_sexp(pair.first()));
                rest = pair.rest();
            }
            let tail = (*rest != NULL_SEXP).then(|| Box::new(from_sexp(rest)));
            Form::List(items, tail)
        }
    }
}

fn first_rest<'a>(form: &Form<'a>) -> Option<(Form<'a>, Form<'a>)> {
    let Form::List(items, tail) = form else {
        return None;
    };
    let (first, rest) = items.split_first()?;
    Some((
        first.clone(),
        if rest.is_empty() {
            tail.as_deref().cloned().unwrap_or(NIL)
        } else {
            Form::List(rest.to_vec(), tail.clone())
        },
    ))
}

fn cons<'a>(first: Form<'a>, rest: Form<'a>) -> Form<'a> {
    match rest {
        Form::List(mut items, tail) => {
            items.insert(0, first);
            Form::List(items, tail)
        }
        rest => Form::List(vec![first], Some(Box::new(rest))),
    }
}

fn bind<'a>(
    pattern: &Form<'a>,
    value: &Form<'a>,
    bindings: &mut Vec<(Vec<u8>, Form<'a>)>,
) -> Result<(), Error> {
    match pattern {
        Form::Leaf(token) => bindings.push((token.bytes.to_vec(), value.clone())),
        Form::List(items, None) if items.is_empty() => {}
        Form::List(..) => {
            let (pattern_first, pattern_rest) =
                first_rest(pattern).ok_or_else(|| invalid("Bad macro argument pattern"))?;
            // A missing argument binds as nil, as a path into a short list would.
            let (first, rest) = first_rest(value).unwrap_or((NIL, NIL));
            bind(&pattern_first, &first, bindings)?;
            bind(&pattern_rest, &rest, bindings)?;
        }
    }
    Ok(())
}

pub fn parse<'a>(tokens: &mut std::vec::IntoIter<Token<'a>>) -> Result<Defmac<'a>, Error> {
    let name = tokens
        .next()
        .filter(|token| token.t_type == TokenType::Expression)
        .ok_or_else(|| invalid("Expected macro name"))?;
    let pattern = read_form(tokens)?;
    let body = read_form(tokens)?;
    if tokens
        .find(|token| token.t_type != TokenType::Comment)
        .map(|token| token.t_type)
        != Some(TokenType::EndCons)
        || tokens.next().is_some()
    {
        return Err(invalid("Expected end of macro"));
    }
    let form = |tokens: Vec<Token<'a>>| {
        read(&mut tokens.into_iter().peekable())?.ok_or_else(|| invalid("Expected a macro form"))
    };
    Ok(Defmac {
        name: name.bytes,
        pattern: form(pattern)?,
        body: form(body)?,
    })
}

/// Expand every `defmac` call in `tokens`, which holds one or more forms and may end with the
/// closing paren of the declaration they were read from.
pub fn expand<'a>(
    compiler: &'a Compiler<'a>,
    tokens: Vec<Token<'a>>,
) -> Result<Vec<Token<'a>>, Error> {
    let macros = compiler.defmacs.read();
    if !tokens.iter().any(|token| {
        token.t_type == TokenType::Expression
            && macros
                .iter()
                .any(|definition| definition.name == token.bytes)
    }) {
        return Ok(tokens);
    }
    let mut expander = Expander {
        compiler,
        macros: &macros,
        functions: HashMap::new(),
        evaluating: vec![],
        remaining: 1_000_000,
    };
    let mut stream = tokens.into_iter().peekable();
    let mut result = vec![];
    loop {
        match read(&mut stream)? {
            Some(form) => write(&expander.expand(&form, 0)?, &mut result),
            None => match stream.next() {
                Some(token) => result.push(token),
                None => break,
            },
        }
    }
    Ok(result)
}

/// Evaluate a `defconst` expression into the data it stands for.
pub fn evaluate<'a>(
    compiler: &'a Compiler<'a>,
    name: &[u8],
    tokens: Vec<Token<'a>>,
) -> Result<Vec<Token<'a>>, Error> {
    let form = read(&mut tokens.into_iter().peekable())?
        .ok_or_else(|| invalid("Expected a constant value"))?;
    let macros = compiler.defmacs.read();
    let mut expander = Expander {
        compiler,
        macros: &macros,
        functions: HashMap::new(),
        evaluating: vec![name.to_vec()],
        remaining: 1_000_000,
    };
    let value = expander.eval(&form, &vec![], 0)?;
    let mut result = vec![];
    write(&value, &mut result);
    Ok(result)
}

struct Expander<'a, 'b> {
    compiler: &'a Compiler<'a>,
    macros: &'b [Defmac<'a>],
    functions: HashMap<Vec<u8>, Option<(Form<'a>, Form<'a>)>>,
    /// The constants whose definitions are being evaluated, outermost first.
    evaluating: Vec<Vec<u8>>,
    remaining: usize,
}

type Bindings<'a> = Vec<(Vec<u8>, Form<'a>)>;

impl<'a> Expander<'a, '_> {
    fn step(&mut self, depth: usize) -> Result<(), Error> {
        if depth >= 512 || self.remaining == 0 {
            return Err(invalid("Macro expansion limit exceeded"));
        }
        self.remaining -= 1;
        Ok(())
    }

    fn int_fix(&self) -> bool {
        self.compiler
            .int_fix
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn truthy(&self, form: &Form<'a>) -> Result<bool, Error> {
        Ok(match form {
            Form::List(items, tail) => !items.is_empty() || tail.is_some(),
            Form::Leaf(token) => {
                let value = parse_value(&token.bytes).map_err(Error::other)?;
                let atom = value.atom().map_err(Error::other)?;
                if self.int_fix() {
                    !atom.as_ref().is_empty()
                } else {
                    // Before the integer fix, any atom with the value zero was false.
                    atom.as_int().sign() != num_bigint::Sign::NoSign
                }
            }
        })
    }

    fn nilize(&self, form: Form<'a>) -> Result<Form<'a>, Error> {
        Ok(match form {
            Form::List(items, tail) => Form::List(
                items
                    .into_iter()
                    .map(|item| self.nilize(item))
                    .collect::<Result<_, _>>()?,
                match tail {
                    Some(tail) => match self.nilize(*tail)? {
                        Form::List(items, None) if items.is_empty() => None,
                        tail => Some(Box::new(tail)),
                    },
                    None => None,
                },
            ),
            form if self.truthy(&form)? => form,
            _ => NIL,
        })
    }

    /// Expand inner forms first, then the form itself for as long as it names a macro.
    fn expand(&mut self, form: &Form<'a>, depth: usize) -> Result<Form<'a>, Error> {
        self.step(depth)?;
        let Form::List(items, tail) = form else {
            return Ok(form.clone());
        };
        let mut expanded = Vec::with_capacity(items.len());
        for item in items {
            expanded.push(self.expand(item, depth + 1)?);
        }
        let tail = match tail {
            Some(tail) => Some(Box::new(self.expand(tail, depth + 1)?)),
            None => None,
        };
        let form = Form::List(expanded, tail);
        let Some((head, arguments)) = first_rest(&form) else {
            return Ok(form);
        };
        let Some(definition) = symbol(&head)
            .and_then(|name| self.macros.iter().rev().find(|m| m.name.as_ref() == name))
            .cloned()
        else {
            return Ok(form);
        };
        let mut bindings = vec![];
        bind(&definition.pattern, &arguments, &mut bindings)?;
        let result = self
            .eval(&definition.body, &bindings, depth + 1)
            .map_err(|error| {
                Error::new(
                    error.kind(),
                    format!(
                        "Macro {}: {error}",
                        String::from_utf8_lossy(&definition.name)
                    ),
                )
            })?;
        let result = self.nilize(result)?;
        self.expand(&result, depth + 1)
    }

    fn function(&mut self, name: &[u8]) -> Result<Option<(Form<'a>, Form<'a>)>, Error> {
        if let Some(found) = self.functions.get(name) {
            return Ok(found.clone());
        }
        let declared: Option<Function<'a>> = self
            .compiler
            .functions
            .read()
            .iter()
            .chain(self.compiler.inline_functions.read().iter())
            .find(|function| function.name.bytes.as_ref() == name)
            .cloned();
        let found = match declared {
            None => None,
            Some(function) => {
                let pattern = if function.argument_pattern.is_empty() {
                    let mut names: Vec<_> = function
                        .argument_names
                        .into_iter()
                        .map(Form::Leaf)
                        .collect();
                    let rest = if function.has_rest_arg {
                        names.pop().map(Box::new)
                    } else {
                        None
                    };
                    match rest {
                        Some(rest) if names.is_empty() => *rest,
                        rest => Form::List(names, rest),
                    }
                } else {
                    read(&mut function.argument_pattern.into_iter().peekable())?
                        .ok_or_else(|| invalid("Expected function arguments"))?
                };
                let body = read(&mut function.function_body.into_iter().peekable())?
                    .ok_or_else(|| invalid("Expected a function body"))?;
                Some((pattern, body))
            }
        };
        self.functions.insert(name.to_vec(), found.clone());
        Ok(found)
    }

    /// The value of a constant as data, evaluating it first if it is still an expression.
    fn constant(&mut self, name: &[u8], depth: usize) -> Result<Option<Form<'a>>, Error> {
        let found: Option<(Vec<Token<'a>>, bool)> = self
            .compiler
            .constants
            .read()
            .iter()
            .find(|constant| constant.name.bytes.as_ref() == name)
            .map(|constant| (constant.value.clone(), constant.evaluated));
        let Some((tokens, evaluated)) = found else {
            return Ok(None);
        };
        let form = read(&mut tokens.into_iter().peekable())?
            .ok_or_else(|| invalid("Expected a constant value"))?;
        if evaluated {
            return Ok(Some(form));
        }
        // A definition that needs its own value never ends, so name the constants instead of
        // recursing until the stack runs out.
        if self.evaluating.iter().any(|pending| pending == name) {
            let mut names: Vec<_> = self
                .evaluating
                .iter()
                .map(|pending| String::from_utf8_lossy(pending).into_owned())
                .collect();
            names.push(String::from_utf8_lossy(name).into_owned());
            return Err(invalid(format!(
                "Dependency cycle in defconst: {}",
                names.join(" -> ")
            )));
        }
        self.evaluating.push(name.to_vec());
        let value = self.eval(&form, &vec![], depth + 1);
        self.evaluating.pop();
        value.map(Some)
    }

    fn eval(
        &mut self,
        form: &Form<'a>,
        bindings: &Bindings<'a>,
        depth: usize,
    ) -> Result<Form<'a>, Error> {
        self.step(depth)?;
        let (head, arguments) = match form {
            Form::Leaf(token) => {
                if kind(&token.bytes) != Kind::Symbol {
                    return Ok(form.clone());
                }
                if let Some((_, value)) = bindings
                    .iter()
                    .rev()
                    .find(|(name, _)| name == token.bytes.as_ref())
                {
                    return Ok(value.clone());
                }
                if let Some(value) = self.constant(&token.bytes, depth)? {
                    return Ok(value);
                }
                return Err(invalid(format!(
                    "Unbound name {} in a macro",
                    String::from_utf8_lossy(&token.bytes)
                )));
            }
            Form::List(..) => match first_rest(form) {
                None => return Ok(NIL),
                Some(parts) => parts,
            },
        };
        // The number 1 is the quote operator, as it is in compiled code.
        let numeric_quote = matches!(&head, Form::Leaf(token)
            if kind(&token.bytes) == Kind::Number
                && parse_value(&token.bytes).is_ok_and(|value| value == QUOTE_SEXP));
        if numeric_quote {
            return Ok(arguments);
        }
        let Some(operator) = symbol(&head).map(<[u8]>::to_vec) else {
            return Err(invalid("Expected an operator name in a macro"));
        };
        if operator == b"q" {
            return Ok(arguments);
        }
        let Form::List(raw, None) = &arguments else {
            return Err(invalid("Expected a proper argument list in a macro"));
        };
        match (operator.as_slice(), raw.len()) {
            (b"quote", 1) => return Ok(raw[0].clone()),
            (b"qq", 1) => return self.quasiquote(&raw[0], bindings, depth + 1),
            (b"if", count) if count >= 3 => {
                // `(if a b c d e)` reads as `(if a b (if c d e))`.
                let mut at = 0;
                loop {
                    if raw.len() - at < 3 {
                        return Err(invalid("Expected if arguments in a macro"));
                    }
                    let condition = self.eval(&raw[at], bindings, depth + 1)?;
                    if self.truthy(&condition)? {
                        return self.eval(&raw[at + 1], bindings, depth + 1);
                    }
                    if raw.len() - at == 3 {
                        return self.eval(&raw[at + 2], bindings, depth + 1);
                    }
                    at += 2;
                }
            }
            _ => {}
        }
        if self
            .macros
            .iter()
            .any(|m| m.name.as_ref() == operator.as_slice())
        {
            let expanded = self.expand(form, depth + 1)?;
            return self.eval(&expanded, bindings, depth + 1);
        }
        let mut values = Vec::with_capacity(raw.len());
        for argument in raw {
            values.push(self.eval(argument, bindings, depth + 1)?);
        }
        if let Some((pattern, body)) = self.function(&operator)? {
            let mut scope = vec![];
            bind(&pattern, &Form::List(values, None), &mut scope)?;
            return self.eval(&body, &scope, depth + 1);
        }
        let flag = |value: bool| if value { leaf(b"1".to_vec()) } else { NIL };
        let number = |form: &Form<'a>| -> Result<num_bigint::BigInt, Error> {
            match form {
                Form::Leaf(token) if kind(&token.bytes) != Kind::String => {
                    Ok(parse_value(&token.bytes)
                        .map_err(Error::other)?
                        .atom()
                        .map_err(Error::other)?
                        .as_int())
                }
                Form::List(items, None) if items.is_empty() => Ok(num_bigint::BigInt::from(0u8)),
                _ => Err(invalid("Not a number")),
            }
        };
        match (operator.as_slice(), values.len()) {
            (b"list", _) => Ok(Form::List(values, None)),
            (b"c", 2) => {
                let rest = values.pop().unwrap_or(NIL);
                let first = values.pop().unwrap_or(NIL);
                Ok(cons(first, rest))
            }
            (b"f", 1) => first_rest(&values[0])
                .map(|(first, _)| first)
                .ok_or_else(|| invalid("first of non-cons in a macro")),
            (b"r", 1) => first_rest(&values[0])
                .map(|(_, rest)| rest)
                .ok_or_else(|| invalid("rest of non-cons in a macro")),
            (b"l", 1) => Ok(flag(first_rest(&values[0]).is_some())),
            (b"string?", 1) => Ok(flag(
                matches!(&values[0], Form::Leaf(token) if kind(&token.bytes) == Kind::String),
            )),
            (b"number?", 1) => Ok(flag(match &values[0] {
                Form::Leaf(token) => kind(&token.bytes) == Kind::Number,
                Form::List(items, tail) => items.is_empty() && tail.is_none(),
            })),
            (b"symbol?", 1) => Ok(flag(symbol(&values[0]).is_some())),
            (b"symbol->string", 1) => symbol(&values[0])
                .map(quote_string)
                .ok_or_else(|| invalid("atom required")),
            (b"string->symbol", 1) => Ok(leaf(string_bytes(&values[0])?)),
            (b"string->number", 1) => {
                let text = string_bytes(&values[0])?;
                if crate::clvm::assemble::handle_int(&text).is_none() {
                    return Err(invalid("bad number"));
                }
                Ok(leaf(text))
            }
            (b"number->string", 1) => Ok(quote_string(number(&values[0])?.to_string().as_bytes())),
            (b"string-append", _) => {
                let mut text = vec![];
                for value in &values {
                    text.extend(string_bytes(value)?);
                }
                Ok(quote_string(&text))
            }
            (b"string-length", 1) => Ok(leaf(
                string_bytes(&values[0])?.len().to_string().into_bytes(),
            )),
            (b"substring", 3) => {
                let text = string_bytes(&values[0])?;
                let bound = |form: &Form<'a>| {
                    usize::try_from(number(form)?).map_err(|_| invalid("Value out of range"))
                };
                let (start, end) = (bound(&values[1])?, bound(&values[2])?);
                if start > end || end > text.len() {
                    return Err(invalid("start greater than end in substring"));
                }
                Ok(quote_string(&text[start..end]))
            }
            _ => {
                let Some(operator_atom) = super::utils::operator_atom(operator.as_slice()) else {
                    return Err(Error::new(
                        ErrorKind::Unsupported,
                        format!(
                            "Unknown function {} in a macro",
                            String::from_utf8_lossy(&operator)
                        ),
                    ));
                };
                let mut program = NULL_SEXP;
                for value in values.iter().rev() {
                    program = QUOTE_SEXP.clone().cons(to_sexp(value)?).cons(program);
                }
                let program = operator_atom.cons(program);
                ClvmRuntime::new(10_000_000, 0)
                    .run(&program, &NULL_SEXP)
                    .map(|(_, value)| from_sexp(&value))
                    .map_err(Error::other)
            }
        }
    }

    fn quasiquote(
        &mut self,
        form: &Form<'a>,
        bindings: &Bindings<'a>,
        depth: usize,
    ) -> Result<Form<'a>, Error> {
        self.step(depth)?;
        let Form::List(items, tail) = form else {
            return Ok(form.clone());
        };
        if tail.is_none() && items.len() == 2 && symbol(&items[0]) == Some(b"unquote".as_slice()) {
            return self.eval(&items[1], bindings, depth + 1);
        }
        let mut result = match tail {
            Some(tail) => self.quasiquote(tail, bindings, depth + 1)?,
            None => NIL,
        };
        // `(a . (unquote b))` unquotes the tail.
        let mut end = items.len();
        if tail.is_none()
            && items.len() >= 3
            && symbol(&items[items.len() - 2]) == Some(b"unquote".as_slice())
        {
            result = self.eval(&items[items.len() - 1], bindings, depth + 1)?;
            end -= 2;
        }
        for item in items[..end].iter().rev() {
            result = cons(self.quasiquote(item, bindings, depth + 1)?, result);
        }
        Ok(result)
    }
}
