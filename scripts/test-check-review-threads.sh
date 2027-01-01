#!/bin/bash
# Tests for check-review-threads.sh — one case per fail-open hole the gate has had.
#
# Every case here was written against the UNFIXED script and observed FAILING first.
# A test that has never been red proves nothing (see .claude/skills/pr-workflow).
#
# The seven holes were found by Codex review on dolphin-labs#5, which runs a port of
# this same gate; the fixes and these cases came back here. Re-verified against this
# repo's own pre-fix script: 7 red, then 15 green.
#
# Usage: test-check-review-threads.sh [path-to-check-review-threads.sh]
set -uo pipefail
GATE=${1:-"$(dirname "$0")/check-review-threads.sh"}
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
pass=0; fail=0

# $1 name, $2 fixture json, $3 expected exit code, $4 and $5 substrings expected in output
run_case() {
  local name=$1 json=$2 want_rc=$3 want_txt=${4:-} want_txt2=${5:-} unwanted=${6:-}
  printf '%s' "$json" > "$TMP/f.json"
  local out rc
  out=$(bash "$GATE" --from-file "$TMP/f.json" 2>&1); rc=$?
  if [ "$rc" = "$want_rc" ] && { [ -z "$want_txt" ] || grep -qF "$want_txt" <<<"$out"; } \
     && { [ -z "$want_txt2" ] || grep -qF "$want_txt2" <<<"$out"; } \
     && { [ -z "$unwanted" ] || ! grep -qF "$unwanted" <<<"$out"; }; then
    echo "  PASS  $name"; pass=$((pass+1))
  else
    echo "  FAIL  $name (rc=$rc want=$want_rc)"
    sed 's/^/          /' <<<"$out" | head -4
    fail=$((fail+1))
  fi
}

# Every case runs under the full ruleset, head coverage included (finding 29 closed the
# skip for a PR with no review objects). The builders for cases about dispositions put
# the head on a covered commit: a stranger's APPROVED review of deadbeef, spliced in front
# of the reviews the case supplies. A non-array passes through untouched so the
# validation cases still reach the parser with it. Cases about coverage use wrap5-8.
COVER='{"author":{"login":"reviewer"},"state":"APPROVED","submittedAt":"2025-12-31T00:00:00Z","body":"","commit":{"oid":"deadbeef"}}'
covered() { if jq -e 'type == "array"' >/dev/null 2>&1 <<<"${1:-[]}"; then jq -c --argjson c "$COVER" '[$c] + .' <<<"${1:-[]}"; else printf '%s' "$1"; fi; }
wrap() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":%s},"reviews":{"nodes":%s}}}}}' "$1" "$(covered "${2:-[]}")"; }

echo "== finding 1: a missing/nonexistent PR must not read as 'no threads' =="
run_case "null pullRequest blocks" \
  '{"data":{"repository":{"pullRequest":null}}}' 2 "BLOCKED"

echo "== finding 3: isResolved must be a real boolean =="
run_case "isResolved null blocks" \
  "$(wrap '[{"isResolved":null,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this crashes"}]}}]')" \
  2 "BLOCKED"
run_case "isResolved string blocks" \
  "$(wrap '[{"isResolved":"true","comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this crashes"}]}}]')" \
  2 "BLOCKED"

echo "== finding 2: RED-VERIFIED needs an actual test name =="
run_case "bare RED-VERIFIED: blocks" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this crashes on empty input"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"RED-VERIFIED:"}]}}]')" \
  1 "BLOCKED"
run_case "RED-VERIFIED with test name clears" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this crashes on empty input"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"RED-VERIFIED: recommendation.test.ts"}]}}]')" \
  0 "CLEAR"

echo "== findings 0 + 5: every resolved thread needs an explicit disposition =="
run_case "defect wording the old regex missed still blocks" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this drops the final game from the schedule"}]}}]')" \
  1 "BLOCKED"
run_case "resolved with no reply at all blocks" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"rename this variable"}]}}]')" \
  1 "BLOCKED"
run_case "documented disagreement is a valid disposition" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this is broken and crashes"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"DISAGREE: the guard above already rejects that input"}]}}]')" \
  0 "CLEAR"
run_case "non-defect disposition clears" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"rename this variable"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"NOT-A-DEFECT: renamed in 1a2b3c4"}]}}]')" \
  0 "CLEAR"

echo "== finding 4: PR-level review bodies must be adjudicated =="
run_case "undisposed review body blocks" \
  "$(wrap '[]' '[{"author":{"login":"chatgpt-codex-connector"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: this silently drops events"}]')" \
  1 "BLOCKED"
run_case "disposed review body clears" \
  "$(wrap '[]' '[{"author":{"login":"chatgpt-codex-connector"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: this silently drops events"},{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"DISAGREE: the guard above already rejects that input"}]')" \
  0 "CLEAR"
run_case "empty review body needs no disposition" \
  "$(wrap '[]' '[{"author":{"login":"someone"},"state":"APPROVED","body":""}]')" \
  0 "CLEAR"

echo "== finding 8: a reply ASKING for proof is not a disposition =="
# "Please add RED-VERIFIED: <test>" contains the marker followed by non-whitespace, so an
# unanchored substring test counted the person DEMANDING evidence as the one supplying it.
run_case "reply requesting proof blocks" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this corrupts the output"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"Please add RED-VERIFIED: test-name before resolving this."}]}}]')" \
  1 "BLOCKED"
run_case "disposition buried after prose blocks" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this corrupts the output"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"we talked about this and\nNOT-A-DEFECT: it is fine"}]}}]')" \
  1 "BLOCKED"
run_case "disposition opening the reply clears" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this corrupts the output"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"NOT-A-DEFECT: renamed only, no behaviour change"}]}}]')" \
  0 "CLEAR"

echo "== finding 9: an answer must be NEWER than the claim it answers =="
# One disposition used to zero the whole count, so a review body posted AFTER it was
# silently treated as answered.
run_case "claim posted after the disposition blocks" \
  "$(wrap '[]' '[{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"DISAGREE: answered the first round"},{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-05T00:00:00Z","body":"P1: new finding nobody has answered"}]')" \
  1 "BLOCKED"
run_case "two claims, one late disposition clears both" \
  "$(wrap '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: first finding"},{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"P2: second finding"},{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-03T00:00:00Z","body":"RED-VERIFIED: covers both, tests/foo.rs"}]')" \
  0 "CLEAR"

echo "== finding 10: review data must be validated like thread data =="
run_case "reviews.nodes as an object exits 2" \
  "$(wrap '[]' '{"malformed":true}')" 2 "BLOCKED"
run_case "reviews.nodes as a string exits 2" \
  "$(wrap '[]' '"nonsense"')" 2 "BLOCKED"
run_case "review body of the wrong type exits 2" \
  "$(wrap '[]' '[{"author":{"login":"x"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":42}]')" \
  2 "BLOCKED"
run_case "non-empty review body with no timestamp exits 2" \
  "$(wrap '[]' '[{"author":{"login":"x"},"state":"COMMENTED","body":"P1: this drops events"}]')" \
  2 "BLOCKED"

echo "== finding 11: PR-level claims answer to the same vocabulary as inline ones =="
# A bare "REVIEW-ACK: read" used to clear a PR-level defect claim that, posted inline,
# would have demanded a real disposition. Same finding, two standards.
run_case "PR-level claim + bare ack blocks" \
  "$(wrap '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: this silently drops the last record"},{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"REVIEW-ACK: read"}]')" \
  1 "BLOCKED"

echo "== finding 6: a disposition past the first comment page must be seen =="
long=$(python3 -c '
import json
n=[{"author":{"login":"bot"},"path":"a.ts","line":1,"body":"this leaks memory"}]
n+=[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"chatter %d"%i} for i in range(120)]
n+=[{"author":{"login":"y"},"path":"a.ts","line":1,"body":"RED-VERIFIED: leak.test.ts"}]
print(json.dumps([{"isResolved":True,"comments":{"nodes":n,"totalCount":len(n)}}]))')
run_case "RED-VERIFIED after 100+ comments is found" "$(wrap "$long")" 0 "CLEAR"

echo "== finding 14: ordinary chatter after a disposition must NOT re-block =="
# A positional "the disposition must be last" rule was tried and withdrawn: it could not
# tell a new defect claim from "Thanks, confirmed", so it blocked adjudicated threads.
run_case "reviewer confirmation after a disposition clears" \
  "$(wrap '[{"isResolved":true,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"this drops a record"},{"author":{"login":"y"},"path":"a.ts","line":1,"body":"RED-VERIFIED: a.test.ts"},{"author":{"login":"x"},"path":"a.ts","line":1,"body":"Thanks, confirmed."}]}}]')" \
  0 "CLEAR"

echo "== finding 13: findings in top-level PR comments count too =="
wrap3() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","reviewThreads":{"nodes":%s},"reviews":{"nodes":%s},"comments":{"nodes":%s}}}}}' "$1" "$(covered "${2:-[]}")" "${3:-[]}"; }
run_case "undisposed top-level PR comment blocks" \
  "$(wrap3 '[]' '[]' '[{"author":{"login":"codex"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"P1: this silently drops the last row"}]')" \
  1 "BLOCKED"
run_case "disposed top-level PR comment clears" \
  "$(wrap3 '[]' '[]' '[{"author":{"login":"codex"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"P1: this silently drops the last row"},{"author":{"login":"me"},"createdAt":"2026-01-02T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","body":"DISAGREE: the guard above rejects that input"}]')" \
  0 "CLEAR"
run_case "a PR comment can answer a review body" \
  "$(wrap3 '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: drops a row"}]' '[{"author":{"login":"me"},"createdAt":"2026-01-02T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","body":"RED-VERIFIED: row.test.ts"}]')" \
  0 "CLEAR"
run_case "malformed PR comment data exits 2" \
  "$(wrap3 '[]' '[]' '"nonsense"')" 2 "BLOCKED"

echo "== finding 15: only real claimants raise PR-level claims =="
wrap4() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"%s"},"headRefOid":"deadbeef","reviewThreads":{"nodes":%s},"reviews":{"nodes":%s},"comments":{"nodes":%s}}}}}' "$1" "$2" "$(covered "${3:-[]}")" "${4:-[]}"; }
# The command this skill documents — posted by the PR author — is not a finding.
run_case "author's own @codex review comment does not block" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"me","__typename":"User"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"@codex review"}]')" \
  0 "CLEAR"
run_case "deploy bot notification does not block" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"vercel","__typename":"Bot"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"Deployment ready at https://preview.example"}]')" \
  0 "CLEAR"
run_case "a human finding in a top-level comment still blocks" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"reviewer","__typename":"User"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"P1: this drops the last row"}]')" \
  1 "BLOCKED"
run_case "a reviewing bot's top-level comment still blocks" \
  "$(wrap4 me '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":""}]' '[{"author":{"login":"codex","__typename":"Bot"},"createdAt":"2026-01-02T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","body":"P1: this drops the last row"}]')" \
  1 "BLOCKED"
run_case "a bot REVIEW body still blocks" \
  "$(wrap4 me '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: this drops the last row"}]' '[]')" \
  1 "BLOCKED"

echo "== finding 16: the head commit must actually have been reviewed =="
wrap5() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"%s","reviewThreads":{"nodes":[]},"reviews":{"nodes":%s},"comments":{"nodes":[]}}}}}' "$1" "$2"; }
run_case "reviews exist but none cover the head blocks" \
  "$(wrap5 deadbeef '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"0ldc0mm1t"}}]')" \
  1 "UNREVIEWED HEAD"
run_case "a review covering the head clears" \
  "$(wrap5 deadbeef '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]')" \
  0 "CLEAR"
# Flipped by finding 29: this case expected CLEAR, which was the fail-open itself.
run_case "no reviews at all is an unreviewed head, not a clear one (was CLEAR)" \
  "$(wrap5 deadbeef '[]')" 1 "UNREVIEWED HEAD"

echo "== finding 17: authorship does not decide what is a finding =="
run_case "author's own defect report is claimable" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"me","__typename":"User"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"P1: this drops records"}]')" \
  1 "BLOCKED"
run_case "a standalone bot finding with no review history is claimable" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"codex","__typename":"Bot"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"P1: this drops the last row"}]')" \
  1 "BLOCKED"
run_case "an APPROVED review body is not a finding" \
  "$(wrap4 me '[]' '[{"author":{"login":"reviewer"},"state":"APPROVED","submittedAt":"2026-01-01T00:00:00Z","body":"LGTM, nice work"}]' '[]')" \
  0 "CLEAR"
run_case "a COMMENTED review body still is" \
  "$(wrap4 me '[]' '[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"LGTM, nice work"}]' '[]')" \
  1 "BLOCKED"
run_case "a bare @codex trigger is not a finding" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"anyone","__typename":"User"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"@codex review"}]')" \
  0 "CLEAR"
run_case "a finding that merely mentions @codex still blocks" \
  "$(wrap4 me '[]' '[]' '[{"author":{"login":"anyone","__typename":"User"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z","body":"@codex review this: P1 it drops rows"}]')" \
  1 "BLOCKED"

echo "== finding 18: the author reviewing their own push is not coverage =="
run_case "only the author reviewed the head" \
  "$(wrap5 deadbeef '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"0ldc0mm1t"}},{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"NOT-A-DEFECT: fixed","commit":{"oid":"deadbeef"}}]')" \
  1 "UNREVIEWED HEAD"
run_case "someone else reviewed the head" \
  "$(wrap5 deadbeef '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]')" \
  0 "CLEAR"

echo "== finding 19: a reviewer with nothing to say posts no review object =="
# Codex answers "Didn't find any major issues" as a plain comment; CodeRabbit's full
# review with no comments replies "Full review finished." and creates no review. A head
# that no bot has anything to say about must not sit BLOCKED forever: a bot's no-findings
# result that names the head, dated AFTER the head ARRIVED at GitHub, covers it (finding
# 26 below has the CodeRabbit side). Arrival is the creation of the head's first check
# suite, not the commit's own date: a commit made locally before an older head's verdict
# and pushed afterwards carries a committedDate that predates that verdict (codex on
# #873). The verdict must be the whole comment, in the shape the bot actually posts (the
# builders below copy live comments): a body carrying the phrase plus finding text is a
# finding, claimable and not coverage.
wrap6() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"},{"createdAt":"2026-01-02T00:31:00Z"}]}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"0ldc0mm1t"}}]},"comments":{"nodes":%s},"recheck":{"comments":{"nodes":%s}}}}}}' "$1" "${2:-$1}"; }
# One top-level PR comment as GraphQL returns it: login, __typename, createdAt, a body
# that is already a JSON string literal, and updatedAt ($5, defaulting to createdAt as
# GitHub does for a comment nobody has edited).
cmt() { printf '{"author":{"login":"%s","__typename":"%s"},"createdAt":"%s","updatedAt":"%s","body":%s}' "$1" "$2" "$3" "${5:-$3}" "$4"; }
# Every payload carries the gate's SECOND read of the comments under `recheck` — what
# fetch_payload fetches after all paging, and compares against the first read (finding 31).
# The builders default it to the first read: a fixture models a run in which nothing changed,
# unless the case is about something that did.
#
# wrap9 is the wrap6 head with a review object already on it, for cases about whether a
# comment needs a disposition rather than about what covers the head.
wrap9() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-03T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]}}}}}}' "$1" "${2:-$1}"; }
# Codex's no-findings comment as posted: the phrase with sign-off $1, the reviewed commit
# $2, and the folded About Codex block. Emits a JSON string literal.
codex_body() { jq -n --arg s "$1" --arg sha "$2" '"Codex Review: Didn\u0027t find any major issues.\($s)\n\n**Reviewed commit:** `\($sha)`\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\".\n\nIf Codex has suggestions, it will comment; otherwise it will react with 👍.\n\n\n\n\nCodex can also answer questions or update the PR. Try commenting \"@codex address that feedback\".\n            \n</details>"'; }
# CodeRabbit's command acknowledgement as posted, folding $1 under "Action performed".
cr_body() { jq -n --arg t "$1" '"<!-- This is an auto-generated reply by CodeRabbit -->\n<!-- CodeRabbit review command invocation: 8fd6df2f-253d-45d8-a76b-9078ed862337 -->\n<details>\n<summary>✅ Action performed</summary>\n\n\($t)\n\n</details>"'; }
CODEX=chatgpt-codex-connector
CR_NOTE=$'Review finished.\n\n> Note: CodeRabbit is an incremental review system and does not re-review already reviewed commits. This command is applicable only when automatic reviews are paused.'
run_case "a codex no-findings comment after the head arrived covers it" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")]")" \
  0 "HEAD COVERED"
# The two CodeRabbit replies are notices: exempt from dispositions, never coverage. They
# used to cover the head when they answered a request posted after arrival; finding 26
# withdraws that rule, so both expect UNREVIEWED HEAD.
run_case "a coderabbit full-review-finished reply is not coverage, even after a request" \
  "$(wrap6 "[$(cmt me User 2026-01-02T00:40:00Z '"@coderabbitai full review"'),$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body 'Full review finished.')")]")" \
  1 "UNREVIEWED HEAD" "the head commit has not been reviewed"
run_case "a coderabbit review-finished reply with its note is not coverage either" \
  "$(wrap6 "[$(cmt me User 2026-01-02T00:40:00Z '"@coderabbitai review"'),$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body "$CR_NOTE")")]")" \
  1 "UNREVIEWED HEAD" "the head commit has not been reviewed"
run_case "a coderabbit reply with its note needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body "$CR_NOTE")")")" \
  0 "CLEAR"
run_case "a verdict dated after the commit but before the head arrived is not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T00:10:00Z "$(codex_body '' deadbeef)")]")" \
  1 "UNREVIEWED HEAD"
run_case "the author saying no findings is not coverage" \
  "$(wrap6 "[$(cmt me User 2026-01-02T01:00:00Z "$(codex_body '' deadbeef)")]")" \
  1 "UNREVIEWED HEAD"
run_case "a verdict cannot cover a head that has no check suite (arrival unknown)" \
  "$(printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[]}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"0ldc0mm1t"}}]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]}}}}}}' "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body '' deadbeef)")" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body '' deadbeef)")")" \
  1 "UNREVIEWED HEAD"
run_case "a no-findings verdict is not a finding that needs a disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body '' deadbeef)")")" \
  0 "CLEAR"
run_case "the verdict phrase beside finding text is a finding, not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body $'\n\nOne thing though: the lease is dropped before the rename, which races the pruner.' deadbeef)")]")" \
  1 "carry no disposition"
run_case "a coderabbit ack with extra review text is a finding, not coverage" \
  "$(wrap6 "[$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body $'Full review finished.\n\nActionable comments posted: 1\n\nThe stall gate is never armed.')")]")" \
  1 "carry no disposition"

echo "== finding 21: a verdict is a fixed shape, not a phrase with an open tail =="
# "[^\n]{0,40}" after the Codex phrase accepted a P1 on the same line as a verdict, and a
# one-line phrase with no reviewed-commit line, which Codex never posts. The sign-off is
# now one of an enumerated list; the reviewed-commit line is required; and only the About
# Codex details block is stripped, since any other details block is where findings fold.
for signoff in ' :rocket:' ' Keep it up!' " You're on a roll." ' Breezy!'; do
  run_case "the codex sign-off '$signoff' is a verdict" \
    "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body "$signoff" deadbeef)")]")" \
    0 "HEAD COVERED"
done
run_case "the codex phrase with a P1 on the same line is not a verdict" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z '"Codex Review: Didn'"'"'t find any major issues. P1: drops data"')]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the codex phrase alone, without the reviewed-commit line, is not a verdict" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z '"Codex Review: Didn'"'"'t find any major issues."')]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a P1 on the codex phrase line, in the posted shape, is claimable, not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' P1: drops data' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a details block other than About Codex is not stripped" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body $'\n\n<details><summary>Findings</summary>\nP1: drops data\n</details>' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"

echo "== finding 22: only a listed review bot can issue a verdict =="
# The verdict words from anyone but the Bot account of a listed reviewer are an ordinary
# comment: claimable like any other, and never coverage. Both fixtures name the head in
# the reviewed-commit line, so only the author decides the outcome.
run_case "a human posting the codex verdict is claimable, not coverage" \
  "$(wrap6 "[$(cmt helpful-human User 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "an unlisted bot posting the codex verdict is claimable, not coverage" \
  "$(wrap6 "[$(cmt some-other-bot Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"

echo "== finding 23: a codex verdict is bound to the commit it names, not merely dated =="
# A review of the OLD head that finishes after the new one arrives is dated after arrival
# too. Codex names the commit it reviewed, so that sha must be a prefix of the head.
run_case "a codex verdict naming an older commit is not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' abc123def4)")]")" \
  1 "UNREVIEWED HEAD"
# Guard, green before and after: a verdict for an older commit is still a verdict, and a
# head covered by a review object does not go BLOCKED over an undisposed stale verdict.
run_case "a codex verdict naming an older commit needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' abc123def4)")")" \
  0 "CLEAR"

echo "== finding 24: a trigger is a documented bot command, nothing else =="
# TRIGGER_RE accepted any mention plus up to two words, so "@me drops records" was exempt
# from claimable and the gate reported CLEAR with nothing answered.
run_case "a mention plus two words is a claim, not a trigger" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@me drops records"')]")" \
  1 "BLOCKED" "carry no disposition"
run_case "a listed bot's mention with a non-command is a claim" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@codex drops records"')]")" \
  1 "BLOCKED" "carry no disposition"
# Guards, green before and after: the documented commands stay exempt, in any case,
# because GitHub logins are case-insensitive.
run_case "@coderabbitai full review is a trigger, not a finding" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@coderabbitai full review"')]")" \
  0 "CLEAR"
run_case "@coderabbitai resume is a trigger, not a finding" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@coderabbitai resume"')]")" \
  0 "CLEAR"
run_case "@codex security review is a trigger, not a finding" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@codex security review"')]")" \
  0 "CLEAR"
run_case "a trigger in another case is still a trigger" \
  "$(wrap4 me '[]' '[]' "[$(cmt anyone User 2026-01-01T00:00:00Z '"@CodeRabbitAI review"')]")" \
  0 "CLEAR"

