//! Test-time harness for a `#[subcrate(should_error …)]` module in a package with
//! no build script.
//!
//! When no `build.rs` ran [`subcrate::build::compile`](crate::build::compile), a
//! `should_error` subcrate — which is never linked — expands (see `subcrate-macros`)
//! to a `#[test]` that calls [`run`] with a [`Case`] carrying the module body and its
//! expectations, instead of needing the build helper. At test time [`run`] compiles
//! that body as a throwaway crate with `rustc` — the source on stdin,
//! `--emit=metadata` (no codegen), diagnostics as JSON — and asserts them with the
//! same checker the build helper uses.
//!
//! Because the work happens in a `#[test]`, not a build script, a compile-fail suite
//! needs only `subcrate` under `[dev-dependencies]`: no `build.rs`, nothing in a
//! consumer's dependency graph, and each case is reported as its own test.
//!
//! ## What a case can depend on
//!
//! A `#[subcrate(::some_crate, should_error)]` dependency is resolved to the
//! already-built `libsome_crate-*.rlib` among the running test crate's own build
//! artifacts. That means a case can link **any crate the test crate itself links**,
//! including a `[dev-dependencies]` one — the subcrate's dependency only has to be a
//! dependency of the test crate too. Sibling-subcrate dependencies (a path to
//! another `#[subcrate]` module) and `proc_macro` subcrates need the build script and
//! are rejected on this path.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One UI-test case, embedded by the `#[subcrate]` expansion and run by [`run`].
///
/// Every field is `'static` so the whole value is a compile-time constant the
/// macro writes; nothing here is computed at run time except by [`run`].
pub struct Case {
    /// The module's identifier, used as the `#[test]` name and in messages.
    pub name: &'static str,
    /// The file the case was written in (`file!()`), for the failure message.
    pub source_file: &'static str,
    /// The crate-root source compiled for the case: the module's crate-level inner
    /// attributes followed by its items, as written.
    pub body: &'static str,
    /// The external crates the case links, each resolved against the test binary's
    /// `deps` directory (see the module docs).
    pub deps: &'static [Dep],
    /// The edition to compile with (`#[subcrate(edition = "…")]`); `None` uses
    /// [`DEFAULT_EDITION`].
    pub edition: Option<&'static str>,
    /// The `should_*` expectations the diagnostics must satisfy.
    pub expect: Expect,
}

/// One external dependency of a [`Case`].
pub struct Dep {
    /// The name the case's body refers to the crate by (`--extern <alias>=…`): the
    /// `alias = ` if given, else the crate name.
    pub alias: &'static str,
    /// The crate's own name, snake-cased as it appears in `lib<krate>-<hash>.rlib`.
    pub krate: &'static str,
    /// The exact artifact the test crate itself was given for this crate (rustc's
    /// `--extern`), when the macro could read it (issue 11): the case links this file and
    /// finds the crate's own dependencies beside it, instead of scanning the target
    /// directory, where one crate may have several builds. `None` when the test crate's
    /// arguments named no such dependency — a proc-macro server with no `--extern`, say —
    /// and the build is found by scanning instead.
    pub path: Option<&'static str>,
}

/// A [`Case`]'s UI-test expectations, mirroring
/// [`subcrate_core::UiExpectations`](https://docs.rs/subcrate-core). `Some(s)`
/// requires the substring `s`; a bare entry is `None`.
pub struct Expect {
    /// `should_error`: the case must fail to compile (and, for each `Some`, an
    /// error must contain that text).
    pub should_errors: &'static [Option<&'static str>],
    /// `should_warn`: a warning must be emitted (and contain each `Some`'s text).
    pub should_warns: &'static [Option<&'static str>],
    /// `should_spanned`: a diagnostic must underline code equal to each string
    /// (whitespace ignored).
    pub should_spanned: &'static [&'static str],
    /// `should_not_error`: no error diagnostic may contain any of these strings.
    pub should_not_errors: &'static [&'static str],
    /// `should_not_warn`: no warning diagnostic may contain any of these strings.
    pub should_not_warns: &'static [&'static str],
    /// `should_not_spanned`: no diagnostic may underline code equal to any of these
    /// strings (whitespace ignored).
    pub should_not_spanned: &'static [&'static str],
    /// `error_count = N`: exactly `N` error diagnostics must be emitted.
    pub error_count: Option<usize>,
    /// `warn_count = N`: exactly `N` warning diagnostics must be emitted.
    pub warn_count: Option<usize>,
}

