//! Executable guards for the log-scanning and review-gate footguns.
//!
//! Each of these pins a mistake that has actually shipped and reported green.
//! They are written to go RED if the underlying pattern regresses — a doc that
//! says "don't use `grep '^ *FAIL'`" cannot fire; these can.
//!
//! Every assertion here was confirmed to fail with the corresponding fix
//! reverted (see the PR body for the observed failure output).

use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run_scan(log: &Path) -> (String, i32) {
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/scan-test-log.sh"))
        .arg(log)
        .output()
        .expect("scan-test-log.sh must be runnable");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (s, out.status.code().unwrap_or(-1))
}

fn field(out: &str, key: &str) -> i64 {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("scan output has no `{key}:` field:\n{out}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("`{key}` is not a number ({e}):\n{out}"))
}

/// The summary's flaky count must be read from the form nextest actually emits.
///
/// Measured against 59 cached CI job logs: the parenthetical is never `(N flaky)`
/// alone, it is `(1 slow, 1 flaky)`. A pattern anchored on `\(([0-9]+) flaky\)`
/// therefore matched nothing in production and the flaky gate never once fired,
/// while reporting `verdict: CLEAN`, exit 0, on a log whose own summary said
/// otherwise. Job 93992054596 is exactly that log.
#[test]
fn the_summary_flaky_count_is_read_when_other_items_share_the_parens() {
    let log = repo_root().join("tests/fixtures/nextest-flaky-with-slow.log");
    let (out, code) = run_scan(&log);

    assert!(
        out.contains("verdict: FLAKY"),
        "a summary reading `(1 slow, 1 flaky)` must be reported FLAKY. If this says \
         CLEAN, the flaky pattern requires `flaky` to be the only item in the parens \
         and cannot match a real nextest summary.\n{out}"
    );
    assert_eq!(code, 1, "a flaky run must exit non-zero.\n{out}");
}

/// Every summary in the log must be judged, not only the last one.
///
/// The SnapshotEnabled matrix runs the suite twice in one job, so a job log
/// carries two summary lines. In 7 of the 19 cached multi-summary jobs the flaky
/// summary is the FIRST one, and `tail -1` discards it.
#[test]
fn a_flaky_summary_is_not_discarded_by_a_later_clean_one() {
    let log = repo_root().join("tests/fixtures/nextest-two-summaries-flaky-first.log");
    let (out, code) = run_scan(&log);

    assert!(
        out.contains("verdict: FLAKY"),
        "the FIRST summary reports 2 flaky and must not be dropped in favour of the \
         last. A scanner that only reads the final summary is blind to the first \
         suite run in every SnapshotEnabled job.\n{out}"
    );
    assert_eq!(code, 1, "a flaky run must exit non-zero.\n{out}");
}

/// A retry counts however its first attempt died, not only when it said FAIL.
///
/// nextest reports a slow-timeout kill as `TRY 1 TMT`. Five such retries occurred
/// in the last 6 days of CI (900s hang, then a 7s pass), every one inside a job
/// that reported green. A pattern matching only `TRY n FAIL` cannot see them.
#[test]
fn a_retry_after_a_timeout_kill_is_counted() {
    let log = repo_root().join("tests/fixtures/nextest-retry-timeout.log");
    let (out, code) = run_scan(&log);

    assert_eq!(
        field(&out, "try_fail"),
        1,
        "`TRY 1 TMT` is a retried failure and must be counted. A 900s hang that \
         passes on retry is a hang bug, not contention, and this is the only place \
         it is visible.\n{out}"
    );
    assert_eq!(
        code, 1,
        "a run containing a retried timeout must not be reported clean.\n{out}"
    );
}

/// THE trap: nextest writes a retry as `TRY 1 FAIL`, so `grep '^ *FAIL'` matches
/// none of them. A test that failed and then passed on retry disappears into a
/// green total — which is precisely how a flake survives review.
#[test]
fn a_retry_is_counted_as_a_retry_and_not_lost() {
    let log = repo_root().join("tests/fixtures/nextest-flaky.log");
    let (out, code) = run_scan(&log);

    assert_eq!(
        field(&out, "try_fail"),
        1,
        "the `TRY 1 FAIL` line must be counted. If this is 0, the pattern has \
         regressed to something that cannot see retries, and every flake will \
         now report as a clean pass.\n{out}"
    );
    // Assert the SPECIFIC verdict, not merely "nonzero". An earlier version used
    // `assert_ne!(code, 0)` and passed for the wrong reason: dropping the literal
    // `^[` ANSI strip made the summary line unparseable, so the verdict silently
    // became UNKNOWN (exit 3) instead of FLAKY (exit 1) — still nonzero, still
    // "passing", while the scanner had in fact stopped understanding the log.
    assert_eq!(
        code, 1,
        "a run containing a retry must be reported FLAKY (exit 1), not clean and \
         not UNKNOWN. Exit 3 here means the summary line was not parsed — check \
         that BOTH ANSI encodings are still being stripped.\n{out}"
    );
    assert!(
        out.contains("verdict: FLAKY"),
        "the verdict must name the flake explicitly.\n{out}"
    );
    // The fixture's summary is wrapped in the literal `^[` ANSI form produced by
    // `gh run view --log`. If stripping regresses to real-ESC only, this line
    // stops matching and the whole scan degrades to UNKNOWN.
    assert!(
        out.contains("681 tests run"),
        "the summary must be parsed out of literal `^[`-encoded ANSI.\n{out}"
    );
}

/// Test bodies print their own `PASSED:` lines. Counting `grep -c PASS` mixes
/// those with nextest's verdicts — measured once at 136 against a real 119.
#[test]
fn test_internal_passed_lines_do_not_inflate_the_verdict_count() {
    let log = repo_root().join("tests/fixtures/nextest-flaky.log");
    let (out, _) = run_scan(&log);

    // The fixture has exactly 3 `PASS [` verdicts and 4 test-internal
    // "PASSED:"/"PASSED!" lines that must not be counted.
    assert_eq!(
        field(&out, "pass"),
        3,
        "only `PASS [` verdicts count. A higher number means the pattern is \
         also matching the `PASSED:` lines test bodies print themselves.\n{out}"
    );
}

/// `TRY 1 FAIL [` also ends in ` FAIL [`, so a naive hard-failure pattern
/// double-reports every retry as a hard failure.
#[test]
fn a_retry_is_not_also_counted_as_a_hard_failure() {
    let log = repo_root().join("tests/fixtures/nextest-flaky.log");
    let (out, _) = run_scan(&log);

    assert_eq!(
        field(&out, "fail"),
        0,
        "the fixture contains no hard `FAIL [` verdict — only a retry. A nonzero \
         count means `TRY n FAIL` is being double-counted as a hard failure.\n{out}"
    );
}

/// Logs arrive with real ESC bytes locally and the literal two-character `^[`
/// form from `gh run view --log`. Both must be stripped or every pattern
/// silently misses.
#[test]
fn both_ansi_encodings_are_stripped() {
    let dir = std::env::temp_dir().join(format!("fcvm-logscan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("real-esc.log");
    // Real ESC (0x1b) rather than the caret form used in the checked-in fixture.
    let body = format!(
        "{esc}[35;1m  TRY 1 FAIL{esc}[0m [   2.9s] (--) fcvm::t test_x\n\
         {esc}[32;1m     Summary{esc}[0m [ 10.0s] 1 tests run: 1 passed, 0 skipped\n",
        esc = '\u{1b}'
    );
    std::fs::write(&log, body).unwrap();

    let (out, _) = run_scan(&log);
    assert_eq!(
        field(&out, "try_fail"),
        1,
        "a retry wrapped in real ESC sequences must still be seen.\n{out}"
    );
    assert!(
        out.contains("1 tests run"),
        "the summary line must survive ANSI stripping.\n{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run with no summary line is UNKNOWN, never CLEAN. GitHub will not serve
/// job logs until the whole run completes, so a truncated log is a normal thing
/// to be handed — and reporting it clean is how a half-finished run gets merged.
#[test]
fn a_log_without_a_summary_is_never_reported_clean() {
    let dir = std::env::temp_dir().join(format!("fcvm-logscan-nosum-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("truncated.log");
    std::fs::write(&log, "        PASS [   0.01s] (1/2) fcvm::t test_a\n").unwrap();

    let (out, code) = run_scan(&log);
    assert_ne!(code, 0, "a truncated log must not exit 0:\n{out}");
    assert!(
        out.contains("UNKNOWN"),
        "a missing summary must be reported as UNKNOWN, not CLEAN.\n{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Review-thread gate
// ---------------------------------------------------------------------------

/// Fail with ONE clear message when the gate's own dependency is missing, instead of
/// six assertion failures whose real cause ("jq: command not found") is buried in the
/// captured output. This bit for real: `jq` was absent from the CI container, and the
/// first symptom was six unrelated-looking test failures.
fn require_jq() {
    let ok = Command::new("sh")
        .args(["-c", "command -v jq"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        ok,
        "`jq` is not installed, and the review-thread gate cannot run without it. \
         This is a MISSING DEPENDENCY, not a broken gate — install jq (it is in the \
         Containerfile for exactly this reason). The gate itself refusing to render a \
         verdict without jq is covered by `the_gate_blocks_when_it_cannot_run_at_all`."
    );
}

/// Every review-thread fixture carries the PR-level fields the gate reads: the head
/// commit, a check suite dating its arrival, and a stranger's APPROVED review of that
/// head. Without them the gate blocks on an unreviewed head — correctly — and each of
/// these tests would then pass for the wrong reason, testing coverage instead of the
/// rule it is named for. An APPROVED review is not a finding, so it adds nothing to
/// answer; it only says the head was looked at.
fn run_threads(fixture: &str) -> (String, i32) {
    require_jq();
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(repo_root().join("tests/fixtures").join(fixture))
        .output()
        .expect("check-review-threads.sh must be runnable");
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (s, out.status.code().unwrap_or(-1))
}

/// A PR can sit at all-green CI, MERGEABLE, and still carry unanswered findings.
/// Observed: 15 green checks with 19 unresolved threads. CI state says nothing
/// about whether a review was answered.
#[test]
fn unresolved_review_threads_block_the_merge() {
    let (out, code) = run_threads("review-threads-unresolved.json");
    assert_ne!(code, 0, "unresolved threads must block:\n{out}");
    assert!(
        out.contains("2 unresolved"),
        "both unresolved threads must be reported, including the outdated one — \
         `isOutdated` means the diff moved, not that the finding was handled.\n{out}"
    );
}

/// The counterpart: the gate must be able to pass, or it is just a wall.
/// "Fully resolved" now means resolved AND dispositioned — the fixture's
/// thread carries a NOT-A-DEFECT reply, since resolution alone stopped
/// being sufficient when every resolved thread began requiring an answer.
#[test]
fn a_fully_resolved_pr_passes_the_gate() {
    let (out, code) = run_threads("review-threads-clear.json");
    assert_eq!(
        code, 0,
        "an all-resolved, dispositioned PR must pass:\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");
}

/// Resolving a "this is broken" finding requires citing a test that was watched
/// failing. Closing it on the same judgement that shipped the bug is not proof.
#[test]
fn a_resolved_defect_claim_without_a_red_test_blocks_the_merge() {
    let (out, code) = run_threads("review-threads-resolved-unproven.json");
    assert_ne!(
        code, 0,
        "a resolved thread describing a panic, with no RED-VERIFIED reply, must \
         block — otherwise a defect is closed by assertion.\n{out}"
    );
    // The gate names the missing thing rather than guessing whether the
    // finding was defect-shaped: the regex that used to decide that failed
    // both ways (AGENTS.md), so an undispositioned resolved thread blocks
    // whatever it says.
    assert!(out.contains("carry no disposition reply"), "{out}");
}

/// ...and citing the test clears it, so the rule is satisfiable.
#[test]
fn a_resolved_defect_claim_with_a_red_test_is_accepted() {
    let (out, code) = run_threads("review-threads-resolved-proven.json");
    assert_eq!(
        code, 0,
        "a RED-VERIFIED reply must satisfy the gate:\n{out}"
    );
}

/// A gate that cannot run must BLOCK, not pass.
///
/// This is a regression test for the gate itself. `jq` is absent from the CI container,
/// so every `jq` call errored to stderr, the counts came back empty, and the script
/// printed `verdict: CLEAR` and exited 0 — waving every PR through precisely because it
/// could not evaluate any of them. Strictly worse than no gate, because it looks like one.
///
/// Runs the script with a PATH that genuinely cannot reach `jq`. Note `/bin` is a symlink
/// to `/usr/bin` on usr-merged systems, so removing one directory from PATH does NOT hide
/// a tool — the PATH has to be replaced outright.
#[test]
fn the_gate_blocks_when_it_cannot_run_at_all() {
    let empty = std::env::temp_dir().join(format!("fcvm-nodeps-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();

    let out = Command::new("/usr/bin/bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(repo_root().join("tests/fixtures/review-threads-unresolved.json"))
        .env("PATH", &empty) // jq unreachable
        .output()
        .expect("script must be runnable");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let code = out.status.code().unwrap_or(-1);

    assert_ne!(
        code, 0,
        "with `jq` unreachable the gate MUST NOT exit 0. Exit 0 here means it reported a \
         verdict it had no ability to compute.\n{combined}"
    );
    assert!(
        !combined.contains("verdict: CLEAR"),
        "the gate claimed CLEAR while unable to parse anything — fail closed, always.\n{combined}"
    );
    assert!(
        combined.contains("BLOCKED"),
        "a gate that cannot evaluate must say so explicitly.\n{combined}"
    );
    let _ = std::fs::remove_dir_all(&empty);
}

/// The gate must work on REAL data, not only on fixtures someone hand-wrote.
///
/// This exists because a hand-written fixture lied. It carried two comments per thread
/// while the query asked for `comments(first: 1)`, so the "a RED-VERIFIED reply satisfies
/// the gate" test passed against a response the code could never produce — green, and
/// proving nothing. `scripts/capture-review-threads-fixture.sh` now dumps what the gate
/// itself assembles (`--dump-payload`), so a fixture cannot drift from the query, and
/// cannot omit a field the gate later starts reading — which is how the previous capture,
/// taken before the gate read the head at all, ended up blocking every test that used it.
///
/// Captured from PR #867 on 2026-08-28 at 22:43Z: head 9ebed542, 18 threads with 3
/// unresolved, 44 reviews, 17 top-level comments. It replaces a capture of PR #748, whose
/// threads have all been resolved since, leaving nothing unresolved to parse.
#[test]
fn the_gate_handles_a_real_captured_pr_response() {
    let (out, code) = run_threads("review-threads-live-867.json");

    assert_ne!(code, 0, "a PR with unresolved threads must block:\n{out}");
    assert!(
        out.contains("18 total, 3 unresolved"),
        "the captured response has 18 threads with 3 unresolved; if this count moved, \
         re-capture with scripts/capture-review-threads-fixture.sh and check WHY.\n{out}"
    );
    // Real bodies are markdown with badges, HTML comments and embedded shell blocks —
    // far messier than anything hand-written. Parsing must survive that.
    assert!(
        out.contains("UNRESOLVED"),
        "individual findings must still be listed from real, messy bodies.\n{out}"
    );
}

/// Every fixture must carry the fields the live query actually selects. A fixture missing
/// one would make the gate silently skip a check it believes it performed.
///
/// The check reads the payload rather than searching its text. A substring search cannot
/// say WHERE a name appears, and every PR-level name also occurs inside a thread comment,
/// so `"comments"` is found in a payload that carries no PR-level comments connection at
/// all. `the_fixture_shape_check_reads_the_payload_not_the_text` pins that.
fn fixture_shape_problem(name: &str, text: &str) -> Option<String> {
    let hint = "Regenerate it with scripts/capture-review-threads-fixture.sh, or add the \
                field by hand; a fixture that does not match the query lets a test pass \
                against data the code can never receive.";
    let doc: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Some(format!("fixture {name} is not JSON: {e}")),
    };
    let pr = &doc["data"]["repository"]["pullRequest"];
    if !pr.is_object() {
        return Some(format!(
            "fixture {name} has no .data.repository.pullRequest object. {hint}"
        ));
    }
    // The head, and the check suites that date its arrival. Without them the gate answers
    // "this gate cannot tell whether the code being merged was reviewed", which is a BLOCK,
    // so every test using such a fixture fails for a reason unrelated to what it asserts.
    if !pr["headRefOid"].is_string() {
        return Some(format!(
            "fixture {name}: .data.repository.pullRequest.headRefOid is not a string. {hint}"
        ));
    }
    let suites = &pr["commits"]["nodes"][0]["commit"]["checkSuites"]["nodes"];
    if !suites.is_array() {
        return Some(format!(
            "fixture {name}: .commits.nodes[0].commit.checkSuites.nodes is not an array. {hint}"
        ));
    }
    // The three connections a claim can arrive in. Each is its own PR-level field: a
    // thread's comments connection is not the PR's.
    for field in ["reviews", "comments", "reviewThreads"] {
        if !pr[field]["nodes"].is_array() {
            return Some(format!(
                "fixture {name}: .data.repository.pullRequest.{field}.nodes is not an \
                 array. {hint}"
            ));
        }
    }
    // A review's own inline comments, which is how the gate tells a submitted review from
    // the empty container GitHub mints for a reply to a comment thread. A fixture without
    // them makes every empty review on the head decline coverage for the wrong reason.
    for (i, review) in pr["reviews"]["nodes"]
        .as_array()
        .expect("checked above")
        .iter()
        .enumerate()
    {
        let at = format!("reviews.nodes[{i}]");
        for (path, value) in [("state", &review["state"]), ("body", &review["body"])] {
            if !value.is_string() {
                return Some(format!(
                    "fixture {name}: {at}.{path} is not a string. {hint}"
                ));
            }
        }
        if !review["comments"]["totalCount"].is_number() {
            return Some(format!(
                "fixture {name}: {at}.comments.totalCount is not a number, so a truncated \
                 connection cannot be told from a complete one. {hint}"
            ));
        }
        let Some(comments) = review["comments"]["nodes"].as_array() else {
            return Some(format!(
                "fixture {name}: {at}.comments.nodes is not an array. {hint}"
            ));
        };
        for (j, comment) in comments.iter().enumerate() {
            if comment.get("replyTo").is_none() {
                return Some(format!(
                    "fixture {name}: {at}.comments.nodes[{j}] has no `replyTo` key, and it \
                     is the field that separates a finding this review placed from a reply \
                     to someone else's. {hint}"
                ));
            }
        }
    }
    for (i, thread) in pr["reviewThreads"]["nodes"]
        .as_array()
        .expect("checked above")
        .iter()
        .enumerate()
    {
        if !thread["isResolved"].is_boolean() {
            return Some(format!(
                "fixture {name}: reviewThreads.nodes[{i}].isResolved is not a boolean, \
                 and it is the only field that means 'resolved'. {hint}"
            ));
        }
        // The other two fields the query selects on a thread. `id` is what the gate pages an
        // oversized thread's comments by, and what orders the two reads it compares;
        // `isOutdated` is the flag the unresolved rule ignores on purpose, and a fixture
        // without it cannot show that an outdated finding still counts.
        if !thread["id"].is_string() {
            return Some(format!(
                "fixture {name}: reviewThreads.nodes[{i}].id is not a string. {hint}"
            ));
        }
        if !thread["isOutdated"].is_boolean() {
            return Some(format!(
                "fixture {name}: reviewThreads.nodes[{i}].isOutdated is not a boolean. {hint}"
            ));
        }
        let Some(comments) = thread["comments"]["nodes"].as_array() else {
            return Some(format!(
                "fixture {name}: reviewThreads.nodes[{i}].comments.nodes is not an array. \
                 {hint}"
            ));
        };
        for (j, comment) in comments.iter().enumerate() {
            let at = format!("reviewThreads.nodes[{i}].comments.nodes[{j}]");
            for (path, value) in [
                ("author.login", &comment["author"]["login"]),
                ("body", &comment["body"]),
                ("path", &comment["path"]),
            ] {
                if !value.is_string() {
                    return Some(format!(
                        "fixture {name}: {at}.{path} is not a string. {hint}"
                    ));
                }
            }
            // Both are selected and either may be null; the gate falls back from one to
            // the other, so a fixture that omits either is answering a question the live
            // query does not.
            for key in ["line", "originalLine"] {
                if comment.get(key).is_none() {
                    return Some(format!("fixture {name}: {at} has no `{key}` key. {hint}"));
                }
            }
        }
    }
    None
}

/// A payload whose only `comments` key is a thread's must not pass the PR-level check.
#[test]
fn the_fixture_shape_check_reads_the_payload_not_the_text() {
    // This payload carries every PR-level field but `comments`, and the only `"comments"`
    // in its text is the thread's own connection. A substring search finds that one and
    // reports the fixture complete.
    let no_pr_comments = r#"{"data":{"repository":{"pullRequest":{
        "author":{"login":"me"},
        "headRefOid":"deadbeef",
        "commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z",
          "checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},
        "reviews":{"nodes":[]},
        "reviewThreads":{"nodes":[{"id":"PRRT_inline_1","isResolved":false,"isOutdated":false,
          "comments":{"nodes":[
          {"author":{"login":"reviewer"},"path":"a.rs","line":1,"originalLine":1,
           "body":"P1: this drops the last row"}]}}]}
      }}}}"#;
    assert!(
        fixture_shape_problem("no-pr-comments", no_pr_comments).is_some(),
        "a payload with no PR-level comments connection must be rejected; finding the \
         word inside a thread's own comments connection is not finding the field."
    );

    // The same payload with the PR-level connections really present is accepted, so the
    // rejection above is about the missing fields and not about the shape check refusing
    // everything.
    let complete = r#"{"data":{"repository":{"pullRequest":{
        "author":{"login":"me"},
        "headRefOid":"deadbeef",
        "commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z",
          "checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},
        "reviews":{"nodes":[]},
        "comments":{"nodes":[]},
        "reviewThreads":{"nodes":[{"id":"PRRT_inline_2","isResolved":false,"isOutdated":false,
          "comments":{"nodes":[
          {"author":{"login":"reviewer"},"path":"a.rs","line":1,"originalLine":1,
           "body":"P1: this drops the last row"}]}}]}
      }}}}"#;
    assert_eq!(
        fixture_shape_problem("complete", complete),
        None,
        "a payload carrying every field the query selects must be accepted"
    );
}

/// A thread comes back from the query with an `id` and an `isOutdated` flag, so a fixture
/// without them is a shape GitHub cannot return.
///
/// The validator checked `isResolved` alone. `id` is what the gate keys an oversized
/// thread's comment paging on, and what orders the two reads it compares; `isOutdated` is
/// the flag the unresolved rule deliberately ignores, and a fixture that omits it cannot
/// show that it does. Five fixtures were missing the id, and so was the payload the test
/// above accepts as complete: a check that certifies a shape the live query never produces.
#[test]
fn a_fixture_thread_without_an_id_or_an_outdated_flag_is_rejected() {
    let payload = |thread_fields: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{
        "author":{{"login":"me"}},
        "headRefOid":"deadbeef",
        "commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z",
          "checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},
        "reviews":{{"nodes":[]}},
        "comments":{{"nodes":[]}},
        "reviewThreads":{{"nodes":[{{{thread_fields},"comments":{{"nodes":[
          {{"author":{{"login":"reviewer"}},"path":"a.rs","line":1,"originalLine":1,
           "body":"P1: this drops the last row"}}]}}}}]}}
      }}}}}}}}"#
        )
    };

    assert!(
        fixture_shape_problem(
            "no-id",
            &payload(r#""isResolved":false,"isOutdated":false"#)
        )
        .is_some(),
        "a thread with no `id` must be rejected: the query selects it, and the gate pages \
         an oversized thread's comments by it."
    );
    assert!(
        fixture_shape_problem(
            "id-not-a-string",
            &payload(r#""id":7,"isResolved":false,"isOutdated":false"#)
        )
        .is_some(),
        "an `id` that is not a string is not the id the query returns."
    );
    assert!(
        fixture_shape_problem(
            "no-outdated",
            &payload(r#""id":"PRRT_x","isResolved":false"#)
        )
        .is_some(),
        "a thread with no `isOutdated` must be rejected: the query selects it, and a \
         fixture that omits it cannot show that an outdated finding still counts."
    );
    assert!(
        fixture_shape_problem(
            "outdated-not-a-bool",
            &payload(r#""id":"PRRT_x","isResolved":false,"isOutdated":"true""#)
        )
        .is_some(),
        "the string \"true\" is not the boolean the query returns."
    );
    assert_eq!(
        fixture_shape_problem(
            "complete",
            &payload(r#""id":"PRRT_x","isResolved":false,"isOutdated":false"#)
        ),
        None,
        "a thread carrying every field the query selects must be accepted"
    );
}

#[test]
fn every_fixture_matches_the_shape_the_query_returns() {
    let dir = repo_root().join("tests/fixtures");
    let mut checked = 0;

    for entry in std::fs::read_dir(&dir).expect("fixtures dir") {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("review-threads-") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read fixture");
        assert_eq!(fixture_shape_problem(&name, &text), None);
        checked += 1;
    }
    assert!(
        checked >= 4,
        "expected several review-thread fixtures, found {checked}"
    );
}

/// A defect report cannot prove itself.
///
/// The marker must appear in a REPLY. If the check searched every comment including the
/// opening one, a bot report that merely QUOTES the policy — "resolutions require a
/// RED-VERIFIED: <test> reply" — would satisfy its own requirement and close a real bug
/// on nothing. The fixture is exactly that shape: one comment, containing the marker.
#[test]
fn a_defect_report_cannot_serve_as_its_own_red_verification() {
    let (out, code) = run_threads("review-threads-selfproof.json");
    assert_ne!(
        code, 0,
        "a lone defect comment containing the marker must NOT count as proof — the \
         evidence has to come from a reply.\n{out}"
    );
    assert!(out.contains("carry no disposition reply"), "{out}");
}

/// The run's OWN summary is authoritative — counting per-test lines is not enough.
///
/// A truncated or filtered log can carry the summary while every `FAIL [` line is gone.
/// This scanner then counted zero failures and said CLEAN, exit 0, on a run the summary
/// itself called failed:
///   "Summary [10.0s] 1 tests run: 0 passed, 1 failed"  ->  verdict: CLEAN
/// which is precisely the defect it exists to catch.
#[test]
fn a_summary_reporting_failures_is_never_clean() {
    let dir = std::env::temp_dir().join(format!("fcvm-sumfail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("failing-summary.log");
    std::fs::write(
        &log,
        "     Summary [  10.0s] 1 tests run: 0 passed, 1 failed, 0 skipped\n",
    )
    .unwrap();

    let (out, code) = run_scan(&log);
    assert_eq!(
        code, 1,
        "a summary reporting failures must exit 1, not 0.\n{out}"
    );
    assert!(out.contains("verdict: FAILED"), "{out}");
    assert!(
        !out.contains("CLEAN"),
        "the scanner must not call this run clean.\n{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tests that vanish between "run" and "passed" are not a pass either.
#[test]
fn a_summary_with_unaccounted_tests_is_not_clean() {
    let dir = std::env::temp_dir().join(format!("fcvm-sumgap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("unaccounted.log");
    // 5 run, 3 passed, 0 failed: two tests are simply missing.
    std::fs::write(
        &log,
        "     Summary [ 1.0s] 5 tests run: 3 passed, 0 skipped\n",
    )
    .unwrap();

    let (out, code) = run_scan(&log);
    assert_ne!(
        code, 0,
        "3-of-5 passed with 0 failed must not be clean.\n{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The retry pattern must anchor on the verdict form, not bare prose.
#[test]
fn retry_matching_does_not_fire_on_prose() {
    let dir = std::env::temp_dir().join(format!("fcvm-prose-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("prose.log");
    // A test that PRINTS about retries must not be counted as one.
    std::fs::write(
        &log,
        "    note: the harness will TRY 1 FAIL semantics on the next pass\n\
             Summary [ 1.0s] 1 tests run: 1 passed, 0 skipped\n",
    )
    .unwrap();

    let (out, code) = run_scan(&log);
    assert_eq!(
        field(&out, "try_fail"),
        0,
        "prose mentioning a retry is not a retry; only `TRY n FAIL [` counts.\n{out}"
    );
    assert_eq!(code, 0, "a genuinely clean run must stay clean.\n{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Malformed thread data must BLOCK, exactly like a missing dependency.
///
/// `jq` yields `null` for a missing path and an empty string on a parse error, and
/// `[ "" -gt 0 ]` is a shell error rather than a block — so bad input previously slid
/// through to CLEAR.
#[test]
fn malformed_thread_data_blocks_instead_of_clearing() {
    let dir = std::env::temp_dir().join(format!("fcvm-malformed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("malformed.json");
    // A thread with no isResolved: the one field that means "resolved".
    std::fs::write(
        &f,
        r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"isOutdated":true}]}}}}}"#,
    )
    .unwrap();

    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(&f)
        .output()
        .expect("script must run");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(
        out.status.code().unwrap_or(-1),
        0,
        "unparseable thread data must not produce a passing verdict.\n{combined}"
    );
    assert!(combined.contains("BLOCKED"), "{combined}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The answer this gate asks for must not become a new question.
///
/// A PR-level review body from the PR author was claimable like anyone else's, so the review
/// the gate tells you to post ("Post a review on the PR OPENING with one of RED-VERIFIED: /
/// NOT-A-DEFECT: / DISAGREE:") became a fresh unanswered claim whenever it opened with
/// anything else, and the count grew by one every round: #874 carried 4 such bodies and #872
/// 5, all the author's own acks, burying the bot findings that really had no answer. A review
/// from the author is an answer to this PR, not a finding against it, and the head-coverage
/// rule already discounts the author for the same reason. Everyone else stays claimable, and
/// the three-token vocabulary is unchanged: REVIEW-ACK answers nothing, it just stops being a
/// claim itself.
///
/// The shell harness (scripts/test-check-review-threads.sh, "finding 41") carries the full
/// matrix, including the author's top-level COMMENT staying claimable; this one runs in CI.
#[test]
fn an_authors_review_body_is_an_answer_not_a_new_claim() {
    require_jq();
    let payload = |ack_author: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{
        "author":{{"login":"me"}},
        "headRefOid":"deadbeef",
        "commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z",
          "checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},
        "reviewThreads":{{"nodes":[]}},
        "comments":{{"nodes":[]}},
        "reviews":{{"nodes":[
          {{"author":{{"login":"reviewer"}},"state":"APPROVED","submittedAt":"2026-01-02T01:00:00Z",
           "body":"","commit":{{"oid":"deadbeef"}}}},
          {{"author":{{"login":"{ack_author}"}},"state":"COMMENTED",
           "submittedAt":"2026-01-03T00:00:00Z",
           "body":"REVIEW-ACK: round 3, three findings closed in abc1234"}}]}}
      }}}}}}}}"#
        )
    };

    let dir = std::env::temp_dir().join(format!("fcvm-gate-ack-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    let (out, code) = run("author-ack.json", payload("me"));
    assert_eq!(
        code, 0,
        "the PR author's own review body is an answer, not a claim. Counting it as one \
         makes every acknowledgement create the obligation it was posted to discharge.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    let (out, code) = run("stranger-ack.json", payload("reviewer"));
    assert_eq!(
        code, 1,
        "the same body from anyone else is a PR-level statement that still needs one of \
         RED-VERIFIED / NOT-A-DEFECT / DISAGREE.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A timestamp comparison must be between INSTANTS, not between strings.
///
/// The gate's timestamps do not all arrive in one shape. Check-suite and comment
/// timestamps come back whole-second ("2026-01-02T00:30:00Z"); the datetime Codex writes
/// into a review-summary row carries a fraction ("2026-01-02T00:30:00.123456Z"). Compared
/// as strings, "." sorts before "Z", so a result recorded in the same second as the head's
/// check suite reads as EARLIER than the head arrived, and the head is reported unreviewed
/// for as long as that result is its only coverage. String order also ranks anything that
/// is not a timestamp: "a while ago" sorts after every digit, so an unparsable date used to
/// postdate everything and grant coverage. A date the gate cannot parse orders against
/// nothing and must block.
///
/// The shell harness (scripts/test-check-review-threads.sh, "finding 32") carries the full
/// matrix; these two run in CI.
#[test]
fn review_gate_orders_timestamps_as_instants_not_as_strings() {
    require_jq();
    // Codex's no-findings comment as posted: the phrase, the reviewed commit, and the
    // folded About Codex block.
    const VERDICT: &str = r#""Codex Review: Didn't find any major issues. Bravo.\n\n**Reviewed commit:** `deadbeef`\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\nCodex can also answer questions or update the PR. Try commenting \"@codex address that feedback\".\n</details>""#;
    let payload = |suite: &str, posted: &str| {
        let comments = format!(
            r#"[{{"author":{{"login":"chatgpt-codex-connector","__typename":"Bot"}},"createdAt":"{posted}","updatedAt":"{posted}","body":{VERDICT}}}]"#
        );
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"{suite}"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":[]}},"comments":{{"nodes":{comments}}},"recheck":{{"comments":{{"nodes":{comments}}}}}}}}}}}}}"#
        )
    };

    let dir = std::env::temp_dir().join(format!("fcvm-gate-ts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    // The verdict lands 100ms after the head's check suite, so it covers the head.
    let (out, code) = run(
        "same-second.json",
        payload("2026-01-02T00:30:00Z", "2026-01-02T00:30:00.100Z"),
    );
    assert_eq!(
        code, 0,
        "a result recorded 100ms after the head arrived covers it; comparing the two as \
         strings puts the fractional one first and leaves the head uncovered forever.\n{out}"
    );
    assert!(out.contains("HEAD COVERED"), "{out}");

    // An arrival the gate cannot parse dates nothing, so nothing can be shown to postdate
    // it. As a string it ranked below the verdict and granted coverage.
    let (out, code) = run(
        "unparsable-arrival.json",
        payload("2026-01-02T00:30", "2026-01-02T01:00:00Z"),
    );
    assert_eq!(
        code, 2,
        "an unparsable check-suite timestamp must block, not certify the head.\n{out}"
    );
    assert!(out.contains("BLOCKED"), "{out}");
    assert!(
        !out.contains("HEAD COVERED"),
        "coverage was granted from a timestamp the gate could not read.\n{out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Codex's review summary in its 2026-11 shape covers the head it names.
///
/// Since 2026-11 Codex posts its summary table inside a `<details>` block whose `<summary>`
/// reads "Codex Review Summary: ✅ Completed", after a `codex-review-state` HTML comment, in
/// place of the "## Codex Review Summary" heading. The gate matched only the heading, so on
/// #1584 and #1586, whose only Codex result was this comment, it reported the comment
/// UNANSWERED and the head UNREVIEWED. The body below is #1584's comment as posted, with the
/// commit renamed and the row dated after the fixture's head. The shell harness carries the
/// in-progress, older-commit and appended-finding cases.
#[test]
fn review_gate_reads_the_codex_summary_in_a_details_block() {
    require_jq();
    const SUMMARY: &str = r#""<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {\"code_review\":{\"commit_sha\":\"deadbeef\",\"has_any_findings\":false,\"has_unresolved_findings\":false,\"status\":\"completed\"},\"security_review\":{\"commit_sha\":null,\"has_any_findings\":null,\"has_unresolved_findings\":null,\"status\":null}} -->\n\n<details>\n<summary><strong>Codex Review Summary</strong>: ✅ Completed</summary>\n\nThis comment shows the latest Codex review activity on this pull request.\n\n| Review | Status | Commit | Review trigger |\n| --- | --- | --- | --- |\n| 📝 **Code Review** | ✅ **Completed** <relative-time datetime=\"2026-01-02T01:00:00.232589Z\">2026-01-02T01:00:00.232589Z</relative-time> | `deadbee` | Draft marked ready |\n\n\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\" or \"@codex security review\".\n\nCodex reacts with 👀 while any review is running, comments if it has suggestions, and reacts with 👍 once all reviews finish with no findings.\n\n</details>\n\n</details>""#;
    let comments = format!(
        r#"[{{"author":{{"login":"chatgpt-codex-connector","__typename":"Bot"}},"createdAt":"2026-01-02T00:20:00Z","updatedAt":"2026-01-02T01:00:05Z","body":{SUMMARY}}}]"#
    );
    let payload = format!(
        r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"prcommits":{{"totalCount":1,"nodes":[{{"commit":{{"oid":"deadbeef"}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":[]}},"comments":{{"nodes":{comments}}},"recheck":{{"comments":{{"nodes":{comments}}}}}}}}}}}}}"#
    );
    let dir = std::env::temp_dir().join(format!("fcvm-gate-summary-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("details-summary.json");
    std::fs::write(&f, payload).unwrap();
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(&f)
        .output()
        .expect("check-review-threads.sh must be runnable");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a Completed summary row at the head, in the details-block shape, covers it.\n{combined}"
    );
    assert!(combined.contains("HEAD COVERED"), "{combined}");
}

/// Codex's "Breezy!" sign-off is a no-findings verdict.
///
/// The gate matches Codex's no-findings comment against the sign-offs Codex has posted on
/// this repo (codex_line_re), and an unlisted one is a claim until someone answers it. On
/// 2026-09-26 Codex signed off #1013's head with "Didn't find any major issues. Breezy!",
/// the gate reported the comment UNANSWERED and the head UNREVIEWED, and the author had to
/// post a NOT-A-DEFECT review answering text that claimed nothing. The body below is that
/// comment as posted, with the commit renamed; only the sign-off differs from the verdicts
/// the gate already accepted.
#[test]
fn review_gate_accepts_the_codex_breezy_signoff() {
    require_jq();
    const VERDICT: &str = r#""Codex Review: Didn't find any major issues. Breezy!\n\n**Reviewed commit:** `deadbeef`\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\n\n\n\nCodex can also answer questions or update the PR. Try commenting \"@codex address that feedback\".\n            \n</details>""#;
    let comments = format!(
        r#"[{{"author":{{"login":"chatgpt-codex-connector","__typename":"Bot"}},"createdAt":"2026-01-02T01:00:00Z","updatedAt":"2026-01-02T01:00:00Z","body":{VERDICT}}}]"#
    );
    let payload = format!(
        r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":[]}},"comments":{{"nodes":{comments}}},"recheck":{{"comments":{{"nodes":{comments}}}}}}}}}}}}}"#
    );
    let dir = std::env::temp_dir().join(format!("fcvm-gate-breezy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("breezy.json");
    std::fs::write(&f, payload).unwrap();
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(&f)
        .output()
        .expect("check-review-threads.sh must be runnable");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "Codex's 'Breezy!' no-findings comment is a verdict, not a claim.\n{combined}"
    );
    assert!(combined.contains("HEAD COVERED"), "{combined}");
    assert!(!combined.contains("UNANSWERED"), "{combined}");
}

/// Runs the gate on one bot comment by `login` with `body` (a JSON string literal), posted
/// after the head `deadbeef` arrived on a PR with no review object, and returns (exit code,
/// combined output).
fn run_gate_on_bot_comment(name: &str, login: &str, body: &str) -> (Option<i32>, String) {
    run_gate_on_comment(name, login, "Bot", body, "deadbeef")
}

/// The same payload for one top-level comment, with the account type and the head sha chosen
/// by the caller. `body` is a JSON string literal.
fn run_gate_on_comment(
    name: &str,
    login: &str,
    typename: &str,
    body: &str,
    head: &str,
) -> (Option<i32>, String) {
    let comments = format!(
        r#"[{{"author":{{"login":"{login}","__typename":"{typename}"}},"createdAt":"2026-01-02T01:00:00Z","updatedAt":"2026-01-02T01:00:00Z","body":{body}}}]"#
    );
    let payload = format!(
        r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"{head}","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":[]}},"comments":{{"nodes":{comments}}},"recheck":{{"comments":{{"nodes":{comments}}}}}}}}}}}}}"#
    );
    let dir = std::env::temp_dir().join(format!("fcvm-gate-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("payload.json");
    std::fs::write(&f, payload).unwrap();
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/check-review-threads.sh"))
        .arg("--from-file")
        .arg(&f)
        .output()
        .expect("check-review-threads.sh must be runnable");
    let _ = std::fs::remove_dir_all(&dir);
    (
        out.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// Codex's receipt-marked no-findings comment, as posted on #1190, with `signoff` after the
/// phrase (JSON-escaped). Every receipt-marked Codex comment on this repo is this body,
/// byte for byte apart from the sign-off and the commit.
fn codex_receipt_body(signoff: &str) -> String {
    format!(
        r#""<!-- codex-review-receipt:v1 -->\n\nCodex Review: Didn't find any major issues.{signoff}\n\n**Reviewed commit:** `deadbeef`\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\n\n\n\nCodex can also answer questions or update the PR. Try commenting \"@codex address that feedback\".\n            \n</details>""#
    )
}

/// Codex's receipt-marked no-findings comment is a verdict with every sign-off it posts.
///
/// Since 2026-10-15 Codex opens its no-findings comment with
/// "<!-- codex-review-receipt:v1 -->". On 2026-10-23 #1190's head was signed off with
/// "Didn't find any major issues. Delightful!", and the gate reported the comment
/// UNANSWERED and the head UNREVIEWED. The marker is a hidden HTML comment the gate already
/// drops; the sign-off was missing from codex_line_re, as were six others Codex had posted
/// on this repo since 2026-08-30. Each is checked here in the receipt-marked shape.
#[test]
fn review_gate_accepts_the_codex_receipt_verdict_and_its_signoffs() {
    require_jq();
    for signoff in [
        " Delightful!",
        " What shall we delve into next?",
        " More of your lovely PRs please.",
        " Can't wait for the next one!",
        " Chef's kiss.",
        " Already looking forward to the next diff.",
        " Another round soon, please!",
    ] {
        let (code, out) = run_gate_on_bot_comment(
            "receipt",
            "chatgpt-codex-connector",
            &codex_receipt_body(signoff),
        );
        assert_eq!(
            code,
            Some(0),
            "Codex's receipt-marked comment signed off with {signoff:?} is a verdict, not a claim.\n{out}"
        );
        assert!(out.contains("HEAD COVERED"), "{signoff:?}\n{out}");
        assert!(!out.contains("UNANSWERED"), "{signoff:?}\n{out}");
    }
}

/// The verdict words with a finding after them are a finding, not a verdict.
///
/// The sign-off list is enumerated so that the phrase cannot carry text after it. Green on
/// the gate before and after the receipt fix; it goes red against a sign-off pattern with an
/// open tail, which is the loosening this guards against.
#[test]
fn review_gate_treats_a_codex_receipt_verdict_with_a_finding_as_a_claim() {
    require_jq();
    for (case, signoff) in [
        (
            "the sign-off line",
            r#" Delightful! P1: the lease is dropped before the rename"#,
        ),
        (
            "a line below",
            r#" Delightful!\n\nP1: the lease is dropped before the rename, which races the pruner."#,
        ),
    ] {
        let (code, out) = run_gate_on_bot_comment(
            "receipt-claim",
            "chatgpt-codex-connector",
            &codex_receipt_body(signoff),
        );
        assert_eq!(
            code,
            Some(1),
            "a finding on {case} after Codex's verdict words is a claim.\n{out}"
        );
        assert!(out.contains("carry no disposition"), "{case}\n{out}");
        assert!(out.contains("UNREVIEWED HEAD"), "{case}\n{out}");
        assert!(!out.contains("HEAD COVERED"), "{case}\n{out}");
    }
}

/// CodeRabbit's "Review limit reached" summary notice as posted on #1199, with its org, run
/// and checkbox ids replaced. JSON string literal.
const CR_1199_NOTICE: &str = r#""<!-- coderabbit-ai-generated:v1 -->\n\n<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> You've used all free OSS reviews for now. Wait for the free limit to reset to keep reviewing this public repository.\n> \n> **Next included review available in 46 minutes.**\n> \n> [Check out review usage here](https://app.coderabbit.ai/dashboard/review-capacity?orgId=00000000-0000-4000-8000-000000000001).\n> \n> <details>\n> <summary><strong>View limit details</strong></summary>\n> <dl>\n> <dd>\n> \n> **Limit details:** You’ve used the included review currently available.\n> \n> [Learn how review limits work](https://docs.coderabbit.ai/management/rate-limits).\n> \n> **Review configuration:**\n> \n> <details>\n> <summary><strong>⚙️ Run configuration</strong></summary>\n> <dl>\n> <dd>\n> \n> - **Source mode**: Auto\n> - **Repository**: Unavailable\n> - **Branch**: Unavailable\n> - **File**: No configuration file from this repository applied\n> - **Commit**: Unavailable\n> - **Layers**: defaults\n> - **Review profile**: CHILL\n> - **Plan**: Advanced\n> - **Run ID**: `00000000-0000-4000-8000-000000000002`\n> \n> </dd>\n> </dl>\n> </details>\n> \n> <details>\n> <summary><strong>📥 Commits</strong></summary>\n> <dl>\n> <dd>\n> \n> Reviewing files that changed from the base of the PR and between 1aa0e96276e5500e60fc93f56d3c74298b4a2ba3 and 5f8a63e13cd9fdc777d23165ecd5f149fb93f848.\n> \n> </dd>\n> </dl>\n> </details>\n> \n> <details>\n> <summary><strong>⛔ Files ignored due to path filters: 1</strong></summary>\n> <dl>\n> <dd>\n> \n> * `Cargo.lock` is excluded by `!**/*.lock`\n> \n> </dd>\n> </dl>\n> </details>\n> \n> <details>\n> <summary><strong>📒 Files selected for processing: 11</strong></summary>\n> <dl>\n> <dd>\n> \n> * `Cargo.toml`\n> * `exec-proto/Cargo.toml`\n> * `failpoint/Cargo.toml`\n> * `fc-agent/Cargo.toml`\n> * `fc-agent/src/agent.rs`\n> * `fc-agent/src/vsock.rs`\n> * `fc-mock/Cargo.toml`\n> * `fuse-pipe/Cargo.toml`\n> * `src/uffd/server.rs`\n> * `src/utils.rs`\n> * `tests/test_snapshot_clone.rs`\n> \n> </dd>\n> </dl>\n> </details>\n> \n> </dd>\n> </dl>\n> </details>\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n\n<!-- autopilot:start -->\n- [ ] <!-- {\"checkboxId\":\"00000000-0000-4000-8000-000000000003\"} --> <strong title=\"Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts\">Autofix</strong> · Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts\n<!-- autopilot:end -->\n<!-- tips_start -->\n\n\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=1199)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<details>\n<summary><strong>❤️ Share</strong></summary>\n<dl>\n<dd>\n\n- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A&url=https%3A//coderabbit.ai)\n- [Mastodon](https://mastodon.social/share?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A%20https%3A%2F%2Fcoderabbit.ai)\n- [Reddit](https://www.reddit.com/submit?title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&text=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code.%20Check%20it%20out%3A%20https%3A//coderabbit.ai)\n- [LinkedIn](https://www.linkedin.com/sharing/share-offsite/?url=https%3A%2F%2Fcoderabbit.ai&mini=true&title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&summary=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code)\n\n</dd>\n</dl>\n</details>\n\n\n<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>\n\n<!-- tips_end -->\n""#;

/// Appends `extra` (JSON-escaped) to the end of the #1199 notice.
fn cr_1199_with(extra: &str) -> String {
    format!("{}{extra}\"", &CR_1199_NOTICE[..CR_1199_NOTICE.len() - 1])
}

/// CodeRabbit's review-limit notice in its 2026-10 layout needs no disposition and covers
/// no head.
///
/// From 2026-10-01 the notice wraps its folded parts in <dl><dd>, bolds their summaries,
/// lists the run configuration as "- **Key**: value", links the limits docs at a new path,
/// and carries an Autofix checkbox block between the notice and the tips. None of those
/// lines was a listed shape, so on 2026-10-23 #1199's notice read as an unanswered finding.
#[test]
fn review_gate_treats_the_coderabbit_1199_limit_notice_as_a_notice() {
    require_jq();
    let (code, out) = run_gate_on_bot_comment("cr1199", "coderabbitai", CR_1199_NOTICE);
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "the #1199 review-limit notice is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice covers no head, whatever range it quotes.\n{out}"
    );
}

/// The #1199 notice with anything added is a claim: text after it, a walkthrough, a line in
/// its Autofix block, or a finding shaped like a run-configuration item.
///
/// Green on the gate before and after the notice fix. The third case goes red if the
/// Autofix block is stripped without checking its lines, the fourth if run-configuration
/// items accept any value.
#[test]
fn review_gate_treats_the_coderabbit_1199_notice_with_additions_as_a_claim() {
    require_jq();
    let appended = cr_1199_with(r"\n\nP1: this drops the last row");
    let walkthrough = cr_1199_with(
        r"\n<!-- walkthrough_start -->\n\n## Walkthrough\n\nThe pruner now drops the last row before the rename.\n\n<!-- walkthrough_end -->",
    );
    let in_autofix = CR_1199_NOTICE.replace(
        "<!-- autopilot:end -->",
        r"P1: this drops the last row\n<!-- autopilot:end -->",
    );
    let as_config = CR_1199_NOTICE.replace(
        r"> - **Commit**: Unavailable",
        r"> - **Commit**: P1 this drops the last row",
    );
    for (case, body) in [
        ("a finding appended", &appended),
        ("a walkthrough appended", &walkthrough),
        ("a finding inside the Autofix block", &in_autofix),
        ("a finding as a run-configuration item", &as_config),
    ] {
        assert_ne!(
            body.as_str(),
            CR_1199_NOTICE,
            "{case}: the fixture edit did not apply"
        );
        let (code, out) = run_gate_on_bot_comment("cr1199-claim", "coderabbitai", body);
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the #1199 notice with {case} is a claim.\n{out}"
        );
    }
}

/// CodeRabbit's "Review limit reached" summary notice as posted on #1285 (2026-10-25), with
/// its org, run and checkbox ids replaced. JSON string literal.
const CR_1285_NOTICE: &str = r#""<!-- coderabbit-ai-generated:v1 -->\n\n<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> You've used all free OSS reviews for now. Wait for the free limit to reset to keep reviewing this public repository.\n> \n> **Next included review available in 54 minutes.**\n> \n> [Check out review usage here](https://app.coderabbit.ai/dashboard/review-capacity?orgId=00000000-0000-4000-8000-000000000001).\n> \n> <details>\n> <summary><strong>View limit details</strong></summary>\n> <dl>\n> <dd>\n> \n> **Limit details:** You’ve used the included review currently available.\n> \n> [Learn how review limits work](https://docs.coderabbit.ai/management/rate-limits).\n> \n> **Review configuration:**\n> \n> <details>\n> <summary><strong><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog-dark.svg\"><img src=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog.svg\" width=\"16\" height=\"16\" align=\"absmiddle\" alt=\"\"></picture> Run configuration</strong></summary>\n> <dl>\n> <dd>\n> \n> - **Source mode**: Auto\n> - **Repository**: Unavailable\n> - **Branch**: Unavailable\n> - **File**: No configuration file from this repository applied\n> - **Commit**: Unavailable\n> - **Layers**: defaults\n> - **Review profile**: CHILL\n> - **Plan**: Advanced\n> - **Run ID**: `00000000-0000-4000-8000-000000000002`\n> \n> </dd>\n> </dl>\n> </details>\n> \n> <details>\n> <summary><strong><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal-dark.svg\"><img src=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal.svg\" width=\"16\" height=\"16\" align=\"absmiddle\" alt=\"\"></picture> Commits</strong></summary>\n> <dl>\n> <dd>\n> \n> Reviewing files that changed from the base of the PR and between c89d4fa27958c7650314e7ba9f2c212656ecc142 and 2c2089a9ffe884eed3d19ef62272121c07ada5e6.\n> \n> </dd>\n> </dl>\n> </details>\n> \n> <details>\n> <summary><strong><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner-dark.svg\"><img src=\"https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner.svg\" width=\"16\" height=\"16\" align=\"absmiddle\" alt=\"\"></picture> Files selected for processing: 2</strong></summary>\n> <dl>\n> <dd>\n> \n> * `.claude/CLAUDE.md`\n> * `src/uffd/working_set.rs`\n> \n> </dd>\n> </dl>\n> </details>\n> \n> </dd>\n> </dl>\n> </details>\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n\n<!-- autopilot:start -->\n- [ ] <!-- {\"checkboxId\":\"00000000-0000-4000-8000-000000000003\"} --> <strong title=\"Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts\">Autofix</strong> · Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts\n<!-- autopilot:end -->\n<!-- tips_start -->\n\n\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=1285)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<details>\n<summary><strong>❤️ Share</strong></summary>\n<dl>\n<dd>\n\n- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A&url=https%3A//coderabbit.ai)\n- [Mastodon](https://mastodon.social/share?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A%20https%3A%2F%2Fcoderabbit.ai)\n- [Reddit](https://www.reddit.com/submit?title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&text=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code.%20Check%20it%20out%3A%20https%3A//coderabbit.ai)\n- [LinkedIn](https://www.linkedin.com/sharing/share-offsite/?url=https%3A%2F%2Fcoderabbit.ai&mini=true&title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&summary=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code)\n\n</dd>\n</dl>\n</details>\n\n\n<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>\n\n<!-- tips_end -->""#;

/// CodeRabbit's review-limit notice with icons in its folded summaries needs no disposition
/// and covers no head.
///
/// From 2026-10-23 the notice puts a <picture> of two SVG icons in front of each folded
/// summary (Run configuration, Commits, Files selected for processing, Files ignored due to
/// path filters). No such line was a listed shape, so every "Review limit reached" notice
/// posted on ejc3/fcvm from then on read as an unanswered finding.
#[test]
fn review_gate_treats_the_coderabbit_1285_icon_notice_as_a_notice() {
    require_jq();
    let (code, out) = run_gate_on_bot_comment("cr1285", "coderabbitai", CR_1285_NOTICE);
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "the #1285 review-limit notice is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice covers no head.\n{out}"
    );
}

/// The #1285 notice with anything added, or with a finding written where an icon summary's
/// name goes, is a claim.
///
/// Green on the gate before and after the icon shapes were listed; the second case goes red
/// if an icon summary accepts any name.
#[test]
fn review_gate_treats_the_coderabbit_1285_notice_with_additions_as_a_claim() {
    require_jq();
    let appended = format!(
        "{}\\n\\nP1: this drops the last row\"",
        &CR_1285_NOTICE[..CR_1285_NOTICE.len() - 1]
    );
    let as_icon_name = CR_1285_NOTICE.replace(
        "</picture> Commits</strong>",
        "</picture> P1: this drops the last row</strong>",
    );
    for (case, body) in [
        ("a finding appended", &appended),
        ("a finding as an icon summary's name", &as_icon_name),
    ] {
        assert_ne!(
            body.as_str(),
            CR_1285_NOTICE,
            "{case}: the fixture edit did not apply"
        );
        let (code, out) = run_gate_on_bot_comment("cr1285-claim", "coderabbitai", body);
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the #1285 notice with {case} is a claim.\n{out}"
        );
    }
}

/// Codex's receipt as posted on #1282 (2026-10-25): the marker, the phrase and its sign-off,
/// no reviewed-commit line, and the About Codex block. JSON string literal.
const CODEX_1282_RECEIPT: &str = r#""<!-- codex-review-receipt:v1 -->\n\nCodex Review: Didn't find any major issues. Can't wait for the next one!\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\n\n\n\nCodex can also answer questions or update the PR. Try commenting \"@codex address that feedback\".\n            \n</details>""#;

/// A Codex receipt that names no commit reports no findings and covers nothing.
///
/// On #1282 Codex posted its receipt without a reviewed-commit line, and its summary
/// comment's row read "—" where the commit goes. The gate counted the receipt as an
/// unanswered finding.
#[test]
fn review_gate_treats_a_codex_receipt_naming_no_commit_as_a_verdict_without_coverage() {
    require_jq();
    let (code, out) = run_gate_on_bot_comment(
        "receipt-nocommit",
        "chatgpt-codex-connector",
        CODEX_1282_RECEIPT,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "Codex's receipt naming no commit is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a receipt naming no commit covers no head.\n{out}"
    );
}

/// The #1282 receipt without its marker, or with a finding after the sign-off, is a claim.
///
/// The marker is what separates the receipt from the bare phrase, which stays claimable.
/// Green on the gate before and after; the first case goes red if the marker is not
/// required.
#[test]
fn review_gate_treats_a_codex_receipt_naming_no_commit_with_changes_as_a_claim() {
    require_jq();
    let unmarked = CODEX_1282_RECEIPT.replace(r"<!-- codex-review-receipt:v1 -->\n\n", "");
    let appended = CODEX_1282_RECEIPT.replace(
        "Can't wait for the next one!",
        r"Can't wait for the next one!\n\nP1: the lease is dropped before the rename",
    );
    for (case, body) in [
        ("without its marker", &unmarked),
        ("with a finding appended", &appended),
    ] {
        assert_ne!(
            body.as_str(),
            CODEX_1282_RECEIPT,
            "{case}: the fixture edit did not apply"
        );
        let (code, out) =
            run_gate_on_bot_comment("receipt-nocommit-claim", "chatgpt-codex-connector", body);
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the #1282 receipt {case} is a claim.\n{out}"
        );
    }
}

/// A bot saying that its review did NOT run is not a finding, and covers no head.
///
/// Codex out of quota posts "You have reached your Codex usage limits for code reviews" as
/// a top-level comment, and CodeRabbit answers a trigger it cannot serve with "Review rate
/// limited." folded under "Action not completed". Both bots are listed in VERDICT_BOTS, so
/// neither comment fell under the notification-bot exemption, and each was a PR-level claim
/// needing a disposition dated after it. On 2026-09-02 #898 carried three Codex quota
/// notices and the gate reported all three UNANSWERED (aws #46 one more); the author
/// cleared them with a NOT-A-DEFECT review answering text that claimed nothing. A gate that
/// blocks on ordinary bot traffic gets switched off, which is why the last-word rule was
/// withdrawn (AGENTS.md).
///
/// A notice is matched as a whole body, line for line, and belongs to the bot that posts
/// it: the same words with a finding appended stay claimable, and a notice still covers no
/// head. CodeRabbit's summary comment carries its notice as a blockquote, so the payload
/// between the notice markers is parsed against the line shapes CodeRabbit posts; a quoted
/// line that is not one of them (`> P1: this drops the last row`) makes the comment
/// claimable again. The shell harness (scripts/test-check-review-threads.sh, "finding 44")
/// carries the full matrix; these four run in CI.
#[test]
fn a_bot_notice_that_no_review_ran_is_neither_a_finding_nor_coverage() {
    require_jq();
    // Bodies as the bots posted them: the two-line Codex notice (#898 at 05:20Z, aws #46),
    // its one-line form (#898 at 05:16Z), and CodeRabbit's rate-limited reply (#847).
    const CODEX_LIMIT: &str = r#""You have reached your Codex usage limits for code reviews. You can see your limits in the [Codex usage dashboard](https://chatgpt.com/codex/cloud/settings/usage).\nTo continue using code reviews, add credits to your account and enable them for code reviews in your [settings](https://chatgpt.com/codex/cloud/settings/code-review).""#;
    const CODEX_LIMIT_SHORT: &str = r#""You have reached your Codex usage limits for code reviews. You can see your limits in the [Codex usage dashboard](https://chatgpt.com/codex/cloud/settings/usage).""#;
    const CR_LIMITED: &str = r#""<!-- This is an auto-generated reply by CodeRabbit -->\n<!-- CodeRabbit review command invocation: 03686aea-15d0-48ab-a4bd-bf524726db31 -->\n<details>\n<summary>⚠️ Action not completed</summary>\n\nReview rate limited.\n\n> Note: CodeRabbit is an incremental review system and does not re-review already reviewed commits. This command is applicable only when automatic reviews are paused.\n\n</details>""#;
    const COVERED: &str = r#"[{"author":{"login":"reviewer"},"state":"APPROVED","submittedAt":"2026-01-02T00:40:00Z","body":"","commit":{"oid":"deadbeef"}}]"#;
    let comment = |login: &str, kind: &str, at: &str, body: &str| {
        format!(
            r#"{{"author":{{"login":"{login}","__typename":"{kind}"}},"createdAt":"{at}","updatedAt":"{at}","body":{body}}}"#
        )
    };
    // The head, the check suite dating its arrival, the reviews on it, and the comments as
    // both reads of them (the gate re-reads the comments after paging and compares).
    let payload = |reviews: &str, comments: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":{reviews}}},"comments":{{"nodes":[{comments}]}},"recheck":{{"comments":{{"nodes":[{comments}]}}}}}}}}}}}}"#
        )
    };

    let dir = std::env::temp_dir().join(format!("fcvm-gate-notice-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    // The #898 shape: quota notices around a finding that was answered, on a covered head.
    // The last notice postdates the disposition, so under the old rule nothing answered it.
    let comments = [
        comment(
            "chatgpt-codex-connector",
            "Bot",
            "2026-01-02T01:00:00Z",
            CODEX_LIMIT,
        ),
        comment(
            "reviewer",
            "User",
            "2026-01-02T01:10:00Z",
            r#""P1: this drops the last row""#,
        ),
        comment("coderabbitai", "Bot", "2026-01-02T01:15:00Z", CR_LIMITED),
        comment(
            "me",
            "User",
            "2026-01-02T01:20:00Z",
            r#""RED-VERIFIED: tests/row.rs""#,
        ),
        comment(
            "chatgpt-codex-connector",
            "Bot",
            "2026-01-02T01:30:00Z",
            CODEX_LIMIT_SHORT,
        ),
    ]
    .join(",");
    let (out, code) = run("notices-answered.json", payload(COVERED, &comments));
    assert_eq!(
        code, 0,
        "a bot's notice that its review did not run claims nothing, so a PR whose one \
         finding is answered and whose head is covered is CLEAR. Demanding a disposition \
         for a quota notice is the gate blocking on ordinary bot traffic.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    // A notice covers no head: the same quota notice on a PR nobody reviewed leaves the
    // head unreviewed, and the gate must say so rather than read the notice as a result.
    let (out, code) = run(
        "notice-unreviewed.json",
        payload(
            "[]",
            &comment(
                "chatgpt-codex-connector",
                "Bot",
                "2026-01-02T01:00:00Z",
                CODEX_LIMIT,
            ),
        ),
    );
    assert_eq!(
        code, 1,
        "a quota notice is not a review of the head; a PR with no other review result \
         must block as an unreviewed head.\n{out}"
    );
    assert!(out.contains("UNREVIEWED HEAD"), "{out}");
    assert!(
        !out.contains("HEAD COVERED"),
        "a quota notice was read as a no-findings verdict.\n{out}"
    );

    // The match is the whole body: the notice with a finding appended is a finding.
    let with_finding = format!(
        "{}{}",
        CODEX_LIMIT.trim_end_matches('"'),
        r#"\n\nP1: this drops the last row""#
    );
    let (out, code) = run(
        "notice-plus-finding.json",
        payload(
            COVERED,
            &comment(
                "chatgpt-codex-connector",
                "Bot",
                "2026-01-02T01:00:00Z",
                &with_finding,
            ),
        ),
    );
    assert_eq!(
        code, 1,
        "the quota notice followed by a finding is a finding; only the exact notice body \
         is exempt.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");

    // CodeRabbit's summary comment before any review has run holds the notice as a
    // blockquote (#874). Accepting every line that merely starts with ">" exempted the
    // whole comment from dispositions, so a finding quoted among the notice's own lines
    // was never answered. The payload is parsed instead.
    const CR_SUMMARY_NOTICE: &str = r#""<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 53 minutes.**\n> \n> <details>\n> <summary>View limit details</summary>\n> \n> **Limit details:** You\u2019ve used the included review currently available.\n> \n> </details>\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->""#;
    let (out, code) = run(
        "summary-notice.json",
        payload(
            COVERED,
            &comment(
                "coderabbitai",
                "Bot",
                "2026-01-02T01:00:00Z",
                CR_SUMMARY_NOTICE,
            ),
        ),
    );
    assert_eq!(
        code, 0,
        "a summary comment holding nothing but a rate-limit notice says no review ran; \
         it claims nothing and needs no disposition.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    let smuggled = CR_SUMMARY_NOTICE.replace(
        r"> </details>\n\n<!-- end of",
        r"> </details>\n> \n> P1: this drops the last row\n\n<!-- end of",
    );
    assert_ne!(smuggled, CR_SUMMARY_NOTICE, "the fixture edit must apply");
    let (out, code) = run(
        "summary-notice-plus-finding.json",
        payload(
            COVERED,
            &comment("coderabbitai", "Bot", "2026-01-02T01:00:00Z", &smuggled),
        ),
    );
    assert_eq!(
        code, 1,
        "a finding quoted inside the notice is still a finding; exempting every line that \
         starts with a quote marker removes it from the disposition check and reports \
         CLEAR.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A region removed before classification is a region the classifier never read.
///
/// Finding 44 parsed the notice PAYLOAD against shapes, because accepting every line that
/// starts with ">" let `> P1: this drops the last row` ride inside a notice and need no
/// disposition. That closed one site. Three more regions were removed from the body before
/// any shape ran: the CodeRabbit tips block (stripped from the summary-notice residue), the
/// folded "About Codex in GitHub" block (stripped by both Codex paths), and HTML comments.
/// A finding placed in either of the first two vanished the same way, and the About-block
/// one was worse than an exemption: the comment stayed a Codex verdict, so it still bound
/// no-findings coverage to the head.
///
/// The invariant is that a body is exempt only when the classifier accounted for every byte
/// of it. Each removal now names a declared region whose content must match that region's
/// line shapes; a region holding anything else makes the whole body claimable. HTML
/// comments are declared unrendered, so nothing inside one is a claim anyone can read.
/// scripts/gate-discard-sites.sh enumerates every discarding call in VERDICT_JQ and blocks
/// on one that is neither the accounting primitive nor a listed normalization, so the next
/// stripping step fails a test unless it declares a region.
///
/// The shell harness (scripts/test-check-review-threads.sh, "finding 45") carries the full
/// matrix, including the review-summary table and the unlisted-tips-line case; these run in
/// CI.
#[test]
fn a_region_stripped_before_classification_is_validated_or_the_body_stays_claimable() {
    require_jq();
    // The tips block as CodeRabbit posts it, under a rate-limit notice (#874, #901).
    const CR_SUMMARY_NOTICE: &str = r#""<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 53 minutes.**\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n\n<!-- tips_start -->\n\n---\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=901)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>\n\n<!-- tips_end -->""#;
    // Codex's legacy no-findings verdict with its folded About block (#867 and earlier).
    const CODEX_VERDICT: &str = r#""Codex Review: Didn't find any major issues. Bravo.\n\n**Reviewed commit:** `deadbeef`\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\n</details>""#;
    const COVERED: &str = r#"[{"author":{"login":"reviewer"},"state":"APPROVED","submittedAt":"2026-01-02T00:40:00Z","body":"","commit":{"oid":"deadbeef"}}]"#;
    let comment = |login: &str, body: &str| {
        format!(
            r#"{{"author":{{"login":"{login}","__typename":"Bot"}},"createdAt":"2026-01-02T01:00:00Z","updatedAt":"2026-01-02T01:00:00Z","body":{body}}}"#
        )
    };
    let payload = |reviews: &str, comments: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":{reviews}}},"comments":{{"nodes":[{comments}]}},"recheck":{{"comments":{{"nodes":[{comments}]}}}}}}}}}}}}"#
        )
    };
    let dir = std::env::temp_dir().join(format!("fcvm-gate-region-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    // A finding inside the tips block. The residue check ran after the block was removed,
    // so the whole comment passed as a notice and the claim was never answered.
    let tips_finding = CR_SUMMARY_NOTICE.replace(
        r"\n<sub>Comment",
        r"\nP1: this drops the last row\n\n<sub>Comment",
    );
    assert_ne!(
        tips_finding, CR_SUMMARY_NOTICE,
        "the fixture edit must apply"
    );
    let (out, code) = run(
        "tips-finding.json",
        payload(COVERED, &comment("coderabbitai", &tips_finding)),
    );
    assert_eq!(
        code, 1,
        "a finding inside the tips block is a finding: the block is removed before the \
         notice shapes run, so nothing evaluated it.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");

    // A finding APPENDED to a line that is itself a listed shape. This is what the anchors
    // in each shape list are for: unanchored, the shape matches the head of the line and
    // the rest of it rides along, which is round 1 of this class with a different marker.
    let tips_trailing = CR_SUMMARY_NOTICE.replace(
        r"available commands.</sub>",
        r"available commands.</sub> P1: this drops the last row",
    );
    assert_ne!(
        tips_trailing, CR_SUMMARY_NOTICE,
        "the fixture edit must apply"
    );
    let (out, code) = run(
        "tips-trailing.json",
        payload(COVERED, &comment("coderabbitai", &tips_trailing)),
    );
    assert_eq!(
        code, 1,
        "a shape must match the WHOLE line: a finding appended to a listed tips line is \
         still a finding.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");

    // A finding inside the About Codex block. This one also bound coverage to the head.
    let about_finding = CODEX_VERDICT.replace(
        r"\nIf Codex has suggestions",
        r"\nP1: this drops the last row\n\nIf Codex has suggestions",
    );
    assert_ne!(about_finding, CODEX_VERDICT, "the fixture edit must apply");
    let (out, code) = run(
        "about-finding.json",
        payload("[]", &comment("chatgpt-codex-connector", &about_finding)),
    );
    assert_eq!(
        code, 1,
        "a finding inside the About Codex block is a finding, and a comment carrying one \
         is not a no-findings verdict of the head.\n{out}"
    );
    assert!(
        !out.contains("HEAD COVERED"),
        "coverage was granted by a comment whose About block was never read.\n{out}"
    );

    // The negative cases the exemption exists for: the same bodies with the regions as the
    // bots post them stay exempt, and the verdict still covers the head.
    let (out, code) = run(
        "tips-clean.json",
        payload(COVERED, &comment("coderabbitai", CR_SUMMARY_NOTICE)),
    );
    assert_eq!(
        code, 0,
        "a rate-limit notice with the tips block CodeRabbit actually posts says no review \
         ran; it claims nothing and needs no disposition.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");
    let (out, code) = run(
        "about-clean.json",
        payload("[]", &comment("chatgpt-codex-connector", CODEX_VERDICT)),
    );
    assert_eq!(
        code, 0,
        "Codex's no-findings verdict with the About block it actually posts still covers \
         the head.\n{out}"
    );
    assert!(out.contains("HEAD COVERED"), "{out}");

    // The structural pin: a stripping step added later must declare a region.
    let out = Command::new("bash")
        .arg(repo_root().join("scripts/gate-discard-sites.sh"))
        .output()
        .expect("gate-discard-sites.sh must be runnable");
    assert!(
        out.status.success(),
        "every call in VERDICT_JQ that discards content must be the accounting primitive \
         or a listed normalization.\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An EMPTY review object is not a review.
///
/// #897 merged at 14:28:38Z on head 27b1b943 with its last two commits reviewed by nobody.
/// CodeRabbit reviewed the previous head 34f66d47, posted two findings, and was refused
/// under Fair Usage on every request after that. The author fixed both, pushed, replied in
/// both threads and resolved them. GitHub mints an empty COMMENTED review object as the
/// container for each reply to an inline thread, and both landed on the new head:
///
/// ```text
/// [coderabbitai[bot]] COMMENTED body_len=0  14:16:37Z  commit=27b1b943
/// [coderabbitai[bot]] COMMENTED body_len=0  14:16:41Z  commit=27b1b943
/// ```
///
/// The coverage predicate counted any review object on the head from a non-author, so those
/// two containers certified a commit nobody had read and the gate reported CLEAR. Same
/// failure class the gate already carries two scars from: "the reviewer never ran" must not
/// be indistinguishable from "the reviewer approved".
///
/// A review object is coverage only when it carries something that could only exist because
/// a review ran: a non-empty body, a state of APPROVED or CHANGES_REQUESTED (a reply
/// container is always COMMENTED), or an inline comment of its own that is not a reply.
/// The last is not decoration, and the second half of this test pins it: a human who
/// reviews with inline comments and no summary submits exactly that shape, and refusing it
/// would leave such a head permanently uncoverable once its threads were answered.
///
/// The shell harness (scripts/test-check-review-threads.sh, "finding 46") carries the full
/// matrix, including the truncated and unparsable review objects; these run in CI.
#[test]
fn an_empty_review_object_is_not_head_coverage() {
    require_jq();
    // The two threads CodeRabbit raised on the old head, answered and resolved.
    const THREADS: &str = r#"[
      {"id":"PRRT_1","isResolved":true,"isOutdated":false,"comments":{"nodes":[
        {"author":{"login":"coderabbitai"},"path":"scripts/x.sh","line":10,"originalLine":10,
         "body":"P1: this drops the last row"},
        {"author":{"login":"me"},"path":"scripts/x.sh","line":10,"originalLine":10,
         "body":"RED-VERIFIED: tests/row.rs"}]}},
      {"id":"PRRT_2","isResolved":true,"isOutdated":false,"comments":{"nodes":[
        {"author":{"login":"coderabbitai"},"path":"scripts/x.sh","line":20,"originalLine":20,
         "body":"P2: the count is off by one"},
        {"author":{"login":"me"},"path":"scripts/x.sh","line":20,"originalLine":20,
         "body":"NOT-A-DEFECT: reworded the message only"}]}}]"#;
    // The real review of the OLD head, the author's disposition, and the two empty
    // containers GitHub minted for the bot's two thread replies on the new head.
    const PR897_REVIEWS: &str = r#"[
      {"author":{"login":"coderabbitai"},"state":"COMMENTED","submittedAt":"2026-01-02T00:10:00Z",
       "commit":{"oid":"0ldc0mm1t"},"body":"**Actionable comments posted: 2**",
       "comments":{"totalCount":2,"nodes":[{"replyTo":null},{"replyTo":null}]}},
      {"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-02T01:00:00Z",
       "commit":{"oid":"deadbeef"},"body":"RED-VERIFIED: tests/row.rs, both findings answered",
       "comments":{"totalCount":0,"nodes":[]}},
      {"author":{"login":"coderabbitai"},"state":"COMMENTED","submittedAt":"2026-01-02T00:50:00Z",
       "commit":{"oid":"deadbeef"},"body":"",
       "comments":{"totalCount":1,"nodes":[{"replyTo":{"id":"PRRC_a"}}]}},
      {"author":{"login":"coderabbitai"},"state":"COMMENTED","submittedAt":"2026-01-02T00:50:04Z",
       "commit":{"oid":"deadbeef"},"body":"",
       "comments":{"totalCount":1,"nodes":[{"replyTo":{"id":"PRRC_b"}}]}}]"#;
    // The shape an over-tight rule would refuse: inline findings, no summary body.
    const INLINE_ONLY: &str = r#"[
      {"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-02T00:40:00Z",
       "commit":{"oid":"deadbeef"},"body":"",
       "comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]"#;

    let payload = |threads: &str, reviews: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":{threads}}},"reviews":{{"nodes":{reviews}}},"comments":{{"nodes":[]}},"recheck":{{"comments":{{"nodes":[]}}}}}}}}}}}}"#
        )
    };

    let dir = std::env::temp_dir().join(format!("fcvm-gate-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    let (out, code) = run("pr897.json", payload(THREADS, PR897_REVIEWS));
    assert_eq!(
        code, 1,
        "every finding on this PR is answered and resolved, and the only review objects on \
         the head are the empty containers GitHub minted for two thread replies. Nobody \
         reviewed the head. Exit 0 here is the #897 merge.\n{out}"
    );
    assert!(
        out.contains("UNREVIEWED HEAD"),
        "the gate must name the uncovered head rather than blocking for some other \
         reason.\n{out}"
    );

    let (out, code) = run("inline-only.json", payload("[]", INLINE_ONLY));
    assert_eq!(
        code, 0,
        "a review that placed an inline finding of its own is a review, whatever its \
         summary body says. Refusing it would leave a head permanently uncoverable once \
         its threads were answered, and a gate that cries wolf gets switched off.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A comment is removed unread only where GitHub actually hides it.
///
/// Round 4 of the same class as `a_region_stripped_before_classification_is_validated_...`.
/// That round gave the two rendered regions shape lists and left the third, `html_comment`,
/// stripped with no check at all, on the premise that GitHub renders nothing inside
/// `<!-- .. -->`. The premise is false. CommonMark's HTML-block start condition 2 admits at
/// most three spaces of indentation, so at four columns the same bytes are an indented code
/// block and every reader sees them. Confirmed against GitHub's own renderer (POST
/// /markdown, mode gfm): `<!-- P1 -->` returns nothing at 0-3 spaces and comes back as a
/// `<pre><code>` block at 4 spaces, after a tab, and inside a fenced block.
///
/// So a finding a reader could see was removed before classification, which left the
/// comment a no-findings verdict: exempt from dispositions AND binding coverage to the
/// head. `strip_hidden_comments` now removes a complete single-line comment only on a line
/// that is not indented four columns and not inside a fenced block, measured after any
/// blockquote markers; everything else stays in the body and the body is claimable.
///
/// The shell harness (scripts/test-check-review-threads.sh, "finding 46") carries the full
/// matrix; these run in CI.
#[test]
fn a_comment_is_removed_unread_only_where_github_hides_it() {
    require_jq();
    const HEAD: &str =
        r"Codex Review: Didn't find any major issues.\n\n**Reviewed commit:** `deadbeef`";
    // Codex's no-findings verdict with `extra` appended, as a JSON string literal.
    let verdict = |extra: &str| format!(r#""{HEAD}\n\n{extra}""#);
    // The CodeRabbit rate-limit notice with `extra` appended after its tips block.
    let notice = |extra: &str| {
        format!(
            r#""<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 53 minutes.**\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n\n<!-- tips_start -->\n\n---\n\n<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>\n\n<!-- tips_end -->{extra}""#
        )
    };
    const COVERED: &str = r#"[{"author":{"login":"reviewer"},"state":"APPROVED","submittedAt":"2026-01-02T00:40:00Z","body":"","commit":{"oid":"deadbeef"}}]"#;
    let comment = |login: &str, body: &str| {
        format!(
            r#"{{"author":{{"login":"{login}","__typename":"Bot"}},"createdAt":"2026-01-02T01:00:00Z","updatedAt":"2026-01-02T01:00:00Z","body":{body}}}"#
        )
    };
    let payload = |reviews: &str, comments: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":{reviews}}},"comments":{{"nodes":[{comments}]}},"recheck":{{"comments":{{"nodes":[{comments}]}}}}}}}}}}}}"#
        )
    };
    let dir = std::env::temp_dir().join(format!("fcvm-gate-hidden-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    // HTML comment bytes inside the commit's code span are visible. Removing them would
    // turn this finding into a clean verdict naming the head.
    let (out, code) = run(
        "inline-code-verdict.json",
        payload(
            "[]",
            &comment(
                "chatgpt-codex-connector",
                r#""Codex Review: Didn't find any major issues.\n\n**Reviewed commit:** `deadbeef<!-- P1: drops last row -->`""#,
            ),
        ),
    );
    assert_eq!(code, 1, "a code-span finding must remain claimable.\n{out}");
    assert!(out.contains("carry no disposition"), "{out}");
    assert!(!out.contains("HEAD COVERED"), "{out}");

    // Four columns of indentation. The gate reported CLEAR on exactly this body, with no
    // review object anywhere on the PR.
    let (out, code) = run(
        "indent-verdict.json",
        payload(
            "[]",
            &comment(
                "chatgpt-codex-connector",
                &verdict(r"    <!-- P1: the restore path drops the last row -->"),
            ),
        ),
    );
    assert_eq!(
        code, 1,
        "an indented comment is an indented code block: GitHub shows it, so the finding \
         inside it is a finding and the comment is not a no-findings verdict.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");
    assert!(
        !out.contains("HEAD COVERED"),
        "coverage was bound by a comment carrying a finding every reader can see.\n{out}"
    );

    // A tab is four columns, so a rule written in spaces alone cannot see this one.
    let (out, code) = run(
        "tab-verdict.json",
        payload(
            "[]",
            &comment(
                "chatgpt-codex-connector",
                &verdict("\\t<!-- P1: the restore path drops the last row -->"),
            ),
        ),
    );
    assert_eq!(code, 1, "a tab indents four columns.\n{out}");
    assert!(out.contains("carry no disposition"), "{out}");
    assert!(!out.contains("HEAD COVERED"), "{out}");

    // The same bytes appended to a real rate-limit notice, whose residue check runs after
    // the region is removed.
    let (out, code) = run(
        "indent-notice.json",
        payload(
            COVERED,
            &comment(
                "coderabbitai",
                &notice(r"\n\n    <!-- P1: the restore path drops the last row -->"),
            ),
        ),
    );
    assert_eq!(
        code, 1,
        "a notice is exempt because it claims nothing; one carrying a visible finding \
         claims something.\n{out}"
    );
    assert!(out.contains("carry no disposition"), "{out}");

    // The negative cases the exemption exists for. Every HTML comment the two bots posted
    // on ejc3/fcvm #789 through #901 sits at column 0 on one line or inline on a column-0
    // line; an over-tight rule blocks on ordinary bot traffic.
    let (out, code) = run(
        "marker-verdict.json",
        payload(
            "[]",
            &comment(
                "chatgpt-codex-connector",
                &verdict("<!-- an ordinary hidden marker -->"),
            ),
        ),
    );
    assert_eq!(
        code, 0,
        "a marker at column 0 is hidden and must stay exempt.\n{out}"
    );
    assert!(out.contains("HEAD COVERED"), "{out}");
    let (out, code) = run(
        "notice-clean.json",
        payload(COVERED, &comment("coderabbitai", &notice(""))),
    );
    assert_eq!(
        code, 0,
        "the rate-limit notice CodeRabbit actually posts still needs no disposition.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    // The scanner, exercised directly from the gate's own VERDICT_JQ. The end-to-end cases
    // above cannot go red for the fence and blockquote rules: today the leftover fence and
    // quote markers are themselves unlisted lines, so the shape lists catch those bodies
    // rather than the region rule. This asserts the rule instead of the coincidence.
    let gate = std::fs::read_to_string(repo_root().join("scripts/check-review-threads.sh"))
        .expect("the gate must be readable");
    let jq_prog = gate
        .split_once("VERDICT_JQ='")
        .and_then(|(_, rest)| rest.split_once('\''))
        .map(|(prog, _)| prog.to_string())
        .expect("VERDICT_JQ must be a single-quoted assignment in the gate");
    // Rebuilding the accumulated output array took 4.08s for 30,000 short lines on
    // the reproducing host. Pin constant-size foreach state, not a wall-clock limit.
    let scanner = jq_prog
        .split_once("def strip_hidden_comments:")
        .and_then(|(_, rest)| rest.split_once("\ndef "))
        .map(|(scanner, _)| scanner)
        .expect("strip_hidden_comments must be a named scanner");
    assert!(
        scanner.contains("[foreach $lines[] as $raw ({fence: null, line: \"\"};")
            && scanner.contains("; .line)]")
            && !scanner.contains(".out"),
        "emit each line from constant-size state, without rebuilding the output prefix"
    );
    let strip = |body: &str| -> String {
        let out = Command::new("jq")
            .args(["-Rrjs", &format!("{jq_prog} strip_hidden_comments")])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.as_mut().unwrap().write_all(body.as_bytes())?;
                c.wait_with_output()
            })
            .expect("jq must be runnable");
        assert!(
            out.status.success(),
            "strip_hidden_comments must exist and run: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Join-output suppresses jq's record separator so this is the scanner's exact text.
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let many_lines = "x\n".repeat(30_000);
    assert_eq!(strip(&many_lines), many_lines);
    for (name, body, want) in [
        ("a column-0 comment is removed", "<!-- m -->", ""),
        (
            "an inline comment is removed",
            r#"- [ ] <!-- {"checkboxId":"a"} --> Trigger review"#,
            "- [ ]  Trigger review",
        ),
        ("a quoted column-0 comment is removed", "> <!-- m -->", "> "),
        (
            "a four-column comment is kept",
            "    <!-- P1 -->",
            "    <!-- P1 -->",
        ),
        (
            "a tab-indented comment is kept",
            "\t<!-- P1 -->",
            "\t<!-- P1 -->",
        ),
        (
            "a fenced comment is kept",
            "```\n<!-- P1 -->\n```",
            "```\n<!-- P1 -->\n```",
        ),
        (
            "a blockquote-indented comment is kept",
            ">     <!-- P1 -->",
            ">     <!-- P1 -->",
        ),
        (
            "a comment spanning lines is kept",
            "<!-- P1\nmore\n-->",
            "<!-- P1\nmore\n-->",
        ),
        (
            "a comment inside a multiline code span is kept",
            "`code\n<!-- P1 -->\ncode`",
            "`code\n<!-- P1 -->\ncode`",
        ),
    ] {
        assert_eq!(strip(body).trim_end_matches('\n'), want, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Greptile's pause notice covers no head, and its status notices and triggers are not findings.
///
/// Out of open-source review credits, Greptile posts a COMMENTED review on the head whose whole
/// body says reviews are paused (manaflow-ai/cmux pr10764). A non-empty review body covers its
/// commit, so once a disposition answered that notice the head read as reviewed. Its file-limit
/// and error notices are top-level comments under `<!-- greptile-status -->` (pr12342, pr6705),
/// and `@greptileai` is its documented trigger. The shell harness
/// (scripts/test-check-review-threads.sh, "finding 47") carries the full matrix; these run in CI.
#[test]
fn greptile_pause_notice_covers_nothing_and_its_notices_are_not_findings() {
    require_jq();
    const PAUSE: &str = r#""Greptile has paused reviews on this repository — it used its 2000 free open-source review credits for this billing period. Reviews resume automatically on September 19. To continue before then, an organization admin can [keep reviews running past the free credits](https://app.greptile.com/-/repositories?oss=https%3A%2F%2Fgithub.com%2Fmanaflow-ai%2Fcmux) — those bill as normal usage.""#;
    const FILES: &str = r#""<!-- greptile-status -->\nToo many files changed for review (117 files, 100 file limit).\n\nBypass the limit by tagging `@greptile-apps` to review.""#;
    const ERROR: &str = r#""<!-- greptile-status -->\nGreptile encountered an error while reviewing this PR. Please reach out to support@greptile.com for assistance.""#;
    // A review that covers the head by placing a finding of its own.
    const COVER: &str = r#"{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-03T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}"#;
    let review = |login: &str, kind: &str, body: &str| {
        format!(
            r#"{{"author":{{"login":"{login}","__typename":"{kind}"}},"state":"COMMENTED","submittedAt":"2026-01-02T01:00:00Z","body":{body},"commit":{{"oid":"deadbeef"}},"comments":{{"totalCount":0,"nodes":[]}}}}"#
        )
    };
    let comment = |login: &str, kind: &str, body: &str| {
        format!(
            r#"{{"author":{{"login":"{login}","__typename":"{kind}"}},"createdAt":"2026-01-02T01:30:00Z","updatedAt":"2026-01-02T01:30:00Z","body":{body}}}"#
        )
    };
    let payload = |reviews: &str, comments: &str| {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"author":{{"login":"me"}},"headRefOid":"deadbeef","commits":{{"nodes":[{{"commit":{{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{{"nodes":[{{"createdAt":"2026-01-02T00:30:00Z"}}]}}}}}}]}},"prcommits":{{"totalCount":1,"nodes":[{{"commit":{{"oid":"deadbeef"}}}}]}},"reviewThreads":{{"nodes":[]}},"reviews":{{"nodes":[{reviews}]}},"comments":{{"nodes":[{comments}]}},"recheck":{{"comments":{{"nodes":[{comments}]}}}}}}}}}}}}"#
        )
    };

    let dir = std::env::temp_dir().join(format!("fcvm-gate-greptile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let run = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    let dispose = comment(
        "me",
        "User",
        r#""NOT-A-DEFECT: Greptile said it paused, which claims nothing""#,
    );
    let (out, code) = run(
        "pause-answered.json",
        payload(&review("greptile-apps", "Bot", PAUSE), &dispose),
    );
    assert_eq!(
        code, 1,
        "Greptile's pause notice says no review will run. Answering it must not turn the head \
         into a reviewed one.\n{out}"
    );
    assert!(out.contains("UNREVIEWED HEAD"), "{out}");

    let (out, code) = run(
        "pause-beside-review.json",
        payload(
            &format!("{COVER},{}", review("greptile-apps", "Bot", PAUSE)),
            "",
        ),
    );
    assert_eq!(
        code, 0,
        "the pause notice claims nothing, so it needs no disposition.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    let notices = [
        comment("greptile-apps", "Bot", FILES),
        comment("greptile-apps", "Bot", ERROR),
        comment("me", "User", r#""@greptileai""#),
        comment("me", "User", r#""@greptile-apps review""#),
    ]
    .join(",");
    let (out, code) = run("notices.json", payload(COVER, &notices));
    assert_eq!(
        code, 0,
        "Greptile's status notices and its trigger commands are not findings.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    for (name, body) in [
        ("human-notice.json", comment("helpful-human", "User", FILES)),
        (
            "question.json",
            comment("me", "User", r#""@greptileai is this thread-safe?""#),
        ),
    ] {
        let (out, code) = run(name, payload(COVER, &body));
        assert_eq!(
            code, 1,
            "{name}: a notice from another account, or a question for Greptile, is a comment \
             like any other and needs an answer.\n{out}"
        );
        assert!(out.contains("carry no disposition"), "{name}: {out}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// `.greptile/config.json` keeps Greptile's results where the review gate reads them.
///
/// The gate reads review threads, review bodies and top-level comments, never the PR
/// description, so `shouldUpdateDescription: true` would put Greptile's findings where nothing
/// asks for an answer, and `updateSummaryOnly: true` would drop its inline threads.
/// `statusCheck: true` makes it post a check run instead of a status comment the gate has no
/// shape for. Auto-approval stays off because an APPROVED review covers the head. And a push
/// does not start a review (`triggerOnUpdates: false`): each review spends one of the free
/// open-source review credits for the billing period, so a review is asked for with `@greptileai`.
#[test]
fn greptile_config_keeps_its_results_where_the_gate_reads_them() {
    let path = repo_root().join(".greptile/config.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let config: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{} is not JSON: {e}", path.display()));
    for (key, want) in [
        ("shouldUpdateDescription", false),
        ("updateSummaryOnly", false),
        ("statusCheck", true),
        ("triggerOnUpdates", false),
    ] {
        assert_eq!(
            config[key],
            serde_json::Value::Bool(want),
            "`{key}` must be {want} in .greptile/config.json: {config}"
        );
    }
    assert_eq!(
        config["autoApprove"]["enabled"],
        serde_json::Value::Bool(false),
        "`autoApprove.enabled` must be false in .greptile/config.json: {config}"
    );
}

/// A clean Greptile review covers the head through its "Greptile Review" check run.
///
/// Greptile is not a verdict bot, and its summary comment's score is not a verdict. The check run
/// the greptile-apps app writes on the commit it reviewed counts the comments that review added,
/// findings it could only put in the summary included, and its conclusion is success either way
/// (manaflow-ai/cmux pr10764: success, "4 files reviewed, 1 comments added."). The run is read
/// twice, like the comments, and a check-suite list that does not account for every suite blocks.
/// The shell harness (scripts/test-check-review-threads.sh, "finding 48") carries the full matrix;
/// these run in CI.
#[test]
fn a_clean_greptile_review_covers_the_head_through_its_check_run() {
    use serde_json::{json, Value};
    require_jq();
    const HEAD: &str = "5f8a63e13cd9fdc777d23165ecd5f149fb93f848";
    let run = |status: &str, summary: &str| {
        json!({"name": "Greptile Review", "status": status, "conclusion": "SUCCESS",
               "startedAt": "2026-01-02T00:40:00Z", "completedAt": "2026-01-02T00:50:00Z",
               "summary": summary})
    };
    let clean = run(
        "COMPLETED",
        "Greptile has reviewed the Pull Request.\n\n4 files reviewed, 0 comments added.",
    );
    let found = run(
        "COMPLETED",
        "Greptile has reviewed the Pull Request.\n\n4 files reviewed, 1 comments added.",
    );
    let mut running = run("IN_PROGRESS", "Greptile Review is in progress");
    running["startedAt"] = json!("2026-01-02T00:55:00Z");
    running["conclusion"] = Value::Null;
    running["completedAt"] = Value::Null;
    // GitHub Actions dates the head's arrival at 00:30; `app` holds the Greptile runs.
    let suites = |app: &str, runs: Vec<Value>| {
        json!([
            {"createdAt": "2026-01-02T00:30:00Z", "app": {"slug": "github-actions"},
             "checkRuns": {"totalCount": 0, "nodes": []}},
            {"createdAt": "2026-01-02T00:30:00Z", "app": {"slug": app},
             "checkRuns": {"totalCount": runs.len(), "nodes": runs}}
        ])
    };
    let payload = |first: Value, suite_count: usize, again: Value, comments: Vec<Value>| {
        let again_count = again.as_array().map_or(0, Vec::len);
        json!({"data": {"repository": {"pullRequest": {
            "author": {"login": "me"}, "headRefOid": HEAD,
            "commits": {"nodes": [{"commit": {"oid": HEAD, "committedDate": "2026-01-02T00:00:00Z",
                "checkSuites": {"totalCount": suite_count, "nodes": first}}}]},
            "prcommits": {"totalCount": 1, "nodes": [{"commit": {"oid": HEAD}}]},
            "reviewThreads": {"nodes": []}, "reviews": {"nodes": []},
            "comments": {"nodes": comments.clone()},
            "recheck": {"comments": {"nodes": comments},
                        "checkSuites": {"totalCount": again_count, "nodes": again}}
        }}}})
        .to_string()
    };
    let summary = json!({
        "author": {"login": "greptile-apps", "__typename": "Bot"},
        "createdAt": "2026-01-02T00:51:00Z", "updatedAt": "2026-01-02T00:51:00Z",
        "body": format!("<h3>Greptile Summary</h3>\n\nUpdates device-route test authentication to model production token identity semantics.\n\n<h3>Confidence Score: 5/5</h3>\n\nThe PR appears safe to merge, with no actionable defects identified in the test-only changes.\n\n<!-- greptile_other_comments_section -->\n\n<sub>Reviews (1): Last reviewed commit: [\"fix(web): restore device-registry owners...\"](https://github.com/ejc3/fcvm/commit/{HEAD}) | [Re-trigger Greptile](https://app.greptile.com/api/retrigger?id=56876719)</sub>")
    });

    let dir = std::env::temp_dir().join(format!("fcvm-gate-greptile-cover-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let gate = |name: &str, body: String| {
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        let out = Command::new("bash")
            .arg(repo_root().join("scripts/check-review-threads.sh"))
            .arg("--from-file")
            .arg(&f)
            .output()
            .expect("check-review-threads.sh must be runnable");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (combined, out.status.code().unwrap_or(-1))
    };

    let clean_suites = suites("greptile-apps", vec![clean.clone()]);
    let (out, code) = gate(
        "clean.json",
        payload(clean_suites.clone(), 2, clean_suites.clone(), vec![]),
    );
    assert_eq!(
        code, 0,
        "a clean Greptile review run on the head covers it.\n{out}"
    );
    assert!(out.contains("HEAD COVERED"), "{out}");

    let (out, code) = gate(
        "clean-summary.json",
        payload(
            clean_suites.clone(),
            2,
            clean_suites.clone(),
            vec![summary.clone()],
        ),
    );
    assert_eq!(
        code, 0,
        "Greptile's summary naming a head its clean run covers needs no disposition.\n{out}"
    );
    assert!(out.contains("CLEAR"), "{out}");

    for (name, first) in [
        ("found.json", suites("greptile-apps", vec![found])),
        ("impostor.json", suites("not-greptile", vec![clean.clone()])),
    ] {
        let (out, code) = gate(name, payload(first.clone(), 2, first, vec![]));
        assert_eq!(
            code, 1,
            "{name}: a run that added a comment, or a run from another app, covers nothing.\n{out}"
        );
        assert!(out.contains("UNREVIEWED HEAD"), "{name}: {out}");
    }

    let (out, code) = gate(
        "suites-truncated.json",
        payload(clean_suites.clone(), 5, clean_suites.clone(), vec![]),
    );
    assert_eq!(
        code, 2,
        "a check-suite list that does not account for every suite can omit the newest run.\n{out}"
    );
    assert!(out.contains("BLOCKED"), "{out}");

    // CodeRabbit on #927. A startedAt that will not parse cannot be ordered, so no run covers.
    // It used to sort as newest, which let a clean run outrank a newer run still in progress.
    let mut unordered = clean.clone();
    unordered["startedAt"] = json!("not a time");
    let pair = suites("greptile-apps", vec![unordered, running.clone()]);
    let (out, code) = gate("unordered.json", payload(pair.clone(), 2, pair, vec![]));
    assert_eq!(
        code, 1,
        "a run whose startedAt will not parse cannot outrank a newer run.\n{out}"
    );
    assert!(out.contains("UNREVIEWED HEAD"), "{out}");

    // Without a numeric totalCount on the Greptile suite's runs, or on the suite list holding
    // it, the payload cannot show the newest run is in it.
    let mut uncounted_runs = clean_suites.clone();
    uncounted_runs[1]["checkRuns"]["totalCount"] = Value::Null;
    let mut uncounted_suites: Value = serde_json::from_str(&payload(
        clean_suites.clone(),
        2,
        clean_suites.clone(),
        vec![],
    ))
    .unwrap();
    uncounted_suites["data"]["repository"]["pullRequest"]["commits"]["nodes"][0]["commit"]
        ["checkSuites"]["totalCount"] = Value::Null;
    for (name, body) in [
        (
            "runs-uncounted.json",
            payload(uncounted_runs.clone(), 2, uncounted_runs, vec![]),
        ),
        ("suites-uncounted.json", uncounted_suites.to_string()),
    ] {
        let (out, code) = gate(name, body);
        assert_eq!(
            code, 2,
            "{name}: a Greptile suite without numeric counts cannot certify the head.\n{out}"
        );
        assert!(out.contains("BLOCKED"), "{name}: {out}");
    }

    let (out, code) = gate(
        "runs-changed.json",
        payload(
            clean_suites.clone(),
            2,
            suites("greptile-apps", vec![clean, running]),
            vec![],
        ),
    );
    assert_eq!(
        code, 2,
        "Greptile runs that changed between the two reads cannot certify the head.\n{out}"
    );
    assert!(out.contains("BLOCKED"), "{out}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A body recorded under tests/fixtures/review-gate, as a JSON string literal. The fixtures
/// hold bodies CodeRabbit posted on ejc3/fcvm with their ids replaced by made-up values.
fn review_gate_fixture(name: &str) -> String {
    let path = repo_root().join("tests/fixtures/review-gate").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::to_string(&text).unwrap()
}

/// The head the walkthrough fixture's review range ends at.
const WALKTHROUGH_HEAD: &str = "5f8a63e13cd9fdc777d23165ecd5f149fb93f848";

/// CodeRabbit's summary comment after a review that found nothing, in the layout it has
/// posted since the review stack link was added (#1386, 2026-10-27), needs no disposition
/// and covers the head its reviewed range ends at.
///
/// Before this the gate listed the walkthrough as a comment like any other, so it asked for
/// an answer to text that reports no findings, on #1351, #1386 and #1392.
#[test]
fn review_gate_treats_a_coderabbit_walkthrough_with_no_findings_as_needing_no_disposition() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-walkthrough",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough.md"),
        WALKTHROUGH_HEAD,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a walkthrough reporting no actionable comments is not a finding.\n{out}"
    );
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("HEAD COVERED"),
        "a range that ends at the head covers it.\n{out}"
    );
}

/// The same walkthrough, on a PR whose head is not where its reviewed range ends, needs no
/// disposition and covers nothing.
#[test]
fn review_gate_does_not_let_a_coderabbit_walkthrough_cover_another_head() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-walkthrough-other-head",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough.md"),
        "deadbeef",
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a walkthrough reporting no actionable comments is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a range that ends elsewhere covers no head.\n{out}"
    );
}

/// The clean walkthrough with anything added, or with a listed shape altered, is a claim.
///
/// Green on the gate before and after the walkthrough was listed: each case must keep the
/// comment claimable. The cases are text added after the last block, between two blocks and
/// inside the tips block, a Merge Risk other than Minimal or none, and the recent-review line
/// replaced by a count of findings.
#[test]
fn review_gate_treats_a_coderabbit_walkthrough_with_additions_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-clean-walkthrough.md"),
    )
    .unwrap();
    let cases = [
        ("a finding appended", format!("{text}\nP1: this drops the last row\n")),
        (
            "a finding between two blocks",
            text.replace(
                "<!-- walkthrough_end -->\n",
                "<!-- walkthrough_end -->\nP1: this drops the last row\n",
            ),
        ),
        (
            "a finding inside the tips block",
            text.replace("<!-- tips_end -->", "P1: this drops the last row\n<!-- tips_end -->"),
        ),
        (
            "a Merge Risk of High",
            text.replace("Minimal</strong> · up to", "High</strong> · up to"),
        ),
        (
            "the Merge Risk summary removed",
            text.lines()
                .filter(|l| !l.starts_with("<summary><strong>Merge Risk:</strong>"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        ),
        (
            "findings in place of the clean line",
            text.replace(
                "No actionable comments were generated in the recent review.",
                "Actionable comments posted: 1",
            ),
        ),
        (
            "a second walkthrough block",
            format!("{text}\n<!-- walkthrough_start -->\nP1: this drops the last row\n<!-- walkthrough_end -->\n"),
        ),
    ];
    for (case, body) in cases {
        assert_ne!(body, text, "{case}: the fixture edit did not apply");
        let (code, out) = run_gate_on_comment(
            "cr-walkthrough-claim",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            WALKTHROUGH_HEAD,
        );
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the walkthrough with {case} is a claim.\n{out}"
        );
    }

    // A recent-review block that counts findings posted does not say no findings in either
    // layout, whatever else it holds. With the clean line beside the count this covered the head.
    let body = text.replace(
        "<!-- recent_review_start -->",
        "<!-- recent_review_start -->\n**Actionable comments posted: 3**",
    );
    assert_ne!(body, text);
    let (code, out) = run_gate_on_comment(
        "cr-walkthrough-count",
        "coderabbitai",
        "Bot",
        &serde_json::to_string(&body).unwrap(),
        WALKTHROUGH_HEAD,
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("carry no disposition") && !out.contains("HEAD COVERED"),
        "a findings count beside the clean line is a claim and covers nothing.\n{out}"
    );
}

/// The clean walkthrough from any account but CodeRabbit's bot is an ordinary comment.
#[test]
fn review_gate_treats_a_coderabbit_walkthrough_from_another_account_as_a_claim() {
    require_jq();
    for (login, typename) in [
        ("helpful-human", "User"),
        ("coderabbitai", "User"),
        ("other-bot", "Bot"),
    ] {
        let (code, out) = run_gate_on_comment(
            "cr-walkthrough-other-account",
            login,
            typename,
            &review_gate_fixture("cr-clean-walkthrough.md"),
            WALKTHROUGH_HEAD,
        );
        assert_eq!(code, Some(1), "{login} as {typename}\n{out}");
        assert!(
            out.contains("carry no disposition") && !out.contains("HEAD COVERED"),
            "{login} as {typename}: claimable, never coverage.\n{out}"
        );
    }
}

/// The head the status-block walkthrough fixture's review range ends at.
const STATUS_WALKTHROUGH_HEAD: &str = "9c1d7e5a3b2f4e6d8a0c1b3d5f7e9a2c4b6d8e0f";

/// CodeRabbit's summary comment after a review that found nothing, in the layout it posted
/// on #1713 (2026-11-07): the no-findings line sits in a block of its own
/// (`recent_review_status`), ahead of the walkthrough, and the recent-review block keeps the
/// reviewed range. It needs no disposition and covers the head that range ends at.
///
/// Before this the gate looked for the line in the recent-review block only, so a clean
/// review in this layout covered no head and its comment read as an unanswered finding.
#[test]
fn review_gate_reads_a_coderabbit_walkthrough_whose_clean_line_is_in_the_status_block() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-status-walkthrough",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough-status.md"),
        STATUS_WALKTHROUGH_HEAD,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a walkthrough reporting no actionable comments is not a finding.\n{out}"
    );
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("HEAD COVERED"),
        "a range that ends at the head covers it.\n{out}"
    );

    let (code, out) = run_gate_on_comment(
        "cr-status-walkthrough-other-head",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough-status.md"),
        "deadbeef",
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a range that ends elsewhere covers no head.\n{out}"
    );
}

/// CodeRabbit puts a marker of its own around the walkthrough's related PRs (#2697, #2789). The
/// gate took it for a notice, and a clean review of the head covered nothing. Any other marker
/// still takes the coverage, inside the walkthrough as well as outside it.
#[test]
fn review_gate_allows_only_the_related_prs_marker_in_a_coderabbit_walkthrough() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-clean-walkthrough-status.md"),
    )
    .unwrap();
    let marker =
        |of: &str| format!("<!-- This is an auto-generated comment: {of} by coderabbit.ai -->");
    let start = "<!-- walkthrough_start -->";
    let related = text.replace(
        "**Possibly related PRs**",
        &format!(
            "{}\n**Possibly related PRs**",
            marker("fix attribution related PRs")
        ),
    );
    assert_ne!(related, text);
    let inside = |of: &str| related.replace(start, &format!("{start}\n{}", marker(of)));
    let outside = related.replace(start, &format!("{}\n{start}", marker("rate limited")));
    assert_ne!(outside, related);
    for (body, covered) in [
        (related.clone(), true),
        (inside("review in progress"), false),
        (inside("something new"), false),
        (outside, false),
    ] {
        let (code, out) = run_gate_on_comment(
            "cr-status-walkthrough-marker",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            STATUS_WALKTHROUGH_HEAD,
        );
        assert_eq!(code, Some(if covered { 0 } else { 1 }), "{out}");
        assert_eq!(out.contains("HEAD COVERED"), covered, "{out}");
    }
}

/// The status-block walkthrough with anything added, or without its clean line where that
/// layout puts it, is a claim. Whether it still covers the head is decided separately, from
/// the status block, the recent-review block and the reviewed range outside the free regions:
/// text appended elsewhere or an unlisted line costs a disposition, and a status block that is
/// not exactly the clean line, or a recent-review block that counts findings, covers nothing.
///
/// Before the layout was listed every case was already a claim. One of them covered the head:
/// the clean line moved into the recent-review block under a status block that reports
/// findings.
#[test]
fn review_gate_treats_a_status_block_walkthrough_with_additions_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-clean-walkthrough-status.md"),
    )
    .unwrap();
    let clean = "No actionable comments were generated in the recent review.";
    let status_block = format!(
        "<!-- recent_review_status_start -->\n\n{clean}\n\n<!-- recent_review_status_end -->\n"
    );
    assert!(
        text.contains(&status_block),
        "the fixture's status block changed shape"
    );
    // (what was changed, the body, whether the head is still covered)
    let cases = [
        (
            "a finding appended",
            format!("{text}\nP1: this drops the last row\n"),
            true,
        ),
        (
            "a Merge Risk of High",
            text.replace("Minimal</strong> · up to", "High</strong> · up to"),
            true,
        ),
        (
            "an unlisted line in the recent-review block",
            text.replace(
                "- **Review profile**: CHILL",
                "- **Review profile**: ASSERTIVE",
            ),
            true,
        ),
        (
            "a finding inside the status block",
            text.replace(
                "<!-- recent_review_status_end -->",
                "P1: this drops the last row\n<!-- recent_review_status_end -->",
            ),
            false,
        ),
        (
            "findings in place of the clean line",
            text.replace(clean, "Actionable comments posted: 1"),
            false,
        ),
        (
            "findings in the status block and the clean line in the recent-review block",
            text.replace(clean, "Actionable comments posted: 1")
                .replace(
                    "<!-- recent_review_start -->",
                    &format!("<!-- recent_review_start -->\n{clean}\n"),
                ),
            false,
        ),
        (
            "a findings count in the recent-review block under a clean status block",
            text.replace(
                "<!-- recent_review_start -->",
                "<!-- recent_review_start -->\n**Actionable comments posted: 2**",
            ),
            false,
        ),
        (
            "an empty status block",
            text.replace(&format!("{clean}\n"), ""),
            false,
        ),
        (
            "a second status block",
            format!("{text}\n{status_block}"),
            false,
        ),
        (
            "its status block quoted in the walkthrough and absent outside it",
            text.replace(&status_block, "").replace(
                "<!-- walkthrough_start -->",
                &format!("<!-- walkthrough_start -->\n```\n{status_block}```"),
            ),
            false,
        ),
    ];
    for (case, body, covers) in cases {
        assert_ne!(body, text, "{case}: the fixture edit did not apply");
        let (code, out) = run_gate_on_comment(
            "cr-status-walkthrough-claim",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            STATUS_WALKTHROUGH_HEAD,
        );
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the walkthrough with {case} is a claim.\n{out}"
        );
        assert_eq!(
            out.contains("HEAD COVERED"),
            covers,
            "the walkthrough with {case}: head covered must be {covers}.\n{out}"
        );
    }
}

/// The head the reviewed range of the unit-tests walkthrough fixture ends at.
const UNIT_TESTS_WALKTHROUGH_HEAD: &str = "3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02";

/// CodeRabbit's summary comment as posted on #2442 (2026-12-10), whose Finishing Touches block
/// holds one fold titled "Generate unit tests", without the "(beta)" the listed shape required.
/// It needs no disposition and covers the head its reviewed range ends at, and only that head.
///
/// Before this the block failed its shapes, so the whole comment read as an unanswered finding
/// on #2437 and #2442.
#[test]
fn review_gate_reads_a_coderabbit_walkthrough_with_a_plain_unit_tests_fold() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-unit-tests-walkthrough",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough-unit-tests.md"),
        UNIT_TESTS_WALKTHROUGH_HEAD,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a walkthrough reporting no actionable comments is not a finding.\n{out}"
    );
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("HEAD COVERED"),
        "a range that ends at the head covers it.\n{out}"
    );

    let (code, out) = run_gate_on_comment(
        "cr-unit-tests-walkthrough-other-head",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-clean-walkthrough-unit-tests.md"),
        "deadbeef",
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a walkthrough reporting no actionable comments is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a range that ends elsewhere covers no head.\n{out}"
    );
}

