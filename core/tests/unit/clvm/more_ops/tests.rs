//! Behavioral tests for the arithmetic / hashing / bitwise / string
//! operators. Operands are quoted; results follow canonical CLVM operator semantics.
use crate::clvm::arena::Arena;
use crate::clvm::dialect::{ChiaDialect, Dialect};
use crate::clvm::program::{Program, SerializedProgram};
use crate::clvm::sexp::SExp;
use crate::clvm::utils::INFINITE_COST;
use crate::errors::ClvmError;
use num_bigint::BigInt;
use std::io::ErrorKind;

#[test]
fn op_sha256_matches_the_reference_digest() {
    use sha2::Digest;
    let mut arena = crate::clvm::arena::Arena::new();
    for blobs in [
        vec![b"".to_vec()],
        vec![b"chia".to_vec()],
        vec![vec![0xAB; 31], vec![0xCD; 64]],
        vec![vec![0x01; 1_000_000]],
    ] {
        let mut reference = sha2::Sha256::new();
        for b in &blobs {
            reference.update(b);
        }
        let mut args = arena.new_atom(&[]).expect("nil");
        for b in blobs.iter().rev() {
            let item = arena.new_atom(b).expect("atom");
            args = arena.new_pair(item, args).expect("pair");
        }
        let (cost, out) = super::op_sha256(
            &arena,
            args,
            u64::MAX,
            &crate::clvm::dialect::ChiaDialect::new(0),
        )
        .expect("op runs");
        let (_, node) = out.materialize(&mut arena, cost).expect("materialize");
        let got = arena.atom(node).expect("digest atom");
        assert_eq!(got.as_ref(), reference.finalize().as_slice());
    }
}

