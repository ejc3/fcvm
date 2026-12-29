//! CI coverage invariants for `.github/workflows/ci.yml`.
//!
//! AGENTS.md makes stacked PRs the default: "All work goes in stacked PRs. Each
//! new PR should be based on the previous one, not main." A `pull_request:`
//! trigger's `branches:` filter is matched against the PR's **base** branch, so
//! `branches: [main]` skips every CI job for exactly the PRs the documented
//! workflow tells people to open.
//!
//! This is not hypothetical. On 2026-08-08, PR #752 (base `kernel-7.0.14`)
//! presented a check set with zero failures and was merged on that basis. Its
//! head sha had run `safety-check` and nothing else — `lint`, `packaging`,
//! `host`, `host-root` and `container` had never run at all. It carried three
//! rustfmt violations, which surfaced only once the change reached a PR whose
//! base *was* main. "No failing checks" and "the checks ran" are different
//! claims, and a base-branch filter is what pries them apart.

/// The shared hang guard, for its budget (`the_hang_guard_budget_is_under_the_runners_kill`).
#[allow(dead_code)]
#[path = "common/hang_guard.rs"]
mod hang_guard;

use serde_norway::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn workflow_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(".github/workflows")
        .join(name)
}

fn parse_workflow(name: &str) -> Value {
    let path = workflow_path(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_norway::from_str(&text)
        .unwrap_or_else(|e| panic!("{} is not valid YAML: {e}", path.display()))
}

/// Return the `on:` mapping.
///
/// YAML 1.1 resolves the bare word `on` to boolean true; YAML 1.2 keeps it a
/// string. Accept either spelling, but **fail** if neither is present rather
/// than returning an empty map — a check that cannot locate what it inspects
/// has no basis for passing.
fn triggers(workflow: &Value) -> &Value {
    workflow
        .get("on")
        .or_else(|| workflow.get(Value::Bool(true)))
        .expect("workflow has no `on:` block — cannot evaluate trigger coverage")
}

fn workflow_job<'a>(workflow: &'a Value, name: &str) -> &'a Value {
    workflow
        .get("jobs")
        .and_then(|jobs| jobs.get(name))
        .unwrap_or_else(|| panic!("workflow has no `{name}` job"))
}

#[test]
fn daily_benchmarks_require_results_from_the_container_target_mount() {
    let daily = parse_workflow("weekly.yml");
    let steps = workflow_job(&daily, "benchmarks")["steps"]
        .as_sequence()
        .expect("benchmark steps");
    let upload = steps
        .iter()
        .find(|step| {
            step["uses"]
                .as_str()
                .is_some_and(|action| action.starts_with("actions/upload-artifact@"))
        })
        .expect("benchmark result upload");
    assert_eq!(
        upload["with"]["path"].as_str(),
        Some("${{ steps.container_target.outputs.dir }}/criterion/"),
        "upload the target directory mounted by container-bench"
    );
    let locate = steps
        .iter()
        .find(|step| step["id"].as_str() == Some("container_target"))
        .expect("a step that names the classified container target mount");
    let run = locate["run"].as_str().expect("locate step runs a command");
    assert!(
        run.contains("/tmp/fcvm-container-target-ci-") && run.contains("scripts/ci-trust-class.sh"),
        "the upload path must follow the Makefile's CONTAINER_TARGET_DIR: {run}"
    );
    assert_eq!(
        upload["with"]["if-no-files-found"].as_str(),
        Some("error"),
        "a daily benchmark with no saved results must fail"
    );
}

/// A base-branch filter on `pull_request` silently excludes stacked PRs.
/// A run on main must be allowed to finish.
///
/// With `cancel-in-progress: true` for every event, each merge to main cancelled the run
/// still testing the previous one. Merges landed faster than the self-hosted matrix runs,
/// so main went hours with no completed host or container job, and a broken merge could
/// only be found on someone's next pull request.
#[test]
fn main_runs_are_not_cancelled_by_the_next_merge() {
    let ci = parse_workflow("ci.yml");
    let cancel = ci
        .get("concurrency")
        .and_then(|c| c.get("cancel-in-progress"))
        .expect("ci.yml has no `concurrency.cancel-in-progress`");
    let expr = cancel.as_str().unwrap_or_else(|| {
        panic!("`cancel-in-progress` is {cancel:?}: a constant cancels or keeps every event alike")
    });
    let compact: String = expr.chars().filter(|c| !c.is_whitespace()).collect();
    assert_eq!(
        compact, "${{github.event_name=='pull_request'}}",
        "`cancel-in-progress` must cancel superseded pull request runs only, never a run on main"
    );
}

/// A Build Runner AMI run whose job is skipped must stay out of the builds' concurrency group.
///
/// Build Runner AMI starts after every finished Build Kernels run, and a run whose only job
/// is skipped still enters its workflow-level group. On 2026-11-24 such a run cancelled an
/// image build 44 minutes in: nothing was published and the builder was left running. Among
/// runs that do build, the newest must still win (it carries the newest content, and the
/// approval prompt then belongs to the newest commit), so `cancel-in-progress` stays true
/// and the group is shared only when the job's own `if:` holds. The group repeats that
/// condition, and this test fails when the two differ.
#[test]
fn a_skipped_image_run_stays_out_of_the_builds_concurrency_group() {
    let workflow = parse_workflow("build-runner-ami.yml");
    let compact = |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
    let job = workflow_job(&workflow, "build-ami");
    let condition = compact(job["if"].as_str().expect("build-ami has an `if:`"));
    let concurrency = workflow
        .get("concurrency")
        .expect("build-runner-ami.yml has no `concurrency`");
    assert_eq!(
        concurrency
            .get("cancel-in-progress")
            .and_then(Value::as_bool),
        Some(true),
        "among runs that build, the newest must cancel an older one"
    );
    assert_eq!(
        compact(concurrency["group"].as_str().unwrap()),
        format!(
            "${{{{({condition})&&format('{{0}}-{{1}}',github.workflow,github.ref)\
             ||format('{{0}}-skipped-{{1}}',github.workflow,github.run_id)}}}}"
        ),
        "the group must be the shared one exactly when build-ami's `if:` holds, and one of \
         the run's own otherwise"
    );
    assert!(
        job.get("concurrency").is_none(),
        "a job-level group would let the two legs of one run cancel each other"
    );
}

/// Marking a draft ready must start a CI run.
///
/// With the default `pull_request` types a ready flip fires no event, so a PR whose
/// draft runs were cancelled, superseded or never started reached review with no
/// checks for its head. Listing `ready_for_review` replaces the default set, so the
/// defaults must be listed alongside it or pushes and reopens would run nothing.
#[test]
fn marking_a_draft_ready_starts_ci() {
    let ci = parse_workflow("ci.yml");
    let types: Vec<String> = triggers(&ci)
        .get("pull_request")
        .and_then(|p| p.get("types"))
        .and_then(Value::as_sequence)
        .map(|l| {
            l.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for needed in ["opened", "synchronize", "reopened", "ready_for_review"] {
        assert!(
            types.iter().any(|t| t == needed),
            "ci.yml `pull_request` types are {types:?}; `{needed}` is missing, so that \
             event starts no CI run"
        );
    }
}

#[test]
fn ci_runs_on_pull_requests_regardless_of_base_branch() {
    let ci = parse_workflow("ci.yml");
    let pull_request = triggers(&ci)
        .get("pull_request")
        .expect("ci.yml has no `pull_request:` trigger — PRs would get no CI at all");

    // A bare `pull_request:` (null) means "every PR", which is what we want.
    if pull_request.is_null() {
        return;
    }

    let mapping = pull_request
        .as_mapping()
        .expect("`pull_request:` is neither null nor a mapping — unexpected shape");

    for key in ["branches", "branches-ignore"] {
        assert!(
            !mapping.contains_key(Value::from(key)),
            "ci.yml restricts `pull_request` with `{key}:`, which is matched against the PR's \
             BASE branch. AGENTS.md makes stacked PRs the default, so this skips lint/host/\
             container for every stacked PR while still reporting a check set with no failures. \
             Remove the filter; use per-job `if:` conditions if some job must be narrowed."
        );
    }
}

/// Every job a merge depends on must exist here AND still gate `Summary`.
///
/// Guards the other half of the same failure: keeping the trigger open but
/// letting a gating job drift out of the gate. Checking only "the job is
/// defined in this file" is too weak — a refactor can leave `fc-mock` defined
/// while dropping it from `summary.needs`, at which point Summary no longer
/// even waits for it.
///
/// Membership in `summary.needs` is necessary but NOT sufficient: `needs` only
/// makes Summary *wait*, and with `if: !cancelled()` Summary then reports its own
/// result regardless of theirs. `summary_fails_when_a_gating_job_fails` below
/// covers the second half.
/// Skipping draft PRs is only safe if marking one ready re-triggers CI.
///
/// `pull_request` defaults to opened, synchronize, reopened. `ready_for_review`
/// is NOT in that set, so a workflow that skips drafts without adding it leaves
/// a PR that was drafted and then marked ready sitting with no checks, forever,
/// and GitHub renders that as nothing failing. It is the same green-by-absence
/// hole this file already pins for `branches:` and `paths-ignore:`: a check set
/// that cannot fail because it never ran.
#[test]
fn skipping_drafts_requires_ready_for_review() {
    let ci = parse_workflow("ci.yml");
    let text = std::fs::read_to_string(workflow_path("ci.yml")).expect("ci.yml must be readable");

    // Does anything in this workflow branch on the draft flag?
    let skips_drafts = text.contains("pull_request.draft");
    if !skips_drafts {
        return;
    }

    let pull_request = triggers(&ci)
        .get("pull_request")
        .expect("ci.yml has no `pull_request:` trigger");
    let types = pull_request
        .get("types")
        .and_then(Value::as_sequence)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    assert!(
        types.iter().any(|t| t == "ready_for_review"),
        "ci.yml skips draft PRs but its `pull_request` types are {types:?}. Without \
         `ready_for_review`, marking a draft ready fires no event, so the PR keeps \
         zero checks and reads as green. Add it, or stop skipping drafts."
    );

    // The default types are implicit only when `types:` is absent. Once it is
    // present, every needed event must be listed or it is silently dropped.
    for needed in ["opened", "synchronize", "reopened"] {
        assert!(
            types.iter().any(|t| t == needed),
            "ci.yml pins `pull_request` types to {types:?}, which drops `{needed}`. \
             Listing types replaces the default set rather than extending it, so a \
             {needed} event would now run nothing."
        );
    }
}

/// The scope logic the `changes` job runs: its `run:` steps, plus every repository
/// script a step invokes as `bash scripts/<name>`. The path classifier lives in
/// `scripts/ci-pr-scope.sh`.
fn changes_scripts() -> String {
    let ci = parse_workflow("ci.yml");
    let steps = ci
        .get("jobs")
        .and_then(|j| j.get("changes"))
        .and_then(|c| c.get("steps"))
        .and_then(Value::as_sequence)
        .expect("the `changes` job has no steps");
    let mut out = Vec::new();
    for run in steps
        .iter()
        .filter_map(|s| s.get("run").and_then(Value::as_str))
    {
        out.push(run.to_string());
        for word in run.split_whitespace() {
            if word.starts_with("scripts/") && word.ends_with(".sh") {
                let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(word);
                out.push(
                    std::fs::read_to_string(&path)
                        .unwrap_or_else(|e| panic!("`changes` runs {word}, unreadable: {e}")),
                );
            }
        }
    }
    out.join("\n")
}

/// Excluding a path from the expensive matrix must ROUTE it, not silence it.
///
/// bench/** no longer sets `code`, because the self-hosted matrix does not
/// exercise the benchmark harness. That is only safe while some job still runs
/// for a bench-only PR. Otherwise such a PR gets Summary and actionlint alone,
/// its four test files never execute, and the result reads as green because
/// nothing that could fail was scheduled. That is the same hole this file pins
/// for `branches:` and `paths-ignore:`.
///
/// Measured when this was written: `grep -c "bench/" ci.yml` was 0 while
/// bench/chromium held 262 passing tests, including the MakefileBenchGraph
/// structural pin AGENTS.md relies on.
#[test]
fn a_path_excluded_from_the_matrix_still_gets_a_check() {
    let ci = parse_workflow("ci.yml");
    let text = changes_scripts();

    // Only binding once bench is classified separately from code.
    if !text.contains("bench=true") {
        return;
    }

    let jobs = ci.get("jobs").expect("ci.yml has no jobs");
    let bench_job = jobs.get("bench-tests").expect(
        "ci.yml classifies bench/** out of `code` but has no `bench-tests` job, so a \
                 bench-only PR would run nothing that can fail",
    );

    let condition = bench_job
        .get("if")
        .and_then(Value::as_str)
        .expect("`bench-tests` has no `if:`; it must run exactly when bench changed");
    assert!(
        condition.contains("changes.outputs.bench"),
        "`bench-tests` does not gate on `changes.outputs.bench` ({condition:?}), so it either \
         never runs or always runs; neither routes a bench-only PR to the check that can fail"
    );

    let summary_needs = jobs
        .get("summary")
        .and_then(|s| s.get("needs"))
        .and_then(Value::as_sequence)
        .map(|l| l.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(
        summary_needs.contains(&"bench-tests"),
        "`summary` does not depend on `bench-tests` (needs = {summary_needs:?}), so a failing \
         bench suite would not fail the run's required check and would be advisory only"
    );
}

/// fleet/web changes run the fleet web suite, and it gates `Summary`.
///
/// fleet/web is TypeScript the VM matrix never builds. Without its own arm in
/// `changes` a page-only PR either ran the whole matrix and nothing that reads
/// the page, or (had it been classified as docs) nothing at all.
#[test]
fn fleet_web_changes_run_the_fleet_web_job() {
    let ci = parse_workflow("ci.yml");
    let text = changes_scripts();
    let web_arm = text
        .find("fleet/web/*) web=true")
        .expect("`changes` does not route fleet/web/* to `web`");
    let docs_arm = text
        .find("docs/*|*.md) ;;")
        .expect("`changes` lost its docs arm");
    assert!(
        web_arm < docs_arm,
        "the fleet/web arm must come before the docs arm, or fleet/web/README.md is a doc"
    );

    let jobs = ci.get("jobs").expect("ci.yml has no jobs");
    let job = jobs
        .get("fleet-web")
        .expect("ci.yml routes fleet/web to `web` but has no `fleet-web` job");
    let condition = job
        .get("if")
        .and_then(Value::as_str)
        .expect("`fleet-web` has no `if:`");
    assert!(
        condition.contains("needs.changes.outputs.web == 'true'"),
        "`fleet-web` does not gate on `changes.outputs.web` ({condition:?})"
    );
    let summary_needs = jobs
        .get("summary")
        .and_then(|s| s.get("needs"))
        .and_then(Value::as_sequence)
        .map(|l| l.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(
        summary_needs.contains(&"fleet-web"),
        "`summary` does not depend on `fleet-web`, so a failing page suite would not fail it"
    );
    // A change to ci.yml can break the fleet-web job itself, so it runs it.
    assert!(
        text.lines()
            .find(|l| l.trim_start().starts_with(".github/workflows/ci.yml)"))
            .is_some_and(|l| l.contains("web=true")),
        "a ci.yml-only change does not run `fleet-web`, so a broken fleet-web job merges green"
    );
    // Every fail-open branch opens the web gate too: each `emit true` that is not
    // the classifier's own verdict opens every gate.
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("emit true "))
    {
        assert!(
            line == "emit true \"$scope\" \"$code\" \"$bench\" \"$fleet\" \"$web\" \"$confine\" \"$docs\""
                || line.ends_with(" true true true true true true"),
            "a fail-open branch of `changes` leaves a gate closed: {line}"
        );
    }
}

/// What fleet/web's tests read outside fleet/web runs the fleet web suite too.
///
/// `mock/test/potato.test.ts` compares the mock with `fleet/core/tests/vectors/33_potato.json`
/// (through the fixture generated from it) and `fleet/PROTOCOL.md`. The potato host stack
/// changed both and landed with Fleet Web skipped, which left main's unit step red.
#[test]
fn fleet_web_runs_when_what_it_reads_changes() {
    let text = changes_scripts();
    let core_arm = text
        .lines()
        .find(|l| l.trim_start().starts_with("fleet/core/*)"))
        .expect("`changes` lost its fleet/core arm");
    assert!(
        core_arm.contains("web=true"),
        "a change under fleet/core (the vectors, the coordinator's view) does not run fleet-web: {core_arm}"
    );
    let protocol_arm = text
        .find("fleet/PROTOCOL.md) web=true")
        .expect("a fleet/PROTOCOL.md change does not run fleet-web");
    let catch_all = text
        .find("fleet/*|.github/workflows/fleet-coordinator-deploy.yml)")
        .expect("`changes` lost its fleet arm");
    assert!(
        protocol_arm < catch_all,
        "the PROTOCOL.md arm must come before the fleet/* arm that would swallow it"
    );
}

/// Tree-wide guards run on every pull request that runs CI, whatever paths it touches.
///
/// `NoHostIdentifiersInTree` scans every tracked file. It sat only in the path-filtered
/// `Bench Harness Tests` lane, so #2093 (scripts and workflows only) added a fixture that
/// tripped it and main went red. The `actionlint` job runs whenever CI runs at all, so the
/// guard has a step there.
#[test]
fn tree_wide_guards_run_on_every_pull_request() {
    let ci = parse_workflow("ci.yml");
    let job = ci
        .get("jobs")
        .and_then(|j| j.get("actionlint"))
        .expect("ci.yml has no `actionlint` job");
    let condition = job
        .get("if")
        .and_then(Value::as_str)
        .expect("`actionlint` has no `if:`");
    assert!(
        condition.contains("needs.changes.outputs.run == 'true'") && !condition.contains("outputs.code") && !condition.contains("outputs.bench"),
        "`actionlint` must run on every pull request that runs CI, not on a path filter ({condition:?})"
    );
    let steps = job
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`actionlint` has no steps");
    let guard = steps
        .iter()
        .filter_map(|s| s.get("run").and_then(Value::as_str))
        .find(|r| r.contains("NoHostIdentifiersInTree"))
        .expect("no step of the always-running `actionlint` job runs `NoHostIdentifiersInTree`: a pull request that touches no bench path skips the guard");
    assert!(
        guard.contains("unittest"),
        "the tree-wide guard step does not run the test: {guard:?}"
    );
}

/// A failing browser test leaves its Playwright trace (`trace: "retain-on-failure"` in
/// fleet/web/playwright.config.ts writes it under `test-results/`), and the job uploads it.
/// Without the upload the trace dies with the runner: #1348's seam failure on tile ec2:7
/// recurred on main (run 41359033435) and its trace was gone.
#[test]
fn fleet_web_uploads_the_playwright_traces_of_a_failed_run() {
    let ci = parse_workflow("ci.yml");
    let steps = workflow_job(&ci, "fleet-web")["steps"]
        .as_sequence()
        .expect("`fleet-web` has no steps");
    let browser = steps
        .iter()
        .position(|s| {
            s.get("run").and_then(Value::as_str) == Some("pnpm test:e2e:${{ matrix.shard }}")
        })
        .expect("`fleet-web` no longer runs its shard's browser tests");
    let upload = steps
        .iter()
        .position(|s| {
            s.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|u| u.starts_with("actions/upload-artifact@"))
                && s["with"]["path"]
                    .as_str()
                    .is_some_and(|p| p.lines().any(|l| l.trim() == "fleet/web/test-results"))
        })
        .expect("`fleet-web` uploads no fleet/web/test-results, so a failed run's trace is lost");
    assert!(upload > browser, "the upload runs before the browser tests");
    let cond = steps[upload]["if"].as_str().unwrap_or("");
    assert!(
        cond.contains("failure()") || cond.contains("always()"),
        "the upload runs only on success ({cond:?}): a failed run is the one whose trace matters"
    );
    let config = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fleet/web/playwright.config.ts"),
    )
    .expect("cannot read fleet/web/playwright.config.ts");
    assert!(
        config.contains(r#"trace: "retain-on-failure""#),
        "playwright.config.ts no longer keeps a failed test's trace"
    );
}

#[test]
fn gating_jobs_live_in_the_pull_request_workflow() {
    let ci = parse_workflow("ci.yml");
    triggers(&ci)
        .get("pull_request")
        .expect("ci.yml has no `pull_request:` trigger");

    let jobs = ci
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("ci.yml has no `jobs:` mapping");

    let needs: Vec<String> = jobs
        .get(Value::from("summary"))
        .and_then(|s| s.get("needs"))
        .and_then(Value::as_sequence)
        .expect("ci.yml `summary` job has no `needs:` list — nothing aggregates the gates")
        .iter()
        .map(|v| {
            v.as_str()
                .expect("a `summary.needs` entry is not a string")
                .to_string()
        })
        .collect();

    // The floor. Shrinking this set is a deliberate act that must be argued for
    // in review, not something a rename can do silently.
    for job in [
        "lint",
        "packaging",
        "fc-mock",
        "host",
        "host-root",
        "container",
    ] {
        assert!(
            jobs.contains_key(Value::from(job)),
            "ci.yml no longer defines the `{job}` job. If it moved to another workflow, that \
             workflow must also trigger on `pull_request` with no base-branch filter, or \
             stacked PRs lose the check while still reporting no failures."
        );
        assert!(
            needs.iter().any(|n| n == job),
            "`{job}` is defined but is no longer in `summary.needs`, so it no longer gates \
             anything: Summary can go green while it fails or never runs. Add it back, or \
             remove the gate deliberately and update this floor list in the same commit."
        );
    }

    // Anything Summary waits on must actually exist, or the gate is a no-op.
    for n in &needs {
        assert!(
            jobs.contains_key(Value::from(n.as_str())),
            "`summary.needs` lists `{n}`, which is not defined in ci.yml"
        );
    }
}

/// The step every self-hosted job that starts VMs runs before anything but its checkout and
/// the disk preflight: scripts/check-runner-kernel.py with no argument, or with
/// `--current-only`, which accepts fewer kernels. Its other arguments replace the kernel
/// release, the machine and the clock, so a step that passed one would not check the runner.
const RUNNER_KERNEL_CHECK: &str = "./scripts/check-runner-kernel.py";

/// Jobs on our runners that do not run the check, and why. Every other job that is not on
/// one of GitHub's runners (GITHUB_HOSTED) has to run it.
const NO_RUNNER_KERNEL_CHECK: &[(&str, &str, &str)] = &[
    // These three build the guest kernels a runner image needs before it can be built
    // (build-runner-ami.yml starts when they finish), so they have to run on the image the
    // new one replaces, however old. That ordering is the whole reason: they are not free
    // of VMs, since `fcvm setup` boots the Layer 2 setup VM in them when the runner has no
    // rootfs yet.
    ("kernels.yml", "build-default-kernel", "builds a kernel"),
    ("kernels.yml", "build-nested-kernel", "builds a kernel"),
    ("kernels.yml", "build-btrfs-kernel", "builds a kernel"),
    // The runner is these jobs' IPv6 vantage point on the fleet's public endpoints.
    ("fleet-prod-smoke.yml", "ipv6", "starts no VM"),
    ("fleet-viewer-smoke.yml", "ipv6", "starts no VM"),
    ("fleet-pages-smoke.yml", "ipv6", "starts no VM"),
    ("fleet-starts-smoke.yml", "ipv6", "starts no VM"),
    // Checks the runner's registration; it has no checkout to run a script from.
    ("runner-acceptance.yml", "accept", "starts no VM"),
];

/// The `runs-on` labels of GitHub's own runners that the workflows use. A job on any of
/// them never needs the check. Anything else is taken to run on a runner of ours: a label
/// list, an expression, or a label that is not here yet (which then costs one line here).
const GITHUB_HOSTED: &[&str] = &["ubuntu-latest", "ubuntu-24.04", "ubuntu-24.04-arm"];

enum Runner {
    /// One of GITHUB_HOSTED.
    GitHub,
    /// No `runs-on`: the job calls a workflow file of this repository, whose own jobs are
    /// read where that file is read.
    Caller(String),
    /// Everything else.
    Ours,
}

fn runner_of(job: &Value) -> Result<Runner, String> {
    match job.get("runs-on") {
        Some(Value::String(label)) if GITHUB_HOSTED.contains(&label.as_str()) => Ok(Runner::GitHub),
        Some(_) => Ok(Runner::Ours),
        None => job
            .get("uses")
            .and_then(Value::as_str)
            .and_then(|uses| uses.strip_prefix("./.github/workflows/"))
            .map(|file| Runner::Caller(file.to_string()))
            .ok_or_else(|| "it has no runs-on and calls no workflow of this repository".into()),
    }
}

/// Whether a step's `if` is one status function and the success of the step `id` and nothing
/// else: `always() && steps.<id>.outcome == 'success'`, with `failure()` or `!cancelled()`
/// in place of `always()`, bare or inside `${{ }}`. Any other spelling (an `||`, a negation,
/// parentheses, a third term) is not read, so it does not count as naming the outcome.
fn requires_success_of(condition: &str, id: &str) -> bool {
    let inner = condition.trim();
    let inner = inner
        .strip_prefix("${{")
        .and_then(|rest| rest.strip_suffix("}}"))
        .unwrap_or(inner);
    let words: Vec<&str> = inner.split_whitespace().collect();
    matches!(
        words.as_slice(),
        [status, "&&", outcome, "==", "'success'"]
            if ["always()", "failure()", "!cancelled()"].contains(status)
                && *outcome == format!("steps.{id}.outcome")
    )
}

/// Whether an `if` calls a status function (`always`, `failure`, `cancelled`, `success`), in
/// any letter case and with any whitespace before the parenthesis. GitHub's documentation of
/// expressions says neither whether function names are case sensitive nor whether a space may
/// stand there, so both are taken as possible: reading too many conditions as running after
/// a failure only asks for a gate that was not needed.
fn has_status_function(condition: &str) -> bool {
    let squeezed: String = condition
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    ["always(", "failure(", "cancelled(", "success("]
        .iter()
        .any(|call| squeezed.contains(call))
}

/// A step's `if`, as written. Empty when it has none or it is not a string.
fn condition_of(step: &Value) -> &str {
    step.get("if").and_then(Value::as_str).unwrap_or_default()
}

/// Whether a step's commands name make, by any path.
fn runs_make(step: &Value) -> bool {
    step.get("run").and_then(Value::as_str).is_some_and(|run| {
        run.split_whitespace()
            .any(|word| word.rsplit('/').next() == Some("make"))
    })
}

/// Steps a checked job may run before its checkout: they repair what an earlier job left in
/// the workspace. Nothing else has a reason to run before the kernel check. The list is by
/// name; a listed step that calls an action or runs make is refused all the same.
const BEFORE_CHECKOUT: &[&str] = &[
    "Fix workspace permissions (pre-checkout)",
    "Clean workspace (pre-checkout)",
];

/// Steps a checked job may run after a failed kernel check without naming the outcome of a
/// step that did not: they record or clean up the runner's state and start nothing.
const AFTER_A_FAILURE: &[&str] = &[
    "Stray microVM guard (post)",
    "Capture kernel logs",
    "Capture host load record",
    "Save disk I/O record",
    "Save VMM logs",
    "Upload test logs",
    "Upload evidence",
    "Save cargo tools cache",
];

/// What is wrong with the runner kernel check of a job on a runner of ours, if anything.
/// `workflow_shell` is the workflow's own `defaults.run.shell`.
///
/// This is a lint over the workflow files of this repository, not a model of GitHub's
/// runner. What it does not see: what a composite action or a script called from a step
/// does; a step of BEFORE_CHECKOUT or AFTER_A_FAILURE whose commands change to start work
/// without naming make (the lists are by name); and a job-level `if`. An `if` that names a
/// step's outcome in any spelling but the one requires_success_of reads does not count.
/// Anything it cannot read as one of the shapes below is a finding.
fn runner_kernel_check_finding(job: &Value, workflow_shell: Option<&Value>) -> Option<String> {
    if job.get("continue-on-error").is_some() {
        return Some("the job sets continue-on-error".into());
    }
    // The step has to run on the runner itself, under the runner's default shell: in a job
    // container the script's interpreter and git are the image's, and a default shell is
    // one more thing between the step and its exit status.
    if job.get("container").is_some() {
        return Some("the job runs its steps in a container".into());
    }
    let job_shell = job
        .get("defaults")
        .and_then(|defaults| defaults.get("run"))
        .and_then(|run| run.get("shell"));
    if job_shell.or(workflow_shell).is_some() {
        return Some("a default shell is set for the job's steps".into());
    }
    let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
        return Some("it has no steps to read".into());
    };
    let run_of = |step: &Value| {
        step.get("run")
            .and_then(Value::as_str)
            .map(|run| run.trim().to_string())
    };
    let Some(checkout) = steps.iter().position(|step| {
        step.get("uses")
            .and_then(Value::as_str)
            .is_some_and(|uses| uses.starts_with("actions/checkout@"))
    }) else {
        return Some("it has no checkout to run the check from".into());
    };
    let Some(check) = steps
        .iter()
        .position(|step| run_of(step).is_some_and(|run| run.contains("check-runner-kernel")))
    else {
        return Some("it does not run the runner kernel check".into());
    };
    let step = &steps[check];
    let run = run_of(step).unwrap();
    if run != RUNNER_KERNEL_CHECK && run != format!("{RUNNER_KERNEL_CHECK} --current-only") {
        return Some(format!("the check step runs `{run}`"));
    }
    if step.get("working-directory").and_then(Value::as_str) != Some("fcvm") {
        return Some("the check step does not run in the checkout".into());
    }
    let extra: Vec<String> = step
        .as_mapping()
        .unwrap()
        .keys()
        .filter_map(Value::as_str)
        .filter(|key| !matches!(*key, "name" | "run" | "working-directory"))
        .map(str::to_string)
        .collect();
    if !extra.is_empty() {
        return Some(format!("the check step sets {}", extra.join(", ")));
    }
    if check < checkout {
        return Some("the check runs before the checkout".into());
    }
    if let Some(key) = ["if", "continue-on-error"]
        .iter()
        .find(|key| steps[checkout].get(**key).is_some())
    {
        return Some(format!("the checkout sets {key}"));
    }
    let populated = steps[checkout]
        .get("with")
        .and_then(|with| with.get("path"))
        .and_then(Value::as_str);
    if populated != Some("fcvm") {
        return Some("the checkout does not populate fcvm, where the check runs".into());
    }
    if let Some(early) = steps[..checkout].iter().find(|step| {
        !step
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| BEFORE_CHECKOUT.contains(&name))
    }) {
        return Some(format!(
            "a step that is not in BEFORE_CHECKOUT runs before the checkout: {early:?}"
        ));
    }
    if let Some(early) = steps[..checkout]
        .iter()
        .find(|step| step.get("uses").is_some() || runs_make(step))
    {
        return Some(format!(
            "a step before the checkout does more than repair the workspace: {early:?}"
        ));
    }
    let between = &steps[checkout + 1..check];
    if let Some(other) = between
        .iter()
        .find(|step| run_of(step).as_deref() != Some("./scripts/runner-disk-preflight.sh"))
    {
        return Some(format!(
            "a step other than the disk preflight runs before the check: {other:?}"
        ));
    }
    // A step whose `if` has a status function runs after a failed check too. Its `if` has to
    // be that function and the outcome of a step that cannot (a later step with an id and no
    // status function in an `if` of its own), in the one spelling requires_success_of reads,
    // or the step has to be one of AFTER_A_FAILURE and not run make.
    let after_a_failure = |step: &Value| has_status_function(condition_of(step));
    for step in &steps[check + 1..] {
        if !after_a_failure(step) {
            continue;
        }
        let gated = steps[check + 1..].iter().any(|earlier| {
            !after_a_failure(earlier)
                && earlier
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| requires_success_of(condition_of(step), id))
        });
        if gated {
            continue;
        }
        let name = step.get("name").and_then(Value::as_str).unwrap_or("?");
        if runs_make(step) || !AFTER_A_FAILURE.contains(&name) {
            return Some(format!("the step `{name}` can run after the check failed"));
        }
    }
    None
}

/// A runner that did not boot the image build-runner-ami.yml publishes, or booted one older
/// than the last host kernel change, fails tests in ways nothing in the job attributes to its
/// kernel: on a stock 6.14 kernel nine tests lost their namespace holder at its 5 s deadline
/// (#1563), and on the x86_64 host build without patch 0003 restored clones hung with a guest
/// soft lockup about once in several lanes (#2125). Every job on a runner of ours therefore runs
/// scripts/check-runner-kernel.py first, or is listed above with the reason it does not.
#[test]
fn hosted_jobs_pin_an_image_instead_of_ubuntu_latest() {
    // ubuntu-latest moved to 26.04 mid-PR, and a 26.04 image on some hosts came up with an
    // empty ubuntu.sources (actions/runner-images#15501), so a job's result depended on
    // which image it landed on.
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("runs-on:") && line.contains("ubuntu-latest") {
                found.push(format!("{}:{}", path.display(), n + 1));
            }
        }
    }
    assert!(found.is_empty(), "jobs on ubuntu-latest: {found:?}");
}