echo "== finding 25: only CodeRabbit's known note is stripped before the shape check =="
# Every line starting with ">" was dropped before the whole-comment check, so a bot that
# quoted its finding, "> P1: this drops records", had posted a verdict and covered the head.
run_case "a codex verdict quoting a finding is claimable, not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body $'\n\n> P1: this drops records' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a coderabbit reply quoting a finding is claimable" \
  "$(wrap6 "[$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body $'Full review finished.\n\n> P1: this drops records')")]")" \
  1 "carry no disposition"
# The live note shape stays exempt: "a coderabbit reply with its note needs no disposition".

echo "== finding 26: a CodeRabbit result is bound to the head by the commit it names =="
# CodeRabbit's reply names nothing. Binding it to the latest review request posted after
# arrival was timestamp ordering: a review of the OLD head that finished after a new
# request counted as that request's answer. The walkthrough comment CodeRabbit edits in
# place names the range it reviewed after a review with no comments, so that is the
# signal (bodies copied from #815 and #872), and the reply is a notice.
run_case "an old review finishing after a new request is not coverage" \
  "$(wrap6 "[$(cmt me User 2026-01-02T00:20:00Z '"@coderabbitai review"'),$(cmt me User 2026-01-02T00:40:00Z '"@coderabbitai review"'),$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_body 'Full review finished.')")]")" \
  1 "UNREVIEWED HEAD"
HEAD40=5f8a63e13cd9fdc777d23165ecd5f149fb93f848
BASE40=1aa0e96276e5500e60fc93f56d3c74298b4a2ba3
OLD40=eb7fa388b1685edcb70514be82f072d7d6525819
# wrap6 with a full-length head, which the walkthrough range names in full.
wrap7() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"%s","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"","commit":{"oid":"0ldc0mm1t"}}]},"comments":{"nodes":%s},"recheck":{"comments":{"nodes":%s}}}}}}' "$HEAD40" "$1" "${2:-$1}"; }
# CodeRabbit's walkthrough after a review that produced no comments (#815): the block
# between the recent_review markers names the range reviewed, from $1 to $2.
cr_walkthrough() { jq -n --arg from "$1" --arg to "$2" '"<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- recent_review_start -->\n\nNo actionable comments were generated in the recent review. 🎉\n\n<details>\n<summary>ℹ️ Recent review info</summary>\n\n<details>\n<summary>⚙️ Run configuration</summary>\n\n**Configuration used**: defaults\n\n**Review profile**: CHILL\n\n**Plan**: Pro Plus\n\n**Run ID**: `80692642-637e-46d1-bd3e-dea6682a1c78`\n\n</details>\n\n<details>\n<summary>📥 Commits</summary>\n\nReviewing files that changed from the base of the PR and between \($from) and \($to).\n\n</details>\n\n<details>\n<summary>📒 Files selected for processing (1)</summary>\n\n* `scripts/check-review-threads.sh`\n\n</details>\n\n</details>\n\n---\n\n\n\n<!-- recent_review_end -->\n<!-- walkthrough_start -->\n\n<details>\n<summary>📝 Walkthrough</summary>\n\n## Walkthrough\n\nThe review gate binds a CodeRabbit result to the head it names.\n\n</details>\n\n<!-- walkthrough_end -->"'; }
# The same comment while CodeRabbit is rate limited (#872): the notice quotes the range a
# review WOULD cover, and no review ran.
cr_walkthrough_limited() { jq -n --arg from "$1" --arg to "$2" '"<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 51 minutes.**\n> \n> <details>\n> <summary>View limit details</summary>\n> \n> **Limit details:** You have used the included review currently available.\n> \n> **Review configuration:**\n> \n> <details>\n> <summary>📥 Commits</summary>\n> \n> Reviewing files that changed from the base of the PR and between \($from) and \($to).\n> \n> </details>\n> \n> </details>\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n<!-- walkthrough_start -->\n\n## Walkthrough\n\nThe review gate binds a CodeRabbit result to the head it names.\n\n<!-- walkthrough_end -->"'; }
# The walkthrough is a bot comment and claimable like any other, so each case answers it.
ANSWER=$(cmt me User 2026-01-02T02:00:00Z '"NOT-A-DEFECT: the walkthrough is a summary, not a finding"')
run_case "a walkthrough whose recent review ends at the head covers it" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walkthrough "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  0 "HEAD COVERED"
# Guards, green before and after.
run_case "a walkthrough whose recent review ends at an older commit is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walkthrough "$BASE40" "$OLD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a range quoted in the rate-limit notice is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walkthrough_limited "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a walkthrough edited before the head arrived is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walkthrough "$BASE40" "$HEAD40")" 2026-01-02T00:10:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a walkthrough from an unlisted bot is not coverage" \
  "$(wrap7 "[$(cmt some-other-bot Bot 2026-01-01T00:00:00Z "$(cr_walkthrough "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"

echo "== finding 27: a verdict covers a head that has no review object at all =="
# HEAD COVERED required anyreview > 0, but a no-findings verdict has no review object, so
# a head whose only review result was a valid Codex verdict could not be reported covered.
VERDICT_CMT=$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")
run_case "a codex verdict is coverage when no review objects exist" \
  "$(printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]}}}}}}' "$VERDICT_CMT" "$VERDICT_CMT")" \
  0 "HEAD COVERED"

echo "== finding 28: a walkthrough after a review that did not run clean is not coverage =="
# The recent-review block names its range after a FAILED review too. On #853 and #792 it
# ended at the head, carried no "No actionable comments were generated" line, sat under a
# "Review failed" caution, and no review object existed on the head; the gate printed
# HEAD COVERED. The range alone proves nothing. A walkthrough now covers only when its
# recent-review block says no actionable comments were generated, the summarize marker is
# its only auto-generated-comment marker, and it carries no blockquoted heading (every
# CodeRabbit notice title is one: Review failed / skipped / limit reached, Reviews paused;
# the in-progress notice has a marker and no heading). Notice bodies copied from #853,
# #869, #874, #837 and #872; the rest of the comment is the #853 body.
NOTICE_FAILED=$'<!-- This is an auto-generated comment: failure by coderabbit.ai -->\n\n> [!CAUTION]\n> ## Review failed\n> \n> The pull request is closed.\n\n<!-- end of auto-generated comment: failure by coderabbit.ai -->\n\n'
NOTICE_LIMITED=$'<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 27 minutes.**\n> \n> <details>\n> <summary>View limit details</summary>\n> \n> **Limit details:** You’ve used the included review currently available.\n> \n> </details>\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n'
NOTICE_SKIPPED=$'<!-- This is an auto-generated comment: skip review by coderabbit.ai -->\n\n> [!IMPORTANT]\n> ## Review skipped\n> \n> Auto reviews are disabled on base/target branches other than the default branch.\n> \n> Please check the settings in the CodeRabbit UI or the `.coderabbit.yaml` file in this repository. To trigger a single review, invoke the `@coderabbitai review` command.\n\n<!-- end of auto-generated comment: skip review by coderabbit.ai -->\n\n'
NOTICE_PAUSED=$'<!-- This is an auto-generated comment: review paused by coderabbit.ai -->\n\n> [!NOTE]\n> ## Reviews paused\n> \n> It looks like this branch is under active development. To avoid overwhelming you with review comments due to an influx of new commits, CodeRabbit has automatically paused this review.\n\n<!-- end of auto-generated comment: review paused by coderabbit.ai -->\n'
NOTICE_PROGRESS=$'<!-- This is an auto-generated comment: review in progress by coderabbit.ai -->\n\n> [!NOTE]\n> Currently processing new changes in this PR. This may take a few minutes, please wait...\n\n<!-- end of auto-generated comment: review in progress by coderabbit.ai -->\n'
# A heading with no marker: not observed live, pinned so the two rules are independent.
NOTICE_HEADING_ONLY=$'\n> [!CAUTION]\n> ## Review failed\n> \n> The pull request is closed.\n\n'
# The #853 walkthrough with notice $1 above a recent-review block from $3 to $4; $2 is
# "clean" for the no-actionable line CodeRabbit adds after a review with no comments, or
# "failed" for the block as a failed review leaves it. "none" for $1 or $4 omits that part.
cr_walk() { jq -n --arg notice "$1" --arg clean "$2" --arg from "$3" --arg to "$4" '
  "<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- review_stack_entry_start -->\n\n[![Review Change Stack](https://storage.googleapis.com/coderabbit_public_assets/review-stack-in-coderabbit-ui.svg)](https://app.coderabbit.ai/change-stack/ejc3/fcvm/pull/853)\n\n<!-- review_stack_entry_end -->\n"
  + (if $notice == "none" then "" else $notice end)
  + (if $to == "none" then "" else
      "<!-- recent_review_start -->\n\n"
      + (if $clean == "clean" then "No actionable comments were generated in the recent review. 🎉\n\n" else "" end)
      + "<details>\n<summary>ℹ️ Recent review info</summary>\n\n<details>\n<summary>⚙️ Run configuration</summary>\n\n**Configuration used**: defaults\n\n**Review profile**: CHILL\n\n**Plan**: Pro Plus\n\n**Run ID**: `e2d05d3e-3f22-4137-a868-25f7f24b39df`\n\n</details>\n\n<details>\n<summary>📥 Commits</summary>\n\nReviewing files that changed from the base of the PR and between \($from) and \($to).\n\n</details>\n\n<details>\n<summary>📒 Files selected for processing (1)</summary>\n\n* `tests/test_ci_workflow_coverage.rs`\n\n</details>\n\n</details>\n\n---\n\n\n\n<!-- recent_review_end -->\n" end)
  + "<!-- walkthrough_start -->\n\n<details>\n<summary>📝 Walkthrough</summary>\n\n## Walkthrough\n\nThe CI workflow updates path classification, renamed-file handling, and fail-open gate outputs.\n\n</details>\n\n<!-- walkthrough_end -->"'; }
run_case "the #853 shape: a failed review whose range ends at the head is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_FAILED" failed "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a range line without the no-actionable line is not coverage, even with no notice" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk none failed "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a rate-limit notice beside a clean recent review at the head is not coverage (#869)" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_LIMITED" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a skipped-review notice beside a clean recent review at the head is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_SKIPPED" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a paused-reviews notice beside a clean recent review at the head is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_PAUSED" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "an in-progress notice (marker, no heading) beside a clean recent review is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_PROGRESS" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "a Review failed heading with no marker is still a notice, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_HEADING_ONLY" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
# Guards, green before and after: the live skipped and in-progress shapes carry no
# recent-review block at all, and the clean shape built here still covers.
run_case "the live skipped shape (#874), with no recent review block, is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_SKIPPED" clean "$BASE40" none)" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "the live in-progress shape (#872), with no recent review block, is not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_PROGRESS" clean "$BASE40" none)" 2026-01-02T01:00:00Z),$ANSWER]")" \
  1 "UNREVIEWED HEAD"
run_case "the #853 body with a clean recent review at the head and no notice covers" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk none clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  0 "HEAD COVERED"

echo "== finding 29: a head with no review result of any kind is unreviewed, not clear =="
# Finding 27 let a bound verdict cover a head with no review objects, but the blocking
# branch still required a review object to exist ("reviews exist, none on this commit").
# So reviews [] plus a verdict that does NOT bind (an older sha; the head's sha but dated
# before arrival; no check suite to date it against) printed neither HEAD COVERED nor
# UNREVIEWED HEAD and exited CLEAR: a PR whose only review ever was a clean pass on an
# older commit went CLEAR after a push, the race the coverage rule exists for. The head
# must be covered whether or not any review object exists, a PR with no review at all is
# an unreviewed head, and a payload that names no head cannot be judged (regression case
# below).
# The PR's own commits, which is the universe an abbreviated sha is resolved against
# (finding 37). $4 overrides it, as the whole connection: the nodes plus the totalCount
# that says how many there are (finding 39). By default the head is the only commit.
PRCOMMITS_HEAD='{"totalCount":1,"nodes":[{"commit":{"oid":"deadbeef"}}]}'
wrap8() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":%s}}}]},"prcommits":%s,"reviewThreads":{"nodes":[]},"reviews":{"nodes":[]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]}}}}}}' "$1" "${4:-$PRCOMMITS_HEAD}" "$2" "${3:-$2}"; }
SUITE='[{"createdAt":"2026-01-02T00:30:00Z"}]'
run_case "reviews [] and a codex verdict naming an older sha is an unreviewed head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' abc123def4)")")" \
  1 "UNREVIEWED HEAD" "the head commit has not been reviewed"
run_case "reviews [] and a head-sha verdict dated before arrival is an unreviewed head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:10:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD" "the head commit has not been reviewed"
run_case "reviews [] and a head-sha verdict with no check suite (arrival unknown) is an unreviewed head" \
  "$(wrap8 '[]' "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD" "the head commit has not been reviewed"
# Guard, green before and after: the bound verdict from finding 27 still covers.
run_case "reviews [] and a head-sha verdict dated after arrival still covers" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"

echo "== finding 30: Codex's review-summary comment is a notice, and a sha-bound verdict =="
# Since 2026-08-28 ~21:25Z Codex no longer posts "Didn't find any major issues" per review.
# It opens ONE comment per PR carrying <!-- codex-pull-request-review-summary --> when a
# review starts and EDITS that comment in place as reviews finish, so its createdAt predates
# every result in it and only a row's own datetime dates that row. Bodies copied from
# #867/#872/#873/#874, whose rows all read: Completed, a 7-char commit, "Manual request".
# The comment is a notice — never a finding — and it covers the head when a row is Completed,
# names a prefix of the head and is dated after the head arrived. Anything else in the table
# (a review still running, a status this gate has never seen, a row it cannot parse) makes
# the whole comment cover nothing, because a table with a review still in it is a review
# that has not finished.
#
# $1 status, $2 datetime, $3 commit, $4 review name. The live status cell reads
# "✅ **Completed**" and an unfinished one is not observed here, so the icon is fixed and
# the rule keys on the bolded word.
sum_row() { printf '| 📝 **%s** | ✅ **%s** <relative-time datetime="%s">%s</relative-time> | `%s` | Manual request |' "${4:-Code Review}" "$1" "$2" "$2" "$3"; }
codex_summary() { jq -n --arg rows "$1" '"<!-- codex-pull-request-review-summary -->\n\n## Codex Review Summary\n\nThis comment shows the latest Codex review activity on this pull request.\n\n| Review | Status | Commit | Review trigger |\n| --- | --- | --- | --- |\n\($rows)\n\n\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\" or \"@codex security review\".\n\nCodex reacts with 👀 while any review is running, comments if it has suggestions, and reacts with 👍 once all reviews finish with no findings.\n\n</details>"'; }
# The #867 shape: the comment was created at 00:20, BEFORE the head arrived at 00:30, and
# edited at 01:00 when the review finished. createdAt cannot date this result; the row can.
run_case "the live #867 shape: a summary row Completed at the head covers it" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  0 "HEAD COVERED"
run_case "a summary comment needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  0 "CLEAR"
# The rest answer the summary with $ANSWER, so coverage is the only thing left to decide.
run_case "a summary row naming an older commit is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z abc123def4)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a summary row dated before the head arrived is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T00:10:00.123456Z deadbee)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a summary row still in progress is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row 'In progress' 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "one Completed row at the head beside one still in progress is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)
$(sum_row 'In progress' 2026-01-02T01:02:00.123456Z deadbee 'Security Review')")" 2026-01-02T01:02:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a Completed row with an unparsable datetime is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 'a while ago' deadbee)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a summary table row this gate cannot parse is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary '| 📝 **Code Review** | ✅ **Completed** <relative-time datetime="2026-01-02T01:00:00.123456Z">t</relative-time> |')" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a human posting the summary body is claimable, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt helpful-human User 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "an unlisted bot posting the summary body is claimable, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt some-other-bot Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
# Codex's summary since 2026-11: the same table inside a <details> block whose <summary>
# names it, after a codex-review-state HTML comment. Body copied from #1584, whose only
# Codex result was this comment: the gate read it as no review of the head.
codex_summary_details() { jq -n --arg rows "$1" --arg st "${2:-✅ Completed}" '"<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {\"code_review\":{\"commit_sha\":\"deadbeef\",\"has_any_findings\":false,\"has_unresolved_findings\":false,\"status\":\"completed\"}} -->\n\n<details>\n<summary><strong>Codex Review Summary</strong>: \($st)</summary>\n\nThis comment shows the latest Codex review activity on this pull request.\n\n| Review | Status | Commit | Review trigger |\n| --- | --- | --- | --- |\n\($rows)\n\n\n\n<details> <summary>ℹ️ About Codex in GitHub</summary>\n<br/>\n\n[Your team has set up Codex to review pull requests in this repo](https://chatgpt.com/codex/cloud/settings/general). Reviews are triggered when you\n- Open a pull request for review\n- Mark a draft as ready\n- Comment \"@codex review\" or \"@codex security review\".\n\nCodex reacts with 👀 while any review is running, comments if it has suggestions, and reacts with 👍 once all reviews finish with no findings.\n\n</details>\n\n</details>"'; }
run_case "the live #1584 shape: a summary in a details block, Completed at the head, covers it" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_details "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  0 "HEAD COVERED"
run_case "a details-block summary needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_details "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  0 "CLEAR"
run_case "a details-block summary with a row still in progress is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_details "$(sum_row 'In progress' 2026-01-02T01:00:00.123456Z deadbee)" '⏳ In progress')" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a details-block summary naming an older commit is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_details "$(sum_row Completed 2026-01-02T01:00:00.123456Z abc123def4)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "text after a details-block summary is a finding, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(jq -n --argjson b "$(codex_summary_details "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" '$b + "\n\nP1: this drops the last row"')" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
# The legacy comment may still appear, and both shapes are Codex verdicts: a summary that
# binds nothing does not take away what the legacy verdict covers.
run_case "the legacy verdict still covers beside a summary that binds nothing" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)"),$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row 'In progress' 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z),$ANSWER")" \
  0 "HEAD COVERED"

echo "== finding 31: a coverage-bearing comment must still say what it said =="
# The gate reads the PR comments FIRST and pages threads afterwards, which on a real PR is
# long enough for a bot to edit what it just read. Two of the three coverage signals are one
# comment their bot edits in place: CodeRabbit's walkthrough and Codex's review summary. The
# final consistency check re-read only headRefOid, so a walkthrough that went from a clean
# review to a failed one, with the head standing still, still granted coverage from a body
# captured minutes earlier — the gate certifying a head from a comment it could no longer
# quote. fetch_payload now re-reads the comments after all paging and the gate compares the
# two reads; the payload carries the second one under `recheck`, so these fixtures exercise
# the same comparison a live run does.
CLEAN_WALK=$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk none clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z)
FAILED_WALK=$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_FAILED" failed "$BASE40" "$HEAD40")" 2026-01-02T01:20:00Z)
run_case "a walkthrough that goes clean -> failed between the two reads blocks" \
  "$(wrap7 "[$CLEAN_WALK,$ANSWER]" "[$FAILED_WALK,$ANSWER]")" \
  2 "changed under us"
SUM_DONE=$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)
SUM_RUNNING=$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row 'In progress' 2026-01-02T01:10:00.123456Z deadbee)")" 2026-01-02T01:10:05Z)
run_case "a summary that goes Completed -> in progress between the two reads blocks" \
  "$(wrap8 "$SUITE" "$SUM_DONE,$ANSWER" "$SUM_RUNNING,$ANSWER")" \
  2 "changed under us"
# A payload that grants coverage from an editable comment and carries no second read of it
# cannot be judged: one read cannot show what a comment said when the run ended.
run_case "a coverage-bearing comment with no second read at all blocks" \
  "$(printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":%s}}}]},"reviewThreads":{"nodes":[]},"reviews":{"nodes":[]},"comments":{"nodes":[%s]}}}}}' "$SUITE" "$SUM_DONE,$ANSWER")" \
  2 "no second read"
# Guards, green before and after: an unchanged second read changes nothing, and a comment
# that cannot grant coverage is not compared, so ordinary traffic arriving mid-run does not
# block. (Every other case in this file is also a guard for the unchanged path, since the
# builders default the second read to the first.)
run_case "an unchanged second read still covers" \
  "$(wrap8 "$SUITE" "$SUM_DONE,$ANSWER" "$SUM_DONE,$ANSWER")" \
  0 "HEAD COVERED"
run_case "a comment that cannot grant coverage may differ between the reads" \
  "$(wrap7 "[$CLEAN_WALK,$(cmt onlooker User 2026-01-02T00:50:00Z '"first wording"'),$ANSWER]" \
           "[$CLEAN_WALK,$(cmt onlooker User 2026-01-02T00:50:00Z '"edited wording"' 2026-01-02T01:30:00Z),$ANSWER]")" \
  0 "HEAD COVERED"

# Every gh shim below answers the PR's commit list from this file: the two heads the live
# cases use, and the totalCount that says the list is whole (finding 39). A case about
# resolving an abbreviation overwrites it.
PRCOMMITS_LIVE=$(printf '{"data":{"repository":{"pullRequest":{"commits":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"commit":{"oid":"deadbeef"}},{"commit":{"oid":"%s"}}]}}}}}' "$HEAD40")

echo "== finding 31: the LIVE path takes the second read =="
# --from-file can only prove the comparison. That the gate actually re-fetches is a property
# of fetch_payload, so it is tested through the gh shim: the second `comments(first:` query
# is answered with an edited walkthrough, and the run must block. If the gate never issued
# that query, comments2.json would go unread and this case would pass with CLEAR.
mkdir -p "$TMP/bin"
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/threads.json"
printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"%s","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' "$HEAD40" > "$TMP/reviews.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[%s,%s]}}}}}' "$CLEAN_WALK" "$ANSWER" > "$TMP/comments.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[%s,%s]}}}}}' "$FAILED_WALK" "$ANSWER" > "$TMP/comments2.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
case "$*" in
  *"commits(first"*)   cat "$GATE_TEST_DIR/prcommits.json" ;;
  *reviewThreads*)     cat "$GATE_TEST_DIR/threads.json" ;;
  *"reviews(first"*)   cat "$GATE_TEST_DIR/reviews.json" ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)
    n=$(cat "$GATE_TEST_DIR/ccount" 2>/dev/null || echo 0); n=$((n+1))
    printf '%s' "$n" > "$GATE_TEST_DIR/ccount"
    if [ "$n" -le 1 ]; then cat "$GATE_TEST_DIR/comments.json"; else cat "$GATE_TEST_DIR/comments2.json"; fi ;;
  *headRefOid*)        printf '%s\n' "$GATE_TEST_HEAD" ;;  # the recheck passes --jq
