use crate::blockchain::condition_with_args::{
    ConditionWithArgs, MAX_REMARK_PAIR_BYTES, conditions_without_remark_arguments,
};
use crate::blockchain::sized_bytes::Bytes32;
use crate::clvm::sexp::SExp;
use crate::clvm::sexp::{AtomBuf, PairBuf};

// Validation holds the whole condition list of a spend, so a REMARK in it must not hold a copy of
// its arguments. Every other condition is unchanged, and the order is kept.
#[test]
fn validation_drops_remark_arguments_and_keeps_the_other_conditions() {
    let create_coin = ConditionWithArgs::CreateCoin(Bytes32::from([9u8; 32]), 100, vec![]);
    let reserve_fee = ConditionWithArgs::ReserveFee(5);
    let remark = ConditionWithArgs::Remark(vec![vec![0xaa, 0xbb], vec![0xcc]]);
    let emitted = [
        remark.clone(),
        create_coin.clone(),
        remark.clone(),
        reserve_fee.clone(),
        remark.clone(),
    ];
    let output = SExp::from(emitted.iter().map(SExp::from).collect::<Vec<_>>());

    // the output does carry the arguments, and the plain decoder returns them
    assert_eq!(
        Vec::<ConditionWithArgs>::try_from(&output).unwrap(),
        emitted
    );

    let no_arguments = ConditionWithArgs::Remark(vec![]);
    assert_eq!(
        conditions_without_remark_arguments(&output).unwrap(),
        vec![
            no_arguments.clone(),
            create_coin,
            no_arguments.clone(),
            reserve_fee,
            no_arguments,
        ]
    );
}

// A pair whose two halves are the same node, thirty times over: thirty-one nodes in memory, a
// billion leaves when written out without back-references.
fn doubled(times: usize) -> &'static SExp<'static> {
    let mut node: &'static SExp<'static> = Box::leak(Box::new(SExp::Atom(AtomBuf::new(vec![7]))));
    for _ in 0..times {
        node = Box::leak(Box::new(SExp::Pair(PairBuf::Borrowed((node, node)))));
    }
    node
}

fn remark_with(argument: &'static SExp<'static>) -> SExp<'static> {
    let nil: &'static SExp<'static> = Box::leak(Box::new(SExp::Atom(AtomBuf::new(vec![]))));
    let opcode: &'static SExp<'static> = Box::leak(Box::new(SExp::Atom(AtomBuf::new(vec![1]))));
    let arguments: &'static SExp<'static> =
        Box::leak(Box::new(SExp::Pair(PairBuf::Borrowed((argument, nil)))));
    let condition: &'static SExp<'static> =
        Box::leak(Box::new(SExp::Pair(PairBuf::Borrowed((opcode, arguments)))));
    SExp::Pair(PairBuf::Borrowed((condition, nil)))
}

// Validation recognizes the REMARK by its opcode and never writes the argument out, however
// large it would be.
#[test]
fn validation_never_serializes_a_remark_argument() {
    let output = remark_with(doubled(30));
    assert_eq!(
        conditions_without_remark_arguments(&output).unwrap(),
        vec![ConditionWithArgs::Remark(vec![])]
    );
}

// The decoder that keeps the arguments stops at the limit instead of writing the tree out.
#[test]
fn a_remark_pair_argument_past_the_limit_is_refused_and_one_within_it_is_kept() {
    let error = Vec::<ConditionWithArgs>::try_from(&remark_with(doubled(30))).unwrap_err();
    assert!(
        format!("{error:?}").contains("REMARK pair argument"),
        "{error:?}"
    );

    // 2^10 one-byte leaves and 2^10 - 1 pair markers
    let kept = Vec::<ConditionWithArgs>::try_from(&remark_with(doubled(10))).unwrap();
    let [ConditionWithArgs::Remark(arguments)] = &kept[..] else {
        panic!("expected one REMARK, got {kept:?}");
    };
    assert_eq!(arguments.len(), 1);
    assert_eq!(arguments[0].len(), 2047);
    assert!(arguments[0].len() < MAX_REMARK_PAIR_BYTES);
}
