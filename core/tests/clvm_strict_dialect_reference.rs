//! Programs in the strict Chialisp dialects, checked byte for byte against what Chialisp 0.7.0
//! compiles them to.

use dg_xch_core::clvm::compile::{COMPAT_CHIA, Compiler, OPT_REFERENCE};
use std::borrow::Cow;

fn compile(source: &str) -> Result<String, std::io::Error> {
    let compiler = Compiler::new(
        Cow::Borrowed(source.as_bytes()),
        COMPAT_CHIA,
        OPT_REFERENCE,
        &[],
    );
    let program = compiler.compile()?;
    Ok(hex::encode(program.serialized().unwrap().as_ref()))
}

fn assert_reference(source: &str, expected: &str) {
    assert_eq!(compile(source).unwrap(), expected, "{source}");
}

/// A `defmac` macro may call a function of the program while it expands.
#[test]
fn strict_macro_calls_function() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun assert_ (items) (if (r items) (qq (if (unquote (f items)) (unquote (assert_ (r items))) (x))) (f items))) (defmac assert items (assert_ items)) (defun g (A) (* A 2)) (assert (> X Y) (> Y 1) (g X)))",
        "ff02ffff01ff02ffff03ffff15ff05ff0b80ffff01ff02ffff03ffff15ff0bffff010180ffff01ff02ff02ffff04ff02ffff04ff05ff80808080ffff01ff088080ff0180ffff01ff088080ff0180ffff04ffff01ff12ff05ffff010280ff018080",
    );
}

/// `defconst` is evaluated while compiling and lives in the environment; an unused one does not.
#[test]
fn tabled_constants() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A K)) (defconst K 100) (defconst M (* 5 K)) (defconst UNUSED 7) (c (g X) M))",
        "ff02ffff01ff04ffff02ff04ffff04ff02ffff04ff05ff80808080ff0e80ffff04ffff01ffff12ff05ff0a80ff648201f4ff018080",
    );
}

/// What a constant's definition names stays in the program, though evaluating it leaves no reference.
#[test]
fn constant_definition_keeps_helpers() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun h (A) (* A 3)) (defconst K 100) (defconst M (h K)) (c (g X) M))",
        "ff02ffff01ff04ffff02ff08ffff04ff02ffff04ff05ff80808080ff0e80ffff04ffff01ffffff12ff05ffff010280ff12ff05ffff010380ff6482012cff018080",
    );
}

/// `defconstant` is pasted where it is used, unevaluated.
#[test]
fn inline_constant_over_tabled() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defconst K 100) (defconstant M (* 2 K)) (defconst S \"text\") (list (g X) M S))",
        "ff02ffff01ff04ffff02ff04ffff04ff02ffff04ff05ff80808080ffff04ffff01ff2aff02ff4b80ffff04ff0eff80808080ffff04ffff01ffff12ff05ffff010280ff648474657874ff018080",
    );
}

/// A constant defined twice keeps both places in the environment and the last value wins.
#[test]
fn redefined_constant() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A K)) (defconst K 100) (defconst K 200) (c (g X) K))",
        "ff02ffff01ff04ffff02ff04ffff04ff02ffff04ff05ff80808080ff0a80ffff04ffff01ffff12ff05ff0a80ff8200c88200c8ff018080",
    );
}

/// The operators of the later forks compile to their opcodes.
#[test]
fn newer_operators() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun g (A) (% A 7)) (list (g X) (modpow X Y 7) (% X Y) (g1_negate X) (keccak256 X Y)))",
        "ff02ffff01ff04ffff02ff02ffff04ff02ffff04ff05ff80808080ffff04ffff3cff05ff0bffff010780ffff04ffff3dff05ff0b80ffff04ffff33ff0580ffff04ffff3eff05ff0b80ff808080808080ffff04ffff01ff3dff05ffff010780ff018080",
    );
}

/// `/` is an inline function over `divmod`, which decides which `assign` helpers may be inlined.
#[test]
fn division_is_inline() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defconst P 1000) (defun pow (base exp) (if (= exp 0) P (assign squared (/ (* base base) P) recur (pow squared (/ exp 2)) (if (= (% exp 2) 1) (/ (* recur base) P) recur)))) (pow X Y))",
        "ff02ffff01ff02ff0cffff04ff02ffff04ff05ffff04ff0bff8080808080ffff04ffff01ffff8203e8ff02ffff03ffff09ff0bff8080ffff0108ffff01ff02ff0affff04ff02ffff04ff03ffff04ffff05ffff14ffff12ff05ff0580ff088080ff808080808080ff0180ffff02ff0effff04ff02ffff04ff03ffff04ffff02ff0cffff04ff02ffff04ff0bffff04ffff05ffff14ff15ffff01028080ff8080808080ff8080808080ff02ffff03ffff09ffff3dff29ffff010280ffff010180ffff01ff05ffff14ffff12ff0bff1180ff088080ffff010b80ff0180ff018080",
    );
}