esac
SHIM
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
chmod +x "$TMP/bin/gh"
rm -f "$TMP/ccount"
out=$(GATE_TEST_DIR="$TMP" GATE_TEST_HEAD="$HEAD40" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
if [ "$rc" = 2 ] && grep -qF "changed under us" <<<"$out" && [ "$(cat "$TMP/ccount")" -ge 2 ]; then
  echo "  PASS  the live path re-reads the comments and blocks when one changed"; pass=$((pass+1))
else
  echo "  FAIL  the live path re-reads the comments and blocks when one changed (rc=$rc, comment fetches=$(cat "$TMP/ccount" 2>/dev/null))"
  sed 's/^/          /' <<<"$out" | head -4
  fail=$((fail+1))
fi

echo "== finding 32: timestamps are ordered as instants, not as strings =="
# Every ordering decision here compares two GitHub timestamps, and they do not all arrive
# in one shape. Check-suite and comment timestamps come back whole-second
# ("2026-01-02T00:30:00Z"); the datetime Codex writes into a review-summary row carries a
# fraction ("2026-01-02T00:30:00.123456Z"). Compared as strings, "." sorts before "Z", so a
# row completed in the same second as the head's check suite reads as EARLIER than it and
# the head stays uncovered for as long as that row is the only coverage. String order also
# accepts anything that is not a timestamp at all: "a while ago" sorts after every digit, so
# a walkthrough or an answer with an unparsable date used to postdate everything.
run_case "a summary row completed in the same second as the head arrival covers it" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T00:30:00.100Z deadbee)")" 2026-01-02T00:30:05Z)")" \
  0 "HEAD COVERED"
run_case "a disposition posted in the same second as the claim answers it" \
  "$(wrap4 me '[]' '[]' "[$(cmt codex Bot 2026-01-02T00:30:00Z '"P1: this drops the last row"'),$(cmt me User 2026-01-02T00:30:00.100Z '"RED-VERIFIED: tests/row.rs"')]")" \
  0 "CLEAR"
run_case "a disposition 0.1s BEFORE the claim does not answer it" \
  "$(wrap4 me '[]' '[]' "[$(cmt codex Bot 2026-01-02T00:30:00.100Z '"P1: this drops the last row"'),$(cmt me User 2026-01-02T00:30:00Z '"RED-VERIFIED: tests/row.rs"')]")" \
  1 "carry no disposition"
run_case "a verdict timestamped in a non-UTC offset is ordered as the instant it names" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00+01:00 "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD"
run_case "arrival is the earliest check suite by instant, not by string" \
  "$(wrap8 '[{"createdAt":"2026-01-02T00:30:00.900Z"},{"createdAt":"2026-01-02T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2026-01-02T00:30:00.500Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"
# An unparsable timestamp orders against nothing, so it grants no coverage and answers no
# claim. Every field the gate orders by is validated, so it says so and exits 2 rather than
# carrying an unordered value into a comparison. updatedAt joined that list with finding 36.
run_case "a check-suite timestamp that will not parse blocks" \
  "$(wrap8 '[{"createdAt":"2026-01-02T00:30"}]' "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  2 "check-suite timestamp"
run_case "a review body whose timestamp will not parse blocks" \
  "$(wrap '[]' '[{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"a while ago","body":"P1: this drops the last row"}]')" \
  2 "no parsable submittedAt"
run_case "an answer whose timestamp will not parse answers nothing" \
  "$(wrap4 me '[]' '[]' "[$(cmt codex Bot 2026-01-02T00:30:00Z '"P1: this drops the last row"'),$(cmt me User yesterday '"RED-VERIFIED: tests/row.rs"')]")" \
  2 "no parsable createdAt"
run_case "a walkthrough whose updatedAt will not parse blocks" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk none clean "$BASE40" "$HEAD40")" 'a while ago'),$ANSWER]")" \
  2 "no parsable updatedAt"
# Guard: the parse is UTC (jq mktime is timegm), so a verdict must not depend on where the
# runner sits. The same fixture under a non-UTC zone reaches the same verdict.
export TZ=America/New_York
run_case "the same-second verdict holds under a non-UTC host timezone" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T00:30:00.100Z deadbee)")" 2026-01-02T00:30:05Z)")" \
  0 "HEAD COVERED"
unset TZ

echo "== finding 33: a zone offset's minutes are minutes, not seconds =="
# `ts` built the offset as $zh * 3600 + $zm, adding the MINUTES field as seconds. Z, +00:00
# and every whole-hour offset are exact, which is why the +01:00 case above passes; a
# half- or quarter-hour zone is off by $zm * 59 seconds, up to 44 minutes. The direction is
# fail-open for positive offsets on both ordering sites: the instant reads LATER than it is,
# so a verdict recorded before the head arrived covers it, and a claim edited after its
# answer reads as though it came first.
# Head arrival is 2026-01-02T00:30:00Z in every wrap8 case below.
run_case "a +05:30 verdict 5 minutes before arrival is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T05:55:00+05:30 "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD"
run_case "a +09:30 verdict a minute before arrival is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T09:59:00+09:30 "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD"
run_case "a +12:45 verdict a minute before arrival is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T13:14:00+12:45 "$(codex_body ' Bravo.' deadbeef)")")" \
  1 "UNREVIEWED HEAD"
# A negative half-hour offset reads EARLIER than it is, which fails open on the claim side:
# the claim's true instant 04:05:00Z is after the answer's 04:00:00Z, so it is unanswered.
run_case "a -03:30 claim posted after its answer is not answered by it" \
  "$(wrap4 me '[]' '[]' "[$(cmt codex Bot 2026-01-02T00:35:00-03:30 '"P1: this drops the last row"'),$(cmt me User 2026-01-02T04:00:00Z '"RED-VERIFIED: tests/row.rs"')]")" \
  1 "carry no disposition"
# Guards, green before and after: a half-hour verdict that really is after arrival covers,
# and whole-hour offsets were never affected.
run_case "a +09:30 verdict 5 minutes after arrival covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T10:05:00+09:30 "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"

echo "== finding 34: only Codex, in the whole shape it posts, writes a review summary =="
# is_codex_summary was `contains("<!-- codex-pull-request-review-summary -->")` applied to
# any listed bot, so two things followed. CodeRabbit carrying that marker became a Codex
# summary: exempt from dispositions, and its table read as coverage. And a real finding from
# Codex that merely QUOTED the marker stopped being claimable, which is a P1 exiting CLEAR
# with nothing answered. The marker must open the comment, the comment must be the whole
# posted shape (heading, the one-line explanation, the four-column table header, its
# separator, and table rows to the end), and the account must be Codex.
codex_summary_plus() { jq -n --argjson b "$(codex_summary "$1")" --arg x "$2" '$b + "\n\n" + $x'; }
run_case "a coderabbit comment in the codex summary shape is a finding, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt coderabbitai Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a codex finding that quotes the summary marker is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -n '"P1: this drops the last row.\n\nThe run is in the summary comment (<!-- codex-pull-request-review-summary -->)."')")")" \
  1 "carry no disposition"
run_case "a codex summary with a finding appended after the table is claimable, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_plus "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)" 'P1: this drops the last row')" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a codex summary missing the table header is claimable, not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(jq -n --arg r "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)" '"<!-- codex-pull-request-review-summary -->\n\n\($r)"')" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
# Guards, green before and after: the shape Codex actually posts still covers and still needs
# no disposition, and CodeRabbit's own walkthrough is judged by its own rule.
run_case "the posted codex summary shape still covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z)")" \
  0 "HEAD COVERED"
run_case "a coderabbit walkthrough is still judged as a walkthrough" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk none clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z),$ANSWER]")" \
  0 "HEAD COVERED"

echo "== finding 35: the gate judges the FINAL snapshot, not the one it opened with =="
# The second read existed only to fingerprint the comments that can grant coverage, and the
# verdict was still computed from the FIRST read. Everything else that arrived or vanished
# while the gate paged threads was invisible: a P1 posted mid-run went unjudged, and a
# disposition deleted mid-run still answered its claim. The PR-level bodies are now taken
# from the final read of the comments.
COV_C=$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")
LATE_CLAIM=$(cmt reviewer User 2026-01-02T01:10:00Z '"P1: this drops the last row"')
LATE_DISP=$(cmt me User 2026-01-02T01:20:00Z '"NOT-A-DEFECT: the guard above rejects that input"')
NEW_CLAIM=$(cmt reviewer User 2026-01-02T01:30:00Z '"P1: this one landed while the gate was paging"')
run_case "a disposition deleted between the two reads leaves its claim unanswered" \
  "$(wrap8 "$SUITE" "$COV_C,$LATE_CLAIM,$LATE_DISP" "$COV_C,$LATE_CLAIM")" \
  1 "carry no disposition"
run_case "a claim that lands between the two reads is judged, not missed" \
  "$(wrap8 "$SUITE" "$COV_C" "$COV_C,$NEW_CLAIM")" \
  1 "carry no disposition"
# Guards, green before and after: an unchanged second read reaches the same verdict, and a
# disposition present in both still answers.
run_case "an unchanged second read reaches the same verdict" \
  "$(wrap8 "$SUITE" "$COV_C,$LATE_CLAIM,$LATE_DISP" "$COV_C,$LATE_CLAIM,$LATE_DISP")" \
  0 "HEAD COVERED"

echo "== finding 35: reviews and threads are consistency-checked too =="
# Comments are re-read and re-judged; reviews and threads are re-read and COMPARED, because
# re-paging every thread body would double the cost of the slowest part of the run. Either
# one moving means the reading was taken from data that has since changed, so it blocks.
# Both are live-path properties, so both go through the gh shim: with only one read of each,
# the second file is never fetched and the run reports CLEAR.
mkdir -p "$TMP/bin"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/comments.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/comments2.json"
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/threads.json"
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":false,"comments":{"totalCount":1,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"path":"a.ts","line":1,"body":"P1: this landed while the gate was paging"}]}}]}}}}}' > "$TMP/threads2.json"
review_payload() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"prcommits":{"totalCount":1,"nodes":[{"commit":{"oid":"deadbeef"}}]},"reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-02T01:00:00Z","body":%s,"commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]}}}}}' "$1"; }
review_payload '""' > "$TMP/reviews.json"
review_payload '"P1: this landed while the gate was paging"' > "$TMP/reviews2.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
nth() { local f=$GATE_TEST_DIR/$1.count n; n=$(cat "$f" 2>/dev/null || echo 0); n=$((n+1)); printf '%s' "$n" > "$f"; printf '%s' "$n"; }
case "$*" in
  *"commits(first"*)   cat "$GATE_TEST_DIR/prcommits.json" ;;
  *reviewThreads*)
    if [ "$(nth threads)" -le 1 ]; then cat "$GATE_TEST_DIR/threads.json"; else cat "$GATE_TEST_DIR/${GATE_TEST_THREADS2:-threads}.json"; fi ;;
  *"reviews(first"*)
    if [ "$(nth reviews)" -le 1 ]; then cat "$GATE_TEST_DIR/reviews.json"; else cat "$GATE_TEST_DIR/${GATE_TEST_REVIEWS2:-reviews}.json"; fi ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)  cat "$GATE_TEST_DIR/comments.json" ;;
  *headRefOid*)        printf 'deadbeef\n' ;;  # the recheck passes --jq
esac
SHIM
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
chmod +x "$TMP/bin/gh"
live_case() {
  local name=$1 want_rc=$2 want_txt=$3 out rc
  rm -f "$TMP/threads.count" "$TMP/reviews.count"
  out=$(GATE_TEST_DIR="$TMP" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
  if [ "$rc" = "$want_rc" ] && grep -qF "$want_txt" <<<"$out"; then
    echo "  PASS  $name"; pass=$((pass+1))
  else
    echo "  FAIL  $name (rc=$rc want=$want_rc)"; sed 's/^/          /' <<<"$out" | head -4; fail=$((fail+1))
  fi
}
GATE_TEST_REVIEWS2=reviews2 live_case "a review body edited between the two reads blocks" 2 "reviews on this PR changed"
GATE_TEST_THREADS2=threads2 live_case "a thread opened between the two reads blocks" 2 "review threads on this PR changed"
# Guard, green before and after: unchanged reviews and threads reach a verdict.
live_case "unchanged reviews and threads still reach a verdict" 0 "CLEAR"

echo "== finding 36: a comment is dated by its last edit, not by its creation =="
# Comments are mutable and GitHub keeps createdAt fixed across edits. Ordering claims and
# answers by createdAt therefore reads the CURRENT body against the ORIGINAL time: a comment
# opened Jan 1, edited Jan 3 to add a defect, counted as answered by a Jan 2 disposition.
# updatedAt dates the body the gate is actually reading, and is validated like createdAt.
run_case "a comment edited after its answer is not answered by it" \
  "$(wrap4 me '[]' '[]' "[$(cmt reviewer User 2026-01-01T00:00:00Z '"P1: this drops the last row"' 2026-01-03T00:00:00Z),$(cmt me User 2026-01-02T00:00:00Z '"RED-VERIFIED: tests/row.rs"')]")" \
  1 "carry no disposition"
run_case "a disposition edited after the claim answers it" \
  "$(wrap4 me '[]' '[]' "[$(cmt reviewer User 2026-01-02T00:00:00Z '"P1: this drops the last row"'),$(cmt me User 2026-01-01T00:00:00Z '"RED-VERIFIED: tests/row.rs"' 2026-01-03T00:00:00Z)]")" \
  0 "CLEAR"
run_case "a PR comment whose updatedAt will not parse blocks" \
  "$(wrap4 me '[]' '[]' "[$(cmt reviewer User 2026-01-02T00:30:00Z '"P1: this drops the last row"' 'a while ago')]")" \
  2 "no parsable updatedAt"
# Guards, green before and after: an unedited comment orders the same either way, and an
# edit that lands before the answer is still answered.
run_case "a comment edited before its answer is still answered" \
  "$(wrap4 me '[]' '[]' "[$(cmt reviewer User 2026-01-01T00:00:00Z '"P1: this drops the last row"' 2026-01-02T00:00:00Z),$(cmt me User 2026-01-03T00:00:00Z '"RED-VERIFIED: tests/row.rs"')]")" \
  0 "CLEAR"

echo "== finding 37: a seven-character prefix is not a commit identity =="
# Coverage matched the sha a bot named against the head with `startswith`, so any commit
# whose abbreviation prefixes the head could cover it: a result for the OLD head, named as
# `deadbee`, certified the NEW head `deadbeef`. An abbreviation now has to resolve to
# exactly one of the PR's commits and that commit has to be the head; a full sha still
# matches by identity.
# deadbee abbreviates both of these, so on this PR it names neither.
PRCOMMITS_AMBIG='{"totalCount":2,"nodes":[{"commit":{"oid":"deadbee0"}},{"commit":{"oid":"deadbeef"}}]}'
# The head is not in this list, so deadbee resolves to a commit that is not the head.
PRCOMMITS_OTHER='{"totalCount":1,"nodes":[{"commit":{"oid":"deadbee0"}}]}'
run_case "a summary row naming a prefix two PR commits share is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")" 2026-01-02T01:00:05Z),$ANSWER" "" "$PRCOMMITS_AMBIG")" \
  1 "UNREVIEWED HEAD"
run_case "a codex verdict naming a prefix two PR commits share is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")" "" "$PRCOMMITS_AMBIG")" \
  1 "UNREVIEWED HEAD"
run_case "an abbreviation that resolves to a commit other than the head is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")" "" "$PRCOMMITS_OTHER")" \
  1 "UNREVIEWED HEAD"
# Guards, green before and after: an abbreviation unique among the PR's commits still
# resolves to the head, and a full sha matches by identity without resolving anything.
run_case "an abbreviation unique among the PR's commits still covers" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")")" \
  0 "HEAD COVERED"
run_case "the full head sha still covers" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"
run_case "an abbreviation of a sibling commit is not coverage" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee0)")" "" "$PRCOMMITS_AMBIG")" \
  1 "UNREVIEWED HEAD"

echo "== finding 38: a date that does not exist is not a date =="
# mktime NORMALISES out-of-range components, so "2026-02-31T01:00:00Z" converts to
# 2026-03-03T01:00:00Z and orders as a real instant three days later. Every ordering site
# then treats it as a timestamp, and a summary row or a check suite carrying one can grant
# coverage. The day is now checked against the month's real length, leap years included.
SUITE_MAR='[{"createdAt":"2026-03-02T00:30:00Z"}]'
run_case "a summary row dated 2026-02-31 is not coverage" \
  "$(wrap8 "$SUITE_MAR" "$(cmt "$CODEX" Bot 2026-03-02T00:20:00Z "$(codex_summary "$(sum_row Completed 2026-02-31T01:00:00.123456Z deadbee)")" 2026-03-02T01:00:05Z),$ANSWER")" \
  1 "UNREVIEWED HEAD"
run_case "a check-suite timestamp of 2026-02-31 blocks" \
  "$(wrap8 '[{"createdAt":"2026-02-31T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2026-03-04T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  2 "check-suite timestamp"
run_case "a check-suite timestamp of 2026-02-29 blocks (2026 is not a leap year)" \
  "$(wrap8 '[{"createdAt":"2026-02-29T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2026-03-04T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  2 "check-suite timestamp"
run_case "a check-suite timestamp of 2026-04-31 blocks (April has 30 days)" \
  "$(wrap8 '[{"createdAt":"2026-04-31T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2026-05-04T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  2 "check-suite timestamp"
run_case "a review submittedAt of 2026-02-31 blocks" \
  "$(wrap '[]' '[{"author":{"login":"x"},"state":"COMMENTED","submittedAt":"2026-02-31T00:00:00Z","body":"P1: this drops the last row"}]')" \
  2 "no parsable submittedAt"
# Guards, green before and after: real dates still parse, including a leap day.
run_case "2028-02-29 is a real date and still orders" \
  "$(wrap8 '[{"createdAt":"2028-02-29T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2028-02-29T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"
run_case "2026-02-28 is a real date and still orders" \
  "$(wrap8 '[{"createdAt":"2026-02-28T00:30:00Z"}]' "$(cmt "$CODEX" Bot 2026-02-28T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"

echo "== regression: the original behaviours still hold =="
run_case "unresolved thread blocks" \
  "$(wrap '[{"isResolved":false,"comments":{"nodes":[{"author":{"login":"x"},"path":"a.ts","line":1,"body":"something"}]}}]')" \
  1 "UNRESOLVED"
# This case expected CLEAR until finding 29: a payload with no threads, no reviews and no
# head names nothing this gate can certify as reviewed, so it is BLOCKED, not CLEAR. The
# literal is what wrap used to build before it put the head on a covered commit.
run_case "no threads, no reviews and no head is BLOCKED, not CLEAR (was the fail-open)" \
  '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]},"reviews":{"nodes":[]}}}}}' \
  2 "BLOCKED"

echo "== finding 19: a 128 KiB thread body must not kill the live-path merge =="
# fetch_payload's final jq used --argjson, putting each array in ONE argv string;
# Linux caps a single argv string at MAX_ARG_STRLEN (128 KiB), so any real PR whose
# accumulated bodies pass that died with "Argument list too long", payload came back
# empty, and the gate fail-closed FOREVER on exactly the big PRs it exists for.
# Reached through the live path with a gh shim, since --from-file skips the merge.
mkdir -p "$TMP/bin"
big_body=$(printf 'x%.0s' $(seq 1 200000))
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"databaseId":1,"author":{"login":"reviewer"},"path":"a.ts","line":1,"createdAt":"2026-01-01T00:00:00Z","body":"%s"},{"databaseId":2,"author":{"login":"me"},"path":"a.ts","line":1,"createdAt":"2026-01-02T00:00:00Z","body":"NOT-A-DEFECT: fixture padding, not a finding"}]}}]}}}}}' "$big_body" > "$TMP/threads.json"
printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]}}}}}' > "$TMP/reviews.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/comments.json"
# Quoted delimiter: nothing in the shim expands at write time; GATE_TEST_DIR
# arrives via the environment when the gate execs gh.
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
case "$*" in
  *"commits(first"*)   cat "$GATE_TEST_DIR/prcommits.json" ;;
  *reviewThreads*)     cat "$GATE_TEST_DIR/threads.json" ;;
  *"reviews(first"*)   cat "$GATE_TEST_DIR/reviews.json" ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)  cat "$GATE_TEST_DIR/comments.json" ;;
  *headRefOid*)        printf 'deadbeef\n' ;;  # the recheck passes --jq; apply it here
esac
SHIM
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
chmod +x "$TMP/bin/gh"
out=$(GATE_TEST_DIR="$TMP" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
if [ "$rc" = 0 ] && grep -qF "CLEAR" <<<"$out" && ! grep -qi "argument list too long" <<<"$out"; then
  echo "  PASS  oversized thread body evaluates instead of dying on argv"; pass=$((pass+1))
else
  echo "  FAIL  oversized thread body evaluates instead of dying on argv (rc=$rc)"
  sed 's/^/          /' <<<"$out" | head -4
  fail=$((fail+1))
fi

echo "== finding 20: an OVERSIZED thread's paged comments ride an fd too =="
# The pagination path rebuilt the thread with --argjson c "$all_comments" — the
# same MAX_ARG_STRLEN hazard as finding 19, reachable only when one thread's
# totalCount exceeds COMMENTS_PAGE_SIZE. Shrunk to 2 here so three comments,
# one of them ~200 KiB, walk the paging loop.
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"comments":{"totalCount":3,"pageInfo":{"hasNextPage":true,"endCursor":"CUR1"},"nodes":[{"databaseId":1,"author":{"login":"reviewer"},"path":"a.ts","line":1,"createdAt":"2026-01-01T00:00:00Z","body":"%s"},{"databaseId":2,"author":{"login":"someone"},"path":"a.ts","line":1,"createdAt":"2026-01-01T01:00:00Z","body":"discussion"}]}}]}}}}}' "$big_body" > "$TMP/threads.json"
printf '{"data":{"node":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"me"},"path":"a.ts","line":1,"body":"NOT-A-DEFECT: fixture padding, not a finding"}]}}}}' > "$TMP/threadpage.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
case "$*" in
  *"commits(first"*)   cat "$GATE_TEST_DIR/prcommits.json" ;;
  *"node(id"*)         cat "$GATE_TEST_DIR/threadpage.json" ;;
  *reviewThreads*)     cat "$GATE_TEST_DIR/threads.json" ;;
  *"reviews(first"*)   cat "$GATE_TEST_DIR/reviews.json" ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)  cat "$GATE_TEST_DIR/comments.json" ;;
  *headRefOid*)        printf 'deadbeef\n' ;;  # the recheck passes --jq; apply it here
