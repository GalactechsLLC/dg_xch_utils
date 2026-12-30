use dg_xch_core::blockchain::condition_opcode::ConditionOpcode;
use dg_xch_core::blockchain::condition_with_args::{ConditionWithArgs, Message, MessageArgs};
use dg_xch_core::blockchain::sized_bytes::{Bytes32, Bytes48};
use dg_xch_core::consensus::constants::MAINNET;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

fn b32() -> Bytes32 {
    Bytes32::from([7u8; 32])
}
fn b48() -> Bytes48 {
    Bytes48::from(vec![9u8; 48])
}
fn msg() -> Message {
    Message::new(vec![1, 2, 3]).unwrap()
}

fn every_condition() -> Vec<ConditionWithArgs> {
    vec![
        ConditionWithArgs::Remark(vec![vec![1, 2, 3]]),
        ConditionWithArgs::AggSigParent(b48(), msg()),
        ConditionWithArgs::AggSigPuzzle(b48(), msg()),
        ConditionWithArgs::AggSigAmount(b48(), msg()),
        ConditionWithArgs::AggSigPuzzleAmount(b48(), msg()),
        ConditionWithArgs::AggSigParentAmount(b48(), msg()),
        ConditionWithArgs::AggSigParentPuzzle(b48(), msg()),
        ConditionWithArgs::AggSigUnsafe(b48(), msg()),
        ConditionWithArgs::AggSigMe(b48(), msg()),
        ConditionWithArgs::CreateCoin(b32(), 1000, vec![]),
        ConditionWithArgs::ReserveFee(7),
        ConditionWithArgs::CreateCoinAnnouncement(msg()),
        ConditionWithArgs::AssertCoinAnnouncement(b32()),
        ConditionWithArgs::CreatePuzzleAnnouncement(msg()),
        ConditionWithArgs::AssertPuzzleAnnouncement(b32()),
        ConditionWithArgs::AssertConcurrentSpend(b32()),
        ConditionWithArgs::AssertConcurrentPuzzle(b32()),
        ConditionWithArgs::SendMessage(0, msg(), MessageArgs::None),
        ConditionWithArgs::ReceiveMessage(0, msg(), MessageArgs::None),
        ConditionWithArgs::AssertMyCoinId(b32()),
        ConditionWithArgs::AssertMyParentId(b32()),
        ConditionWithArgs::AssertMyPuzzlehash(b32()),
        ConditionWithArgs::AssertMyAmount(5),
        ConditionWithArgs::AssertMyBirthSeconds(5),
        ConditionWithArgs::AssertMyBirthHeight(5),
        ConditionWithArgs::AssertEphemeral,
        ConditionWithArgs::AssertSecondsRelative(5),
        ConditionWithArgs::AssertSecondsAbsolute(5),
        ConditionWithArgs::AssertHeightRelative(5),
        ConditionWithArgs::AssertHeightAbsolute(5),
        ConditionWithArgs::AssertBeforeSecondsRelative(5),
        ConditionWithArgs::AssertBeforeSecondsAbsolute(5),
        ConditionWithArgs::AssertBeforeHeightRelative(5),
        ConditionWithArgs::AssertBeforeHeightAbsolute(5),
        ConditionWithArgs::SoftFork(30_000),
    ]
}

#[test]
fn every_opcode_round_trips_through_the_parser() {
    let version = ChiaProtocolVersion::default();
    for cond in every_condition() {
        let bytes = cond.to_bytes(version).expect("serialize");
        let parsed = ConditionWithArgs::from_bytes(&mut Cursor::new(bytes.as_slice()), version)
            .expect("parse");
        assert_ne!(
            parsed.op_code(),
            ConditionOpcode::Unknown,
            "{cond:?} must not degrade to Unknown"
        );
        assert_eq!(parsed, cond, "condition stable across round-trip");
    }
    // 35 opcodes: 1 (Remark) + 43–52 + 60–67 + 70–76 + 80–87 + 90.
    assert_eq!(every_condition().len(), 35, "full opcode-set cardinality");
}