/// The unit-tests walkthrough with a notice, without its no-actionable line, or with anything
/// added, is a claim, and only text added outside the status and recent-review blocks leaves
/// the head covered. A walkthrough whose range ends at an older commit covers nothing even
/// though the commit markers in its free regions still name the head: those regions are the
/// bot's prose and are not read.
#[test]
fn review_gate_treats_a_unit_tests_walkthrough_with_a_notice_or_additions_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-clean-walkthrough-unit-tests.md"),
    )
    .unwrap();
    let clean = "No actionable comments were generated in the recent review.";
    let stack_end = "<!-- review_stack_entry_end -->\n";
    let notice = |kind: &str, payload: &str| {
        text.replacen(
            stack_end,
            &format!(
                "{stack_end}<!-- This is an auto-generated comment: {kind} by coderabbit.ai -->\n\n{payload}\n\n<!-- end of auto-generated comment: {kind} by coderabbit.ai -->\n"
            ),
            1,
        )
    };
    // (what was changed, the body, whether it is a claim, whether the head is still covered)
    let cases = [
        (
            "a rate-limit notice",
            notice(
                "rate limited",
                "> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 17 minutes.**",
            ),
            true,
            false,
        ),
        (
            "an in-progress notice",
            notice(
                "review in progress",
                "> [!NOTE]\n> ## Currently processing new changes in this PR. This may take a few minutes, please wait...",
            ),
            true,
            false,
        ),
        (
            "no no-actionable line",
            text.replacen(&format!("{clean}\n"), "", 1),
            true,
            false,
        ),
        (
            "findings in place of the clean line",
            text.replacen(clean, "Actionable comments posted: 1", 1),
            true,
            false,
        ),
        (
            "a finding in its fold title",
            text.replacen(
                "Generate unit tests</strong>",
                "Generate unit tests: P1 drops the last row</strong>",
                1,
            ),
            true,
            true,
        ),
        (
            "a finding appended",
            format!("{text}\nP1: this drops the last row\n"),
            true,
            true,
        ),
        (
            "a range that ends at an older commit",
            text.replacen(
                &format!(" and {UNIT_TESTS_WALKTHROUGH_HEAD}."),
                " and eb7fa388b1685edcb70514be82f072d7d6525819.",
                1,
            ),
            false,
            false,
        ),
    ];
    for (case, body, claim, covers) in cases {
        assert_ne!(body, text, "{case}: the fixture edit did not apply");
        let (code, out) = run_gate_on_comment(
            "cr-unit-tests-walkthrough-claim",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            UNIT_TESTS_WALKTHROUGH_HEAD,
        );
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert_eq!(
            out.contains("carry no disposition"),
            claim,
            "the walkthrough with {case}: claim must be {claim}.\n{out}"
        );
        assert_eq!(
            out.contains("HEAD COVERED"),
            covers,
            "the walkthrough with {case}: head covered must be {covers}.\n{out}"
        );
    }
}