esac
SHIM
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
chmod +x "$TMP/bin/gh"
out=$(COMMENTS_PAGE_SIZE=2 GATE_TEST_DIR="$TMP" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
if [ "$rc" = 0 ] && grep -qF "CLEAR" <<<"$out" && ! grep -qi "argument list too long" <<<"$out"; then
  echo "  PASS  oversized paged thread evaluates instead of dying on argv"; pass=$((pass+1))
else
  echo "  FAIL  oversized paged thread evaluates instead of dying on argv (rc=$rc)"
  sed 's/^/          /' <<<"$out" | head -4
  fail=$((fail+1))
fi

echo "== finding 39: an abbreviation resolves against the WHOLE commit list, or none =="
# The PR's commits arrived as `commits(last: 100)`, and names_head resolves an abbreviated
# sha against that list. Past 100 commits an omitted OLDER commit sharing the head's
# seven-character prefix is invisible: the abbreviation resolves to the head alone, reads
# as unambiguous, and a result issued for the old commit certifies the head. The connection
# is now paged to completion and carries the count of what it should hold, so a list that
# does not account for every commit resolves nothing.
PRCOMMITS_TRUNC='{"totalCount":2,"nodes":[{"commit":{"oid":"deadbeef"}}]}'
PRCOMMITS_NOCOUNT='{"nodes":[{"commit":{"oid":"deadbeef"}}]}'
run_case "a commit list holding fewer commits than it says blocks" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")" "" "$PRCOMMITS_TRUNC")" \
  2 "does not account for every commit"
run_case "a commit list that says nothing about its size blocks" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")" "" "$PRCOMMITS_NOCOUNT")" \
  2 "does not account for every commit"
# Guards, green before and after: a complete list still resolves an abbreviation, and a
# payload with no commit list at all is no universe, so an abbreviation resolves to nothing
# while a full sha still matches by identity.
run_case "a complete commit list still resolves the abbreviation" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")")" \
  0 "HEAD COVERED"
run_case "no commit list at all resolves no abbreviation" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")]")" \
  1 "UNREVIEWED HEAD"
run_case "no commit list at all still matches a full sha by identity" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")]")" \
  0 "HEAD COVERED"

echo "== finding 39: the LIVE path pages the commit list to completion =="
# --from-file can only prove the completeness check. That the gate FETCHES every commit is
# a property of fetch_payload, so it goes through the gh shim: 150 commits whose oldest
# shares the head's seven-character prefix. One `commits(last: 100)` omits that commit, the
# verdict's `deadbee` resolves to the head alone, and the head reads as covered by a result
# bound to nothing. With both pages fetched it is ambiguous, and it covers nothing.
mkdir -p "$TMP/bin"
HEAD150=deadbeef00000000000000000000000000000000
python3 - "$TMP" "$HEAD150" <<'COMMITS'
import json, sys
tmp, head = sys.argv[1:3]
old = "deadbee0" + "0" * 32                       # shares deadbee with the head
oids = [old] + ["%040x" % (0xaaa0000 + i) for i in range(148)] + [head]
assert len(oids) == 150 and len(set(oids)) == 150
def page(nodes, has_next, cursor):
    return {"data": {"repository": {"pullRequest": {"commits": {
        "totalCount": len(oids),
        "pageInfo": {"hasNextPage": has_next, "endCursor": cursor},
        "nodes": [{"commit": {"oid": o}} for o in nodes]}}}}}
json.dump(page(oids[:100], True, "C1"), open(tmp + "/prcommits.json", "w"))
json.dump(page(oids[100:], False, None), open(tmp + "/prcommits2.json", "w"))
# What `commits(last: 100)` returned: the NEWEST 100, without the old commit that shares
# the head's prefix. An unpaged gate reads this and resolves deadbee to the head alone.
json.dump({"data": {"repository": {"pullRequest": {
    "author": {"login": "me"}, "headRefOid": head,
    "commits": {"nodes": [{"commit": {"committedDate": "2026-01-02T00:00:00Z",
        "checkSuites": {"nodes": [{"createdAt": "2026-01-02T00:30:00Z"}]}}}]},
    "prcommits": {"nodes": [{"commit": {"oid": o}} for o in oids[50:]]},
    "reviews": {"pageInfo": {"hasNextPage": False, "endCursor": None}, "nodes": []}}}}},
    open(tmp + "/reviews.json", "w"))
COMMITS
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/threads.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[%s]}}}}}' \
  "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbee)")" > "$TMP/comments.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
case "$*" in
  *"commits(first"*)
    n=$(cat "$GATE_TEST_DIR/pcount" 2>/dev/null || echo 0); n=$((n+1))
    printf '%s' "$n" > "$GATE_TEST_DIR/pcount"
    if [ "$n" -le 1 ]; then cat "$GATE_TEST_DIR/prcommits.json"; else cat "$GATE_TEST_DIR/prcommits2.json"; fi ;;
  *reviewThreads*)     cat "$GATE_TEST_DIR/threads.json" ;;
  *"reviews(first"*)   cat "$GATE_TEST_DIR/reviews.json" ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)  cat "$GATE_TEST_DIR/comments.json" ;;
  *headRefOid*)        printf '%s\n' "$GATE_TEST_HEAD" ;;  # the recheck passes --jq
esac
SHIM
chmod +x "$TMP/bin/gh"
rm -f "$TMP/pcount"
out=$(GATE_TEST_DIR="$TMP" GATE_TEST_HEAD="$HEAD150" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
if [ "$rc" = 1 ] && grep -qF "UNREVIEWED HEAD" <<<"$out" && [ "$(cat "$TMP/pcount" 2>/dev/null || echo 0)" -ge 2 ]; then
  echo "  PASS  the live path pages every commit, so a shared prefix stays ambiguous"; pass=$((pass+1))
else
  echo "  FAIL  the live path pages every commit, so a shared prefix stays ambiguous (rc=$rc, commit fetches=$(cat "$TMP/pcount" 2>/dev/null || echo 0))"
  sed 's/^/          /' <<<"$out" | head -4
  fail=$((fail+1))
fi

echo "== finding 40: the thread comparison must read the comment BODIES =="
# The second read of the threads fetched only id, isResolved and comments.totalCount, and
# the verdict is computed from the first read's BODIES. GitHub lets a review comment be
# edited in place, which moves none of those three: a disposition edited mid-run into
# something that disposes of nothing leaves the fingerprint identical, and the gate certifies
# a thread from a reply that no longer exists. Both reads now fetch the comments, paging the
# oversized ones exactly as the first read does, and any difference blocks.
mkdir -p "$TMP/bin"
thread_read() {  # $1 the reply on the thread, $2 totalCount, $3.. the page-1 comments
  local reply=$1
  printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"isOutdated":false,"comments":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"path":"a.ts","line":1,"originalLine":1,"body":"this drops the last row"},{"author":{"login":"me"},"path":"a.ts","line":1,"originalLine":1,"body":%s}]}}]}}}}}' "$reply"
}
thread_read '"NOT-A-DEFECT: renamed only, no behaviour change"' > "$TMP/threads.json"
thread_read '"Actually the rename changed behaviour, this still drops the row"' > "$TMP/threads2.json"
printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-02T01:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]}}}}}' > "$TMP/reviews.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/comments.json"
# An oversized thread: page 1 holds the finding and one line of chatter, page 2 holds the
# reply, and the reply is what gets edited between the reads.
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"isOutdated":false,"comments":{"totalCount":3,"pageInfo":{"hasNextPage":true,"endCursor":"CUR1"},"nodes":[{"author":{"login":"reviewer"},"path":"a.ts","line":1,"originalLine":1,"body":"this drops the last row"},{"author":{"login":"onlooker"},"path":"a.ts","line":1,"originalLine":1,"body":"discussion"}]}}]}}}}}' > "$TMP/paged.json"
threadpage() { printf '{"data":{"node":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"me"},"path":"a.ts","line":1,"originalLine":1,"body":%s}]}}}}' "$1"; }
threadpage '"NOT-A-DEFECT: renamed only, no behaviour change"' > "$TMP/threadpage.json"
threadpage '"Actually the rename changed behaviour, this still drops the row"' > "$TMP/threadpage2.json"
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
nth() { local f=$GATE_TEST_DIR/$1.count n; n=$(cat "$f" 2>/dev/null || echo 0); n=$((n+1)); printf '%s' "$n" > "$f"; printf '%s' "$n"; }
case "$*" in
  *"commits(first"*)   cat "$GATE_TEST_DIR/prcommits.json" ;;
  *"node(id"*)
    if [ "$(nth page)" -le 1 ]; then cat "$GATE_TEST_DIR/threadpage.json"
    else cat "$GATE_TEST_DIR/${GATE_TEST_PAGE2:-threadpage}.json"; fi ;;
  *reviewThreads*)
    if [ "$(nth threads)" -le 1 ]; then cat "$GATE_TEST_DIR/${GATE_TEST_THREADS1:-threads}.json"
    else cat "$GATE_TEST_DIR/${GATE_TEST_THREADS2:-${GATE_TEST_THREADS1:-threads}}.json"; fi ;;
  *"reviews(first"*)   cat "$GATE_TEST_DIR/reviews.json" ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)  cat "$GATE_TEST_DIR/comments.json" ;;
  *headRefOid*)        printf 'deadbeef\n' ;;  # the recheck passes --jq
esac
SHIM
chmod +x "$TMP/bin/gh"
edit_case() {
  local name=$1 want_rc=$2 want_txt=$3 out rc
  rm -f "$TMP/threads.count" "$TMP/page.count"
  out=$(GATE_TEST_DIR="$TMP" PATH="$TMP/bin:$PATH" bash "$GATE" 1 2>&1); rc=$?
  if [ "$rc" = "$want_rc" ] && grep -qF "$want_txt" <<<"$out"; then
    echo "  PASS  $name"; pass=$((pass+1))
  else
    echo "  FAIL  $name (rc=$rc want=$want_rc)"; sed 's/^/          /' <<<"$out" | head -4; fail=$((fail+1))
  fi
}
GATE_TEST_THREADS2=threads2 \
  edit_case "a disposition edited between the two reads blocks" 2 "review threads on this PR changed"
COMMENTS_PAGE_SIZE=2 GATE_TEST_THREADS1=paged GATE_TEST_PAGE2=threadpage2 \
  edit_case "a disposition edited on a comment PAGE blocks" 2 "review threads on this PR changed"
# Guards, green before and after: two identical reads reach a verdict, paged or not.
edit_case "two identical thread reads still reach a verdict" 0 "CLEAR"
COMMENTS_PAGE_SIZE=2 GATE_TEST_THREADS1=paged \
  edit_case "two identical paged thread reads still reach a verdict" 0 "CLEAR"

echo "== finding 41: an acknowledgement is not a new obligation =="
# A PR-level REVIEW body from the PR author was claimable like everyone else's, so the answer
# this gate itself asks for ("Post a review on the PR OPENING with one of RED-VERIFIED: /
# NOT-A-DEFECT: / DISAGREE:") became a NEW claim the moment it did not open with one of those
# three words. Every round left one more unanswered body behind, and the count only grew:
# #874 was carrying 4 of them and #872 5, all the author's own acks, drowning the bot findings
# that genuinely had no answer. A review from the author is an answer to this PR, not a
# finding against it, and the head-coverage rule already discounts the author for the same
# reason. Everyone else's review body is claimable exactly as before, and the vocabulary is
# unchanged: REVIEW-ACK is still not a disposition and still answers nothing, it merely stops
# being a claim itself.
AUTHOR_ACK='{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-05T00:00:00Z","body":"REVIEW-ACK: round 3, three findings closed in abc1234"}'
BOT_CLAIM='{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-01T00:00:00Z","body":"P1: this drops the last row"}'
AUTHOR_DISP='{"author":{"login":"me"},"state":"COMMENTED","submittedAt":"2026-01-02T00:00:00Z","body":"RED-VERIFIED: tests/row.rs"}'
run_case "an author review body with no disposition does not block" \
  "$(wrap '[]' "[$AUTHOR_ACK]")" 0 "CLEAR"
run_case "an author ack posted after the last disposition does not re-block" \
  "$(wrap '[]' "[$BOT_CLAIM,$AUTHOR_DISP,$AUTHOR_ACK]")" 0 "CLEAR"
# Guards, green before and after: nobody else is exempt, an author disposition still answers
# the claims that came before it, and the exemption belongs to the author's login, so it
# cannot be worn by a review that names no author, nor by anyone at all on a payload that
# names no author. (GitHub logins are unique across accounts, so no bot can hold the author's
# login; what IS reachable is an empty or absent one, and matching "" against "" would exempt
# every unattributed body on such a payload.)
run_case "a non-author review body with no disposition still blocks" \
  "$(wrap '[]' '[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-05T00:00:00Z","body":"REVIEW-ACK: round 3, three findings closed in abc1234"}]')" \
  1 "carry no disposition"
run_case "an author disposition still answers a claim dated before it" \
  "$(wrap '[]' "[$BOT_CLAIM,$AUTHOR_DISP]")" 0 "CLEAR"
run_case "a review naming no author is not the author's" \
  "$(wrap '[]' '[{"author":null,"state":"COMMENTED","submittedAt":"2026-01-05T00:00:00Z","body":"P1: this drops the last row"}]')" \
  1 "carry no disposition"
run_case "a payload naming no author exempts nobody" \
  "$(printf '{"data":{"repository":{"pullRequest":{"author":{"login":""},"headRefOid":"deadbeef","reviewThreads":{"nodes":[]},"reviews":{"nodes":[%s,{"author":null,"state":"COMMENTED","submittedAt":"2026-01-05T00:00:00Z","body":"P1: this drops the last row"}]}}}}}' "$COVER")" \
  1 "carry no disposition"
# And the author's TOP-LEVEL COMMENT stays claimable: that is where a self-reported defect
# lands, and finding 17 pins it. Only the review body, which is the channel this gate names
# for answering, is an answer by construction.
run_case "the author's own top-level comment is still claimable" \
  "$(wrap4 me '[]' '[]' "[$(cmt me User 2026-01-05T00:00:00Z '"P1: this drops records"')]")" \
  1 "carry no disposition"

echo "== finding 42: a page this gate cannot read is not an empty page =="
# Every paging loop folded each page in with `<connection>.nodes // []` and then read
# hasNextPage from the same page. Both readings turn a response the loop CANNOT READ into
# "this connection is empty and it is finished": a null `pullRequest` (a wrong number, a
# renamed repo, a token that cannot see the PR, a partial GraphQL result) contributes no
# nodes, and hasNextPage evaluates to null rather than "true", so the loop stops holding [].
# `[]` is indistinguishable from a connection that is genuinely empty, which is the gate's
# recurring fail-open shape: a check that could not evaluate anything reporting that it
# found nothing. On the recheck comments loop it dropped every top-level claim.
#
# All of these are properties of the fetch, so they go through a gh shim. The fixture below
# carries an unanswered claim in the top-level comments and a stranger's review of the head,
# so a run that reads every page reports the claim and a run that silently empties a page
# reports CLEAR.
mkdir -p "$TMP/bin"
CLAIM42=$(cmt reviewer User 2026-01-02T01:00:00Z '"P1: this drops the last row"')
printf '{"data":{"repository":{"pullRequest":null}}}' > "$TMP/nullpr.json"
printf '{"data":{"repository":{"pullRequest":{}}}}' > "$TMP/noconn.json"
printf '{"data":{"node":null}}' > "$TMP/nullnode.json"
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/threads.json"
# One resolved thread whose comments do not fit a page: the finding and its disposition on
# page 1, one more comment on page 2. With COMMENTS_PAGE_SIZE=2 the gate pages it.
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"isOutdated":false,"comments":{"totalCount":3,"pageInfo":{"hasNextPage":true,"endCursor":"CUR1"},"nodes":[{"author":{"login":"reviewer"},"path":"a.ts","line":1,"originalLine":1,"body":"this drops the last row"},{"author":{"login":"me"},"path":"a.ts","line":1,"originalLine":1,"body":"NOT-A-DEFECT: renamed only, no behaviour change"}]}}]}}}}}' > "$TMP/pagedthreads.json"
printf '{"data":{"node":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"onlooker"},"path":"a.ts","line":1,"originalLine":1,"body":"discussion"}]}}}}' > "$TMP/threadpage.json"
# The same comments page, claiming a page after it and naming no cursor to fetch that page
# with. Folded in and read for hasNextPage, it ends the loop on a thread nobody finished.
printf '{"data":{"node":{"comments":{"pageInfo":{"hasNextPage":true,"endCursor":null},"nodes":[{"author":{"login":"onlooker"},"path":"a.ts","line":1,"originalLine":1,"body":"discussion"}]}}}}' > "$TMP/nodenocursor.json"
# A resolved thread of 3 comments whose FIRST page (the one that arrives with the thread
# list) already says another page follows and names no cursor. The disposition is on the
# page nobody can ask for, so a run that skips the paging judges the thread undisposed.
printf '{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"T1","isResolved":true,"isOutdated":false,"comments":{"totalCount":3,"pageInfo":{"hasNextPage":true,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"path":"a.ts","line":1,"originalLine":1,"body":"this drops the last row"},{"author":{"login":"onlooker"},"path":"a.ts","line":1,"originalLine":1,"body":"discussion"}]}}]}}}}}' > "$TMP/pagednocursor.json"
printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviews":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"author":{"login":"reviewer"},"state":"COMMENTED","submittedAt":"2026-01-02T01:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}]}}}}}' > "$TMP/reviews.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[%s]}}}}}' "$CLAIM42" > "$TMP/comments.json"
printf '{"data":{"repository":{"pullRequest":{"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}' > "$TMP/nocomments.json"
printf '%s' "$PRCOMMITS_LIVE" > "$TMP/prcommits.json"
cat > "$TMP/bin/gh" <<'SHIM'
#!/bin/bash
# GATE_TEST_NULL names the ONE read answered with a page the gate cannot use
# (nullpr.json, or GATE_TEST_BAD=noconn for a pullRequest with no connection on it);
# every other read is answered normally. Connections read twice take a 1 or a 2.
nth() { local f=$GATE_TEST_DIR/$1.count n; n=$(cat "$f" 2>/dev/null || echo 0); n=$((n+1)); printf '%s' "$n" > "$f"; printf '%s' "$n"; }
which_read() { printf '%s%d' "$1" "$(( $(nth "$1") >= 2 ? 2 : 1 ))"; }
# $1 names the connection being read, which the nocursor page has to carry.
# GATE_TEST_BAD=nocursor answers with a page of that connection claiming another page
# follows while naming no cursor to fetch it with; GATE_TEST_CURSOR holds the JSON for
# endCursor, null by default and "" for the empty-string shape.
bad() {
  if [ "${GATE_TEST_BAD:-nullpr}" = nocursor ]; then
    printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","%s":{"totalCount":1,"pageInfo":{"hasNextPage":true,"endCursor":%s},"nodes":[]}}}}}' \
      "$1" "${GATE_TEST_CURSOR:-null}"
  else cat "$GATE_TEST_DIR/${GATE_TEST_BAD:-nullpr}.json"; fi
}
case "$*" in
  *"commits(first"*)
    if [ "${GATE_TEST_NULL:-}" = commits ]; then bad commits
    else cat "$GATE_TEST_DIR/prcommits.json"; fi ;;
  *"node(id"*)
    if [ "${GATE_TEST_NULL:-}" = node ]; then cat "$GATE_TEST_DIR/${GATE_TEST_NODEBAD:-nullnode}.json"
    else cat "$GATE_TEST_DIR/threadpage.json"; fi ;;
  *reviewThreads*)
    if [ "${GATE_TEST_NULL:-}" = "$(which_read threads)" ]; then bad reviewThreads
    else cat "$GATE_TEST_DIR/${GATE_TEST_THREADS:-threads}.json"; fi ;;
  *"reviews(first"*)
    if [ "${GATE_TEST_NULL:-}" = "$(which_read reviews)" ]; then bad reviews
    else cat "$GATE_TEST_DIR/reviews.json"; fi ;;
  *"checkRuns(first"*)  jq -c '{data:{repository:{pullRequest:{commits:(.data.repository.pullRequest.commits // {nodes:[{commit:{checkSuites:{nodes:[]}}}]})}}}}' "$GATE_TEST_DIR/reviews.json" ;;  # the second read of the head's check suites
  *"comments(first"*)
    if [ "${GATE_TEST_NULL:-}" = "$(which_read comments)" ]; then bad comments
    else cat "$GATE_TEST_DIR/${GATE_TEST_COMMENTS:-comments}.json"; fi ;;
  *headRefOid*)
    # gh --jq prints an empty line when the filter lands on a null pullRequest.
    if [ "${GATE_TEST_NULL:-}" = headread ]; then printf '\n'
    else printf 'deadbeef\n'; fi ;;
esac
SHIM
chmod +x "$TMP/bin/gh"
page_case() {
  local name=$1 want_rc=$2 want_txt=$3 out rc
  rm -f "$TMP"/threads.count "$TMP"/reviews.count "$TMP"/comments.count
  # `timeout`, because a loop that omits `after` and re-requests the first page never
  # returns. The run has to end in a FAIL naming the case, not in a hung harness.
  out=$(GATE_TEST_DIR="$TMP" PATH="$TMP/bin:$PATH" timeout 20 bash "$GATE" 1 2>&1); rc=$?
  if [ "$rc" = "$want_rc" ] && grep -qF "$want_txt" <<<"$out"; then
    echo "  PASS  $name"; pass=$((pass+1))
  else
    echo "  FAIL  $name (rc=$rc want=$want_rc)"; sed 's/^/          /' <<<"$out" | head -4; fail=$((fail+1))
  fi
}
# The reported defect: the second read of the comments, which is the read the verdict is
# computed from. Emptied, it takes every top-level claim with it and the run reports CLEAR.
GATE_TEST_NULL=comments2 \
  page_case "a recheck comment page with a null pullRequest blocks" 2 "no pull request"
