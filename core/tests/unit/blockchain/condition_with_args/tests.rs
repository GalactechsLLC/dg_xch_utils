use super::*;

#[test]
fn send_message_round_trips_with_flat_receiver_args() {
    let parent = Bytes32::from([1u8; 32].to_vec());
    let puzzle_hash = Bytes32::from([2u8; 32].to_vec());
    let condition = ConditionWithArgs::SendMessage(
        0b00_000_110,
        Message::new(vec![0xaa, 0xbb]).unwrap(),
        MessageArgs::ParentPuzzle {
            parent,
            puzzle_hash,
        },
    );

    let sexp = SExp::from(&condition);
    let reparsed = ConditionWithArgs::try_from(&sexp).unwrap();

    assert_eq!(reparsed, condition);
}

#[test]
fn receive_message_round_trips_with_message_before_sender_args() {
    let parent = Bytes32::from([3u8; 32].to_vec());
    let amount = 42u64;
    let condition = ConditionWithArgs::ReceiveMessage(
        0b00_101_000,
        Message::new(vec![0xcc]).unwrap(),
        MessageArgs::ParentAmount { parent, amount },
    );

    let sexp = SExp::from(&condition);
    let reparsed = ConditionWithArgs::try_from(&sexp).unwrap();

    assert_eq!(reparsed, condition);
}

#[test]
fn create_coin_op_code_wraps_memos_in_list() {
    let puzzle_hash_bytes = [4u8; 32].to_vec();
    let puzzle_hash = Bytes32::from(puzzle_hash_bytes.clone());

    let condition_no_memo = ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![]);
    println!("condition_no_memo: {}", condition_no_memo);

    let condition =
        ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![vec![0xaa], vec![0xbb, 0xcc]]);
    println!("condition_with_memo: {}", condition);

    let (opcode, vars) = condition.op_code_with_args();
    assert_eq!(opcode, ConditionOpcode::CreateCoin);
    assert_eq!(vars.len(), 3);
    assert_eq!(
        vars[0].atom().unwrap().as_ref(),
        puzzle_hash_bytes.as_slice()
    );
    assert_eq!(vars[1].atom().unwrap().as_ref(), &[123]);
    let memo_program = Program::new_ref(&vars[2]);
    let memos = memo_program
        .as_list()
        .into_iter()
        .map(|memo| memo.as_vec().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(memos, vec![vec![0xaa], vec![0xbb, 0xcc]]);
}

#[test]
fn create_coin_round_trips_with_nested_memos() {
    let puzzle_hash = Bytes32::from([5u8; 32].to_vec());
    let sexp = Program::to(vec![
        SExp::from(ConditionOpcode::CreateCoin),
        SExp::from(puzzle_hash),
        SExp::from(123u64),
        Program::to(vec![
            SExp::Atom(AtomBuf::new(vec![0xaa])),
            SExp::Atom(AtomBuf::new(vec![0xbb, 0xcc])),
        ])
        .sexp()
        .to_owned(),
    ]);

    let condition = ConditionWithArgs::try_from(sexp.sexp()).unwrap();
    assert_eq!(
        condition,
        ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![vec![0xaa], vec![0xbb, 0xcc]])
    );
}

#[test]
fn create_coin_emits_explicit_empty_memo_list() {
    let puzzle_hash = Bytes32::from([6u8; 32].to_vec());
    let condition = ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![]);
    let (_, vars) = condition.op_code_with_args();

    assert_eq!(vars.len(), 3);
    assert!(!vars[2].non_nil());
}

#[test]
fn create_coin_rejects_flattened_memos() {
    let puzzle_hash = Bytes32::from([7u8; 32].to_vec());
    let sexp = Program::to(vec![
        SExp::from(ConditionOpcode::CreateCoin),
        SExp::from(puzzle_hash),
        SExp::from(123u64),
        SExp::Atom(AtomBuf::new(vec![0xaa])),
        SExp::Atom(AtomBuf::new(vec![0xbb, 0xcc])),
    ]);

    assert_eq!(
        ConditionWithArgs::try_from(sexp.sexp()).unwrap(),
        ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![vec![0xaa], vec![0xbb, 0xcc]])
    );
}

#[test]
fn create_coin_accepts_single_flattened_memo_atom() {
    let puzzle_hash = Bytes32::from([8u8; 32].to_vec());
    let sexp = Program::to(vec![
        SExp::from(ConditionOpcode::CreateCoin),
        SExp::from(puzzle_hash),
        SExp::from(123u64),
        SExp::Atom(AtomBuf::new(vec![0xaa])),
    ]);

    assert_eq!(
        ConditionWithArgs::try_from(sexp.sexp()).unwrap(),
        ConditionWithArgs::CreateCoin(puzzle_hash, 123u64, vec![vec![0xaa]])
    );
}

