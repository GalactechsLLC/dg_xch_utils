//! Constant folding as the cl-23 optimizer does it.
//!
//! The optimizer walks an expression from its root and only looks through calls to operators.
//! A call folds when every argument is a number written in the source, a quoted value, or a
//! call that folded. A named constant, a string and `()` are not constants to it, and nothing
//! inside the arguments of a function call is visited. The branches of an `if` are compiled as
//! programs of their own, so each one is a root again. The same walk turns `(if (not c) a b)`
//! into `(if c b a)`, so that too only happens where the optimizer looks.
//!
//! A call to a function of the program whose arguments are all constants is run while
//! compiling and replaced with its result. The reference compiler does that in the program body
//! outside the branches of an `if`; it does not survive such a call inside a function.

use super::defmac::{Form, read, write};
use super::tokenizer::{Token, TokenType};
use super::utils::get_function_pointer;
use super::utils::{operator_atom, parse_value};
use super::{Compiler, Function};
use crate::clvm::assemble::handle_int;
use crate::clvm::runtime::ClvmRuntime;
use crate::clvm::sexp::SExp;
use crate::constants::{APPLY_SEXP, COMPAT_CHIA, CONS_SEXP, OPT_REFERENCE};
use crate::constants::{NULL_SEXP, QUOTE_SEXP};
use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::io::{Error, ErrorKind};
use std::sync::atomic::Ordering;

/// The compiled functions of the program, to run constant calls with.
struct Functions {
    environment: SExp<'static>,
    names: Vec<Vec<u8>>,
}

fn head<'b>(form: &'b Form<'_>) -> Option<&'b [u8]> {
    match form {
        Form::List(items, _) => match items.first() {
            Some(Form::Leaf(token)) => Some(token.bytes.as_ref()),
            _ => None,
        },
        Form::Leaf(_) => None,
    }
}

/// A form that starts with nil is the data it spells, not a call.
fn nil_headed(form: &Form<'_>) -> bool {
    match form {
        Form::List(items, _) => match items.first() {
            Some(Form::List(first, None)) => first.is_empty(),
            Some(Form::Leaf(token)) => handle_int(&token.bytes)
                .is_some_and(|value| value.sign() == num_bigint::Sign::NoSign),
            _ => false,
        },
        Form::Leaf(_) => false,
    }
}

fn leaf<'a>(bytes: Vec<u8>) -> Form<'a> {
    Form::Leaf(Token {
        bytes: Cow::Owned(bytes),
        index: 0,
        t_type: TokenType::Expression,
    })
}

/// The data a quoted form stands for.
fn quoted(form: &Form<'_>) -> Result<SExp<'static>, Error> {
    Ok(match form {
        Form::Leaf(token) => {
            let bytes = token.bytes.as_ref();
            if handle_int(bytes).is_some()
                || bytes.starts_with(b"0x")
                || bytes.starts_with(b"0X")
                || bytes.starts_with(b"\"")
                || bytes.starts_with(b"'")
            {
                parse_value(bytes).map_err(Error::other)?
            } else {
                SExp::from(bytes.to_vec())
            }
        }
        Form::List(items, tail) => {
            let mut value = match tail {
                Some(tail) => quoted(tail)?,
                None => NULL_SEXP,
            };
            for item in items.iter().rev() {
                value = quoted(item)?.cons(value);
            }
            value
        }
    })
}

fn data<'a>(value: &SExp<'_>) -> Form<'a> {
    match value {
        SExp::Atom(atom) => {
            let bytes = atom.as_ref();
            let number = num_bigint::BigInt::from_signed_bytes_be(bytes);
            if bytes.is_empty() {
                Form::List(vec![], None)
            } else if crate::formatting::bigint_to_bytes(&number, true) == bytes {
                leaf(number.to_string().into_bytes())
            } else {
                leaf(format!("0x{}", hex::encode(bytes)).into_bytes())
            }
        }
        SExp::Pair(_) => {
            let mut items = vec![];
            let mut rest = value;
            while let SExp::Pair(pair) = rest {
                items.push(data(pair.first()));
                rest = pair.rest();
            }
            let tail = (*rest != NULL_SEXP).then(|| Box::new(data(rest)));
            Form::List(items, tail)
        }
    }
}

