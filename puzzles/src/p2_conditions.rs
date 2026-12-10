use dg_parser_macro::parse_program_hex;
use dg_xch_core::clvm::program::Program;
use dg_xch_core::clvm::sexp::SExp;
use std::io::Error;

parse_program_hex!(P2_CONDITIONS, "ff04ffff0101ff0280");

#[test]
pub fn test_hashes() {
    assert_eq!(
        dg_xch_core::blockchain::sized_bytes::Bytes32::const_hex(
            "1c77d7d5efde60a7a1d2d27db6d746bc8e568aea1ef8586ca967a0d60b83cc36"
        ),
        P2_CONDITIONS_TREE_HASH
    );
}

pub fn puzzle_for_conditions<T: Into<SExp<'static>>>(
    conditions: T,
) -> Result<Program<'static>, Error> {
    // The module is `(c (q . 1) 2)`: with `(conditions)` as its environment,
    // it returns the quoted conditions without inspecting them.
    Ok(Program::new(SExp::from(1u8).cons(conditions.into())))
}

pub fn solution_for_conditions<T: Into<SExp<'static>>>(
    conditions: T,
) -> Result<Program<'static>, Error> {
    Ok(Program::to([puzzle_for_conditions(conditions)?.sexp(), &0.into()]).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_core::clvm::utils::INFINITE_COST;

    #[test]
    fn direct_quote_matches_module_for_atoms_lists_and_pairs() {
        let mut inputs = vec![
            SExp::from(0u8),
            SExp::from(1u8),
            SExp::from(vec![0x80, 0xff, 0x00]),
            SExp::from(7u8).cons(SExp::from(9u8)),
        ];
        for count in [1, 8, 128] {
            inputs.push(SExp::from(
                (0..count)
                    .map(|amount| {
                        SExp::from(vec![
                            SExp::from(51u8),
                            SExp::from(vec![42u8; 32]),
                            SExp::from(amount as u64),
                            SExp::from(vec![SExp::from(vec![0, 0x80, 0xff])]),
                        ])
                    })
                    .collect::<Vec<_>>(),
            ));
        }
        for conditions in inputs {
            let (_, expected) = P2_CONDITIONS_PROGRAM
                .run(INFINITE_COST, 0, &Program::to(vec![conditions.clone()]))
                .unwrap();
            let actual = puzzle_for_conditions(conditions.clone()).unwrap();
            assert_eq!(actual.serialized().unwrap(), expected.serialized().unwrap());
            assert_eq!(actual.tree_hash(), expected.tree_hash());
            let (_, emitted) = actual.run(INFINITE_COST, 0, &Program::to(0u8)).unwrap();
            assert_eq!(emitted.sexp(), &conditions);
        }
    }
}
