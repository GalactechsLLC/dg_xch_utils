//! Runs the reference `clvm_rs` operator vectors for the hard fork 2 cost model.
//!
//! The other operator tests pin this VM against its own earlier output. These pin it against
//! the reference implementation, so a cost formula that differs from consensus fails here
//! instead of on the first block that uses the operator.

use dg_xch_core::clvm::program::Program;
use dg_xch_core::clvm::sexp::{AtomBuf, SExp};
use dg_xch_core::consensus::block_generator::BlockGeneratorFlags;
use dg_xch_core::consensus::constants::TESTNET_11;
use num_bigint::BigInt;

// Evaluating `(op (q . a) ...)` costs one operator dispatch plus one quote per argument on top
// of the operator's own cost, which is what the vectors state.
const OP_COST: u64 = 1;
const QUOTE_COST: u64 = 20;

fn opcode(name: &str) -> Option<Vec<u8>> {
    Some(match name {
        "q" => vec![1],
        "a" => vec![2],
        "i" => vec![3],
        "c" => vec![4],
        "f" => vec![5],
        "r" => vec![6],
        "l" => vec![7],
        "x" => vec![8],
        "=" => vec![9],
        ">s" => vec![10],
        "sha256" => vec![11],
        "substr" => vec![12],
        "strlen" => vec![13],
        "concat" => vec![14],
        "+" => vec![16],
        "-" => vec![17],
        "*" => vec![18],
        "/" => vec![19],
        "divmod" => vec![20],
        ">" => vec![21],
        "ash" => vec![22],
        "lsh" => vec![23],
        "logand" => vec![24],
        "logior" => vec![25],
        "logxor" => vec![26],
        "lognot" => vec![27],
        "point_add" | "g1_add" => vec![29],
        "pubkey_for_exp" => vec![30],
        "not" => vec![32],
        "any" => vec![33],
        "all" => vec![34],
        "coinid" => vec![48],
        "g1_subtract" => vec![49],
        "g1_multiply" => vec![50],
        "g1_negate" => vec![51],
        "g2_add" => vec![52],
        "g2_subtract" => vec![53],
        "g2_multiply" => vec![54],
        "g2_negate" => vec![55],
        "g1_map" => vec![56],
        "g2_map" => vec![57],
        "bls_pairing_identity" => vec![58],
        "bls_verify" => vec![59],
        "modpow" => vec![60],
        "%" => vec![61],
        "keccak256" => vec![62],
        "sha256tree" => vec![63],
        "secp256k1_verify_64" => vec![64],
        "secp256r1_verify_65" => vec![65],
        "secp256k1_verify" => vec![0x13, 0xd6, 0x1f, 0x00],
        "secp256r1_verify" => vec![0x1c, 0x3a, 0x8f, 0x00],
        "unknown" => vec![0x00],
        "unknown_add" => vec![0x40],
        "unknown_mul" => vec![0x80],
        "unknown_concat" => vec![0xc0],
        "unknown_x2" => vec![0x01, 0x00],
        "unknown_add_x2" => vec![0x01, 0x40],
        "unknown_mul_x2" => vec![0x01, 0x80],
        "unknown_concat_x2" => vec![0x01, 0xc0],
        _ => return None,
    })
}

fn atom(bytes: Vec<u8>) -> SExp<'static> {
    SExp::Atom(AtomBuf::new(bytes))
}

fn nil() -> SExp<'static> {
    atom(Vec::new())
}

fn parse_atom(token: &str) -> SExp<'static> {
    if token == "0" {
        return nil();
    }
    if let Some(hex) = token.strip_prefix("0x") {
        return atom(hex::decode(hex).expect("hex atom"));
    }
    if let Some(text) = token.strip_prefix('"') {
        return atom(
            text.strip_suffix('"')
                .expect("closing quote")
                .as_bytes()
                .to_vec(),
        );
    }
    if let Ok(number) = token.parse::<BigInt>() {
        return atom(number.to_signed_bytes_be());
    }
    let name = token.strip_prefix('#').unwrap_or(token);
    atom(opcode(name).unwrap_or_else(|| panic!("unknown symbol {token}")))
}

fn pop_token(text: &str) -> (&str, &str) {
    let text = text.trim();
    if let Some(stripped) = text.strip_prefix('"') {
        let end = stripped.find('"').expect("closing quote") + 2;
        return (text[..end].trim(), text[end..].trim());
    }
    if text.starts_with('(') || text.starts_with(')') {
        return (&text[..1], text[1..].trim());
    }
    let end = text.find([' ', ')']).unwrap_or(text.len());
    (text[..end].trim(), text[end..].trim())
}

fn parse_list(text: &str) -> (SExp<'static>, &str) {
    let (first, rest) = pop_token(text);
    if first.is_empty() || first == ")" {
        return (nil(), rest);
    }
    if first == "(" {
        let (head, rest) = parse_list(rest);
        let (tail, rest) = parse_list(rest);
        return (head.cons(tail), rest);
    }
    if first == "." {
        let (node, rest) = parse_exp(rest);
        let (close, rest) = pop_token(rest);
        assert_eq!(close, ")");
        return (node, rest);
    }
    let head = parse_atom(first);
    let (tail, rest) = parse_list(rest);
    (head.cons(tail), rest)
}

