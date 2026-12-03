//! Procedural macro backing [`subcrate`](https://docs.rs/subcrate)'s
//! `#[subcrate]` attribute.
//!
//! This crate is an implementation detail. Depend on `subcrate` and write
//! `use subcrate::subcrate;` instead.

use proc_macro::TokenStream;
use proc_macro2::Span;
use subcrate_core::{internal_crate_name, Args};
use syn::{parse_macro_input, Ident, ItemMod};
use template_quote::quote;

#[proc_macro_attribute]
pub fn subcrate(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(attr as Args);
    let item_mod = parse_macro_input!(item as ItemMod);
    expand(args, item_mod)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(args: Args, item_mod: ItemMod) -> syn::Result<proc_macro2::TokenStream> {
    let items = match &item_mod.content {
        Some((_, items)) => items,
        None => {
            return Err(syn::Error::new_spanned(
                &item_mod,
                "`#[subcrate]` must be applied to an inline module with a body, \
                 e.g. `#[subcrate] mod foo { .. }`",
            ))
        }
    };

    let ident = &item_mod.ident;
    // Outer attributes (doc comments, `#[cfg(..)]`, etc.) are preserved on the
    // generated binding; the attribute macro's own `#[subcrate]` invocation is
    // already stripped by the time we get here. Crate-level inner attributes
    // (`#![no_std]`, `#![allow(..)]`) instead belong on the subcrate's root and
    // are applied there by the build helper, so they are kept off the binding.
    let outer_attrs: Vec<&syn::Attribute> = item_mod
        .attrs
        .iter()
        .filter(|attr| matches!(attr.style, syn::AttrStyle::Outer))
        .collect();
    let inner = subcrate_core::inner_attrs(&item_mod.attrs);
    let vis = &item_mod.vis;

    let internal = internal_crate_name(&ident.to_string(), &args, &inner, items);

    // No build helper ran (no `build.rs` calling `subcrate::build::compile()`), and
    // this subcrate is expected to fail to compile. A `should_error` subcrate is
    // never linked, so it does not need the build script's real crate linking: check
    // it at test time instead, expanding to a `#[test]` (see `subcrate::ui`). Every
    // other subcrate — a linked one, or a `should_warn`/`should_spanned` one that
    // compiles and is usable — still needs the helper, and falls through to the
    // `verify_built` error below when it did not run.
    if args.expects_error() && manifest_dir().is_none() {
        return expand_harness(&args, &item_mod, items, &inner);
    }

    // Confirm the build helper actually ran for this package and compiled this
    // module. If it did not, produce a clear, actionable error instead of a
    // cryptic "can't find crate" from the linker.
    let doc_deps = match verify_built(&internal) {
        Ok(Verdict::Built(deps)) => deps,
        Ok(Verdict::Skipped(reason)) => {
            // The build helper skipped this subcrate because its `#[rustversion]`
            // gate did not build on the current toolchain. If this macro is
            // expanding at all, the gate kept the module — either `#[rustversion::…]`
            // is below `#[subcrate]` (so it is still attached here, and will delete
            // this expansion on a non-matching toolchain), or the toolchain actually
            // matches and the body has a real error. Reporting the captured compiler
            // error is right in both cases: it is shown when the module is meant to
            // build here, and removed with the module when it is not.
            let message = format!(
                "the `#[subcrate]` module `{}` carries a `#[rustversion]` gate and \
                 did not build on the current toolchain.\n\n\
                 If it is meant to build here, fix the error below. If it is only for \
                 other toolchains, place `#[rustversion::\u{2026}]` *above* `#[subcrate]` \
                 so the module is removed here instead of reported.\n\n{}",
                ident, reason
            );
            return Ok(quote! {
                #(#outer_attrs)*
                #vis mod #ident {
                    ::core::compile_error!(#message);
                }
            });
        }
        Err(message) => {
            return Ok(quote! {
                #(#outer_attrs)*
                #vis mod #ident {
                    ::core::compile_error!(#message);
                }
            });
        }
    };

    // A UI error-test (`#[subcrate(should_error = "…")]`) is expected to fail to
    // compile, so the build helper produced no artifact to bind. If the build got
    // far enough to run this macro, the expectation held (otherwise the build
    // helper would have failed the build). Expand to an empty module that keeps the
    // name, visibility and outer attributes in place.
    if args.expects_error() {
        return Ok(quote! {
            #(#outer_attrs)*
            #vis mod #ident {}
        });
    }

    let internal_ident = Ident::new(&internal, Span::call_site());

    // Build (`cfg(not(doc))`): bind the name to the real, separately compiled
    // crate. This is the real expansion.
    //
    // Doc (`cfg(doc)`): rustdoc is not given the build helper's library search
    // path, so it cannot resolve the `extern crate` while documenting this
    // package. Instead we emit a module with the same name and visibility that
    // reproduces enough of the subcrate's public surface for `cargo doc` to work.
    // (A downstream package documenting its own code still goes through the real
    // crate, since dependencies are not compiled with `cfg(doc)`.)
    //
    // A library subcrate's body may name its dependencies (the real build links
    // them with `--extern`), so the stand-in imports the sibling ones from their
    // own stand-ins and the external ones from the owner's, under the same names.
    let doc_surface = if args.proc_macro {
        proc_macro_doc_surface(items, &internal)
    } else {
        let imports = doc_dependency_imports(&doc_deps, &args.deps);
        quote! { #imports #(#items)* }
    };

    Ok(quote! {
        #[cfg(not(doc))]
        #(#outer_attrs)*
        #vis extern crate #internal_ident as #ident;

        #[cfg(doc)]
        #(#outer_attrs)*
        #vis mod #ident {
            #doc_surface
        }
    })
}

/// Expands a `#[subcrate(should_error …)]` module into a `#[test]` that compiles its
/// body and asserts its diagnostics at test time (see [`subcrate::ui`]), used when
/// no build helper ran. The checked case is never linked, so this needs no build
/// script — `subcrate` can be a `[dev-dependencies]` entry. A `proc_macro` subcrate
/// and a sibling-subcrate dependency are build-script-mode features and are rejected
/// with a message pointing at `build.rs`.
fn expand_harness(
    args: &Args,
    item_mod: &ItemMod,
    items: &[syn::Item],
    inner: &[syn::Attribute],
) -> syn::Result<proc_macro2::TokenStream> {
    if args.proc_macro {
        return Err(syn::Error::new_spanned(
            item_mod,
            "a `proc_macro` subcrate cannot be checked without a build script; add a \
             `build.rs` calling `subcrate::build::compile()` (and `subcrate` under \
             `[build-dependencies]`) to compile it.",
        ));
    }
    for dep in &args.deps {
        if !dep.external {
            return Err(syn::Error::new_spanned(
                item_mod,
                format!(
                    "without a build script a `should_error` subcrate can only depend on \
                     external crates (`::name`), not the sibling subcrate `{}`; add a \
                     `build.rs` calling `subcrate::build::compile()` to use sibling subcrates.",
                    dep.path_display()
                ),
            ));
        }
    }

    let ident = &item_mod.ident;
    let name = ident.to_string();
    // Outer attributes (notably `#[cfg(..)]`) carry over to the generated test, so a
    // configured-out case produces no test rather than a checked one.
    let outer_attrs: Vec<&syn::Attribute> = item_mod
        .attrs
        .iter()
        .filter(|attr| matches!(attr.style, syn::AttrStyle::Outer))
        .collect();

    // The crate-root source compiled for the case. It is embedded as a string and
    // compiled by `rustc` at test time, never as live code here — so a `should_error`
    // body does not break this crate's own build. Prefer the body's original source
    // text, so comments and (with source locations) the real file's line numbers
    // survive in diagnostics; fall back to re-printing the tokens.
    let body_src = case_body_source(item_mod, inner, items);

    let deps: Vec<proc_macro2::TokenStream> = args
        .deps
        .iter()
        .map(|dep| {
            let alias = &dep.alias;
            // An external dependency is a bare crate name; link it by its own name.
            let krate = dep.path.first().cloned().unwrap_or_default();
            quote! { ::subcrate::ui::Dep { alias: #alias, krate: #krate } }
        })
        .collect();

    let should_errors = ui_opts(&args.ui.should_errors);
    let should_warns = ui_opts(&args.ui.should_warns);
    let should_spanned = &args.ui.should_spanned;
    let should_not_errors = &args.ui.should_not_errors;
    let should_not_warns = &args.ui.should_not_warns;
    let should_not_spanned = &args.ui.should_not_spanned;
    let error_count = option_usize(args.ui.error_count);
    let warn_count = option_usize(args.ui.warn_count);

    let edition = match &args.edition {
        Some(e) => quote! { ::core::option::Option::Some(#e) },
        None => quote! { ::core::option::Option::None },
    };

    Ok(quote! {
        #(#outer_attrs)*
        #[test]
        fn #ident() {
            ::subcrate::ui::run(&::subcrate::ui::Case {
                name: #name,
                source_file: ::core::file!(),
                body: #body_src,
                deps: &[ #(#deps),* ],
                edition: #edition,
                expect: ::subcrate::ui::Expect {
                    should_errors: &[ #(#should_errors),* ],
                    should_warns: &[ #(#should_warns),* ],
                    should_spanned: &[ #(#should_spanned),* ],
                    should_not_errors: &[ #(#should_not_errors),* ],
                    should_not_warns: &[ #(#should_not_warns),* ],
                    should_not_spanned: &[ #(#should_not_spanned),* ],
                    error_count: #error_count,
                    warn_count: #warn_count,
                },
            });
        }
    })
}

/// Renders a `should_error`/`should_warn` list as `Option<&str>` token literals.
fn ui_opts(opts: &[Option<String>]) -> Vec<proc_macro2::TokenStream> {
    opts.iter()
        .map(|opt| match opt {
            Some(text) => quote! { ::core::option::Option::Some(#text) },
            None => quote! { ::core::option::Option::None },
        })
        .collect()
}

/// Renders an `error_count`/`warn_count` as an `Option<usize>` literal.
fn option_usize(count: Option<usize>) -> proc_macro2::TokenStream {
    match count {
        Some(n) => quote! { ::core::option::Option::Some(#n) },
        None => quote! { ::core::option::Option::None },
    }
}

/// The crate-root source a test-time case hands to `rustc` on stdin.
///
/// It prefers the module body's *original* source text, recovered from the braces'
/// span: that keeps comments and the body's own line breaks, and — when source
/// locations are available (`span-locations`, on via `subcrate`'s default
/// `precise-diagnostics`) — pads the front so the body sits at its original file line
/// and column, so rustc's diagnostics point into the real file. When the span carries
/// no source text (a macro-made span, or a toolchain that cannot report it) it falls
/// back to re-printing the tokens, as before (one line, no comments).
fn case_body_source(item_mod: &ItemMod, inner: &[syn::Attribute], items: &[syn::Item]) -> String {
    original_body_source(item_mod).unwrap_or_else(|| quote! { #(#inner)* #(#items)* }.to_string())
}

/// The module body's original source (crate-level inner attributes and items), from
/// the braces' span. The outer `{`/`}` are blanked to spaces — kept, not removed, so
/// the interior keeps its original columns — and the front is padded (see
/// [`body_lead`]). `None` when the span has no recoverable source text.
fn original_body_source(item_mod: &ItemMod) -> Option<String> {
    let (brace, _) = item_mod.content.as_ref()?;
    let span = brace.span.join();
    let text = span.source_text()?;
    let body = blank_outer_braces(&text)?;
    Some(format!("{}{}", body_lead(&span), body))
}

/// Replaces the outer `{` and `}` of a brace span's source text with spaces, keeping
/// the byte length so the interior keeps its columns. `None` if the text is not the
/// expected `{ … }`.
fn blank_outer_braces(text: &str) -> Option<String> {
    if text.len() < 2 || !text.starts_with('{') || !text.ends_with('}') {
        return None;
    }
    // `{` and `}` are one ASCII byte each, so slicing off the ends is safe.
    Some(format!(" {} ", &text[1..text.len() - 1]))
}

/// The blank lines and leading spaces to prepend so the body appears at its original
/// file line and column, keeping rustc's reported locations pointing into the real
/// file. Needs source locations; without them the body starts at line 1 and only its
/// internal line breaks are preserved.
#[cfg(feature = "span-locations")]
fn body_lead(span: &Span) -> String {
    let start = span.start();
    // `line` is 1-based, `column` 0-based.
    body_lead_from(start.line, start.column)
}

#[cfg(not(feature = "span-locations"))]
fn body_lead(_span: &Span) -> String {
    String::new()
}

/// The leading padding for a body that starts at 1-based `line`, 0-based `column`:
/// `line - 1` newlines then `column` spaces, so the first body character lands at that
/// exact file position. `line == 0` (a toolchain that reports no real location) yields
/// no newlines, keeping the body on line 1 rather than underflowing. Pure so it can be
/// tested without a real span.
// Only `body_lead` (behind `span-locations`) and the tests call it.
#[cfg_attr(not(feature = "span-locations"), allow(dead_code))]
fn body_lead_from(line: usize, column: usize) -> String {
    let mut lead = String::new();
    if line > 1 {
        lead.push_str(&"\n".repeat(line - 1));
    }
    lead.push_str(&" ".repeat(column));
    lead
}

/// Produces the `use` items that bring a library subcrate's dependencies into
/// scope in its `cfg(doc)` stand-in, mirroring the `--extern` names of the real
/// crate.
///
/// Each sibling dependency's stand-in lives at its module path from the crate
/// root, so `crate::<path>` reaches it. Like the real crate-root import, the names
/// are in scope at the top of the stand-in only. Only dependencies under the same
/// crate root are listed in the manifest, so a dependency declared in another root
/// has no import here. An external dependency (`::name`) is a crate the owning
/// package itself links, so `::name` reaches it directly.
fn doc_dependency_imports(
    deps: &[subcrate_core::ResolvedDep],
    declared: &[subcrate_core::Dependency],
) -> proc_macro2::TokenStream {
    let mut out = proc_macro2::TokenStream::new();
    for (alias, path) in deps {
        let alias = syn::parse_str::<Ident>(alias);
        let path = syn::parse_str::<syn::Path>(&format!("crate::{}", path.join("::")));
        if let (Ok(alias), Ok(path)) = (alias, path) {
            out.extend(quote! {
                #[allow(unused_imports)]
                use #path as #alias;
            });
        }
    }
    for dep in declared.iter().filter(|dep| dep.external) {
        let alias = syn::parse_str::<Ident>(&dep.alias);
        let path = syn::parse_str::<syn::Path>(&format!("::{}", dep.path.join("::")));
        if let (Ok(alias), Ok(path)) = (alias, path) {
            out.extend(quote! {
                #[allow(unused_imports)]
                use #path as #alias;
            });
        }
    }
    out
}

/// The three kinds of procedural macro a `proc-macro` subcrate can define.
#[derive(Clone, Copy, PartialEq)]
enum ProcMacroKind {
    /// `#[proc_macro]`, used as `name!(..)`.
    Bang,
    /// `#[proc_macro_attribute]`, used as `#[name]`.
    Attribute,
    /// `#[proc_macro_derive(Name)]`, used as `#[derive(Name)]`.
    Derive,
}

/// The macros a function of a `proc-macro` subcrate defines, with their kinds: the
/// function's own name for `#[proc_macro]` and `#[proc_macro_attribute]`, the name in
/// the attribute's argument for `#[proc_macro_derive(Name, attributes(..))]`.
fn proc_macros_of(func: &syn::ItemFn) -> Vec<(Ident, ProcMacroKind)> {
    let mut out = Vec::new();
    for attr in &func.attrs {
        let path = attr.path();
        if path.is_ident("proc_macro") {
            out.push((func.sig.ident.clone(), ProcMacroKind::Bang));
        } else if path.is_ident("proc_macro_attribute") {
            out.push((func.sig.ident.clone(), ProcMacroKind::Attribute));
        } else if path.is_ident("proc_macro_derive") {
            let args = attr.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            );
            if let Ok(args) = args {
                if let Some(name) = args.first().and_then(|meta| meta.path().get_ident()) {
                    out.push((name.clone(), ProcMacroKind::Derive));
                }
            }
        }
    }
    out
}

/// Whether an attribute is `#[doc(hidden)]`.
fn is_doc_hidden(attr: &syn::Attribute) -> bool {
    attr.path().is_ident("doc")
        && attr
            .parse_args::<Ident>()
            .map_or(false, |arg| arg == "hidden")
}

/// Produces a documentation-only stand-in for a `proc-macro` subcrate.
///
/// A `proc-macro` crate's body cannot be inlined into an ordinary crate: the
/// `#[proc_macro]` attributes are rejected outside a proc-macro crate. So for each
/// `#[proc_macro]`, `#[proc_macro_attribute]` and `#[proc_macro_derive]` function we
/// emit a `macro_rules!` stub that expands to `unimplemented!()`. That lets
/// `name::mac!(..)` call sites in any code rustdoc reads resolve, whatever type is
/// expected, and `pub use name::mac;` (of an attribute or a derive too) resolve,
/// without real codegen. An attribute or a derive can still not be *applied* in a
/// package that `cargo doc` documents, as the stub is a plain macro.
///
/// The stub uses `#[macro_export]` under a mangled, crate-unique name, then
/// aliases it to its real name inside the module. On stable Rust, `#[macro_export]`
/// is the only way to make a `macro_rules!` macro re-exportable by path — which a
/// user needs to lift the macro to their crate root (`pub use foo::the_macro;`).
/// The mangled name keeps that re-export from clashing with the user's own, and
/// `#[doc(hidden)]` keeps it off the crate root's documentation page; the alias
/// is the item rustdoc shows (as `macro.NAME.html`, inlined in the module). The
/// function's `#[doc]` attributes go onto the stub, so the page carries the docs
/// the macro was written with.
///
/// Rustdoc can show an attribute as `attr.NAME.html` and a derive as
/// `derive.NAME.html` only if they come from a real proc-macro crate it can load, or
/// from `macro_rules!` with `attr(..)` / `derive(..)` rules, which are unstable
/// (`#![feature(macro_attr, macro_derive)]`). Neither is possible here, so the page
/// says what the macro is in a closing line instead.
fn proc_macro_doc_surface(items: &[syn::Item], internal: &str) -> proc_macro2::TokenStream {
    let mut out = proc_macro2::TokenStream::new();
    for item in items {
        let func = match item {
            syn::Item::Fn(func) => func,
            _ => continue,
        };
        let docs: Vec<&syn::Attribute> = func
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("doc"))
            .collect();
        for (name, kind) in proc_macros_of(func) {
            let exported = Ident::new(
                &format!("__subcrate_doc_{}_{}", internal, name),
                name.span(),
            );
            // What rustdoc cannot show by the page's type, said in the page.
            let note: Vec<String> = match kind {
                ProcMacroKind::Bang => vec![],
                ProcMacroKind::Attribute => {
                    vec![format!("*An attribute macro: apply it as `#[{}]`.*", name)]
                }
                ProcMacroKind::Derive => {
                    vec![format!(
                        "*A derive macro: use it as `#[derive({})]`.*",
                        name
                    )]
                }
            };
            // The stub is hidden, and rustdoc hides a re-export of a hidden item, so the
            // alias asks to be inlined, unless the macro itself is meant to be hidden.
            let inline = if docs.iter().any(|attr| is_doc_hidden(attr)) {
                quote! {}
            } else {
                quote! { #[doc(inline)] }
            };
            out.extend(quote! {
                #(#docs)*
                #(
                    #[doc = ""]
                    #[doc = #note]
                )*
                #[doc(hidden)]
                #[macro_export]
                #[allow(unused_macros)]
                macro_rules! #exported {
                    ($($tt:tt)*) => { ::core::unimplemented!() };
                }
                #inline
                pub use crate::#exported as #name;
            });
        }
    }
    out
}

/// Checks the metadata written by `subcrate::build::compile()` to confirm that
/// this subcrate was compiled, and returns the dependencies recorded for it.
///
/// Returns `Err(message)` describing the problem when the build helper was not
/// invoked or did not pick up this module.
/// What the build helper did with a `#[subcrate]` module, read back from its
/// manifest (see [`verify_built`]).
enum Verdict {
    /// Compiled; these are its resolved dependencies.
    Built(Vec<subcrate_core::ResolvedDep>),
    /// Skipped because its `#[rustversion]` gate did not build on this toolchain.
    /// The string is the compiler's error, captured by the build helper.
    Skipped(String),
}

fn verify_built(internal: &str) -> Result<Verdict, String> {
    let dir = match manifest_dir() {
        Some(dir) => dir,
        None => return Err(MISSING_BUILD.to_string()),
    };

    let manifest = std::path::Path::new(&dir).join(subcrate_core_manifest_name());
    let contents = match std::fs::read_to_string(&manifest) {
        Ok(contents) => contents,
        Err(_) => return Err(MISSING_BUILD.to_string()),
    };

    match subcrate_core::manifest_lookup(&contents, internal) {
        Some(subcrate_core::ManifestEntry::Built(deps)) => Ok(Verdict::Built(deps)),
        Some(subcrate_core::ManifestEntry::Skipped) => {
            // The compiler error the helper captured when the gated subcrate failed
            // to build; empty if the file is somehow missing.
            let reason = std::fs::read_to_string(
                std::path::Path::new(&dir).join(format!("{}.skipreason", internal)),
            )
            .unwrap_or_default();
            Ok(Verdict::Skipped(reason))
        }
        None => Err(format!(
            "this `#[subcrate]` module was not discovered by `subcrate::build::compile()`.\n\
             The build helper scans `src/lib.rs`, `src/main.rs`, `src/bin/*.rs`, `tests/*.rs`, \
             `benches/*.rs`, `examples/*.rs` and the modules they reach. If this module lives \
             somewhere else, or the build script is stale, run `cargo clean` and rebuild. \
             (internal name: `{}`)",
            internal
        )),
    }
}

/// Error shown when there is no sign that the build helper ran.
const MISSING_BUILD: &str = "\
`#[subcrate]` requires `subcrate::build::compile()` to run from this package's build script.\n\
Add a `build.rs` containing:\n\
\n\
    fn main() {\n\
        subcrate::build::compile().unwrap();\n\
    }\n\
\n\
and declare `subcrate` under `[build-dependencies]` in Cargo.toml.";

/// The directory holding the build helper's metadata.
///
/// `SUBCRATE_MANIFEST_DIR` is set by `subcrate::build::compile()` via
/// `cargo:rustc-env`, so its mere presence proves the build helper ran during
/// this compilation. We deliberately do **not** fall back to `OUT_DIR`: a
/// build script that exists but never calls `compile()` still has an `OUT_DIR`,
/// and a stale metadata file there could mask the "helper not invoked" error.
fn manifest_dir() -> Option<String> {
    std::env::var("SUBCRATE_MANIFEST_DIR").ok()
}

fn subcrate_core_manifest_name() -> &'static str {
    "subcrate-manifest.txt"
}

#[cfg(test)]
mod tests {
    use super::{blank_outer_braces, body_lead_from};

    #[test]
    fn body_lead_puts_the_body_at_its_original_line_and_column() {
        // A `{` on line 4, 0-based column 11: 3 newlines then 11 spaces, so the body's
        // first character (the blanked `{`) lands at line 4, column 11 — exactly where
        // it was in the source file, keeping rustc's reported line/column honest.
        let lead = body_lead_from(4, 11);
        assert_eq!(lead, "\n\n\n           ");
        assert_eq!(lead.matches('\n').count(), 3);
        // A module at the very top (line 1) gets no newlines, only the column padding.
        assert_eq!(body_lead_from(1, 0), "");
        assert_eq!(body_lead_from(1, 4), "    ");
        // A toolchain that reports no location (line 0) must not underflow `line - 1`.
        assert_eq!(body_lead_from(0, 0), "");
    }

    #[test]
    fn blank_outer_braces_keeps_the_interior_and_its_columns() {
        // The outer braces become spaces (kept, not dropped) so every interior
        // character stays at its original column; the byte length is unchanged.
        let text = "{\n    let _: u8 = \"x\";\n}";
        let body = blank_outer_braces(text).unwrap();
        assert_eq!(body.len(), text.len());
        assert!(body.starts_with(' ') && body.ends_with(' '));
        assert!(body.contains("    let _: u8 = \"x\";"));
        assert!(!body.contains('{') && !body.contains('}'));
    }

    #[test]
    fn blank_outer_braces_rejects_a_non_brace_string() {
        // A span whose source text is not a `{ … }` falls back to the token reprint.
        assert!(blank_outer_braces("let x = 1;").is_none());
        assert!(blank_outer_braces("").is_none());
        assert!(blank_outer_braces("{").is_none());
    }
}