/// The edition a case is compiled with when it sets no `edition = "…"`.
pub const DEFAULT_EDITION: &str = "2021";

/// Runs a UI-test [`Case`]: compiles its body and asserts its diagnostics. Panics
/// (failing the enclosing `#[test]`) with a readable report if an expectation is
/// unmet or the compile could not be run.
pub fn run(case: &Case) {
    if let Err(message) = try_run(case) {
        panic!(
            "subcrate UI test `{}` ({}): {}",
            case.name, case.source_file, message
        );
    }
}

fn try_run(case: &Case) -> Result<(), String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));

    // The `-L` search paths — every folder holding an artifact — are always needed, so
    // rustc can resolve each linked crate's *own* dependencies (a `--extern` crate's
    // transitive deps are picked from here by the hashes its metadata records). The
    // candidate rlibs the same scan collects are used only for a dependency that has to be
    // found by scanning: one with no `--extern` path (issue 11).
    let (candidates, scan_dirs) = artifacts()?;
    let needs_scan = case.deps.iter().any(|dep| dep.path.is_none());
    // The running compiler's version string, which rustc embeds verbatim in every
    // artifact it builds, so a scanned dependency links the build made by *this*
    // toolchain — not whichever copy is newest, which may be another toolchain's and fail
    // with `E0514` when several share one target directory (issue 3). Needed only to
    // filter scanned builds; `None` if `rustc --version` could not be run, or nothing is
    // scanned.
    let version = if needs_scan {
        rustc_version_string(&rustc)
    } else {
        None
    };

    // Per dependency, the builds to choose among: the one file the test crate was linked
    // against, or every build left for this toolchain when it must be found by scanning. A
    // crate can be built more than once in one run — host and target (issue #10), or
    // different features — so a scanned dependency with several builds is pinned below by
    // what the case links alongside it; a `--extern` one never is.
    let mut per_dep: Vec<(&Dep, Vec<PathBuf>)> = Vec::with_capacity(case.deps.len());
    for dep in case.deps {
        let builds = match dep.path {
            Some(path) => vec![PathBuf::from(path)],
            None => toolchain_builds(dep.krate, &candidates, version.as_deref())?,
        };
        per_dep.push((dep, builds));
    }
    // Anchors for a still-ambiguous dependency: the metadata of every dependency already
    // pinned to one build — those the test crate linked by `--extern`, and the scanned
    // ones built only once.
    let anchors: Vec<PathBuf> = per_dep
        .iter()
        .filter(|(_, builds)| builds.len() == 1)
        .map(|(_, builds)| anchor_of(&builds[0]))
        .collect();

    let mut externs = Vec::with_capacity(case.deps.len());
    let mut search_dirs = scan_dirs;
    for (dep, builds) in &per_dep {
        let rlib = if builds.len() == 1 {
            builds[0].clone()
        } else {
            choose_build(dep.krate, builds, &anchors)?
        };
        // A `--extern` file's folder is searched too, so the crate's own dependencies —
        // which rustc picks by the hashes the file's metadata records — resolve exactly.
        if dep.path.is_some() {
            if let Some(parent) = rlib.parent() {
                search_dirs.insert(parent.to_path_buf());
            }
        }
        // `--emit=metadata` resolves dependencies by their `.rmeta` (the `.rlib` may
        // be a pipelined metadata stub rustc rejects), as `cargo check` does; fall
        // back to the `.rlib` when no `.rmeta` sits beside it.
        let rmeta = rlib.with_extension("rmeta");
        let artifact = if rmeta.is_file() { rmeta } else { rlib.clone() };
        externs.push(format!("{}={}", dep.alias, artifact.display()));
    }

    let out_dir = scratch_dir(case.name)?;
    let mut cmd = Command::new(&rustc);
    cmd.arg("-") // read the crate root from stdin
        .arg("--edition")
        .arg(case.edition.unwrap_or(DEFAULT_EDITION))
        .arg("--crate-type")
        .arg("lib")
        .arg("--crate-name")
        .arg("subcrate_check_case")
        .arg("--error-format=json")
        .arg("--emit=metadata") // type-check only: errors and warnings, no codegen
        .arg("--out-dir")
        .arg(&out_dir);
    for dir in &search_dirs {
        let mut l = OsString::from("dependency=");
        l.push(dir);
        cmd.arg("-L").arg(l);
    }
    for ext in &externs {
        cmd.arg("--extern").arg(ext);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch `{}`: {}", to_lossy(&rustc), e))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(case.body.as_bytes())
            .map_err(|e| format!("failed to send the case source to rustc: {}", e))?;
        // Dropping `stdin` closes the pipe so rustc sees EOF.
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to run rustc: {}", e))?;
    let _ = std::fs::remove_dir_all(&out_dir);

    let stderr = String::from_utf8_lossy(&output.stderr);

    let expect = subcrate_core::UiExpectations {
        should_errors: owned_opts(case.expect.should_errors),
        should_warns: owned_opts(case.expect.should_warns),
        should_spanned: owned_strs(case.expect.should_spanned),
        should_not_errors: owned_strs(case.expect.should_not_errors),
        should_not_warns: owned_strs(case.expect.should_not_warns),
        should_not_spanned: owned_strs(case.expect.should_not_spanned),
        error_count: case.expect.error_count,
        warn_count: case.expect.warn_count,
    };

    let result = crate::build::ui_check_from_json(output.status.success(), &stderr, &expect);
    // If the case failed its check, diagnose the environment problem that `resolve_dep`
    // cannot prevent: a dependency compiled by another toolchain is an incompatible
    // build, not a failed assertion. `resolve_dep` keeps the directly-linked `--extern`
    // on this toolchain, but a *transitive* dependency reached through the shared `-L`
    // path can still be a foreign build (rustc picks it by crate hash, which can collide
    // across toolchains). Replace the opaque "expectation not met" with guidance. Only
    // on failure, so a passing case whose source merely mentions `E0514` is untouched.
    if result.is_err() && is_toolchain_mismatch(&stderr) {
        return Err(format!(
            "a dependency was compiled by a different toolchain than the one running this \
             test (rustc reported an incompatible-version error, E0514/E0519). This happens \
             when several toolchains share one target directory. Give each toolchain its own \
             target directory (set `CARGO_TARGET_DIR`), or `cargo clean` and rebuild with the \
             current one.\n\n{}",
            stderr.trim()
        ));
    }
    result
}