/// The head the range quoted in the review-limit notice fixture ends at.
const LIMIT_NOTICE_HEAD: &str = "7e1f3a5c9b2d4f6081a3c5e7092b4d6f8a0c2e4b";

/// CodeRabbit's "Review limit reached" notice as posted on #1740 (2026-11-07), whose folds
/// open with a `<br>` line. It says no review ran: it needs no disposition, and it covers no
/// head although the range it quotes ends at the head.
///
/// No notice shape listed a `<br>` line, so the gate counted this notice as an unanswered
/// finding.
#[test]
fn review_gate_reads_a_coderabbit_review_limit_notice_with_br_lines() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-limit-notice-br",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-review-limit-notice-br.md"),
        LIMIT_NOTICE_HEAD,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a notice saying no review ran is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice saying no review ran covers no head.\n{out}"
    );
}

/// The same notice with a finding where a `<br>` line was, or appended, is a claim.
#[test]
fn review_gate_treats_a_review_limit_notice_with_br_lines_and_additions_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-review-limit-notice-br.md"),
    )
    .unwrap();
    let cases = [
        (
            "a finding in place of a <br> line",
            text.replacen("> <br>", "> P1: this drops the last row", 1),
        ),
        (
            "a finding appended",
            format!("{text}\nP1: this drops the last row\n"),
        ),
    ];
    for (case, body) in cases {
        assert_ne!(body, text, "{case}: the fixture edit did not apply");
        let (code, out) = run_gate_on_comment(
            "cr-limit-notice-br-claim",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            LIMIT_NOTICE_HEAD,
        );
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the notice with {case} is a claim.\n{out}"
        );
    }
}