#[test]
fn every_self_hosted_job_checks_the_runner_kernel() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut checked = BTreeSet::new();
    let mut exempt = BTreeSet::new();
    let mut findings = Vec::new();
    let mut files = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        // GitHub reads both extensions.
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        files += 1;
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let workflow = parse_workflow(&file);
        let workflow_shell = workflow
            .get("defaults")
            .and_then(|defaults| defaults.get("run"))
            .and_then(|run| run.get("shell"));
        let jobs = workflow
            .get("jobs")
            .and_then(Value::as_mapping)
            .unwrap_or_else(|| panic!("{file} has no jobs"));
        for (name, job) in jobs {
            let name = name.as_str().unwrap();
            let runner = match runner_of(job) {
                Ok(runner) => runner,
                Err(finding) => {
                    findings.push(format!("{file}/{name}: {finding}"));
                    continue;
                }
            };
            match runner {
                Runner::GitHub => continue,
                Runner::Caller(called) => {
                    if !dir.join(&called).is_file() {
                        findings.push(format!(
                            "{file}/{name}: it calls {called}, which is not here"
                        ));
                    }
                    continue;
                }
                Runner::Ours => {}
            }
            if NO_RUNNER_KERNEL_CHECK
                .iter()
                .any(|(f, j, _)| *f == file && *j == name)
            {
                exempt.insert(format!("{file}/{name}"));
                continue;
            }
            match runner_kernel_check_finding(job, workflow_shell) {
                Some(finding) => findings.push(format!("{file}/{name}: {finding}")),
                None => {
                    checked.insert(format!("{file}/{name}"));
                }
            }
        }
    }
    assert!(files >= 10, "read only {files} workflow files in {dir:?}");
    assert!(findings.is_empty(), "{findings:#?}");
    let listed: BTreeSet<String> = NO_RUNNER_KERNEL_CHECK
        .iter()
        .map(|(file, job, _)| format!("{file}/{job}"))
        .collect();
    assert_eq!(
        exempt, listed,
        "an exemption names a job that is not on a runner of ours any more"
    );
    assert_eq!(
        checked.into_iter().collect::<Vec<_>>(),
        [
            "ci.yml/container",
            "ci.yml/host",
            "ci.yml/host-root",
            "teardown-evidence.yml/evidence",
            "weekly.yml/bench-vm",
            "weekly.yml/fuzz",
        ]
    );

    // A benchmark's numbers come from the build the checkout gives, never the one before it.
    let weekly = parse_workflow("weekly.yml");
    let bench_runs: Vec<&str> = workflow_job(&weekly, "bench-vm")["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(|step| step.get("run").and_then(Value::as_str))
        .map(str::trim)
        .filter(|run| run.contains("check-runner-kernel"))
        .collect();
    assert_eq!(
        bench_runs,
        ["./scripts/check-runner-kernel.py --current-only"]
    );

    // The script's own tests run in the job every pull request that runs CI gets.
    let ci = parse_workflow("ci.yml");
    assert!(
        workflow_job(&ci, "actionlint")["steps"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(
                |step| step.get("run").and_then(Value::as_str).map(str::trim)
                    == Some("make test-runner-kernel")
                    && step.get("if").is_none()
                    && step.get("continue-on-error").is_none()
            )
            && workflow_job(&ci, "actionlint")
                .get("continue-on-error")
                .is_none(),
        "ci.yml's actionlint job must run `make test-runner-kernel`, and fail when it fails"
    );
}

/// The pin above has to fail for a job that skips the check, weakens it, or runs it late.
#[test]
fn a_self_hosted_job_without_the_runner_kernel_check_is_a_finding() {
    let finding = |job: &str| {
        let job: Value = serde_norway::from_str(job).unwrap();
        assert!(
            matches!(runner_of(&job), Ok(Runner::Ours)),
            "the fixture must be a job on a runner of ours: {job:?}"
        );
        runner_kernel_check_finding(&job, None)
    };
    let job = |runs_on: &str, steps: &str| {
        format!(
            "runs-on: {runs_on}\nsteps:\n  - name: Fix workspace permissions (pre-checkout)\n    \
             run: sudo chown -R $USER fcvm\n  \
             - uses: actions/checkout@0000000000000000000000000000000000000000\n    \
             with:\n      path: fcvm\n{steps}"
        )
    };
    let labels = "[self-hosted, Linux, ARM64]";
    let check = "  - name: Runner kernel check\n    working-directory: fcvm\n    \
                 run: ./scripts/check-runner-kernel.py\n";
    let preflight = "  - working-directory: fcvm\n    run: ./scripts/runner-disk-preflight.sh\n";
    let build = "  - run: make build\n";

    // The shapes the workflows use, each with the runs-on forms they use, and forms that do
    // not say `self-hosted`: an expression, a label of ours, and a GitHub label in a list.
    for runs_on in [
        labels,
        "[self-hosted, Linux, '${{ matrix.arch }}']",
        "${{ fromJSON(format('[\"self-hosted\",\"Linux\",\"{0}\"]', matrix.arch)) }}",
        "${{ matrix.runner }}",
        "${{ fromJSON(needs.plan.outputs.labels) }}",
        "metal-arm64",
        "[ubuntu-latest]",
    ] {
        assert_eq!(finding(&job(runs_on, &format!("{check}{build}"))), None);
        assert_eq!(
            finding(&job(runs_on, &format!("{preflight}{check}{build}"))),
            None
        );
        assert_eq!(
            finding(&job(runs_on, build)).as_deref(),
            Some("it does not run the runner kernel check")
        );
    }
    let strict = check.replace("kernel.py\n", "kernel.py --current-only\n");
    assert_eq!(finding(&job(labels, &strict)), None);

    let wrong = |steps: String, wanted: &str| {
        let found = finding(&job(labels, &steps)).unwrap_or_else(|| panic!("no finding: {steps}"));
        assert!(found.contains(wanted), "{found}");
    };
    wrong(format!("{build}{check}"), "runs before the check");
    wrong(
        format!("  - uses: ./fcvm/.github/actions/checkout-deps\n{check}"),
        "runs before the check",
    );
    wrong(
        check.replace(
            "kernel.py\n",
            "kernel.py --release 7.3.3-fcvm-0123456789ab\n",
        ),
        "the check step runs",
    );
    wrong(
        check.replace("kernel.py\n", "kernel.py || true\n"),
        "the check step runs",
    );
    wrong(
        format!("{check}    if: matrix.arch == 'arm64'\n"),
        "the check step sets if",
    );
    wrong(
        format!("{check}    continue-on-error: true\n"),
        "the check step sets continue-on-error",
    );
    wrong(
        format!("{check}    env:\n      PATH: /nowhere\n"),
        "the check step sets env",
    );
    wrong(
        check.replace("    working-directory: fcvm\n", ""),
        "does not run in the checkout",
    );
    assert_eq!(
        finding(&format!("{}continue-on-error: true\n", job(labels, check))).as_deref(),
        Some("the job sets continue-on-error")
    );
    assert_eq!(
        finding(&format!("runs-on: {labels}\nsteps:\n{check}")).as_deref(),
        Some("it has no checkout to run the check from")
    );
    assert_eq!(
        finding(&format!("runs-on: {labels}\n")).as_deref(),
        Some("it has no steps to read")
    );
    assert_eq!(
        finding(&format!("{}container: ubuntu:24.04\n", job(labels, check))).as_deref(),
        Some("the job runs its steps in a container")
    );
    assert_eq!(
        finding(&format!(
            "{}defaults:\n  run:\n    shell: sh\n",
            job(labels, check)
        ))
        .as_deref(),
        Some("a default shell is set for the job's steps")
    );
    let checked: Value = serde_norway::from_str(&job(labels, check)).unwrap();
    assert_eq!(
        runner_kernel_check_finding(&checked, Some(&Value::String("sh".into()))).as_deref(),
        Some("a default shell is set for the job's steps")
    );

    // Steps after the check that run when an earlier step failed.
    let later = |steps: &str| finding(&job(labels, &format!("{check}{steps}")));
    let setup = "  - id: setup\n    run: make setup-fcvm\n";
    assert_eq!(
        later(
            "  - name: Stray microVM guard (post)\n    if: always()\n    \
             run: ./scripts/ci-stray-vm-guard.sh post\n"
        ),
        None
    );
    assert_eq!(
        later(&format!(
            "{setup}  - if: ${{{{ !cancelled() && steps.setup.outcome == 'success' }}}}\n    \
             run: make fuzz-gym\n"
        )),
        None
    );
    for ungated in [
        "  - name: gym\n    if: always()\n    run: FCVM_GYM_SAMPLES=16 make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: failure()\n    run: |\n      cd fcvm\n      make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: ${{ !cancelled() }}\n    run: make fuzz-gym\n".to_string(),
        // the outcome of a step that does not exist, and of one that runs after a failure too
        "  - name: gym\n    if: always() && steps.setup.outcome == 'success'\n    run: make fuzz-gym\n"
            .to_string(),
        "  - id: setup\n    if: always()\n    run: ./prepare.sh\n  - name: gym\n    \
         if: always() && steps.setup.outcome == 'success'\n    run: make fuzz-gym\n"
            .to_string(),
        "  - id: setup\n    if: ${{ !success() }}\n    run: ./prepare.sh\n  - name: gym\n    \
         if: always() && steps.setup.outcome == 'success'\n    run: make fuzz-gym\n"
            .to_string(),
        // an outcome that an `||` makes optional
        format!(
            "{setup}  - name: gym\n    if: always() || steps.setup.outcome == 'success'\n    \
             run: make fuzz-gym\n"
        ),
        // no make: cargo, the binary, a wrapper script, make by its path, a composite action
        "  - name: gym\n    if: always()\n    run: cargo nextest run --features privileged-tests\n"
            .to_string(),
        "  - name: gym\n    if: failure()\n    run: sudo ./target/release/fcvm podman run alpine\n"
            .to_string(),
        "  - name: gym\n    if: always()\n    run: ./scripts/run-the-gym.sh\n".to_string(),
        "  - name: gym\n    if: always()\n    run: /usr/bin/make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: always()\n    uses: ./fcvm/.github/actions/gym\n".to_string(),
        // a status function in another letter case, or with a space before its parenthesis
        "  - name: gym\n    if: Always()\n    run: make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: always ()\n    run: make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: ${{ ! Cancelled ( ) }}\n    run: make fuzz-gym\n".to_string(),
        "  - name: gym\n    if: FAILURE()\n    run: make fuzz-gym\n".to_string(),
        // the outcome of a step that such a spelling lets run after a failure
        "  - id: setup\n    if: Always ()\n    run: ./prepare.sh\n  - name: gym\n    \
         if: always() && steps.setup.outcome == 'success'\n    run: make fuzz-gym\n"
            .to_string(),
        // a listed name does not cover a step that runs make, by any path
        "  - name: Upload test logs\n    if: always()\n    run: make fuzz-gym\n".to_string(),
        "  - name: Save VMM logs\n    if: always()\n    run: /usr/bin/make test-root\n".to_string(),
        // spellings of the outcome that are not read: negated, a third term, parentheses
        format!(
            "{setup}  - name: gym\n    if: always() && !(steps.setup.outcome == 'success')\n    \
             run: make fuzz-gym\n"
        ),
        format!(
            "{setup}  - name: gym\n    if: always() && steps.setup.outcome == 'success' && true\n    \
             run: make fuzz-gym\n"
        ),
        format!(
            "{setup}  - name: gym\n    if: always() && steps.setup.outcome != 'success'\n    \
             run: make fuzz-gym\n"
        ),
    ] {
        let found = later(&ungated).unwrap_or_else(|| panic!("no finding: {ungated}"));
        assert!(
            found.ends_with("` can run after the check failed"),
            "{found}: {ungated}"
        );
    }

    // Steps before the checkout, and the checkout itself.
    let early = |before: &str, checkout_extra: &str| {
        finding(&format!(
            "runs-on: {labels}\nsteps:\n{before}  \
             - uses: actions/checkout@0000000000000000000000000000000000000000\n    \
             with:\n      path: fcvm\n{checkout_extra}{check}"
        ))
    };
    for name in BEFORE_CHECKOUT {
        assert_eq!(
            early(&format!("  - name: {name}\n    run: true\n"), ""),
            None
        );
    }
    assert_eq!(early("", ""), None);
    for name in BEFORE_CHECKOUT {
        for body in [
            "run: make build\n",
            "run: /usr/bin/make build\n",
            "uses: ./fcvm/.github/actions/checkout-deps\n",
        ] {
            let before = format!("  - name: {name}\n    {body}");
            let found = early(&before, "").unwrap_or_else(|| panic!("no finding: {before}"));
            assert!(
                found.contains("does more than repair the workspace"),
                "{found}"
            );
        }
    }
    for elsewhere in ["source", "fcvm/sub"] {
        let job = format!(
            "runs-on: {labels}\nsteps:\n  \
             - uses: actions/checkout@0000000000000000000000000000000000000000\n    \
             with:\n      path: {elsewhere}\n{check}"
        );
        assert_eq!(
            finding(&job).as_deref(),
            Some("the checkout does not populate fcvm, where the check runs")
        );
    }
    for before in [
        "  - run: make build\n",
        "  - name: Warm the cache\n    run: ./target/release/fcvm setup\n",
        "  - uses: ./fcvm/.github/actions/checkout-deps\n",
    ] {
        let found = early(before, "").unwrap_or_else(|| panic!("no finding: {before}"));
        assert!(found.contains("is not in BEFORE_CHECKOUT"), "{found}");
    }
    assert_eq!(
        early("", "    continue-on-error: true\n").as_deref(),
        Some("the checkout sets continue-on-error")
    );
    assert_eq!(
        early("", "    if: always()\n").as_deref(),
        Some("the checkout sets if")
    );

    // Which jobs the rule is applied to at all.
    let runner = |job: &str| runner_of(&serde_norway::from_str::<Value>(job).unwrap());
    for label in GITHUB_HOSTED {
        assert!(matches!(
            runner(&format!("runs-on: {label}\n")),
            Ok(Runner::GitHub)
        ));
    }
    assert!(matches!(
        runner("uses: ./.github/workflows/fleet-viewer-smoke.yml\n"),
        Ok(Runner::Caller(file)) if file == "fleet-viewer-smoke.yml"
    ));
    for unreadable in [
        "steps: []\n",
        "uses: example-owner/example-repo/.github/workflows/build.yml@main\n",
    ] {
        assert!(runner(unreadable).is_err(), "{unreadable}");
    }
}

/// Actions a job on a runner of ours may use that upload no artifact. An action that is
/// neither listed here nor `actions/upload-artifact` is a finding: the upload rules below
/// read one action, and an upload through another would pass them unread. An action of this
/// repository is not listed: its own steps are read (`local_action_upload_finding`).
const ACTIONS_THAT_UPLOAD_NOTHING: &[&str] = &[
    "actions/checkout",
    "actions/cache",
    "actions/cache/restore",
    "actions/cache/save",
    "actions/setup-node",
    "Swatinem/rust-cache",
];

/// How deep GitHub lets composite actions use one another.
const COMPOSITE_DEPTH: usize = 10;

/// What is wrong with the steps of an action of this repository, which a job uses as
/// `./.github/actions/NAME`, or `./fcvm/.github/actions/NAME` when it checks out into `fcvm`.
/// Such an action may upload nothing: the rules for an upload tie it to a step of the job.
/// `depth` is how many actions led here.
fn local_action_upload_finding(root: &Path, uses: &str, depth: usize) -> Option<String> {
    if depth >= COMPOSITE_DEPTH {
        return Some(format!(
            "is more than {COMPOSITE_DEPTH} composite actions deep"
        ));
    }
    let path = uses.strip_prefix("./").unwrap_or(uses);
    let path = path.strip_prefix("fcvm/").unwrap_or(path);
    let action = std::fs::read_to_string(root.join(path).join("action.yml"))
        .map_err(|e| e.to_string())
        .and_then(|text| serde_norway::from_str::<Value>(&text).map_err(|e| e.to_string()));
    let action = match action {
        Ok(action) => action,
        Err(e) => return Some(format!("cannot be read: {e}")),
    };
    let runs = &action["runs"];
    let steps = match (runs["using"].as_str(), runs["steps"].as_sequence()) {
        (Some("composite"), Some(steps)) => steps,
        _ => return Some("is not a composite action with steps this lint can read".into()),
    };
    steps
        .iter()
        .filter_map(|step| step.get("uses"))
        .find_map(|uses| {
            let Some(uses) = uses.as_str() else {
                return Some("has a step whose `uses` is not a string".into());
            };
            let used = uses.split('@').next().unwrap_or(uses);
            if ACTIONS_THAT_UPLOAD_NOTHING.contains(&used) {
                None
            } else if used.starts_with("./") {
                local_action_upload_finding(root, used, depth + 1)
                    .map(|found| format!("uses {used}, which {found}"))
            } else {
                Some(format!(
                    "uses {used}, which is not one of ACTIONS_THAT_UPLOAD_NOTHING"
                ))
            }
        })
}

/// The directories a job on a runner of ours may upload. Both are under `/tmp`, which our
/// runners keep from job to job, so both come with the reset rules below.
const UPLOADED_DIRECTORIES: &[&str] = &["/tmp/fcvm-test-logs", "/tmp/fcvm-teardown-evidence"];

/// What is wrong with what a job on a runner of ours uploads, if anything.
///
/// This is a lint over what the workflows of this repository write, not a model of GitHub's
/// runner or of a shell. An upload has one accepted shape: `actions/upload-artifact`, whose
/// `path` lines are each one of UPLOADED_DIRECTORIES (or an exclusion, `!...`), under an `if`
/// that requires_success_of reads as requiring the reset step. Anything else (another
/// action, a glob, an expression, a copy of the logs uploaded from elsewhere) is a finding
/// until it is given a shape here. Not seen: what a `run:` command,
/// the job's or a local action's, uploads itself or writes into UPLOADED_DIRECTORIES.
fn test_log_upload_finding(job: &Value) -> Option<String> {
    let steps = job.get("steps").and_then(Value::as_sequence)?;
    fn run_of(step: &Value) -> &str {
        step.get("run").and_then(Value::as_str).unwrap_or_default()
    }
    fn name_of(step: &Value) -> &str {
        step.get("name").and_then(Value::as_str).unwrap_or("?")
    }
    // A step's commands: comments and blank lines taken out, each line as its words.
    fn commands(step: &Value) -> Vec<Vec<&str>> {
        run_of(step)
            .lines()
            .map(|line| line.split('#').next().unwrap_or(""))
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .filter(|words| !words.is_empty())
            .collect()
    }
    // The directories a command removes: `rm -rf` or `sudo rm -rf` of absolute paths, on a
    // line of its own (`rm -rf A && mkdir A` goes on to the next line when the rm fails, and
    // the step still succeeds).
    fn removed<'a>(words: &[&'a str]) -> Vec<&'a str> {
        let paths = match words {
            ["sudo", "rm", "-rf", paths @ ..] | ["rm", "-rf", paths @ ..] => paths,
            _ => return Vec::new(),
        };
        if paths.is_empty() || !paths.iter().all(|path| path.starts_with('/')) {
            return Vec::new();
        }
        paths
            .iter()
            .copied()
            .map(|path| path.trim_end_matches('/'))
            .collect()
    }

    fn only_makes_directories(words: &[&str]) -> bool {
        match words {
            ["mkdir", "-p", paths @ ..] => {
                !paths.is_empty() && paths.iter().all(|path| path.starts_with('/'))
            }
            _ => false,
        }
    }

    // Every action the job uses, and what each upload takes.
    let mut uploads: Vec<(usize, Vec<String>)> = Vec::new();
    for (at, step) in steps.iter().enumerate() {
        let Some(uses) = step.get("uses").and_then(Value::as_str) else {
            continue;
        };
        let action = uses.split('@').next().unwrap_or(uses);
        if ACTIONS_THAT_UPLOAD_NOTHING.contains(&action) {
            continue;
        }
        if action.starts_with("./") {
            match local_action_upload_finding(Path::new(env!("CARGO_MANIFEST_DIR")), action, 0) {
                None => continue,
                Some(found) => {
                    return Some(format!(
                        "the step `{}` uses {action}, which {found}",
                        name_of(step)
                    ))
                }
            }
        }
        if action != "actions/upload-artifact" {
            return Some(format!(
                "the step `{}` uses {action}, which is neither actions/upload-artifact nor \
                 one of ACTIONS_THAT_UPLOAD_NOTHING",
                name_of(step)
            ));
        }
        let Some(paths) = step
            .get("with")
            .and_then(|with| with.get("path"))
            .and_then(Value::as_str)
        else {
            return Some(format!(
                "the step `{}` uploads no path this lint can read",
                name_of(step)
            ));
        };
        // A line that starts with `!` takes files out of the upload and adds none.
        let taken: Vec<String> = paths
            .lines()
            .map(|line| line.trim().trim_end_matches('/').to_string())
            .filter(|line| !line.is_empty() && !line.starts_with('!'))
            .collect();
        if let Some(path) = taken
            .iter()
            .find(|path| !UPLOADED_DIRECTORIES.contains(&path.as_str()))
        {
            return Some(format!(
                "the step `{}` uploads {path}, which is not one of UPLOADED_DIRECTORIES",
                name_of(step)
            ));
        }
        uploads.push((at, taken));
    }
    let first_upload = uploads.first()?.0;

    // The step that empties the log directory for this job.
    let Some(reset_at) = steps[..first_upload].iter().position(|step| {
        commands(step)
            .iter()
            .any(|words| removed(words).contains(&"/tmp/fcvm-test-logs"))
    }) else {
        return Some("no step before the upload removes /tmp/fcvm-test-logs".into());
    };
    let reset = &steps[reset_at];
    // It runs whenever the job got as far as its tests could matter, and its success means
    // the directories are this job's: no `if`, nothing that turns a failure into a success,
    // and the runner's default shell, which stops at the first failing line.
    if reset.get("if").is_some() {
        return Some(format!("the reset step `{}` has an `if`", name_of(reset)));
    }
    if let Some(key) = ["continue-on-error", "shell"]
        .iter()
        .find(|key| reset.get(**key).is_some())
    {
        return Some(format!("the reset step `{}` sets {key}", name_of(reset)));
    }
    let Some(id) = reset.get("id").and_then(Value::as_str) else {
        return Some(format!("the reset step `{}` has no id", name_of(reset)));
    };
    // Directly after the runner kernel check: a job that fails in any later step (the
    // toolchain, apt, the build) has by then emptied the directories, so what its captures
    // write there is uploaded, and it is its own.
    let follows_the_check = reset_at
        .checked_sub(1)
        .is_some_and(|before| run_of(&steps[before]).contains("check-runner-kernel"));
    if !follows_the_check {
        return Some(format!(
            "the reset step `{}` does not directly follow the runner kernel check",
            name_of(reset)
        ));
    }
    for (at, taken) in &uploads {
        let step = &steps[*at];
        if !requires_success_of(condition_of(step), id) {
            return Some(format!(
                "the step `{}` runs when the reset step `{id}` did not",
                name_of(step)
            ));
        }
        if let Some(path) = taken.iter().find(|path| {
            !commands(reset)
                .iter()
                .any(|words| removed(words).contains(&path.as_str()))
        }) {
            return Some(format!(
                "the step `{}` uploads {path}, which the reset step `{id}` does not remove",
                name_of(step)
            ));
        }
    }
    // Until every uploaded directory is removed the reset step runs nothing but removals and
    // `mkdir -p`: no command before a removal can change what a failure of it does.
    let mut left: BTreeSet<&str> = uploads
        .iter()
        .flat_map(|(_, taken)| taken.iter().map(String::as_str))
        .collect();
    for words in commands(reset) {
        if left.is_empty() {
            break;
        }
        let gone = removed(&words);
        if !gone.is_empty() {
            left.retain(|path| !gone.contains(path));
        } else if !only_makes_directories(&words) {
            return Some(format!(
                "the reset step `{}` runs `{}` before it has removed {}",
                name_of(reset),
                words.join(" "),
                left.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    None
}

/// Our runners keep `/tmp` from job to job. A job empties `/tmp/fcvm-test-logs` in a reset
/// step and uploads the directory in a step that runs after a failure too. While the reset
/// came after the build setup, a job that failed before it uploaded the previous job's logs
/// under its own artifact name (#2164); once the upload required the reset, such a job
/// uploaded nothing, its own kernel log, host load and disk I/O captures included.
///
/// So the reset step directly follows the runner kernel check, every upload runs only when it
/// succeeded, and it removes every directory an upload takes, in `rm -rf` lines that hold
/// nothing else and come before any other command. A job whose kernel check fails uploads
/// nothing. A step that writes into the directory after a failed reset leaves files that no
/// upload takes and the next job's reset removes, so those steps are not held to the rule.
#[test]
fn test_log_uploads_require_the_jobs_own_log_reset() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut uploading = BTreeSet::new();
    let mut findings = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let workflow = parse_workflow(&file);
        for (name, job) in workflow["jobs"].as_mapping().unwrap() {
            let name = name.as_str().unwrap();
            if !matches!(runner_of(job), Ok(Runner::Ours)) {
                continue;
            }
            let uploads = job
                .get("steps")
                .and_then(Value::as_sequence)
                .is_some_and(|steps| {
                    steps.iter().any(|step| {
                        format!("{:?}", step.get("with")).contains("/tmp/fcvm-test-logs")
                    })
                });
            if uploads {
                uploading.insert(format!("{file}/{name}"));
            }
            if let Some(finding) = test_log_upload_finding(job) {
                findings.push(format!("{file}/{name}: {finding}"));
            }
        }
    }
    assert!(findings.is_empty(), "{findings:#?}");
    assert_eq!(
        uploading.into_iter().collect::<Vec<_>>(),
        [
            "ci.yml/container",
            "ci.yml/host",
            "ci.yml/host-root",
            "teardown-evidence.yml/evidence",
            "weekly.yml/fuzz",
        ]
    );

    // The rule itself, on fixture jobs.
    let check = "  - name: check\n    run: ./scripts/check-runner-kernel.py\n";
    let finding = |steps: &str| {
        let job: Value = serde_norway::from_str(&format!(
            "runs-on: [self-hosted, Linux, ARM64]\nsteps:\n{check}{steps}"
        ))
        .unwrap();
        test_log_upload_finding(&job)
    };
    let reset = "  - name: reset\n    id: logs\n    run: |\n      sudo rm -rf /tmp/fcvm-test-logs\n      mkdir -p /tmp/fcvm-test-logs\n";
    let upload = |condition: &str, paths: &str| {
        format!(
            "  - name: upload\n    if: {condition}\n    \
             uses: actions/upload-artifact@0000000000000000000000000000000000000000\n    \
             with:\n      path: |\n{paths}"
        )
    };
    let logs = "        /tmp/fcvm-test-logs/\n";
    let gated = "always() && steps.logs.outcome == 'success'";
    assert_eq!(finding(&format!("{reset}{}", upload(gated, logs))), None);
    assert_eq!(
        finding(&format!(
            "{reset}{}",
            upload("failure() && steps.logs.outcome == 'success'", logs)
        )),
        None
    );
    assert_eq!(
        finding(&format!(
            "{reset}{}",
            upload("${{ always() && steps.logs.outcome == 'success' }}", logs)
        )),
        None
    );
    // an exclusion is not a path the reset has to remove
    assert_eq!(
        finding(&format!(
            "{reset}{}",
            upload(
                gated,
                "        /tmp/fcvm-test-logs/\n        !/tmp/fcvm-test-logs/**/*.tmp\n"
            )
        )),
        None
    );
    assert_eq!(finding("  - run: make build\n"), None);
    let wrong = |steps: String, wanted: &str| {
        let found = finding(&steps).unwrap_or_else(|| panic!("no finding: {steps}"));
        assert!(found.contains(wanted), "{found}");
    };
    wrong(
        format!("{reset}{}", upload("always()", logs)),
        "the step `upload` runs when the reset step `logs` did not",
    );
    wrong(
        format!("{reset}{}", upload("failure()", logs)),
        "runs when the reset step",
    );
    wrong(
        format!("{}{reset}", upload(gated, logs)),
        "no step before the upload removes",
    );
    wrong(
        format!(
            "  - name: reset\n    id: logs\n    run: |\n      # sudo rm -rf /tmp/fcvm-test-logs\n      \
             mkdir -p /tmp/fcvm-test-logs\n{}",
            upload(gated, logs)
        ),
        "no step before the upload removes",
    );
    wrong(
        format!(
            "{}{}",
            reset.replace("    id: logs\n", ""),
            upload(gated, logs)
        ),
        "has no id",
    );
    wrong(
        format!(
            "{}{}",
            reset.replace("    id: logs\n", "    id: logs\n    if: always()\n"),
            upload(gated, logs)
        ),
        "has an `if`",
    );
    wrong(
        format!(
            "{reset}{}",
            upload(
                gated,
                "        /tmp/fcvm-teardown-evidence/\n        /tmp/fcvm-test-logs/\n"
            )
        ),
        "uploads /tmp/fcvm-teardown-evidence, which the reset step `logs` does not remove",
    );
    // spellings of the reset's outcome that are not read
    for condition in [
        "always() || steps.logs.outcome == 'success'",
        "always() && !(steps.logs.outcome == 'success')",
        "always() && steps.logs.outcome != 'success'",
        "always() && steps.other.outcome == 'success'",
    ] {
        wrong(
            format!("{reset}{}", upload(condition, logs)),
            "runs when the reset step",
        );
    }
    // a removal that a failure does not stop the step at
    wrong(
        format!(
            "  - name: reset\n    id: logs\n    run: |\n      \
             sudo rm -rf /tmp/fcvm-test-logs && mkdir -p /tmp/fcvm-test-logs\n      \
             sudo rm -rf /tmp/other\n{}",
            upload(gated, logs)
        ),
        "no step before the upload removes",
    );
    // a second upload whose path the lint cannot read
    wrong(
        format!(
            "{reset}{}  - name: more\n    if: always()\n    \
             uses: actions/upload-artifact@0000000000000000000000000000000000000000\n    \
             with:\n      path: ${{{{ env.TEST_LOG_DIR }}}}\n",
            upload(gated, logs)
        ),
        "the step `more` uploads ${{ env.TEST_LOG_DIR }}, which is not one of UPLOADED_DIRECTORIES",
    );
    // shapes of an upload that are not the accepted one: a glob, a copy of the logs, a path
    // elsewhere, no path, another action
    for paths in [
        "        /tmp/fcvm-test-logs/*.log\n",
        "        /tmp/fcvm-test-logs/\n        /tmp/copy-of-the-logs/\n",
        "        target/criterion/\n",
    ] {
        wrong(
            format!("{reset}{}", upload(gated, paths)),
            "which is not one of UPLOADED_DIRECTORIES",
        );
    }
    wrong(
        format!(
            "{reset}  - name: bare\n    if: {gated}\n    \
             uses: actions/upload-artifact@0000000000000000000000000000000000000000\n"
        ),
        "the step `bare` uploads no path this lint can read",
    );
    wrong(
        format!(
            "{reset}{}  - name: other\n    if: always()\n    \
             uses: example-owner/upload-to-a-bucket@0000000000000000000000000000000000000000\n",
            upload(gated, logs)
        ),
        "the step `other` uses example-owner/upload-to-a-bucket, which is neither",
    );
    for action in ACTIONS_THAT_UPLOAD_NOTHING {
        assert_eq!(
            finding(&format!(
                "{reset}  - uses: {action}@0000000000000000000000000000000000000000\n{}",
                upload(gated, logs)
            )),
            None,
            "{action}"
        );
    }
    // An action of this repository is judged by its own steps.
    for action in [
        "./fcvm/.github/actions/checkout-deps",
        "./.github/actions/smoke-ffmpeg",
    ] {
        assert_eq!(
            finding(&format!(
                "{reset}  - uses: {action}\n{}",
                upload(gated, logs)
            )),
            None,
            "{action}"
        );
    }
    wrong(
        "  - name: gone\n    uses: ./.github/actions/example-missing\n".to_string(),
        "the step `gone` uses ./.github/actions/example-missing, which cannot be read",
    );
    // The same reading, over actions in a directory of the test's own.
    let root = tempfile::tempdir().unwrap();
    let action = |name: &str, runs: &str| {
        let dir = root.path().join(".github/actions").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("action.yml"),
            format!("name: {name}\nruns:\n{runs}"),
        )
        .unwrap();
    };
    let read = |name: &str| {
        local_action_upload_finding(root.path(), &format!("./.github/actions/{name}"), 0)
    };
    let sha = "0000000000000000000000000000000000000000";
    let second_step = |uses: &str| {
        format!(
            "  using: composite\n  steps:\n    - run: make build\n      shell: bash\n    \
             - uses: {uses}\n"
        )
    };
    action("plain", &second_step(&format!("actions/checkout@{sha}")));
    action("nested", &second_step("./fcvm/.github/actions/plain"));
    assert_eq!(read("plain"), None);
    assert_eq!(read("nested"), None);
    for (name, runs, wanted) in [
        (
            "uploads",
            second_step(&format!("actions/upload-artifact@{sha}")),
            "uses actions/upload-artifact, which is not one of",
        ),
        (
            "nested-uploads",
            second_step("./.github/actions/uploads"),
            "uses ./.github/actions/uploads, which uses actions/upload-artifact, which",
        ),
        (
            "list",
            second_step("[actions/upload-artifact]"),
            "has a step whose `uses` is not a string",
        ),
        (
            "node",
            "  using: node24\n  main: index.js\n".to_string(),
            "is not a composite action",
        ),
        // One that uses itself, straight or through another, ends at the depth.
        (
            "itself",
            second_step("./.github/actions/itself"),
            "is more than 10 composite actions deep",
        ),
        (
            "through",
            second_step("./.github/actions/through-back"),
            "is more than 10 composite actions deep",
        ),
    ] {
        action("through-back", &second_step("./.github/actions/through"));
        action(name, &runs);
        let found = read(name).unwrap_or_else(|| panic!("no finding: {name}"));
        assert!(found.contains(wanted), "{found}");
    }
    // the reset step: directly after the kernel check, under the default shell, and nothing
    // before its removals
    wrong(
        format!("  - run: make build\n{reset}{}", upload(gated, logs)),
        "the reset step `reset` does not directly follow the runner kernel check",
    );
    for (key, value) in [("shell", "sh"), ("continue-on-error", "true")] {
        wrong(
            format!(
                "{}{}",
                reset.replace(
                    "    id: logs\n",
                    &format!("    id: logs\n    {key}: {value}\n")
                ),
                upload(gated, logs)
            ),
            &format!("the reset step `reset` sets {key}"),
        );
    }
    wrong(
        format!(
            "  - name: reset\n    id: logs\n    run: |\n      set +e\n      \
             sudo rm -rf /tmp/fcvm-test-logs\n      mkdir -p /tmp/fcvm-test-logs\n{}",
            upload(gated, logs)
        ),
        "the reset step `reset` runs `set +e` before it has removed /tmp/fcvm-test-logs",
    );
    let both = "        /tmp/fcvm-teardown-evidence/\n        /tmp/fcvm-test-logs/\n";
    let reset_both = |between: &str| {
        format!(
            "  - name: reset\n    id: logs\n    run: |\n      sudo rm -rf /tmp/fcvm-test-logs\n      \
             mkdir -p /tmp/fcvm-test-logs\n{between}      sudo rm -rf /tmp/fcvm-teardown-evidence\n"
        )
    };
    assert_eq!(
        finding(&format!("{}{}", reset_both(""), upload(gated, both))),
        None
    );
    wrong(
        format!(
            "{}{}",
            reset_both("      true || exit 0\n"),
            upload(gated, both)
        ),
        "runs `true || exit 0` before it has removed /tmp/fcvm-teardown-evidence",
    );
}