/// `assign-inline` and `assign-lambda` bind like `assign`.
#[test]
fn assign_hints() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (if (> X Y) (assign-inline a (g X) (list a a Y)) (assign-lambda b (g Y) (list b b X))))",
        "ff02ffff01ff02ffff03ffff15ff05ff0b80ffff01ff04ffff02ff02ffff04ff02ffff04ff05ff80808080ffff04ffff02ff02ffff04ff02ffff04ff05ff80808080ffff04ff0bff80808080ffff01ff04ffff02ff02ffff04ff02ffff04ff0bff80808080ffff04ffff02ff02ffff04ff02ffff04ff0bff80808080ffff04ff05ff8080808080ff0180ffff04ffff01ff12ff05ffff010280ff018080",
    );
}

/// A name repeated inside one `assign` pattern refers to its first place.
#[test]
fn repeated_pattern_name() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (assign (_ _ b) X (c (g b) _)))",
        "ff02ffff01ff02ff06ffff04ff02ffff04ff03ffff04ff05ff8080808080ffff04ffff01ffff12ff05ffff010280ff04ffff02ff04ffff04ff02ffff04ff5bff80808080ff1380ff018080",
    );
}

/// A form that starts with nil is data.
#[test]
fn nil_headed_data() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (assign (p1 p2 p3) (if X X (() () ())) (list (g p1) p2 p3 (0 X X))))",
        "ff02ffff01ff02ff06ffff04ff02ffff04ff03ffff04ffff02ffff03ff05ffff0105ffff01ff01ff80ff80ff808080ff0180ff8080808080ffff04ffff01ffff12ff05ffff010280ff04ffff02ff04ffff04ff02ffff04ff13ff80808080ffff04ff2bffff04ff5bffff04ffff01ff80ff58ff5880ff8080808080ff018080",
    );
}

/// A call with constant arguments is run while compiling, outside `if` branches.
#[test]
fn constant_calls() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun fact (N) (if (= N 1) 1 (* N (fact (- N 1))))) (defun pair (A) (assign b (* A 3) d (+ b 1) (list b d))) (defun now () (sha256 1 2)) (list (g X) (g 3) (g (g 2)) (fact 5) (pair 2) (now) (g &rest (q 3)) (g ()) (if X (now) (g 4))))",
        "ff02ffff01ff04ffff02ff04ffff04ff02ffff04ff05ff80808080ffff04ffff0106ffff04ffff0108ffff04ffff0178ffff04ffff01ff06ff0780ffff04ffff01a0a12871fee210fb8619291eaea194581cbd2531e4b23759d225f6806923f63222ffff04ffff0106ffff04ffff02ff04ffff04ff02ffff04ff80ff80808080ffff04ffff02ffff03ff05ffff01ff02ff06ffff04ff02ff808080ffff01ff02ff04ffff04ff02ffff04ffff0104ff8080808080ff0180ff80808080808080808080ffff04ffff01ffff12ff05ffff010280ff01a0a12871fee210fb8619291eaea194581cbd2531e4b23759d225f6806923f63222ff018080",
    );
}

/// Functions only reached through calls that were run are dropped.
#[test]
fn constant_calls_leave_no_functions() {
    assert_reference(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun h (A) (g (+ A 1))) (c X (h 3)))",
        "ff04ff02ffff010880",
    );
}

/// `&rest` passes a list as the remaining arguments.
#[test]
fn rest_argument() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun-inline li x x) (defun g (A B . C) (c (* A B) C)) (c (li X Y &rest Y) (g X Y &rest X)))",
        "ff02ffff01ff04ffff04ff05ffff04ff0bff0b8080ffff02ff02ffff04ff02ffff04ff05ffff04ff0bff058080808080ffff04ffff01ff04ffff12ff05ff0b80ff0f80ff018080",
    );
}

/// Constants fold, and `(if (not c) a b)` flips, only where the optimizer looks.
#[test]
fn folding_reach() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun-inline pick (A) (if (not A) 1 (+ 1 2))) (list (g (+ 1 2)) (+ 1 2) (if (not X) (g 1) 2) (pick Y) (if (+ 1 0) X Y) (/ 7 2)))",
        "ff02ffff01ff04ffff0106ffff04ffff0103ffff04ffff02ffff03ff05ffff01ff0102ffff01ff02ff02ffff04ff02ffff04ffff0101ff8080808080ff0180ffff04ffff02ffff03ff0bffff01ff0103ffff01ff010180ff0180ffff04ffff02ffff03ffff10ffff0101ff8080ffff0105ffff010b80ff0180ffff04ffff05ffff14ffff0107ffff01028080ff80808080808080ffff04ffff01ff12ff05ffff010280ff018080",
    );
}

