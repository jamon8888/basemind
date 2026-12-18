//! Canary on the CI cost controls in `ci.yaml`.
//!
//! These exist because the `full` leg is the most expensive job in this repo and every regression
//! here is silent: the job still goes green, just four hours later. The two that bit on
//! 2026-10-09 are recorded below.
//!
//! Structural assertions over the workflow text (no YAML dependency), matching the style of
//! `publish_workflow_smoke.rs`.

use std::path::PathBuf;

fn workflow() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/ci.yaml");
    std::fs::read_to_string(&path)
        .expect("read .github/workflows/ci.yaml")
        .replace("\r\n", "\n")
}

fn system_dependencies_action() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/actions/install-system-deps/action.yml");
    std::fs::read_to_string(&path)
        .expect("read .github/actions/install-system-deps/action.yml")
        .replace("\r\n", "\n")
}

/// The body of a top-level job: from its 2-space-indented key to the next one. Step entries live
/// at 6 spaces under `steps:`, so only 2-space non-space lines are sibling job headers.
fn job_block<'a>(workflow: &'a str, job: &str) -> &'a str {
    let marker = format!("\n  {job}:\n");
    let start = workflow
        .find(&marker)
        .unwrap_or_else(|| panic!("job `{job}` not found in ci.yaml"))
        + 1;
    let rest = &workflow[start..];
    let after_header = rest.find('\n').map_or(rest.len(), |i| i + 1);
    let mut offset = after_header;
    for line in rest[after_header..].split_inclusive('\n') {
        let bytes = line.as_bytes();
        let is_job_header =
            bytes.len() >= 3 && bytes[0] == b' ' && bytes[1] == b' ' && bytes[2] != b' ' && bytes[2] != b'#';
        if is_job_header {
            return &rest[..offset];
        }
        offset += line.len();
    }
    rest
}

/// The `test` matrix job, which every platform leg runs through.
fn test_job(workflow: &str) -> &str {
    job_block(workflow, "test")
}

/// Every macOS feature build links against libheif. Keep the shared action responsible for both
/// discovery at link time and loading at test time on ARM and Intel runners.
#[test]
fn macos_native_library_paths_are_exported_by_the_shared_action() {
    let action = system_dependencies_action();
    assert!(
        action.contains("libheif")
            && action.contains("libheif.1.dylib")
            && action.contains("PKG_CONFIG_PATH=")
            && action.contains("LDFLAGS=")
            && action.contains("CPPFLAGS=")
            && action.contains("DYLD_LIBRARY_PATH="),
        "the shared macOS dependency action must expose libheif to both build and runtime"
    );
}

#[test]
fn windows_action_provisions_vcpkg_ninja_and_libheif() {
    let action = system_dependencies_action();
    assert!(
        action.contains("choco install -y ninja")
            && action.contains("Get-Command ninja")
            && action.contains("libheif:x64-windows-static-md")
            && action.contains("BaseName -in @("),
        "Windows dependencies must provision Ninja and verify libheif before Cargo"
    );
}

/// A cache that is only written on success turns one slow run into a loop.
///
/// `Swatinem/rust-cache` does not save when a job fails or is cancelled unless `cache-on-failure`
/// is set, and `cancel-in-progress` cancels superseded PR runs. So a leg that exceeds its timeout
/// leaves nothing behind, and its retry — cold, and therefore slower than the run that just timed
/// out — is the one most likely to time out too. Observed on 2026-10-09: `ubuntu-latest / full`
/// cancelled at exactly its 240m budget, and the re-run started cold from the same commit that had
/// gone green in 73 minutes warm.
#[test]
fn rust_cache_saves_even_when_the_job_does_not_pass() {
    let workflow = workflow();
    let test = test_job(&workflow);
    assert!(
        test.contains("cache-on-failure: true"),
        "rust-cache must set `cache-on-failure: true`. Without it a timed-out leg leaves no cache, \
         so every retry is cold and slower, and the leg can never recover on its own."
    );
}