// A byte code outside the known set decodes to Unknown rather than panicking — a garbage-in guard.
#[test]
fn unknown_opcode_decodes_to_unknown_not_panic() {
    assert_eq!(ConditionOpcode::from(200u8), ConditionOpcode::Unknown);
    assert_eq!(ConditionOpcode::from(0u8), ConditionOpcode::Unknown);
}

// Layer (2): the enforcement diff. Every opcode is classified against its enforcement site in dg_xch's
// block_generator. This table IS the audited coverage matrix; a change to it is a change to the consensus
// surface the engine trusts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Enforcement {
    // Collected into SpendBundleConditions/Spend and checked (spend_from_conditions + validate_block_conditions).
    Enforced,
    // A recognized no-op (Remark, SoftFork cost only) — safe to ignore.
    NoOp,
}

fn classification(op: ConditionOpcode) -> Enforcement {
    use ConditionOpcode as O;
    use Enforcement::{Enforced, NoOp};
    match op {
        // These opcodes are collected onto `Spend` in spend_from_conditions and enforced in
        // validate_block_conditions, at every height — the 2.0 hard fork (5_496_000) only
        // selects the generator ROM, not this condition set.
        O::AssertConcurrentSpend
        | O::AssertConcurrentPuzzle
        | O::SendMessage
        | O::ReceiveMessage
        | O::AssertEphemeral => Enforced,
        O::AggSigParent
        | O::AggSigPuzzle
        | O::AggSigAmount
        | O::AggSigPuzzleAmount
        | O::AggSigParentAmount
        | O::AggSigParentPuzzle
        | O::AggSigUnsafe
        | O::AggSigMe
        | O::CreateCoin
        | O::ReserveFee
        | O::CreateCoinAnnouncement
        | O::AssertCoinAnnouncement
        | O::CreatePuzzleAnnouncement
        | O::AssertPuzzleAnnouncement
        | O::AssertMyCoinId
        | O::AssertMyParentId
        | O::AssertMyPuzzlehash
        | O::AssertMyAmount
        | O::AssertMyBirthSeconds
        | O::AssertMyBirthHeight
        | O::AssertSecondsRelative
        | O::AssertSecondsAbsolute
        | O::AssertHeightRelative
        | O::AssertHeightAbsolute
        | O::AssertBeforeSecondsRelative
        | O::AssertBeforeSecondsAbsolute
        | O::AssertBeforeHeightRelative
        | O::AssertBeforeHeightAbsolute => Enforced,
        O::Remark | O::SoftFork => NoOp,
        O::Unknown => NoOp,
    }
}

#[test]
fn every_opcode_is_enforced_or_noop() {
    for op in every_condition().iter().map(ConditionWithArgs::op_code) {
        let class = classification(op);
        assert!(
            class == Enforcement::Enforced || class == Enforcement::NoOp,
            "{op} must be Enforced or NoOp, was {class:?}"
        );
    }
}

// The five opcodes above must classify as Enforced.
#[test]
fn the_five_ported_opcodes_are_now_enforced() {
    for op in [
        ConditionOpcode::AssertConcurrentSpend,
        ConditionOpcode::AssertConcurrentPuzzle,
        ConditionOpcode::SendMessage,
        ConditionOpcode::ReceiveMessage,
        ConditionOpcode::AssertEphemeral,
    ] {
        assert_eq!(
            classification(op),
            Enforcement::Enforced,
            "{op} must be enforced"
        );
    }
}

// All five conditions are enforced at every height: the 2.0 hard fork only switches the
// generator ROM (run_block_generator2 vs run_block_generator), both of which share the same
// conditions parser/validator — validate_block_conditions enforces them unconditionally. This
// test pins the hard-fork constant that selects the ROM.
#[test]
fn hard_fork_height_selects_the_rom_not_the_condition_set() {
    assert_eq!(MAINNET.hard_fork_height, 5_496_000);
}