/// Whether rustc's JSON output reports a crate built by an incompatible toolchain
/// (`E0514`, or `E0519` for an incompatible `-C metadata`/feature set). Matches the
/// JSON `"code"` field — not a bare `E0514` substring, which a case's own source text
/// could contain — plus the rendered phrase as a fallback for non-JSON output.
fn is_toolchain_mismatch(stderr: &str) -> bool {
    stderr.contains(r#""code":"E0514""#)
        || stderr.contains(r#""code":"E0519""#)
        || stderr.contains("compiled by an incompatible version of rustc")
}

/// Each crate name (as in `lib<crate>-<hash>.rlib`) mapped to *every* artifact found
/// for it (deduplicated), from which [`resolve_dep`] picks the current toolchain's
/// newest build.
type ArtifactIndex = BTreeMap<String, Vec<PathBuf>>;

/// The compiled crates available to a case and the directories to search for their
/// own dependencies (`-L dependency=…`), gathered from the running test crate's own
/// build output. Returns a map from crate name (as in `lib<crate>-<hash>.rlib`) to
/// *every* artifact found for it, so [`resolve_dep`] can pick the one built by the
/// current toolchain.
///
/// It scans the `deps` and `build` directories under the profile root
/// (`target/<profile>`): a stable toolchain puts a crate's file in
/// `deps/lib<crate>-<hash>.rlib`, a recent nightly under `build/<pkg>/<hash>/out/`.
/// It deliberately avoids `subcrate-owner-deps/` (the build helper's private nested
/// target), so only the crates this test crate actually links are seen.
fn artifacts() -> Result<(ArtifactIndex, BTreeSet<PathBuf>), String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("could not locate the test binary: {}", e))?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| "the test binary has no parent directory".to_string())?;
    let root = profile_root(exe_dir);

    let mut rlibs: ArtifactIndex = BTreeMap::new();
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    // `deps` and `build` can both hold a build of the same crate; merging keeps them
    // all as candidates. `resolve_dep` then filters by toolchain and takes the newest,
    // so having several is fine rather than ambiguous — it never has to guess blindly.
    for sub in ["deps", "build"] {
        let base = root.join(sub);
        if !base.is_dir() {
            continue;
        }
        let (found, found_dirs) = crate::build::scan_build_artifacts_grouped(&base);
        for (name, paths) in found {
            rlibs.entry(name).or_default().extend(paths);
        }
        dirs.extend(found_dirs);
    }
    // Guard against the same path landing in the list twice (e.g. a directory reachable
    // from both scans), which would otherwise skew the newest-of selection and `-L`.
    for paths in rlibs.values_mut() {
        paths.sort();
        paths.dedup();
    }
    Ok((rlibs, dirs))
}