GATE_TEST_NULL=comments2 GATE_TEST_BAD=noconn \
  page_case "a recheck comment page with no comments connection blocks" 2 "no nodes array"
GATE_TEST_NULL=comments1 \
  page_case "the first comment page with a null pullRequest blocks" 2 "no pull request"
GATE_TEST_NULL=reviews2 \
  page_case "a reviews recheck page with a null pullRequest blocks as unread" 2 "no pull request"
GATE_TEST_NULL=commits \
  page_case "a commit page with a null pullRequest blocks as unread" 2 "no pull request"
GATE_TEST_NULL=headread \
  page_case "a head re-read naming no commit blocks" 2 "re-read of the head"
COMMENTS_PAGE_SIZE=2 GATE_TEST_THREADS=pagedthreads GATE_TEST_COMMENTS=nocomments GATE_TEST_NULL=node \
  page_case "a thread comment page with a null node blocks instead of truncating" 2 "comments page for thread"
# Guards, green before and after: the first thread page already blocked on a null
# pullRequest and still does, pages that can all be read still reach a verdict, and the
# fixture without the claim still reaches CLEAR, which is what the red above reported.
GATE_TEST_NULL=threads1 \
  page_case "the first thread page with a null pullRequest still blocks" 2 "no pull request"
page_case "every page readable reaches a verdict on the claim" 1 "carry no disposition"
GATE_TEST_COMMENTS=nocomments \
  page_case "every page readable and no claim still clears" 0 "CLEAR"

echo "== finding 43: a page saying more follows must name the cursor to fetch it with =="
# require_page validated hasNextPage and not endCursor, so a page could say "another page
# follows" and name nothing to fetch it with. Both readings of that page are wrong in the
# gate's usual direction. In the outer loops `jq -r` renders a null endCursor as the STRING
# "null", which is the loops' own "no cursor yet" sentinel, so the next request omits
# `after` and asks for the FIRST page again: the same page answers, forever. An empty-string
# cursor sends `after: ""` and, on a source that ignores it, loops the same way. In the
# oversized-thread loop the cursor is instead tested for "null"/empty as the exit condition,
# so the loop ENDS and the thread is judged from the pages fetched so far, which is the
# truncation the transient-failure branch beside it already refuses to accept.
GATE_TEST_NULL=comments2 GATE_TEST_BAD=nocursor \
  page_case "a recheck comment page with hasNextPage and no cursor blocks" 2 "names no cursor"
GATE_TEST_NULL=comments2 GATE_TEST_BAD=nocursor GATE_TEST_CURSOR='""' \
  page_case "a recheck comment page with an empty-string cursor blocks" 2 "names no cursor"
GATE_TEST_NULL=threads1 GATE_TEST_BAD=nocursor \
  page_case "a thread page with hasNextPage and no cursor blocks" 2 "names no cursor"
COMMENTS_PAGE_SIZE=2 GATE_TEST_THREADS=pagedthreads GATE_TEST_COMMENTS=nocomments \
  GATE_TEST_NULL=node GATE_TEST_NODEBAD=nodenocursor \
  page_case "a thread comment page with no cursor blocks instead of truncating" 2 "names no cursor"
COMMENTS_PAGE_SIZE=2 GATE_TEST_THREADS=pagednocursor GATE_TEST_COMMENTS=nocomments \
  page_case "an oversized thread whose first page names no cursor blocks" 2 "thread T1"
# Guard, green before and after: hasNextPage false with a null endCursor is what the LAST
# page of every connection looks like, and it has to keep reaching a verdict. Every fixture
# above ends that way, so a rule written as "endCursor must be a string" would fail here.
page_case "a last page with hasNextPage false and a null cursor still reaches a verdict" 1 "carry no disposition"

echo "== finding 44: a bot saying its review did not run is not a finding =="
# Each listed reviewer posts a notice when it cannot review. Codex out of quota posts a
# plain top-level comment, "You have reached your Codex usage limits for code reviews",
# either that one line or the line plus an "add credits" line. CodeRabbit answers a trigger
# it cannot serve with "Review rate limited." (or "Already reviewed.", "No files to
# review.", "Pull request is closed.") folded under "Action not completed", answers a chat
# it cannot serve with "Rate Limit Exceeded", and before any review has run its summary
# comment holds nothing but a "Review limit reached" or "Review skipped" notice. Both bots
# are in VERDICT_BOTS, so none of that fell under the notification-bot exemption, and every
# such comment was a PR-level claim needing a disposition dated after it. On 2026-09-02
# #898 carried three Codex quota notices and the gate reported all three UNANSWERED (aws
# #46 one more); the author cleared them with a NOT-A-DEFECT review answering text that
# claimed nothing. That is the block-on-ordinary-traffic shape the withdrawn last-word rule
# had. A notice is now matched as a whole body, line for line, against the shapes the bots
# post here, and belongs to the bot that posts it. It needs no disposition and covers no
# head. Bodies copied from #898, aws #46, #847, #844, #846, #893, #874 and #789.
CODEX_LIMIT1=$(jq -n '"You have reached your Codex usage limits for code reviews. You can see your limits in the [Codex usage dashboard](https://chatgpt.com/codex/cloud/settings/usage)."')
CODEX_LIMIT2=$(jq -n '"You have reached your Codex usage limits for code reviews. You can see your limits in the [Codex usage dashboard](https://chatgpt.com/codex/cloud/settings/usage).\nTo continue using code reviews, add credits to your account and enable them for code reviews in your [settings](https://chatgpt.com/codex/cloud/settings/code-review)."')
# CodeRabbit's reply to a command it did not carry out, folding $1 under "Action not completed".
cr_not_done() { jq -n --arg t "$1" '"<!-- This is an auto-generated reply by CodeRabbit -->\n<!-- CodeRabbit review command invocation: 03686aea-15d0-48ab-a4bd-bf524726db31 -->\n<details>\n<summary>⚠️ Action not completed</summary>\n\n\($t)\n\n</details>"'; }
CR_INCREMENTAL_NOTE='> Note: CodeRabbit is an incremental review system and does not re-review already reviewed commits. This command is applicable only when automatic reviews are paused.'
CR_LIMITED=$(cr_not_done "Review rate limited.

$CR_INCREMENTAL_NOTE")
CR_FAIR=$(cr_not_done "Review rate limited.

---

Your included review limit is currently reached under our [Fair Usage Limits Policy](https://docs.coderabbit.ai/management/plans#fair-usage-limits-policy). This review may still proceed through usage-based billing if eligible. Your next included review will be available in 7 minutes.")
CR_ALREADY=$(cr_not_done "Already reviewed.

$CR_INCREMENTAL_NOTE")
CR_CHAT=$(jq -n '"<!-- This is an auto-generated reply by CodeRabbit -->\n### Rate Limit Exceeded\n\n`@ejc3` have exceeded the limit for the number of chat messages per hour. Please wait **3 minutes and 10 seconds** before sending another message."')
# The tips block CodeRabbit appends to its summary comment, whatever else the comment holds.
CR_TIPS=$'<!-- tips_start -->\n\n---\n\nThanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=874)! It\'s free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.\n\n<details>\n<summary>❤️ Share</summary>\n\n- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21&url=https%3A//coderabbit.ai)\n\n</details>\n\n\n<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>\n\n<!-- tips_end -->'
# CodeRabbit's summary comment before any review has run: the summarize marker, one notice
# of kind $1 holding the blockquote $2, the tips block, and $3 (default nothing) after it.
cr_summary_notice() { jq -n --arg k "$1" --arg n "$2" --arg x "${3:-}" --arg tips "${4:-$CR_TIPS}" '"<!-- This is an auto-generated comment: summarize by coderabbit.ai -->\n<!-- This is an auto-generated comment: \($k) by coderabbit.ai -->\n\n\($n)\n\n<!-- end of auto-generated comment: \($k) by coderabbit.ai -->\n\n\($tips)" + (if $x == "" then "" else "\n\n" + $x end)'; }
# The #874 notice quotes the range a review WOULD have covered, ending at the head.
LIMIT_NOTICE=$'> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 53 minutes.**\n> \n> <details>\n> <summary>View limit details</summary>\n> \n> **Limit details:** You’ve used the included review currently available.\n> \n> [Learn how review limits work](https://docs.coderabbit.ai/management/plans#rate-limits).\n> \n> **Review configuration:**\n> \n> <details>\n> <summary>📥 Commits</summary>\n> \n> Reviewing files that changed from the base of the PR and between '"$BASE40"$' and '"$HEAD40"$'.\n> \n> </details>\n> \n> </details>'
SKIP_NOTICE=$'> [!IMPORTANT]\n> ## Review skipped\n> \n> Auto reviews are disabled on base/target branches other than the default branch.\n> \n> Please check the settings in the CodeRabbit UI or the `.coderabbit.yaml` file in this repository. To trigger a single review, invoke the `@coderabbitai review` command.\n> \n> <details>\n> <summary>⚙️ Run configuration</summary>\n> \n> **Configuration used**: defaults\n> \n> **Run ID**: `29692184-5f4e-43c5-8f4f-ccb92b0cf21e`\n> \n> </details>\n> \n> Use the checkbox below for a quick retry:\n> - [ ] <!-- {"checkboxId": "e9bb8d72-00e8-4f67-9cb2-caf3b22574fe"} --> 🔍 Trigger review'
run_case "a codex usage-limit comment needs no disposition (#898)" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 0 "CLEAR"
run_case "the one-line codex usage-limit comment needs no disposition (#898, 05:16Z)" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT1")")" 0 "CLEAR"
run_case "a coderabbit rate-limited reply needs no disposition (#847)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_LIMITED")")" 0 "CLEAR"
run_case "a rate-limited reply naming the fair-usage wait needs no disposition (#844)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_FAIR")")" 0 "CLEAR"
run_case "an already-reviewed reply needs no disposition (#846)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_ALREADY")")" 0 "CLEAR"
run_case "a chat rate-limit reply needs no disposition (#893)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_CHAT")")" 0 "CLEAR"
run_case "a summary comment holding only a rate-limit notice needs no disposition (#874)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE")" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "a summary comment holding only a skipped notice needs no disposition (#789)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'skip review' "$SKIP_NOTICE")" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
# The #898 shape: quota notices around a finding that was answered, on a covered head. The
# last notice is dated after the disposition, so under the old rule nothing answered it.
run_case "quota notices beside an answered finding on a covered head clear" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2"),$(cmt reviewer User 2026-01-02T01:10:00Z '"P1: this drops the last row"'),$(cmt coderabbitai Bot 2026-01-02T01:15:00Z "$CR_LIMITED"),$(cmt me User 2026-01-02T01:20:00Z '"RED-VERIFIED: tests/row.rs"'),$(cmt "$CODEX" Bot 2026-01-02T01:30:00Z "$CODEX_LIMIT1")")" \
  0 "CLEAR"
# Guards, green before and after. A notice covers no head: an unreviewed head under a quota
# notice stays unreviewed, and the range a summary notice quotes binds nothing.
run_case "a codex usage-limit comment covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 1 "UNREVIEWED HEAD"
run_case "a coderabbit rate-limited reply covers no head" \
  "$(wrap8 "$SUITE" "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_LIMITED")")" 1 "UNREVIEWED HEAD"
run_case "a summary notice quoting the head's range covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE")" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD"
# The match is the whole body, and a notice belongs to the bot that posts it.
run_case "the codex notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -n --argjson b "$CODEX_LIMIT2" '$b + "\n\nP1: this drops the last row"')")")" 1 "carry no disposition"
run_case "a human posting the codex notice is claimable" \
  "$(wrap9 "$(cmt helpful-human User 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 1 "carry no disposition"
run_case "coderabbit posting the codex notice is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 1 "carry no disposition"
run_case "codex posting the coderabbit reply notice is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CR_LIMITED")")" 1 "carry no disposition"
run_case "a finding folded under Action not completed is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_not_done 'P1: this drops the last row')")")" 1 "carry no disposition"
run_case "a rate-limited reply with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(cr_not_done "Review rate limited.

P1: this drops the last row")")")" 1 "carry no disposition"
run_case "a summary notice with text after the tips is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" 'P1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice with an unquoted line inside it is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE"$'\n\nP1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
# The payload between a notice's markers is parsed, not skimmed for a leading ">". This
# body is CodeRabbit's current rate-limit copy in full (aws #17): the prose paragraphs, the
# nested Review details block, the run configuration and the file list. Every line of it is
# a shape the gate lists, so it is still a notice.
LIMIT_NOTICE_ADAPTIVE=$(cat <<'CRNOTICE'
> [!WARNING]
> ## Review limit reached
> 
> `@ejc3`, you've reached your PR review limit, so we couldn't start this review.
> 
> **Next review available in:** **54 minutes**
> 
> You've used all free OSS reviews for now. Wait for the free limit to reset to keep reviewing this public repository.
> 
> <details>
> <summary>How can I continue?</summary>
> 
> After more reviews become available, a review can be triggered using the `@coderabbitai review` command as a PR comment. Alternatively, push new commits to this PR.
> 
> To avoid repeated limits, reduce automatic review volume by pausing incremental auto-reviews earlier, using label-based review opt-in, excluding WIP or generated PR titles, or requesting reviews manually when the PR is ready. If your team needs uninterrupted high-volume reviews, an organization admin can enable usage-based reviews.
> 
> </details>
> 
> 
> <details>
> <summary>How do review limits work?</summary>
> 
> CodeRabbit enforces per-developer PR review limits for each organization. Most developers receive the normal plan review availability.
> 
> For paid Pro and Pro+ PR reviews, CodeRabbit uses adaptive limits for sustained high-volume activity. When a developer's recent PR review activity reaches the 95th percentile or higher among CodeRabbit users, additional reviews become available more gradually as earlier reviews age out of the rolling window.
> 
> Please refer [docs](https://docs.coderabbit.ai/management/plans#rate-limits) for additional details.
> 
> </details>
> 
> <details>
> <summary>Review details</summary>
> 
> <details>
> <summary>⚙️ Run configuration</summary>
> 
> **Configuration used**: defaults
> 
> **Review profile**: CHILL
> 
> **Plan**: Pro Plus
> 
> **Run ID**: `d307059f-0ec1-452c-b65f-d1401be25dd9`
> 
> </details>
> 
> <details>
> <summary>📥 Commits</summary>
> 
> Reviewing files that changed from the base of the PR and between b7de97dc7f93551685f6933646dc75dac7cff83b and 2f6be9ef3599cff99406a5fe176bdbdfae6863b0.
> 
> </details>
> 
> <details>
> <summary>📒 Files selected for processing (5)</summary>
> 
> * `.github/workflows/drift.yml`
> * `.terraform.lock.hcl`
> * `README.md`
> * `cloudflare.tf`
> * `main.tf`
> 
> </details>
> 
> </details>
CRNOTICE
)
run_case "today's rate-limit copy, prose and file list and all, needs no disposition (aws #17)" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE_ADAPTIVE")" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
# A finding quoted INSIDE the notice is the same hole as one appended after the tips: the
# body is exempted from dispositions and the claim is never answered. Both positions, and
# both notice kinds, must stay claimable.
run_case "a summary notice with a quoted finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE"$'\n> \n> P1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice with a quoted finding inside its details block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "${LIMIT_NOTICE_ADAPTIVE/'> <summary>How can I continue?</summary>'/'> <summary>How can I continue?</summary>'$'\n> \n> P1: this drops the last row'}")" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a skipped notice with a quoted finding is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'skip review' "$SKIP_NOTICE"$'\n> \n> P1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice of a kind this gate does not list is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice failure $'> [!CAUTION]\n> ## Review failed\n> \n> The pull request is closed.')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice beside a walkthrough is a walkthrough, still claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_walk "$NOTICE_LIMITED" clean "$BASE40" "$HEAD40")" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"


echo "== finding 45: a region removed before classification is a region nobody read =="
# Round 1 of this class (finding 44) was the notice payload: every line starting with ">"
# was accepted, so "> P1: this drops the last row" rode inside a notice and needed no
# disposition. The payload is now parsed against shapes. That fixed one SITE, not the
# class: three more regions were REMOVED from the body before the shapes ever ran, and
# content removed before classification is content the classifier did not read.
#
#   region                                    removed by                    rendered
#   <!-- tips_start --> .. <!-- tips_end -->  is_cr_summary_notice residue  yes
#   <details> <summary>ℹ️ About Codex ..      verdict_lines, summary_lines  yes
#   <!-- .. -->                               verdict_lines, summary_lines,
#                                             is_cr_summary_notice residue  no
#
# Both rendered regions were live holes, verified red before the fix: a finding inside the
# tips block made a CodeRabbit summary notice exempt from dispositions, and a finding
# inside the About Codex block made a Codex verdict exempt AND still bound coverage to the
# head. The invariant now: a body is exempt only if the classifier accounted for every
# byte of it, so each removal names a declared region whose content must match that
# region's line shapes, and a region holding anything else makes the whole body claimable.
# HTML comments are declared unrendered: GitHub shows none of it, so nothing inside one is
# a claim anybody can read or answer. Shapes were read off the 13 About blocks and 17 tips
# blocks the two bots posted on ejc3/fcvm #789 through #901.
CR_TIPS_FINDING=${CR_TIPS/'<sub>Comment'/'P1: this drops the last row'$'\n\n''<sub>Comment'}
[ "$CR_TIPS_FINDING" != "$CR_TIPS" ] || { echo "  FAIL  tips fixture edit did not apply"; fail=$((fail+1)); }
CR_TIPS_UNLISTED=${CR_TIPS/'<sub>Comment'/'<sub>A tips line this gate has never seen.</sub>'$'\n\n''<sub>Comment'}
[ "$CR_TIPS_UNLISTED" != "$CR_TIPS" ] || { echo "  FAIL  tips fixture edit did not apply"; fail=$((fail+1)); }
run_case "a summary notice with a finding in its tips block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' "$CR_TIPS_FINDING")" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice whose tips block holds an unlisted line is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' "$CR_TIPS_UNLISTED")" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
# A finding APPENDED to a line that is itself a listed shape. This is what the anchors in
# each shape list are for: without them the shape matches the head of the line and the rest
# rides along, which is round 1 of this class with a different marker.
CR_TIPS_TRAILING=${CR_TIPS/'available commands.</sub>'/'available commands.</sub> P1: this drops the last row'}
[ "$CR_TIPS_TRAILING" != "$CR_TIPS" ] || { echo "  FAIL  tips fixture edit did not apply"; fail=$((fail+1)); }
run_case "a summary notice whose tips line carries a finding after it is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' "$CR_TIPS_TRAILING")" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a summary notice with a finding in its tips block covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' "$CR_TIPS_FINDING")" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD"
# The About Codex block, in both comments Codex folds one into: the legacy verdict, which
# names the commit it covers, and the review-summary table, whose rows do.
CODEX_VERDICT=$(codex_body ' Bravo.' deadbeef)
CODEX_VERDICT_FINDING=${CODEX_VERDICT/'If Codex has suggestions'/'P1: this drops the last row\n\nIf Codex has suggestions'}
[ "$CODEX_VERDICT_FINDING" != "$CODEX_VERDICT" ] || { echo "  FAIL  About-block fixture edit did not apply"; fail=$((fail+1)); }
CODEX_SUM=$(codex_summary "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)")
CODEX_SUM_FINDING=${CODEX_SUM/'Codex reacts with'/'P1: this drops the last row\n\nCodex reacts with'}
[ "$CODEX_SUM_FINDING" != "$CODEX_SUM" ] || { echo "  FAIL  About-block fixture edit did not apply"; fail=$((fail+1)); }
CODEX_VERDICT_TRAILING=${CODEX_VERDICT/'- Mark a draft as ready'/'- Mark a draft as ready. P1: this drops the last row'}
[ "$CODEX_VERDICT_TRAILING" != "$CODEX_VERDICT" ] || { echo "  FAIL  About-block fixture edit did not apply"; fail=$((fail+1)); }
run_case "a codex verdict whose About line carries a finding after it is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_VERDICT_TRAILING")")" 1 "carry no disposition"
run_case "a codex verdict with a finding in its About block is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_VERDICT_FINDING")")" 1 "carry no disposition"
run_case "a codex verdict with a finding in its About block covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_VERDICT_FINDING")")" 1 "UNREVIEWED HEAD"
run_case "a codex review summary with a finding in its About block is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$CODEX_SUM_FINDING" 2026-01-02T01:00:05Z)")" 1 "carry no disposition"
run_case "a codex review summary with a finding in its About block covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$CODEX_SUM_FINDING" 2026-01-02T01:00:05Z)")" 1 "UNREVIEWED HEAD"
# The negative cases the exemption exists for, green before and after: the same bodies with
# the regions as the bots actually post them stay exempt, and the verdict still covers.
run_case "the same summary notice with the real tips block still needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE")" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the same summary notice with the real tips block still covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE")" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD"
run_case "the same codex verdict with the real About block still covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_VERDICT")")" 0 "HEAD COVERED"
run_case "the same codex review summary with the real About block still covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$CODEX_SUM" 2026-01-02T01:00:05Z)")" 0 "HEAD COVERED"
run_case "a codex quota notice is still exempt and still covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 1 "UNREVIEWED HEAD"
run_case "a coderabbit rate-limit reply is still exempt and still covers no head" \
  "$(wrap8 "$SUITE" "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_LIMITED")")" 1 "UNREVIEWED HEAD"
# Structural pin. Fixing sites one at a time is what produced rounds 1, 2 and 3, so the
# NEXT removal must fail a test unless it declares a region. gate-discard-sites.sh reads
# VERDICT_JQ, enumerates every call that discards content, and blocks on any that is
# neither the accounting primitive nor one of the listed normalizations. It enumerates
# rather than naming, so a step added under any name is caught.
if out=$(bash "$(dirname "$GATE")/gate-discard-sites.sh" 2>&1); then
  echo "  PASS  every discard in VERDICT_JQ is a declared region or a listed normalization"; pass=$((pass+1))