/// Every self-hosted job that checks out must first repair workspace ownership.
///
/// Self-hosted runners keep their workspace between jobs. fcvm's privileged
/// tests write root-owned files into it (`artifacts/fc-agent` and friends), so
/// the next `actions/checkout` fails: `git clean -ffdx` gets "Permission
/// denied" and the "recreate the repository" fallback gets EACCES. The job dies
/// at checkout, before it builds anything.
///
/// ci.yml has guarded its self-hosted jobs this way for a long time. kernels.yml
/// never got the guard, and **every Build Kernels run from 2026-06-11 onward
/// failed at checkout** — so the FICLONE >4 GiB fix, merged to main on
/// 2026-06-11, was never compiled into a kernel. Two months of "the fix is in
/// main" while every deployed kernel still truncated at `u32::MAX`.
#[test]
fn self_hosted_checkouts_repair_workspace_ownership_first() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let entries =
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));

    let mut checked = 0usize;
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let wf: Value = match serde_norway::from_str(&std::fs::read_to_string(&path).unwrap()) {
            Ok(v) => v,
            Err(e) => panic!("{name} is not valid YAML: {e}"),
        };
        let Some(jobs) = wf.get("jobs").and_then(Value::as_mapping) else {
            continue;
        };

        for (job_name, job) in jobs {
            // Only self-hosted jobs share a persistent workspace.
            let runs_on = job
                .get("runs-on")
                .map(|v| format!("{v:?}"))
                .unwrap_or_default();
            if !runs_on.contains("self-hosted") {
                continue;
            }
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            // Find the first checkout step; anything before it is pre-checkout.
            let checkout_at = steps.iter().position(|s| {
                s.get("uses")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.starts_with("actions/checkout"))
            });
            let Some(idx) = checkout_at else { continue };
            checked += 1;

            // Both words must appear in the SAME command. Matching them anywhere
            // in the step's script is not enough: `weekly.yml`'s bench-vm job has
            // `sudo rm -rf ${{ github.workspace }}/...` on one line and
            // `sudo chown -R $USER ~/.cargo/advisory-db*` on another, which
            // satisfies a whole-block substring check while chowning nothing in
            // the workspace. That false negative is precisely what this test
            // exists to prevent, so it must not commit it itself.
            let guarded = steps[..idx].iter().any(|s| {
                s.get("run").and_then(Value::as_str).is_some_and(|r| {
                    r.lines()
                        // Strip comments first: a commented-out repair still
                        // contains both words and chowns nothing. The sibling
                        // gh-probe test already skips comment lines for the
                        // same reason; a guard that a `#` disables is not a
                        // guard.
                        .map(|line| line.split('#').next().unwrap_or(""))
                        .any(|line| line.contains("chown") && line.contains("workspace"))
                })
            });
            let job_label = job_name.as_str().unwrap_or("<job>");
            assert!(
                guarded,
                "{name}: self-hosted job `{job_label}` runs actions/checkout with no preceding \
                 workspace-ownership repair. Root-owned leftovers from a privileged run make \
                 checkout fail with EACCES, and the job dies before building. Add the \
                 `Fix workspace permissions (pre-checkout)` step used by ci.yml."
            );
        }
    }

    assert!(
        checked > 0,
        "found no self-hosted checkout steps to inspect — the walk is broken, and a check that \
         inspects nothing must not report success"
    );
}

/// A `gh` existence probe must not send its error to `/dev/null`.
///
/// `kernels.yml` decided whether to build a kernel with
/// `if gh release view "$TAG" &>/dev/null; then ... else "does not exist"`.
/// That step has no `working-directory`, and every checkout lands in a
/// subdirectory (`path: fcvm`), so `gh` could not infer the repository and
/// failed for a reason unrelated to existence. The redirect discarded the
/// error and the `else` branch reported "does not exist" — for releases that
/// demonstrably did exist. The build then ran to completion and died at the
/// release step:
///
/// ```text
/// Release kernel-nested-6.18.3-aarch64-0fc501348cc2 does not exist   <- step 9
/// a release with the same tag name already exists: ...               <- step 12
/// ```
///
/// That is how Build Kernels failed on 2026-06-14 and 2026-08-07 — the same
/// "cannot tell, so assume the permissive answer" shape as the base-branch
/// filter and the Summary job.
#[test]
fn gh_existence_probes_do_not_discard_their_error() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut probes = 0usize;

    for entry in std::fs::read_dir(&dir).expect("read workflows dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let text = std::fs::read_to_string(&path).expect("read workflow");

        for (i, line) in text.lines().enumerate() {
            let l = line.trim();
            // Inspect commands, not prose. A shell comment explaining the old
            // broken probe is not itself a broken probe — without this the test
            // flags the very comment documenting the fix.
            if l.starts_with('#') {
                continue;
            }
            if !l.contains("gh ") || !l.contains("view") {
                continue;
            }
            probes += 1;
            assert!(
                !(l.contains("&>/dev/null")
                    || l.contains("> /dev/null 2>&1")
                    || l.contains(">/dev/null 2>&1")),
                "{name}:{}: `{l}` discards gh's error, so a failure for any reason other than \
                 non-existence is indistinguishable from \"it does not exist\". Capture the \
                 output, branch on \"not found\", and fail the step on anything else.",
                i + 1
            );
        }
    }

    assert!(
        probes > 0,
        "found no `gh ... view` probes to inspect — the scan is broken, and a check that \
         inspects nothing must not report success"
    );
}

/// `Summary` must actually fail when something it gates on failed.
///
/// `needs:` makes Summary wait; `if: always()` makes it run even when a
/// dependency failed. Together those mean Summary reports *its own* success
/// while a gating job is red — unless it explicitly inspects `needs.*.result`.
///
/// It did not. Across the 40 most recent ci.yml runs, 8 finished with
/// `Summary=success` over genuinely failed jobs:
///
/// ```text
/// run 31271693501: Summary=success but FAILED: Host-Root-arm64-SnapshotEnabled
/// run 31262066685: Summary=success but FAILED: Lint, Container-x64, Container-arm64
/// run 31266285914: Summary=success but FAILED: Container-arm64, Container-x64
/// ```
///
/// Anything treating "Summary green" as "CI green" was reading a gate that
/// could not fail — the same shape as a `CodeRabbit pass` from a review that
/// never started.
#[test]
fn summary_fails_when_a_gating_job_fails() {
    let ci = parse_workflow("ci.yml");
    let summary = ci
        .get("jobs")
        .and_then(|j| j.get("summary"))
        .expect("ci.yml has no `summary` job");

    let steps = summary
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`summary` job has no steps");

    let conds: Vec<&str> = steps
        .iter()
        .filter_map(|s| s.get("if").and_then(Value::as_str))
        .filter(|c| c.contains("needs.*.result"))
        .collect();

    assert!(
        !conds.is_empty(),
        "ci.yml's `summary` job never inspects `needs.*.result`. With `if: !cancelled()` it \
         therefore reports success no matter what its gating jobs did — observed in 8 of the \
         last 40 runs, including one where Lint failed. Add a step conditioned on \
         `contains(needs.*.result, 'failure')` that exits non-zero."
    );

    // Require each non-success terminal state independently. Accepting
    // `failure OR cancelled` would let a later edit drop the `failure` arm while
    // keeping `cancelled`, and this test would still pass while Summary went
    // green over a failed Lint — exactly the regression it exists to prevent.
    for state in ["failure", "cancelled"] {
        assert!(
            conds.iter().any(|c| c.contains(state)),
            "`summary` inspects `needs.*.result` but never checks for `{state}`, so a {state} \
             gating job still yields a green Summary. Each non-success terminal state must be \
             checked on its own, not as one arm of an `||` that a later edit can halve."
        );
    }

    // The `if:` is only half the gate: the step it guards must actually FAIL.
    // Mutating its `exit 1` to `exit 0` left every assertion above satisfied --
    // the condition still matched, the step still ran, and Summary went green
    // over a failed Lint. actionlint cannot object either; `exit 0` is valid
    // shell. So the body is checked too: the failing step's script must end by
    // exiting non-zero, not by succeeding.
    let fail_step_run = steps
        .iter()
        .filter_map(Value::as_mapping)
        .filter(|s| {
            // The GATE step alone checks both terminal states. Two diagnostic
            // steps also fire on `failure` and deliberately end `exit 0` so
            // they cannot preempt the gate -- matching on `failure` alone
            // selects the first of those instead.
            s.get(Value::from("if"))
                .and_then(Value::as_str)
                .is_some_and(|c| {
                    c.contains("needs.*.result") && c.contains("failure") && c.contains("cancelled")
                })
        })
        .filter_map(|s| s.get(Value::from("run")).and_then(Value::as_str))
        .next()
        .expect("the failure-checking step has no `run:` body");
    let last_line = fail_step_run
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim();
    assert_eq!(
        last_line, "exit 1",
        "the gate step's script ends with `{last_line}`, not `exit 1`; the condition fires, \
         the error annotation prints, and the job then SUCCEEDS -- Summary green over a \
         failed gating job"
    );
}

/// A diagnostic that cannot run is worse than no diagnostic: it is silent in
/// exactly the case it was written for, and its silence reads as "nothing to
/// report". The runner-loss step shipped that way for one review round. It runs
/// inside `summary`, whose own checkout happens AFTER the gate step that exits
/// 1, so without a checkout of its own the script it invokes does not exist,
/// python exits ENOENT, and the annotation never appears on any run.
#[test]
fn runner_loss_diagnosis_can_actually_run() {
    let ci = parse_workflow("ci.yml");
    let summary = workflow_job(&ci, "summary");
    let steps = summary
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`summary` job has no steps");

    let diagnose_index = steps
        .iter()
        .position(|s| {
            s.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.contains("Diagnose runner loss"))
        })
        .expect(
            "ci.yml's `summary` job has no `Diagnose runner loss` step, so a dead runner agent \
             stays indistinguishable from a test failure",
        );

    let checkout_before = steps[..diagnose_index].iter().any(|s| {
        s.get("uses")
            .and_then(Value::as_str)
            .is_some_and(|u| u.starts_with("actions/checkout"))
    });
    assert!(
        checkout_before,
        "`Diagnose runner loss` runs before any checkout in the `summary` job, so the classifier \
         it invokes is not on disk. The step then fails to ENOENT and prints nothing, on every \
         run, forever."
    );

    let run = steps[diagnose_index]
        .get("run")
        .and_then(Value::as_str)
        .expect("`Diagnose runner loss` has no `run` block");

    // Every script path the step names must exist in the repo. A path typo
    // (`fcvm/scripts/...` when the checkout lands at the workspace root) is the
    // same unrunnable-check bug wearing different clothes.
    let repo_root = workflow_path("ci.yml")
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("cannot locate repo root from workflow path")
        .to_path_buf();
    let mut checked = 0;
    for token in run.split_whitespace() {
        let candidate = token.trim_matches(|c| c == '"' || c == '\'');
        if !candidate.ends_with(".py") {
            continue;
        }
        checked += 1;
        assert!(
            repo_root.join(candidate).is_file(),
            "`Diagnose runner loss` invokes `{candidate}`, which does not exist relative to the \
             checkout root. The step would exit ENOENT and emit no diagnosis."
        );
    }
    assert!(
        checked > 0,
        "`Diagnose runner loss` names no .py script, so this test verified nothing. If the step \
         changed shape, update the check rather than letting it pass vacuously."
    );
}

/// The infrastructure classifier decides whether a failed CI run is retried or
/// handed to a secret-bearing code fixer. Its fixture suite must execute in the
/// ordinary pull-request gate, not remain a manual-only Make target.
#[test]
fn ci_runs_infrastructure_classifier_fixtures_on_ubuntu() {
    let ci = parse_workflow("ci.yml");
    let lint = workflow_job(&ci, "lint");

    assert_eq!(
        lint.get("runs-on").and_then(Value::as_str),
        Some("ubuntu-24.04"),
        "the classifier fixtures must run on a GitHub-hosted Ubuntu runner"
    );

    let steps = lint
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("ci.yml `lint` job has no steps");
    let fixture_step = steps
        .iter()
        .find(|step| {
            step.get("run")
                .and_then(Value::as_str)
                .is_some_and(|run| run.trim() == "make test-ci-infrastructure")
        })
        .expect(
            "ci.yml `lint` never runs `make test-ci-infrastructure`; the privileged CI verdict gate has no fixture coverage in CI",
        );
    assert_eq!(
        fixture_step
            .get("working-directory")
            .and_then(Value::as_str),
        Some("fcvm"),
        "the classifier fixture step must run from the checked-out repository"
    );
    assert_ne!(
        fixture_step
            .get("continue-on-error")
            .and_then(Value::as_bool),
        Some(true),
        "classifier fixture failures must fail the lint gate"
    );
}

/// Infrastructure retries must be bounded, trusted, and mutually exclusive
/// with the secret-bearing Claude fixer.
///
/// `workflow_run` executes with repository secrets even when the failed run
/// came from a pull request. The classifier therefore checks out only the
/// default branch and inspects the failed run through the API. Its output must
/// gate ci-fix so an infrastructure-only failure cannot both rerun and ask
/// Claude to edit code.
#[test]
fn claude_infrastructure_retry_is_trusted_bounded_and_gates_ci_fix() {
    let claude = parse_workflow("claude.yml");
    let classifier = workflow_job(&claude, "classify-ci-failure");

    assert_eq!(
        classifier.get("needs").and_then(Value::as_str),
        Some("safety-check"),
        "the infrastructure classifier must inherit the centralized eligibility gate"
    );
    let condition = classifier
        .get("if")
        .and_then(Value::as_str)
        .expect("classify-ci-failure has no job condition");
    for required in [
        "needs.safety-check.outputs.eligible == 'true'",
        "github.event_name == 'workflow_run'",
        "github.event.workflow_run.head_repository.full_name == github.repository",
        "github.event.workflow_run.conclusion == 'failure'",
        "github.event.workflow_run.name == 'CI'",
    ] {
        assert!(
            condition.contains(required),
            "classify-ci-failure is missing its `{required}` trust/failure gate"
        );
    }

    let permissions = classifier
        .get("permissions")
        .expect("classify-ci-failure has no explicit token permissions");
    assert_eq!(
        permissions.get("actions").and_then(Value::as_str),
        Some("write"),
        "rerunning failed jobs requires an explicitly scoped actions:write token"
    );
    assert_eq!(
        permissions.get("contents").and_then(Value::as_str),
        Some("read"),
        "the trusted classifier checkout needs contents:read and nothing broader"
    );
    let concurrency = classifier
        .get("concurrency")
        .expect("classify-ci-failure has no duplicate-delivery serialization");
    let group = concurrency
        .get("group")
        .and_then(Value::as_str)
        .expect("classify-ci-failure concurrency has no group");
    for identity in [
        "github.event.workflow_run.id",
        "github.event.workflow_run.run_attempt",
    ] {
        assert!(
            group.contains(identity),
            "classifier concurrency does not include `{identity}`"
        );
    }
    assert_eq!(
        concurrency
            .get("cancel-in-progress")
            .and_then(Value::as_bool),
        Some(false),
        "duplicate classifier deliveries must serialize instead of cancelling mid-rerun"
    );

    let steps = classifier
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("classify-ci-failure has no steps");
    let checkout = steps
        .iter()
        .find(|step| {
            step.get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@"))
        })
        .expect("classify-ci-failure never checks out its classifier");
    let checkout_with = checkout
        .get("with")
        .expect("classifier checkout has no `with:` configuration");
    assert_eq!(
        checkout_with.get("ref").and_then(Value::as_str),
        Some("${{ github.event.repository.default_branch }}"),
        "a privileged workflow_run job must execute the classifier from the trusted default branch"
    );
    assert_eq!(
        checkout_with
            .get("persist-credentials")
            .and_then(Value::as_bool),
        Some(false),
        "the classifier checkout must not persist its actions:write credential"
    );
    assert!(
        steps.iter().all(|step| {
            !step
                .get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/create-github-app-token@"))
        }),
        "the classifier should use its narrowly scoped GITHUB_TOKEN, not mint an app token"
    );
    for run in steps
        .iter()
        .filter_map(|step| step.get("run").and_then(Value::as_str))
    {
        assert!(
            !run.contains("${{ github.event"),
            "event fields must enter classifier shell through env:, never expression interpolation"
        );
    }

    let classify_step = steps
        .iter()
        .find(|step| step.get("id").and_then(Value::as_str) == Some("classify"))
        .expect("classify-ci-failure has no `classify` output step");
    assert!(
        classify_step
            .get("run")
            .and_then(Value::as_str)
            .is_some_and(|run| run.contains("scripts/classify_ci_failure.py")),
        "the workflow must call the deterministic classifier"
    );

    let rerun_step = steps
        .iter()
        .find(|step| {
            step.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.contains("Rerun failed infrastructure"))
        })
        .expect("classify-ci-failure has no bounded rerun step");
    let rerun_condition = rerun_step
        .get("if")
        .and_then(Value::as_str)
        .expect("the rerun step is unconditional");
    assert!(
        rerun_condition.contains("steps.classify.outputs.rerun == 'true'"),
        "the rerun step must be disabled for genuine and second-attempt failures"
    );
    let rerun = rerun_step
        .get("run")
        .and_then(Value::as_str)
        .expect("the rerun step has no command");
    for required in [
        "CURRENT_ATTEMPT",
        "CURRENT_STATUS",
        "gh run rerun",
        "--failed",
    ] {
        assert!(
            rerun.contains(required),
            "the rerun step is missing its `{required}` one-shot invariant"
        );
    }

    let ci_fix = workflow_job(&claude, "ci-fix");
    let needs: Vec<&str> = ci_fix
        .get("needs")
        .and_then(Value::as_sequence)
        .expect("ci-fix.needs must include both safety and classification gates")
        .iter()
        .map(|need| need.as_str().expect("ci-fix.needs entry is not a string"))
        .collect();
    for required in ["safety-check", "classify-ci-failure"] {
        assert!(
            needs.contains(&required),
            "ci-fix no longer waits for `{required}`"
        );
    }
    let ci_fix_condition = ci_fix
        .get("if")
        .and_then(Value::as_str)
        .expect("ci-fix has no job condition");
    for required in [
        "needs.classify-ci-failure.outputs.classification != 'infrastructure'",
        "github.event.workflow_run.name == 'CI'",
    ] {
        assert!(
            ci_fix_condition.contains(required),
            "ci-fix is missing its `{required}` classification/workflow gate"
        );
    }
}

/// Every PR must produce exactly one `Summary` check run.
///
/// ci.yml used to carry a `paths-ignore` on its `pull_request` trigger, so a PR
/// whose every changed file matched that list produced **no check runs at all**
/// — not even a skipped Summary — and GitHub reported it CLEAN. PR #785 (a
/// two-file actions/setup-node bump touching only `.github/workflows/claude*.yml`)
/// was mechanically mergeable that way. Same claim-confusion as the base-branch
/// filter above: "no failing checks" and "the checks ran" are different claims.
///
/// The fix is per-JOB skipping, not per-workflow: the trigger fires for every
/// PR, a `changes` job decides whether the VM matrix is meaningful, and Summary
/// is always present so it can be a required check. A second workflow that also
/// emits `Summary` is NOT an acceptable substitute: `paths` fires when ANY file
/// matches while `paths-ignore` skips only when EVERY file matches, so a PR
/// touching both `src/` and a doc would emit two `Summary` check runs and make
/// the required-check result ambiguous.
#[test]
fn every_pull_request_produces_exactly_one_summary() {
    let ci = parse_workflow("ci.yml");
    let pull_request = triggers(&ci)
        .get("pull_request")
        .expect("ci.yml has no `pull_request:` trigger — PRs would get no CI at all");

    if let Some(mapping) = pull_request.as_mapping() {
        assert!(
            !mapping.contains_key(Value::from("paths-ignore")),
            "ci.yml restricts `pull_request` with `paths-ignore:`. A PR whose every changed \
             file matches it then produces zero check runs and reads as CLEAN (PR #785). Skip \
             the expensive jobs with the `changes` job instead, so Summary is always present."
        );
        assert!(
            !mapping.contains_key(Value::from("paths")),
            "ci.yml restricts `pull_request` with `paths:`, so PRs outside that list get no \
             Summary at all"
        );
    }

    // No other workflow may render a competing check of the same name.
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    for entry in std::fs::read_dir(&dir).expect("read workflows dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name == "ci.yml" {
            continue;
        }
        let wf: Value = serde_norway::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{name} is not valid YAML: {e}"));
        let Some(jobs) = wf.get("jobs").and_then(Value::as_mapping) else {
            continue;
        };
        for (_, job) in jobs {
            let renders_summary = job.get("name").and_then(Value::as_str) == Some("Summary");
            assert!(
                !renders_summary,
                "{name} also renders a check named `Summary`. Two workflows emitting the same \
                 check name make a required-check result ambiguous, and their path filters \
                 cannot be kept complementary (`paths` fires on ANY match, `paths-ignore` \
                 skips only on EVERY match), so a mixed PR emits both."
            );
        }
    }
}

/// The VM matrix is skipped per-job, and only for paths it cannot speak to.
///
/// This is the other half of the fix above: dropping `paths-ignore` must not
/// mean running hours of self-hosted VM tests to validate a doc typo. Each
/// expensive job is gated on `changes.outputs.code`, and Summary keeps gating
/// them — a skipped `needs` is already treated as non-failure by the Summary
/// step, while a failed one still fails it.
#[test]
fn expensive_jobs_are_gated_on_the_changes_job() {
    let ci = parse_workflow("ci.yml");
    let jobs = ci
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("ci.yml has no `jobs:` mapping");

    let changes = jobs
        .get(Value::from("changes"))
        .expect("ci.yml has no `changes` job to decide whether the matrix is meaningful");
    let detect = format!("{changes:?}\n{}", changes_scripts());
    for ignored in [
        "scripts/claude-assistant/",
        ".github/workflows/claude",
        ".claude/",
        "docs/",
        "*.md",
    ] {
        assert!(
            detect.contains(ignored),
            "the `changes` job no longer recognises `{ignored}` as a path the VM matrix cannot \
             speak to, so PRs touching only it will run the full matrix"
        );
    }

    for job in [
        "lint",
        "packaging",
        "fc-mock",
        "host",
        "host-root",
        "container",
    ] {
        let cond = jobs
            .get(Value::from(job))
            .and_then(|j| j.get("if"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("ci.yml job `{job}` has no `if:` gate"));
        assert!(
            cond.contains("needs.changes.outputs.code == 'true'"),
            "ci.yml job `{job}` is not gated on the `changes` job, so a docs-only PR runs it"
        );
        // A substring check tests presence, not effect: prefixing `false && `
        // keeps the asserted text intact while the condition evaluates false on
        // every PR -- the job never runs again and its absence reads as green.
        // Mutation testing walked that straight past this assertion. Nothing
        // legitimate ever puts a constant boolean in a gate, so reject any.
        // Whitespace-normalized once, so `false  &&` and `false &&` read alike.
        let normalized = cond.split_whitespace().collect::<Vec<_>>().join(" ");
        for poison in ["false &&", "&& false", "false ||", "|| true", "true ||"] {
            assert!(
                !normalized.contains(poison),
                "ci.yml job `{job}`'s gate contains the constant `{poison}`: the condition \
                 mentions the changes output but can never (or always) run regardless of it"
            );
        }
    }
}

/// `.github/workflows/claude*.yml` changes must get a check that can fail.
///
/// Those files are exactly the ones the VM matrix says nothing about, so they
/// skip it — which must not decay into "nothing checks them". `actionlint`
/// lives in ci.yml (not in claude-lint.yml) precisely so `Summary` gates it:
/// for a claude-workflow-only PR it is the one gating job that still runs.
#[test]
fn workflow_changes_get_a_relevant_gated_check() {
    let ci = parse_workflow("ci.yml");
    let jobs = ci
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("ci.yml has no `jobs:` mapping");

    let actionlint = jobs.get(Value::from("actionlint")).expect(
        "ci.yml no longer defines an `actionlint` job, so a workflow-only PR skips the \
                 matrix and nothing else can fail for it",
    );
    // Gated only on whether this run tests anything (a draft or a lower stack PR
    // does not), never on which paths changed: workflow-only PRs are exactly the
    // case it exists to cover.
    assert_eq!(
        actionlint.get("if").and_then(Value::as_str),
        Some("${{ needs.changes.outputs.run == 'true' }}"),
        "the `actionlint` job must be gated on `changes.outputs.run` alone"
    );

    let needs: Vec<String> = jobs
        .get(Value::from("summary"))
        .and_then(|s| s.get("needs"))
        .and_then(Value::as_sequence)
        .expect("ci.yml `summary` job has no `needs:` list")
        .iter()
        .map(|v| v.as_str().expect("needs entry").to_string())
        .collect();
    assert!(
        needs.iter().any(|n| n == "actionlint"),
        "`actionlint` is defined but is not in `summary.needs`, so Summary can go green while \
         it fails"
    );
}

/// Summary must be able to pass when the VM matrix is skipped.
///
/// Making Summary run on every PR (so it can be a required check) means it now
/// runs for PRs where `changes` skips the matrix. Its artifact steps analyse
/// that matrix's output, and `analyze_ci_vms.py` exits non-zero on an empty
/// directory — so on the first docs-only PR after that change, Summary failed
/// at `Analyze CI run` while every gating job was correctly skipped. A
/// required check that cannot pass for a whole class of PR blocks them all.
#[test]
fn summary_artifact_steps_are_gated_on_the_changes_job() {
    let ci = parse_workflow("ci.yml");
    let steps = workflow_job(&ci, "summary")
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("ci.yml `summary` job has no steps");

    let mut checked = 0usize;
    for step in steps {
        let name = step.get("name").and_then(Value::as_str).unwrap_or("");
        let uses = step.get("uses").and_then(Value::as_str).unwrap_or("");
        let touches_artifacts = uses.contains("download-artifact") || name == "Analyze CI run";
        if !touches_artifacts {
            continue;
        }
        checked += 1;
        let cond = step
            .get("if")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("summary step `{name}` has no `if:` gate"));
        assert!(
            cond.contains("needs.changes.outputs.code == 'true'"),
            "summary step `{name}` consumes the VM matrix's artifacts but is not gated on the \
             `changes` job, so it runs — and fails on an empty artifact directory — for every \
             PR that skips the matrix"
        );
    }

    assert!(
        checked >= 2,
        "expected to find the download-artifact and Analyze CI run steps in `summary`; found \
         {checked}, so this test is not inspecting what it claims"
    );
}

/// Every self-hosted job that runs podman must clear the DEFAULT rootless store
/// before tests — ONCE, and only after its containers config is fully written.
/// The AMI can bake a contaminated store (it is snapshotted from the RUNNING
/// builder since 8a9c564f), and the first `podman build` that resolves to it
/// dies with `chown .../overlay/l: operation not permitted` (#792/#805,
/// 2026-08-12). Placement matters as much as presence: invoked BEFORE the
/// config writes, the script's `podman system reset` tore state down against
/// the wrong layout and every later podman call failed with "database static
/// dir ... does not match" (exit 125 before any test ran, 2026-08-13). The
/// pinned invariant is therefore "immediately after every `podman system
/// migrate`", which is the last line of each job's podman configuration.
#[test]
fn self_hosted_setup_steps_clear_the_default_podman_store() {
    let ci = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/.github/workflows/ci.yml"
    ))
    .expect("read ci.yml");
    let migrates = ci.matches("podman system migrate").count();
    let hygiene = ci.matches("runner-podman-hygiene.sh").count();
    assert_eq!(
        migrates, hygiene,
        "every `podman system migrate` ({migrates}) must be followed by \
         scripts/runner-podman-hygiene.sh (found {hygiene} calls); a job without it inherits \
         the AMI's contaminated default store, and a call anywhere else runs against the \
         wrong storage config"
    );
    assert!(
        hygiene >= 3,
        "expected at least 3 wired jobs, found {hygiene}"
    );
    // Adjacency within the STEP, not just equal counts: global substring
    // counting can pass when one setup block loses its call and a comment
    // elsewhere adds an occurrence. Bound each check at the next step header.
    for (idx, _) in ci.match_indices("podman system migrate") {
        let rest = &ci[idx..];
        let step_end = rest.find("\n      - name:").unwrap_or(rest.len());
        // The hygiene call must be the NEXT executable line (comments allowed):
        // an intervening command could recreate podman state after the heal.
        let next_command = rest[..step_end]
            .split_once('\n')
            .map(|(_, following)| following)
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'));
        assert_eq!(
            next_command,
            Some("./fcvm/scripts/runner-podman-hygiene.sh"),
            "a `podman system migrate` at byte {idx} is not immediately followed by \
             the hygiene invocation"
        );
    }
}

/// The hygiene script must heal a poisoned graphroot state db WITHOUT touching
/// the image layers — the persistent volume's expensive content.
///
/// RED-verified against the previous script version (podman system reset +
/// default-store rm): reset either refused on the very mismatch it was meant
/// to clear ("database static dir \"\" does not match", 2026-08-13, every
/// arm64 job) or, where the db was healthy, deleted the layer cache this test
/// pins as preserved.
#[test]
fn hygiene_script_heals_state_db_and_preserves_layers() {
    let tmp = tempfile::tempdir().expect("create fixture home");
    let home = tmp.path();

    // Fixture: a configured graphroot carrying a state db and an image layer.
    let graphroot = home.join("graphroot");
    std::fs::create_dir_all(graphroot.join("libpod")).unwrap();
    std::fs::write(graphroot.join("libpod/bolt_state.db"), b"poisoned").unwrap();
    std::fs::write(graphroot.join("db.sql"), b"poisoned").unwrap();
    std::fs::create_dir_all(graphroot.join("overlay/abc123")).unwrap();
    std::fs::write(graphroot.join("overlay/abc123/layer"), b"cached layer").unwrap();
    let conf_dir = home.join(".config/containers");
    std::fs::create_dir_all(&conf_dir).unwrap();
    std::fs::write(
        conf_dir.join("storage.conf"),
        format!(
            "[storage]\ndriver = \"overlay\"\ngraphroot = \"{}\"\n",
            graphroot.display()
        ),
    )
    .unwrap();
    // And an AMI-style default store dropping.
    let default_store = home.join(".local/share/containers");
    std::fs::create_dir_all(default_store.join("storage/overlay/l")).unwrap();

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scripts/runner-podman-hygiene.sh"
    );
    let out = std::process::Command::new(script)
        .env("HOME", home)
        // Fixture home: the script's passwd-match guard would (correctly)
        // refuse it; the override is the documented test entry.
        .env("FCVM_HYGIENE_HOME_OVERRIDE", "1")
        .output()
        .expect("run hygiene script");
    assert!(
        out.status.success(),
        "hygiene script failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !graphroot.join("libpod").exists(),
        "poisoned libpod db dir must be removed"
    );
    assert!(
        !graphroot.join("db.sql").exists(),
        "poisoned sqlite db must be removed"
    );
    assert!(
        graphroot.join("overlay/abc123/layer").exists(),
        "image layers are the persistent cache and must survive hygiene"
    );
    assert!(
        !default_store.exists(),
        "the default rootless store is a dropping and must be removed"
    );
}