/// CodeRabbit's "Review limit reached" notice as posted on #2716 (2026-12-18), which carries an
/// Autofix box and, after its tips block, a "CodeRabbit Verify" billing block between
/// `<!-- verify_invitation_start -->` and `<!-- verify_invitation_end -->`. It says no review
/// ran: it needs no disposition, and it covers no head although the range it quotes ends at
/// the head.
///
/// No region accounted for the Verify block, so the gate counted this notice as an
/// unanswered finding (#2719).
#[test]
fn review_gate_reads_a_coderabbit_review_limit_notice_with_a_verify_block() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-limit-notice-verify",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-review-limit-notice-verify.md"),
        LIMIT_NOTICE_HEAD,
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a notice saying no review ran is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice saying no review ran covers no head.\n{out}"
    );
}

/// The same notice with text added inside its Verify or Autofix block, between its blocks or
/// after them, is a claim: only the two delimited regions are read past, line by line.
#[test]
fn review_gate_treats_a_review_limit_notice_with_a_verify_block_and_additions_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-review-limit-notice-verify.md"),
    )
    .unwrap();
    let finding = "P1: this drops the last row";
    let cases = [
        (
            "a finding inside the Verify block",
            text.replacen(
                "### CodeRabbit Verify",
                &format!("### CodeRabbit Verify\n{finding}"),
                1,
            ),
        ),
        (
            "a finding inside the Autofix block",
            text.replacen(
                "<!-- autopilot:end -->",
                &format!("{finding}\n<!-- autopilot:end -->"),
                1,
            ),
        ),
        (
            "a finding between the tips and Verify blocks",
            text.replacen(
                "<!-- verify_invitation_start -->",
                &format!("{finding}\n\n<!-- verify_invitation_start -->"),
                1,
            ),
        ),
        (
            "a finding appended after the Verify block",
            format!("{text}\n{finding}\n"),
        ),
    ];
    for (case, body) in cases {
        assert_ne!(body, text, "{case}: the fixture edit did not apply");
        let (code, out) = run_gate_on_comment(
            "cr-limit-notice-verify-claim",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            LIMIT_NOTICE_HEAD,
        );
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the notice with {case} is a claim.\n{out}"
        );
    }
}