/// The builds of one external dependency left for the current toolchain — *all* of
/// them, not one chosen here.
///
/// `candidates` is every `lib<krate>-<hash>.rlib` found for the crate. When the
/// compiler `version` is known, builds made by a *different* toolchain are dropped
/// (see [`artifact_built_by`]); otherwise rustc might be handed another toolchain's
/// rlib and reject it with `E0514`. A candidate that cannot be read is kept — better
/// to try it than to discard the only copy. It is an error when *nothing* is left: the
/// crate is not a dependency at all, or every build is another toolchain's. Which of
/// several surviving builds to link is decided by [`choose_build`], not here.
fn toolchain_builds(
    krate: &str,
    candidates: &ArtifactIndex,
    version: Option<&str>,
) -> Result<Vec<PathBuf>, String> {
    let found: &[PathBuf] = candidates.get(krate).map(Vec::as_slice).unwrap_or(&[]);
    if found.is_empty() {
        return Err(format!(
            "could not find a compiled `{krate}` among this test crate's build artifacts. \
             A `#[subcrate(::{krate}, should_error)]` dependency has to be a dependency of this \
             crate too — add `{krate}` under `[dependencies]` or `[dev-dependencies]`, and \
             refer to it by its real crate name (a Cargo rename is not resolved here).",
            krate = krate,
        ));
    }

    let matching: Vec<PathBuf> = match version {
        Some(version) => found
            .iter()
            .filter(|rlib| artifact_built_by(rlib, version).unwrap_or(true))
            .cloned()
            .collect(),
        None => found.to_vec(),
    };

    if matching.is_empty() {
        return Err(format!(
            "every compiled `{krate}` among this test crate's build artifacts ({n} found) was built \
             by a different toolchain than the one running this test. Build the dependency with \
             this toolchain, or give each toolchain its own target directory (set \
             `CARGO_TARGET_DIR`).",
            krate = krate,
            n = found.len(),
        ));
    }
    Ok(matching)
}