/// The privileged sweep must refuse a HOME that is not this user's passwd
/// home — a stray HOME export would otherwise aim `sudo rm -rf` at an
/// arbitrary directory. Red-verified against the pre-guard script version:
/// it deleted the fixture store instead of refusing.
#[test]
fn hygiene_script_refuses_a_home_that_is_not_the_users() {
    let tmp = tempfile::tempdir().expect("create fixture home");
    let home = tmp.path();
    let default_store = home.join(".local/share/containers");
    std::fs::create_dir_all(&default_store).unwrap();

    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scripts/runner-podman-hygiene.sh"
    );
    let out = std::process::Command::new(script)
        .env("HOME", home)
        .env_remove("FCVM_HYGIENE_HOME_OVERRIDE")
        .output()
        .expect("run hygiene script");
    assert!(
        !out.status.success(),
        "a HOME that does not match the passwd entry must be refused"
    );
    assert!(
        default_store.exists(),
        "nothing may be deleted when the guard refuses"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not match"),
        "stderr must say why: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run ci.yml's own `case "$f" in … esac` against a path and report how it
/// classified it.
///
/// This lifts the SHIPPED globs out of the workflow rather than restating them,
/// because the defect this guards is an ordering bug between two arms that are
/// individually correct. A restatement would have the same ordering as whatever
/// the test author believed, and would pass.
fn classify_changed_path(path: &str) -> (bool, bool) {
    let run = changes_scripts();
    assert!(
        run.contains("case \"$f\" in"),
        "`changes` no longer classifies paths with a `case` — update this test"
    );

    let start = run.find("case \"$f\" in").expect("case start");
    let end = run[start..].find("esac").expect("unterminated case") + start + "esac".len();
    let case_block = &run[start..end];

    // The arms echo their own diagnostics ("bench path: …"), which land on
    // stdout first, so key the result off a marker rather than off the leading
    // two words. Reading the first two words instead makes `bench path: f`
    // parse as code=`bench`, bench=`path:` — both false — which reports every
    // correctly-classified bench source file as a defect.
    let program = format!(
        "code=false\nbench=false\nf={path:?}\n{case_block}\necho \"CLASSIFIED $code $bench\"\n"
    );
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(&program)
        .output()
        .expect("run the extracted classifier");
    assert!(
        out.status.success(),
        "extracted classifier failed for {path}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let verdict = stdout
        .lines()
        .find_map(|l| l.strip_prefix("CLASSIFIED "))
        .unwrap_or_else(|| panic!("classifier printed no verdict for {path}: {stdout}"));
    let mut fields = verdict.split_whitespace();
    let code = fields.next() == Some("true");
    let bench = fields.next() == Some("true");
    (code, bench)
}

/// A markdown file under `bench/` must route to `bench-tests`, not vanish.
///
/// `case` globs match `/`, so `*.md` in the docs arm swallows
/// `bench/chromium/README.md` before the `bench/*` arm is ever considered. That
/// PR then reports `code=false bench=false`: every gating job skips and Summary
/// renders clean, while `bench/chromium/test_reqbench.py` carries lints that
/// read exactly those files —
/// `test_every_binomial_bound_matches_reqanalyze_clopper_pearson` (REVIEW.md),
/// `test_agents_md_jpeg_figures_match_the_record_run` (AGENTS.md),
/// `test_every_path_cited_in_a_doc_table_is_committed` (AGENTS.md, REVIEW.md)
/// and `test_the_readme_healthcheck_verification_actually_fails` (README.md).
///
/// So the one class of change those lints exist to catch is the one class that
/// runs nothing. That is the green-by-absence hole this file documents twice.
#[test]
fn a_bench_markdown_change_routes_to_the_bench_tests() {
    for path in [
        "bench/chromium/README.md",
        "bench/chromium/AGENTS.md",
        "bench/chromium/REVIEW.md",
        "bench/chromium/report/README.md",
    ] {
        let (code, bench) = classify_changed_path(path);
        assert!(
            bench,
            "`{path}` classified as code={code} bench={bench}: it matches the docs arm before \
             `bench/*`, so a PR touching only it gets zero gating jobs while bench lints that \
             read it exist"
        );
    }
}

/// The arms that surround `bench/*` must keep behaving as they did.
///
/// Reordering a `case` is exactly the kind of fix that trades one hole for
/// another, so pin both directions: bench code still routes to bench, ordinary
/// docs still skip everything, and source still runs the matrix.
#[test]
fn path_classification_holds_on_both_sides_of_the_bench_arm() {
    for (path, want_code, want_bench) in [
        ("bench/chromium/reqbench.py", false, true),
        ("bench/chromium/test_reqbench.py", false, true),
        // A workspace member under bench/: lint builds and formats it.
        ("bench/start-rate/pieces/src/drive.rs", true, true),
        // The tests that read these two have a job of their own
        // (a_linted_document_runs_its_tests_and_not_the_matrix).
        ("README.md", false, false),
        ("PERFORMANCE.md", false, false),
        // The Makefile is both code and the subject of MakefileBenchGraph.
        ("Makefile", true, true),
        ("AGENTS.md", false, false),
        ("docs/design.md", false, false),
        (".claude/skills/pr-workflow/SKILL.md", false, false),
        ("scripts/claude-assistant/index.ts", false, false),
        ("src/main.rs", true, false),
        ("scripts/scan-test-log.sh", true, false),
        // ci.yml holds bench-tests and its traced check, so it runs the bench job too.
        (".github/workflows/ci.yml", true, true),
        // fcvm builds fleet/core; the rest of fleet/ is outside the matrix.
        ("fleet/core/src/protocol.rs", true, false),
        ("fleet/core/Cargo.toml", true, false),
        ("fleet/potato/src/lib.rs", true, false),
        ("fleet/potato/Cargo.toml", true, false),
        ("fleet/renderer/src/render.cu", false, false),
        ("fleet/renderer/Makefile", false, false),
        ("fleet/tools/gpubox.sh", false, false),
        ("fleet/PROTOCOL.md", false, false),
        ("src/fleet/mod.rs", true, false),
    ] {
        let (code, bench) = classify_changed_path(path);
        assert_eq!(
            (code, bench),
            (want_code, want_bench),
            "`{path}` classified as code={code} bench={bench}, expected code={want_code} \
             bench={want_bench}"
        );
    }
}

/// Run the `changes` step's own script with a synthetic environment.
///
/// `gh` is never reached on the fail-open paths (they exit before the API
/// call), which is exactly what makes those paths testable here.
fn run_changes_step(event: &str) -> String {
    run_changes_step_with_files(event, None)
}

/// As `run_changes_step`, with a stand-in `gh` on PATH that reports `files` as the
/// pull request's changed files (`Some(&[])` reports none), so the pull_request
/// path runs end to end through its `$GITHUB_OUTPUT` writes.
fn run_changes_step_with_files(event: &str, files: Option<&[&str]>) -> String {
    // The `changes` job's `run:` step itself, which invokes scripts/ci-pr-scope.sh.
    let ci = parse_workflow("ci.yml");
    let run = workflow_job(&ci, "changes")
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`changes` job has no `steps:`")
        .iter()
        .filter_map(|s| s.get("run").and_then(Value::as_str))
        .find(|r| r.contains("scripts/ci-pr-scope.sh"))
        .expect("`changes` job no longer runs scripts/ci-pr-scope.sh — update this test")
        .to_string();

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "fcvm-changes-{}-{event}-{}",
        std::process::id(),
        CALLS.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let out_file = dir.join("github_output");
    std::fs::write(&out_file, "").expect("seed GITHUB_OUTPUT");

    let mut command = std::process::Command::new("bash");
    if let Some(files) = files {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).expect("stub bin dir");
        let gh = bin.join("gh");
        let mut script = String::from("#!/bin/sh\n");
        for f in files {
            script.push_str(&format!("printf '%s\\n' '{f}'\n"));
        }
        std::fs::write(&gh, script).expect("write stub gh");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).expect("chmod gh");
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", bin.display()));
    }
    // The stub answers every `gh api` call with the file list, so the query for PRs
    // stacked on this one finds no PR numbers and this PR is classified as a top PR
    // based on the default branch.
    let status = command
        .arg("-c")
        .arg(&run)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("EVENT", event)
        .env("GITHUB_OUTPUT", &out_file)
        .env("REPO", "o/r")
        .env("PR", "1")
        .env("DRAFT", "false")
        .env("HEAD_REPO", "o/r")
        .env("HEAD_REF", "example-branch")
        .env("HEAD_SHA", "0000000000000000000000000000000000000000")
        .env("BASE_REF", "main")
        .env("DEFAULT_BRANCH", "main")
        .output()
        .expect("run the changes step");
    assert!(
        status.status.success(),
        "changes step failed for event {event}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let outputs = std::fs::read_to_string(&out_file).expect("read GITHUB_OUTPUT");
    let _ = std::fs::remove_dir_all(&dir);
    outputs
}

/// A fail-open must open BOTH gates, not just the code one.
///
/// Both early exits write `code=true` and never write `bench` at all, so
/// `bench-tests` — gated on `needs.changes.outputs.bench == 'true'` — is
/// SKIPPED on push-to-main, `workflow_dispatch`, the `Build Kernels`
/// `workflow_run`, and on the "empty file list" path whose own comment says it
/// fails toward running the matrix. Summary treats skipped as non-failure, so
/// the bench lints this file routes PRs to would never run on main at all,
/// which matters precisely because the documented stacked-PR routine
/// force-merges with `--admin` after cancelling the PR-side run.
///
/// "Fail open" has to mean every gate, or it is just a differently-shaped hole.
#[test]
fn a_fail_open_opens_the_bench_gate_too() {
    for event in ["push", "workflow_dispatch", "workflow_run", "schedule"] {
        let outputs = run_changes_step(event);
        assert!(
            outputs.contains("code=true"),
            "event {event}: expected code=true, got {outputs:?}"
        );
        assert!(
            outputs.contains("bench=true"),
            "event {event}: fail-open set code but left bench unset, so bench-tests \
             is skipped and its lints never run: {outputs:?}"
        );
        assert!(
            outputs.contains("fleet=true"),
            "event {event}: fail-open left fleet unset, so fleet-renderer is skipped: {outputs:?}"
        );
        assert!(
            outputs.contains("docs=true"),
            "event {event}: fail-open left docs unset, so documented-commands is skipped: {outputs:?}"
        );
    }
    // A pull request whose file list comes back empty fails open the same way.
    let outputs = run_changes_step_with_files("pull_request", Some(&[]));
    for gate in ["code", "bench", "fleet", "docs"] {
        assert!(
            outputs.lines().any(|l| l == format!("{gate}=true")),
            "an empty changed-file list left `{gate}` closed: {outputs:?}"
        );
    }
}

/// A renderer-only pull request runs the renderer's host tests and not the VM matrix.
///
/// fleet/renderer is C++ and CUDA that fcvm never builds. Before the `fleet` output
/// its changes set no gate at all, so a renderer PR ran nothing that could fail for
/// it, and before #1206 it ran the five self-hosted VM jobs, none of which read it.
#[test]
fn a_renderer_change_runs_the_fleet_renderer_job_and_not_the_matrix() {
    for files in [
        &[
            "fleet/renderer/src/render.cu",
            "fleet/renderer/tests/test_host.cpp",
        ][..],
        &["fleet/renderer/README.md"][..],
        &["fleet/tools/gpubox.sh", "fleet/PROTOCOL.md"][..],
    ] {
        let outputs = run_changes_step_with_files("pull_request", Some(files));
        let lines: Vec<&str> = outputs.lines().collect();
        for (gate, want) in [("code", false), ("bench", false), ("fleet", true)] {
            assert!(
                lines.contains(&format!("{gate}={want}").as_str()),
                "{files:?}: expected {gate}={want}, got {outputs:?}"
            );
        }
    }
    // fleet/core is built by fcvm, so it runs the matrix; mixed with a renderer path, both.
    let outputs = run_changes_step_with_files(
        "pull_request",
        Some(&["fleet/core/src/protocol.rs", "fleet/renderer/src/scene.cpp"]),
    );
    assert!(
        outputs.lines().any(|l| l == "code=true") && outputs.lines().any(|l| l == "fleet=true"),
        "a PR touching fleet/core and fleet/renderer must run the matrix and fleet-renderer: \
         {outputs:?}"
    );
    // fleet-renderer's tests read fleet/core (the job's traced check found 85 of its
    // files among their reads), so fleet/core alone runs the job too.
    let outputs = run_changes_step_with_files("pull_request", Some(&["fleet/core/Cargo.toml"]));
    assert!(
        outputs.lines().any(|l| l == "fleet=true"),
        "a fleet/core change does not run fleet-renderer, whose tests read it: {outputs:?}"
    );
    // This file holds the job, so a change to it runs the job.
    let outputs = run_changes_step_with_files("pull_request", Some(&[".github/workflows/ci.yml"]));
    assert!(
        outputs.lines().any(|l| l == "fleet=true"),
        "a ci.yml-only change does not run fleet-renderer, so a broken job merges green: \
         {outputs:?}"
    );

    let ci = parse_workflow("ci.yml");
    let job = workflow_job(&ci, "fleet-renderer");
    let condition = job
        .get("if")
        .and_then(Value::as_str)
        .expect("`fleet-renderer` has no `if:`");
    assert!(
        condition.contains("needs.changes.outputs.fleet == 'true'"),
        "`fleet-renderer` does not gate on `changes.outputs.fleet` ({condition:?})"
    );
    assert_eq!(
        job.get("runs-on").and_then(Value::as_str),
        Some("ubuntu-24.04"),
        "`fleet-renderer` needs no KVM and must not take a self-hosted runner"
    );
    let script = format!("{:?}", job.get("steps"));
    assert!(
        script.contains("make -C fleet/renderer test-host"),
        "`fleet-renderer` no longer runs the renderer's host tests"
    );
    let summary_needs: Vec<&str> = workflow_job(&ci, "summary")
        .get("needs")
        .and_then(Value::as_sequence)
        .expect("`summary` has no needs")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        summary_needs.contains(&"fleet-renderer"),
        "`summary` does not depend on `fleet-renderer`, so a failing renderer test would not \
         fail the run's required check"
    );
}

/// README.md and PERFORMANCE.md are read by tests/test_documented_make_targets.rs, which
/// has its own job: a change to them runs it and not the VM matrix.
#[test]
fn a_linted_document_runs_its_tests_and_not_the_matrix() {
    for file in ["README.md", "PERFORMANCE.md"] {
        let outputs = run_changes_step_with_files("pull_request", Some(&[file]));
        let lines: Vec<&str> = outputs.lines().collect();
        for (gate, want) in [("code", "false"), ("docs", "true")] {
            assert!(
                lines.contains(&format!("{gate}={want}").as_str()),
                "{file}: expected {gate}={want}, got {outputs:?}"
            );
        }
    }

    let ci = parse_workflow("ci.yml");
    let job = workflow_job(&ci, "documented-commands");
    let condition = job.get("if").and_then(Value::as_str).unwrap_or_default();
    assert_eq!(
        condition, "${{ needs.changes.outputs.docs == 'true' }}",
        "`documented-commands` must run exactly when `changes.outputs.docs` does"
    );
    assert!(
        format!("{job:?}").contains("--test test_documented_make_targets"),
        "`documented-commands` does not run the tests that read the documents"
    );
    // Two more documents have a reader outside that file, run by name. A name that matches
    // nothing runs zero tests and passes, so each must still be a test in its source.
    for (source, test) in [
        (
            "fuse-pipe/src/client/mount.rs",
            "the_quickstart_guard_accepts_exactly_what_this_mount_accepts",
        ),
        (
            "tests/test_default_kernel_release.rs",
            "the_x86_64_nested_notes_describe_the_flow_that_works",
        ),
    ] {
        assert!(
            read_file(repo_root().join(source)).contains(&format!("fn {test}(")),
            "{source} has no test `{test}`; `documented-commands` names it"
        );
        assert!(
            format!("{job:?}").contains(test),
            "`documented-commands` does not run `{test}`"
        );
    }
    let needs = workflow_job(&ci, "summary")
        .get("needs")
        .and_then(Value::as_sequence)
        .expect("ci.yml `summary` job has no `needs:` list");
    assert!(
        needs
            .iter()
            .any(|n| n.as_str() == Some("documented-commands")),
        "`summary` does not depend on `documented-commands`, so its failure leaves Summary green"
    );
}

/// A change to the Minecraft tile program runs its tests (the `fleet-minecraft` job).
///
/// fleet/minecraft is its own Cargo workspace on a nightly toolchain, outside fcvm's, so lint
/// and the VM matrix never build it; without this job its tests ran only inside the host
/// image's build, after merge.
#[test]
fn a_minecraft_change_runs_the_fleet_minecraft_job() {
    let outputs =
        run_changes_step_with_files("pull_request", Some(&["fleet/minecraft/src/bots.rs"]));
    assert!(
        outputs.lines().any(|l| l == "fleet=true"),
        "a fleet/minecraft change does not run the fleet jobs: {outputs:?}"
    );
    let ci = parse_workflow("ci.yml");
    let job = workflow_job(&ci, "fleet-minecraft");
    let condition = job
        .get("if")
        .and_then(Value::as_str)
        .expect("`fleet-minecraft` has no `if:`");
    assert!(
        condition.contains("needs.changes.outputs.fleet == 'true'"),
        "`fleet-minecraft` does not gate on `changes.outputs.fleet` ({condition:?})"
    );
    let script = format!("{:?}", job.get("steps"));
    assert!(
        script.contains("make test-minecraft"),
        "`fleet-minecraft` no longer runs mctile's tests"
    );
    let summary_needs: Vec<&str> = workflow_job(&ci, "summary")
        .get("needs")
        .and_then(Value::as_sequence)
        .expect("`summary` has no needs")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        summary_needs.contains(&"fleet-minecraft"),
        "`summary` does not depend on `fleet-minecraft`, so a failing mctile test would not fail \
         the run's required check"
    );
}

/// A rename must be classified by where it came FROM as well as where it went.
///
/// `gh api ... --jq '.[].filename'` reports only the post-rename path, so
/// `git mv src/foo.rs bench/chromium/foo.rs` yields a single `bench/` entry:
/// `code` stays false, the whole VM matrix skips, and a tree that no longer
/// compiles is mergeable behind a green Summary. `previous_filename` is present
/// on exactly the renamed entries and is what closes it.
#[test]
fn renames_are_classified_by_their_source_path_too() {
    let script = changes_scripts();
    let at = script
        .find("pulls/$PR/files")
        .expect("`changes` no longer lists the pull request's changed files");
    let run = &script[at..];
    // Assert on the --jq ARGUMENT, not on the whole `run:` block. The block now
    // explains previous_filename in prose, so `run.contains("previous_filename")`
    // stayed true even with the query reverted to `.[].filename` -- a test that
    // could not fail for the defect it names.
    let jq = run
        .split("--jq")
        .nth(1)
        .and_then(|rest| {
            let rest = rest.trim_start();
            let quote = rest.chars().next()?;
            rest[1..].split(quote).next()
        })
        .expect("the changed-file step no longer passes a --jq expression");
    assert!(
        jq.contains("previous_filename"),
        "the changed-file --jq expression is {jq:?}, which reads only the post-rename \
         path, so moving a source file into bench/ or docs/ hides it from the \
         classifier and skips the whole matrix"
    );
}

/// The `changes` job must actually EMIT every output the matrix gates on.
///
/// `expensive_jobs_are_gated_on_the_changes_job` checks the CONSUMER side: that
/// each expensive job's `if:` reads `needs.changes.outputs.code`. Nothing checked
/// the PRODUCER side, and the two are wired together by string equality across
/// three places:
///
///   the detect script:  echo "code=$code" >> "$GITHUB_OUTPUT"
///   the job's outputs:  code: ${{ steps.detect.outputs.code }}
///   every consumer:     needs.changes.outputs.code
///
/// A one-character typo in the middle line -- `steps.detect.outputs.cod` -- makes
/// `needs.changes.outputs.code` evaluate to the empty string on every PR. lint,
/// packaging, fc-mock, host, host-root and container all skip, and `summary`
/// goes GREEN having run only actionlint. A complete CI bypass, from one
/// character, that the whole suite passes through: the classification tests lift
/// the `case` block out and append their own marker, so they never execute the
/// output writes at all, and `actionlint -shellcheck=` exits 0.
///
/// Found by mutation testing, not by reading. Both variants -- the typo and
/// deleting the `echo` -- left 21/21 tests passing.
#[test]
fn the_changes_job_emits_every_output_the_matrix_gates_on() {
    let ci = parse_workflow("ci.yml");
    let jobs = ci
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("ci.yml has no `jobs:` mapping");
    let changes = jobs
        .get(Value::from("changes"))
        .and_then(Value::as_mapping)
        .expect("ci.yml has no `changes` job");

    // The changes job's steps and the scope script they run: this is where the
    // GITHUB_OUTPUT writes live.
    let scripts = changes_scripts();

    let declared = changes
        .get(Value::from("outputs"))
        .and_then(Value::as_mapping)
        .expect(
            "the `changes` job declares no `outputs:`, so nothing it computes reaches the matrix",
        );

    for (name, expr) in declared {
        let name = name.as_str().expect("output name is not a string");
        let expr = expr.as_str().unwrap_or_default();
        // The declared expression must reference a step output of the SAME name.
        // A typo here is invisible at runtime: GitHub yields "" rather than an error.
        assert!(
            expr.contains(&format!("outputs.{name}")),
            "`changes` declares output `{name}` as `{expr}`, which does not read \
             `outputs.{name}`. Every consumer of `needs.changes.outputs.{name}` will see the \
             empty string, so its gated jobs skip and `summary` goes green having run nothing."
        );
        // `emit` writes each output from its positional argument. A declared
        // output the function does not write is the empty string to every consumer.
        let position = [
            "run", "reason", "code", "bench", "fleet", "web", "confine", "docs",
        ]
        .iter()
        .position(|k| *k == name)
        .unwrap_or_else(|| panic!("`changes` declares `{name}`, which `emit` does not write"))
            + 1;
        assert!(
            scripts.contains(&format!("echo \"{name}=${position}\"")),
            "`emit` does not write `{name}` from argument {position}, so its consumers read \
             the empty string and every job gated on it skips while `summary` goes green"
        );
    }
    // The classifier's verdict reaches the gates from the COMPUTED variables. An
    // earlier version accepted any write of `code=`, so deleting the main write
    // still passed because the fail-open branches covered for it; mutation testing
    // exposed that. The fail-open branches are pinned in
    // fleet_web_changes_run_the_fleet_web_job.
    assert!(
        scripts
            .contains("emit true \"$scope\" \"$code\" \"$bench\" \"$fleet\" \"$web\" \"$confine\""),
        "the classifier's own verdict is not emitted from $code, $bench, $fleet, $web and $confine"
    );

    // And the reverse: nothing may gate on an output `changes` does not declare.
    let whole = std::fs::read_to_string(workflow_path("ci.yml")).expect("ci.yml is unreadable");
    let mut consumed: Vec<String> = Vec::new();
    let mut rest = whole.as_str();
    while let Some(at) = rest.find("needs.changes.outputs.") {
        rest = &rest[at + "needs.changes.outputs.".len()..];
        let key: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !key.is_empty() && !consumed.contains(&key) {
            consumed.push(key);
        }
    }
    assert!(
        !consumed.is_empty(),
        "no job reads `needs.changes.outputs.*` any more, so the classifier gates nothing"
    );
    for key in &consumed {
        assert!(
            declared.contains_key(Value::from(key.as_str())),
            "a job gates on `needs.changes.outputs.{key}`, which the `changes` job does not \
             declare. That expression is the empty string, so the job never runs and its \
             absence reads as success."
        );
    }
}

/// Every apt-get call in a self-hosted job goes through `scripts/ci-apt-get.sh`.
///
/// A self-hosted runner is a freshly booted instance, and its boot-time apt can still hold a
/// lock when the job starts. On 2026-09-13 Host-arm64 on #921 was assigned 74 s after its
/// runner launched and failed in "Install dependencies" with
/// `E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 3180 (apt)`.
/// A bare `sudo apt-get` fails on a held lock; the script waits for it.
#[test]
fn self_hosted_apt_calls_wait_for_apt_locks() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let entries =
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));

    let mut checked = 0usize;
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let wf: Value = serde_norway::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{name} is not valid YAML: {e}"));
        let Some(jobs) = wf.get("jobs").and_then(Value::as_mapping) else {
            continue;
        };
        for (job_name, job) in jobs {
            let runs_on = job
                .get("runs-on")
                .map(|v| format!("{v:?}"))
                .unwrap_or_default();
            if !runs_on.contains("self-hosted") {
                continue;
            }
            let job_label = job_name.as_str().unwrap_or("<job>");
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            for step in steps {
                let Some(run) = step.get("run").and_then(Value::as_str) else {
                    continue;
                };
                for line in run.lines().map(|l| l.split('#').next().unwrap_or("")) {
                    if !line.contains("apt-get") {
                        continue;
                    }
                    checked += 1;
                    assert!(
                        !line
                            .replace("./fcvm/scripts/ci-apt-get.sh", "")
                            .contains("apt-get"),
                        "{name}: self-hosted job `{job_label}` calls apt-get directly: `{}`. \
                         A boot-time apt on a fresh runner can hold the dpkg or lists lock, and \
                         apt-get fails on it at once. Use ./fcvm/scripts/ci-apt-get.sh.",
                        line.trim()
                    );
                    // The path is relative to the workspace root, where `path: fcvm` checks
                    // the repo out.
                    assert!(
                        step.get("working-directory").is_none(),
                        "{name}: job `{job_label}` calls ./fcvm/scripts/ci-apt-get.sh from a step \
                         with a working-directory, where that path does not resolve"
                    );
                }
            }
        }
    }
    assert!(
        checked > 0,
        "found no apt-get calls in self-hosted jobs to inspect. The walk is broken, and a check \
         that inspects nothing must not report success"
    );
}

