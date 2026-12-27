use super::conditions_without_remark_arguments;
use crate::blockchain::condition_with_args::ConditionWithArgs;
use crate::blockchain::sized_bytes::Bytes32;
use crate::clvm::sexp::SExp;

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