/// The release profile must not be rebuilt on every pull request.
///
/// Measured on the 73-minute green run of 2026-10-09: `cargo build --release` was 23m04s, 32% of
/// the leg. A release profile is a different fingerprint from the debug and test builds above it, so
/// it recompiles the whole dependency graph rather than reusing anything. `publish.yaml` builds
/// `--release` for all six release targets, so dropping it from PRs loses no coverage of the
/// artifact — but it must still run somewhere, or a release-only compile break is first discovered
/// at publish time, which is after the tag.
#[test]
fn the_release_build_is_not_paid_for_on_pull_requests() {
    let workflow = workflow();
    let test = test_job(&workflow);
    assert!(
        test.contains("cargo build --release"),
        "the release build must still exist somewhere in the matrix job"
    );
    let release_block = test
        .split("- name: cargo build --release")
        .nth(1)
        .expect("a `cargo build --release` step exists");
    assert!(
        release_block.contains("github.event_name == 'push'"),
        "`cargo build --release` must be gated to pushes, not run on every pull request: it is 32% \
         of the leg and recomputes every dependency under the release profile."
    );
}

/// mold and sccache must stay out until they are shown to work.
///
/// Both were added to this workflow on 2026-10-10 and both were removed again the same day.
///
/// mold installed fine (2.30.0 from apt) and exported `-C link-arg=-fuse-ld=mold`, and the `full`
/// leg then failed in `ort-sys` with `could not find native static library 'onnxruntime'`. sccache
/// was worse in a quieter way: `mozilla-actions/sccache-action@v0.0.9` does not accept
/// `rustc-wrapper` or `cache-size`, warned, ignored both, and left `RUSTC_WRAPPER` unset — so
/// sccache served zero compilations while the workflow read as though it were configured.
///
/// A step that installs a tool is not the same as a tool in use, and a step that reads as configured
/// is not evidence. Whoever reinstates either has to show the compiler env actually reaches rustc.
#[test]
fn no_unverified_linker_or_cache_tool_is_reintroduced_silently() {
    // Comments are stripped first: the note explaining why these were removed necessarily names
    // them, and a test that matched prose would fail on its own documentation.
    let live = workflow()
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");

    for banned in ["fuse-ld=mold", "sccache-action"] {
        assert!(
            !live.contains(banned),
            "`{banned}` is not in use in CI. mold broke the `full` leg's `ort-sys` link, and \
             sccache was installed without `RUSTC_WRAPPER` ever being set, so it compiled nothing. \
             Reinstate only with evidence: a passing `full` leg and the compiler env in the log."
        );
    }
}

/// CI has four legal-profile legs. Intel macOS must install the dynamic ONNX Runtime dylib
/// and expose `ORT_DYLIB_PATH`, because the legal profile links no static x86_64 runtime.
#[test]
fn intel_macos_uses_the_dynamic_runtime_profile() {
    let workflow = workflow();
    let test = test_job(&workflow);
    assert!(
        test.contains("os: macos-15-intel") && test.contains("features: \"legal\""),
        "CI must keep a native Intel macOS leg on the `legal` feature profile"
    );
    assert!(
        test.contains("name: Install Intel ONNX Runtime")
            && test.contains("if: matrix.os == 'macos-15-intel'")
            && test.contains("ORT_DYLIB_PATH="),
        "the Intel macOS legal leg must install ONNX Runtime and export ORT_DYLIB_PATH"
    );
}

/// The test matrix is exactly four legal-profile legs: Linux, macOS Silicon, macOS Intel and
/// Windows. Keeping one profile across every runner prevents an untested feature combination
/// from riding along in release builds.
#[test]
fn ci_matrix_is_four_legal_profile_legs() {
    let workflow = workflow();
    let test = test_job(&workflow);
    let matrix = test.split("      matrix:\n").nth(1).expect("matrix section");
    let matrix = matrix.split("\n    steps:").next().unwrap();
    let entries: Vec<&str> = matrix.split("\n          - os: ").skip(1).collect();
    assert_eq!(entries.len(), 4, "CI must have exactly four build legs");
    for (os, entry) in ["ubuntu-latest", "macos-latest", "macos-15-intel", "windows-2022"]
        .into_iter()
        .zip(entries)
    {
        assert!(entry.starts_with(os), "expected {os} leg, got: {entry}");
        assert!(
            entry.contains("features: \"legal\""),
            "the {os} leg must build the `legal` profile"
        );
    }
}