/// `scripts/ci-apt-get.sh` retries a held apt lock until its deadline, and not a failure that
/// is neither a held lock nor a mirror's 5xx refusal (that one has its own test below).
///
/// Driven with a fake apt-get that records its arguments and plays one outcome per call:
/// `lock` prints apt's held-lock error, `other` prints a different error (both exit 100),
/// and anything else exits 0.
#[test]
fn ci_apt_get_retries_a_held_lock_and_not_other_failures() {
    use std::os::unix::fs::PermissionsExt;

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-get.sh");
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-get-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        r#"#!/bin/bash
d=$(dirname "$0")
echo "$*" >> "$d/calls"
step=$(sed -n "$(wc -l < "$d/calls")p" "$d/plan")
case "$step" in
  lock) echo 'E: Could not get lock /var/lib/apt/lists/lock. It is held by process 3180 (apt)'; exit 100 ;;
  other) echo 'E: Unable to locate package no-such-package'; exit 100 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = |plan: &[&str], wait_s: &str| -> (i32, Vec<String>) {
        let _ = std::fs::remove_file(dir.join("calls"));
        std::fs::write(dir.join("plan"), plan.join("\n") + "\n").unwrap();
        let out = std::process::Command::new("bash")
            .arg(&script)
            .arg("update")
            .env("APT_GET", &fake)
            .env("SUDO", "")
            .env("APT_UPDATE_LIMIT_S", "0")
            .env("APT_DOWNLOAD_LIMIT_S", "0")
            .env("RUNNER_TEMP", &dir)
            .env("APT_LOCK_RETRY_S", "0")
            .env("APT_LOCK_WAIT", wait_s)
            .output()
            .expect("bash must be runnable");
        let calls = std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        (out.status.code().unwrap_or(-1), calls)
    };

    let (code, calls) = run(&["lock", "lock", "ok"], "60");
    assert_eq!(
        code, 0,
        "a lock released after two attempts must end in success: {calls:?}"
    );
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| c.starts_with("-o DPkg::Lock::Timeout=") && c.ends_with(" update")),
        "every attempt must pass the dpkg lock timeout and the caller's arguments: {calls:?}"
    );

    let (code, calls) = run(&["other", "ok"], "60");
    assert_eq!(
        code, 100,
        "a failure that is not a held lock is apt-get's answer: {calls:?}"
    );
    assert_eq!(calls.len(), 1, "it must not be retried: {calls:?}");

    let held = vec!["lock"; 20];
    let (code, calls) = run(&held, "0");
    assert_eq!(
        code, 100,
        "a lock still held at the deadline must fail with apt-get's status: {calls:?}"
    );
    assert_eq!(calls.len(), 1, "{calls:?}");

    // A retry sleep that crosses the deadline ends the wait. Checking the deadline only before
    // the sleep started one more apt-get after it had passed (CodeRabbit on #925).
    let _ = std::fs::remove_file(dir.join("calls"));
    std::fs::write(dir.join("plan"), held.join("\n") + "\n").unwrap();
    let out = std::process::Command::new("bash")
        .arg(&script)
        .arg("update")
        .env("APT_GET", &fake)
        .env("SUDO", "")
        .env("RUNNER_TEMP", &dir)
        .env("APT_LOCK_RETRY_S", "2")
        .env("APT_LOCK_WAIT", "1")
        .output()
        .expect("bash must be runnable");
    let calls: Vec<String> = std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        out.status.code(),
        Some(100),
        "the last apt-get status is returned: {calls:?}"
    );
    assert_eq!(
        calls.len(),
        1,
        "no apt-get attempt may start after the sleep crossed the deadline: {calls:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `scripts/ci-apt-get.sh` retries a fetch the mirror refused with a 5xx status, and after
/// its bounded tries moves the rest of the job to the primary Ubuntu archive without changing
/// the runner's sources (#2184: the regional EC2 mirror answered 503 for hours at a time).
///
/// The fake apt-get records its arguments and plays one outcome per call: `refused` prints
/// apt's 503 lines and exits 100, anything else exits 0.
#[test]
fn ci_apt_get_moves_to_the_primary_archive_when_the_regional_mirror_refuses() {
    use std::os::unix::fs::PermissionsExt;

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-get.sh");
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-get-5xx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        r#"#!/bin/bash
d=$(dirname "$0")
echo "$*" >> "$d/calls"
step=$(sed -n "$(wc -l < "$d/calls")p" "$d/plan")
case "$step" in
  refused)
    echo 'Err:1 http://us-east-2.ec2.archive.ubuntu.com/ubuntu noble/universe amd64 musl-tools amd64 1.2.4-2'
    echo '  503  Service Unavailable [IP: 192.0.2.1 80]'
    echo 'E: Failed to fetch http://us-east-2.ec2.archive.ubuntu.com/ubuntu/pool/universe/m/musl/musl-tools_1.2.4-2_amd64.deb  503  Service Unavailable [IP: 192.0.2.1 80]'
    exit 100 ;;
  warned)
    echo 'Err:2 http://archive.ubuntu.com/ubuntu noble InRelease'
    echo '  503  Service Unavailable [IP: 192.0.2.1 80]'
    echo 'W: Failed to fetch http://archive.ubuntu.com/ubuntu/dists/noble/InRelease  503  Service Unavailable [IP: 192.0.2.1 80]'
    echo 'W: Some index files failed to download. They have been ignored, or old ones used instead.'
    exit 0 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The runner's sources as an EC2 amd64 Ubuntu 24.04 image has them.
    let regional = "Types: deb\nURIs: http://us-east-2.ec2.archive.ubuntu.com/ubuntu/\n\
                    Suites: noble noble-updates\nComponents: main universe\n\n\
                    Types: deb\nURIs: http://security.ubuntu.com/ubuntu/\nSuites: noble-security\n";
    let etc = dir.join("etc-apt");
    std::fs::create_dir_all(etc.join("sources.list.d")).unwrap();
    std::fs::write(etc.join("sources.list"), "# moved to sources.list.d\n").unwrap();
    std::fs::write(etc.join("sources.list.d/ubuntu.sources"), regional).unwrap();
    let primary_etc = dir.join("etc-apt-primary");
    std::fs::create_dir_all(primary_etc.join("sources.list.d")).unwrap();
    std::fs::write(
        primary_etc.join("sources.list.d/ubuntu.sources"),
        regional.replace("us-east-2.ec2.archive.", "archive."),
    )
    .unwrap();

    let job = dir.join("runner-temp");
    let fallback = job.join("ci-apt-get-primary-archive");
    let run = |plan: &[&str], etc: &std::path::Path, args: &[&str]| -> (i32, Vec<String>, String) {
        let _ = std::fs::remove_file(dir.join("calls"));
        std::fs::write(dir.join("plan"), plan.join("\n") + "\n").unwrap();
        let out = std::process::Command::new("bash")
            .arg(&script)
            .args(args)
            .env("APT_GET", &fake)
            .env("SUDO", "")
            .env("APT_ETC", etc)
            .env("APT_UPDATE_LIMIT_S", "0")
            .env("APT_DOWNLOAD_LIMIT_S", "0")
            .env("RUNNER_TEMP", &job)
            .env("APT_LOCK_RETRY_S", "0")
            .env("APT_FETCH_RETRY_S", "0")
            .output()
            .expect("bash must be runnable");
        let calls = std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        (
            out.status.code().unwrap_or(-1),
            calls,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let fresh_job = || {
        let _ = std::fs::remove_dir_all(&job);
        std::fs::create_dir_all(&job).unwrap();
    };
    let on_primary =
        |c: &String| c.contains("Dir::Etc::sourcelist=") && c.contains("Dir::Etc::sourceparts=");
    let install = ["install", "-y", "musl-tools"];

    // A refusal that clears within the tries stays on the regional mirror.
    fresh_job();
    let (code, calls, err) = run(&["refused", "ok"], &etc, &install);
    assert_eq!(
        code, 0,
        "a refusal followed by a fetch must end in success: {calls:?} {err}"
    );
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!calls.iter().any(on_primary), "{calls:?}");
    assert!(
        !fallback.exists(),
        "no move to the primary archive was needed"
    );

    // A refusal on every try moves to the primary archive: update against it, then the command.
    fresh_job();
    let (code, calls, err) = run(
        &["refused", "refused", "refused", "ok", "ok"],
        &etc,
        &install,
    );
    assert_eq!(
        code, 0,
        "the primary archive must take over: {calls:?} {err}"
    );
    assert_eq!(
        calls.len(),
        5,
        "three tries on the regional mirror, then update and install: {calls:?}"
    );
    assert!(!calls[..3].iter().any(on_primary), "{calls:?}");
    assert!(
        calls[3].ends_with(" update") && on_primary(&calls[3]),
        "{calls:?}"
    );
    assert!(
        calls[4].ends_with(" install -y musl-tools") && on_primary(&calls[4]),
        "{calls:?}"
    );
    assert!(
        calls[4].contains(&format!(
            "Dir::Etc::sourcelist={}/sources.list",
            fallback.display()
        )),
        "{calls:?}"
    );
    // The primary archive's package lists are its own: an update against it must not remove
    // the regional mirror's lists from the system directory, and a system update must not
    // remove its lists (Codex CLI review of #2354).
    assert!(
        calls[3..]
            .iter()
            .all(|c| c.contains(&format!("Dir::State::lists={}/lists", fallback.display()))),
        "{calls:?}"
    );
    assert!(fallback.join("lists/partial").is_dir());
    let copied = std::fs::read_to_string(fallback.join("sources.list.d/ubuntu.sources")).unwrap();
    assert!(
        copied.contains("URIs: http://archive.ubuntu.com/ubuntu/")
            && copied.contains("URIs: http://security.ubuntu.com/ubuntu/")
            && !copied.contains(".ec2."),
        "the copy must name the primary archive and keep the other sources: {copied}"
    );
    assert_eq!(
        std::fs::read_to_string(etc.join("sources.list.d/ubuntu.sources")).unwrap(),
        regional,
        "the runner's own sources must not change"
    );

    // A later call in the same job stays on the primary archive, with no second update.
    let (code, calls, err) = run(&["ok"], &etc, &install);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(on_primary(&calls[0]), "{calls:?}");

    // apt-get update exits 0 when an index fetch was refused, with W: lines. Such an update
    // of the primary archive is retried, not recorded as done, so the install does not run
    // on lists that update did not fetch (Codex CLI review of #2354).
    fresh_job();
    let (code, calls, err) = run(
        &["refused", "refused", "refused", "warned", "ok", "ok"],
        &etc,
        &install,
    );
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(
        calls.len(),
        6,
        "an update that warned of a 5xx is tried again before the install: {calls:?}"
    );
    assert!(
        calls[3].ends_with(" update") && calls[4].ends_with(" update"),
        "{calls:?}"
    );
    assert!(calls[5].ends_with(" install -y musl-tools"), "{calls:?}");

    // An update of the primary archive that warns on every try leaves the install unrun and
    // fails.
    fresh_job();
    let mut plan = vec!["refused"; 3];
    plan.extend(["warned"; 10]);
    let (code, calls, err) = run(&plan, &etc, &install);
    assert_ne!(code, 0, "the install never ran: {calls:?} {err}");
    assert_eq!(calls.len(), 6, "{calls:?}");
    assert!(
        calls[3..].iter().all(|c| c.ends_with(" update")),
        "{calls:?}"
    );
    assert!(!fallback.join("updated").exists());

    // `update` refused everywhere: the primary archive gets its own bounded tries, then the
    // status is apt-get's.
    fresh_job();
    let refused = vec!["refused"; 20];
    let (code, calls, err) = run(&refused, &etc, &["update"]);
    assert_eq!(code, 100, "{calls:?} {err}");
    assert_eq!(
        calls.len(),
        6,
        "three tries on each mirror and no more: {calls:?}"
    );
    assert!(
        calls[3..]
            .iter()
            .all(|c| on_primary(c) && c.ends_with(" update")),
        "{calls:?}"
    );

    // Sources with no regional mirror have nothing to fall back to.
    fresh_job();
    let (code, calls, err) = run(&refused, &primary_etc, &install);
    assert_eq!(code, 100, "{calls:?} {err}");
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(!calls.iter().any(on_primary), "{calls:?}");
    assert!(!fallback.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

/// The lock wait is 600 s by default and 120 s on a GitHub-hosted runner, where no boot-time apt
/// holds a lock and a try stopped before any fetch is stuck, not waiting. The fake apt-get
/// prints the lock timeout it was given, which the script sets to the time left of the wait.
#[test]
fn ci_apt_get_waits_less_for_a_lock_on_a_hosted_runner() {
    use std::os::unix::fs::PermissionsExt;
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-get.sh");
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-get-wait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        "#!/bin/bash\necho \"$*\" > \"$(dirname \"$0\")/args\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let timeout_given = |env: Option<&str>, wait: Option<&str>| -> u64 {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(&script)
            .arg("update")
            .env("APT_GET", &fake)
            .env("SUDO", "")
            .env("RUNNER_TEMP", &dir)
            .env_remove("APT_LOCK_WAIT")
            .env_remove("RUNNER_ENVIRONMENT");
        if let Some(e) = env {
            cmd.env("RUNNER_ENVIRONMENT", e);
        }
        if let Some(w) = wait {
            cmd.env("APT_LOCK_WAIT", w);
        }
        assert!(cmd.status().unwrap().success());
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        args.split("DPkg::Lock::Timeout=")
            .nth(1)
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no lock timeout in {args:?}"))
    };
    // The first call gets the whole wait, less the seconds the script itself has used.
    assert!((599..=600).contains(&timeout_given(None, None)));
    assert!((599..=600).contains(&timeout_given(Some("self-hosted"), None)));
    assert!((119..=120).contains(&timeout_given(Some("github-hosted"), None)));
    assert!((299..=300).contains(&timeout_given(Some("github-hosted"), Some("300"))));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A PATH whose `timeout` runs the command with `LIMITED` set and ends nothing itself, so a fake
/// apt-get knows that it has a limit and plays the end of it. It takes no limit but the two the
/// tests give the script, 61 s for an update and 62 s for a download.
fn path_with_a_fake_timeout(dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("timeout");
    std::fs::write(
        &fake,
        "#!/bin/bash\n[[ $1 == --kill-after=* && $2 == 6[12] ]] || exit 125\nshift 2\n\
         LIMITED=1 exec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// `scripts/ci-apt-get.sh` moves the job to the primary Ubuntu archive when a fetch is too slow,
/// not only when it is refused, and never kills an install after its unpack began.
///
/// On 2026-12-22 two hosted jobs spent their 20 minutes in the downloads of an `apt-get install`
/// from azure.archive.ubuntu.com at about 50 kB/s. The fake apt-get plays one outcome per call:
/// `slow` prints a `Get:` line and ends as `timeout` ends a command at its limit, `hang` does the
/// same without a `Get:` line, anything else exits 0. A `slow` or `hang` call that the script
/// gave no limit sleeps for a minute instead (`path_with_a_fake_timeout`). No limit runs on
/// the clock here: one of 0.3 s also killed healthy calls on a busy host.
#[test]
fn ci_apt_get_moves_to_the_primary_archive_when_a_fetch_is_too_slow() {
    use std::os::unix::fs::PermissionsExt;

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-get.sh");
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-get-slow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        r#"#!/bin/bash
d=$(dirname "$0")
echo "$*" >> "$d/calls"
step=$(sed -n "$(wc -l < "$d/calls")p" "$d/plan")
case "$step" in
  slow)
    echo 'Get:9 http://azure.archive.ubuntu.com/ubuntu noble/universe amd64 libcodec2-1.2 amd64 1.2.0-2build1 [8998 kB]'
    [ -z "${LIMITED:-}" ] || exit 124
    exec sleep 60 ;;
  hang)
    [ -z "${LIMITED:-}" ] || { sleep 0.3; exit 124; }
    exec sleep 60 ;;
  stop) exit 137 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    // A GitHub-hosted Ubuntu 24.04 image names its mirrors in a list file.
    let hosted = "Types: deb\nURIs: mirror+file:/etc/apt/apt-mirrors.txt\n\
                  Suites: noble noble-updates noble-backports\nComponents: main universe\n";
    let etc = dir.join("etc-apt");
    std::fs::create_dir_all(etc.join("sources.list.d")).unwrap();
    std::fs::write(etc.join("sources.list.d/ubuntu.sources"), hosted).unwrap();
    let azure_etc = dir.join("etc-apt-azure");
    std::fs::create_dir_all(azure_etc.join("sources.list.d")).unwrap();
    std::fs::write(
        azure_etc.join("sources.list.d/ubuntu.sources"),
        "Types: deb\nURIs: http://azure.archive.ubuntu.com/ubuntu/\nSuites: noble\n",
    )
    .unwrap();
    let primary_etc = dir.join("etc-apt-primary");
    std::fs::create_dir_all(primary_etc.join("sources.list.d")).unwrap();
    std::fs::write(
        primary_etc.join("sources.list.d/ubuntu.sources"),
        "Types: deb\nURIs: http://archive.ubuntu.com/ubuntu/\nSuites: noble\n",
    )
    .unwrap();

    let job = dir.join("runner-temp");
    let fallback = job.join("ci-apt-get-primary-archive");
    let run_with = |plan: &[&str],
                    etc: &std::path::Path,
                    args: &[&str],
                    lock_wait: &str|
     -> (i32, Vec<String>, String) {
        let _ = std::fs::remove_file(dir.join("calls"));
        std::fs::write(dir.join("plan"), plan.join("\n") + "\n").unwrap();
        let out = std::process::Command::new("bash")
            .arg(&script)
            .args(args)
            .env("APT_GET", &fake)
            .env("SUDO", "")
            .env("APT_ETC", etc)
            .env("APT_LOCK_WAIT", lock_wait)
            .env("APT_ARCH", "amd64")
            .env("APT_UPDATE_LIMIT_S", "61")
            .env("APT_DOWNLOAD_LIMIT_S", "62")
            .env_remove("LIMITED")
            .env("PATH", path_with_a_fake_timeout(&dir))
            .env("RUNNER_TEMP", &job)
            .env("APT_LOCK_RETRY_S", "0")
            .env("APT_FETCH_RETRY_S", "0")
            .output()
            .expect("bash must be runnable");
        let calls = std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        (
            out.status.code().unwrap_or(-1),
            calls,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let run =
        |plan: &[&str], etc: &std::path::Path, args: &[&str]| run_with(plan, etc, args, "600");
    let fresh_job = || {
        let _ = std::fs::remove_dir_all(&job);
        std::fs::create_dir_all(&job).unwrap();
    };
    let on_primary = |c: &String| c.contains("Dir::Etc::sourcelist=");
    let download_only = |c: &String| c.contains("--download-only");
    let install = ["install", "-y", "ffmpeg"];

    // A healthy install is two calls: the download under a limit, then the install itself,
    // which finds every archive and has no limit to be killed by.
    fresh_job();
    let (code, calls, err) = run(&["ok", "ok"], &etc, &install);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        download_only(&calls[0]) && calls[0].ends_with("--download-only install -y ffmpeg"),
        "{calls:?}"
    );
    assert!(
        !download_only(&calls[1]) && calls[1].ends_with(" install -y ffmpeg"),
        "{calls:?}"
    );
    assert!(!fallback.exists());

    // A command that only prints or simulates is not split.
    fresh_job();
    let (code, calls, err) = run(&["ok"], &etc, &["install", "--print-uris", "-y", "ffmpeg"]);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(calls.len(), 1, "{calls:?}");

    // A download that is too slow on the mirror moves the job to the primary archive after one
    // try: update against it, the download, then the install, and the install call is the only
    // one that unpacks.
    fresh_job();
    let (code, calls, err) = run(&["slow", "ok", "ok", "ok"], &etc, &install);
    assert_eq!(
        code, 0,
        "the primary archive must take over: {calls:?} {err}"
    );
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(
        download_only(&calls[0]) && !on_primary(&calls[0]),
        "{calls:?}"
    );
    assert!(
        calls[1].ends_with(" update") && on_primary(&calls[1]),
        "{calls:?}"
    );
    assert!(
        download_only(&calls[2]) && on_primary(&calls[2]),
        "{calls:?}"
    );
    assert!(
        !download_only(&calls[3])
            && on_primary(&calls[3])
            && calls[3].ends_with(" install -y ffmpeg"),
        "{calls:?}"
    );
    assert!(
        err.contains("azure.archive.ubuntu.com")
            && err.contains("did not finish within the time limit")
            && err.contains("using the primary Ubuntu archive"),
        "the message must name the host and the move: {err}"
    );
    let copied = std::fs::read_to_string(fallback.join("sources.list.d/ubuntu.sources")).unwrap();
    assert!(
        copied.contains("URIs: http://archive.ubuntu.com/ubuntu/")
            && !copied.contains("mirror+file"),
        "the copy must name the primary archive: {copied}"
    );
    assert_eq!(
        std::fs::read_to_string(etc.join("sources.list.d/ubuntu.sources")).unwrap(),
        hosted,
        "the runner's own sources must not change"
    );

    // A host named in the sources, as azure.archive.ubuntu.com is, moves the same way.
    fresh_job();
    let (code, calls, err) = run(&["slow", "ok", "ok", "ok"], &azure_etc, &install);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert!(calls.iter().skip(1).all(on_primary), "{calls:?}");
    assert!(
        !std::fs::read_to_string(fallback.join("sources.list.d/ubuntu.sources"))
            .unwrap()
            .contains("azure"),
        "the copy must not name the slow host"
    );

    // Too slow on the primary archive as well: its own bounded tries, then exit 124 and no
    // unpack. A call that unpacks is one without --download-only that is not an update.
    fresh_job();
    let (code, calls, err) = run(&["slow", "ok", "slow", "slow"], &etc, &install);
    assert_eq!(code, 124, "{calls:?} {err}");
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(
        calls
            .iter()
            .all(|c| download_only(c) || c.ends_with(" update")),
        "nothing may be unpacked after a killed download: {calls:?}"
    );
    assert!(err.contains("giving up"), "{err}");

    // `apt-get update` is limited as a whole and moves the same way.
    fresh_job();
    let (code, calls, err) = run(&["slow", "ok"], &etc, &["update"]);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!on_primary(&calls[0]) && on_primary(&calls[1]), "{calls:?}");

    // Sources with no regional mirror have nothing to move to: the tries are the primary
    // archive's own, and the exit status is 124.
    fresh_job();
    let (code, calls, err) = run(&["slow", "slow"], &primary_etc, &install);
    assert_eq!(code, 124, "{calls:?} {err}");
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(!fallback.exists());

    // A limit that passes before any fetch began is a wait for a lock, not a slow mirror: the
    // try is repeated, with no move to the primary archive, until the lock deadline passes
    // (the same wait a held lock gets). timeout's SIGKILL status (137) counts as its 124.
    fresh_job();
    let (code, calls, err) = run(&["hang", "hang", "ok", "ok"], &etc, &install);
    assert_eq!(code, 0, "{calls:?} {err}");
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(!fallback.exists(), "no move to the primary archive");
    assert!(err.contains("most likely waiting for an apt lock"), "{err}");
    fresh_job();
    let (code, calls, err) = run_with(&["hang", "stop", "ok", "ok"], &etc, &install, "5");
    assert_eq!(code, 0, "137 is retried like 124: {calls:?} {err}");
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(!fallback.exists());
    // A lock that outlasts the deadline ends the job with 124, and still blames no mirror.
    fresh_job();
    let (code, calls, err) = run_with(&["hang"; 50], &etc, &install, "1");
    assert_eq!(code, 124, "{calls:?} {err}");
    assert!(!fallback.exists(), "no move to the primary archive");
    assert!(err.contains("the mirror is not blamed"), "{err}");

    // The primary archive for a GitHub-hosted arm64 image is ports.ubuntu.com.
    fresh_job();
    let _ = std::fs::remove_file(dir.join("calls"));
    std::fs::write(dir.join("plan"), "slow\nok\nok\nok\n").unwrap();
    let arm = std::process::Command::new("bash")
        .arg(&script)
        .args(install)
        .env("APT_GET", &fake)
        .env("SUDO", "")
        .env("APT_ETC", &etc)
        .env("APT_ARCH", "arm64")
        .env("APT_UPDATE_LIMIT_S", "61")
        .env("APT_DOWNLOAD_LIMIT_S", "62")
        .env_remove("LIMITED")
        .env("PATH", path_with_a_fake_timeout(&dir))
        .env("RUNNER_TEMP", &job)
        .env("APT_LOCK_RETRY_S", "0")
        .output()
        .unwrap();
    assert_eq!(arm.status.code(), Some(0));
    let copied = std::fs::read_to_string(fallback.join("sources.list.d/ubuntu.sources")).unwrap();
    assert!(
        copied.contains("URIs: http://ports.ubuntu.com/ubuntu-ports/"),
        "arm64 must move to ports.ubuntu.com: {copied}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// No job in any workflow calls apt-get itself. Every call goes through
/// `scripts/ci-apt-get.sh`, which moves a job to the primary archive when the mirror refuses or
/// is too slow, from the path where the job checked the repository out, and a step that runs it
/// under sudo passes RUNNER_TEMP on, so it shares the job's fallback.
#[test]
fn workflow_jobs_reach_apt_only_through_the_script() {
    // (workflow, job, why the job keeps raw apt-get)
    const EXCEPTIONS: &[(&str, &str, &str)] = &[
        // Gated on `eligible`, a small install, left as it is. The classifier job's checkout
        // is not one of these.
        ("claude.yml", "review", "gated on eligible, small install"),
        (
            "claude.yml",
            "manual-review",
            "gated on eligible, small install",
        ),
        ("claude.yml", "respond", "gated on eligible, small install"),
        ("claude.yml", "ci-fix", "gated on eligible, small install"),
    ];
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut checked = 0usize;
    let mut used_exceptions = BTreeSet::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("yml") {
            continue;
        }
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        let wf: Value = serde_norway::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{file} is not valid YAML: {e}"));
        let Some(jobs) = wf.get("jobs").and_then(Value::as_mapping) else {
            continue;
        };
        for (job_name, job) in jobs {
            let job_label = job_name.as_str().unwrap_or("<job>");
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            let excused = EXCEPTIONS
                .iter()
                .find(|(f, j, _)| *f == file && *j == job_label);
            // Where the job's own checkout put the repository, relative to the workspace.
            let checkout = steps
                .iter()
                .find(|s| {
                    s.get("uses")
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.starts_with("actions/checkout@"))
                })
                .and_then(|s| s.get("with")?.get("path")?.as_str().map(str::to_string));
            let helper = match checkout {
                Some(dir) => format!("./{dir}/scripts/ci-apt-get.sh"),
                None => "./scripts/ci-apt-get.sh".to_string(),
            };
            for step in steps {
                let Some(run) = step.get("run").and_then(Value::as_str) else {
                    continue;
                };
                for line in run.lines().map(|l| l.split('#').next().unwrap_or("")) {
                    if !line.contains("apt-get") {
                        continue;
                    }
                    if excused.is_some() {
                        used_exceptions.insert((file.clone(), job_label.to_string()));
                        continue;
                    }
                    checked += 1;
                    assert!(
                        line.contains(&helper) && !line.replace(&helper, "").contains("apt-get"),
                        "{file}: job `{job_label}` calls apt-get directly or by a path that is \
                         not `{helper}`: `{}`. A mirror that refuses or crawls (2026-12-22: two \
                         hosted jobs spent their 20 minutes in one install) must move the job \
                         to the primary archive, and only the script does that.",
                        line.trim()
                    );
                    // Where the step runs: its own directory, else the job's default, else the
                    // workflow's. fleet-web-reads runs in fleet/web unless a step says `.`.
                    let default = |of: &Value| {
                        of.get("defaults")?
                            .get("run")?
                            .get("working-directory")?
                            .as_str()
                            .map(str::to_string)
                    };
                    let runs_in = step
                        .get("working-directory")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| default(job))
                        .or_else(|| default(&wf))
                        .unwrap_or_else(|| ".".into());
                    assert_eq!(
                        runs_in, ".",
                        "{file}: job `{job_label}` calls {helper} from `{runs_in}`, where that \
                         path does not resolve"
                    );
                    // sudo resets the environment: without RUNNER_TEMP the call does not see
                    // the fallback the job's other calls moved to.
                    // RUNNER_ENVIRONMENT picks the lock wait (120 s hosted, 600 s otherwise).
                    if line.contains("sudo ") {
                        for var in ["RUNNER_TEMP=", "RUNNER_ENVIRONMENT="] {
                            assert!(
                                line.contains(var),
                                "{file}: job `{job_label}` runs the script under sudo without \
                                 passing {var}: `{}`",
                                line.trim()
                            );
                        }
                    }
                }
            }
        }
    }
    for (f, j, why) in EXCEPTIONS {
        assert!(
            used_exceptions.contains(&(f.to_string(), j.to_string())),
            "the exception for {f} job {j} ({why}) no longer matches a raw apt-get call: \
             remove it"
        );
    }
    assert!(
        checked > 0,
        "found no apt-get calls in workflow jobs to inspect. The walk is broken, and a check \
         that inspects nothing must not report success"
    );
}