fn parse_exp(text: &str) -> (SExp<'static>, &str) {
    let (first, rest) = pop_token(text);
    if first == "(" {
        parse_list(rest)
    } else {
        (parse_atom(first), rest)
    }
}

fn bytes_of(tree: &SExp) -> Vec<u8> {
    Program::new(tree.to_owned())
        .serialized()
        .expect("serializes")
        .to_bytes()
}

// The vectors call each operator function directly with flags of their choosing. Three groups
// cannot be reproduced through the evaluator under the consensus flag set and are skipped:
// `*_strict` negation (hard fork 2 always sets RELAXED_BLS), `x`, whose error is the point, and
// `unknown_add`, whose opcode 0x40 hard fork 2 assigns to `secp256k1_verify` in the reference
// dispatch as well.
fn run_file(name: &str, text: &str, flags: u32, failures: &mut Vec<String>) -> usize {
    let mut ran = 0;
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let (call, expected) = line.split_once("=>").expect("vector has =>");
        let (op_name, args_text) = pop_token(call);
        if op_name.ends_with("_strict") || op_name == "x" || op_name == "unknown_add" {
            continue;
        }
        let operator = opcode(op_name).unwrap_or_else(|| panic!("{name}: operator {op_name}"));
        let (args, rest) = parse_list(args_text);
        assert_eq!(rest, "", "{name}:{}", number + 1);
        // Quote every argument so the evaluator hands the operator exactly this list.
        let mut quoted = Vec::new();
        let mut cursor = &args;
        while let Some(pair) = cursor.maybe_pair() {
            quoted.push(atom(vec![1]).cons(pair.first().to_owned()));
            cursor = pair.rest();
        }
        if !cursor.nullp() {
            continue; // an improper argument list cannot be expressed as quoted arguments
        }
        let count = quoted.len() as u64;
        let program = atom(operator).cons(
            quoted
                .into_iter()
                .rev()
                .fold(nil(), |tail, head| head.cons(tail)),
        );
        ran += 1;
        let result = Program::new(program).run(10_000_000_000, flags, &Program::new(nil()));
        let expected = expected.trim();
        let label = format!("{name}:{} {op_name}", number + 1);
        if expected == "FAIL" {
            if let Ok((cost, _)) = result {
                failures.push(format!("{label}: expected FAIL, ran at cost {cost}"));
            }
            continue;
        }
        let (value_text, cost_text) = expected.split_once('|').expect("vector has a cost");
        let want_cost: u64 = cost_text.trim().parse().expect("cost");
        let (want, rest) = parse_exp(value_text.trim());
        assert_eq!(rest, "", "{label}");
        match result {
            Err(error) => {
                failures.push(format!("{label}: expected cost {want_cost}, got {error:?}"))
            }
            Ok((cost, value)) => {
                let got_cost = cost - OP_COST - QUOTE_COST * count;
                if got_cost != want_cost {
                    failures.push(format!("{label}: cost {got_cost}, reference {want_cost}"));
                } else if bytes_of(value.sexp()) != bytes_of(&want) {
                    failures.push(format!("{label}: result differs from the reference"));
                }
            }
        }
    }
    ran
}

macro_rules! vectors {
    ($($file:literal),* $(,)?) => {
        [$(($file, include_str!(concat!("fixtures/clvm_rs_op_tests/", $file, ".txt")))),*]
    };
}

#[test]
fn hard_fork_2_operators_match_the_reference_vectors() {
    let flags =
        BlockGeneratorFlags::for_height(&TESTNET_11, TESTNET_11.hard_fork2_height).clvm_flags;
    let files = vectors![
        "test-core-ops-v2",
        "test-more-ops-v2",
        "test-modpow-v2",
        "test-sha256-v2",
        "test-sha256tree-v2",
        "test-sha256tree-hash-v2",
        "test-keccak256-v2",
        "test-keccak256-generated-v2",
        "test-unknown-ops-v2",
        "test-blspy-g1-v2",
        "test-blspy-g2-v2",
        "test-blspy-hash-v2",
        "test-blspy-pairing-v2",
        "test-blspy-verify-v2",
        "test-bls-zk-v2",
    ];
    let mut failures = Vec::new();
    let mut ran = 0;
    for (name, text) in files {
        let before = failures.len();
        let count = run_file(name, text, flags, &mut failures);
        eprintln!(
            "  {name}: {count} vectors, {} failures",
            failures.len() - before
        );
        ran += count;
    }
    assert!(ran > 3_600, "only {ran} vectors ran");
    assert!(
        failures.is_empty(),
        "{} of {ran} vectors diverge from the reference:\n{}",
        failures.len(),
        failures
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