/// CodeRabbit's rate-limit notice as posted on #3037 and its summary comment as posted on #3030
/// (2026-12-26). The notice holds its Verify block in a fold. The summary comment holds that
/// fold, a badge link in place of the Merge Risk summary line, and a security architecture
/// review. Neither reports a finding, and each was counted as an unanswered one.
#[test]
fn review_gate_reads_a_verify_fold_a_risk_badge_and_an_architecture_review() {
    require_jq();
    let read = |name: &str| {
        std::fs::read_to_string(repo_root().join("tests/fixtures/review-gate").join(name)).unwrap()
    };
    let notice = read("cr-review-limit-notice-verify-fold.md");
    let walkthrough = read("cr-clean-walkthrough-architecture.md");
    let finding = "P1: this drops the last row";
    // (what the body is, the body, the head, whether it is a claim, whether the head is covered)
    let cases = [
        ("the notice", notice.clone(), LIMIT_NOTICE_HEAD, false, false),
        (
            "the notice with a finding in its Verify fold",
            notice.replacen("<!-- verify-organization-approval -->", finding, 1),
            LIMIT_NOTICE_HEAD,
            true,
            false,
        ),
        (
            "the walkthrough",
            walkthrough.clone(),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            false,
            true,
        ),
        (
            "the walkthrough whose architecture review counts a risk",
            walkthrough.replacen(
                "new=0 open=0 worst=none",
                "new=1 open=1 worst=high",
                1,
            ),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
        (
            "the walkthrough with a second architecture review",
            walkthrough.replacen(
                "<!-- architecture_review_start -->",
                &format!("<!-- architecture_review_start -->\n{finding}\n<!-- architecture_review_end -->\n<!-- architecture_review_start -->"),
                1,
            ),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
        (
            "the walkthrough with a second count of architecture risks",
            walkthrough.replacen(
                "<!-- architecture_review_start -->",
                "<!-- architecture_review_start -->\n<!-- security_architecture_risks new=1 open=1 worst=high partial=0 -->",
                1,
            ),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
        (
            "the walkthrough whose architecture title is inside the review",
            walkthrough
                .replacen("<!-- architecture_review_start -->", "", 1)
                .replacen(
                    "<summary><strong>Security architecture risk:",
                    "<!-- architecture_review_start -->\n<summary><strong>Security architecture risk:",
                    1,
                ),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
        (
            "the walkthrough whose architecture risk is not Minimal",
            walkthrough.replacen("</picture> Minimal</strong>", "</picture> High</strong>", 1),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
        (
            "the walkthrough whose Merge Risk badge is not Minimal",
            walkthrough.replacen("Minimal merge risk", "High merge risk", 1),
            UNIT_TESTS_WALKTHROUGH_HEAD,
            true,
            true,
        ),
    ];
    for (case, body, head, claim, covered) in cases {
        let (code, out) = run_gate_on_comment(
            "cr-verify-fold-architecture",
            "coderabbitai",
            "Bot",
            &serde_json::to_string(&body).unwrap(),
            head,
        );
        assert_eq!(out.contains("carry no disposition"), claim, "{case}\n{out}");
        assert_eq!(out.contains("HEAD COVERED"), covered, "{case}\n{out}");
        assert_eq!(code, Some(i32::from(claim || !covered)), "{case}\n{out}");
    }
}

/// CodeRabbit's "Review skipped" notice as posted on #1741 (2026-11-07), whose retry box
/// reads "Trigger review" with no icon in front. It says no review ran: it needs no
/// disposition and covers no head. With a finding where the box's label was, it is a claim.
///
/// The only box shape listed had the icon, so the gate counted this notice as an unanswered
/// finding.
#[test]
fn review_gate_reads_a_coderabbit_review_skipped_notice_with_a_plain_trigger_box() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-skipped-notice",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-review-skipped-notice.md"),
        "deadbeef",
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a notice saying no review ran is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice saying no review ran covers no head.\n{out}"
    );

    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-review-skipped-notice.md"),
    )
    .unwrap();
    let body = text.replacen("--> Trigger review", "--> P1: this drops the last row", 1);
    assert_ne!(body, text, "the fixture edit did not apply");
    let (code, out) = run_gate_on_comment(
        "cr-skipped-notice-claim",
        "coderabbitai",
        "Bot",
        &serde_json::to_string(&body).unwrap(),
        "deadbeef",
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("carry no disposition"),
        "the notice with a finding where the box's label was is a claim.\n{out}"
    );
}

/// CodeRabbit's notices as posted on 2027-01-01, outside the blockquote: "Review skipped",
/// "Draft PR not reviewed" and "Review limit reached" (#3306). Each says no review ran: it
/// needs no disposition and covers no head. With a finding appended, or from another account,
/// it is a claim.
///
/// The gate listed only the blockquoted shape, so it counted each as an unanswered finding.
#[test]
fn review_gate_reads_coderabbit_notices_without_a_blockquote() {
    require_jq();
    for (id, fixture) in [
        ("plain-skipped", "cr-review-skipped-notice-unquoted.md"),
        ("plain-draft", "cr-draft-notice.md"),
        ("plain-limit", "cr-review-limit-notice-unquoted.md"),
    ] {
        let (code, out) = run_gate_on_comment(
            id,
            "coderabbitai",
            "Bot",
            &review_gate_fixture(fixture),
            "deadbeef",
        );
        assert!(
            !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
            "{fixture}: a notice saying no review ran is not a finding.\n{out}"
        );
        assert_eq!(code, Some(1), "{fixture}\n{out}");
        assert!(
            out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
            "{fixture}: a notice saying no review ran covers no head.\n{out}"
        );

        let text =
            std::fs::read_to_string(repo_root().join("tests/fixtures/review-gate").join(fixture))
                .unwrap();
        let appended = format!("{text}\nP1: this drops the last row\n");
        for (account, kind, body) in [
            ("coderabbitai", "Bot", &appended),
            ("someone", "User", &text),
        ] {
            let (code, out) = run_gate_on_comment(
                &format!("{id}-claim-{account}"),
                account,
                kind,
                &serde_json::to_string(body).unwrap(),
                "deadbeef",
            );
            assert_eq!(code, Some(1), "{fixture} {account}\n{out}");
            assert!(
                out.contains("carry no disposition"),
                "{fixture} from {account} is a claim.\n{out}"
            );
        }
    }
}

/// The usage-limit notice Codex posted on #1740 (2026-11-08): its second line links
/// chatgpt.com/settings/code-review. It says no review ran: it needs no disposition and
/// covers no head. With a finding appended, it is a claim.
///
/// The listed second line linked chatgpt.com/codex/cloud/settings/code-review, so the gate
/// counted this notice as an unanswered finding.
#[test]
fn review_gate_reads_a_codex_usage_limit_notice_with_the_settings_link() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "codex-limit-settings",
        "chatgpt-codex-connector",
        "Bot",
        &review_gate_fixture("codex-limit-notice-settings.md"),
        "deadbeef",
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a notice saying no review ran is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a notice saying no review ran covers no head.\n{out}"
    );

    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/codex-limit-notice-settings.md"),
    )
    .unwrap();
    let body = format!("{text}P1: this drops the last row\n");
    let (code, out) = run_gate_on_comment(
        "codex-limit-settings-claim",
        "chatgpt-codex-connector",
        "Bot",
        &serde_json::to_string(&body).unwrap(),
        "deadbeef",
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("carry no disposition"),
        "the notice with a finding appended is a claim.\n{out}"
    );
}