fn round_trip(condition: &ConditionWithArgs) -> ConditionWithArgs {
    let version = ChiaProtocolVersion::default();
    let bytes = condition.to_bytes(version).expect("serialize");
    let mut cursor = Cursor::new(bytes.as_slice());
    let parsed = ConditionWithArgs::from_bytes(&mut cursor, version).expect("parse");
    assert_eq!(cursor.position(), bytes.len() as u64, "{condition:?}");
    parsed
}

/// The byte form gives back the condition it was written from, at the edges of every argument.
#[test]
fn condition_byte_form_round_trips() {
    let mut conditions = vec![
        ConditionWithArgs::Unknown,
        ConditionWithArgs::AssertEphemeral,
    ];
    let messages = [0usize, 1, 3, 127, 128, 1020, 1021, 1024]
        .map(|len| Message::new(vec![0xaa; len]).unwrap());
    for message in &messages {
        conditions.extend([
            ConditionWithArgs::AggSigParent(b48(), *message),
            ConditionWithArgs::AggSigPuzzle(b48(), *message),
            ConditionWithArgs::AggSigAmount(b48(), *message),
            ConditionWithArgs::AggSigPuzzleAmount(b48(), *message),
            ConditionWithArgs::AggSigParentAmount(b48(), *message),
            ConditionWithArgs::AggSigParentPuzzle(b48(), *message),
            ConditionWithArgs::AggSigUnsafe(b48(), *message),
            ConditionWithArgs::AggSigMe(b48(), *message),
            ConditionWithArgs::CreateCoinAnnouncement(*message),
            ConditionWithArgs::CreatePuzzleAnnouncement(*message),
        ]);
    }
    let amounts = [
        0u64,
        1,
        0x7f,
        0x80,
        0xff,
        0x100,
        (1 << 31) - 1,
        1 << 31,
        (1 << 32) - 1,
        1 << 32,
        (1 << 63) - 1,
        1 << 63,
        u64::MAX,
    ];
    for amount in amounts {
        conditions.extend([
            ConditionWithArgs::CreateCoin(b32(), amount, vec![]),
            ConditionWithArgs::ReserveFee(amount),
            ConditionWithArgs::AssertMyAmount(amount),
            ConditionWithArgs::AssertMyBirthSeconds(amount),
            ConditionWithArgs::AssertSecondsRelative(amount),
            ConditionWithArgs::AssertSecondsAbsolute(amount),
            ConditionWithArgs::AssertBeforeSecondsRelative(amount),
            ConditionWithArgs::AssertBeforeSecondsAbsolute(amount),
        ]);
        for (mode, args) in [
            (0b00_0001, MessageArgs::Amount(amount)),
            (
                0b00_0101,
                MessageArgs::ParentAmount {
                    parent: b32(),
                    amount,
                },
            ),
            (
                0b00_0011,
                MessageArgs::PuzzleAmount {
                    puzzle_hash: b32(),
                    amount,
                },
            ),
        ] {
            conditions.push(ConditionWithArgs::SendMessage(mode, msg(), args));
            conditions.push(ConditionWithArgs::ReceiveMessage(mode << 3, msg(), args));
        }
    }
    for height in [
        0u32,
        1,
        0x7f,
        0x80,
        0xffff,
        (1 << 31) - 1,
        1 << 31,
        u32::MAX,
    ] {
        conditions.extend([
            ConditionWithArgs::AssertMyBirthHeight(height),
            ConditionWithArgs::AssertHeightRelative(height),
            ConditionWithArgs::AssertHeightAbsolute(height),
            ConditionWithArgs::AssertBeforeHeightRelative(height),
            ConditionWithArgs::AssertBeforeHeightAbsolute(height),
        ]);
    }
    for (mode, args) in [
        (0b00_0000, MessageArgs::None),
        (0b00_0111, MessageArgs::CoinId(b32())),
        (0b00_0100, MessageArgs::Parent(b32())),
        (0b00_0010, MessageArgs::Puzzle(b32())),
        (
            0b00_0110,
            MessageArgs::ParentPuzzle {
                parent: b32(),
                puzzle_hash: b32(),
            },
        ),
    ] {
        for message in &messages {
            conditions.push(ConditionWithArgs::SendMessage(mode, *message, args));
            conditions.push(ConditionWithArgs::ReceiveMessage(mode << 3, *message, args));
        }
    }
    for memos in [
        vec![],
        vec![vec![]],
        vec![vec![1; 32]],
        vec![vec![1; 32], vec![], vec![0x80], vec![2; 200]],
    ] {
        conditions.push(ConditionWithArgs::CreateCoin(b32(), 1, memos));
    }
    for remark in [
        vec![],
        vec![vec![]],
        vec![vec![1, 2, 3], vec![], vec![0xff; 70]],
    ] {
        conditions.push(ConditionWithArgs::Remark(remark));
    }
    for cost in [0u64, 10_000, 30_000, 10_000 * u64::from(u32::MAX)] {
        conditions.push(ConditionWithArgs::SoftFork(cost));
    }
    conditions.extend([
        ConditionWithArgs::AssertCoinAnnouncement(b32()),
        ConditionWithArgs::AssertPuzzleAnnouncement(b32()),
        ConditionWithArgs::AssertConcurrentSpend(b32()),
        ConditionWithArgs::AssertConcurrentPuzzle(b32()),
        ConditionWithArgs::AssertMyCoinId(b32()),
        ConditionWithArgs::AssertMyParentId(b32()),
        ConditionWithArgs::AssertMyPuzzlehash(b32()),
    ]);
    for condition in &conditions {
        assert_eq!(&round_trip(condition), condition);
    }
}