fn run_op(op: u8, args: &[SExp<'static>]) -> Result<SExp<'static>, ClvmError> {
    let mut items = vec![SExp::from(op)];
    for a in args {
        items.push(SExp::from((1_u8, a.clone())));
    }
    let program = Program::new(SExp::from(items));
    program
        .run(INFINITE_COST, 0, &Program::default())
        .map(|(_c, out)| out.sexp().to_owned())
}

fn int(sexp: &SExp) -> BigInt {
    sexp.atom().unwrap().as_int()
}
fn bytes(sexp: &SExp) -> Vec<u8> {
    sexp.atom().unwrap().as_ref().to_vec()
}

fn run_hex(program: &str, flags: u32) -> Result<(u64, String), ClvmError> {
    let bytes = SerializedProgram::from_hex(program).unwrap();
    let (cost, output) =
        Program::from_serial(&bytes)?.run(INFINITE_COST, flags, &Program::default())?;
    Ok((cost, hex::encode(output.serialized()?.to_bytes())))
}

#[test]
fn raw_operator_arguments_end_at_a_terminal_atom() {
    for (program, cost, output) in [
        (
            "ffff0b80ff01ff0203",
            769,
            "a0a12871fee210fb8619291eaea194581cbd2531e4b23759d225f6806923f63222",
        ),
        ("ffff1080ff01ff0203", 845, "03"),
        ("ffff1180ff0aff0203", 845, "08"),
        ("ffff1280ff02ff0304", 1089, "06"),
        ("ffff0e80ff01ff0203", 528, "820102"),
        ("ffff1880ff0301", 467, "03"),
        ("ffff2180ff8001", 590, "80"),
        ("ffff2280ff0107", 590, "01"),
        #[cfg(feature = "bls")]
        (
            "ffff1d8007",
            101664,
            "b0c00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        ),
    ] {
        assert_eq!(
            run_hex(program, 0).unwrap(),
            (cost, output.to_owned()),
            "{program}"
        );
    }
}

#[test]
fn division_limit_uses_the_encoded_dividend_length() {
    use crate::clvm::utils::{DISABLE_OP, NEW_COST_MODEL, NO_NEG_DIV};
    for (op, quotient, cost, cost_per_byte) in [("13", "01", 9235, 4), ("14", "ff0180", 13461, 6)] {
        // Pad the value seven so that the boundary cases do the same arithmetic.
        for (length, prefix) in [(2048, "c800"), (2049, "c801")] {
            let program = format!(
                "ff{op}ffff01{prefix}{}07ffff010780",
                "00".repeat(length - 1)
            );
            let expected = (
                cost + (length as u64 - 2048) * cost_per_byte,
                quotient.to_owned(),
            );
            assert_eq!(run_hex(&program, 0).unwrap(), expected);
            assert_eq!(
                run_hex(&program, DISABLE_OP | NEW_COST_MODEL).unwrap().1,
                quotient
            );
            for flags in [DISABLE_OP, DISABLE_OP | NO_NEG_DIV] {
                if length > 2048 {
                    assert!(
                        matches!(run_hex(&program, flags), Err(ClvmError::Unsupported(message)) if message.contains("operand too large"))
                    );
                } else {
                    assert_eq!(run_hex(&program, flags).unwrap(), expected);
                }
            }
        }
    }
}

#[test]
fn operand_cost_is_checked_before_returning_an_operator_result() {
    let mut arena = Arena::new();
    let args = arena
        .import(&SExp::from(vec![SExp::from(2), SExp::from(3)]))
        .unwrap();
    let dialect = ChiaDialect::new(0);
    // SHA-256 includes its 32-byte digest allocation in the reported cost.
    for (op, budget, reported) in [
        (11, 359, 679),
        (16, 745, 745),
        (17, 745, 745),
        (18, 989, 989),
        (19, 996, 996),
        (20, 1128, 1128),
        (24, 634, 634),
    ] {
        let opcode = arena.new_atom(&[op]).unwrap();
        let error = dialect
            .op(&arena, opcode, args, budget - 1)
            .err()
            .expect("insufficient budget");
        if op == 24 {
            assert!(
                matches!(error, ClvmError::IoError(e) if e.kind() == ErrorKind::InvalidData && e.to_string() == "cost 634 exceeded 633")
            );
        } else {
            assert!(
                matches!(error, ClvmError::CostExceeded(cost, max) if (cost, max) == (budget, budget - 1)),
                "operator {op}: {error:?}"
            );
        }
        assert_eq!(
            dialect.op(&arena, opcode, args, budget).unwrap().0,
            reported,
            "operator {op}"
        );
    }
}

#[test]
fn sha_and_multiply_validate_the_first_argument_before_the_base_budget() {
    let mut arena = Arena::new();
    let pair = arena.import(&SExp::from((1u8, 2u8))).unwrap();
    let pair_args = arena
        .new_pair(pair, crate::clvm::arena::NodePtr::NIL)
        .unwrap();
    let valid_args = arena.import(&SExp::from(vec![SExp::from(1)])).unwrap();
    let dialect = ChiaDialect::new(0);
    for (op, budget) in [(11, 220), (18, 91)] {
        let opcode = arena.new_atom(&[op]).unwrap();
        let result = dialect.op(&arena, opcode, pair_args, budget);
        if op == 11 {
            assert!(
                matches!(result, Err(ClvmError::IoError(e)) if e.kind() == ErrorKind::InvalidInput)
            );
        } else {
            assert!(matches!(result, Err(ClvmError::ExpectedAtomGotPair(_))));
        }
        assert!(
            matches!(dialect.op(&arena, opcode, valid_args, budget), Err(ClvmError::IoError(e)) if e.kind() == ErrorKind::InvalidData)
        );
    }
}

#[test]
fn division_budget_precedes_zero_divisor_error() {
    let mut arena = Arena::new();
    let args = arena
        .import(&SExp::from(vec![SExp::from(2), SExp::default()]))
        .unwrap();
    let dialect = ChiaDialect::new(0);
    for (op, budget) in [(19, 992), (20, 1122)] {
        let opcode = arena.new_atom(&[op]).unwrap();
        assert!(
            matches!(dialect.op(&arena, opcode, args, budget - 1), Err(ClvmError::CostExceeded(cost, max)) if (cost, max) == (budget, budget - 1))
        );
        assert!(
            matches!(dialect.op(&arena, opcode, args, budget), Err(ClvmError::Unsupported(e)) if e.contains("div with 0"))
        );
    }
}

#[test]
fn coinid_requires_a_canonical_unsigned_amount() {
    let prefix = format!(
        "ff30ffff01a0{}ffff01a0{}ff",
        "11".repeat(32),
        "22".repeat(32)
    );
    for flags in [0, crate::clvm::utils::CANONICAL_INTS] {
        for amount in ["ff0100", "ff01820001"] {
            assert!(
                matches!(run_hex(&format!("{prefix}{amount}80"), flags), Err(ClvmError::InvalidInput(message)) if message.contains("leading zeroes"))
            );
        }
        for (amount, cost, digest) in [
            (
                "80",
                885,
                "a05189c77d29fe5d546a045ec46986852785fea5c13ac7da9c115ff5fb6edf817c",
            ),
            (
                "ff0101",
                861,
                "a04a9fde315fe45879b6d5e2ab6ae6582c9909b96c1197602efc6679eb17157d99",
            ),
            (
                "ff01820080",
                861,
                "a0d254c74c04ffcffe39ebc936fddba7a203723dcc083ef3004fc3f70477d6a7d4",
            ),
            (
                "ff018900ffffffffffffffff",
                861,
                "a03ef8011d9bbe0a3e37b7485c6e316a9cd3aac32f213beac9b766aa71b6cb6c0d",
            ),
        ] {
            assert_eq!(
                run_hex(&format!("{prefix}{amount}80"), flags).unwrap(),
                (cost, digest.to_owned())
            );
        }
    }
}

#[test]
fn arithmetic_add_sub_mul() {
    assert_eq!(
        int(&run_op(16, &[SExp::from(5), SExp::from(7)]).unwrap()),
        BigInt::from(12)
    );
    assert_eq!(
        int(&run_op(17, &[SExp::from(10), SExp::from(3)]).unwrap()),
        BigInt::from(7)
    );
    assert_eq!(
        int(&run_op(18, &[SExp::from(6), SExp::from(7)]).unwrap()),
        BigInt::from(42)
    );
}

#[test]
fn div_floors_and_divmod_returns_pair() {
    // (/ 13 4) -> 3
    assert_eq!(
        int(&run_op(19, &[SExp::from(13), SExp::from(4)]).unwrap()),
        BigInt::from(3)
    );
    // (divmod 13 4) -> (3 . 1)
    let dm = run_op(20, &[SExp::from(13), SExp::from(4)]).unwrap();
    assert_eq!(int(dm.first().unwrap()), BigInt::from(3));
    assert_eq!(int(dm.rest().unwrap()), BigInt::from(1));
}

// Signed two's-complement atom decode.
#[test]
fn div_negative_divisor_floors_to_minus_two() {
    // (/ 10 -5) -> -2. An unsigned decode would read -5 (0xfb) as 251 -> 10/251 == 0.
    assert_eq!(
        int(&run_op(19, &[SExp::from(10), SExp::from(-5)]).unwrap()),
        BigInt::from(-2)
    );
}

// Signed two's-complement atom decode.
#[test]
fn add_with_negative_operand_is_signed() {
    // (+ -1 1) -> 0. An unsigned decode would read -1 (0xff) as 255 -> 256.
    assert_eq!(
        int(&run_op(16, &[SExp::from(-1), SExp::from(1)]).unwrap()),
        BigInt::from(0)
    );
}

// Signed-boundary coverage. Every case decodes a high-bit atom through the
// arithmetic path; big-endian signed two's-complement decode, minimal signed encode.
#[test]
fn signed_boundary_decode_and_roundtrip() {
    // 0x80 == -128, 0x0080 == +128 ⇒ sum 0 (empty atom).
    let s = run_op(16, &[SExp::from(-128), SExp::from(128)]).unwrap();
    assert_eq!(int(&s), BigInt::from(0));
    assert!(s.nullp());
    // 0xff00 == -256, 0x0100 == +256 ⇒ sum 0 (multi-byte negative decode).
    assert_eq!(
        int(&run_op(16, &[SExp::from(-256), SExp::from(256)]).unwrap()),
        BigInt::from(0)
    );
    // (- 0 1) == -1, whose minimal signed encoding is the atom 0xff.
    let neg_one = run_op(17, &[SExp::from(0), SExp::from(1)]).unwrap();
    assert_eq!(int(&neg_one), BigInt::from(-1));
    assert_eq!(bytes(&neg_one), vec![0xff]);
    // (+ -1 0) round-trips -1 back to atom 0xff.
    assert_eq!(
        bytes(&run_op(16, &[SExp::from(-1), SExp::from(0)]).unwrap()),
        vec![0xff]
    );
    // 0 encodes as the empty atom.
    assert!(run_op(17, &[SExp::from(5), SExp::from(5)]).unwrap().nullp());
    // (* -1 -1) == 1: two high-bit atoms multiply to a positive.
    assert_eq!(
        int(&run_op(18, &[SExp::from(-1), SExp::from(-1)]).unwrap()),
        BigInt::from(1)
    );
}

#[test]
fn div_negative_dividend_floors_toward_neg_infinity() {
    // (/ -7 2) == -4 (floors toward -inf), atom 0xfc.
    let q = run_op(19, &[SExp::from(-7), SExp::from(2)]).unwrap();
    assert_eq!(int(&q), BigInt::from(-4));
    assert_eq!(bytes(&q), vec![0xfc]);
}

#[test]
fn greater_than_with_negative_operand_is_signed() {
    // (> -1 1) -> () : -1 (0xff) must decode as negative, not 255.
    assert!(
        run_op(21, &[SExp::from(-1), SExp::from(1)])
            .unwrap()
            .nullp()
    );
    // (> 1 -1) -> 1.
    assert_eq!(
        int(&run_op(21, &[SExp::from(1), SExp::from(-1)]).unwrap()),
        BigInt::from(1)
    );
}

#[test]
fn div_by_zero_errors() {
    let err = run_op(19, &[SExp::from(5), SExp::from(0)]).unwrap_err();
    assert!(matches!(err, ClvmError::Unsupported(_)), "got {err:?}");
}

#[test]
fn greater_than_numeric_and_bytewise() {
    // (> 5 3) -> 1 ; (> 3 5) -> ()
    assert_eq!(
        int(&run_op(21, &[SExp::from(5), SExp::from(3)]).unwrap()),
        BigInt::from(1)
    );
    assert!(run_op(21, &[SExp::from(3), SExp::from(5)]).unwrap().nullp());
    // (>s 0x02 0x01) -> 1
    assert_eq!(
        int(&run_op(10, &[SExp::from(2), SExp::from(1)]).unwrap()),
        BigInt::from(1)
    );
}

#[test]
fn sha256_of_abc_matches_known_vector() {
    let out = run_op(11, &[SExp::from("abc")]).unwrap();
    assert_eq!(
        hex::encode(bytes(&out)),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn strlen_substr_concat() {
    assert_eq!(
        int(&run_op(13, &[SExp::from("hello")]).unwrap()),
        BigInt::from(5)
    );
    // (substr "hello" 1 3) -> "el"
    let sub = run_op(12, &[SExp::from("hello"), SExp::from(1), SExp::from(3)]).unwrap();
    assert_eq!(bytes(&sub), b"el");
    // (concat "foo" "bar") -> "foobar"
    let cat = run_op(14, &[SExp::from("foo"), SExp::from("bar")]).unwrap();
    assert_eq!(bytes(&cat), b"foobar");
}

#[test]
fn shifts_ash_and_lsh() {
    // (ash 1 4) -> 16
    assert_eq!(
        int(&run_op(22, &[SExp::from(1), SExp::from(4)]).unwrap()),
        BigInt::from(16)
    );
    // (lsh 1 4) -> 16
    assert_eq!(
        int(&run_op(23, &[SExp::from(1), SExp::from(4)]).unwrap()),
        BigInt::from(16)
    );
}

#[test]
fn bitwise_and_or_xor_not() {
    assert_eq!(
        int(&run_op(24, &[SExp::from(15), SExp::from(51)]).unwrap()),
        BigInt::from(3)
    );
    assert_eq!(
        int(&run_op(25, &[SExp::from(15), SExp::from(48)]).unwrap()),
        BigInt::from(63)
    );
    assert_eq!(
        int(&run_op(26, &[SExp::from(15), SExp::from(51)]).unwrap()),
        BigInt::from(60)
    );
    // (lognot 0) -> -1
    assert_eq!(
        int(&run_op(27, &[SExp::from(0)]).unwrap()),
        BigInt::from(-1)
    );
}

#[test]
fn boolean_not_any_all() {
    assert_eq!(
        int(&run_op(32, &[SExp::default()]).unwrap()),
        BigInt::from(1)
    );
    assert!(run_op(32, &[SExp::from(5)]).unwrap().nullp());
    assert_eq!(
        int(&run_op(33, &[SExp::default(), SExp::from(1)]).unwrap()),
        BigInt::from(1)
    );
    assert!(
        run_op(33, &[SExp::default(), SExp::default()])
            .unwrap()
            .nullp()
    );
    assert_eq!(
        int(&run_op(34, &[SExp::from(1), SExp::from(2)]).unwrap()),
        BigInt::from(1)
    );
    assert!(
        run_op(34, &[SExp::from(1), SExp::default()])
            .unwrap()
            .nullp()
    );
}
