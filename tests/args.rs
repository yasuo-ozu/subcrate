//! Tests for parsing `#[subcrate(...)]` arguments and for the content-addressed
//! internal crate name they feed into.

use subcrate_core::{internal_crate_name, Args, Dependency};

fn parse(src: &str) -> syn::Result<Args> {
    syn::parse_str::<Args>(src)
}

fn dep(alias: &str, path: &[&str]) -> Dependency {
    Dependency {
        alias: alias.to_string(),
        path: path.iter().map(|s| s.to_string()).collect(),
        external: false,
    }
}

fn name(args: &Args) -> String {
    internal_crate_name("m", args, &[], &[])
}

#[test]
fn empty_and_flags() {
    assert_eq!(parse("").unwrap(), Args::default());
    assert!(parse("proc_macro").unwrap().proc_macro);
    assert!(parse("proc_macro = true").unwrap().proc_macro);
    assert!(!parse("proc_macro = false").unwrap().proc_macro);
    assert_eq!(
        parse("edition = \"2018\"").unwrap().edition.as_deref(),
        Some("2018")
    );
}

#[test]
fn bare_ident_is_a_dependency_under_its_own_name() {
    let args = parse("a").unwrap();
    assert_eq!(args.deps, vec![dep("a", &["a"])]);
}

#[test]
fn path_dependency_is_named_by_its_last_segment() {
    let args = parse("outer::inner::a").unwrap();
    assert_eq!(args.deps, vec![dep("a", &["outer", "inner", "a"])]);
    // A leading `crate` is just the crate root.
    assert_eq!(
        parse("crate::outer::a").unwrap(),
        parse("outer::a").unwrap()
    );
}

#[test]
fn alias_renames_a_dependency() {
    let args = parse("x = outer::a, y = b").unwrap();
    assert_eq!(args.deps, vec![dep("x", &["outer", "a"]), dep("y", &["b"])]);
}

#[test]
fn value_type_disambiguates_edition_from_an_alias() {
    // A string literal is the `edition` key; a path is a dependency that
    // happens to be named `edition`.
    let args = parse("edition = a").unwrap();
    assert_eq!(args.edition, None);
    assert_eq!(args.deps, vec![dep("edition", &["a"])]);

    let args = parse("edition = \"2021\", edition = a").unwrap();
    assert_eq!(args.edition.as_deref(), Some("2021"));
    assert_eq!(args.deps, vec![dep("edition", &["a"])]);
}

#[test]
fn everything_together() {
    let args = parse("proc_macro, edition = \"2018\", a, x = nested::b").unwrap();
    assert!(args.proc_macro);
    assert_eq!(args.edition.as_deref(), Some("2018"));
    assert_eq!(
        args.deps,
        vec![dep("a", &["a"]), dep("x", &["nested", "b"])]
    );
}

#[test]
fn external_crates_are_parsed_but_flagged() {
    let args = parse("::serde, j = ::serde_json::value").unwrap();
    assert_eq!(args.deps.len(), 2);
    assert!(args.deps.iter().all(|d| d.external));
    assert_eq!(args.deps[0].alias, "serde");
    assert_eq!(args.deps[1].alias, "j");
    assert_eq!(args.deps[1].path_display(), "::serde_json::value");
}

#[test]
fn proc_macro_is_reserved() {
    assert!(parse("proc_macro = a").is_err());
    assert!(parse("proc_macro = \"yes\"").is_err());
}

#[test]
fn malformed_arguments_are_rejected() {
    assert!(parse("edition = true").is_err());
    assert!(parse("unknown = \"x\"").is_err());
    assert!(parse("uses(a)").is_err());
    assert!(parse("super::a").is_err());
    assert!(parse("self::a").is_err());
    assert!(parse("a::<T>").is_err());
    assert!(parse("crate").is_err());
}

#[test]
fn dependencies_are_part_of_the_internal_name() {
    let none = name(&parse("").unwrap());
    let with_a = name(&parse("a").unwrap());
    let with_aliased_a = name(&parse("x = a").unwrap());
    let with_other_path = name(&parse("nested::a").unwrap());
    assert_ne!(none, with_a);
    assert_ne!(with_a, with_aliased_a);
    assert_ne!(with_a, with_other_path);
}

#[test]
fn dependency_order_does_not_change_the_internal_name() {
    assert_eq!(name(&parse("a, b").unwrap()), name(&parse("b, a").unwrap()));
    // `crate::` is just the crate root, so it does not change the name either.
    assert_eq!(
        name(&parse("crate::a").unwrap()),
        name(&parse("a").unwrap())
    );
}