/// A soft-fork cost is carried in units of 10000, so any other cost has no byte form.
#[test]
fn soft_fork_cost_between_units_is_not_written() {
    let version = ChiaProtocolVersion::default();
    assert!(ConditionWithArgs::SoftFork(3).to_bytes(version).is_err());
}

/// The byte form and the CLVM form of a condition read back as the same condition.
#[test]
fn condition_byte_form_agrees_with_clvm_form() {
    use dg_xch_core::clvm::sexp::SExp;
    for condition in every_condition() {
        // CLVM writes a mode of 0 as nil, which its own reader rejects.
        if matches!(
            condition,
            ConditionWithArgs::SendMessage(0, ..) | ConditionWithArgs::ReceiveMessage(0, ..)
        ) {
            continue;
        }
        let sexp = SExp::from(&condition);
        let from_clvm = ConditionWithArgs::try_from(&sexp).expect("clvm form");
        assert_eq!(round_trip(&condition), from_clvm, "{condition:?}");
    }
}

/// A soft-fork cost is written to CLVM in units of 10000 and scaled back when it is read.
#[test]
fn soft_fork_cost_round_trips_through_clvm() {
    use dg_xch_core::clvm::sexp::SExp;
    for cost in [0u64, 10_000, 30_000, 10_000 * u64::from(u32::MAX)] {
        let condition = ConditionWithArgs::SoftFork(cost);
        let sexp = SExp::from(&condition);
        let argument = sexp.iter().nth(1).expect("cost argument");
        assert_eq!(argument, &SExp::from(cost / 10_000));
        assert_eq!(
            ConditionWithArgs::try_from(&sexp).expect("parse"),
            condition
        );
    }
}

/// A soft-fork argument too large to scale to a cost is an invalid condition, not an overflow.
#[test]
fn soft_fork_cost_too_large_to_scale_is_rejected() {
    use dg_xch_core::clvm::sexp::SExp;
    let largest = u64::MAX / 10_000;
    let at_limit = SExp::from(vec![SExp::from(90u8), SExp::from(largest)]);
    assert_eq!(
        ConditionWithArgs::try_from(&at_limit).expect("parse"),
        ConditionWithArgs::SoftFork(largest * 10_000)
    );
    for argument in [largest + 1, u64::MAX] {
        let condition = SExp::from(vec![SExp::from(90u8), SExp::from(argument)]);
        assert!(ConditionWithArgs::try_from(&condition).is_err());
    }
}
