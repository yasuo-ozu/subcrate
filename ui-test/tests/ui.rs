//! `#[subcrate(should_error …)]` without a build script. This package has no
//! `build.rs`, so `subcrate::build::compile()` never runs and the attribute falls
//! back to the test-time harness (`subcrate::ui`): each module below becomes its own
//! `#[test]` that compiles the body and asserts its diagnostics. `subcrate` is only a
//! `[dev-dependencies]` entry here.

use subcrate::subcrate;

// A type error: the expected code and the underlined literal, no dependencies.
#[subcrate(should_error = "E0308", should_spanned = "\"x\"")]
mod mismatched_type {
    pub fn f() {
        let _: u8 = "x";
    }
}

// A bare `should_error`: the body must simply fail to compile.
#[subcrate(should_error)]
mod does_not_compile {
    pub fn f() {
        nonexistent_function();
    }
}

// Links an external dependency (`leaf`, a dev-dependency of this package). The error
// is `E0308` on `leaf::value()` — a `u32` assigned to a `u8` — which can only arise
// if `leaf` actually resolved and linked.
#[subcrate(::leaf, should_error = "E0308")]
mod uses_a_dependency {
    pub fn f() {
        let _: u8 = leaf::value();
    }
}

// `error_count = N`: the single type error must stand alone (exactly one error).
#[subcrate(should_error = "E0308", error_count = 1)]
mod exactly_one_error {
    pub fn f() {
        let _: u8 = "x";
    }
}

// `should_not_error` / `should_not_spanned`: the negatives. `does_not_exist` is an
// undefined *value* (E0425), so the case must fail — but not with E0308, and nothing
// should underline `u8` (the type is never mentioned).
#[subcrate(
    should_error = "cannot find value",
    should_not_error = "E0308",
    should_not_spanned = "u8"
)]
mod a_pure_name_error {
    pub fn f() -> u32 {
        does_not_exist
    }
}

// `warn_count = 0` on the error path: this failing case emits no warnings.
#[subcrate(should_error = "E0308", warn_count = 0)]
mod no_warnings_on_the_error_path {
    pub fn f() {
        let _: u8 = "x";
    }
}

// Issue 7: an inline body keeps its comments and crate-level inner doc (`//!`), which
// the `include!` workaround could not. The harness now compiles the body's original
// source text, so this compiles-fails on `E0308` with the comments intact, and (with
// source locations) rustc's line numbers point at the real line in this file.
#[subcrate(should_error = "E0308")]
mod keeps_comments_and_inner_attrs {
    //! A crate-level inner doc comment, allowed inline (unlike under `include!`).
    // A plain comment, preserved in the compiled source.
    pub fn f() {
        let _: u8 = "x"; // trailing comment
    }
}

// The harness must actually *fail* when an expectation is unmet, not pass vacuously:
// a body that compiles cleanly cannot satisfy `should_error`.
#[test]
fn an_unmet_expectation_fails_the_test() {
    let case = subcrate::ui::Case {
        name: "self_check",
        source_file: file!(),
        body: "pub fn ok() -> u32 { 1 }",
        deps: &[],
        edition: None,
        expect: subcrate::ui::Expect {
            should_errors: &[Some("E0308")],
            should_warns: &[],
            should_spanned: &[],
            should_not_errors: &[],
            should_not_warns: &[],
            should_not_spanned: &[],
            error_count: None,
            warn_count: None,
        },
    };
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = std::panic::catch_unwind(|| subcrate::ui::run(&case));
    std::panic::set_hook(prev);
    assert!(
        result.is_err(),
        "the harness should fail a case whose body did not meet its expectation"
    );
}

// Issue 7, the harness half: the body is compiled verbatim on stdin, so an error on
// line 6 of the body is reported on line 6 — the macro's job (see `subcrate-macros`)
// is to hand over a body whose lines match the source file, which this relies on. A
// body padded with blank lines puts its only error on line 6; the harness is told to
// expect a *different* error so it fails and surfaces the diagnostics, and we read the
// location back from the panic message.
#[test]
fn a_case_body_keeps_its_line_numbers() {
    let case = subcrate::ui::Case {
        name: "line_numbers",
        source_file: file!(),
        // Five leading blank lines, then the type error on line 6.
        body: "\n\n\n\n\npub fn f() { let _: u8 = \"x\"; }",
        deps: &[],
        edition: None,
        expect: subcrate::ui::Expect {
            // Deliberately wrong, so the harness fails and prints the diagnostics.
            should_errors: &[Some("a message that never appears")],
            should_warns: &[],
            should_spanned: &[],
            should_not_errors: &[],
            should_not_warns: &[],
            should_not_spanned: &[],
            error_count: None,
            warn_count: None,
        },
    };
    let message = std::panic::catch_unwind(|| subcrate::ui::run(&case))
        .expect_err("the case should fail its (wrong) expectation");
    let message = message
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| message.downcast_ref::<&str>().copied())
        .unwrap_or("");
    // rustc places the error on line 6 of the body it was given (`:6:` in the human
    // output), proving the body was not flattened onto a single line.
    assert!(
        message.contains(":6:"),
        "expected the error to be reported on line 6, got: {}",
        message
    );
}