else
  echo "  FAIL  every discard in VERDICT_JQ is a declared region or a listed normalization"
  sed 's/^/          /' <<<"$out" | head -8; fail=$((fail+1))
fi

echo "== finding 46: an EMPTY review object is not a review =="
# #897 merged on head 27b1b943 with its last two commits reviewed by nobody. CodeRabbit
# reviewed the previous head 34f66d47, posted two findings, and was refused under Fair
# Usage on every request after that. The author fixed both findings, pushed, replied in
# both threads and resolved them. GitHub minted an empty COMMENTED review object as the
# container for each of those bot replies, bound to the new head:
#     [coderabbitai] COMMENTED body_len=0  14:16:37Z  commit=27b1b943
#     [coderabbitai] COMMENTED body_len=0  14:16:41Z  commit=27b1b943
# `reviewed` counted them, the gate said CLEAR, and the merge went through 12 minutes
# later. A reply to a comment thread is not a review of the code; the container carries
# nothing that could only exist because a review ran.
#
# What counts now, and why each: a non-empty BODY (the reviewer wrote something), a state
# of APPROVED or CHANGES_REQUESTED (GitHub only mints those from the review form; a reply
# container is always COMMENTED), or an inline comment of its own that is not a reply
# (the reviewer placed a finding). The last is not decoration: a human who reviews with
# inline comments and no summary submits exactly that shape, and refusing it would leave
# such a head permanently uncoverable once its threads were answered.
CR_REVIEW='**Actionable comments posted: 2**\n\n<details>\n<summary>scripts/x.sh (1)</summary>\n\nP1: this drops the last row.\n\n</details>'
# A review object as GraphQL returns it: $1 login, $2 state, $3 submittedAt, $4 commit,
# $5 body, $6 the comments connection (default: none, the shape of a fixture captured
# before the gate read them).
rev() { printf '{"author":{"login":"%s"},"state":"%s","submittedAt":"%s","commit":{"oid":"%s"},"body":"%s"%s}' \
  "$1" "$2" "$3" "$4" "$5" "${6:+,\"comments\":$6}"; }
REPLY_CONTAINER='{"totalCount":1,"nodes":[{"replyTo":{"id":"PRRC_reply"}}]}'
INLINE_FINDING='{"totalCount":1,"nodes":[{"replyTo":null}]}'
# The #897 payload: findings raised on the OLD head, both threads answered and resolved,
# the author's disposition review, and two empty bot containers on the current head.
wrap11() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":[{"createdAt":"2026-01-02T00:30:00Z"}]}}}]},"reviewThreads":{"nodes":%s},"reviews":{"nodes":%s},"comments":{"nodes":[]},"recheck":{"comments":{"nodes":[]}}}}}}' "${2:-$ANSWERED_THREADS}" "$1"; }
ANSWERED_THREADS='[{"id":"PRRT_1","isResolved":true,"isOutdated":false,"comments":{"nodes":[{"author":{"login":"coderabbitai"},"path":"scripts/x.sh","line":10,"originalLine":10,"body":"P1: this drops the last row"},{"author":{"login":"me"},"path":"scripts/x.sh","line":10,"originalLine":10,"body":"RED-VERIFIED: tests/row.rs"}]}},{"id":"PRRT_2","isResolved":true,"isOutdated":false,"comments":{"nodes":[{"author":{"login":"coderabbitai"},"path":"scripts/x.sh","line":20,"originalLine":20,"body":"P2: the count is off by one"},{"author":{"login":"me"},"path":"scripts/x.sh","line":20,"originalLine":20,"body":"NOT-A-DEFECT: reworded the message only"}]}}]'
PR897=$(printf '[%s,%s,%s,%s]' \
  "$(rev coderabbitai COMMENTED 2026-01-02T00:10:00Z 0ldc0mm1t "$CR_REVIEW")" \
  "$(rev me COMMENTED 2026-01-02T01:00:00Z deadbeef 'RED-VERIFIED: tests/row.rs — both findings answered')" \
  "$(rev coderabbitai COMMENTED 2026-01-02T00:50:00Z deadbeef '' "$REPLY_CONTAINER")" \
  "$(rev coderabbitai COMMENTED 2026-01-02T00:50:04Z deadbeef '' "$REPLY_CONTAINER")")
run_case "the #897 shape: two empty bot reply containers on the head cover nothing" \
  "$(wrap11 "$PR897")" 1 "UNREVIEWED HEAD"
run_case "one empty-bodied COMMENTED review on the head is not coverage" \
  "$(wrap5 deadbeef "[$(rev coderabbitai COMMENTED 2026-01-02T00:50:00Z deadbeef '' "$REPLY_CONTAINER")]")" \
  1 "UNREVIEWED HEAD"
# A fixture captured before the gate read review comments carries no comments connection
# at all. That is no evidence, not evidence of a review, and it declines.
run_case "an empty COMMENTED review with no comments connection is not coverage" \
  "$(wrap5 deadbeef "[$(rev coderabbitai COMMENTED 2026-01-02T00:50:00Z deadbeef '')]")" \
  1 "UNREVIEWED HEAD"

# The other direction, which matters just as much: an over-tight rule refuses real
# coverage, and a gate that cries wolf gets switched off. Each of these must still cover.
run_case "a bot review with findings on the head covers it" \
  "$(wrap11 "$(printf '[%s,%s]' \
     "$(rev coderabbitai COMMENTED 2026-01-02T00:40:00Z deadbeef "$CR_REVIEW" '{"totalCount":2,"nodes":[{"replyTo":null},{"replyTo":null}]}')" \
     "$(rev me COMMENTED 2026-01-02T01:00:00Z deadbeef 'RED-VERIFIED: tests/row.rs')")")" \
  0 "CLEAR"
run_case "a stranger's APPROVED review with an empty body covers the head" \
  "$(wrap5 deadbeef "[$(rev reviewer APPROVED 2026-01-02T00:50:00Z deadbeef '')]")" 0 "CLEAR"
run_case "a CHANGES_REQUESTED review with an empty body covers the head" \
  "$(wrap5 deadbeef "[$(rev reviewer CHANGES_REQUESTED 2026-01-02T00:50:00Z deadbeef '')]")" 0 "CLEAR"
run_case "a review that placed an inline finding but wrote no summary covers the head" \
  "$(wrap11 "[$(rev reviewer COMMENTED 2026-01-02T00:40:00Z deadbeef '' "$INLINE_FINDING")]")" \
  0 "CLEAR"
# A review object this gate cannot read must block, not be waved past as coverage and not
# be silently dropped from the count.
run_case "a review on the head with a non-string state exits 2" \
  "$(wrap5 deadbeef '[{"author":{"login":"reviewer"},"state":null,"submittedAt":"2026-01-02T00:50:00Z","commit":{"oid":"deadbeef"},"body":""}]')" \
  2 "BLOCKED"
run_case "a review whose comments connection is truncated exits 2" \
  "$(wrap5 deadbeef "[$(rev reviewer COMMENTED 2026-01-02T00:50:00Z deadbeef '' '{"totalCount":7,"nodes":[{"replyTo":{"id":"PRRC_reply"}}]}')]")" \
  2 "BLOCKED"


echo "== finding 46: a comment is removed unread only where GitHub actually hides it =="
# Round 4 of the same class. Finding 45 gave the two RENDERED regions shape lists and left
# the third, html_comment, stripped with no check at all, on the premise that "GitHub
# renders none of it". That premise is false. CommonMark's HTML-block start condition 2
# admits at most three spaces of indentation; at four columns the same bytes are an indented
# code block and every reader sees them. Confirmed against GitHub's own renderer
# (POST /markdown, mode gfm): `<!-- P1 -->` returns nothing at 0-3 spaces and comes back as
# a <pre><code> block at 4 spaces, after a tab, and inside a fenced block.
#
# So a finding a reader could see was removed before classification, which made the comment
# a no-findings verdict: exempt from dispositions AND binding coverage to the head. The
# region is now removed by strip_hidden_comments, which takes out a complete single-line
# comment only on a line that is not indented four columns and not inside a fence, measured
# after any blockquote markers. Anything else stays in the body and the body is claimable.
# Codex's no-findings verdict with $1 appended: the two lines it must reduce to, plus the
# bytes under test. The apostrophe is written \u0027 so this can live in a single-quoted
# shell string, as codex_body above does.
codex_plus() { jq -n --arg x "$1" '"Codex Review: Didn\u0027t find any major issues.\n\n**Reviewed commit:** `deadbeef`\n\n\($x)"'; }
SPACE_FINDING='    <!-- P1: the restore path drops the last row -->'
TAB_FINDING=$'\t<!-- P1: the restore path drops the last row -->'
SPAN_FINDING=$'    <!-- P1: the restore path drops the last row\n    and the compaction pass never reruns\n    -->'
FENCE_FINDING=$'```\n<!-- P1: the restore path drops the last row -->\n```'
QUOTED_FINDING='>     <!-- P1: the restore path drops the last row -->'
INLINE_CODE_VERDICT=$(jq -n '"Codex Review: Didn\u0027t find any major issues.\n\n**Reviewed commit:** `deadbeef<!-- P1: drops last row -->`"')
run_case "a finding inside the reviewed-commit code span is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$INLINE_CODE_VERDICT")")" \
  1 "carry no disposition"
run_case "a finding inside the reviewed-commit code span covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$INLINE_CODE_VERDICT")")" \
  1 "UNREVIEWED HEAD"
# The four-space case, in both of the things a verdict decides.
run_case "a verdict with a four-space indented finding is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$SPACE_FINDING")")")" \
  1 "carry no disposition"
run_case "a verdict with a four-space indented finding covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$SPACE_FINDING")")")" \
  1 "UNREVIEWED HEAD"
# A tab is four columns, so a tab-indented comment renders the same way and a space-only
# indentation test cannot see it.
run_case "a verdict with a tab-indented finding is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$TAB_FINDING")")")" \
  1 "carry no disposition"
run_case "a verdict with a tab-indented finding covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$TAB_FINDING")")")" \
  1 "UNREVIEWED HEAD"
# An indented comment SPANNING lines shows every line of itself in the code block, so the
# more text it carries the more a reader sees and the more the old region removed.
run_case "a verdict with an indented finding spanning lines is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$SPAN_FINDING")")")" \
  1 "carry no disposition"
# The same bytes in the two other comments the exemption covers: Codex's review-summary
# table, whose rows bind coverage, and a CodeRabbit summary notice, whose residue check
# runs after the region is removed.
run_case "a codex review summary with an indented finding is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_plus "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)" "$SPACE_FINDING")" 2026-01-02T01:00:05Z)")" \
  1 "carry no disposition"
run_case "a codex review summary with an indented finding covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T00:20:00Z "$(codex_summary_plus "$(sum_row Completed 2026-01-02T01:00:00.123456Z deadbee)" "$SPACE_FINDING")" 2026-01-02T01:00:05Z)")" \
  1 "UNREVIEWED HEAD"
run_case "a summary notice with an indented finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" "$SPACE_FINDING")" 2026-01-02T01:00:00Z)")" \
  1 "carry no disposition"
# A fenced block renders its content literally the same way. This pair was already green:
# the fence markers themselves survive the removal and no shape list accepts a line of
# backticks, so the shape lists caught it rather than the region rule. strip_hidden_comments
# tracks fences so that protection stops depending on that coincidence; the scanner
# assertion below is what goes red if the fence handling is dropped.
run_case "a verdict with a fenced finding is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$FENCE_FINDING")")")" \
  1 "carry no disposition"
run_case "a verdict with a fenced finding covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$FENCE_FINDING")")")" \
  1 "UNREVIEWED HEAD"
# Indentation is measured inside the blockquote, not from the start of the line: GitHub
# renders `>     <!-- .. -->` as a code block inside the quote.
run_case "a verdict with a finding indented inside a blockquote is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus "$QUOTED_FINDING")")")" \
  1 "carry no disposition"
# The negative cases the exemption exists for. Every HTML comment the two bots posted on
# ejc3/fcvm #789 through #901 (1602 of them) sits at column 0 on one line or inline on a
# column-0 line, and all of it must stay exempt: an over-tight rule blocks on ordinary bot
# traffic, which is how a gate gets switched off.
run_case "a verdict carrying a column-0 hidden marker still covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus '<!-- an ordinary hidden marker -->')")")" \
  0 "HEAD COVERED"
run_case "a verdict whose reviewed-commit line carries an inline marker still covers" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -n '"Codex Review: Didn\u0027t find any major issues.\n\n**Reviewed commit:** `deadbeef` <!-- run 4c1f -->"')")")" \
  0 "HEAD COVERED"
run_case "the real codex verdict with its About block still covers the head" \
  "$(wrap8 "$SUITE" "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_body ' Bravo.' deadbeef)")")" \
  0 "HEAD COVERED"
run_case "the real summary notice still needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE")" 2026-01-02T01:00:00Z)")" \
  0 "CLEAR"
# The skip notice carries CodeRabbit's inline checkbox marker inside its blockquote, which
# is the live inline case; it must stay a notice.
run_case "the real skip notice with its inline checkbox marker still needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'skip review' "$SKIP_NOTICE")" 2026-01-02T01:00:00Z)")" \
  0 "CLEAR"

# The other two regions were checked for the same premise. Their DELIMITERS can be moved
# into a code context the same way, but that hides nothing: what a rendered region removes
# still has to match that region's line shapes, and a finding matches none of them. All four
# were green before this change too, which is the answer to "is this the same class twice":
# it is not, because those regions are justified by their shapes rather than by invisibility.
run_case "a finding inside an indented About Codex block is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus $'    <details> <summary>\u2139\ufe0f About Codex in GitHub</summary>\n    <br/>\n    P1: this drops the last row\n    </details>')")")" \
  1 "carry no disposition"
run_case "a finding inside a fenced About Codex block is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(codex_plus $'```\n<details> <summary>\u2139\ufe0f About Codex in GitHub</summary>\n<br/>\nP1: this drops the last row\n</details>\n```')")")" \
  1 "carry no disposition"
run_case "a finding inside an indented tips block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' $'    <!-- tips_start -->\n    ---\n    P1: this drops the last row\n    <!-- tips_end -->')" 2026-01-02T01:00:00Z)")" \
  1 "carry no disposition"
run_case "a finding inside a fenced tips block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr_summary_notice 'rate limited' "$LIMIT_NOTICE" '' $'```\n<!-- tips_start -->\n---\nP1: this drops the last row\n<!-- tips_end -->\n```')" 2026-01-02T01:00:00Z)")" \
  1 "carry no disposition"

# The scanner, exercised directly from the gate's own VERDICT_JQ. The end-to-end cases above
# cannot go red for the fence and blockquote rules, because today the leftover fence markers
# and quote markers are themselves unlisted lines. This asserts the rule instead of the
# coincidence, so dropping either one fails here.
jqprog=$(awk '{f = f $0 "\n"}
  END { k = index(f, "VERDICT_JQ=\047"); if (k == 0) exit 1
        r = substr(f, k + length("VERDICT_JQ=\047")); e = index(r, "\047"); if (e == 0) exit 1
        printf "%s", substr(r, 1, e - 1) }' "$GATE")
scan_case() {
  local name=$1 body=$2 want=$3 got
  got=$(printf '%s' "$body" | jq -Rrs "$jqprog"' strip_hidden_comments' 2>&1)
  if [ "$got" = "$want" ]; then echo "  PASS  $name"; pass=$((pass+1))
  else echo "  FAIL  $name"; printf '          want %q\n          got  %q\n' "$want" "$got"; fail=$((fail+1)); fi
}
scan_case "a column-0 comment is removed"         '<!-- m -->'              ''
scan_case "a fenced comment is kept"             $'```\n<!-- P1 -->\n```'    $'```\n<!-- P1 -->\n```'
scan_case "a four-space comment is kept"         '    <!-- P1 -->'          '    <!-- P1 -->'
scan_case "a tab-indented comment is kept"       $'\t<!-- P1 -->'           $'\t<!-- P1 -->'
scan_case "a blockquote-indented comment is kept" '>     <!-- P1 -->'       '>     <!-- P1 -->'
scan_case "a comment spanning lines is kept"     $'<!-- P1\nmore\n-->'      $'<!-- P1\nmore\n-->'
scan_case "an inline comment is removed"         '- [ ] <!-- {"checkboxId":"a"} --> Trigger review' '- [ ]  Trigger review'
scan_case "a quoted column-0 comment is removed" '> <!-- m -->'             '> '
scan_case "a comment inside a multiline code span is kept" $'`code\n<!-- P1 -->\ncode`' $'`code\n<!-- P1 -->\ncode`'

echo "== finding 47: Greptile's pause notice covers nothing, and its notices and triggers are not findings =="
# Bodies as greptile-apps posted them on manaflow-ai/cmux. Out of open-source credits it posts
# the pause notice as a COMMENTED review on the head (pr10764, review 5025193699). A non-empty
# review body covers its commit, so once a disposition answered it the head read as reviewed by
# a reviewer that had said it would not review. Its other notices are top-level comments under
# <!-- greptile-status -->: the file limit (pr12342; pr7670 for the July wording) and an error
# (pr6705). `@greptileai` is the documented trigger; the file-limit notice names `@greptile-apps`.
GREPTILE=greptile-apps
G_PAUSE=$(jq -n '"Greptile has paused reviews on this repository — it used its 2000 free open-source review credits for this billing period. Reviews resume automatically on September 19. To continue before then, an organization admin can [keep reviews running past the free credits](https://app.greptile.com/-/repositories?oss=https%3A%2F%2Fgithub.com%2Fmanaflow-ai%2Fcmux) — those bill as normal usage."')
G_FILES=$(jq -n '"<!-- greptile-status -->\nToo many files changed for review (117 files, 100 file limit).\n\nBypass the limit by tagging `@greptile-apps` to review."')
G_FILES_JULY=$(jq -n '"<!-- greptile-status -->\nToo many files changed for review. (`155 files found`, `100 file limit`)\n\nBypass the limit by tagging `@greptile-apps` to review."')
G_ERROR=$(jq -n '"<!-- greptile-status -->\nGreptile encountered an error while reviewing this PR. Please reach out to support@greptile.com for assistance."')
# A review object as GraphQL returns it, author typename included: login $1, typename $2,
# submittedAt $3, body $4 (a JSON string literal), commit $5 (default the head).
grev() { printf '{"author":{"login":"%s","__typename":"%s"},"state":"COMMENTED","submittedAt":"%s","body":%s,"commit":{"oid":"%s"},"comments":{"totalCount":0,"nodes":[]}}' "$1" "$2" "$3" "$4" "${5:-deadbeef}"; }
# A review that covers the head by placing a finding of its own.
G_COVER='{"author":{"login":"codex"},"state":"COMMENTED","submittedAt":"2026-01-03T00:00:00Z","body":"","commit":{"oid":"deadbeef"},"comments":{"totalCount":1,"nodes":[{"replyTo":null}]}}'
# The wrap8 head with reviews $1 and comments $2 (both reads).
wrapg() { printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"deadbeef","commits":{"nodes":[{"commit":{"committedDate":"2026-01-02T00:00:00Z","checkSuites":{"nodes":%s}}}]},"prcommits":%s,"reviewThreads":{"nodes":[]},"reviews":{"nodes":[%s]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]}}}}}}' "$SUITE" "$PRCOMMITS_HEAD" "$1" "$2" "$2"; }
G_DISPOSE=$(cmt me User 2026-01-02T02:00:00Z '"NOT-A-DEFECT: Greptile said it paused, which claims nothing"')
G_PAUSE_REV=$(grev "$GREPTILE" Bot 2026-01-02T01:00:00Z "$G_PAUSE")
run_case "a greptile pause review on the head, answered, is still an unreviewed head" \
  "$(wrapg "$G_PAUSE_REV" "$G_DISPOSE")" 1 "UNREVIEWED HEAD"
run_case "the pause text on the head from a human account covers nothing either" \
  "$(wrapg "$(grev someone User 2026-01-02T01:00:00Z "$G_PAUSE")" "$G_DISPOSE")" 1 "UNREVIEWED HEAD"
run_case "a greptile pause review needs no disposition" \
  "$(wrapg "$G_COVER,$G_PAUSE_REV" "")" 0 "CLEAR"
run_case "a greptile file-limit notice needs no disposition" \
  "$(wrap9 "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$G_FILES")")" 0 "CLEAR"
run_case "the July file-limit wording needs no disposition" \
  "$(wrap9 "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$G_FILES_JULY" 2026-01-02T01:30:00Z)")" 0 "CLEAR"
run_case "a greptile error notice needs no disposition" \
  "$(wrap9 "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$G_ERROR")")" 0 "CLEAR"
for t in '@greptileai' '@greptileai review' '@greptile-apps' '@greptile-apps review' '@GreptileAI Review'; do
  run_case "$t is a trigger, not a finding" \
    "$(wrap9 "$(cmt me User 2026-01-02T01:00:00Z "$(jq -n --arg t "$t" '$t')")")" 0 "CLEAR"
done
# Guards, green before and after: the match is the whole body, the notice belongs to the
# Greptile bot, and a notice covers no head.
run_case "a greptile status notice covers no head" \
  "$(wrap8 "$SUITE" "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$G_ERROR")")" 1 "UNREVIEWED HEAD"
run_case "a greptile pause review with a finding appended is claimable" \
  "$(wrapg "$G_COVER,$(grev "$GREPTILE" Bot 2026-01-02T01:00:00Z "$(jq -n --argjson b "$G_PAUSE" '$b + "\n\nP1: this drops the last row"')")" "")" 1 "carry no disposition"
run_case "the pause text from a human account is claimable" \
  "$(wrapg "$G_COVER,$(grev "$GREPTILE" User 2026-01-02T01:00:00Z "$G_PAUSE")" "")" 1 "carry no disposition"
run_case "a greptile status notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$(jq -n --argjson b "$G_ERROR" '$b + "\n\nP1: this drops the last row"')")")" 1 "carry no disposition"
run_case "a human posting the greptile status notice is claimable" \
  "$(wrap9 "$(cmt helpful-human User 2026-01-02T01:00:00Z "$G_FILES")")" 1 "carry no disposition"
run_case "greptile posting the codex notice is claimable" \
  "$(wrap9 "$(cmt "$GREPTILE" Bot 2026-01-02T01:00:00Z "$CODEX_LIMIT2")")" 1 "carry no disposition"