/// Picks which of `builds` (all for this toolchain) to link. One build needs no
/// choice. Several arise when Cargo built the crate more than once in one run — host
/// and target (issue #10), or different features — and the one to link is the build an
/// `anchor` records linking: for each build, its `-<hash>` is searched for in the
/// anchor files (the metadata of crates built once that the case also links). Errors,
/// rather than guessing, when the anchors do not single out one build.
fn choose_build(krate: &str, builds: &[PathBuf], anchors: &[PathBuf]) -> Result<PathBuf, String> {
    if let [only] = builds {
        return Ok(only.clone());
    }
    if let Some(rlib) =
        crate::build::select_by_anchor(builds, anchors, |p| crate::build::artifact_hash(p))
    {
        return Ok(rlib.clone());
    }
    Err(format!(
        "the dependency `{krate}` was built more than once for this toolchain ({n} builds) — most \
         often once for the target and once on the host, for a proc-macro or a build script — and \
         no other crate this case links identifies which build it needs, so the choice is \
         ambiguous. Also name a crate that itself depends on `{krate}` (for example one whose \
         values you pass to it) so the right build can be matched, or build `{krate}` only once \
         (give each toolchain its own target directory, or build for an explicit `--target`).",
        krate = krate,
        n = builds.len(),
    ))
}

/// The anchor file for a build: the sibling `.rmeta` when it exists (it records the
/// crate's own dependencies, each with the `-<hash>` of the build it was linked
/// against), else the `.rlib` itself.
fn anchor_of(rlib: &Path) -> PathBuf {
    let rmeta = rlib.with_extension("rmeta");
    if rmeta.is_file() {
        rmeta
    } else {
        rlib.to_path_buf()
    }
}

/// The running compiler's version string (`$RUSTC --version`), e.g.
/// `rustc 1.100.0 (hash date)`. rustc writes exactly this into every `.rmeta`/`.rlib`
/// it produces, so it is how [`artifact_built_by`] tells one toolchain's artifacts
/// from another's. `None` if `rustc --version` could not be run or printed nothing.
fn rustc_version_string(rustc: &OsString) -> Option<String> {
    let output = Command::new(rustc).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if version.is_empty() {
        None
    } else {
        Some(version)
    }
}

/// Whether the artifact at `rlib` was built by the compiler whose `--version` string
/// is `version`, found by looking for that string (which rustc embeds near the front
/// of the metadata) in the file's bytes. Reads the sibling `.rmeta` when present (it
/// is smaller and carries the string at the very front), else the `.rlib`. `None` if
/// the file could not be read, so the caller can keep the candidate rather than drop
/// it on a read error.
fn artifact_built_by(rlib: &Path, version: &str) -> Option<bool> {
    let rmeta = rlib.with_extension("rmeta");
    let file = if rmeta.is_file() {
        rmeta
    } else {
        rlib.to_path_buf()
    };
    // The string sits within the first hundreds of bytes of the metadata; a 1 MiB cap
    // is ample while bounding the read of a large `.rlib`.
    let bytes = read_head(&file, 1 << 20)?;
    let needle = version.as_bytes();
    Some(!needle.is_empty() && bytes.windows(needle.len()).any(|w| w == needle))
}

/// Reads up to `cap` bytes from the start of `path`. `None` on an I/O error.
fn read_head(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Finds the profile root (`target/<profile>`) above the test binary: the parent of
/// the nearest ancestor named `deps` or `build`. The binary sits in `deps/` on a
/// stable toolchain and in `build/<pkg>/<hash>/out/` on a recent nightly (which may
/// have no `deps/` directory at all), so keying on either covers both.
fn profile_root(exe_dir: &Path) -> PathBuf {
    let mut cur = Some(exe_dir);
    while let Some(dir) = cur {
        if matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("deps") | Some("build")
        ) {
            if let Some(parent) = dir.parent() {
                return parent.to_path_buf();
            }
        }
        cur = dir.parent();
    }
    exe_dir.to_path_buf()
}