/// The value of a form that folding reported as constant.
fn constant(form: &Form<'_>) -> Result<SExp<'static>, Error> {
    match form {
        Form::Leaf(token) => parse_value(token.bytes.as_ref()).map_err(Error::other),
        Form::List(..) if nil_headed(form) => quoted(form),
        Form::List(items, tail) if head(form) == Some(b"quote") && items.len() == 2 => {
            debug_assert!(tail.is_none());
            quoted(&items[1])
        }
        Form::List(items, tail) => quoted(&Form::List(items[1..].to_vec(), tail.clone())),
    }
}

fn quote<'a>(value: &SExp<'_>) -> Form<'a> {
    match data(value) {
        Form::List(mut items, tail) => {
            items.insert(0, leaf(b"q".to_vec()));
            Form::List(items, tail)
        }
        value => Form::List(vec![leaf(b"q".to_vec())], Some(Box::new(value))),
    }
}

struct Folder<'b, 'a> {
    compiler: &'b Compiler<'a>,
    functions: &'b [Function<'a>],
    /// Whether a constant call to a function may be run here.
    calls: Cell<bool>,
    /// How many constant calls were run.
    called: Cell<usize>,
    compiled: OnceCell<Option<Functions>>,
}

impl<'a> Folder<'_, 'a> {
    /// Fold an `if` branch, which is compiled as a program of its own and has no functions to
    /// run a constant call with.
    fn branch(&self, form: &Form<'a>) -> Result<(bool, Form<'a>), Error> {
        let calls = self.calls.replace(false);
        let folded = self.fold(form);
        self.calls.set(calls);
        folded
    }

    /// The program's functions, compiled without looking for constant calls.
    fn compiled(&self) -> &Option<Functions> {
        self.compiled.get_or_init(|| {
            let outer = self.compiler;
            let inner = Compiler::new(
                Cow::Owned(outer.reader.source().to_vec()),
                outer.flags,
                outer.opt_level,
                outer.include_dirs,
            );
            inner.keep_constant_calls.store(true, Ordering::Relaxed);
            let program = inner.compile().ok()?.to_owned();
            // `(a (q . body) (c (q . environment) 1))`
            let arguments = program.sexp().rest().ok()?.rest().ok()?.first().ok()?;
            let environment = arguments.rest().ok()?.first().ok()?.rest().ok()?;
            let mut names: Vec<Vec<u8>> = inner
                .table_names
                .read()
                .iter()
                .map(|name| name.to_vec())
                .collect();
            if names.is_empty() {
                names = inner
                    .functions
                    .read()
                    .iter()
                    .map(|function| function.name.bytes.to_vec())
                    .collect();
            }
            Some(Functions {
                environment: environment.to_owned(),
                names,
            })
        })
    }

    /// Run a call to one of the program's functions when all its arguments are constants.
    fn call(
        &self,
        name: &[u8],
        items: &[Form<'a>],
        tail: Option<&Form<'a>>,
    ) -> Result<Option<Form<'a>>, Error> {
        // `(f a &rest t)` passes `t` as the rest of the arguments.
        let (items, tail) = match items {
            [named @ .., Form::Leaf(marker), rest] if marker.bytes.as_ref() == b"&rest" => {
                (named, Some(rest))
            }
            _ => (items, tail),
        };
        let mut arguments = match tail {
            Some(tail) => match self.fold(tail)? {
                (true, tail) => constant(&tail)?,
                _ => return Ok(None),
            },
            None => NULL_SEXP,
        };
        for item in items[1..].iter().rev() {
            match self.fold(item)? {
                (true, item) => arguments = constant(&item)?.cons(arguments),
                _ => return Ok(None),
            }
        }
        let Some(functions) = self.compiled() else {
            return Ok(None);
        };
        let Some(index) = functions.names.iter().position(|known| known == name) else {
            return Ok(None);
        };
        let function = SExp::from(&get_function_pointer(
            index,
            0,
            functions.names.len(),
            true,
        )?);
        // `(a function (c 2 (q . arguments)))`, run with the environment as its first argument.
        let call = APPLY_SEXP.clone().cons(
            function.cons(
                CONS_SEXP
                    .clone()
                    .cons(SExp::from(2u8).cons(QUOTE_SEXP.clone().cons(arguments).cons(NULL_SEXP)))
                    .cons(NULL_SEXP),
            ),
        );
        let environment = functions.environment.clone().cons(NULL_SEXP);
        let (_, value) = ClvmRuntime::new(11_000_000_000, 0)
            .run(&call, &environment)
            .map_err(|error| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "Constant call to {} failed: {error}",
                        String::from_utf8_lossy(name)
                    ),
                )
            })?;
        self.called.set(self.called.get() + 1);
        Ok(Some(quote(&value)))
    }

    /// Fold an expression the optimizer reaches. Returns whether it is a constant.
    fn fold(&self, form: &Form<'a>) -> Result<(bool, Form<'a>), Error> {
        let (items, tail) = match form {
            // A written zero reads as nil, which is not a constant here.
            Form::Leaf(token) => {
                return Ok((
                    handle_int(&token.bytes)
                        .is_some_and(|value| value.sign() != num_bigint::Sign::NoSign),
                    form.clone(),
                ));
            }
            Form::List(items, tail) => (items, tail),
        };
        if nil_headed(form) {
            return Ok((true, form.clone()));
        }
        let Some(name) = head(form) else {
            return Ok((false, self.skip(form)));
        };
        if name == b"q" || (name == b"quote" && items.len() == 2 && tail.is_none()) {
            return Ok((true, form.clone()));
        }
        if self.calls.get()
            && self
                .functions
                .iter()
                .any(|f| !f.generated && f.name.bytes.as_ref() == name)
            && let Some(value) = self.call(name, items, tail.as_deref())?
        {
            return Ok((true, value));
        }
        // `/` is an inline function of the standard environment, not an operator.
        if tail.is_some()
            || name == b"@"
            || name == b"/"
            || self.functions.iter().any(|f| f.name.bytes.as_ref() == name)
        {
            return Ok((false, self.skip(form)));
        }
        if name == b"if" && items.len() == 4 {
            // `(if (not c) a b)` becomes `(if c b a)`.
            let (mut condition, mut when_true, mut when_false) = (&items[1], &items[2], &items[3]);
            while let Form::List(parts, None) = condition
                && parts.len() == 2
                && head(condition) == Some(b"not")
            {
                condition = &parts[1];
                std::mem::swap(&mut when_true, &mut when_false);
            }
            let (constant_condition, condition) = self.fold(condition)?;
            if constant_condition {
                let chosen = if constant(&condition)? == NULL_SEXP {
                    when_false
                } else {
                    when_true
                };
                return Ok((false, self.branch(chosen)?.1));
            }
            return Ok((
                false,
                Form::List(
                    vec![
                        items[0].clone(),
                        condition,
                        self.branch(when_true)?.1,
                        self.branch(when_false)?.1,
                    ],
                    None,
                ),
            ));
        }
        if name == b"list" {
            // `list` is a chain of `c` ending in nil by now, so its items are reached but the
            // list itself is never a constant.
            let mut folded = vec![items[0].clone()];
            for item in &items[1..] {
                folded.push(self.fold(item)?.1);
            }
            return Ok((false, Form::List(folded, None)));
        }
        let Some(operator) = operator_atom(name) else {
            return Ok((false, self.skip(form)));
        };
        let mut all_constant = true;
        let mut folded = vec![items[0].clone()];
        for item in &items[1..] {
            let (is_constant, item) = self.fold(item)?;
            all_constant &= is_constant;
            folded.push(item);
        }
        if all_constant {
            let mut program = NULL_SEXP;
            for item in folded[1..].iter().rev() {
                program = QUOTE_SEXP.clone().cons(constant(item)?).cons(program);
            }
            if let Ok((_, value)) =
                ClvmRuntime::new(10_000_000, 0).run(&operator.cons(program), &NULL_SEXP)
            {
                return Ok((true, quote(&value)));
            }
        }
        Ok((false, Form::List(folded, None)))
    }

    /// An expression the optimizer does not look into: only the `if` branches inside it fold.
    fn skip(&self, form: &Form<'a>) -> Form<'a> {
        let Form::List(items, tail) = form else {
            return form.clone();
        };
        if nil_headed(form) {
            return form.clone();
        }
        match head(form) {
            Some(b"q") | Some(b"quote") => form.clone(),
            Some(b"if") if items.len() == 4 && tail.is_none() => Form::List(
                vec![
                    items[0].clone(),
                    self.skip(&items[1]),
                    self.branch(&items[2])
                        .map_or_else(|_| items[2].clone(), |v| v.1),
                    self.branch(&items[3])
                        .map_or_else(|_| items[3].clone(), |v| v.1),
                ],
                None,
            ),
            _ => Form::List(
                items.iter().map(|item| self.skip(item)).collect(),
                tail.clone(),
            ),
        }
    }
}

