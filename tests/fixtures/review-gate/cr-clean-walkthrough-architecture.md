<!-- coderabbit-ai-generated:v1 -->

<!-- This is an auto-generated comment: summarize by coderabbit.ai -->
<!-- review_stack_entry_start -->

<a href="https://app.coderabbit.ai/change-stack/ejc3/fcvm/pull/3030?scope=example&amp;cs_source=review_comment"><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-stack-buttons-v1/explain-change-dark.svg"><source media="(prefers-color-scheme: light)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-stack-buttons-v1/explain-change.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-stack-buttons-v1/explain-change.svg" alt="Explain Change →" height="32"></picture></a>

<!-- review_stack_entry_end -->
<!-- recent_review_status_start -->

No actionable comments were generated in the recent review.

<!-- recent_review_status_end -->
<a href="https://app.coderabbit.ai/change-stack/ejc3/fcvm/pull/3030/commits/3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02/runs/00000000-0000-4000-8000-000000000002/overview?scope=example&amp;cs_focus=merge-risk"><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-finding-badges-v1/risk-link-v1/1-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-finding-badges-v1/risk-link-v1/1.svg" width="300" alt="Minimal merge risk · Level 1 of 5 · Why this level? Open details in Change Stack"></picture></a>

<!-- final_review_risk_start -->
<!-- final_review_risk_label
**Merge Risk:** **⚪ Minimal** · up to `3e5a7`
-->
<!-- final_review_risk_coverage:{"sourceCommitId":"3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02","coveredCommitId":"3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02","kind":"reviewed"} -->

The renderer now combines sample-kind sets so mixed-pixel marking is independent of sample order. No concrete merge-blocking risk is established; the supplied tests cover the core ordering behavior and sample-joining sites.

<!-- final_review_risk_target https://app.coderabbit.ai/change-stack/ejc3/fcvm/pull/3030/commits/3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02/runs/00000000-0000-4000-8000-000000000002/overview?scope=example&cs_focus=merge-risk -->
<!-- final_review_risk_end -->
<details>
<summary><strong>Security architecture risk:</strong> <strong><picture><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/risk-unassessed-16.svg" width="16" height="16" align="absmiddle" alt=""></picture> Minimal</strong> · up to <code>3e5a7</code></summary>
<dl>
<dd>
<br>

<!-- architecture_review_start -->
<!-- architecture_review_label
### Security Architecture Review

**Security architecture risk:** **⚪ Minimal** · up to `3e5a7`
-->

The change makes mixed-pixel classification independent of sample order without increasing the size of the renderer’s history buffers. The inspected paths show no new security exposure or data migration requirement.
<!-- security_architecture_risks new=0 open=0 worst=none partial=1 -->
<!-- architecture_review_end -->

</dd>
</dl>
</details>
<!-- walkthrough_start -->

<details>
<summary><strong>Walkthrough</strong></summary>
<dl>
<dd>
<br>

The renderer now tracks the set of hit kinds across samples, checkerboard fills, held samples, and accepted temporal-history taps. The denoiser derives the mixed-pixel mark from that set, so the result does not depend on sample order.

**Changes: Mixed-kind tracking**

|Layer / File(s)|Summary|
|:---|:---|
|**Track kinds across samples** <br> `denoise.h`, `render.cu`, `render.h`, `denoise_check.h`|Kind-set helpers replace the mixed flag. Moving and held samples accumulate kind masks, and tests compare mixed marks across sample orders.|
|**Preserve kind sets during fill** <br> `render.cu`|Checkerboard fill combines the masks from selected same-kind neighbors and packs the result with the first kind.|
|**Resolve accumulated kind sets** <br> `render.cu`, `test_host.cpp`|Resolution matches pixels by first kind, combines masks from hold samples and accepted history taps, and passes the accumulated set to the guide. The host check verifies the sample-kind joins.|

<!-- change_assessment_start -->
**Estimated code review effort:** 3 (Moderate) | ~20 minutes

<!-- change_assessment_commit:"3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02" -->
<!-- change_assessment_priority:{"version":1,"urgency":"p3","manual":false} -->
**Change:** Bug fix · **Severity of issue fixed:** Low
<!-- change_assessment_end -->

### Sequence Diagram(s)

```mermaid
sequenceDiagram
  participant Samples
  participant k_moving
  participant ring_aux
  participant k_fill
  participant display_g
  participant k_hold
  participant hold_aux
  participant k_resolve
  participant dn_guide
  Samples->>k_moving: Accumulate sample kind bits
  k_moving->>ring_aux: Store first kind and kind mask
  ring_aux->>k_fill: Supply neighbor kind masks
  k_fill->>display_g: Store filled kind mask
  Samples->>k_hold: Accumulate held sample kind bits
  k_hold->>hold_aux: Store first kind and kind mask
  display_g->>k_resolve: Supply current kind data
  hold_aux->>k_resolve: Supply held kind data
  k_resolve->>dn_guide: Pass first kind and accumulated mask
```