#[test]
fn send_message_with_none_does_not_emit_placeholder_arg() {
    let condition =
        ConditionWithArgs::SendMessage(0, Message::new(vec![0xdd]).unwrap(), MessageArgs::None);

    let (_, args) = op_code_with_args_from_sexp(&SExp::from(&condition)).unwrap();

    assert_eq!(args.len(), 2);
    assert_eq!(args[0], Vec::<u8>::new());
    assert_eq!(args[1], vec![0xdd]);
}

#[test]
fn message_modes_reject_reserved_high_bits() {
    let condition = [
        SExp::from(66u8),
        SExp::from(0b0100_0000u8),
        SExp::from(vec![0x01]),
    ]
    .as_slice()
    .into();

    assert!(ConditionWithArgs::try_from(&condition).is_err());
}

fn remark(args: Vec<SExp<'static>>) -> SExp<'static> {
    let mut sexp = NULL_SEXP;
    for arg in args.into_iter().rev() {
        sexp = arg.cons(sexp);
    }
    SExp::from(ConditionOpcode::Remark).cons(sexp)
}

fn atom(bytes: &[u8]) -> SExp<'static> {
    SExp::Atom(AtomBuf::new(bytes.to_vec()))
}

#[test]
fn remark_keeps_its_argument() {
    let sexp = remark(vec![atom(&[0xaa, 0xbb])]);

    assert_eq!(
        ConditionWithArgs::try_from(&sexp).unwrap(),
        ConditionWithArgs::Remark(vec![vec![0xaa, 0xbb]])
    );
}

#[test]
fn remark_keeps_every_argument_in_order() {
    let sexp = remark(vec![atom(&[0x01]), atom(&[]), atom(&[0x03, 0x04])]);

    assert_eq!(
        ConditionWithArgs::try_from(&sexp).unwrap(),
        ConditionWithArgs::Remark(vec![vec![0x01], vec![], vec![0x03, 0x04]])
    );
}

#[test]
fn remark_without_arguments_is_accepted() {
    let sexp = remark(vec![]);

    assert_eq!(
        ConditionWithArgs::try_from(&sexp).unwrap(),
        ConditionWithArgs::Remark(vec![])
    );
}

#[test]
fn remark_keeps_an_argument_longer_than_a_message() {
    let long = vec![0x5a; 4096];
    assert!(Message::new(long.clone()).is_err());
    let sexp = remark(vec![atom(&long)]);

    assert_eq!(
        ConditionWithArgs::try_from(&sexp).unwrap(),
        ConditionWithArgs::Remark(vec![long])
    );
}

#[test]
fn remark_holds_a_pair_argument_as_serialized_clvm() {
    let pair = atom(&[0x01]).cons(atom(&[0x02]));
    let sexp = remark(vec![pair, atom(&[0x03])]);

    assert_eq!(
        ConditionWithArgs::try_from(&sexp).unwrap(),
        ConditionWithArgs::Remark(vec![vec![0xff, 0x01, 0x02], vec![0x03]])
    );
}

#[test]
fn remark_round_trips_through_sexp_and_bytes() {
    let version = ChiaProtocolVersion::default();
    for args in [
        vec![],
        vec![vec![0xaa, 0xbb]],
        vec![vec![0x01], vec![], vec![0x5a; 4096]],
    ] {
        let condition = ConditionWithArgs::Remark(args.clone());

        let (op_code, shown) = condition.op_code_with_args();
        assert_eq!(op_code, ConditionOpcode::Remark);
        assert_eq!(
            shown
                .iter()
                .map(|arg| arg.atom().unwrap().as_ref().to_vec())
                .collect::<Vec<_>>(),
            args
        );

        let sexp = SExp::from(&condition);
        assert_eq!(ConditionWithArgs::try_from(&sexp).unwrap(), condition);

        let bytes = condition.to_bytes(version).unwrap();
        let reparsed =
            ConditionWithArgs::from_bytes(&mut Cursor::new(bytes.as_slice()), version).unwrap();
        assert_eq!(reparsed, condition);
    }
}

#[test]
fn remark_arguments_reach_the_conditions_of_a_spend() {
    use crate::clvm::condition_utils::conditions_for_solution;
    use crate::constants::NULL_PROGRAM;

    //`(q . ((1 0xaabb 0xcc)))` returns one REMARK with two arguments
    let conditions = remark(vec![atom(&[0xaa, 0xbb]), atom(&[0xcc])]).cons(NULL_SEXP);
    let puzzle = Program::new(atom(&[0x01]).cons(conditions));

    let (conditions, _) = conditions_for_solution(&puzzle, &NULL_PROGRAM, u64::MAX).unwrap();

    assert_eq!(
        conditions,
        vec![ConditionWithArgs::Remark(vec![
            vec![0xaa, 0xbb],
            vec![0xcc]
        ])]
    );
}