/// The Containerfiles a test builds: the string literals in `tests/` that name one.
fn containerfiles_tests_build() -> BTreeSet<String> {
    fn walk(dir: &std::path::Path, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for (at, _) in text.match_indices("\"Containerfile.") {
                let name: String = text[at + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                    .collect();
                // This function's own pattern names no file.
                if name.len() > "Containerfile.".len() {
                    found.insert(name);
                }
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests"),
        &mut found,
    );
    found
}

/// Every package fetch in an image a test builds goes through `scripts/image-apt-get.sh`,
/// which refreshes the index and tries again when a fetch fails. A test builds its image
/// when the runner has none, so a mirror error during the build failed the test before any
/// VM started: on 2026-11-19 both arm64 Host-Root lanes of one run on main failed
/// test_nested_l2_nfs with `nginx-common_1.24.0-2ubuntu7.20_all.deb  404  Not Found`
/// from the ports mirror (#2189). The helper is copied into each stage that uses it, before
/// its first use.
#[test]
fn images_the_tests_build_fetch_packages_through_image_apt_get() {
    const COPY: &str = "COPY scripts/image-apt-get.sh /usr/local/bin/image-apt-get";
    let files = containerfiles_tests_build();
    for expected in [
        "Containerfile.nested",
        "Containerfile.pjdfstest",
        "Containerfile.vsock-integrity",
    ] {
        assert!(
            files.contains(expected),
            "no test names {expected}: the scan of tests/ is broken ({files:?})"
        );
    }
    let mut fetches = 0usize;
    let mut findings = Vec::new();
    for name in &files {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is named by a test: {e}", path.display()));
        // Instructions, with continuation lines joined and comment lines dropped.
        let mut instructions = Vec::new();
        let mut current = String::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || (trimmed.is_empty() && current.is_empty()) {
                continue;
            }
            match trimmed.strip_suffix('\\') {
                Some(head) => {
                    current.push_str(head);
                    current.push(' ');
                }
                None => {
                    current.push_str(trimmed);
                    instructions.push(std::mem::take(&mut current));
                }
            }
        }
        let mut copied = false;
        for instruction in &instructions {
            if instruction.starts_with("FROM ") {
                copied = false;
            } else if instruction == COPY {
                copied = true;
            } else if instruction.starts_with("RUN ") && instruction.contains("apt-get") {
                fetches += 1;
                if instruction.replace("image-apt-get", "").contains("apt-get") {
                    findings.push(format!(
                        "{name}: apt-get outside image-apt-get: `{instruction}`"
                    ));
                } else if !copied {
                    findings.push(format!(
                        "{name}: image-apt-get used in a stage without `{COPY}` before it"
                    ));
                }
            }
        }
    }
    assert!(
        fetches > 0,
        "found no package fetch in {files:?}: a check that inspects nothing must not pass"
    );
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

/// `scripts/image-apt-get.sh` runs `apt-get update` and then the caller's command, and runs
/// both again when either fails, a bounded number of times, returning apt-get's last status.
/// Driven with a fake apt-get that records its arguments and plays one outcome per call:
/// `404` prints apt's not-found error and exits 100, anything else exits 0.
#[test]
fn image_apt_get_refreshes_the_index_and_tries_again_when_a_fetch_fails() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/image-apt-get.sh");
    let dir = std::env::temp_dir().join(format!("fcvm-image-apt-get-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" >> "$d/calls"
step=$(sed -n "$(wc -l < "$d/calls")p" "$d/plan")
case "$step" in
  404) echo 'E: Failed to fetch http://ports.ubuntu.com/ubuntu-ports/pool/main/n/nginx/nginx-common_1.24.0-2ubuntu7.20_all.deb  404  Not Found'; exit 100 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = |plan: &[&str]| -> (Option<i32>, Vec<String>) {
        let _ = std::fs::remove_file(dir.join("calls"));
        std::fs::write(dir.join("plan"), plan.join("\n") + "\n").unwrap();
        let out = std::process::Command::new("sh")
            .arg(&script)
            .args(["install", "-y", "nginx"])
            .env("APT_GET", &fake)
            .env("IMAGE_APT_RETRY_S", "0")
            .output()
            .expect("sh must be runnable");
        let calls = std::fs::read_to_string(dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        (out.status.code(), calls)
    };
    let update = "-o Acquire::Retries=3 update";
    let install = "-o Acquire::Retries=3 install -y nginx";

    let (code, calls) = run(&["ok", "404", "ok", "ok"]);
    assert_eq!(
        code,
        Some(0),
        "a fetch that succeeds on the second try: {calls:?}"
    );
    assert_eq!(
        calls,
        [update, install, update, install],
        "the index is refreshed before each try"
    );

    let (code, calls) = run(&["404", "ok", "ok"]);
    assert_eq!(
        code,
        Some(0),
        "a refused index fetch is tried again: {calls:?}"
    );
    assert_eq!(calls, [update, update, install]);

    let (code, calls) = run(&["ok", "404", "ok", "404", "ok", "404", "ok", "ok"]);
    assert_eq!(
        code,
        Some(100),
        "after the last try, apt-get's status: {calls:?}"
    );
    assert_eq!(
        calls.len(),
        6,
        "three tries of update and install, no fourth: {calls:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// "Save disk I/O record" must save a finished record of this job's own sampler. It ran
/// `pkill -x iostat` and copied `/tmp/fcvm-iostat.log` straight away: the copy raced the
/// sampler's last write, and on a runner that streams jobs, a job whose sampler never
/// started copied the log an earlier job left in `/tmp` (CodeRabbit on #924).
#[test]
fn disk_io_record_is_this_jobs_and_complete() {
    let ci = parse_workflow("ci.yml");
    let dir = std::env::temp_dir().join(format!("fcvm-iostat-record-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("temp dir");
    for (name, body) in [
        // One sample at once, and on SIGTERM a last one half a second later, the way a
        // report in progress lands. It exits by itself after 20 s, so a missed stop leaks
        // nothing.
        (
            "iostat",
            "#!/bin/bash\ntrap 'sleep 0.5; echo last-sample; exit 0' TERM\necho first-sample\nfor _ in $(seq 200); do sleep 0.1; done\n",
        ),
        ("lsblk", "#!/bin/bash\necho nvme0n1\n"),
    ] {
        let path = bin.join(name);
        std::fs::write(&path, body).expect("write fake command");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake command executable");
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let mut problems = Vec::new();
    for job in ["host", "host-root", "container"] {
        let steps = workflow_job(&ci, job)
            .get("steps")
            .and_then(Value::as_sequence)
            .unwrap_or_else(|| panic!("`{job}` job has no `steps:`"));
        let run_of = |name: &str| {
            steps
                .iter()
                .find(|step| step.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|step| step.get("run"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("`{job}` has no `{name}` step with a `run:` script"))
                .to_string()
        };
        let create = run_of("Create test log directory");
        let save = run_of("Save disk I/O record");
        for (name, script) in [
            ("Create test log directory", &create),
            ("Save disk I/O record", &save),
        ] {
            if script.contains("pkill") {
                problems.push(format!(
                    "`{job}` \"{name}\" signals every iostat on the host, not its own sampler's PID"
                ));
            }
            if script.contains("/tmp/fcvm-iostat") {
                problems.push(format!(
                    "`{job}` \"{name}\" keeps the sampler's files in /tmp, where an earlier job's survive, not $RUNNER_TEMP"
                ));
            }
        }

        let temp = dir.join(job);
        let logs = dir.join(format!("{job}-logs"));
        std::fs::create_dir_all(&temp).expect("runner temp dir");
        let run = |script: &str| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script.replace("/tmp/fcvm-test-logs", &logs.display().to_string()))
                .env("PATH", &path)
                .env("RUNNER_TEMP", &temp)
                .output()
                .expect("bash must be runnable")
        };
        let start = create
            .find("setsid")
            .map(|at| &create[at..])
            .unwrap_or_else(|| panic!("`{job}` starts no iostat sampler"));
        let started = run(start);
        assert!(
            started.status.success(),
            "`{job}` sampler start failed: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        std::thread::sleep(std::time::Duration::from_secs(1));
        let saved = run(&save);
        assert!(
            saved.status.success(),
            "`{job}` \"Save disk I/O record\" failed: {}",
            String::from_utf8_lossy(&saved.stderr)
        );
        let record = std::fs::read_to_string(logs.join("iostat.log")).unwrap_or_default();
        if !(record.contains("first-sample") && record.contains("last-sample")) {
            problems.push(format!(
                "`{job}` saved {record:?}: copied before the sampler had finished writing"
            ));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every self-hosted job ci.yml can run, under the names GitHub gives them.
const SELF_HOSTED_JOBS: [&str; 8] = [
    "Host-arm64",
    "Host-x64",
    "Host-Root-arm64-SnapshotDisabled",
    "Host-Root-arm64-SnapshotEnabled",
    "Host-Root-x64-SnapshotDisabled",
    "Host-Root-x64-SnapshotEnabled",
    "Container-arm64",
    "Container-x64",
];

fn job_set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

/// Run skip-check's planning step and return what it wrote to `$GITHUB_OUTPUT`. The step
/// runs `scripts/ci-pool/ci_pool.py plan`. A fake `gh` on PATH fails every call, so a push
/// finds no evidence. What a push does with evidence (lanes proven for its tree, a run that
/// skipped the matrix by its scope, a deferred run, a landing that edits the workflow) is
/// tested where the planner lives: `scripts/test-ci-pool.py`, run by `make test-ci-pool`.
fn run_matrix_plan(event: &str) -> BTreeMap<String, String> {
    run_matrix_plan_for(event, false)
}

/// [`run_matrix_plan`], saying whether the `changes` job found the pull request touching
/// the VMM's confinement (`needs.changes.outputs.confine`).
fn run_matrix_plan_for(event: &str, touches_confinement: bool) -> BTreeMap<String, String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let ci = parse_workflow("ci.yml");
    let run = workflow_job(&ci, "skip-check")
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`skip-check` job has no `steps:`")
        .iter()
        .find(|step| step.get("id").and_then(Value::as_str) == Some("check"))
        .and_then(|step| step.get("run"))
        .and_then(Value::as_str)
        .expect("`skip-check` has no `check` step with a `run:` script")
        .to_string();

    let dir = std::env::temp_dir().join(format!(
        "fcvm-matrix-plan-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let gh = dir.join("gh");
    std::fs::write(
        &gh,
        "#!/bin/bash\necho \"no answer for: gh $*\" >&2\nexit 1\n",
    )
    .expect("write the fake gh");
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755))
        .expect("make the fake gh executable");
    let out_file = dir.join("github_output");
    std::fs::write(&out_file, "").expect("seed GITHUB_OUTPUT");
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let result = std::process::Command::new("bash")
        .arg("-c")
        .arg(&run)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("PATH", path)
        .env("GH", &gh)
        .env("EVENT", event)
        .env("REPO", "o/r")
        .env("SHA", "0000000000000000000000000000000000000000")
        .env("LANES", "")
        .env(
            "CONFINE",
            if touches_confinement { "true" } else { "false" },
        )
        .env("GH_TOKEN", "unused")
        .env("GITHUB_OUTPUT", &out_file)
        .output()
        .expect("run the skip-check planner");
    assert!(
        result.status.success(),
        "the planner failed for {event}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let outputs = std::fs::read_to_string(&out_file).expect("read GITHUB_OUTPUT");
    let _ = std::fs::remove_dir_all(&dir);
    outputs
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// The job names a plan expands to. Also checks that every `*_run` flag and `skip`
/// agree with the lists, because GitHub fails a run on an empty matrix rather than
/// skipping the job.
fn planned_jobs(outputs: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut jobs = BTreeSet::new();
    for (key, prefix) in [
        ("host", "Host"),
        ("host_root", "Host-Root"),
        ("container", "Container"),
    ] {
        let raw = outputs
            .get(key)
            .unwrap_or_else(|| panic!("the planner wrote no `{key}` output: {outputs:?}"));
        let matrix: serde_json::Value = serde_json::from_str(raw)
            .unwrap_or_else(|e| panic!("`{key}` is not a JSON matrix ({e}): {raw}"));
        let names: Vec<String> = if key == "host_root" {
            matrix["include"]
                .as_array()
                .unwrap_or_else(|| panic!("`host_root` has no include list: {raw}"))
                .iter()
                .map(|entry| {
                    let arch = entry["arch"].as_str().expect("entry without arch");
                    let mode = entry["mode"].as_str().expect("entry without mode");
                    let (no_snapshot, runs) = if mode == "SnapshotDisabled" {
                        ("1", "1")
                    } else {
                        ("", "2")
                    };
                    assert_eq!(
                        (
                            entry["fcvm_no_snapshot"].as_str(),
                            entry["test_runs"].as_str()
                        ),
                        (Some(no_snapshot), Some(runs)),
                        "{mode} must set FCVM_NO_SNAPSHOT='{no_snapshot}' and run the suite \
                         {runs} time(s): {entry}"
                    );
                    format!("{prefix}-{arch}-{mode}")
                })
                .collect()
        } else {
            matrix["arch"]
                .as_array()
                .unwrap_or_else(|| panic!("`{key}` has no arch list: {raw}"))
                .iter()
                .map(|arch| format!("{prefix}-{}", arch.as_str().expect("arch is not a string")))
                .collect()
        };
        let flag = if names.is_empty() { "false" } else { "true" };
        assert_eq!(
            outputs.get(&format!("{key}_run")).map(String::as_str),
            Some(flag),
            "`{key}_run` disagrees with `{key}` = {raw}"
        );
        jobs.extend(names);
    }
    let skip = if jobs.is_empty() { "true" } else { "false" };
    assert_eq!(
        outputs.get("skip").map(String::as_str),
        Some(skip),
        "`skip` disagrees with the planned jobs {jobs:?}"
    );
    jobs
}

/// A pull request runs every arm64 job but only ONE x64 job.
///
/// Four x64 metal instances per PR push were most of the x86 CI bill, and three of those
/// jobs run paths the arm64 jobs already cover. Host-Root-x64-SnapshotEnabled is the one
/// kept: it takes the privileged suite through a snapshot miss and a restore, which is
/// where the x86-specific KVM and vCPU state code lives.
#[test]
fn a_pull_request_runs_every_arm64_job_and_one_x64_job() {
    let jobs = planned_jobs(&run_matrix_plan("pull_request"));
    let x64: BTreeSet<String> = jobs.iter().filter(|j| j.contains("x64")).cloned().collect();
    assert_eq!(
        x64,
        job_set(&["Host-Root-x64-SnapshotEnabled"]),
        "a pull request must run exactly one x64 job"
    );
    let arm64: BTreeSet<String> = jobs
        .iter()
        .filter(|j| j.contains("arm64"))
        .cloned()
        .collect();
    let every_arm64: BTreeSet<String> = job_set(&SELF_HOSTED_JOBS)
        .into_iter()
        .filter(|j| j.contains("arm64"))
        .collect();
    assert_eq!(
        arm64, every_arm64,
        "a pull request must still run every arm64 job"
    );
}

/// A pull request that touches the VMM's confinement also runs Host-x64.
///
/// Host-x64's `test-confine` step is the only place the x86_64 seccomp policy runs under
/// real confinement. Without it, a change to that policy first met an x86_64 kernel on
/// main. The `changes` job says whether the pull request touches confinement, and the plan
/// reads it as `needs.changes.outputs.confine`.
#[test]
fn a_pull_request_that_touches_confinement_also_runs_host_x64() {
    let jobs = planned_jobs(&run_matrix_plan_for("pull_request", true));
    let x64: BTreeSet<String> = jobs.iter().filter(|j| j.contains("x64")).cloned().collect();
    assert_eq!(
        x64,
        job_set(&["Host-x64", "Host-Root-x64-SnapshotEnabled"]),
        "a pull request that touches confinement must run the x64 Host job"
    );
    let ci = std::fs::read_to_string(workflow_path("ci.yml")).expect("read ci.yml");
    assert!(
        ci.contains("CONFINE: ${{ needs.changes.outputs.confine }}")
            && ci.contains("confine: ${{ steps.detect.outputs.confine }}"),
        "the plan no longer reads the changes job's confine output"
    );
    let scope = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-pr-scope.sh"),
    )
    .expect("read ci-pr-scope.sh");
    for path in [
        "resources/seccomp/*",
        "src/confine.rs",
        "src/firecracker/vm.rs",
        "src/utils.rs",
        "src/commands/common.rs",
        "src/commands/snapshot.rs",
        "src/commands/podman/mod.rs",
        "src/setup/kernel.rs",
        "src/setup/rootfs.rs",
        "rootfs-config.toml",
        "scripts/confine-*",
        "tests/common/mod.rs",
        "|Makefile)",
    ] {
        assert!(
            scope.contains(path),
            "ci-pr-scope.sh no longer counts {path} as a confinement path"
        );
    }
}

/// Nothing is assumed without evidence: a push whose evidence cannot be read, a manual
/// dispatch that names no lane and the Build Kernels trigger all run everything.
#[test]
fn a_push_without_evidence_and_every_other_event_get_the_full_matrix() {
    for event in ["push", "workflow_dispatch", "workflow_run"] {
        assert_eq!(
            planned_jobs(&run_matrix_plan(event)),
            job_set(&SELF_HOSTED_JOBS),
            "{event} must run the full matrix"
        );
    }
}

/// What main skips is decided by `scripts/ci-pool/ci_pool.py plan` from the evidence of
/// earlier runs, and those rules are tested in `scripts/test-ci-pool.py`. That file must
/// therefore run in CI, in the job that runs on every pull request that runs CI.
#[test]
fn the_planners_own_tests_run_on_every_pull_request() {
    let ci = parse_workflow("ci.yml");
    let runs_them = workflow_job(&ci, "actionlint")["steps"]
        .as_sequence()
        .expect("`actionlint` has no steps")
        .iter()
        .any(|step| {
            step.get("run").and_then(Value::as_str) == Some("make test-ci-pool")
                && step.get("continue-on-error").is_none()
                && step.get("if").is_none()
        });
    assert!(
        runs_them,
        "ci.yml's actionlint job must run `make test-ci-pool`, and fail when it fails"
    );
    let makefile = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Makefile"))
        .expect("Makefile");
    assert!(
        makefile.contains("test-ci-pool:\n\tpython3 scripts/test-ci-pool.py\n"),
        "`make test-ci-pool` must run scripts/test-ci-pool.py"
    );
}

/// The plan only takes effect if the jobs read it: each self-hosted job must take its
/// matrix from skip-check and check that list's flag before the matrix expands.
#[test]
fn self_hosted_jobs_take_their_matrix_from_the_plan() {
    let ci = parse_workflow("ci.yml");
    let declared = workflow_job(&ci, "skip-check")
        .get("outputs")
        .and_then(Value::as_mapping)
        .expect("`skip-check` declares no outputs");
    for (job, output) in [
        ("host", "host"),
        ("host-root", "host_root"),
        ("container", "container"),
    ] {
        let definition = workflow_job(&ci, job);
        let matrix = definition
            .get("strategy")
            .and_then(|strategy| strategy.get("matrix"))
            .and_then(Value::as_str);
        let wanted = format!("${{{{ fromJSON(needs.skip-check.outputs.{output}) }}}}");
        assert_eq!(
            matrix,
            Some(wanted.as_str()),
            "`{job}` does not take its matrix from skip-check's `{output}` plan"
        );
        let cond = definition
            .get("if")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            cond.contains(&format!("needs.skip-check.outputs.{output}_run == 'true'")),
            "`{job}` does not check `{output}_run`, so an empty plan fails the run instead of \
             skipping the job"
        );
        for name in [output.to_string(), format!("{output}_run")] {
            let expr = declared
                .get(Value::from(name.as_str()))
                .and_then(Value::as_str)
                .unwrap_or_default();
            assert_eq!(
                expr,
                format!("${{{{ steps.check.outputs.{name} }}}}"),
                "`skip-check` does not pass the planner's `{name}` output through"
            );
        }
    }
}

/// The SnapshotEnabled lane runs `make clean-test-data` after the suite and before
/// "Upload test logs", so bench-vm starts on a clean slate. While that target also
/// deleted /tmp/fcvm-test-logs, every artifact from the lane lost its per-VM debug
/// logs, including the console of a guest that hung while shutting down.
#[test]
fn cleaning_test_data_keeps_the_test_logs() {
    let makefile = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Makefile"))
        .expect("read Makefile");
    let lines: Vec<&str> = makefile.lines().collect();
    let rule = lines
        .iter()
        .rposition(|line| line.starts_with("clean-test-data:"))
        .expect("Makefile has a clean-test-data rule");
    let recipe: Vec<&str> = lines[rule + 1..]
        .iter()
        .take_while(|line| line.starts_with('\t'))
        .copied()
        .collect();
    assert!(
        recipe.iter().any(|line| line.contains("snapshots prune")),
        "did not find the clean-test-data recipe: {recipe:?}"
    );
    let deletes_logs: Vec<&str> = recipe
        .iter()
        .filter(|line| {
            line.contains("rm ")
                && (line.contains("fcvm-test-logs") || line.contains("TEST_LOG_DIR"))
        })
        .copied()
        .collect();
    assert!(
        deletes_logs.is_empty(),
        "clean-test-data deletes the test logs, which CI uploads after running it: {deletes_logs:?}"
    );
}

/// Run the fleet-web-deploy job's Access check with a stub `curl`, under the
/// flags GitHub gives a `shell: bash` step (`bash --noprofile --norc -e -o
/// pipefail`), and return its exit status and stdout.
fn run_access_check(curl_stdout: &str, curl_exit: i32) -> (i32, String) {
    let deploy = parse_workflow("fleet-web-deploy.yml");
    let run = workflow_job(&deploy, "deploy")
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("`deploy` job has no `steps:`")
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some("Staging stays behind Access"))
        .and_then(|s| s.get("run").and_then(Value::as_str))
        .expect("`deploy` job has no `Staging stays behind Access` step — update this test")
        .to_string();

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "fcvm-access-check-{}-{}",
        std::process::id(),
        CALLS.fetch_add(1, Ordering::Relaxed)
    ));
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("stub bin dir");
    let curl = bin.join("curl");
    std::fs::write(
        &curl,
        format!("#!/bin/sh\nprintf '%s' '{curl_stdout}'\nexit {curl_exit}\n"),
    )
    .expect("write stub curl");
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).expect("chmod curl");
    let path = std::env::var("PATH").unwrap_or_default();
    let out = std::process::Command::new("bash")
        .args(["--noprofile", "--norc", "-e", "-o", "pipefail", "-c", &run])
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .expect("run the Access check");
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// The deploy's last step passes only when stage.fcvm.dev answers an
/// unauthenticated request with the Access login redirect, or does not resolve
/// (before the custom domain exists), and fails on anything else.
///
/// The first deploy (run 40065715105) failed with exit code 6 and printed
/// nothing: GitHub runs the step with `-e`, so `out=$(curl ...)` aborted the step
/// on curl's own exit status before the "does not resolve" case was reached.
#[test]
fn the_staging_access_check_passes_access_and_an_unresolved_host_and_fails_anything_else() {
    let (code, out) = run_access_check(
        "302 https://example-team.cloudflareaccess.com/cdn-cgi/access/login",
        0,
    );
    assert_eq!(code, 0, "the Access redirect must pass: {out}");
    assert!(out.contains("behind Access"), "{out}");

    let (code, out) = run_access_check("000 curl: (6) Could not resolve host: stage.fcvm.dev", 6);
    assert_eq!(code, 0, "a host that does not resolve must pass: {out}");
    assert!(out.contains("no custom domain yet"), "{out}");

    let (code, out) = run_access_check("200 ", 0);
    assert_eq!(code, 1, "a page served without Access must fail: {out}");

    let (code, out) = run_access_check("000 curl: (28) Operation timed out", 28);
    assert_eq!(code, 1, "any other curl failure must fail: {out}");

    // The status is part of the verdict: a redirect that arrived with a transfer error, and the
    // resolver's words under any other exit status, are not the two answers that pass.
    let (code, out) = run_access_check(
        "302 https://example-team.cloudflareaccess.com/cdn-cgi/access/login",
        18,
    );
    assert_eq!(
        code, 1,
        "the Access redirect after a curl error must fail: {out}"
    );

    let (code, out) = run_access_check("000 curl: (28) Could not resolve host: stage.fcvm.dev", 28);
    assert_eq!(
        code, 1,
        "the resolver's message under another exit status must fail: {out}"
    );
}

/// The `run:` scripts of a job's steps, in order, with each step's name.
fn job_steps(workflow: &str, job: &str) -> Vec<(String, String)> {
    let wf = parse_workflow(workflow);
    workflow_job(&wf, job)
        .get("steps")
        .and_then(Value::as_sequence)
        .unwrap_or_else(|| panic!("{workflow}: `{job}` has no `steps:`"))
        .iter()
        .map(|s| {
            (
                s.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                s.get("run")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

/// The built Worker serves the page before it is trusted: Fleet Web CI and the deploy
/// both run `scripts/worker-smoke.sh`, which serves `.open-next` with `wrangler dev
/// --local` and requires GET / to return 200 with the page's title, and the deploy runs
/// it before `wrangler deploy`.
///
/// On 2026-10-24 every request to stage.fcvm.dev failed with error 1101 (OpenNext
/// 1.20.9 did not inline Next 16.4's preview-props.json). `pnpm cf:build` succeeded and
/// the deploy's only check, the unauthenticated Access 302, passed in front of a Worker
/// that threw on every request.
#[test]
fn the_built_worker_must_serve_the_page_in_ci_and_before_each_deploy() {
    let ci = job_steps("ci.yml", "fleet-web");
    let build = ci
        .iter()
        .position(|(_, run)| run.contains("pnpm cf:build"))
        .expect("Fleet Web does not build the Worker (`pnpm cf:build`)");
    let smoke = ci
        .iter()
        .position(|(_, run)| run.contains("scripts/worker-smoke.sh"))
        .expect("Fleet Web does not serve the built Worker (`scripts/worker-smoke.sh`)");
    assert!(
        build < smoke,
        "Fleet Web serves the Worker before building it"
    );

    let deploy = job_steps("fleet-web-deploy.yml", "deploy");
    let build = deploy
        .iter()
        .position(|(_, run)| run.contains("pnpm cf:build"))
        .expect("the deploy does not build the Worker");
    let smoke = deploy
        .iter()
        .position(|(_, run)| run.contains("scripts/worker-smoke.sh"))
        .expect("the deploy does not serve the built Worker before shipping it");
    let ship = deploy
        .iter()
        .position(|(_, run)| run.contains("wrangler deploy"))
        .expect("the deploy job no longer runs `wrangler deploy`");
    assert!(
        build < smoke && smoke < ship,
        "the deploy must build, then serve, then ship the Worker"
    );
}

/// The x64 runner's root volume is restored lazily from its AMI snapshot, and the AMI
/// holds root-store image layers that the localhost image tests build on. Read cold,
/// inside the suite, they cost every export about 100 s (a 4.7 MB/s volume at 10 ms per
/// read) and tests with a 120 s budget failed their first try in most cold x64 runs.
/// The host-root job reads them before it builds and waits for that read before the
/// suite. Both steps must stay, in that order.
#[test]
fn host_root_reads_the_root_container_store_before_the_suite() {
    let ci = parse_workflow("ci.yml");
    let steps = workflow_job(&ci, "host-root")["steps"]
        .as_sequence()
        .expect("host-root has steps");
    let runs = |needle: &str| {
        steps.iter().position(|s| {
            s.get("run")
                .and_then(Value::as_str)
                .is_some_and(|r| r.lines().any(|l| l.trim() == needle))
        })
    };
    let named = |name: &str| {
        steps
            .iter()
            .position(|s| s.get("name").and_then(Value::as_str) == Some(name))
            .unwrap_or_else(|| panic!("host-root has no `{name}` step"))
    };
    let start = runs("./scripts/ci-warm-root-container-store.sh start")
        .expect("host-root never starts the container store warm-up");
    let wait = runs("./scripts/ci-warm-root-container-store.sh wait")
        .expect("host-root never waits for the container store warm-up");
    let build = named("setup-fcvm");
    let suite = named("test-root");
    assert!(
        start < build,
        "the warm-up must start before the build it overlaps (start {start}, setup-fcvm {build})"
    );
    assert!(
        build < wait && wait < suite,
        "the suite must not start before the warm-up is waited for (wait {wait}, test-root {suite})"
    );
}

/// Run `scripts/ci-warm-root-container-store.sh` with `args` and its state in `state`,
/// with `stubs` first on PATH when given, and return its stdout.
fn run_store_warm(
    state: &std::path::Path,
    stubs: Option<&std::path::Path>,
    args: &[&str],
) -> String {
    let mut command = std::process::Command::new("bash");
    command
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("scripts/ci-warm-root-container-store.sh"),
        )
        .args(args)
        .env("RUNNER_TEMP", state);
    if let Some(stubs) = stubs {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", stubs.display()));
    }
    let out = command
        .output()
        .expect("run ci-warm-root-container-store.sh");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the warm-up never fails the job: {out:?}"
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The warm-up's `wait` reports how the detached reader ended, not only whether it is
/// still running: a reader that exits nonzero, or that dies before reporting a status,
/// raises a warning annotation, and one whose reads all succeeded raises none. Before this, a failing read showed only as `(exit N)`
/// inside the log text, and a reader killed before its summary left `wait` printing
/// nothing but the seconds it waited.
#[test]
fn store_warm_up_wait_reports_how_the_reader_ended() {
    let tmp = tempfile::tempdir().expect("fixture dir");
    let stubs = tmp.path().join("bin");
    let layers = tmp.path().join("layers");
    std::fs::create_dir_all(&stubs).expect("stub dir");
    std::fs::create_dir_all(&layers).expect("layers dir");
    std::fs::write(layers.join("layer"), b"data").expect("layer file");
    for (name, body) in [
        ("sudo", "#!/bin/sh\nexec \"$@\"\n"),
        // Only the reader's `run` sees these stubs: its reads fail.
        ("cat", "#!/bin/sh\necho 'cat: read error' >&2\nexit 1\n"),
    ] {
        let p = stubs.join(name);
        std::fs::write(&p, body).expect("write stub");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    }
    // A reader pid that has already exited.
    let mut exited = std::process::Command::new("true")
        .spawn()
        .expect("spawn true");
    exited.wait().expect("reap true");
    let pid = exited.id().to_string();

    // The reader ran to the end, and its reads failed.
    let state = tmp.path().join("failed");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::write(state.join("fcvm-store-warm.pid"), &pid).expect("pid file");
    let layers_arg = layers.to_str().expect("utf-8 path");
    let log = run_store_warm(&state, Some(&stubs), &["run", layers_arg]);
    std::fs::write(state.join("fcvm-store-warm.log"), log).expect("reader log");
    let out = run_store_warm(&state, None, &["wait"]);
    assert!(
        out.lines()
            .any(|l| l.starts_with("::warning::") && l.contains("exit")),
        "a reader whose reads failed must raise a warning: {out}"
    );

    // The reader ran to the end and every read succeeded: no warning.
    let ok_stubs = tmp.path().join("ok-bin");
    std::fs::create_dir_all(&ok_stubs).expect("stub dir");
    std::fs::copy(stubs.join("sudo"), ok_stubs.join("sudo")).expect("copy sudo stub");
    let state = tmp.path().join("succeeded");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::write(state.join("fcvm-store-warm.pid"), &pid).expect("pid file");
    let log = run_store_warm(&state, Some(&ok_stubs), &["run", layers_arg]);
    assert!(
        log.contains("(exit 0)"),
        "a clean read must report exit 0: {log}"
    );
    std::fs::write(state.join("fcvm-store-warm.log"), log).expect("reader log");
    let out = run_store_warm(&state, None, &["wait"]);
    assert!(
        !out.contains("::warning::"),
        "a reader whose reads all succeeded must raise no warning: {out}"
    );

    // The reader died before it reported anything.
    let state = tmp.path().join("killed");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::write(state.join("fcvm-store-warm.pid"), &pid).expect("pid file");
    std::fs::write(state.join("fcvm-store-warm.log"), b"").expect("empty log");
    let out = run_store_warm(&state, None, &["wait"]);
    assert!(
        out.lines().any(|l| l.starts_with("::warning::")),
        "a reader that ended without reporting must raise a warning: {out}"
    );
}

/// A download that a later step extracts or executes must fail on an HTTP error. Without
/// `--fail`, curl writes the server's error body to the output file and exits 0, so the
/// failure surfaces one step later as something else: on 2026-11-05 a Host-arm64 run's
/// Firecracker release download got a 92-byte error body from GitHub and the job died in
/// `tar` with "gzip: stdin: not in gzip format". A curl that writes to /dev/null is reading
/// a status code on purpose and is exempt.
///
/// The scan covers the workflows and every script under `scripts/` that a workflow runs,
/// directly or through another such script: the release downloads moved out of the workflows
/// into `scripts/cached-download.sh`, and a scan of the workflows alone would find none.
/// Continuation lines are joined first, so a curl whose `-o` sits on a later line is counted.
#[test]
fn workflow_downloads_fail_on_http_errors() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join(".github/workflows");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("workflows dir must be readable") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("yml") {
            files.push(path);
        }
    }
    files.sort();
    // Scripts the workflows run: every `<name>.sh` a scanned file names that exists in
    // scripts/, followed transitively.
    let mut scripts: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    let mut queue = files.clone();
    while i < queue.len() {
        let text = std::fs::read_to_string(&queue[i]).expect("file must be readable");
        i += 1;
        for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || "._-/".contains(c))) {
            let Some(name) = word.rsplit('/').next().filter(|n| n.ends_with(".sh")) else {
                continue;
            };
            let candidate = root.join("scripts").join(name);
            if candidate.is_file() && !scripts.contains(&candidate) {
                scripts.push(candidate.clone());
                queue.push(candidate);
            }
        }
    }
    assert!(
        scripts.contains(&root.join("scripts/cached-download.sh")),
        "the scan did not reach scripts/cached-download.sh through the workflows: {scripts:?}"
    );
    files.extend(scripts);
    let mut downloads = 0usize;
    let mut missing = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path)
            .expect("file must be readable")
            .replace("\\\n", " ");
        for (i, line) in text.lines().enumerate() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let Some(at) = words.iter().position(|w| *w == "curl") else {
                continue;
            };
            let args = &words[at + 1..];
            // -o FILE, or a short-option cluster ending in o (-sSLo FILE).
            let output = args.iter().enumerate().find_map(|(k, a)| {
                let is_output = *a == "-o"
                    || *a == "--output"
                    || (a.starts_with('-') && !a.starts_with("--") && a.ends_with('o'));
                is_output.then(|| args.get(k + 1).copied().unwrap_or(""))
            });
            let Some(output) = output else { continue };
            if output == "/dev/null" {
                continue;
            }
            downloads += 1;
            let fails = args.iter().any(|a| {
                *a == "--fail" || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
            });
            if !fails {
                missing.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        downloads >= 6,
        "found only {downloads} curl downloads; the scan is not reading the workflows and their scripts"
    );
    assert!(
        missing.is_empty(),
        "curl downloads without --fail:\n{}",
        missing.join("\n")
    );
}

/// #834: spot reclaims end self-hosted jobs mid-run, and the automatic rerun of
/// such a job could land on spot capacity and die the same way. Once the fleet
/// serves the `on-demand` label (ejc3/aws #802) and the repository variable
/// ON_DEMAND_RERUNS is `true`, every self-hosted job asks for it on a rerun, and
/// the first attempt keeps the plain labels any host can take.
#[test]
fn every_self_hosted_ci_job_asks_for_an_on_demand_host_on_a_rerun() {
    let ci = parse_workflow("ci.yml");
    let jobs = ci["jobs"].as_mapping().expect("ci.yml has jobs");
    let wanted = "${{ fromJSON(vars.ON_DEMAND_RERUNS == 'true' && github.run_attempt > 1 && \
                  format('[\"self-hosted\",\"Linux\",\"{0}\",\"on-demand\"]', matrix.arch) || \
                  format('[\"self-hosted\",\"Linux\",\"{0}\"]', matrix.arch)) }}";
    let mut self_hosted = 0;
    for (name, job) in jobs {
        let runs_on = format!("{:?}", job.get("runs-on"));
        if !runs_on.contains("self-hosted") {
            continue;
        }
        self_hosted += 1;
        assert_eq!(
            job["runs-on"].as_str(),
            Some(wanted),
            "ci.yml job {name:?} runs on {runs_on}"
        );
    }
    assert_eq!(self_hosted, 3, "expected the three self-hosted matrix jobs");
}

/// The kernel workflows set up /mnt/fcvm-btrfs with `make setup-btrfs`, the target a
/// developer runs, so the two cannot drift (#806). Each workflow step that names btrfs runs
/// the target, and no step makes a btrfs filesystem by hand.
#[test]
fn kernel_workflows_set_up_btrfs_with_the_make_target() {
    let kernels = parse_workflow("kernels.yml");
    let jobs = kernels["jobs"]
        .as_mapping()
        .expect("kernels.yml has no jobs mapping");
    let mut setups = 0;
    for (job, body) in jobs {
        let Some(steps) = body.get("steps").and_then(Value::as_sequence) else {
            continue;
        };
        for step in steps {
            let run = step.get("run").and_then(Value::as_str).unwrap_or("");
            assert!(
                !run.contains("mkfs.btrfs"),
                "job {job:?} makes a btrfs filesystem by hand: {run}"
            );
            if step.get("name").and_then(Value::as_str) == Some("Setup btrfs for fcvm") {
                assert_eq!(run.trim(), "make setup-btrfs", "job {job:?}");
                assert_eq!(
                    step.get("working-directory").and_then(Value::as_str),
                    Some("fcvm"),
                    "job {job:?} runs make outside the checkout"
                );
                setups += 1;
            }
        }
    }
    assert!(
        setups >= 2,
        "found {setups} btrfs setup steps in kernels.yml"
    );
}

/// The host jobs put the VMM logs teardown keeps in /tmp into their test-log artifact, before
/// the upload, so a guest that hung leaves its VMM's side too (a Cloud Hypervisor clone whose
/// second CPU never ran after a restore had only the guest's console). The container job's
/// VMs keep theirs inside the container.
#[test]
fn host_jobs_upload_the_vmm_logs_teardown_keeps() {
    let ci = parse_workflow("ci.yml");
    for job in ["host", "host-root"] {
        let steps = ci["jobs"][job]["steps"]
            .as_sequence()
            .unwrap_or_else(|| panic!("ci.yml job {job} has no steps"));
        let position = |name: &str| {
            steps
                .iter()
                .position(|step| step.get("name").and_then(Value::as_str) == Some(name))
        };
        let upload = position("Upload test logs")
            .unwrap_or_else(|| panic!("job {job} uploads no test logs"));
        let save = position("Save VMM logs")
            .unwrap_or_else(|| panic!("job {job} does not save the VMM logs"));
        assert!(
            save < upload,
            "job {job} saves the VMM logs after uploading"
        );
        // Runners are reused, so the job clears earlier jobs' copies before its tests run.
        let create = position("Create test log directory")
            .unwrap_or_else(|| panic!("job {job} creates no test log directory"));
        assert!(create < save, "job {job}");
        let clear = steps[create]
            .get("run")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            clear.contains("-name 'fcvm-firecracker-*.log' -delete"),
            "job {job} uploads VMM logs earlier jobs left: {clear}"
        );
        // After a failed test step too, and only when this job cleared the directory (#2164).
        let step = &steps[save];
        assert_eq!(
            step.get("if").and_then(Value::as_str),
            Some("${{ always() && steps.test-logs.outcome == 'success' }}"),
            "job {job}"
        );
        let run = step.get("run").and_then(Value::as_str).unwrap_or("");
        assert!(
            run.contains("fcvm-firecracker-*.log") && run.contains("/tmp/fcvm-test-logs/"),
            "job {job} copies no VMM log into the artifact: {run}"
        );
    }
}

/// The root lanes run the tests as root and upload their logs as the runner's user. A file
/// that the `tempfile` crate makes is for its owner alone, so one such log failed the upload,
/// and with it three lanes in which every test had passed (run 50280210161). A test makes its
/// log with `TestLogger`.
#[test]
fn test_logs_are_not_private_temporary_files() {
    let tests = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let mut read = 0;
    for entry in std::fs::read_dir(tests).expect("list tests/") {
        let path = entry.expect("read tests/").path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        read += 1;
        let source = std::fs::read_to_string(&path).expect("read a test");
        for (at, _) in source.match_indices("tempfile_in(") {
            let argument = source[at..].split(')').next().unwrap_or_default();
            assert!(
                !argument.contains("TEST_LOG_DIR") && !argument.contains("fcvm-test-logs"),
                "{} makes a log that only its owner reads: {argument})",
                path.display()
            );
        }
    }
    assert!(read > 50, "read only {read} files of {tests}");
}

/// The RustSec database changes without a commit here, so Lint alone notices a new
/// advisory only when some later change runs it, and then fails that change. The
/// scheduled workflow runs the same two checks Lint runs, every day.
#[test]
fn advisories_are_checked_on_a_schedule() {
    let daily = parse_workflow("weekly.yml");
    assert!(
        triggers(&daily).get("schedule").is_some(),
        "weekly.yml has no schedule; the advisory check would never run on its own"
    );
    let job = workflow_job(&daily, "advisories");
    let runs: Vec<&str> = job
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("the advisories job has steps")
        .iter()
        .filter_map(|step| step.get("run").and_then(Value::as_str))
        .collect();
    for check in ["cargo audit", "cargo deny check advisories"] {
        assert!(
            runs.iter()
                .any(|run| run.lines().any(|line| line.trim() == check)),
            "the scheduled advisories job does not run `{check}`"
        );
    }
    // fleet/minecraft is its own Cargo workspace: the audit above does not read its lock.
    let minecraft = job
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("the advisories job has steps")
        .iter()
        .any(|step| {
            step.get("working-directory").and_then(Value::as_str) == Some("fcvm/fleet/minecraft")
                && step.get("run").and_then(Value::as_str).is_some_and(|run| {
                    run.lines()
                        .any(|l| l.trim() == "cargo audit --ignore RUSTSEC-2023-0071")
                })
        });
    assert!(
        minecraft,
        "the scheduled advisories job does not audit fleet/minecraft's Cargo.lock"
    );
}

/// The x64 runners boot a stock image, so `Install dependencies` downloaded about 228 MB
/// from the regional mirror on every run (788 to 1160 s). The Host and Host-Root jobs
/// install from an archives directory restored with actions/cache, and save it only on a
/// miss of the exact key.
#[test]
fn host_jobs_install_from_cached_apt_archives_and_save_on_a_miss() {
    let wf = parse_workflow("ci.yml");
    for job in ["host", "host-root"] {
        let steps = workflow_job(&wf, job)
            .get("steps")
            .and_then(Value::as_sequence)
            .unwrap_or_else(|| panic!("{job} has no steps"));
        let step = |name: &str| {
            steps
                .iter()
                .find(|s| s.get("name").and_then(Value::as_str) == Some(name))
                .unwrap_or_else(|| panic!("{job} has no step {name:?}"))
        };
        let install = step("Install dependencies");
        let run = install.get("run").and_then(Value::as_str).unwrap_or("");
        assert!(
            run.contains("ci-apt-get.sh install")
                && run.contains("Dir::Cache::archives=\"$APT_DIR\""),
            "{job}: Install dependencies must install from the cached archives directory"
        );
        // apt takes a file already in its archives directory on size alone, so the step
        // checks every restored file against the package lists' hash itself, before the
        // install (`ci_apt_verify_archives_accepts_the_hash_algorithm_apt_prints`).
        let check = run.find("ci-apt-verify-archives.sh").unwrap_or_else(|| {
            panic!("{job}: restored archives must be checked with ci-apt-verify-archives.sh")
        });
        let installs = run.find("ci-apt-get.sh install").unwrap();
        assert!(
            check < installs,
            "{job}: the hash check must run before the install"
        );
        // A move to the primary archive can change the plan, and apt takes a file in the
        // directory on size alone, so files the plan does not name go before the install.
        let prune = run
            .find("apt-wanted.txt\" || sudo rm -f")
            .unwrap_or_else(|| panic!("{job}: no removal of files the plan does not name"));
        assert!(
            prune < installs,
            "{job}: files the plan does not name must be removed before the install"
        );
        let restore = step("Restore apt archives");
        assert!(
            restore
                .get("uses")
                .and_then(Value::as_str)
                .is_some_and(|u| u.starts_with("actions/cache/restore@")),
            "{job}: apt archives must be restored with actions/cache/restore"
        );
        let save = step("Save apt archives");
        let cond = save.get("if").and_then(Value::as_str).unwrap_or("");
        assert!(
            cond.contains("cache-hit != 'true'") && cond.contains("has_debs == 'true'"),
            "{job}: the save must run only on a miss and only when archives exist, got {cond:?}"
        );
        assert!(
            cond.contains("github.event_name != 'pull_request'"),
            "{job}: a pull request must not save its own copy of the archives, got {cond:?}"
        );
        for s in [restore, save] {
            assert_eq!(
                s.get("continue-on-error").and_then(Value::as_bool),
                Some(true),
                "{job}: a cache service failure must not fail the job"
            );
        }
    }
}

/// `apt-get install --print-uris` names the hash algorithm apt chose per package, and on
/// Ubuntu 24.04 that is MD5Sum for archive packages. The check that only knew SHA256 removed
/// every restored file, so the Host jobs logged `from_cache=0` with a cache hit (#2356).
#[test]
fn ci_apt_verify_archives_accepts_the_hash_algorithm_apt_prints() {
    use std::process::Command;
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-verify-archives.sh");
    let tmp = tempfile::tempdir().expect("fixture dir");
    let dir = tmp.path().join("archives");
    std::fs::create_dir(&dir).unwrap();
    let hash = |tool: &str, data: &str| -> String {
        let f = tmp.path().join("data");
        std::fs::write(&f, data).unwrap();
        let out = Command::new(tool).arg(&f).output().expect("hash tool");
        String::from_utf8(out.stdout)
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string()
    };
    let mut uris = String::new();
    for (name, tool, label, data) in [
        ("a_1_all.deb", "md5sum", "MD5Sum", "a"),
        ("b_1%3a2_all.deb", "sha256sum", "SHA256", "b"),
        ("c_1_all.deb", "sha512sum", "SHA512", "c"),
        ("d_1_all.deb", "sha1sum", "SHA1", "d"),
    ] {
        std::fs::write(dir.join(name), data).unwrap();
        uris += &format!("'http://x/{name}' {name} 1 {label}:{}\n", hash(tool, data));
    }
    // Wrong content, an algorithm the script does not know, and a file that was not restored.
    std::fs::write(dir.join("e_1_all.deb"), "changed").unwrap();
    uris += &format!(
        "'http://x/e' e_1_all.deb 1 MD5Sum:{}\n",
        hash("md5sum", "e")
    );
    std::fs::write(dir.join("f_1_all.deb"), "f").unwrap();
    uris += "'http://x/f' f_1_all.deb 1 BLAKE:00\n";
    uris += "'http://x/g' g_1_all.deb 1 MD5Sum:00\n";
    let list = tmp.path().join("uris");
    std::fs::write(&list, uris).unwrap();
    let out = Command::new("bash")
        .arg(&script)
        .arg(&dir)
        .arg(&list)
        .env("SUDO", "")
        .output()
        .expect("bash must be runnable");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "4", "{out:?}");
    for kept in [
        "a_1_all.deb",
        "b_1%3a2_all.deb",
        "c_1_all.deb",
        "d_1_all.deb",
    ] {
        assert!(
            dir.join(kept).exists(),
            "{kept} matched its hash and must stay"
        );
    }
    for gone in ["e_1_all.deb", "f_1_all.deb"] {
        assert!(!dir.join(gone).exists(), "{gone} must be removed");
    }
}

/// A mismatched archive that cannot be removed must fail the step, not be installed.
#[test]
fn ci_apt_verify_archives_fails_when_a_mismatched_file_cannot_be_removed() {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-verify-archives.sh");
    let tmp = tempfile::tempdir().expect("fixture dir");
    std::fs::write(tmp.path().join("a_1_all.deb"), "changed").unwrap();
    let list = tmp.path().join("uris");
    std::fs::write(&list, "'http://x/a' a_1_all.deb 1 MD5Sum:00\n").unwrap();
    let out = std::process::Command::new("bash")
        .arg(&script)
        .arg(tmp.path())
        .arg(&list)
        .env("SUDO", "false")
        .output()
        .expect("bash must be runnable");
    assert!(
        !out.status.success(),
        "a failed removal must fail the script: {out:?}"
    );
}

/// A fake apt-get that records its calls and follows a plan, shared by the two tests below.
fn fake_apt_for_follow_up(dir: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let fake = dir.join("apt-get");
    std::fs::write(
        &fake,
        r#"#!/bin/bash
d=$(dirname "$0")
echo "$*" >> "$d/calls"
step=$(sed -n "$(wc -l < "$d/calls")p" "$d/plan")
case "$step" in
  slow)
    echo 'Get:9 http://azure.archive.ubuntu.com/ubuntu noble/universe amd64 libcodec2-1.2 amd64 1.2.0-2build1 [8998 kB]'
    [ -z "${LIMITED:-}" ] || exit 124
    exec sleep 60 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let etc = dir.join("etc-apt");
    std::fs::create_dir_all(etc.join("sources.list.d")).unwrap();
    std::fs::write(
        etc.join("sources.list.d/ubuntu.sources"),
        "Types: deb\nURIs: mirror+file:/etc/apt/apt-mirrors.txt\nSuites: noble\n",
    )
    .unwrap();
    fake
}

fn run_follow_up(dir: &std::path::Path, plan: &[&str], args: &[&str]) -> Vec<String> {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/ci-apt-get.sh");
    let _ = std::fs::remove_file(dir.join("calls"));
    let job = dir.join("runner-temp");
    let _ = std::fs::remove_dir_all(&job);
    std::fs::create_dir_all(&job).unwrap();
    std::fs::write(dir.join("plan"), plan.join("\n") + "\n").unwrap();
    let out = std::process::Command::new("bash")
        .arg(&script)
        .args(args)
        .env("APT_GET", dir.join("apt-get"))
        .env("SUDO", "")
        .env("APT_ETC", dir.join("etc-apt"))
        .env("APT_LOCK_WAIT", "600")
        .env("APT_ARCH", "amd64")
        .env("APT_UPDATE_LIMIT_S", "61")
        .env("APT_DOWNLOAD_LIMIT_S", "62")
        .env_remove("LIMITED")
        .env("PATH", path_with_a_fake_timeout(dir))
        .env("RUNNER_TEMP", &job)
        .env("APT_LOCK_RETRY_S", "0")
        .env("APT_FETCH_RETRY_S", "0")
        .output()
        .expect("bash must be runnable");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// `install --download-only` and `-d` ran with no limit, so a slow mirror never moved them.
#[test]
fn ci_apt_get_limits_a_download_only_install_and_runs_it_once() {
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-dl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    fake_apt_for_follow_up(&dir);
    for flag in ["--download-only", "-d"] {
        // A slow fetch, then the update on the primary archive, then the download again.
        let calls = run_follow_up(
            &dir,
            &["slow", "ok", "ok"],
            &["install", flag, "-y", "ffmpeg"],
        );
        assert_eq!(calls.len(), 3, "{flag}: {calls:?}");
        assert!(
            !calls[0].contains("Dir::Etc::sourcelist="),
            "{flag}: {calls:?}"
        );
        assert!(calls[1].contains("Dir::Etc::sourcelist=") && calls[1].contains("update"));
        assert!(calls[2].contains("Dir::Etc::sourcelist=") && calls[2].contains(flag));
    }
    // A healthy one is one call, not a download followed by a second pass.
    let calls = run_follow_up(
        &dir,
        &["ok"],
        &["install", "--download-only", "-y", "ffmpeg"],
    );
    assert_eq!(calls.len(), 1, "{calls:?}");
    // Printing and simulating stay as they are: no limit, no split.
    let calls = run_follow_up(&dir, &["ok"], &["install", "--print-uris", "-y", "ffmpeg"]);
    assert_eq!(calls.len(), 1, "{calls:?}");
}

/// apt takes a file already in its archives directory on size alone. The caller verified the
/// restored files against the plan of the archive the install then left, so a move to the
/// primary archive empties the directory: a file of the same name and size but another hash
/// could otherwise be installed unchecked. Without a move the files stay.
#[test]
fn ci_apt_get_empties_the_archives_directory_when_it_moves_to_the_primary_archive() {
    let dir = std::env::temp_dir().join(format!("fcvm-ci-apt-arch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    fake_apt_for_follow_up(&dir);
    let archives = dir.join("archives");
    let reset = || {
        let _ = std::fs::remove_dir_all(&archives);
        std::fs::create_dir_all(archives.join("partial")).unwrap();
        std::fs::write(archives.join("a_1_all.deb"), "a").unwrap();
    };
    let opt = format!("Dir::Cache::archives={}", archives.display());
    let args = ["install", "-y", "-o", opt.as_str(), "ffmpeg"];

    reset();
    run_follow_up(&dir, &["ok", "ok"], &args);
    assert!(
        archives.join("a_1_all.deb").exists(),
        "no move: the file stays"
    );

    reset();
    let calls = run_follow_up(&dir, &["slow", "ok", "ok", "ok"], &args);
    assert!(
        calls.iter().any(|c| c.contains("Dir::Etc::sourcelist=")),
        "{calls:?}"
    );
    assert!(
        !archives.join("a_1_all.deb").exists(),
        "a move must empty the directory"
    );
    assert!(archives.join("partial").is_dir(), "only *.deb files go");
}

/// The Lean model of the vCPU wake-up path (`verify/`) is checked by a workflow of its own,
/// `verify.yml`, whose one job runs `lake build`: every proof, every recorded break and the
/// axiom check. It is not in `Summary`, so these are the ways it could stop checking while
/// still rendering nothing red:
///
/// - a `branches:` filter on `pull_request` matches the BASE branch and skips every stacked
///   pull request (the #752 shape this file opens with);
/// - a `paths:` list that leaves out `verify/**` never starts it;
/// - a `paths:` filter on the `push` to main lets main go unchecked after a merge that the
///   pull request's own run did not cover;
/// - `continue-on-error`, an `if:` or an `|| true` on the build step turns a broken proof
///   into a pass;
/// - a build step without `./check-imports.sh` before the build, or without
///   `./check-sweep.sh`, the two gate tests, the search comparison, the boundary model's drift
///   check naming a rule book and its search comparison after it, still builds every proof and
///   no longer checks what those check: the axiom sweep is not elaborated again on a restored
///   build directory, and nothing else runs the searches, the harness or the drift check.
#[test]
fn the_lean_workflow_checks_verify_on_stacked_pull_requests_and_on_main() {
    let wf = parse_workflow("verify.yml");
    let on = triggers(&wf);

    let pull_request = on
        .get("pull_request")
        .and_then(Value::as_mapping)
        .expect("verify.yml has no `pull_request:` mapping");
    for key in ["branches", "branches-ignore", "paths-ignore"] {
        assert!(
            !pull_request.contains_key(Value::from(key)),
            "verify.yml restricts `pull_request` with `{key}:`; a base-branch filter skips \
             every stacked pull request, and an ignore list cannot be kept complete"
        );
    }
    let paths: Vec<&str> = pull_request
        .get(Value::from("paths"))
        .and_then(Value::as_sequence)
        .expect("verify.yml `pull_request` has no `paths:` list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // fc-agent/src/snapshot_network.rs is the source the boundary model's order is compared
    // with: a change to it has to start the job that makes the comparison.
    for needed in [
        "verify/**",
        ".github/workflows/verify.yml",
        "fc-agent/src/snapshot_network.rs",
    ] {
        assert!(
            paths.contains(&needed),
            "verify.yml `pull_request.paths` is {paths:?}; without `{needed}` a change there \
             starts no check"
        );
    }

    let push = on
        .get("push")
        .and_then(Value::as_mapping)
        .expect("verify.yml has no `push:` mapping, so main is never checked");
    let branches: Vec<&str> = push
        .get(Value::from("branches"))
        .and_then(Value::as_sequence)
        .expect("verify.yml `push` has no `branches:` list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        branches.contains(&"main"),
        "verify.yml `push.branches` is {branches:?}: main is not checked"
    );
    for key in ["paths", "paths-ignore"] {
        assert!(
            !push.contains_key(Value::from(key)),
            "verify.yml filters the push to main with `{key}:`"
        );
    }

    let job = workflow_job(&wf, "lean");
    for key in ["if", "continue-on-error"] {
        assert!(
            job.get(key).is_none(),
            "verify.yml's `lean` job has `{key}:`, so it can pass or vanish without building"
        );
    }
    let runs_on = job
        .get("runs-on")
        .map(|v| format!("{v:?}"))
        .unwrap_or_default();
    assert!(
        !runs_on.contains("self-hosted"),
        "the `lean` job must stay on a hosted runner: it needs no KVM, and the self-hosted \
         fleet is the VM matrix's ({runs_on})"
    );
    let minutes = job
        .get("timeout-minutes")
        .and_then(Value::as_u64)
        .expect("the `lean` job has no `timeout-minutes`; GitHub's default is six hours");
    assert!(
        minutes <= 15,
        "the `lean` job's cap is {minutes} minutes, over 15"
    );

    let steps = job
        .get("steps")
        .and_then(Value::as_sequence)
        .expect("the `lean` job has no steps");
    let builds: Vec<&Value> = steps
        .iter()
        .filter(|s| {
            s.get("run")
                .and_then(Value::as_str)
                .is_some_and(|r| r.lines().any(|l| l.trim() == "lake build"))
        })
        .collect();
    assert_eq!(
        builds.len(),
        1,
        "the `lean` job must have exactly one step that runs `lake build` on a line of its own"
    );
    let build = builds[0];
    assert_eq!(
        build.get("working-directory").and_then(Value::as_str),
        Some("verify"),
        "`lake build` must run in verify/"
    );
    for key in ["if", "continue-on-error"] {
        assert!(
            build.get(key).is_none(),
            "the `lake build` step has `{key}:`, so a broken proof would not fail the job"
        );
    }
    let script = build.get("run").and_then(Value::as_str).unwrap();
    assert!(
        script.contains("set -euo pipefail") && !script.contains("|| true"),
        "the `lake build` step must fail when any of its commands fails: {script:?}"
    );

    // The same step runs, each on a line of its own, what the model's documents rely on
    // beside the build:
    // - the import check before the build, because lake does not elaborate Axioms.lean again
    //   when a file nothing imports is added, so the axiom sweep inside it does not see one;
    // - after the build, the sweep elaborated again whatever the build directory holds, the
    //   tests of the search's and the harness's own gates, and the small searches compared
    //   with the result the documents quote;
    // - after the build, the boundary model's drift check, naming the rule book of this tree
    //   (without a name it passes on any order the model knows, an earlier one included), and
    //   the boundary model's search, compared with the result its documents quote;
    // - after the build, the resume model's search likewise, its mutants (each of which must
    //   have a break), and its recorded runs, which must be what its generator makes today.
    let lines: Vec<&str> = script.lines().map(str::trim).collect();
    let line_of = |what: &str, wanted: &dyn Fn(&str) -> bool| -> usize {
        lines
            .iter()
            .position(|l| wanted(l))
            .unwrap_or_else(|| panic!("the `lake build` step does not run {what}: {script:?}"))
    };
    let imports = line_of("`./check-imports.sh` on a line of its own", &|l| {
        l == "./check-imports.sh"
    });
    let built = line_of("`lake build`", &|l| l == "lake build");
    assert!(
        imports < built,
        "`./check-imports.sh` must run before `lake build`: {script:?}"
    );
    for after in [
        "./check-sweep.sh",
        "./test-search.sh",
        "./harness/test-run.sh",
        "./search-expected.sh quick",
    ] {
        let at = line_of(&format!("`{after}` on a line of its own"), &|l| l == after);
        assert!(
            built < at,
            "`{after}` runs what `lake build` makes, so it must come after it: {script:?}"
        );
    }
    let drift = line_of(
        "`lake exe gate-seq check ../fc-agent/src/snapshot_network.rs <rule book>`",
        &|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            words.len() == 6
                && words[..5]
                    == [
                        "lake",
                        "exe",
                        "gate-seq",
                        "check",
                        "../fc-agent/src/snapshot_network.rs",
                    ]
        },
    );
    let search = line_of(
        "`LEAN_ABORT_ON_PANIC=1 lake exe gate-breaks summary | diff GateVerify/search.expected -`",
        &|l| {
            l == "LEAN_ABORT_ON_PANIC=1 lake exe gate-breaks summary | diff GateVerify/search.expected -"
        },
    );
    let resume_search = line_of(
        "`LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks | diff ResumeVerify/search.expected -`",
        &|l| {
            l == "LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks | diff ResumeVerify/search.expected -"
        },
    );
    let resume_mutants = line_of(
        "`LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks mutants | diff ResumeVerify/mutants.expected -`",
        &|l| {
            l == "LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks mutants | diff ResumeVerify/mutants.expected -"
        },
    );
    let resume_runs = line_of(
        "`LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks traces | ./gen-resume-breaks.py | diff ResumeVerify/Breaks.lean -`",
        &|l| {
            l == "LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks traces | ./gen-resume-breaks.py | diff ResumeVerify/Breaks.lean -"
        },
    );
    let resume_mutant_runs = line_of(
        "`LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks mutants traces | ./gen-resume-breaks.py mutants | diff ResumeVerify/MutantBreaks.lean -`",
        &|l| {
            l == "LEAN_ABORT_ON_PANIC=1 lake exe resume-breaks mutants traces | ./gen-resume-breaks.py mutants | diff ResumeVerify/MutantBreaks.lean -"
        },
    );
    assert!(
        built < drift
            && built < search
            && built < resume_search
            && built < resume_mutants
            && built < resume_runs
            && built < resume_mutant_runs,
        "the drift check and the searches run the executables `lake build` makes: {script:?}"
    );

    // The pin is slean, a Lean 4 written anew in Rust, so what lands on main has to pass the
    // official Lean: the "Which Lean" step is run here for each event that starts the workflow.
    for name in ["lean", "search"] {
        let job = workflow_job(&wf, name);
        let steps = job
            .get("steps")
            .and_then(Value::as_sequence)
            .unwrap_or_else(|| panic!("the `{name}` job has no steps"));
        let which = steps
            .iter()
            .find(|s| s.get("id").and_then(Value::as_str) == Some("lean"))
            .unwrap_or_else(|| panic!("the `{name}` job has no step with id `lean`"));
        assert_eq!(
            which
                .get("env")
                .and_then(|e| e.get("EVENT"))
                .and_then(Value::as_str),
            Some("${{ github.event_name }}"),
            "the `{name}` job must choose its Lean by the event"
        );
        let script = which.get("run").and_then(Value::as_str).unwrap();
        let pin = read_verify_file("lean-toolchain");
        for (event, lean, elan_toolchain) in [
            ("pull_request", pin.trim(), None),
            (
                "push",
                "leanprover/lean4:v4.35.0",
                Some("leanprover/lean4:v4.35.0"),
            ),
            (
                "workflow_dispatch",
                "leanprover/lean4:v4.35.0",
                Some("leanprover/lean4:v4.35.0"),
            ),
        ] {
            let (chosen, env) = run_which_lean(script, event);
            assert_eq!(chosen, format!("lean={lean}\n"), "`{name}` job, `{event}`");
            assert_eq!(
                env,
                elan_toolchain.map_or(String::new(), |t| format!("ELAN_TOOLCHAIN={t}\n")),
                "`{name}` job, `{event}`: elan runs ELAN_TOOLCHAIN over the pin"
            );
        }

        // verify/install-lean.sh installs that choice, whether or not a cache was restored,
        // and nothing else installs a toolchain: elan would fetch slean unchecked.
        let install = steps
            .iter()
            .find(|s| {
                s.get("run")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.lines().any(|l| l.trim() == "./verify/install-lean.sh"))
            })
            .unwrap_or_else(|| panic!("the `{name}` job does not run verify/install-lean.sh"));
        assert!(
            install.get("if").is_none() && install.get("continue-on-error").is_none(),
            "the `{name}` job's install step can be skipped or can fail unseen"
        );
        assert!(
            !steps.iter().any(|s| s
                .get("run")
                .and_then(Value::as_str)
                .is_some_and(|r| r.contains("toolchain install"))),
            "the `{name}` job installs a toolchain without verify/install-lean.sh"
        );

        // Every cache is keyed on the chosen Lean, so the official Lean never restores what
        // slean built.
        for step in steps {
            let Some(with) = step.get("with") else {
                continue;
            };
            for field in ["key", "restore-keys"] {
                let Some(keys) = with.get(field).and_then(Value::as_str) else {
                    continue;
                };
                for key in keys.lines() {
                    assert!(
                        key.contains("${{ steps.lean.outputs.lean }}")
                            || key.contains("cache-primary-key"),
                        "`{name}` job: cache key not separated by toolchain: {key:?}"
                    );
                }
            }
        }
    }
    assert_eq!(
        wf.get("env")
            .and_then(|e| e.get("SLEAN_CDN"))
            .and_then(Value::as_str),
        Some("0"),
        "without SLEAN_CDN=0 slean may take proofs ready-built from its author's CDN"
    );

    // The slean pin is held to a checksum on both Linux architectures.
    let pin = read_verify_file("lean-toolchain");
    let version = pin
        .trim()
        .strip_prefix("vjeux/slean:v")
        .unwrap_or_else(|| panic!("verify/lean-toolchain does not pin slean: {pin:?}"));
    let sums = read_verify_file("slean.sha256sums");
    for platform in ["linux", "linux_aarch64"] {
        let archive = format!("slean-{version}-{platform}.tar.zst");
        assert!(
            sums.lines()
                .any(|l| l.split_once("  ").is_some_and(|(sum, file)| {
                    file == archive && sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit())
                })),
            "verify/slean.sha256sums has no line for {archive}"
        );
    }
}

/// `verify/install-lean.sh` in a directory of its own, with a made-up pin and checksum, its own
/// `ELAN_HOME`, and stand-ins on `PATH`: a `curl` that delivers `served`, a `tar` that unpacks a
/// toolchain whose `lean` does nothing, and a `flock` that says it was called and runs the real one.
struct LeanInstaller {
    dir: tempfile::TempDir,
    sum: String,
}

impl LeanInstaller {
    const NAME: &'static str = "vjeux--slean---v0.0.0-slean.test";

    /// The checksum file pins the bytes `pinned`.
    fn new(pinned: &str, served: &str) -> Self {
        let dir = tempfile::tempdir().expect("fixture dir");
        let at = |name: &str| dir.path().join(name);
        for sub in ["verify", "bin", "elan"] {
            std::fs::create_dir(at(sub)).unwrap();
        }
        std::fs::write(at("pinned"), pinned).unwrap();
        std::fs::write(at("served"), served).unwrap();
        let hashed = std::process::Command::new("sha256sum")
            .arg(at("pinned"))
            .output()
            .expect("sha256sum");
        let sum = String::from_utf8(hashed.stdout).unwrap()[..64].to_string();
        std::fs::write(
            at("verify/lean-toolchain"),
            "vjeux/slean:v0.0.0-slean.test\n",
        )
        .unwrap();
        let sums: String = ["linux", "linux_aarch64"]
            .iter()
            .map(|platform| format!("{sum}  slean-0.0.0-slean.test-{platform}.tar.zst\n"))
            .collect();
        std::fs::write(at("verify/slean.sha256sums"), sums).unwrap();
        std::fs::write(
            at("verify/install-lean.sh"),
            read_verify_file("install-lean.sh"),
        )
        .unwrap();

        let real_flock = std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|p| p.join("flock"))
                    .find(|p| p.is_file())
            })
            .expect("flock on PATH");
        let stubs = [
            (
                "curl",
                "echo curl >> \"$STUB/curl.calls\"\n\
                 while [ $# -gt 0 ]; do [ \"$1\" = -o ] && cp \"$STUB/served\" \"$2\"; shift; done\n"
                    .to_string(),
            ),
            (
                "tar",
                "while [ $# -gt 0 ]; do [ \"$1\" = -C ] && to=\"$2\"; shift; done\n\
                 mkdir \"$to/bin\"\n\
                 printf '#!/bin/sh\\n# new\\n' > \"$to/bin/lean\"\n\
                 chmod +x \"$to/bin/lean\"\n"
                    .to_string(),
            ),
            (
                "flock",
                format!("echo flock-called\nexec {} \"$@\"\n", real_flock.display()),
            ),
        ];
        for (name, body) in stubs {
            let stub = at("bin").join(name);
            std::fs::write(&stub, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        LeanInstaller { dir, sum }
    }

    fn elan(&self, path: &str) -> PathBuf {
        self.dir.path().join("elan").join(path)
    }

    fn toolchain(&self, path: &str) -> PathBuf {
        self.elan("toolchains").join(Self::NAME).join(path)
    }

    /// The installer, under a hang guard.
    fn command(&self) -> std::process::Command {
        let mut path = self.dir.path().join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut command = std::process::Command::new("timeout");
        command
            .args(["120", "bash"])
            .arg(self.dir.path().join("verify/install-lean.sh"))
            .env("PATH", path)
            .env("STUB", self.dir.path())
            .env("ELAN_HOME", self.dir.path().join("elan"))
            .env_remove("ELAN_TOOLCHAIN")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        command
    }

    fn downloads(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("curl.calls"))
            .map_or(0, |calls| calls.lines().count())
    }
}

#[test]
fn the_lean_installer_refuses_a_wrong_archive_and_leaves_what_is_there() {
    let installer = LeanInstaller::new("the release", "something else");
    std::fs::create_dir_all(installer.toolchain("bin")).unwrap();
    std::fs::write(installer.toolchain("bin/lean"), "old").unwrap();

    let out = installer.command().output().expect("run install-lean.sh");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a wrong archive was accepted: {out:?}"
    );
    assert!(stderr.contains("not installed"), "{stderr}");
    assert_eq!(installer.downloads(), 1);
    assert_eq!(
        std::fs::read_to_string(installer.toolchain("bin/lean")).unwrap(),
        "old"
    );
    assert!(!installer.toolchain("checked.sha256").exists());
}

#[test]
fn the_lean_installer_installs_a_matching_archive_with_its_marker() {
    let installer = LeanInstaller::new("the release", "the release");
    let out = installer.command().output().expect("run install-lean.sh");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read_to_string(installer.toolchain("checked.sha256")).unwrap(),
        format!("{}\n", installer.sum)
    );
    assert!(installer.toolchain("bin/lean").is_file());
}

/// Two runs sharing `ELAN_HOME`: the second waits for the first, and then finds its toolchain
/// instead of replacing it under whatever is now using it.
#[test]
fn the_lean_installer_waits_for_another_run_and_keeps_what_it_installed() {
    use std::io::BufRead;

    let installer = LeanInstaller::new("the release", "the release");
    let other =
        std::fs::File::create(installer.elan(&format!("{}.lock", LeanInstaller::NAME))).unwrap();
    other.lock().unwrap();

    let mut child = installer.command().spawn().expect("run install-lean.sh");
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut said = String::new();
    stdout.read_line(&mut said).unwrap();
    assert_eq!(
        said, "flock-called\n",
        "the installer did not ask for the lock"
    );

    // What the run holding the lock leaves behind.
    std::fs::create_dir_all(installer.toolchain("bin")).unwrap();
    std::fs::write(installer.toolchain("bin/lean"), "the other run's").unwrap();
    std::fs::write(
        installer.toolchain("checked.sha256"),
        format!("{}\n", installer.sum),
    )
    .unwrap();
    other.unlock().unwrap();

    let out = child.wait_with_output().expect("wait for install-lean.sh");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        installer.downloads(),
        0,
        "it downloaded over an installation"
    );
    assert_eq!(
        std::fs::read_to_string(installer.toolchain("bin/lean")).unwrap(),
        "the other run's"
    );
}