/// CodeRabbit's reply "Review finished." under "Action performed", in the layout it has
/// posted since the folds gained <dl><dd> wrappers (#1392), needs no disposition and covers
/// no head.
#[test]
fn review_gate_treats_a_coderabbit_review_finished_reply_as_neither_a_finding_nor_coverage() {
    require_jq();
    let (code, out) = run_gate_on_comment(
        "cr-finished",
        "coderabbitai",
        "Bot",
        &review_gate_fixture("cr-review-finished-reply.md"),
        "deadbeef",
    );
    assert!(
        !out.contains("carry no disposition") && !out.contains("UNANSWERED"),
        "a reply saying the review finished is not a finding.\n{out}"
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("UNREVIEWED HEAD") && !out.contains("HEAD COVERED"),
        "a reply that names no commit covers no head.\n{out}"
    );
}

/// The reply with text added, or from another account, is a claim.
#[test]
fn review_gate_treats_the_review_finished_reply_with_additions_or_from_a_human_as_a_claim() {
    require_jq();
    let text = std::fs::read_to_string(
        repo_root().join("tests/fixtures/review-gate/cr-review-finished-reply.md"),
    )
    .unwrap();
    let appended =
        serde_json::to_string(&format!("{text}\nP1: this drops the last row\n")).unwrap();
    for (case, login, typename, body) in [
        ("a finding appended", "coderabbitai", "Bot", appended),
        (
            "a human as the author",
            "helpful-human",
            "User",
            review_gate_fixture("cr-review-finished-reply.md"),
        ),
    ] {
        let (code, out) =
            run_gate_on_comment("cr-finished-claim", login, typename, &body, "deadbeef");
        assert_eq!(code, Some(1), "{case}\n{out}");
        assert!(
            out.contains("carry no disposition"),
            "the reply with {case} is a claim.\n{out}"
        );
    }
}