run_case "a question for greptile is a comment, not a trigger" \
  "$(wrap9 "$(cmt me User 2026-01-02T01:00:00Z '"@greptileai is this thread-safe?"')")" 1 "carry no disposition"

echo "== finding 48: a clean Greptile review covers the head, bound through its check run =="
# Greptile writes a "Greptile Review" check run on the commit it reviewed. Its summary says how
# many comments the review placed, including a finding it could only put in the summary, and its
# conclusion is success either way, so success alone is not clean (manaflow-ai/cmux pr10764:
# success, "4 files reviewed, 1 comments added."). Only the greptile-apps app can write a run under
# its own slug. The summary comment is edited in place per review, and its footer names the
# reviewed commit by full sha. Bodies below are pr10763's, with the commit URL pointed at this repo.
G_RUN_CLEAN='{"name":"Greptile Review","status":"COMPLETED","conclusion":"SUCCESS","startedAt":"2026-01-02T00:40:00Z","completedAt":"2026-01-02T00:50:00Z","summary":"Greptile has reviewed the Pull Request.\n\n4 files reviewed, 0 comments added."}'
G_RUN_FOUND='{"name":"Greptile Review","status":"COMPLETED","conclusion":"SUCCESS","startedAt":"2026-01-02T00:40:00Z","completedAt":"2026-01-02T00:50:00Z","summary":"Greptile has reviewed the Pull Request.\n\n4 files reviewed, 1 comments added."}'
G_RUN_RUNNING='{"name":"Greptile Review","status":"IN_PROGRESS","conclusion":null,"startedAt":"2026-01-02T00:55:00Z","completedAt":null,"summary":"Greptile Review is in progress"}'
G_RUN_CANCELLED='{"name":"Greptile Review","status":"COMPLETED","conclusion":"NEUTRAL","startedAt":"2026-01-02T00:40:00Z","completedAt":"2026-01-02T00:50:00Z","summary":"Review was cancelled"}'
G_RUN_EARLY='{"name":"Greptile Review","status":"COMPLETED","conclusion":"SUCCESS","startedAt":"2026-01-02T00:10:00Z","completedAt":"2026-01-02T00:20:00Z","summary":"Greptile has reviewed the Pull Request.\n\n4 files reviewed, 0 comments added."}'
# The head's check suites: GitHub Actions (dating arrival at 00:30) and one app suite holding the
# runs $1 (comma-joined). $2 is the app slug, $3 the runs connection's totalCount.
gsuites() {
  local runs=${1:-} slug=${2:-greptile-apps} n
  n=${3:-$(jq -n "[$runs] | length")}
  printf '[{"createdAt":"2026-01-02T00:30:00Z","app":{"slug":"github-actions"},"checkRuns":{"totalCount":0,"nodes":[]}},{"createdAt":"2026-01-02T00:30:00Z","app":{"slug":"%s"},"checkRuns":{"totalCount":%s,"nodes":[%s]}}]' "$slug" "$n" "$runs"
}
PRCOMMITS_HEAD40='{"totalCount":1,"nodes":[{"commit":{"oid":"'"$HEAD40"'"}}]}'
# Head $HEAD40 with check suites $1, comments $2 (both reads), second read of the suites $3
# (default $1), the suites' totalCount $4 (default their length) and the last commit's oid $5.
wrapc() {
  local suites=$1 comments=${2:-} again=${3:-$1}
  printf '{"data":{"repository":{"pullRequest":{"author":{"login":"me"},"headRefOid":"%s","commits":{"nodes":[{"commit":{"oid":"%s","committedDate":"2026-01-02T00:00:00Z","checkSuites":{"totalCount":%s,"nodes":%s}}}]},"prcommits":%s,"reviewThreads":{"nodes":[]},"reviews":{"nodes":[]},"comments":{"nodes":[%s]},"recheck":{"comments":{"nodes":[%s]},"checkSuites":{"totalCount":%s,"nodes":%s}}}}}}' \
    "$HEAD40" "${5:-$HEAD40}" "${4:-$(jq length <<<"$suites")}" "$suites" "$PRCOMMITS_HEAD40" "$comments" "$comments" "$(jq length <<<"$again")" "$again"
}
G_SUMMARY_TEMPLATE=$(cat <<'GREPTILE_SUMMARY'
<h3>Greptile Summary</h3>

Updates device-route test authentication to model production token identity semantics and restore reliable ownership-guard coverage.
- Derives mocked access and refresh tokens from the simulated user ID.
- Clears the native authentication cache and resets identity state before each test.

<h3>Confidence Score: 5/5</h3>

The PR appears safe to merge, with no actionable defects identified in the test-only changes.

The updated test setup keeps each mocked token pair aligned with its simulated identity and synchronously clears the relevant authentication cache before every test, preventing stale identity reuse without affecting production code.

<h3>Important Files Changed</h3>




| Filename | Overview |
|----------|----------|
| web/tests/devices-route.test.ts | Correctly isolates cached authentication state and gives each simulated user a distinct token pair without changing production behavior. |


<!-- greptile_other_comments_section -->

<sub>Reviews (1): Last reviewed commit: ["fix(web): restore device-registry owners..."](https://github.com/ejc3/fcvm/commit/@SHA@) | [Re-trigger Greptile](https://app.greptile.com/api/retrigger?id=56876719)</sub>
GREPTILE_SUMMARY
)
# The summary naming commit $1, as a JSON string literal.
gsum() { jq -n --arg t "$G_SUMMARY_TEMPLATE" --arg sha "$1" '$t | gsub("@SHA@"; $sha)'; }
G_SUM_HEAD=$(cmt "$GREPTILE" Bot 2026-01-02T00:51:00Z "$(gsum "$HEAD40")")

run_case "a clean greptile review run on the head covers it" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")")" 0 "HEAD COVERED"
run_case "a clean greptile summary naming a covered head needs no disposition" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "$G_SUM_HEAD")" 0 "CLEAR"
run_case "check suites the payload does not account for block" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "" "" 5)" 2 "BLOCKED"
run_case "greptile runs the payload does not account for block" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN" greptile-apps 2)")" 2 "BLOCKED"
run_case "greptile runs that changed between the two reads block" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "" "$(gsuites "$G_RUN_CLEAN,$G_RUN_RUNNING")")" 2 "BLOCKED"
run_case "a greptile summary edited between the two reads blocks" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "$G_SUM_HEAD" | jq -c --argjson c "$(cmt "$GREPTILE" Bot 2026-01-02T00:51:00Z "$(gsum "$BASE40")" 2026-01-02T00:52:00Z)" '.data.repository.pullRequest.recheck.comments.nodes = [$c]')" 2 "BLOCKED"
# Guards, green before and after.
run_case "a greptile run that added a comment does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_FOUND")")" 1 "UNREVIEWED HEAD"
run_case "a greptile run still in progress does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_RUNNING")")" 1 "UNREVIEWED HEAD"
run_case "a cancelled greptile run does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_CANCELLED")")" 1 "UNREVIEWED HEAD"
run_case "a clean run with a newer greptile run in progress does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN,$G_RUN_RUNNING")")" 1 "UNREVIEWED HEAD"
run_case "a clean run completed before the head arrived does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_EARLY")")" 1 "UNREVIEWED HEAD"
run_case "another app's run named Greptile Review does not cover" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN" not-greptile)")" 1 "UNREVIEWED HEAD"
run_case "check suites of a commit other than the head cover nothing" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "" "" "" 0ldc0mm1t0ldc0mm1t0ldc0mm1t0ldc0mm1t0ldc)" 1 "UNREVIEWED HEAD"
run_case "a greptile summary naming an older commit is claimable" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "$(cmt "$GREPTILE" Bot 2026-01-02T00:51:00Z "$(gsum "$BASE40")")")" 1 "carry no disposition"
run_case "a greptile summary naming the head is claimable when its run added a comment" \
  "$(wrapc "$(gsuites "$G_RUN_FOUND")" "$G_SUM_HEAD")" 1 "carry no disposition"
# CodeRabbit on #927. A startedAt that will not parse cannot be ordered against the other runs,
# so no run covers. It used to sort as newest, which let a clean run outrank a newer one in progress.
G_RUN_CLEAN_UNORDERED=$(jq -c '.startedAt = "not a time"' <<<"$G_RUN_CLEAN")
run_case "a clean greptile run whose startedAt will not parse does not cover past a newer run" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN_UNORDERED,$G_RUN_RUNNING")")" 1 "UNREVIEWED HEAD"
# Without a numeric totalCount on the Greptile suite's runs, or on the suite list holding it, the
# payload cannot show the newest run is in it.
run_case "a greptile suite whose runs carry no totalCount blocks" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN" greptile-apps null)")" 2 "BLOCKED"
run_case "suites with no totalCount block once a greptile suite is among them" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "" "" null)" 2 "BLOCKED"
run_case "a human posting the greptile summary is claimable" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "$(cmt helpful-human User 2026-01-02T00:51:00Z "$(gsum "$HEAD40")")")" 1 "carry no disposition"

# pr10761 at 22:40:22: the same summary carrying a finding it could not anchor, verbatim.
G_FAILED_BLOCK=$(cat <<'GREPTILE_FAILED'
<!-- greptile_failed_comments -->
<details><summary><h3>Comments Outside Diff (1)</h3></summary>

1. `Packages/macOS/CmuxControlSocket/Sources/CmuxControlSocket/Server/SocketControlServer+AcceptSource.swift`, line 155-163 ([link](https://github.com/manaflow-ai/cmux/blob/c3f4565979f85b23ed266f9530adcfd32f50ebbf/Packages/macOS/CmuxControlSocket/Sources/CmuxControlSocket/Server/SocketControlServer+AcceptSource.swift#L155-L163)) 

   <a href="#"><img alt="P2" src="https://greptile-static-assets.s3.amazonaws.com/badges/p2.svg?v=9" align="top"></a> **Test-only production seam**

   `handleAcceptFailure` is widened from `private` to package-internal solely so the stress test can invoke the state transition directly. This weakens the production boundary for test control; drive the behavior through the listener lifecycle or limit `@testable import` usage to observing internal state.

   **Rule Used:** Do not add new test/debug seams (`ForTesting`-styl... ([source](https://app.greptile.com/manaflow-org-2/github/manaflow-ai/cmux/-/custom-context?memory=7ed9f2be-8ee5-453b-a2e6-1c28e2469155))
   
   Note: If this suggestion doesn't match your team's coding style, reply to this and let me know. I'll remember it for next time!
</details>

<!-- /greptile_failed_comments -->
GREPTILE_FAILED
)
gsum_failed() { jq -n --arg t "$G_SUMMARY_TEMPLATE" --arg f "$G_FAILED_BLOCK" --arg sha "$1" '$t | sub("<!-- greptile_other_comments_section -->"; $f + "\n\n<!-- greptile_other_comments_section -->") | gsub("@SHA@"; $sha)'; }
run_case "a greptile summary naming the head with comments outside the diff is claimable" \
  "$(wrapc "$(gsuites "$G_RUN_CLEAN")" "$(cmt "$GREPTILE" Bot 2026-01-02T00:51:00Z "$(gsum_failed "$HEAD40")")")" 1 "carry no disposition"

echo "== finding 49: Codex's receipt-marked verdict, with the sign-offs it actually posts =="
# Since 2026-10-15 Codex opens its no-findings comment with "<!-- codex-review-receipt:v1 -->".
# The marker is a hidden HTML comment and was already dropped; what blocked #1190 was its
# sign-off, "Delightful!", one of seven Codex had posted here that codex_line_re did not
# list. receipt_body is the #1190 body: every receipt-marked comment on this repo is
# codex_body with that marker line in front, byte for byte apart from sign-off and sha.
receipt_body() { jq -n --argjson b "$(codex_body "$1" "$2")" '"<!-- codex-review-receipt:v1 -->\n\n" + $b'; }
run_case "the #1190 receipt-marked verdict covers the head it names" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body ' Delightful!' deadbeef)")]")" \
  0 "HEAD COVERED"
run_case "the #1190 receipt-marked verdict needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body ' Delightful!' deadbeef)")")" \
  0 "CLEAR"
for signoff in ' What shall we delve into next?' ' More of your lovely PRs please.' " Can't wait for the next one!" \
               " Chef's kiss." ' Already looking forward to the next diff.' ' Another round soon, please!'; do
  run_case "the codex sign-off '$signoff' is a verdict" \
    "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body "$signoff" deadbeef)")]")" \
    0 "HEAD COVERED"
done
# Guards, blocked before and after: the same words with a finding after the sign-off, on its
# line or below it, are a finding; a receipt-marked verdict for an older commit covers nothing;
# and the receipt words from anyone but the Codex bot are an ordinary comment.
run_case "the receipt verdict with a finding on the sign-off line is claimable, not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body ' Delightful! P1: the lease is dropped before the rename' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the receipt verdict with a finding appended below is claimable, not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body $' Delightful!\n\nP1: the lease is dropped before the rename, which races the pruner.' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a receipt verdict naming an older commit is not coverage" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_body ' Delightful!' abc123def4)")]")" \
  1 "UNREVIEWED HEAD"
run_case "a human posting the receipt verdict is claimable, not coverage" \
  "$(wrap6 "[$(cmt helpful-human User 2026-01-02T01:00:00Z "$(receipt_body ' Delightful!' deadbeef)")]")" \
  1 "carry no disposition" "UNREVIEWED HEAD"

echo "== finding 50: CodeRabbit's review-limit notice in its 2026-10 layout is a notice =="
# From 2026-10-01 CodeRabbit's summary notice wraps its folded parts in <dl><dd>, bolds their
# summaries, lists the run configuration as "- **Key**: value", links the limits docs at a
# new path, and carries an Autofix checkbox between the notice and the tips. None of that
# was a listed shape, so on #1199 the "Review limit reached" notice read as an unanswered
# finding. CR_1199 is that body with its org, run and checkbox ids replaced and the range
# moved onto this harness's base and head.
IFS= read -r -d '' CR_1199_RAW <<'CR1199_EOF'
<!-- coderabbit-ai-generated:v1 -->

<!-- This is an auto-generated comment: summarize by coderabbit.ai -->
<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->