fn read_verify_file(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("verify")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// Runs the workflow's "Which Lean" script as GitHub would for `event`, and returns what it
/// wrote to `GITHUB_OUTPUT` and to `GITHUB_ENV`.
fn run_which_lean(script: &str, event: &str) -> (String, String) {
    let dir = std::env::temp_dir().join(format!("fcvm-which-lean-{}-{event}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (output, env) = (dir.join("output"), dir.join("env"));
    std::fs::write(&output, "").unwrap();
    std::fs::write(&env, "").unwrap();
    let status = std::process::Command::new("bash")
        .args(["-c", script])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("EVENT", event)
        .env("GITHUB_OUTPUT", &output)
        .env("GITHUB_ENV", &env)
        .env_remove("ELAN_TOOLCHAIN")
        .status()
        .unwrap();
    assert!(status.success(), "the `Which Lean` script fails on {event}");
    let written = (
        std::fs::read_to_string(&output).unwrap(),
        std::fs::read_to_string(&env).unwrap(),
    );
    std::fs::remove_dir_all(&dir).unwrap();
    written
}

/// The cargo tools the `cargo install` lines of `text` install, each with the versions it
/// is pinned to (`tool@version`), or `None` for an install that names no version.
fn cargo_installs(text: &str) -> BTreeMap<String, BTreeSet<Option<String>>> {
    let mut installs: BTreeMap<String, BTreeSet<Option<String>>> = BTreeMap::new();
    for line in text.lines() {
        let Some((_, arguments)) = line.split_once("cargo install ") else {
            continue;
        };
        for word in arguments.split_whitespace() {
            if !word.starts_with("cargo-") {
                continue;
            }
            let (tool, version) = match word.split_once('@') {
                Some((tool, version)) => (tool, Some(version.to_string())),
                None => (word, None),
            };
            installs
                .entry(tool.to_string())
                .or_default()
                .insert(version);
        }
    }
    installs
}

#[test]
fn cargo_installs_reads_pinned_and_unpinned_tools() {
    let installs = cargo_installs(concat!(
        "RUN cargo install cargo-nextest cargo-deny@0.18.9 --locked\n",
        "          which cargo-deny || cargo install cargo-deny@0.18.9 --locked\n",
        "          which cargo-audit || cargo install cargo-audit@0.22.0 --locked\n",
        "  # Verifies cargo install works without source tree access\n",
    ));
    let versions =
        |tool: &str| -> Vec<Option<&str>> { installs[tool].iter().map(|v| v.as_deref()).collect() };
    assert_eq!(installs.len(), 3);
    assert_eq!(versions("cargo-nextest"), [None]);
    assert_eq!(versions("cargo-deny"), [Some("0.18.9")]);
    assert_eq!(versions("cargo-audit"), [Some("0.22.0")]);
}

/// The test container installs the cargo tools at the versions the workflows install.
///
/// The Containerfile once installed them with no version. The image's layer was cached,
/// so nothing rebuilt it, until the newest cargo-deny needed a newer rustc than the
/// image's: from then on any change that rebuilt the layer failed every container lane
/// (#2205). The host lanes had been pinned all along, in the workflows.
#[test]
fn the_test_container_installs_the_cargo_tools_the_workflows_pin() {
    let read = |path: PathBuf| {
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
    };
    let mut pinned: BTreeMap<String, BTreeSet<Option<String>>> = BTreeMap::new();
    for workflow in ["ci.yml", "weekly.yml"] {
        for (tool, versions) in cargo_installs(&read(workflow_path(workflow))) {
            pinned.entry(tool).or_default().extend(versions);
        }
    }
    for tool in ["cargo-nextest", "cargo-audit", "cargo-deny"] {
        assert!(
            pinned.contains_key(tool),
            "no workflow installs {tool}: this test read nothing to compare with"
        );
    }
    for (tool, versions) in &pinned {
        assert!(
            versions.len() == 1 && versions.iter().all(Option::is_some),
            "the workflows install {tool} at {versions:?}: one version, in every step"
        );
    }
    let containerfile = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Containerfile");
    let in_container = cargo_installs(&read(containerfile));
    assert!(
        !in_container.is_empty(),
        "the Containerfile installs no cargo tool: this test read nothing to compare"
    );
    for (tool, versions) in &in_container {
        assert_eq!(
            Some(versions),
            pinned.get(tool),
            "the Containerfile installs {tool} at {versions:?} and the workflows at {:?}",
            pinned.get(tool)
        );
    }
}

/// The condition every self-hosted job of a pull_request-triggered workflow carries: true for
/// every other event, and for a pull request only when its head branch is in this
/// repository.
const NOT_A_FORK: &str = "(github.event_name != 'pull_request' || \
                          github.event.pull_request.head.repo.full_name == github.repository)";

/// The self-hosted jobs a fork's pull request could reach in one workflow, with how many
/// self-hosted jobs of pull-request-triggered workflows were read. Under `pull_request` a job
/// must start its `if` with [`NOT_A_FORK`] as a conjunct. Under `pull_request_target` no
/// self-hosted job is accepted at all: that event runs with the base repository's secrets
/// and write token, and [`NOT_A_FORK`] reads only `pull_request`, so it is true there for
/// every fork.
fn fork_guard_findings(name: &str, workflow: &Value) -> (usize, Vec<String>) {
    let on = triggers(workflow);
    let events: Vec<&str> = match on {
        Value::String(event) => vec![event.as_str()],
        Value::Sequence(events) => events.iter().filter_map(Value::as_str).collect(),
        Value::Mapping(events) => events.keys().filter_map(Value::as_str).collect(),
        _ => panic!("{name}: cannot read its `on:`"),
    };
    let target = events.contains(&"pull_request_target");
    if !target && !events.contains(&"pull_request") {
        return (0, Vec::new());
    }
    let mut checked = 0;
    let mut findings = Vec::new();
    let jobs = workflow["jobs"].as_mapping().expect("jobs");
    for (id, job) in jobs {
        let id = id.as_str().unwrap_or_default();
        match runner_of(job) {
            Ok(Runner::GitHub) => continue,
            Ok(Runner::Ours) | Ok(Runner::Caller(_)) | Err(_) => {}
        }
        checked += 1;
        if target {
            findings.push(format!(
                "{name}: job {id} is not GitHub-hosted in a pull_request_target workflow"
            ));
            continue;
        }
        let condition = job.get("if").and_then(Value::as_str).unwrap_or_default();
        let inner = condition
            .trim()
            .strip_prefix("${{")
            .and_then(|c| c.strip_suffix("}}"))
            .unwrap_or(condition)
            .trim();
        // The guard must be a conjunct of the whole condition, not inside an `||`.
        let guarded = inner == NOT_A_FORK
            || inner
                .strip_prefix(NOT_A_FORK)
                .is_some_and(|rest| rest.trim_start().starts_with("&&") && !rest.contains("||"));
        if !guarded {
            findings.push(format!("{name}: job {id} has `if: {condition}`"));
        }
    }
    (checked, findings)
}

/// [`fork_guard_findings`] on workflows written for it: the guard is accepted under
/// `pull_request` and refused under `pull_request_target`, where it does not exclude forks.
#[test]
fn the_fork_guard_check_refuses_self_hosted_jobs_under_pull_request_target() {
    let workflow = |on: &str, condition: &str| -> Value {
        serde_norway::from_str(&format!(
            "on: {on}\njobs:\n  lane:\n    runs-on: [self-hosted, Linux, ARM64]\n    if: ${{{{ {condition} }}}}\n    steps: []\n  hosted:\n    runs-on: ubuntu-latest\n    steps: []\n"
        ))
        .expect("fixture parses")
    };
    let guarded = format!("{NOT_A_FORK} && github.event.inputs.job != 'container'");
    assert_eq!(
        fork_guard_findings("pr.yml", &workflow("pull_request", &guarded)),
        (1, vec![])
    );
    let (_, unguarded) = fork_guard_findings("pr.yml", &workflow("pull_request", "true"));
    assert_eq!(unguarded.len(), 1, "{unguarded:?}");
    let (_, target) = fork_guard_findings("target.yml", &workflow("pull_request_target", &guarded));
    assert_eq!(
        target.len(),
        1,
        "a guarded self-hosted job under pull_request_target: {target:?}"
    );
    let (_, both) = fork_guard_findings(
        "both.yml",
        &workflow("[pull_request, pull_request_target]", &guarded),
    );
    assert_eq!(both.len(), 1, "{both:?}");
    assert_eq!(
        fork_guard_findings("push.yml", &workflow("push", "true")),
        (0, vec![])
    );
}

/// A pull request from a fork runs no job on a runner of ours, even once a maintainer has
/// approved its run. `pull_request` runs the fork's code, the self-hosted jobs run it with
/// passwordless sudo, and the instance then serves jobs on main, kernels.yml (which holds
/// `contents: write`) and the fleet smoke (environment secrets): #2223. A job that calls
/// another workflow is held to the same rule, since its called jobs may be self-hosted.
#[test]
fn self_hosted_jobs_refuse_fork_pull_requests() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut findings = Vec::new();
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("read .github/workflows") {
        let path = entry.expect("dir entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        let (count, found) = fork_guard_findings(&name, &parse_workflow(&name));
        checked += count;
        findings.extend(found);
    }
    assert!(
        checked >= 3,
        "found {checked} self-hosted jobs in pull_request workflows; expected at least host, \
         host-root and container in ci.yml"
    );
    assert!(
        findings.is_empty(),
        "self-hosted jobs a fork's pull request can reach; each must start its `if` with \
         {NOT_A_FORK} &&: {findings:#?}"
    );

    // Summary analyses the self-hosted jobs' artifacts. A fork's run has none, and the
    // analysis fails on a missing directory, so those steps must not run for it either.
    let ci = parse_workflow("ci.yml");
    let mut artifact_steps = 0;
    for step in workflow_job(&ci, "summary")["steps"]
        .as_sequence()
        .expect("summary steps")
    {
        let downloads = step
            .get("uses")
            .and_then(Value::as_str)
            .is_some_and(|u| u.starts_with("actions/download-artifact@"));
        let analyses = step
            .get("run")
            .and_then(Value::as_str)
            .is_some_and(|r| r.contains("analyze_ci_vms.py"));
        if downloads || analyses {
            artifact_steps += 1;
            assert!(
                condition_of(step).contains(NOT_A_FORK),
                "Summary step {:?} reads the self-hosted artifacts on a fork's run too",
                step.get("name")
            );
        }
    }
    assert_eq!(
        artifact_steps, 2,
        "found {artifact_steps} artifact steps in Summary"
    );
}

fn read_file(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The Makefile's rules as `target -> (prerequisites, recipe lines)`. Only plain
/// `name: prerequisites` rules are read; a target-specific variable line
/// (`name: private SHELL := ...`) is skipped.
fn makefile_rules(makefile: &str) -> BTreeMap<String, (Vec<String>, Vec<String>)> {
    let mut rules: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in makefile.lines() {
        if let Some(recipe) = line.strip_prefix('\t') {
            if let Some(name) = &current {
                rules
                    .entry(name.clone())
                    .or_default()
                    .1
                    .push(recipe.to_string());
            }
            continue;
        }
        current = None;
        let Some((head, rest)) = line.split_once(':') else {
            continue;
        };
        if head.is_empty()
            || !head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || rest.starts_with('=')
            || rest.contains(":=")
            || rest.contains("?=")
        {
            continue;
        }
        let prerequisites = rest
            .split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>();
        rules
            .entry(head.to_string())
            .or_default()
            .0
            .extend(prerequisites);
        current = Some(head.to_string());
    }
    rules
}

/// `make test-agent-unit` runs fc-agent's unit tests, which read no fcvm config and start no
/// VM. Its recipe went through scripts/with-test-config.sh, which refuses to run without
/// `./target/release/fcvm` ("BLOCKED: ./target/release/fcvm is missing"), so in a tree where
/// fcvm had not been built the lane needed a whole release build of fcvm to run tests that
/// never read what the wrapper makes. The lane must reach neither the wrapper nor `build`.
#[test]
fn the_agent_unit_lane_needs_no_fcvm_binary() {
    let makefile = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Makefile"))
        .expect("read Makefile");
    let rules = makefile_rules(&makefile);
    let mut reached = BTreeSet::new();
    let mut todo = vec!["test-agent-unit".to_string()];
    while let Some(target) = todo.pop() {
        let Some((prerequisites, _)) = rules.get(&target) else {
            continue;
        };
        if reached.insert(target) {
            todo.extend(prerequisites.iter().cloned());
        }
    }
    assert!(
        reached.contains("_test-agent-unit"),
        "test-agent-unit no longer reaches _test-agent-unit: {reached:?}"
    );
    for built in ["build", "setup-fcvm", "_setup-fcvm"] {
        assert!(
            !reached.contains(built),
            "test-agent-unit depends on `{built}`, which builds or needs the fcvm binary"
        );
    }
    let recipe = rules["_test-agent-unit"].1.join("\n");
    assert!(
        recipe.contains("-p fc-agent"),
        "_test-agent-unit does not run fc-agent's tests: {recipe}"
    );
    for needs_fcvm in [
        "TEST_CONFIG_WRAPPER",
        "with-test-config",
        "target/release/fcvm",
    ] {
        assert!(
            !recipe.contains(needs_fcvm),
            "_test-agent-unit runs through `{needs_fcvm}`, which needs ./target/release/fcvm: \
             {recipe}"
        );
    }
}

/// A test's hang guard has to fire before the runner kills the test, or a wait that never
/// ends is reported as a timeout that names nothing. The shared guard's budget
/// (tests/common/hang_guard.rs), plus its margin for what a test does outside its waits,
/// fits under the kill time of every slow-timeout the default and ci profiles set, their
/// overrides included: the period times `terminate-after`. The quick profile is a
/// developer's own choice and is not a lane.
#[test]
fn the_hang_guard_budget_is_under_the_runners_kill() {
    let text =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/.config/nextest.toml"))
            .expect("read .config/nextest.toml");
    let config: toml::Table = text.parse().expect("parse .config/nextest.toml");
    let kill = |at: &str, slow: &toml::Value| -> std::time::Duration {
        let period = slow["period"]
            .as_str()
            .and_then(|period| period.strip_suffix('s'))
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .unwrap_or_else(|| panic!("{at}: slow-timeout period is not whole seconds: {slow:?}"));
        let terminate_after = slow["terminate-after"]
            .as_integer()
            .unwrap_or_else(|| panic!("{at}: slow-timeout has no terminate-after: {slow:?}"));
        std::time::Duration::from_secs(period * terminate_after as u64)
    };
    let needed = hang_guard::BUDGET + hang_guard::MARGIN;
    let mut checked = 0;
    for profile in ["default", "ci"] {
        let table = &config["profile"][profile];
        let base = table
            .get("slow-timeout")
            .unwrap_or_else(|| panic!("profile.{profile} sets no slow-timeout"));
        let mut limits = vec![(format!("profile.{profile}"), kill(profile, base))];
        for (index, entry) in table
            .get("overrides")
            .and_then(|overrides| overrides.as_array())
            .into_iter()
            .flatten()
            .enumerate()
        {
            if let Some(slow) = entry.get("slow-timeout") {
                let at = format!("profile.{profile}.overrides[{index}]");
                limits.push((at.clone(), kill(&at, slow)));
            }
        }
        for (at, limit) in limits {
            checked += 1;
            assert!(
                needed <= limit,
                "{at} kills a test after {limit:?}, and the hang guard's budget and margin \
                 need {needed:?}: a guarded wait that hangs there ends as the runner's timeout"
            );
        }
    }
    assert!(checked >= 2, "no slow-timeout was checked");
}

/// The run-only test targets (`_test-*`) that `target` reaches, through its prerequisites
/// and the targets its recipe names, transitively.
fn run_only_test_targets(
    rules: &BTreeMap<String, (Vec<String>, Vec<String>)>,
    target: &str,
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![target.to_string()];
    while let Some(name) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let Some((prerequisites, recipe)) = rules.get(&name) else {
            continue;
        };
        // A recipe names other targets only where it runs make (`$(MAKE)` or `make`): the
        // words after that, up to the end of the command. Other words are text and paths.
        let named = recipe
            .iter()
            .flat_map(|line| make_targets(&line.replace("$(MAKE)", "make")))
            .filter(|word| rules.contains_key(word.trim_end_matches(';')))
            .map(|word| word.trim_end_matches(';').to_string());
        for next in prerequisites.iter().cloned().chain(named) {
            if next.starts_with("_test-") {
                found.insert(next.clone());
            }
            pending.push(next);
        }
    }
    found
}

/// The cargo features a run-only test target compiles the workspace with, read from its
/// recipe: the package defaults unless it passes `--no-default-features`, plus every
/// `--features` list.
fn compiled_features(
    rules: &BTreeMap<String, (Vec<String>, Vec<String>)>,
    defaults: &BTreeSet<String>,
    run_only: &str,
) -> BTreeSet<String> {
    let recipe = rules
        .get(run_only)
        .unwrap_or_else(|| panic!("the Makefile has no {run_only} rule"))
        .1
        .join(" ");
    let mut features = if recipe.contains("--no-default-features") {
        BTreeSet::new()
    } else {
        defaults.clone()
    };
    let words: Vec<&str> = recipe.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[0] == "--features" {
            features.extend(pair[1].split(',').map(str::to_string));
        }
    }
    features
}

fn default_features() -> BTreeSet<String> {
    let manifest = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
    let manifest: toml::Table = manifest.parse().expect("Cargo.toml parses");
    manifest["features"]["default"]
        .as_array()
        .expect("Cargo.toml has [features] default")
        .iter()
        .map(|f| f.as_str().expect("feature name").to_string())
        .collect()
}

/// The make targets a step's commands name: the words after each `make`, up to the end of
/// that command, without variable assignments and options.
fn make_targets(run: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in run.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let words: Vec<&str> = line.split_whitespace().collect();
        let mut i = 0;
        while i < words.len() {
            if words[i].rsplit('/').next() == Some("make") {
                for word in &words[i + 1..] {
                    if ["||", "&&", ";", "|"].contains(word) {
                        break;
                    }
                    if !word.contains('=') && !word.starts_with('-') {
                        targets.push(word.to_string());
                    }
                }
            }
            i += 1;
        }
    }
    targets
}

/// Every distinct cargo feature set is a full rebuild of the workspace crates: 11 to 13.7
/// minutes for the test binaries on the self-hosted runners (runs 45931415934 and
/// 45935858819). A job that compiles its tests twice, once for a set whose tests are all in
/// the other, pays that for no test it would not run anyway: the Host job's test-unit step
/// was one (no features, a subset of test-fast's integration-fast).
#[test]
fn ci_jobs_build_one_test_feature_set() {
    let makefile = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Makefile"));
    let rules = makefile_rules(&makefile);
    let defaults = default_features();
    let features_of = |target: &str| -> Option<BTreeSet<String>> {
        let run_only = run_only_test_targets(&rules, target);
        assert!(
            run_only.len() <= 1,
            "make {target} reaches several run-only test targets: {run_only:?}"
        );
        run_only
            .first()
            .map(|t| compiled_features(&rules, &defaults, t))
    };

    // The reader itself, on targets whose feature sets are known.
    let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(features_of("test-unit"), Some(set(&[])));
    assert_eq!(features_of("test-fast"), Some(set(&["integration-fast"])));
    assert_eq!(features_of("test-confine"), Some(defaults.clone()));
    let mut root = defaults.clone();
    root.insert("privileged-tests".into());
    assert_eq!(features_of("test-root"), Some(root));
    assert_eq!(features_of("container-test"), Some(defaults.clone()));
    assert_eq!(features_of("setup-fcvm"), None);

    let ci = parse_workflow("ci.yml");
    let jobs = ci["jobs"].as_mapping().expect("ci.yml has jobs");
    let mut checked = 0;
    for (id, job) in jobs {
        let id = id.as_str().expect("job id");
        if !matches!(runner_of(job), Ok(Runner::Ours)) {
            continue;
        }
        let mut sets: BTreeMap<BTreeSet<String>, Vec<String>> = BTreeMap::new();
        for step in job["steps"].as_sequence().into_iter().flatten() {
            let Some(run) = step.get("run").and_then(Value::as_str) else {
                continue;
            };
            for target in make_targets(run) {
                if let Some(features) = features_of(&target) {
                    sets.entry(features).or_default().push(target);
                }
            }
        }
        if sets.is_empty() {
            continue;
        }
        checked += 1;
        assert_eq!(
            sets.len(),
            1,
            "{id} compiles its tests for {} feature sets ({sets:?}); each is a full rebuild",
            sets.len()
        );
    }
    assert!(
        checked >= 3,
        "found test steps in {checked} self-hosted jobs; expected host, host-root and container"
    );
}

/// Why one build per job loses no test: the tests compiled without a feature are a subset
/// of those compiled with it only while no code is gated on a feature being OFF. Only
/// `privileged-tests` is (test_no_sudo.rs, and tests ignored outside a privileged build),
/// and no unprivileged lane is folded into a privileged one.
#[test]
fn no_code_is_gated_on_an_integration_feature_being_off() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut offenders = Vec::new();
    let mut scanned = 0;
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let entry = entry.expect("dir entry");
            let file_type = entry.file_type().expect("file type");
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if !name.starts_with('.') && name != "target" && name != "node_modules" {
                    pending.push(path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            scanned += 1;
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let squeezed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            for feature in ["integration-fast", "integration-slow"] {
                for negation in ["not(feature=", "not(any(feature=", "not(all(feature="] {
                    if squeezed.contains(&format!("{negation}\"{feature}\"")) {
                        offenders.push(format!("{}: {negation}\"{feature}\"", path.display()));
                    }
                }
            }
        }
    }
    assert!(
        scanned > 100,
        "scanned {scanned} .rs files; the walk found too few to mean anything"
    );
    assert!(
        offenders.is_empty(),
        "code gated on an integration feature being off: {offenders:?}"
    );
}

