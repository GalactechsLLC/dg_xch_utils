//! The last step the Chia compiler takes from `*standard-cl-23*` on.
//!
//! A program with functions or `defconst` constants is `(a (q . body) (c (q . table) 1))`: the
//! body runs with the table in front of its arguments. The Chia compiler then passes the whole
//! program through its classic optimizer, which tries to push the environment into the body.
//! It keeps the result only when every operand of the body's outer form ends up as a path or
//! as a constant, which in practice means a body that reads constants and calls no function.
//! The table is gone from such a program, and the constants it read are quoted in place.

use crate::clvm::runtime::ClvmRuntime;
use crate::clvm::sexp::SExp;
use crate::constants::{CONS_SEXP, NULL_SEXP, QUOTE_SEXP};
use num_bigint::BigInt;

/// Cost allowed for evaluating a constant expression, as for constant calls.
const MAX_COST: u64 = 11_000_000_000;

/// The program `(a (q . body) arguments)` without its table, when the Chia compiler would
/// write it so. `arguments` is `(c (q . table) 1)`.
pub(super) fn without_table(body: &SExp<'_>, arguments: &SExp<'_>) -> Option<SExp<'static>> {
    let parts = arguments.ref_list();
    let [cons, table, one] = parts.as_slice() else {
        return None;
    };
    let table = match table {
        SExp::Pair(pair) if pair.first() == &QUOTE_SEXP => pair.rest(),
        _ => return None,
    };
    if *cons != &CONS_SEXP || **one != SExp::from(1u8) || !arguments.arg_count_is(3) {
        return None;
    }
    let moved = substitute(body, table)?;
    if seems_constant(&moved) {
        return settle(moved);
    }
    let mut operands = vec![];
    let mut rest = &moved;
    while let SExp::Pair(pair) = rest {
        operands.push(settle(pair.first().to_owned())?);
        rest = pair.rest();
    }
    if !rest.nullp() || operands.is_empty() {
        return None;
    }
    let mut program = NULL_SEXP;
    for operand in operands.into_iter().rev() {
        program = operand.cons(program);
    }
    Some(program)
}

/// `code` with each path taken through `(c (q . table) 1)`: a path into the table becomes the
/// constant it finds there, and a path into the arguments becomes that path from the root.
/// `None` when the code reads the whole environment, which keeps the table.
fn substitute(code: &SExp<'_>, table: &SExp<'_>) -> Option<SExp<'static>> {
    let pair = match code {
        SExp::Atom(atom) => {
            let mut path = atom.as_int();
            if path <= BigInt::from(1u8) {
                return None;
            }
            let into_arguments = path.bit(0);
            path >>= 1;
            if into_arguments {
                return Some(SExp::from(&path));
            }
            let mut value = table;
            while path > BigInt::from(1u8) {
                let SExp::Pair(pair) = value else {
                    return None;
                };
                value = if path.bit(0) {
                    pair.rest()
                } else {
                    pair.first()
                };
                path >>= 1;
            }
            return Some(QUOTE_SEXP.clone().cons(value.to_owned()));
        }
        SExp::Pair(pair) => pair,
    };
    let operator = match pair.first() {
        operator if operator == &QUOTE_SEXP => return Some(code.to_owned()),
        SExp::Atom(_) => pair.first().to_owned(),
        operator => substitute(operator, table)?,
    };
    let mut operands = vec![];
    let mut rest = pair.rest();
    while let SExp::Pair(pair) = rest {
        operands.push(substitute(pair.first(), table)?);
        rest = pair.rest();
    }
    if !rest.nullp() {
        return None;
    }
    let mut list = NULL_SEXP;
    for operand in operands.into_iter().rev() {
        list = operand.cons(list);
    }
    Some(operator.cons(list))
}

/// Whether `code` reads nothing from its environment, so that running it gives a constant.
fn seems_constant(code: &SExp<'_>) -> bool {
    let SExp::Pair(pair) = code else {
        return code.nullp();
    };
    match pair.first() {
        SExp::Atom(operator) => match operator.as_ref() {
            [1] => return true,
            // A raise is left to fail when the program runs.
            [8] => return false,
            _ => {}
        },
        operator => {
            if !seems_constant(operator) {
                return false;
            }
        }
    }
    let mut rest = pair.rest();
    while let SExp::Pair(pair) = rest {
        if !seems_constant(pair.first()) {
            return false;
        }
        rest = pair.rest();
    }
    rest.nullp()
}

/// An operand as the optimizer leaves it: a path, or a constant with its value worked out.
/// `None` for an operand that still computes something when the program runs.
fn settle(code: SExp<'static>) -> Option<SExp<'static>> {
    let quote = |value: SExp<'static>| {
        if value.nullp() {
            NULL_SEXP
        } else {
            QUOTE_SEXP.clone().cons(value)
        }
    };
    match &code {
        SExp::Atom(_) => Some(code),
        SExp::Pair(pair) if pair.first() == &QUOTE_SEXP => Some(quote(pair.rest().to_owned())),
        _ if seems_constant(&code) => ClvmRuntime::new(MAX_COST, 0)
            .run(&code, &NULL_SEXP)
            .ok()
            .map(|(_, value)| quote(value.to_owned())),
        _ => None,
    }
}