> [!WARNING]
> ## Review limit reached
> 
> You've used all free OSS reviews for now. Wait for the free limit to reset to keep reviewing this public repository.
> 
> **Next included review available in 46 minutes.**
> 
> [Check out review usage here](https://app.coderabbit.ai/dashboard/review-capacity?orgId=00000000-0000-4000-8000-000000000001).
> 
> <details>
> <summary><strong>View limit details</strong></summary>
> <dl>
> <dd>
> 
> **Limit details:** You’ve used the included review currently available.
> 
> [Learn how review limits work](https://docs.coderabbit.ai/management/rate-limits).
> 
> **Review configuration:**
> 
> <details>
> <summary><strong>⚙️ Run configuration</strong></summary>
> <dl>
> <dd>
> 
> - **Source mode**: Auto
> - **Repository**: Unavailable
> - **Branch**: Unavailable
> - **File**: No configuration file from this repository applied
> - **Commit**: Unavailable
> - **Layers**: defaults
> - **Review profile**: CHILL
> - **Plan**: Advanced
> - **Run ID**: `00000000-0000-4000-8000-000000000002`
> 
> </dd>
> </dl>
> </details>
> 
> <details>
> <summary><strong>📥 Commits</strong></summary>
> <dl>
> <dd>
> 
> Reviewing files that changed from the base of the PR and between @BASE@ and @HEAD@.
> 
> </dd>
> </dl>
> </details>
> 
> <details>
> <summary><strong>⛔ Files ignored due to path filters: 1</strong></summary>
> <dl>
> <dd>
> 
> * `Cargo.lock` is excluded by `!**/*.lock`
> 
> </dd>
> </dl>
> </details>
> 
> <details>
> <summary><strong>📒 Files selected for processing: 11</strong></summary>
> <dl>
> <dd>
> 
> * `Cargo.toml`
> * `exec-proto/Cargo.toml`
> * `failpoint/Cargo.toml`
> * `fc-agent/Cargo.toml`
> * `fc-agent/src/agent.rs`
> * `fc-agent/src/vsock.rs`
> * `fc-mock/Cargo.toml`
> * `fuse-pipe/Cargo.toml`
> * `src/uffd/server.rs`
> * `src/utils.rs`
> * `tests/test_snapshot_clone.rs`
> 
> </dd>
> </dl>
> </details>
> 
> </dd>
> </dl>
> </details>

<!-- end of auto-generated comment: rate limited by coderabbit.ai -->

<!-- autopilot:start -->
- [ ] <!-- {"checkboxId":"00000000-0000-4000-8000-000000000003"} --> <strong title="Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts">Autofix</strong> · Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts
<!-- autopilot:end -->
<!-- tips_start -->



Thanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=1199)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.

<details>
<summary><strong>❤️ Share</strong></summary>
<dl>
<dd>

- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A&url=https%3A//coderabbit.ai)
- [Mastodon](https://mastodon.social/share?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A%20https%3A%2F%2Fcoderabbit.ai)
- [Reddit](https://www.reddit.com/submit?title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&text=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code.%20Check%20it%20out%3A%20https%3A//coderabbit.ai)
- [LinkedIn](https://www.linkedin.com/sharing/share-offsite/?url=https%3A%2F%2Fcoderabbit.ai&mini=true&title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&summary=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code)

</dd>
</dl>
</details>


<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>

<!-- tips_end -->
CR1199_EOF
CR_1199=${CR_1199_RAW//@BASE@/$BASE40}; CR_1199=${CR_1199//@HEAD@/$HEAD40}
cr1199() { jq -n --arg b "$CR_1199" --arg x "${1:-}" '$b + $x'; }
run_case "the #1199 review-limit notice needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1199)" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
# Guards: a notice covers no head, and the same body with anything added is a claim.
run_case "the #1199 review-limit notice quoting the head's range covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1199)" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD"
run_case "the #1199 notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1199 $'\n\nP1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the #1199 notice with a walkthrough appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1199 $'\n<!-- walkthrough_start -->\n\n## Walkthrough\n\nThe pruner now drops the last row before the rename.\n\n<!-- walkthrough_end -->')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a finding inside the Autofix block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(jq -n --arg b "$CR_1199" '$b | sub("<!-- autopilot:end -->"; "P1: this drops the last row\n<!-- autopilot:end -->")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a finding written as a run-configuration item is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(jq -n --arg b "$CR_1199" '$b | sub("> - \\*\\*Commit\\*\\*: Unavailable"; "> - **Commit**: P1 this drops the last row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"

echo "== finding 51: the notice and receipt wordings the bots posted from 2026-10-23 =="
# CodeRabbit's review-limit notice now puts an icon (a <picture> of two SVGs) in front of
# each folded summary: Run configuration, Commits, Files selected for processing, Files
# ignored due to path filters. No icon line was a listed shape, so from 2026-10-23 every
# "Review limit reached" notice on ejc3/fcvm (31 of them by 2026-10-25) read as an
# unanswered finding. CR_1285 is #1285's notice with its org, run and checkbox ids replaced
# and the range moved onto this harness's base and head.
IFS= read -r -d '' CR_1285_RAW <<'CR1285_EOF'
<!-- coderabbit-ai-generated:v1 -->

<!-- This is an auto-generated comment: summarize by coderabbit.ai -->
<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->

> [!WARNING]
> ## Review limit reached
> 
> You've used all free OSS reviews for now. Wait for the free limit to reset to keep reviewing this public repository.
> 
> **Next included review available in 54 minutes.**
> 
> [Check out review usage here](https://app.coderabbit.ai/dashboard/review-capacity?orgId=00000000-0000-4000-8000-000000000001).
> 
> <details>
> <summary><strong>View limit details</strong></summary>
> <dl>
> <dd>
> 
> **Limit details:** You’ve used the included review currently available.
> 
> [Learn how review limits work](https://docs.coderabbit.ai/management/rate-limits).
> 
> **Review configuration:**
> 
> <details>
> <summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog.svg" width="16" height="16" align="absmiddle" alt=""></picture> Run configuration</strong></summary>
> <dl>
> <dd>
> 
> - **Source mode**: Auto
> - **Repository**: Unavailable
> - **Branch**: Unavailable
> - **File**: No configuration file from this repository applied
> - **Commit**: Unavailable
> - **Layers**: defaults
> - **Review profile**: CHILL
> - **Plan**: Advanced
> - **Run ID**: `00000000-0000-4000-8000-000000000002`
> 
> </dd>
> </dl>
> </details>
> 
> <details>
> <summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal.svg" width="16" height="16" align="absmiddle" alt=""></picture> Commits</strong></summary>
> <dl>
> <dd>
> 
> Reviewing files that changed from the base of the PR and between @BASE@ and @HEAD@.
> 
> </dd>
> </dl>
> </details>
> 
> <details>
> <summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner.svg" width="16" height="16" align="absmiddle" alt=""></picture> Files selected for processing: 2</strong></summary>
> <dl>
> <dd>
> 
> * `.claude/CLAUDE.md`
> * `src/uffd/working_set.rs`
> 
> </dd>
> </dl>
> </details>
> 
> </dd>
> </dl>
> </details>

<!-- end of auto-generated comment: rate limited by coderabbit.ai -->

<!-- autopilot:start -->
- [ ] <!-- {"checkboxId":"00000000-0000-4000-8000-000000000003"} --> <strong title="Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts">Autofix</strong> · Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts
<!-- autopilot:end -->
<!-- tips_start -->



Thanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=1285)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.

<details>
<summary><strong>❤️ Share</strong></summary>
<dl>
<dd>

- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A&url=https%3A//coderabbit.ai)
- [Mastodon](https://mastodon.social/share?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A%20https%3A%2F%2Fcoderabbit.ai)
- [Reddit](https://www.reddit.com/submit?title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&text=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code.%20Check%20it%20out%3A%20https%3A//coderabbit.ai)
- [LinkedIn](https://www.linkedin.com/sharing/share-offsite/?url=https%3A%2F%2Fcoderabbit.ai&mini=true&title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&summary=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code)

</dd>
</dl>
</details>


<sub>Comment `@coderabbitai help` to get the list of available commands.</sub>

<!-- tips_end -->
CR1285_EOF
CR_1285=${CR_1285_RAW//@BASE@/$BASE40}; CR_1285=${CR_1285//@HEAD@/$HEAD40}
cr1285() { jq -n --arg b "$CR_1285" --arg x "${1:-}" '$b + $x'; }
run_case "the #1285 review-limit notice with icon summaries needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1285)" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
# Guards: a notice covers no head; the same body with anything added, or with a finding
# written where an icon summary's name goes, is a claim; and an icon from anywhere but
# CodeRabbit's icon set is not a listed shape.
run_case "the #1285 review-limit notice quoting the head's range covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1285)" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD"
run_case "the #1285 notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(cr1285 $'\n\nP1: this drops the last row')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "a finding written as an icon summary's name is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(jq -n --arg b "$CR_1285" '$b | sub("</picture> Commits</strong>"; "</picture> P1: this drops the last row</strong>")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "an icon summary whose icon is not CodeRabbit's is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(jq -n --arg b "$CR_1285" '$b | sub("icons-v1/cog-dark\\.svg"; "icons-v1/cog-dark.svg?P1-drops-the-last-row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
# Codex's receipt can also name no commit: on #1282 (2026-10-25) the receipt was the phrase
# and its sign-off with no reviewed-commit line, and the summary comment's row for it read
# "—" where the commit goes. It reports no findings, so it needs no disposition, and it names
# nothing, so it covers nothing. The receipt marker is what tells it from the bare phrase
# finding 21 rejects; receipt_nocommit is the #1282 body.
receipt_nocommit() { jq -n --argjson b "$(receipt_body "$1" 0000000)" '$b | sub("\n\n\\*\\*Reviewed commit:\\*\\* `0000000`"; "")'; }
run_case "the #1282 receipt that names no commit needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_nocommit " Can't wait for the next one!")")")" \
  0 "CLEAR"
run_case "the #1282 receipt that names no commit covers no head" \
  "$(wrap6 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_nocommit " Can't wait for the next one!")")]")" \
  1 "UNREVIEWED HEAD"
run_case "the #1282 receipt without its marker is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -n --argjson b "$(receipt_nocommit " Can't wait for the next one!")" '$b | sub("<!-- codex-review-receipt:v1 -->\n\n"; "")')")")" \
  1 "carry no disposition"
run_case "the #1282 receipt with a finding appended is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(receipt_nocommit $' Can\'t wait for the next one!\n\nP1: the lease is dropped before the rename')")")" \
  1 "carry no disposition"
run_case "a human posting the #1282 receipt is claimable" \
  "$(wrap9 "$(cmt helpful-human User 2026-01-02T01:00:00Z "$(receipt_nocommit " Can't wait for the next one!")")")" \
  1 "carry no disposition"

echo "== finding 51: CodeRabbit's clean walkthrough and its \"Review finished.\" reply =="
# Two bodies CodeRabbit posted on #1386 and #1392 (2026-10-27), read from tests/fixtures/review-gate
# with their ids replaced. The walkthrough is the summary comment edited in place after a
# review that found nothing: it opens with the review stack link and says no actionable
# comments were generated. The reply is the "Action performed" fold with <dl><dd> wrappers.
# Both read as unanswered findings. The first covers the head its range ends at (the fixture
# ends at HEAD40); the second names no commit and covers nothing.
FIXDIR=$(dirname "$GATE")/../tests/fixtures/review-gate
CR_WT=$(jq -Rs . < "$FIXDIR/cr-clean-walkthrough.md")
CR_FIN=$(jq -Rs . < "$FIXDIR/cr-review-finished-reply.md")
wt_edit() { jq -c "$1" <<<"$CR_WT"; }
run_case "the clean walkthrough needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_WT" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the clean walkthrough covers the head its range ends at" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_WT" 2026-01-02T01:00:00Z)]")" 0 "HEAD COVERED"
run_case "the clean walkthrough edited before the head arrived covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_WT" 2026-01-01T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the clean walkthrough whose range ends at an older commit covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'gsub("5f8a63e13cd9fdc777d23165ecd5f149fb93f848"; "0123456789abcdef0123456789abcdef01234567")')" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the clean walkthrough with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough with a finding between two blocks is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'sub("<!-- walkthrough_end -->\n"; "<!-- walkthrough_end -->\nP1: this drops the last row\n")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough with a finding in its tips block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'sub("<!-- tips_end -->"; "P1: this drops the last row\n<!-- tips_end -->")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough with a Merge Risk of High is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'sub("Minimal</strong> · up to"; "High</strong> · up to")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough without its Merge Risk summary is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'gsub("<summary><strong>Merge Risk:</strong>[^\n]*\n"; "")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough with findings in place of its clean line is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'sub("No actionable comments were generated in the recent review."; "Actionable comments posted: 1")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the clean walkthrough from a human is claimable, not coverage" \
  "$(wrap7 "[$(cmt helpful-human User 2026-01-01T00:00:00Z "$CR_WT" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the clean walkthrough from another bot is claimable, not coverage" \
  "$(wrap7 "[$(cmt other-bot Bot 2026-01-01T00:00:00Z "$CR_WT" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the Review finished reply needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_FIN")")" 0 "CLEAR"
run_case "the Review finished reply covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$CR_FIN")]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the Review finished reply with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-02T01:00:00Z "$(jq -c '. + "\nP1: this drops the last row\n"' <<<"$CR_FIN")")")" 1 "carry no disposition"
run_case "the Review finished reply from a human is claimable" \
  "$(wrap9 "$(cmt helpful-human User 2026-01-02T01:00:00Z "$CR_FIN")")" 1 "carry no disposition"

echo "== finding 52: CodeRabbit's clean walkthrough with its clean line in a status block =="
# The summary comment CodeRabbit posted on #1713 (2026-11-07), read from tests/fixtures/review-gate
# with its ids replaced. The no-findings line sits in a recent_review_status block ahead of the
# walkthrough, and the recent-review block keeps the reviewed range. The gate looked for the
# line in the recent-review block only, so this read as an unanswered finding and covered
# no head. The fixture's range ends at STATUS_HEAD.
STATUS_HEAD=9c1d7e5a3b2f4e6d8a0c1b3d5f7e9a2c4b6d8e0f
CR_ST=$(jq -Rs . < "$FIXDIR/cr-clean-walkthrough-status.md")
CR_ST_AT_HEAD=$(jq -c --arg from "$STATUS_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' <<<"$CR_ST")
st_edit() { jq -c "$1" <<<"$CR_ST_AT_HEAD"; }
run_case "the status-block walkthrough needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_ST_AT_HEAD" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the status-block walkthrough covers the head its range ends at" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_ST_AT_HEAD" 2026-01-02T01:00:00Z)]")" 0 "HEAD COVERED"
run_case "the status-block walkthrough whose range ends at another commit covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_ST" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the status-block walkthrough with a finding in its status block is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("<!-- recent_review_status_end -->"; "P1: this drops the last row\n<!-- recent_review_status_end -->")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the status-block walkthrough reporting findings is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("No actionable comments were generated in the recent review."; "Actionable comments posted: 1")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "findings in the status block are not outvoted by the clean line in the recent-review block" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("No actionable comments were generated in the recent review."; "Actionable comments posted: 1") | sub("<!-- recent_review_start -->"; "<!-- recent_review_start -->\nNo actionable comments were generated in the recent review.\n")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a clean status block does not cover over a recent-review block that reports findings" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("<!-- recent_review_start -->"; "<!-- recent_review_start -->\n**Actionable comments posted: 2**")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
# On #2697 and #2789 the walkthrough held a marker of its own around its related PRs. It is the
# one marker allowed beside the summarize marker. A notice blocks inside the walkthrough too.
RELATED='sub("\\*\\*Possibly related PRs\\*\\*"; "<!-- This is an auto-generated comment: fix attribution related PRs by coderabbit.ai -->\n**Possibly related PRs**")'
wt_marker() { st_edit "$RELATED | sub(\"<!-- walkthrough_start -->\"; \"$1\")"; }
run_case "the related-PRs marker in the walkthrough does not take its coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit "$RELATED")" 2026-01-02T01:00:00Z)]")" 0 "HEAD COVERED"
run_case "the related-PRs marker in the walkthrough costs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit "$RELATED")" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "a review in progress inside the walkthrough takes its coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_marker '<!-- walkthrough_start -->\n<!-- This is an auto-generated comment: review in progress by coderabbit.ai -->\n> [!NOTE]\n> Currently processing new changes in this PR.')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a marker the gate does not know takes the coverage inside the walkthrough" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_marker '<!-- walkthrough_start -->\n<!-- This is an auto-generated comment: something new by coderabbit.ai -->')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a rate-limited marker outside the walkthrough takes the coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_marker '<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n<!-- walkthrough_start -->')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a status block quoted in the walkthrough is not the status block" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("<!-- recent_review_status_start -->(.|\n)*?<!-- recent_review_status_end -->\n"; "") | sub("<!-- walkthrough_start -->"; "<!-- walkthrough_start -->\n```\n<!-- recent_review_status_start -->\nNo actionable comments were generated in the recent review.\n<!-- recent_review_status_end -->\n```")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "a reviewed range quoted in the walkthrough covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(jq -c --arg h "$HEAD40" 'sub("<!-- walkthrough_start -->"; "<!-- walkthrough_start -->\n<!-- recent_review_start -->\nReviewing files that changed from the base of the PR and between 0a1b2c3d4e5f60718293a4b5c6d7e8f901234567 and \($h).\n<!-- recent_review_end -->")' <<<"$CR_ST")" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "an unlisted line in the recent-review block of a status-block walkthrough costs a disposition, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit 'sub("- \\*\\*Review profile\\*\\*: CHILL"; "- **Review profile**: ASSERTIVE")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "HEAD COVERED"
run_case "a findings count beside the clean line in the older layout covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(wt_edit 'sub("<!-- recent_review_start -->"; "<!-- recent_review_start -->\n**Actionable comments posted: 3**")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the status-block walkthrough with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(st_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"

echo "== finding 53: CodeRabbit's review-limit notice with <br> lines in its folds =="
# The notice CodeRabbit posted on #1740 (2026-11-07), read from tests/fixtures/review-gate with
# its ids replaced. Its folds open with a <br> line, as the folds of the clean walkthrough do
# since #1713. No notice shape listed that line, so a notice saying no review ran read as an
# unanswered finding. The range the notice quotes ends at LIMIT_HEAD.
LIMIT_HEAD=7e1f3a5c9b2d4f6081a3c5e7092b4d6f8a0c2e4b
CR_LIM=$(jq -Rs --arg from "$LIMIT_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' < "$FIXDIR/cr-review-limit-notice-br.md")
lim_edit() { jq -c "$1" <<<"$CR_LIM"; }
run_case "the review-limit notice with <br> lines needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_LIM" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the review-limit notice with <br> lines, quoting the head's range, covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_LIM" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the review-limit notice with a finding in place of a <br> line is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(lim_edit 'sub("> <br>"; "> P1: this drops the last row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the review-limit notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(lim_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
# The "Review skipped" notice CodeRabbit posted on #1741 (2026-11-07), read from the same
# directory. Its retry box reads "Trigger review" with no icon in front, and the only listed
# box shape had the icon, so this notice read as an unanswered finding too.
CR_SKIP=$(jq -Rs . < "$FIXDIR/cr-review-skipped-notice.md")
skip_edit() { jq -c "$1" <<<"$CR_SKIP"; }
run_case "the review-skipped notice with a plain Trigger review box needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_SKIP" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the review-skipped notice covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_SKIP" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the review-skipped notice with a finding where the box's label was is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(skip_edit 'sub("--> Trigger review"; "--> P1: this drops the last row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"

echo
echo "== finding 54: the Codex usage-limit notice with the new settings link =="
# The notice Codex posted on #1740 (2026-11-08), read from tests/fixtures/review-gate. Its
# second line links chatgpt.com/settings/code-review, where the listed line links
# chatgpt.com/codex/cloud/settings/code-review, so a notice saying no review ran read as an
# unanswered finding.
CODEX_LIM=$(jq -Rs . < "$FIXDIR/codex-limit-notice-settings.md")
run_case "the usage-limit notice with the settings link needs no disposition" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIM")")" 0 "CLEAR"
run_case "the usage-limit notice with the settings link covers no head" \
  "$(wrap7 "[$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$CODEX_LIM")]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the usage-limit notice with a finding appended is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -c '. + "P1: this drops the last row\n"' <<<"$CODEX_LIM")")")" 1 "carry no disposition"
run_case "the usage-limit notice with another link is claimable" \
  "$(wrap9 "$(cmt "$CODEX" Bot 2026-01-02T01:00:00Z "$(jq -c 'sub("chatgpt.com/settings/code-review"; "example.com/settings/code-review")' <<<"$CODEX_LIM")")")" 1 "carry no disposition"

echo
echo "== finding 55: CodeRabbit's clean walkthrough with a plain Generate unit tests fold =="
# The summary comment CodeRabbit posted on #2442 (2026-12-10), read from tests/fixtures/review-gate
# with its ids replaced. Its Finishing Touches block holds one fold, titled "Generate unit
# tests" without the "(beta)" the listed shape required, so the block failed its shapes and
# the whole comment read as an unanswered finding (#2437 and #2442 each needed an answer).
# The recent-review block still names the reviewed range, which ends at UT_HEAD; the commit
# in change_assessment_commit and final_review_risk_coverage sits in free regions and is
# not read.
UT_HEAD=3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02
CR_UT=$(jq -Rs --arg from "$UT_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' < "$FIXDIR/cr-clean-walkthrough-unit-tests.md")
ut_edit() { jq -c "$@" <<<"$CR_UT"; }
CR_UT_RATE_LIMITED=$(ut_edit 'sub("<!-- review_stack_entry_end -->\n"; "<!-- review_stack_entry_end -->\n<!-- This is an auto-generated comment: rate limited by coderabbit.ai -->\n\n> [!WARNING]\n> ## Review limit reached\n> \n> **Next included review available in 17 minutes.**\n\n<!-- end of auto-generated comment: rate limited by coderabbit.ai -->\n")')
CR_UT_IN_PROGRESS=$(ut_edit 'sub("<!-- review_stack_entry_end -->\n"; "<!-- review_stack_entry_end -->\n<!-- This is an auto-generated comment: review in progress by coderabbit.ai -->\n\n> [!NOTE]\n> ## Currently processing new changes in this PR. This may take a few minutes, please wait...\n\n<!-- end of auto-generated comment: review in progress by coderabbit.ai -->\n")')
run_case "the unit-tests walkthrough at the head needs no disposition and covers it" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT" 2026-01-02T01:00:00Z)]")" 0 "HEAD COVERED" "CLEAR"
run_case "the unit-tests walkthrough whose range ends at an older commit needs no disposition and covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit --arg h "$HEAD40" --arg o "$OLD40" 'gsub($h; $o)')" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the unit-tests walkthrough naming the head only in its free regions covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit --arg h "$HEAD40" --arg o "$OLD40" 'sub(" and \($h)\\."; " and \($o).")')" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the unit-tests walkthrough edited before the head arrived covers nothing" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT" 2026-01-02T00:10:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the unit-tests walkthrough with a rate-limit notice is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT_RATE_LIMITED" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the unit-tests walkthrough with an in-progress notice is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT_IN_PROGRESS" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the unit-tests walkthrough without its no-actionable line is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit 'sub("No actionable comments were generated in the recent review.\n"; "")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the unit-tests walkthrough reporting findings is claimable, not coverage" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit 'sub("No actionable comments were generated in the recent review."; "Actionable comments posted: 1")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"
run_case "the unit-tests walkthrough with a finding in its fold title is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit 'sub("Generate unit tests</strong>"; "Generate unit tests: P1 drops the last row</strong>")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "HEAD COVERED"
run_case "the unit-tests walkthrough with a finding appended is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(ut_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "HEAD COVERED"
run_case "the unit-tests walkthrough that gains a rate-limit notice between the two reads blocks" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT" 2026-01-02T01:00:00Z)]" "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_UT_RATE_LIMITED" 2026-01-02T01:20:00Z)]")" 2 "changed under us"
run_case "the unit-tests walkthrough from a human is claimable, not coverage" \
  "$(wrap7 "[$(cmt helpful-human User 2026-01-01T00:00:00Z "$CR_UT" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition" "UNREVIEWED HEAD"

echo
echo "== finding 56: CodeRabbit's review-limit notice with an Autofix box and a Verify block =="
# The notice CodeRabbit posted on #2716 (2026-12-18), read from tests/fixtures/review-gate with
# its ids replaced. After the tips block it carries a "CodeRabbit Verify" billing notice between
# <!-- verify_invitation_start --> and <!-- verify_invitation_end -->, which no region
# accounted for, so a notice saying no review ran read as an unanswered finding (#2719). The
# range the notice quotes ends at LIMIT_HEAD.
CR_VERIFY=$(jq -Rs --arg from "$LIMIT_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' < "$FIXDIR/cr-review-limit-notice-verify.md")
verify_edit() { jq -c "$1" <<<"$CR_VERIFY"; }
run_case "the review-limit notice with a Verify block needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_VERIFY" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the review-limit notice with a Verify block, quoting the head's range, covers no head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_VERIFY" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
run_case "the review-limit notice with a finding inside its Verify block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(verify_edit 'sub("### CodeRabbit Verify"; "### CodeRabbit Verify\nP1: this drops the last row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the review-limit notice with a finding inside its Autofix block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(verify_edit 'sub("<!-- autopilot:end -->"; "P1: this drops the last row\n<!-- autopilot:end -->")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the review-limit notice with a finding between its Verify and tips blocks is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(verify_edit 'sub("<!-- verify_invitation_start -->"; "P1: this drops the last row\n\n<!-- verify_invitation_start -->")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the review-limit notice with a finding appended after its Verify block is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(verify_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the review-limit notice with a Verify block from a human is claimable" \
  "$(wrap9 "$(cmt helpful-human User 2026-01-01T00:00:00Z "$CR_VERIFY" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"

echo
echo "== finding 57: CodeRabbit's Verify fold, Merge Risk badge and security architecture review =="
# The notice CodeRabbit posted on #3037 and the summary comment it posted on #3030
# (2026-12-26), read from tests/fixtures/review-gate with their ids replaced. The notice holds
# its Verify block in a fold. The summary comment holds that fold too, a badge link in place of
# the Merge Risk summary line, and a security architecture review ending in a count of risks.
CR_FOLD=$(jq -Rs --arg from "$LIMIT_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' < "$FIXDIR/cr-review-limit-notice-verify-fold.md")
CR_ARCH=$(jq -Rs --arg from "$UT_HEAD" --arg to "$HEAD40" 'gsub($from; $to)' < "$FIXDIR/cr-clean-walkthrough-architecture.md")
fold_edit() { jq -c "$1" <<<"$CR_FOLD"; }
arch_edit() { jq -c "$1" <<<"$CR_ARCH"; }
run_case "the review-limit notice with a Verify fold needs no disposition" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_FOLD" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
run_case "the review-limit notice with a finding in its Verify fold is claimable" \
  "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(fold_edit 'sub("<!-- verify-organization-approval -->"; "P1: this drops the last row")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
run_case "the walkthrough with a clean architecture review needs no disposition and covers its head" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_ARCH" 2026-01-02T01:00:00Z)]")" 0 "HEAD COVERED" "CLEAR"
run_case "the walkthrough whose architecture review counts a risk is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("new=0 open=0 worst=none"; "new=1 open=1 worst=high")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"
run_case "the walkthrough with a second architecture review is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("<!-- architecture_review_start -->"; "<!-- architecture_review_start -->\nP1: this drops the last row\n<!-- architecture_review_end -->\n<!-- architecture_review_start -->")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"
run_case "the walkthrough with a second count of architecture risks is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("<!-- architecture_review_start -->"; "<!-- architecture_review_start -->\n<!-- security_architecture_risks new=1 open=1 worst=high partial=0 -->")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"
run_case "the walkthrough whose architecture title is inside the review is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("<!-- architecture_review_start -->"; "") | sub("<summary><strong>Security architecture risk:"; "<!-- architecture_review_start -->\n<summary><strong>Security architecture risk:")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"
run_case "the walkthrough whose architecture risk is not Minimal is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("</picture> Minimal</strong>"; "</picture> High</strong>")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"
run_case "the walkthrough whose Merge Risk badge is not Minimal is claimable" \
  "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(arch_edit 'sub("Minimal merge risk · Level 1 of 5"; "High merge risk · Level 4 of 5")')" 2026-01-02T01:00:00Z)]")" 1 "carry no disposition"

echo
echo "== finding 55: CodeRabbit's notices without a blockquote (#3306) =="
# From 2027-01-01 CodeRabbit posts its notices outside the blockquote, under a first line
# "<!-- coderabbit-ai-generated:v1 -->". The three seen that day on #3300, #3304 and #3301,
# read from tests/fixtures/review-gate with their ids replaced.
for NOTICE in cr-review-skipped-notice-unquoted cr-draft-notice cr-review-limit-notice-unquoted; do
  CR_PLAIN=$(jq -Rs . < "$FIXDIR/$NOTICE.md")
  plain_edit() { jq -c "$1" <<<"$CR_PLAIN"; }
  run_case "$NOTICE needs no disposition" \
    "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_PLAIN" 2026-01-02T01:00:00Z)")" 0 "CLEAR"
  run_case "$NOTICE covers no head" \
    "$(wrap7 "[$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$CR_PLAIN" 2026-01-02T01:00:00Z)]")" 1 "UNREVIEWED HEAD" "" "carry no disposition"
  run_case "$NOTICE with a finding under its heading is claimable" \
    "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(plain_edit 'sub("(?<h>\n##+ [^\n]*\n)"; .h + "\nP1: this drops the last row\n")')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
  run_case "$NOTICE with a finding appended is claimable" \
    "$(wrap9 "$(cmt coderabbitai Bot 2026-01-01T00:00:00Z "$(plain_edit '. + "\nP1: this drops the last row\n"')" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
  run_case "$NOTICE from another account is claimable" \
    "$(wrap9 "$(cmt someone User 2026-01-01T00:00:00Z "$CR_PLAIN" 2026-01-02T01:00:00Z)")" 1 "carry no disposition"
done

echo
echo "passed=$pass failed=$fail"
[ "$fail" -eq 0 ]