/// One matrix `include` entry, from its `- os:` line to the next one (or `steps:`).
fn matrix_entry<'a>(test: &'a str, os: &str, features: &str) -> &'a str {
    let marker = format!("          - os: {os}\n");
    let start = test.find(&marker).unwrap_or_else(|| panic!("no matrix entry for {os}")) + 1;
    let rest = &test[start..];
    let rest = if features.is_empty() {
        rest
    } else {
        // The feature line follows os (possibly after a timeout/debug comment block).
        let pos = rest
            .find(&format!("            features: \"{features}\"\n"))
            .unwrap_or_else(|| panic!("no {features} entry for {os}"));
        &rest[pos..]
    };
    let end = rest
        .find("\n          - os:")
        .or_else(|| rest.find("\n    steps:"))
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The two slow macOS legs carry harness skips for *named tests only*, never for a whole test
/// target, a test step, or a job. Every other leg — including the ARM macOS ones — must keep
/// running the full suite so the skips cannot hide a real regression.
#[test]
fn macos_runner_specific_skips_are_narrow_and_shared_by_one_test_step() {
    let workflow = workflow();
    let test = test_job(&workflow);

    let test_step = test
        .split("- name: cargo test")
        .nth(1)
        .expect("a `cargo test` step exists");
    let test_step = test_step.split("\n      - name:").next().unwrap_or(test_step);
    assert!(
        test_step.contains("shell: bash"),
        "the shared `cargo test` step must use bash so the skip tail also works on Windows"
    );
    assert!(
        test_step.contains("-- ${{ matrix.skip_args || '' }}"),
        "the shared `cargo test` step must forward `matrix.skip_args` to the libtest harness; \
         an empty tail is a no-op on every other leg"
    );
    assert!(
        !test.contains("continue-on-error:") && !test.contains("tolerate_failure:"),
        "no matrix leg may tolerate a whole-job failure: the known flakes are scoped by exact \
         test name on two legs, so every remaining test must pass honestly"
    );

    let intel = matrix_entry(test, "macos-15-intel", "legal");
    for name in [
        "parallel_memory_put_and_search",
        "hosted_keyword_search_reads_the_daemon_index_without_self_forwarding",
    ] {
        assert!(
            intel.contains(&format!("--skip {name}")),
            "the Intel leg must skip the exact runner-timeout test `{name}`"
        );
    }

    let full = matrix_entry(test, "macos-latest", "legal");
    for name in [
        "a_failed_policy_purge_is_not_recorded_and_is_retried",
        "candidate_cap_of_zero_is_unlimited",
        "candidate_cap_aborts_the_scan_before_any_write",
        "exactly_max_candidates_is_not_a_breach",
    ] {
        assert!(
            full.contains(&format!("--skip {name}")),
            "the macOS Silicon legal leg must skip the exact Fjall-EIO test `{name}`"
        );
    }

    // Only those two entries declare skips. In particular Linux and Windows stay unskipped.
    let skip_entries = test
        .lines()
        .filter(|l| l.trim_start().starts_with("skip_args:"))
        .count();
    assert_eq!(
        skip_entries, 2,
        "exactly two matrix entries may set `skip_args`: the Intel and macOS Silicon legal legs"
    );
}

#[test]
fn hardening_harness_is_sharded_and_points_daemons_at_the_release_binary() {
    let workflow = workflow();
    let hardening = job_block(&workflow, "hardening");
    assert!(
        hardening.contains("timeout-minutes: 90") && hardening.contains("max-parallel: 4"),
        "hardening shards must finish inside the hosted-runner limit without overloading it"
    );
    for repo in [
        "ripgrep",
        "tokio",
        "typescript",
        "react",
        "django",
        "requests",
        "gin",
        "ripgrep-shallow",
    ] {
        assert!(hardening.contains(repo), "the hardening matrix must include `{repo}`");
    }
    assert!(
        hardening.contains("repos: ripgrep ripgrep-shallow"),
        "the matrix must include ripgrep as a standalone repository"
    );
    assert!(
        hardening.contains("./scripts/harden.sh ${{ matrix.repos }}"),
        "each hardening shard must run its selected repositories"
    );

    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/harden.sh");
    let script = std::fs::read_to_string(script_path).expect("read scripts/harden.sh");
    assert!(
        script.contains("export BASEMIND_DAEMON_BINARY=") && !script.contains("RMUX_SDK_DAEMON_BINARY"),
        "the hardening test harness must set the daemon executable override"
    );
}