impl<'a> Compiler<'a> {
    /// Fold the constants of one function body or of the program body. `functions` are the
    /// program's functions, whose calls the optimizer does not fold through.
    pub(super) fn fold_constants(
        &self,
        tokens: Vec<Token<'a>>,
        functions: &[Function<'a>],
    ) -> Result<Vec<Token<'a>>, Error> {
        let folder = Folder {
            compiler: self,
            functions,
            calls: Cell::new(false),
            called: Cell::new(0),
            compiled: OnceCell::new(),
        };
        let mut stream = tokens.into_iter().peekable();
        let mut result = vec![];
        loop {
            match read(&mut stream)? {
                Some(form) => write(&folder.fold(&form)?.1, &mut result),
                None => match stream.next() {
                    Some(token) => result.push(token),
                    None => break,
                },
            }
        }
        Ok(result)
    }

    /// Run the constant calls of the program body, before anything else rewrites it. Returns
    /// the body when a call was run. `functions` are the program's functions that are not
    /// inline.
    pub(super) fn fold_constant_calls(
        &self,
        tokens: &[Token<'a>],
        functions: &[Function<'a>],
    ) -> Result<Option<Vec<Token<'a>>>, Error> {
        if self.opt_level != OPT_REFERENCE
            || self.flags & COMPAT_CHIA == 0
            || self.compiler_version.load(Ordering::Relaxed) != 23
            || self.keep_constant_calls.load(Ordering::Relaxed)
            || !tokens.iter().any(|token| {
                token.t_type == TokenType::Expression
                    && functions.iter().any(|f| f.name.bytes == token.bytes)
            })
        {
            return Ok(None);
        }
        let folder = Folder {
            compiler: self,
            functions,
            calls: Cell::new(true),
            called: Cell::new(0),
            compiled: OnceCell::new(),
        };
        let mut stream = tokens.iter().cloned().peekable();
        let mut result = vec![];
        loop {
            match read(&mut stream)? {
                Some(form) => write(&folder.fold(&form)?.1, &mut result),
                None => match stream.next() {
                    Some(token) => result.push(token),
                    None => break,
                },
            }
        }
        Ok((folder.called.get() != 0).then_some(result))
    }
}