/// A unique, writable scratch directory for one case's `--emit=metadata` output.
fn scratch_dir(name: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!(
        "subcrate-ui-{}-{}",
        std::process::id(),
        sanitize(name)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "could not create a scratch directory ({}): {}",
            dir.display(),
            e
        )
    })?;
    Ok(dir)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn owned_opts(opts: &[Option<&str>]) -> Vec<Option<String>> {
    opts.iter().map(|o| o.map(|s| s.to_string())).collect()
}

fn owned_strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn to_lossy(s: &OsString) -> String {
    s.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A fresh, unique scratch directory for one test.
    fn tmp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("subcrate-ui-resolve-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes a `lib<name>-<hash>.rlib` whose bytes embed `version` (padded front and
    /// back, as a real artifact has the string in the middle), and returns its path.
    fn make_rlib(dir: &Path, name: &str, hash: &str, version: &str) -> PathBuf {
        let path = dir.join(format!("lib{}-{}.rlib", name, hash));
        let mut bytes = b"rust\0\0\0some-prefix".to_vec();
        bytes.extend_from_slice(version.as_bytes());
        bytes.extend_from_slice(b"trailing-bytes\0\0");
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    /// Writes a `.rmeta` beside `rlib` embedding `version`.
    fn add_rmeta(rlib: &Path, version: &str) {
        let mut bytes = b"rust\0\0\0".to_vec();
        bytes.extend_from_slice(version.as_bytes());
        std::fs::write(rlib.with_extension("rmeta"), &bytes).unwrap();
    }

    fn one(name: &str, paths: Vec<PathBuf>) -> ArtifactIndex {
        let mut m = BTreeMap::new();
        m.insert(name.to_string(), paths);
        m
    }

    #[test]
    fn artifact_built_by_reads_the_embedded_version() {
        let dir = tmp_dir();
        let rlib = make_rlib(&dir, "foo", "a1b2", "rustc 1.50.0 (abc 2020)");
        assert_eq!(
            artifact_built_by(&rlib, "rustc 1.50.0 (abc 2020)"),
            Some(true)
        );
        assert_eq!(
            artifact_built_by(&rlib, "rustc 1.51.0 (def 2021)"),
            Some(false)
        );
        // A file that cannot be read is `None`, so the caller keeps the candidate.
        assert_eq!(artifact_built_by(&dir.join("absent.rlib"), "x"), None);
    }

    #[test]
    fn artifact_built_by_prefers_the_rmeta_sibling() {
        let dir = tmp_dir();
        // The `.rlib` claims one version, the `.rmeta` beside it another; the rmeta
        // (what rustc actually resolves with) wins.
        let rlib = make_rlib(&dir, "bar", "c3d4", "rustc 9.9.9 (rlib 2099)");
        add_rmeta(&rlib, "rustc 1.50.0 (abc 2020)");
        assert_eq!(
            artifact_built_by(&rlib, "rustc 1.50.0 (abc 2020)"),
            Some(true)
        );
        assert_eq!(
            artifact_built_by(&rlib, "rustc 9.9.9 (rlib 2099)"),
            Some(false)
        );
    }

    #[test]
    fn toolchain_builds_keeps_this_toolchains_build() {
        let dir = tmp_dir();
        let cur = "rustc 1.50.0 (abc 2020)";
        let other = "rustc 1.49.0 (xyz 2019)";
        let mine = make_rlib(&dir, "dep", "aaaa", cur);
        let theirs = make_rlib(&dir, "dep", "bbbb", other);
        let cands = one("dep", vec![theirs, mine.clone()]);
        assert_eq!(
            toolchain_builds("dep", &cands, Some(cur)).unwrap(),
            vec![mine]
        );
        // An unknown crate gets the "not a dependency" guidance.
        let err = toolchain_builds("absent", &cands, Some(cur)).unwrap_err();
        assert!(err.contains("could not find a compiled"), "{}", err);
    }

    #[test]
    fn toolchain_builds_errors_when_only_another_toolchain_is_present() {
        let dir = tmp_dir();
        let cur = "rustc 1.50.0 (abc 2020)";
        let theirs = make_rlib(&dir, "dep", "bbbb", "rustc 1.49.0 (xyz 2019)");
        let cands = one("dep", vec![theirs]);
        let err = toolchain_builds("dep", &cands, Some(cur)).unwrap_err();
        assert!(err.contains("different toolchain"), "{}", err);
    }

    #[test]
    fn toolchain_mismatch_is_detected_by_code_and_phrase() {
        // The JSON `code` field of an E0514/E0519 diagnostic.
        assert!(is_toolchain_mismatch(
            r#"{"code":{"code":"E0514"},"level":"error"}"#
        ));
        // The rendered phrase, for non-JSON output.
        assert!(is_toolchain_mismatch(
            "found crate `x` compiled by an incompatible version of rustc"
        ));
        // An ordinary diagnostic is not a toolchain mismatch.
        assert!(!is_toolchain_mismatch(
            r#"{"code":{"code":"E0308"},"level":"error","message":"mismatched types"}"#
        ));
        // A case whose *source* merely mentions E0514 (echoed in a diagnostic) is not a
        // mismatch: only the diagnostic's own `code` counts.
        assert!(!is_toolchain_mismatch(
            r#"{"code":{"code":"E0308"},"rendered":"error[E0308]\n3 | let s = \"E0514\";\n"}"#
        ));
    }

    #[test]
    fn toolchain_builds_keeps_every_build_for_this_toolchain() {
        let dir = tmp_dir();
        let cur = "rustc 1.50.0 (abc 2020)";
        let a = make_rlib(&dir, "dep", "aaaa", cur);
        let b = make_rlib(&dir, "dep", "cccc", cur);
        // Both of this toolchain's builds are kept — none is dropped by recency.
        let cands = one("dep", vec![a.clone(), b.clone()]);
        let mut got = toolchain_builds("dep", &cands, Some(cur)).unwrap();
        got.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(got, want);

        // A foreign build is dropped even when written later; only this toolchain's
        // build survives the filter.
        let dir2 = tmp_dir();
        let mine = make_rlib(&dir2, "dep", "aaaa", cur);
        let theirs = make_rlib(&dir2, "dep", "cccc", "rustc 1.49.0 (xyz 2019)");
        let cands = one("dep", vec![mine.clone(), theirs]);
        assert_eq!(
            toolchain_builds("dep", &cands, Some(cur)).unwrap(),
            vec![mine]
        );
    }

    #[test]
    fn choose_build_pins_an_ambiguous_dep_by_its_anchor() {
        let dir = tmp_dir();
        let cur = "rustc 1.50.0 (abc 2020)";
        // Two builds of `dep` for this toolchain: a host build and a target build.
        let host = make_rlib(&dir, "dep", "a1a1", cur);
        let target = make_rlib(&dir, "dep", "b2b2", cur);
        let builds = vec![host, target.clone()];
        // A single build needs no anchor.
        assert_eq!(
            choose_build("dep", std::slice::from_ref(&target), &[]).unwrap(),
            target
        );
        // An anchor whose metadata records linking the `b2b2` build selects it — not
        // whichever is newest.
        let anchor = dir.join("libleaf-h.rmeta");
        std::fs::write(&anchor, b"\0links dep-b2b2 here\0").unwrap();
        assert_eq!(choose_build("dep", &builds, &[anchor]).unwrap(), target);
        // With nothing to anchor the choice, the ambiguity is reported, not guessed.
        let err = choose_build("dep", &builds, &[]).unwrap_err();
        assert!(err.contains("more than once"), "{}", err);
    }
}