// --- UI-test expectations (`should_error` / `should_warn` / `should_spanned`) ---

#[test]
fn ui_test_expectations_parse_and_repeat() {
    let args = parse(concat!(
        r#"should_error = "cannot find", should_error = "value `x`", "#,
        r#"should_warn = "unused", should_spanned = "x + 1""#,
    ))
    .unwrap();
    assert_eq!(
        args.ui.should_errors,
        vec![
            Some("cannot find".to_string()),
            Some("value `x`".to_string())
        ]
    );
    assert_eq!(args.ui.should_warns, vec![Some("unused".to_string())]);
    assert_eq!(args.ui.should_spanned, vec!["x + 1".to_string()]);
    assert!(args.is_ui_test());
    assert!(args.expects_error());

    let warn_only = parse(r#"should_warn = "unused variable""#).unwrap();
    assert!(warn_only.is_ui_test());
    assert!(!warn_only.expects_error());

    // Different expectations yield different internal names (so the check re-runs).
    assert_ne!(name(&args), name(&warn_only));
}

#[test]
fn bare_should_error_and_should_warn_parse_without_a_value() {
    let args = parse("should_error, should_warn").unwrap();
    assert_eq!(args.ui.should_errors, vec![None]);
    assert_eq!(args.ui.should_warns, vec![None]);
    assert!(args.expects_error());

    // Bare and valued forms mix, in any order.
    let args = parse(r#"should_warn, should_error = "boom", should_warn = "slow""#).unwrap();
    assert_eq!(args.ui.should_errors, vec![Some("boom".to_string())]);
    assert_eq!(args.ui.should_warns, vec![None, Some("slow".to_string())]);

    // A bare `should_spanned` is rejected: it has nothing to compare.
    assert!(parse("should_spanned").is_err());
}

#[test]
fn negative_and_count_expectations_parse() {
    let args = parse(concat!(
        r#"should_not_error = "E0277", should_not_warn = "deprecated", "#,
        r#"should_not_spanned = "foo", error_count = 3, warn_count = 0"#,
    ))
    .unwrap();
    assert_eq!(args.ui.should_not_errors, vec!["E0277".to_string()]);
    assert_eq!(args.ui.should_not_warns, vec!["deprecated".to_string()]);
    assert_eq!(args.ui.should_not_spanned, vec!["foo".to_string()]);
    assert_eq!(args.ui.error_count, Some(3));
    assert_eq!(args.ui.warn_count, Some(0));
    assert!(args.is_ui_test());
    // A positive `error_count` means the subcrate is expected to fail.
    assert!(args.expects_error());

    // `error_count = 0` is a UI test, but one expected to *compile*.
    let zero = parse("error_count = 0").unwrap();
    assert!(zero.is_ui_test());
    assert!(!zero.expects_error());

    // `warn_count` / negatives alone do not make a subcrate expected to fail.
    let warn_only = parse(r#"warn_count = 2, should_not_error = "E0308""#).unwrap();
    assert!(warn_only.is_ui_test());
    assert!(!warn_only.expects_error());

    // Editing a negative or a count changes the internal name, so the check re-runs.
    assert_ne!(name(&parse("error_count = 1").unwrap()), name(&args));
    assert_ne!(
        name(&parse(r#"should_not_error = "a""#).unwrap()),
        name(&parse(r#"should_not_error = "b""#).unwrap())
    );
}

#[test]
fn bare_and_malformed_negative_and_count_forms_are_rejected() {
    // These keys need a value; the bare path form is an error (not a dependency).
    assert!(parse("should_not_error").is_err());
    assert!(parse("should_not_warn").is_err());
    assert!(parse("should_not_spanned").is_err());
    assert!(parse("error_count").is_err());
    assert!(parse("warn_count").is_err());
    // A count needs an integer literal, not a string or a negative number.
    assert!(parse(r#"error_count = "3""#).is_err());
    assert!(parse("error_count = -1").is_err());
    assert!(parse("warn_count = true").is_err());

    // A negative must carry a non-empty string literal — an empty one is degenerate
    // (every message contains the empty string), and a path value is a mistake, not a
    // dependency rename.
    assert!(parse(r#"should_not_error = """#).is_err());
    assert!(parse(r#"should_not_warn = """#).is_err());
    assert!(parse(r#"should_not_spanned = """#).is_err());
    assert!(parse("should_not_error = some_dep").is_err());
    assert!(parse("should_not_spanned = other").is_err());
}