/// The SnapshotEnabled lanes run bench-vm right after test-root. `cargo bench` builds in the
/// bench profile, which cargo keeps apart from release, so it rebuilt the workspace crates
/// test-root had just built (7.6 to 7.9 min, run 45935858819). bench-vm builds the benches
/// as `cargo test` with test-root's profile and features, so only the two bench binaries
/// compile.
#[test]
fn bench_vm_reuses_the_test_root_build() {
    let makefile = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Makefile"));
    let rules = makefile_rules(&makefile);
    let root_recipe = rules["_test-root"].1.join(" ");
    let root_features: Vec<&str> = root_recipe
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|w| w[0] == "--features")
        .map(|w| w[1])
        .collect();
    assert_eq!(root_features, ["privileged-tests"], "_test-root's features");
    let nextest = makefile
        .lines()
        .find(|l| l.starts_with("NEXTEST :="))
        .expect("Makefile defines NEXTEST");
    assert!(
        root_recipe.contains("$(NEXTEST)") && nextest.contains("--release"),
        "_test-root builds through $(NEXTEST) in the release profile: {nextest}"
    );

    let bench = rules["bench-vm"].1.join(" ");
    let bench = bench.replace("$(BENCH_VM_CARGO)", "");
    let cargo = makefile
        .lines()
        .skip_while(|l| !l.starts_with("BENCH_VM_CARGO ="))
        .take_while(|l| !l.starts_with("bench-vm:"))
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        cargo.contains("$(CARGO) test --release --features privileged-tests"),
        "BENCH_VM_CARGO must build with test-root's profile and features: {cargo}"
    );
    for name in ["exec", "clone"] {
        assert!(
            bench.contains(&format!("--bench {name} -- --test")),
            "bench-vm must run the {name} benchmarks once each: {bench}"
        );
    }
    assert!(
        !bench.contains("$(CARGO) bench") && !cargo.contains("$(CARGO) bench"),
        "bench-vm uses the bench profile again: {bench}"
    );
}

/// Whether a test file is compiled into the fc-mock job's build (the default features plus
/// privileged-tests), judged by its file-level `#![cfg(...)]` only.
fn in_the_mock_vmm_build(text: &str) -> bool {
    let Some(cfg) = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("#![cfg("))
    else {
        return true;
    };
    let cfg: String = cfg.chars().filter(|c| !c.is_whitespace()).collect();
    if cfg.contains("not(feature=\"privileged-tests\")") {
        return false;
    }
    let built = ["integration-fast", "integration-slow", "privileged-tests"];
    let features = regex::Regex::new(r#"feature="([^"]+)""#).unwrap();
    features.captures_iter(&cfg).all(|c| built.contains(&&c[1])) && !cfg.contains("target_arch")
}

/// The fc-mock job's tests start real containers. ECR Public limits what one address may
/// download and GitHub's runners share addresses, so the image must be in podman's storage
/// before the tests run, from the job's cache, under the name the tests use.
#[test]
fn the_mock_vmm_job_loads_its_test_image_before_the_tests() {
    let common = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/common/mod.rs"));
    let image = regex::Regex::new(r#"pub const ALPINE_IMAGE: &str = "([^"]+)""#)
        .unwrap()
        .captures(&common)
        .expect("ALPINE_IMAGE")[1]
        .to_string();
    let ci = parse_workflow("ci.yml");
    let steps = workflow_job(&ci, "fc-mock")["steps"]
        .as_sequence()
        .expect("fc-mock steps");
    let at = |what: &str, found: &dyn Fn(&Value) -> bool| {
        steps
            .iter()
            .position(found)
            .unwrap_or_else(|| panic!("the fc-mock job has no step that {what}"))
    };
    let restore = at("restores the image from the cache", &|s| {
        s["uses"]
            .as_str()
            .is_some_and(|u| u.starts_with("actions/cache/restore@"))
            && s["with"]["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("/fc-mock-image"))
    });
    let load = at("loads the image the tests name", &|s| {
        s["env"]["IMAGE"].as_str() == Some(image.as_str())
            && s["run"].as_str().is_some_and(|r| {
                r.contains("podman load -i") && r.contains("podman image exists \"$IMAGE\"")
            })
    });
    let test = at("runs the tests", &|s| {
        s["name"].as_str() == Some("Test fc-mock")
    });
    assert!(
        restore < load && load < test,
        "restore {restore}, load {load}, test {test}"
    );
}

/// The fc-mock job (GitHub-hosted) names on its command line the binaries that hold the
/// tests its filter selects, so the build skips the rest. A test added under a matching
/// name in another file would otherwise drop out of the job without a sign.
#[test]
fn the_mock_vmm_job_builds_the_binaries_its_filter_selects() {
    let ci = parse_workflow("ci.yml");
    let step = workflow_job(&ci, "fc-mock")["steps"]
        .as_sequence()
        .expect("fc-mock steps")
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some("Test fc-mock"))
        .expect("fc-mock has a Test fc-mock step");
    let run = step["run"].as_str().expect("run");
    let words: Vec<&str> = run.split_whitespace().collect();
    let named: BTreeSet<&str> = words
        .windows(2)
        .filter(|w| w[0] == "--test")
        .map(|w| w[1])
        .collect();
    let lib = words.contains(&"--lib");
    let patterns: Vec<regex::Regex> = regex::Regex::new(r"test\(/([^/]+)/\)")
        .unwrap()
        .captures_iter(run)
        .map(|c| regex::Regex::new(&c[1]).unwrap())
        .collect();
    let excluded: BTreeSet<String> = regex::Regex::new(r"not test\(=([^)]+)\)")
        .unwrap()
        .captures_iter(run)
        .map(|c| c[1].to_string())
        .collect();
    assert!(
        patterns.len() >= 3,
        "read {} patterns from: {run}",
        patterns.len()
    );

    // A test function: a `fn` whose attribute lines just above name a test attribute.
    let test_fns = |text: &str| -> Vec<String> {
        let lines: Vec<&str> = text.lines().collect();
        let fn_name = regex::Regex::new(r"^\s*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)").unwrap();
        let mut found = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let Some(c) = fn_name.captures(line) else {
                continue;
            };
            let attrs = lines[i.saturating_sub(4)..i].join("\n");
            if attrs.contains("#[test]") || attrs.contains("::test") {
                found.push(c[1].to_string());
            }
        }
        found
    };
    let selected =
        |name: &str| !excluded.contains(name) && patterns.iter().any(|p| p.is_match(name));

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut wanted = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("tests")).expect("tests/") {
        let path = entry.expect("entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = read_file(path.clone());
        if !in_the_mock_vmm_build(&text) {
            continue;
        }
        if test_fns(&text).iter().any(|n| selected(n)) {
            wanted.insert(path.file_stem().unwrap().to_string_lossy().into_owned());
        }
    }
    let mut lib_wanted = Vec::new();
    let mut pending = vec![root.join("src")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("src dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let text = read_file(path.clone());
                lib_wanted.extend(test_fns(&text).into_iter().filter(|n| selected(n)));
            }
        }
    }
    assert!(
        !wanted.is_empty(),
        "found no test file the filter selects: the scan read nothing"
    );
    let named_owned: BTreeSet<String> = named.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        named_owned, wanted,
        "the fc-mock step's --test list must be exactly the files holding tests its filter selects"
    );
    assert_eq!(
        lib,
        !lib_wanted.is_empty(),
        "--lib on the fc-mock step: library tests the filter selects: {lib_wanted:?}"
    );
}

/// The Fleet Web job runs its browser suite in shards, one package.json script each. Every
/// Playwright config must run in exactly one shard, and `pnpm test:e2e` (what README.md
/// tells people to run) must be the shards in order, so CI and a local run cover the same.
#[test]
fn fleet_web_shards_run_every_playwright_config() {
    let ci = parse_workflow("ci.yml");
    let shards: Vec<String> = workflow_job(&ci, "fleet-web")["strategy"]["matrix"]["shard"]
        .as_sequence()
        .expect("fleet-web has a shard matrix")
        .iter()
        .map(|v| v.as_str().expect("shard name").to_string())
        .collect();
    let web = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fleet/web");
    let package: serde_json::Value =
        serde_json::from_str(&read_file(web.join("package.json"))).expect("package.json parses");
    let scripts = &package["scripts"];
    let script = |name: &str| -> String {
        scripts[name]
            .as_str()
            .unwrap_or_else(|| panic!("package.json has no {name} script"))
            .to_string()
    };
    let in_order = shards
        .iter()
        .map(|s| format!("pnpm test:e2e:{s}"))
        .collect::<Vec<_>>()
        .join(" && ");
    assert_eq!(
        script("test:e2e"),
        in_order,
        "test:e2e must be the CI shards in order"
    );

    let mut ran: BTreeMap<String, usize> = BTreeMap::new();
    for shard in &shards {
        for command in script(&format!("test:e2e:{shard}")).split("&&") {
            let words: Vec<&str> = command.split_whitespace().collect();
            assert_eq!(
                words.get(..2),
                Some(&["playwright", "test"][..]),
                "{shard}: {command}"
            );
            let config = match words.iter().position(|w| *w == "-c") {
                Some(i) => words[i + 1].to_string(),
                None => "playwright.config.ts".to_string(),
            };
            *ran.entry(config).or_default() += 1;
        }
    }
    let configs: BTreeMap<String, usize> = std::fs::read_dir(&web)
        .expect("fleet/web")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("playwright.") && n.ends_with(".config.ts"))
        .map(|n| (n, 1))
        .collect();
    assert!(
        configs.len() >= 7,
        "found {} Playwright configs",
        configs.len()
    );
    assert_eq!(
        ran, configs,
        "each Playwright config runs in exactly one shard"
    );
}

/// CI compiles this workspace with codegen-units=16 and no LTO: the shipped profile
/// (codegen-units=1, thin LTO) compiles the 220k-line fcvm crate on one core, 420 s for make
/// build and 546 s for test-root's test build on a 96-vCPU arm64 box, against 128 and 132 s.
/// The Makefile gives the profile as `--config` to this workspace's cargo commands only
/// (FCVM_CI_PROFILE=light): through CARGO_PROFILE_RELEASE_* in the environment it also
/// reached the Firecracker and Cloud Hypervisor builds `fcvm setup` runs, overriding their own
/// profiles, in every lane. One self-hosted lane (Host-Root-arm64-SnapshotDisabled) and
/// Packaging keep the shipped profile. fc-mock runs cargo directly and builds nothing else,
/// so it sets the environment.
#[test]
fn ci_builds_use_the_light_profile_but_one_lane() {
    let makefile = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Makefile"));
    let line = |prefix: &str| -> String {
        makefile
            .lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("the Makefile has no `{prefix}` line"))
            .to_string()
    };
    assert_eq!(
        line("CARGO_CI_CONFIG ="),
        "CARGO_CI_CONFIG = $(if $(filter light,$(FCVM_CI_PROFILE)),--config \
         profile.release.codegen-units=16 --config 'profile.release.lto=\"off\"')"
    );
    assert!(line("override CARGO =").ends_with("$(CARGO_CI_CONFIG)"));
    assert!(line("NEXTEST :=").contains("$(CARGO_CI_CONFIG)"));
    assert!(
        makefile.contains("CONTAINER_TEST_OPTIONS += -e FCVM_CI_PROFILE\n"),
        "the container build must receive the CI profile"
    );

    let ci = parse_workflow("ci.yml");
    let env_of = |job: &str, name: &str| -> Option<String> {
        workflow_job(&ci, job)["env"][name]
            .as_str()
            .map(str::to_string)
    };
    for job in ["host", "container"] {
        assert_eq!(
            env_of(job, "FCVM_CI_PROFILE").as_deref(),
            Some("light"),
            "{job}"
        );
    }
    assert_eq!(
        env_of("host-root", "FCVM_CI_PROFILE").as_deref(),
        Some(
            "${{ (matrix.arch == 'arm64' && matrix.mode == 'SnapshotDisabled') && 'shipped' \
             || 'light' }}"
        )
    );
    assert_eq!(
        env_of("fc-mock", "CARGO_PROFILE_RELEASE_CODEGEN_UNITS").as_deref(),
        Some("16")
    );
    assert_eq!(
        env_of("fc-mock", "CARGO_PROFILE_RELEASE_LTO").as_deref(),
        Some("off")
    );
    // Nothing that runs `fcvm setup` (which builds Firecracker and Cloud Hypervisor) carries
    // the environment overrides, and Packaging carries no profile at all.
    for job in ["host", "host-root", "container", "packaging"] {
        for name in [
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
            "CARGO_PROFILE_RELEASE_LTO",
        ] {
            assert_eq!(env_of(job, name), None, "{job} sets {name}");
        }
    }
    assert_eq!(env_of("packaging", "FCVM_CI_PROFILE"), None);
    for name in [
        "FCVM_CI_PROFILE",
        "CARGO_PROFILE_RELEASE_CODEGEN_UNITS",
        "CARGO_PROFILE_RELEASE_LTO",
    ] {
        assert!(
            ci["env"][name].is_null(),
            "{name} must not be workflow-wide"
        );
    }
}

/// A recipe that runs under TARGET_LEASE_SHELL needs target/: the wrapper refuses to run
/// without it. clean-test-data runs under it, so cargo-target-link is a prerequisite whatever
/// CLEAN_PRUNE says; with only `build` (dropped under CLEAN_PRUNE=0) a fresh checkout's clean
/// failed before its first command, hidden by CI's `|| true`.
#[test]
fn clean_test_data_links_target_without_a_build() {
    let makefile = read_file(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Makefile"));
    let rules = makefile_rules(&makefile);
    let leased: Vec<&str> = makefile
        .lines()
        .filter_map(|l| l.strip_suffix(": private SHELL := $(TARGET_LEASE_SHELL)"))
        .collect();
    assert!(
        leased.contains(&"clean-test-data"),
        "clean-test-data runs under the lease"
    );
    let prerequisites = &rules["clean-test-data"].0;
    assert!(
        prerequisites.first().map(String::as_str) == Some("cargo-target-link"),
        "clean-test-data's prerequisites must start with cargo-target-link, unconditionally: \
         {prerequisites:?}"
    );
}

/// runner-bundle.yml's publish job reads the artifact the build job uploaded. upload-artifact
/// keeps each file's path relative to the uploaded paths' common ancestor, so every file the
/// publish step names must be one of those relative paths. A name that is not (`MANIFEST` for
/// an upload of `/out/bundle/MANIFEST` beside `/out/*.tar.gz`) fails the first publish of
/// each release under `set -e`, after the build has passed.
#[test]
fn runner_bundle_publish_reads_the_paths_the_artifact_keeps() {
    let workflow = parse_workflow("runner-bundle.yml");
    let upload = workflow_job(&workflow, "build")["steps"]
        .as_sequence()
        .expect("build steps")
        .iter()
        .find(|s| {
            s["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("actions/upload-artifact"))
        })
        .expect("build uploads an artifact");
    let paths: Vec<&str> = upload["with"]["path"]
        .as_str()
        .expect("upload path list")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let first: Vec<&str> = paths[0].split('/').collect();
    let common = (0..first.len())
        .take_while(|&i| paths.iter().all(|p| p.split('/').nth(i) == Some(first[i])))
        .count()
        .min(first.len() - 1);
    let prefix = first[..common].join("/") + "/";
    let kept: BTreeSet<String> = paths
        .iter()
        .map(|p| p.strip_prefix(prefix.as_str()).unwrap().to_string())
        .collect();
    let publish = workflow_job(&workflow, "publish")["steps"]
        .as_sequence()
        .expect("publish steps")
        .iter()
        .filter_map(|s| s["run"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut named = 0;
    for word in publish.split_whitespace() {
        let word = word.trim_matches(|c| c == '"' || c == '\'' || c == ';' || c == ')');
        if word.ends_with("MANIFEST") || word.starts_with("fcvm-runner-bundle-") {
            named += 1;
            assert!(
                kept.contains(word),
                "the publish step reads `{word}`, which the artifact does not hold; it holds {kept:?}"
            );
        }
    }
    assert!(
        named >= 3,
        "found only {named} artifact files named in the publish step"
    );
}

/// vmm.yml runs its build jobs on pull requests, so those jobs build a pull request's code.
/// Every job that can run on `pull_request` must hold no more than `contents: read`, name no
/// secret or token, and interpolate no `github.event` value into a `run:` line. A job that may
/// write (publishing releases, pushing the digests branch) must say in its `if:` that it never
/// runs on `pull_request`; "only on main" by ref alone is not that statement.
#[test]
fn vmm_pull_request_jobs_hold_no_secret_and_no_write_permission() {
    let workflow = parse_workflow("vmm.yml");
    assert!(
        triggers(&workflow).get("pull_request").is_some(),
        "vmm.yml has no pull_request trigger, so this check covers nothing"
    );
    let top = workflow
        .get("permissions")
        .expect("vmm.yml sets no top-level permissions");
    assert!(
        top.as_mapping().is_some_and(|m| m.is_empty()),
        "vmm.yml's top-level permissions must be {{}}, got {top:?}"
    );
    let jobs = workflow
        .get("jobs")
        .and_then(Value::as_mapping)
        .expect("vmm.yml has no jobs");
    let mut pr_jobs = 0;
    let mut problems = Vec::new();
    for (name, job) in jobs {
        let name = name.as_str().unwrap_or("?");
        let condition = job.get("if").and_then(Value::as_str).unwrap_or("");
        if condition.contains("github.event_name != 'pull_request'") {
            continue;
        }
        pr_jobs += 1;
        let permissions = job.get("permissions");
        let read_only = permissions.and_then(Value::as_mapping).is_some_and(|m| {
            m.iter()
                .all(|(k, v)| k.as_str() == Some("contents") && v.as_str() == Some("read"))
        });
        if !read_only {
            problems.push(format!(
                "{name}: runs on pull_request with permissions {permissions:?}, want contents: read"
            ));
        }
        let text = serde_norway::to_string(job).unwrap();
        for forbidden in ["secrets.", "github.token", "id-token", "aws-actions/"] {
            if text.contains(forbidden) {
                problems.push(format!(
                    "{name}: runs on pull_request and names `{forbidden}`"
                ));
            }
        }
        for step in job
            .get("steps")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
        {
            if let Some(run) = step.get("run").and_then(Value::as_str) {
                if run.contains("${{ github.event.") {
                    problems.push(format!(
                        "{name}: a run: line interpolates github.event (pass it through env:)"
                    ));
                }
            }
        }
    }
    assert!(
        pr_jobs > 0,
        "no vmm.yml job runs on pull_request, so nothing was checked"
    );
    assert!(problems.is_empty(), "{problems:#?}");
}

/// vmm-build.sh runs the container runtime build as a plain command, so a failed build fails
/// the job. Read through a process substitution (`read < <(build | tail -1)`), a crun
/// configure error left the job green with no archive: bash does not see the exit status of
/// a process substitution, and `set -e` cannot act on it.
#[test]
fn vmm_build_fails_when_the_container_runtime_build_fails() {
    let script = std::fs::read_to_string(repo_root().join("scripts/vmm-build.sh")).unwrap();
    let calls: Vec<&str> = script
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter(|l| l.contains("container-runtime-build.sh"))
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "expected one call of the runtime build: {calls:?}"
    );
    let call = calls[0];
    for hiding in ["<(", "$(", "`", "|", "||", "&&", ";"] {
        assert!(
            !call.contains(hiding),
            "the runtime build's exit status can be lost through {hiding:?}: {call}"
        );
    }
}

/// Runs scripts/container-runtime-build.sh with `engine` as $CONTAINER_ENGINE, into a fresh
/// directory. Returns (success, output directory, stdout).
fn run_container_runtime_build(engine: &str) -> (bool, tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let (ok, stdout) = run_container_runtime_build_in(dir.path(), engine);
    (ok, dir, stdout)
}

/// Runs scripts/container-runtime-build.sh with `engine` as $CONTAINER_ENGINE, into
/// `dir`/out. Returns (success, stdout).
fn run_container_runtime_build_in(dir: &std::path::Path, engine: &str) -> (bool, String) {
    use std::os::unix::fs::PermissionsExt;
    let stub = dir.join("engine");
    std::fs::write(&stub, format!("#!/bin/bash\n{engine}")).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.join("out");
    let run = std::process::Command::new("bash")
        .arg(repo_root().join("scripts/container-runtime-build.sh"))
        .arg(&out)
        .env("CONTAINER_ENGINE", &stub)
        .output()
        .unwrap();
    (
        run.status.success(),
        String::from_utf8_lossy(&run.stdout).into_owned(),
    )
}

/// A build that fails while packing, after an earlier build into the same directory, leaves
/// that directory as the earlier build left it: no partial archive under the archive's name,
/// and no manifest naming a SHA-256 the archive no longer has.
#[test]
fn a_failed_pack_leaves_the_previous_build_in_place() {
    let engine = r#"for a in "$@"; do case "$a" in *:/out) o=${a%:/out};; esac; done
mkdir -p "$o/root/usr/bin" && echo stub > "$o/root/usr/bin/podman"
"#;
    let dir = tempfile::tempdir().unwrap();
    let (ok, stdout) = run_container_runtime_build_in(dir.path(), engine);
    assert!(ok, "the first build failed: {stdout}");
    let read_out = || {
        let mut files: Vec<_> = std::fs::read_dir(dir.path().join("out"))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name(), std::fs::read(e.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    };
    let before = read_out();
    // The engine succeeds but leaves no root tree, so tar fails while packing.
    let (ok, _) = run_container_runtime_build_in(dir.path(), "exit 0\n");
    assert!(!ok, "the build passed although packing failed");
    assert!(
        read_out() == before,
        "a failed pack changed the output directory of the earlier build"
    );
}

/// A failed build leaves no archive and no manifest behind it, and fails.
#[test]
fn a_failed_container_runtime_build_records_nothing() {
    let (ok, dir, _) = run_container_runtime_build("exit 1\n");
    assert!(!ok, "the build script passed although the engine failed");
    let left: Vec<_> = std::fs::read_dir(dir.path().join("out"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "a failed build left {left:?}");
}

/// A build that succeeds records the archive it packed: manifest.json names it, with its
/// SHA-256, the podman commit and this machine's architecture.
#[test]
fn a_container_runtime_build_records_the_archive_it_packed() {
    // The stub engine stands in for the builder container: it writes one file where the
    // container would mount /out. It refuses a run with a pids limit: podman's default (2048)
    // stopped the parallel Go build on a 96-core host.
    let engine = r#"case " $* " in *" --pids-limit=-1 "*) ;; *) echo "no --pids-limit=-1: $*" >&2; exit 1;; esac
for a in "$@"; do case "$a" in *:/out) o=${a%:/out};; esac; done
mkdir -p "$o/root/usr/bin" && echo stub > "$o/root/usr/bin/podman"
"#;
    let (ok, dir, stdout) = run_container_runtime_build(engine);
    assert!(ok, "the build failed: {stdout}");
    let (name, sha) = stdout.trim().split_once(' ').expect("prints name and sha");
    let archive = std::fs::read(dir.path().join("out").join(name)).unwrap();
    use sha2::Digest;
    assert_eq!(sha, hex::encode(sha2::Sha256::digest(&archive)));
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("out/manifest.json")).unwrap())
            .unwrap();
    let pins =
        std::fs::read_to_string(repo_root().join("scripts/container-runtime/pins.env")).unwrap();
    let podman = pins
        .lines()
        .find_map(|l| l.strip_prefix("PODMAN_COMMIT="))
        .unwrap();
    assert_eq!(
        manifest,
        serde_json::json!([{
            "name": name,
            "commit": podman,
            "arch": std::env::consts::ARCH,
            "libc": "libc-2.39",
            "sha256": sha,
        }])
    );
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The source of the test binary `name`: its file, and the modules it declares other than the
/// helpers every binary shares.
fn test_binary_source(tests: &Path, name: &str) -> String {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let mut source = read(&tests.join(format!("{name}.rs"))).expect("read a test binary's source");
    let modules: Vec<String> = source
        .lines()
        .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        .filter(|module| !["common", "fleet_support"].contains(module))
        .map(str::to_string)
        .collect();
    for module in modules {
        let places = [
            tests.join(name).join(format!("{module}.rs")),
            tests.join(format!("{module}.rs")),
            tests.join(&module).join("mod.rs"),
        ];
        source.extend(places.iter().find_map(|path| read(path)));
    }
    source
}

/// Whether a test binary with this source starts VMs: it uses the shared helpers that spawn
/// fcvm, calls the library's `start_vm`, or finds the fcvm binary and passes it a command
/// that runs one.
fn starts_vms(source: &str) -> bool {
    let compact: String = source.split_whitespace().collect();
    let helpers = source.contains("spawn_fcvm") || source.contains("VmFixture");
    let library = compact.contains("start_vm(");
    let finds = source.contains("find_fcvm_binary") || source.contains("CARGO_BIN_EXE_fcvm");
    let runs = [r#""podman","run""#, r#""snapshot","run""#, r#""serve","#];
    helpers || library || (finds && runs.iter().any(|command| compact.contains(command)))
}

/// `.config/nextest.toml` puts a test in a VM test group by its name, and a VM test with
/// another name got neither the group's cap nor its timeout (#3151). So every binary that
/// starts VMs is also named by `binary()` in the filter of an override that has a group.
#[test]
fn every_binary_that_starts_vms_is_in_a_vm_test_group() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(root.join(".config/nextest.toml"))
        .expect("read .config/nextest.toml");
    let config: toml::Table = text.parse().expect("parse .config/nextest.toml");
    let grouped: Vec<String> = config["profile"]["default"]["overrides"]
        .as_array()
        .expect("the default profile's overrides")
        .iter()
        .filter(|entry| entry.get("test-group").is_some())
        .map(|entry| {
            let filter = entry["filter"].as_str().expect("a filter");
            filter.split_whitespace().collect()
        })
        .collect();
    let in_a_group = |name: &str| {
        let term = format!("binary({name})");
        grouped.iter().any(|filter: &String| {
            filter
                .match_indices(&term)
                .any(|(at, _)| !filter[..at].ends_with('!'))
        })
    };

    // These match what `starts_vms` looks for and start no VM.
    const STARTS_NONE: [&str; 3] = [
        // Holds the strings looked for.
        "test_ci_workflow_coverage",
        // Runs fcvm only to see it refuse its arguments or print help.
        "test_cli_parsing",
        // Gives the helper that captures a child's output children that are not fcvm.
        "test_log_capture",
    ];
    // These start VMs through code that does not show it.
    const STARTS_UNSEEN: [&str; 2] = ["test_image_bake", "test_race_gym"];

    let tests = root.join("tests");
    let mut binaries = BTreeSet::new();
    for entry in std::fs::read_dir(&tests).expect("list tests/") {
        let path = entry.expect("an entry of tests/").path();
        if path.extension().is_some_and(|extension| extension == "rs") {
            let name = path.file_stem().unwrap().to_str().expect("a UTF-8 name");
            binaries.insert(name.to_string());
        }
    }
    for name in STARTS_NONE.iter().chain(&STARTS_UNSEEN) {
        assert!(
            binaries.contains(*name),
            "tests/{name}.rs is gone: take it off the list"
        );
    }
    for name in STARTS_NONE {
        assert!(
            starts_vms(&test_binary_source(&tests, name)),
            "{name} no longer looks like a binary that starts VMs: take it off STARTS_NONE"
        );
    }
    let missing: Vec<&String> = binaries
        .iter()
        .filter(|name| !STARTS_NONE.contains(&name.as_str()))
        .filter(|name| {
            STARTS_UNSEEN.contains(&name.as_str()) || starts_vms(&test_binary_source(&tests, name))
        })
        .filter(|name| !in_a_group(name))
        .collect();
    assert!(
        missing.is_empty(),
        "these test binaries start VMs and no override with a test-group names them: {missing:?}. \
         Add `binary(<name>)` to the snapshot-tests or vm-tests filter in .config/nextest.toml"
    );
}