/// A call without arguments is constant, and is not shared as a common expression.
#[test]
fn zero_argument_sharing() {
    assert_reference(
        "(mod (X Y) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun now () (sha256 1 2)) (list (g (now)) (now) (if X (now) Y)))",
        "ff02ffff01ff04ffff01a1ff4250e3fdc421f70c32523d5d4328b0397a4a63c9646eb3a44bed00d247ec6444ffff04ffff01a0a12871fee210fb8619291eaea194581cbd2531e4b23759d225f6806923f63222ffff04ffff02ffff03ff05ffff01ff02ff02ffff04ff02ff808080ffff010b80ff0180ff80808080ffff04ffff01ff01a0a12871fee210fb8619291eaea194581cbd2531e4b23759d225f6806923f63222ff018080",
    );
}

/// `*standard-cl-23*` keeps working beside `*standard-cl-23.1*`.
#[test]
fn plain_cl23_integers() {
    assert_reference(
        "(mod (X) (include *standard-cl-23*) (defun g (A) (* A 2)) (defconst K (+ 1 2)) (defmac two () 2) (list (g X) K (two)))",
        "ff02ffff01ff04ffff02ff04ffff04ff02ffff04ff05ff80808080ffff04ff06ffff04ffff0102ff80808080ffff04ffff01ffff12ff05ffff01028003ff018080",
    );
}

/// The classic dialect evaluates `defconst` as well.
#[test]
fn classic_evaluated_constant() {
    assert_reference(
        "(mod (X) (defconst K (* 6 7)) (defun g (A) (* A K)) (g X))",
        "ff02ffff01ff02ff06ffff04ff02ffff04ff05ff80808080ffff04ffff01ff2aff12ff05ff0480ff018080",
    );
}

/// A constant call that raises is an error, as it is for the reference compiler.
#[test]
fn constant_call_that_raises() {
    let error = compile(
        "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (defun bad (A) (x A)) (c (g X) (bad 1)))",
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("Constant call to bad"),
        "{error}"
    );
}

/// The strict dialects reject a name bound by two `assign` bindings.
#[test]
fn name_bound_twice() {
    assert!(
        compile(
            "(mod (X) (include *standard-cl-23.1*) (defun g (A) (* A 2)) (assign (a b) X a (g b) (c (g b) a)))"
        )
        .is_err()
    );
}

/// Every modern dialect accepts a name repeated inside one pattern.
#[test]
fn repeated_pattern_name_in_later_dialects() {
    for sigil in ["*standard-cl-23*", "*standard-cl-25*", "*standard-cl-26*"] {
        assert_reference(
            &format!("(mod (VALUE) (include {sigil}) (assign (A A) VALUE A))"),
            "04",
        );
    }
}

/// An unknown dialect is still an error.
#[test]
fn unknown_dialect() {
    assert!(compile("(mod (X) (include *standard-cl-23.2*) (+ X 1))").is_err());
}

fn assert_fixture(cases: &str) {
    let cases: serde_json::Value = serde_json::from_str(cases).unwrap();
    let mut failures = vec![];
    for case in cases.as_array().unwrap() {
        let source = case["source"].as_str().unwrap();
        let expected = case["hex"].as_str().unwrap();
        match compile(source) {
            Ok(got) if got == expected => {}
            Ok(got) => failures.push(format!("{source}\n  got      {got}\n  expected {expected}")),
            Err(error) => failures.push(format!("{source}\n  error: {error}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `defconst`, `com`, `@` and the number 1 as quote, in the dialects from cl-21 to cl-26.
#[test]
fn defconst_and_com_reference_bytes() {
    assert_fixture(include_str!("fixtures/compiler_defconst_com.json"));
}

/// A program whose body reads constants and calls no function is written without a table,
/// and one that does more keeps it.
#[test]
fn environment_reference_bytes() {
    assert_fixture(include_str!("fixtures/compiler_environment.json"));
}

/// A constant that needs its own value is an error. The Chia compiler runs out of stack on it.
#[test]
fn defconst_dependency_cycles() {
    for source in [
        "(mod () (include *standard-cl-26*) (defconst A (+ B 1)) (defconst B (+ A 1)) A)",
        "(mod () (include *standard-cl-26*) (defun get-b () B) (defconst A (get-b)) (defconst B A) A)",
        "(mod () (include *standard-cl-23*) (defconst A (c A 1)) A)",
    ] {
        let error = compile(source).unwrap_err();
        assert!(
            error.to_string().contains("Dependency cycle in defconst"),
            "{source}: {error}"
        );
    }
}

/// `com` needs an expression and `(@ n)` takes one positive path.
#[test]
fn malformed_com_and_environment_paths() {
    for source in [
        "(mod (X) (include *standard-cl-26*) (a (com) @))",
        "(mod (X) (include *standard-cl-26*) (c X (@ X)))",
        "(mod (X) (include *standard-cl-26*) (c X (@ 2 3)))",
    ] {
        assert!(compile(source).is_err(), "{source}");
    }
}