</dd>
</dl>
</details>

<!-- walkthrough_end -->
<!-- pre_merge_checks_walkthrough_start -->

<details>
<summary><strong>Pre-merge checks: <sup><picture><img src="https://storage.googleapis.com/coderabbit_public_assets/pre-merge-checks-counter-passed-14-v2.svg" width="14" height="14" align="middle" alt="Passed" title="Passed"></picture></sup> 4</strong></summary>
<dl>
<dd>
<br>

| Check | Explanation |
| :- | :- |
| ![Passed](https://storage.googleapis.com/coderabbit_public_assets/pre-merge-checks-passed.svg)&nbsp;Description Check | Check skipped - CodeRabbit’s high-level summary is enabled. |
| ![Passed](https://storage.googleapis.com/coderabbit_public_assets/pre-merge-checks-passed.svg)&nbsp;Title check | The title "Fleet renderer: mark a mixed pixel whatever the order of its samples" matches the main change in the changeset. The raw summary and objectives show the PR replaces the pairwise, order-depen… |
| ![Passed](https://storage.googleapis.com/coderabbit_public_assets/pre-merge-checks-passed.svg)&nbsp;Linked Issues check | Issue `#3008` requires that a mixed pixel is marked regardless of sample order, by tracking clear and clouded kinds as a set. At head, `fleet/renderer/src/denoise.h` defines `seen(id, cloud)` as a 6-bit… |
| ![Passed](https://storage.googleapis.com/coderabbit_public_assets/pre-merge-checks-passed.svg)&nbsp;Out of Scope Changes check | All changed areas relate to the objective. `denoise.h` holds the set, the pack and unpack helpers, `mixes`, and the guide bit change. `render.cu` joins samples with the set in `k_moving`, `k_hold`, th… |

<details>
<summary><strong>Full details: Title check</strong></summary>
<dl>
<dd>
<br>

**Explanation**

The title "Fleet renderer: mark a mixed pixel whatever the order of its samples" matches the main change in the changeset. The raw summary and objectives show the PR replaces the pairwise, order-dependent mixed-kind check with a bit set of sample kinds (seen, mixes, pack_kinds, dn_guide(kinds)), so the mixed-pixel mark no longer depends on sample order. The linked issue `#3008` asks for the same behavior, and the added denoise_check tests cover all orderings of three samples. The title is specific and concise, and it names the renderer component.

</dd>
</dl>
</details>

<details>
<summary><strong>Full details: Linked Issues check</strong></summary>
<dl>
<dd>
<br>

**Explanation**

Issue `#3008` requires that a mixed pixel is marked regardless of sample order, by tracking clear and clouded kinds as a set. At head, `fleet/renderer/src/denoise.h` defines `seen(id, cloud)` as a 6-bit set (bits 0-2 clear, 3-5 clouded), joins samples with `|`, and defines `mixes(kinds)` as true when a clear kind is present and the set holds a second distinct kind. I checked this rule against the pairwise rule from the issue. The two agree for every combination: two clouds never mix, and a clear sample mixes with any sample of a different kind. `pack_kinds`, `first_kind`, and `all_kinds` store the set in the existing first-kind float, so `k_hold` keeps the set across frames. The test `orders()` in `fleet/renderer/tests/denoise_check.h` covers all 216 triples in all 6 orders, as the issue requests. `tests/test_host.cpp` checks that the five sample-joining sites in `render.cu` use the set. I did not inspect the `render.cu` hunks directly. The reported T4 GPU test run (125 checks, unchanged count) is author-reported and was not independently verified.

</dd>
</dl>
</details>

<details>
<summary><strong>Full details: Out of Scope Changes check</strong></summary>
<dl>
<dd>
<br>

**Explanation**

All changed areas relate to the objective. `denoise.h` holds the set, the pack and unpack helpers, `mixes`, and the guide bit change. `render.cu` joins samples with the set in `k_moving`, `k_hold`, the checkerboard fill, `k_resolve`, and the hold motion. `render.h` comments describe the new buffer contents. `denoise_check.h` and `test_host.cpp` test the new behavior. Removing the mark bit from the packed normal follows from storing the mark in the set. No unrelated functional change appears in the reviewed summary.

</dd>
</dl>
</details>

</dd>
</dl>
</details>

<!-- pre_merge_checks_walkthrough_end -->
<!-- finishing_touch_checkbox_start -->

<details>
<summary><strong>Finishing Touches</strong></summary>
<dl>
<dd>
<br>

<details open>
<summary><strong>Generate unit tests</strong></summary>
<dl>
<dd>
<br>

- [ ] <!-- {"checkboxId": "00000000-0000-4000-8000-000000000002", "radioGroupId": "utg-output-choice-group-unknown_comment_id"} --> Commit to this branch
- [ ] <!-- {"checkboxId": "00000000-0000-4000-8000-000000000002", "radioGroupId": "utg-output-choice-group-unknown_comment_id"} --> Create a new PR

</dd>
</dl>
</details>

</dd>
</dl>
</details>

<!-- finishing_touch_checkbox_end -->

<!-- autopilot:start -->
- [ ] <!-- {"checkboxId":"00000000-0000-4000-8000-000000000002"} --> <strong title="Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts">Autofix</strong> · Keep fixing CodeRabbit findings and required CI, and resolving merge conflicts
<!-- autopilot:end -->
<!-- tips_start -->



Thanks for using [CodeRabbit](https://coderabbit.ai?utm_source=oss&utm_medium=github&utm_campaign=ejc3/fcvm&utm_content=3030)! It's free for OSS, and your support helps us grow. If you like it, consider giving us a shout-out.

<details>
<summary><strong>Share</strong></summary>
<dl>
<dd>
<br>

- [X](https://twitter.com/intent/tweet?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A&url=https%3A//coderabbit.ai)
- [Mastodon](https://mastodon.social/share?text=I%20just%20used%20%40coderabbitai%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20the%20proprietary%20code.%20Check%20it%20out%3A%20https%3A%2F%2Fcoderabbit.ai)
- [Reddit](https://www.reddit.com/submit?title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&text=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code.%20Check%20it%20out%3A%20https%3A//coderabbit.ai)
- [LinkedIn](https://www.linkedin.com/sharing/share-offsite/?url=https%3A%2F%2Fcoderabbit.ai&mini=true&title=Great%20tool%20for%20code%20review%20-%20CodeRabbit&summary=I%20just%20used%20CodeRabbit%20for%20my%20code%20review%2C%20and%20it%27s%20fantastic%21%20It%27s%20free%20for%20OSS%20and%20offers%20a%20free%20trial%20for%20proprietary%20code)

</dd>
</dl>
</details>

<!-- tips_end -->

<!-- verify_invitation_start -->
<details>
<summary><strong>CodeRabbit Verify</strong></summary>
<dl>
<dd>
<br>

<!-- verify-organization-approval -->
<!-- verify-funding-notice:start -->
Verify needs a billing update. Ask a billing admin to review Agent access. [Open billing](<https://app.coderabbit.ai/settings/billing?orgId=00000000-0000-4000-8000-000000000001&orgProvider=github>)
<!-- verify-funding-notice:end -->

</dd>
</dl>
</details>
<!-- verify_invitation_end -->

<!-- recent_review_start -->

<h6>
<details>
<summary><strong><picture><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/info.svg" width="12" height="12" align="absmiddle" alt=""></picture> Recent review info</strong></summary>
<dl>
<dd>
<br>

<!-- review_info_content -->
<details>
<summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/cog.svg" width="16" height="16" align="absmiddle" alt=""></picture> Run configuration</strong></summary>
<dl>
<dd>
<br>

- **Source mode**: Auto
- **Repository**: Unavailable
- **Branch**: Unavailable
- **File**: No configuration file from this repository applied
- **Commit**: Unavailable
- **Layers**: defaults
- **Review profile**: CHILL
- **Plan**: Advanced
- **Run ID**: `00000000-0000-4000-8000-000000000002`

</dd>
</dl>
</details>

<details>
<summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/git-commit-horizontal.svg" width="16" height="16" align="absmiddle" alt=""></picture> Commits</strong></summary>
<dl>
<dd>
<br>

Reviewing files that changed from the base of the PR and between 6f36db822ceeebec79538ccbed7fbc9aaaac236f and 3e5a7c9b1d2f4e6a8c0b2d4f6e8a1c3b5d7f9e02.

</dd>
</dl>
</details>

<details>
<summary><strong><picture><source media="(prefers-color-scheme: dark)" srcset="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner-dark.svg"><img src="https://storage.googleapis.com/coderabbit_public_assets/review-comment-icons-v1/file-plus-corner.svg" width="16" height="16" align="absmiddle" alt=""></picture> Files selected for processing: 5</strong></summary>
<dl>
<dd>
<br>

* `fleet/renderer/src/denoise.h`
* `fleet/renderer/src/render.cu`
* `fleet/renderer/src/render.h`
* `fleet/renderer/tests/denoise_check.h`
* `fleet/renderer/tests/test_host.cpp`

</dd>
</dl>
</details>

**Included review availability:** This review used your included allowance. Your plan provides up to 1 included review per hour; 0 remain after this review.

</dd>
</dl>
</details>
</h6>

<!-- recent_review_end -->
