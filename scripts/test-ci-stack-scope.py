#!/usr/bin/env python3
"""Tests of CI's pull request scope: drafts and lower stack PRs run nothing, the top
of a stack classifies the whole stack's diff, and a passing top marks the lower PRs.

Runs scripts/ci-pr-scope.sh against a fake `gh` that answers from a fixture and applies
--jq with the real jq. What a passing top marks is tested in scripts/test-ci-pool.py. Run with
make test-ci-scope.
"""
import ast
import importlib.util
import json
import os
from pathlib import Path
import re
import select
import shutil
import subprocess
import sys
import tempfile
import textwrap
import threading
import unittest

ROOT = Path(__file__).resolve().parent.parent
CI = ROOT / '.github/workflows/ci.yml'

FAKE_GH = textwrap.dedent('''\
    #!/usr/bin/env python3
    # Fake gh: answers `gh api` from $FAKE_GH_FIXTURE, applies --jq with jq, logs calls.
    import json, os, subprocess, sys
    args = sys.argv[1:]
    assert args[0] == 'api', args
    args = args[1:]
    jq = None; method = 'GET'; path = None; fields = {}
    i = 0
    while i < len(args):
        a = args[i]
        if a == '--paginate': i += 1; continue
        if a == '--jq': jq = args[i + 1]; i += 2; continue
        if a == '-X': method = args[i + 1]; i += 2; continue
        if a == '-f': k, v = args[i + 1].split('=', 1); fields[k] = v; i += 2; continue
        path = a; i += 1
    with open(os.environ['FAKE_GH_LOG'], 'a') as log:
        log.write(json.dumps({'method': method, 'path': path, 'fields': fields}) + '\\n')
    fixture = json.load(open(os.environ['FAKE_GH_FIXTURE']))
    if method == 'POST':
        print('{}'); sys.exit(0)
    if path not in fixture or fixture[path] == 'FAIL':
        sys.stderr.write('HTTP 502 for ' + str(path) + '\\n'); sys.exit(1)
    body = json.dumps(fixture[path])
    if jq is None:
        print(body); sys.exit(0)
    sys.exit(subprocess.run(['jq', '-r', jq], input=body, text=True).returncode)
''')

REPO = 'example-owner/example-repo'


def pr(number, head_ref, base_ref, sha='0' * 40, repo=REPO, draft=False):
    return {'number': number, 'draft': draft,
            'head': {'ref': head_ref, 'sha': sha, 'repo': {'full_name': repo}},
            'base': {'ref': base_ref}}


def files(*names, renamed_from=None):
    out = [{'filename': n} for n in names]
    if renamed_from:
        out[0]['previous_filename'] = renamed_from
    return out


class Harness(unittest.TestCase):
    def run_script(self, script, fixture, **env):
        with tempfile.TemporaryDirectory(prefix='ci-scope-') as tmp:
            gh = Path(tmp) / 'gh'
            gh.write_text(FAKE_GH)
            gh.chmod(0o755)
            (Path(tmp) / 'fixture.json').write_text(json.dumps(fixture))
            out = Path(tmp) / 'output'
            out.write_text('')
            log = Path(tmp) / 'log'
            log.write_text('')
            full = dict(os.environ, GH=str(gh), FAKE_GH_FIXTURE=str(Path(tmp) / 'fixture.json'),
                        FAKE_GH_LOG=str(log), GITHUB_OUTPUT=str(out), REPO=REPO,
                        DEFAULT_BRANCH='main', **env)
            proc = subprocess.run(['bash', str(ROOT / 'scripts' / script)], env=full,
                                  capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr + proc.stdout)
            outputs = dict(line.split('=', 1) for line in out.read_text().splitlines() if line)
            calls = [json.loads(line) for line in log.read_text().splitlines()]
            return outputs, calls, proc.stdout


class PrScope(Harness):
    def scope(self, fixture, **env):
        base = dict(EVENT='pull_request', PR='12', DRAFT='false', HEAD_REPO=REPO, HEAD_REF='feature-b',
                    HEAD_SHA='b' * 40, BASE_REF='main')
        base.update(env)
        return self.run_script('ci-pr-scope.sh', fixture, **base)

    def flags(self, outputs):
        return {k: outputs[k] for k in ('run', 'code', 'bench', 'fleet', 'web')}

    def test_a_push_runs_everything(self):
        outputs, calls, _ = self.scope({}, EVENT='push')
        self.assertEqual(self.flags(outputs), dict(run='true', code='true', bench='true', fleet='true', web='true'))
        self.assertEqual(calls, [])

    def test_a_closed_pr_runs_nothing_and_asks_nothing(self):
        outputs, calls, _ = self.scope({}, ACTION='closed')
        self.assertEqual(self.flags(outputs), dict(run='false', code='false', bench='false', fleet='false', web='false'))
        self.assertIn('closed', outputs['reason'])
        self.assertEqual(calls, [])

    def test_a_draft_runs_nothing_and_asks_nothing(self):
        outputs, calls, _ = self.scope({}, DRAFT='true')
        self.assertEqual(self.flags(outputs), dict(run='false', code='false', bench='false', fleet='false', web='false'))
        self.assertIn('draft', outputs['reason'])
        self.assertEqual(calls, [])

    def test_a_pr_with_another_stacked_on_it_runs_nothing(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [pr(13, 'feature-c', 'feature-b', 'c' * 40)],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'ahead'}}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'false')
        self.assertEqual(outputs['code'], 'false')
        self.assertIn('#13', outputs['reason'])

    def test_a_draft_child_defers_nothing(self):
        # A draft runs no CI, so a draft stacked here tests nothing: deferring to it
        # left this PR's head with every job skipped and a green Summary (deferred).
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100':
                   [pr(13, 'feature-c', 'feature-b', 'c' * 40, draft=True)],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'ahead'},
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, _, stdout = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['code'], 'true')
        self.assertIn('#13 is stacked here but is a draft', stdout)

    def test_a_ready_child_beside_a_draft_one_still_defers(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100':
                   [pr(13, 'feature-c', 'feature-b', 'c' * 40, draft=True),
                    pr(14, 'feature-d', 'feature-b', 'd' * 40)],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'ahead'},
                   f'repos/{REPO}/compare/{"b" * 40}...{"d" * 40}': {'status': 'ahead'}}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'false')
        self.assertIn('#14', outputs['reason'])
        self.assertNotIn('#13', outputs['reason'])

    def test_a_child_whose_draft_state_is_unknown_defers_nothing(self):
        child = pr(13, 'feature-c', 'feature-b', 'c' * 40)
        del child['draft']
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [child],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'ahead'},
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')

    def test_a_child_that_does_not_contain_this_head_defers_nothing(self):
        # A fix pushed here before the child was rebased: the child's runs do not
        # test this commit, so this PR runs.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [pr(13, 'feature-c', 'feature-b', 'c' * 40)],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'diverged'},
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['code'], 'true')

    def test_a_failed_ancestry_lookup_defers_nothing(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [pr(13, 'feature-c', 'feature-b', 'c' * 40)],
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': 'FAIL',
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')

    def test_a_fork_pr_on_this_branch_does_not_defer_it(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100':
                   [pr(13, 'feature-c', 'feature-b', 'c' * 40, repo='someone/fork')],
                   # The fork's head would cover this one if the fork counted as a child.
                   f'repos/{REPO}/compare/{"b" * 40}...{"c" * 40}': {'status': 'ahead'},
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, calls, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['code'], 'true')
        self.assertFalse([c for c in calls if '/compare/' in c['path']], 'the fork child was looked up')

    def test_a_fork_pr_whose_branch_shares_a_stack_branch_name_runs(self):
        # Upstream has a PR stacked on feature-b; this PR's feature-b is a fork's branch.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [pr(13, 'feature-c', 'feature-b')],
                   f'repos/{REPO}/pulls/12/files': files('src/lib.rs')}
        outputs, _, _ = self.scope(fixture, HEAD_REPO='someone/fork')
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['code'], 'true')

    def test_a_failed_stack_lookup_runs(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': 'FAIL',
                   f'repos/{REPO}/pulls/12/files': files('docs/x.md')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')

    def test_a_pr_on_main_classifies_its_own_files(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('docs/x.md')}
        outputs, calls, _ = self.scope(fixture)
        self.assertEqual(self.flags(outputs), dict(run='true', code='false', bench='false', fleet='false', web='false'))
        self.assertNotIn(f'repos/{REPO}/compare/main...' + 'b' * 40, [c['path'] for c in calls])

    def test_a_scripts_only_pr_still_runs_ci(self):
        # The tree-wide guards sit in the actionlint job, which runs whenever `run` is true.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('scripts/ci-stray-vm-guard.sh')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['bench'], 'false')

    def test_what_decides_or_checks_routing_runs_every_path_gated_job(self):
        for changed in ('scripts/ci-pr-scope.sh', 'scripts/test-ci-stack-scope.py',
                        'scripts/ci-trigger-paths.py', 'scripts/ci-install-strace.sh', 'scripts/ci-apt-get.sh',
                        'scripts/strace/getsiginfo-esrch.patch', '.github/workflows/ci.yml'):
            fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                       f'repos/{REPO}/pulls/12/files': files(changed)}
            outputs, _, _ = self.scope(fixture)
            with self.subTest(changed=changed):
                self.assertEqual({k: outputs[k] for k in ('bench', 'fleet', 'web')},
                                 dict(bench='true', fleet='true', web='true'))
        # The Rust workflow tests read the install script (it downloads with curl -f).
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('scripts/ci-install-strace.sh')}
        self.assertEqual(self.scope(fixture)[0]['code'], 'true')

    def test_the_apt_wrapper_runs_every_job_that_installs_with_it(self):
        # The traced Windows bridge step of fleet-renderer opens it, and the Rust workflow
        # tests read it.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('scripts/ci-apt-get.sh')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual({k: outputs[k] for k in ('code', 'bench', 'fleet', 'web')},
                         dict(code='true', bench='true', fleet='true', web='true'))

    def test_the_trust_class_script_runs_the_jobs_that_run_make(self):
        # The Makefile runs scripts/ci-trust-class.sh on every make, and bench-tests and fleet-minecraft
        # run make, so their trigger-paths checks read the script: a change to it must run both.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('scripts/ci-trust-class.sh')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual({k: outputs[k] for k in ('code', 'bench', 'fleet')}, dict(code='true', bench='true', fleet='true'))

    def test_the_smokes_ffmpeg_action_runs_the_jobs_whose_tests_read_it(self):
        # fleet/ami/test_release_gate.py reads it in fleet-renderer, and test_ci_workflow_coverage.rs in the
        # matrix. No fleet test reads checkout-deps.
        for action, fleet in (('smoke-ffmpeg', 'true'), ('checkout-deps', 'false')):
            fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                       f'repos/{REPO}/pulls/12/files': files(f'.github/actions/{action}/action.yml')}
            outputs, _, _ = self.scope(fixture)
            self.assertEqual(self.flags(outputs), dict(run='true', code='true', bench='false', fleet=fleet, web='false'), action)

    def changed(self, *names):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files(*names)}
        outputs, _, _ = self.scope(fixture)
        return dict(self.flags(outputs), docs=outputs.get('docs'))

    def test_a_linted_document_alone_runs_its_tests_and_not_the_matrix(self):
        only = dict(run='true', code='false', bench='false', fleet='false', web='false', docs='true')
        for name in ('README.md', 'PERFORMANCE.md'):
            self.assertEqual(self.changed(name), only, name)
        self.assertEqual(self.changed('README.md', 'PERFORMANCE.md'), only)

    def test_a_linted_document_with_code_also_runs_what_the_code_reaches(self):
        self.assertEqual(self.changed('README.md', 'fleet/web/app/page.tsx'),
                         dict(run='true', code='false', bench='false', fleet='false', web='true', docs='true'))
        self.assertEqual(self.changed('README.md', 'src/main.rs'),
                         dict(run='true', code='true', bench='false', fleet='true', web='false', docs='true'))

    def test_fcvm_for_macos_runs_no_linux_job(self):
        none = dict(run='true', code='false', bench='false', fleet='false', web='false', docs='false')
        self.assertEqual(self.changed('mac/Sources/fcvm/Owner.swift', 'mac/build.sh', 'sdk/xctest/run.py'), none)
        self.assertEqual(self.changed('mac/Package.swift', 'docs/macos.md'), dict(none, docs='true'))
        # One Linux file beside them still runs the matrix, and sdk/playwright is not this kit.
        for name in ('src/main.rs', 'sdk/playwright/js/index.js'):
            self.assertEqual(self.changed('mac/build.sh', name)['code'], 'true', name)

    def test_what_the_document_tests_read_runs_them(self):
        # tests/test_documented_make_targets.rs, through cargo and make (the job's traced step).
        for name in ('DESIGN.md', 'docs/fleet/minecraft.md', '.claude/CLAUDE.md', 'Makefile', 'fuse-pipe/Cargo.toml',
                     'scripts/hugepage-pool-lock.sh', 'bench/chromium/bench.sh', 'fuse-pipe/benches/operations.rs',
                     'tests/test_reboot.rs', '.github/workflows/ci.yml', 'scripts/ci-trigger-paths.py',
                     '.github/workflows/kernels.yml', 'rootfs-config.toml'):
            self.assertEqual(self.changed(name)['docs'], 'true', name)
        self.assertEqual(self.changed('src/main.rs')['docs'], 'false')

    def test_a_markdown_fixture_under_tests_is_code(self):
        # tests/test_log_scan.rs reads these; the docs arm's `*.md` also matches across `/`.
        outputs = self.changed('tests/fixtures/review-gate/cr-clean-walkthrough.md')
        self.assertEqual(outputs['code'], 'true')

    def test_a_document_a_unit_test_reads_runs_the_document_job_and_not_the_matrix(self):
        # .claude/CLAUDE.md: fuse-pipe's quickstart guard test. NESTED.md: test_default_kernel_release.
        for name in ('.claude/CLAUDE.md', 'NESTED.md'):
            self.assertEqual(self.changed(name), dict(run='true', code='false', bench='false', fleet='false',
                                                      web='false', docs='true'), name)

    def test_what_fleet_web_reads_outside_fleet_web_runs_fleet_web(self):
        # mock/test/potato.test.ts compares the mock with fleet/core/tests/vectors and fleet/PROTOCOL.md.
        for changed in ('fleet/core/tests/vectors/33_potato.json', 'fleet/core/src/potato.rs', 'fleet/PROTOCOL.md',
                        'fleet/windows/bridge/bridge.cpp', 'fleet/phone/streamer/source.cpp'):
            fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                       f'repos/{REPO}/pulls/12/files': files(changed)}
            outputs, _, _ = self.scope(fixture)
            self.assertEqual(outputs['web'], 'true', changed)

    def test_a_recorded_renders_campaign_runs_the_jobs_that_read_it(self):
        # fleet/ami/test_pipeline.py (test_the_flavor_runs_the_recorded_campaigns_configuration) reads the
        # campaign's summary and host records, in the fleet-renderer job, and fleet/web's reference file is
        # generated from the summary. A PR that changes only those records must run both jobs.
        for changed in ('bench/chromium/results/renders-20260102-summary.json',
                        'bench/chromium/results/renders-20260102/held-a/host-record.txt'):
            fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                       f'repos/{REPO}/pulls/12/files': files(changed)}
            outputs, _, _ = self.scope(fixture)
            self.assertEqual(self.flags(outputs), dict(run='true', code='false', bench='true', fleet='true', web='true'),
                             changed)
        # Another bench record still runs the bench job alone.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('bench/chromium/results/records-renders-20260102.json')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(self.flags(outputs), dict(run='true', code='false', bench='true', fleet='false', web='false'))

    def test_the_top_of_a_stack_classifies_the_whole_stack(self):
        # The top PR changes only docs; the PR below it changed code. Classifying the
        # top's own files would skip the matrix for that code.
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('docs/x.md'),
                   f'repos/{REPO}/compare/main...' + 'b' * 40: {'files': files('docs/x.md', 'src/lib.rs')}}
        outputs, _, _ = self.scope(fixture, BASE_REF='feature-a')
        self.assertEqual(outputs['run'], 'true')
        self.assertEqual(outputs['code'], 'true')

    def test_a_change_to_the_vmm_confinement_asks_for_the_x64_host_lane(self):
        # Host-x64's test-confine step is the only place the x86_64 seccomp policy runs
        # under real confinement, and a pull request leaves that job out unless asked.
        for path, confine in (('resources/seccomp/confined-changes.json', 'true'),
                              ('src/confine.rs', 'true'),
                              ('src/firecracker/vm.rs', 'true'),
                              ('src/hypervisor/firecracker.rs', 'true'),
                              # The pre_exec and keep_fds, the preflight and the restore's
                              # thread check, setup's compile and digest, the assertion
                              # every gate test makes, and the gate's filter and count.
                              ('src/utils.rs', 'true'),
                              ('src/commands/common.rs', 'true'),
                              ('src/setup/kernel.rs', 'true'),
                              ('tests/common/mod.rs', 'true'),
                              ('Makefile', 'true'),
                              # The Firecracker pin and [confine], their parser, and the
                              # two commands that call the preflight.
                              ('rootfs-config.toml', 'true'),
                              ('src/setup/rootfs.rs', 'true'),
                              ('src/commands/snapshot.rs', 'true'),
                              ('src/commands/podman/mod.rs', 'true'),
                              ('src/setup/pasta.rs', 'false'),
                              ('scripts/confine-gate.sh', 'true'),
                              ('tests/test_confine.rs', 'true'),
                              ('src/main.rs', 'false'),
                              ('docs/x.md', 'false')):
            fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                       f'repos/{REPO}/pulls/12/files': files(path)}
            outputs, _, _ = self.scope(fixture)
            self.assertEqual(outputs['confine'], confine, path)

    def test_a_stack_diff_the_compare_api_may_truncate_runs_everything(self):
        many = files(*[f'docs/{i}.md' for i in range(300)])
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/compare/main...' + 'b' * 40: {'files': many}}
        outputs, _, _ = self.scope(fixture, BASE_REF='feature-a')
        self.assertEqual(self.flags(outputs), dict(run='true', code='true', bench='true', fleet='true', web='true'))

    def test_a_failed_stack_diff_runs_everything(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/compare/main...' + 'b' * 40: 'FAIL'}
        outputs, _, _ = self.scope(fixture, BASE_REF='feature-a')
        self.assertEqual(self.flags(outputs), dict(run='true', code='true', bench='true', fleet='true', web='true'))

    def test_a_rename_is_judged_by_where_it_came_from(self):
        fixture = {f'repos/{REPO}/pulls?state=open&base=feature-b&per_page=100': [],
                   f'repos/{REPO}/pulls/12/files': files('bench/chromium/foo.rs', renamed_from='src/foo.rs')}
        outputs, _, _ = self.scope(fixture)
        self.assertEqual(outputs['code'], 'true')
        self.assertEqual(outputs['bench'], 'true')


def jobs(text):
    body = text.split('\njobs:\n', 1)[1]
    found = {}
    for m in re.finditer(r'^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)', body, re.M | re.S):
        found[m[1]] = m[2]
    return found


def job_if(block):
    m = re.search(r'^    if:\s*(.*)$', block, re.M)
    if not m:
        return None
    value = m[1].strip()
    if value in {'>-', '>', '|'}:
        tail = block[m.end():]
        value = ' '.join(re.match(r'\n((?:      .*(?:\n|$))*)', tail)[1].split())
    return value.removeprefix('${{').removesuffix('}}').strip()


def evaluate(expression, context):
    expression = expression.replace('skip-check', 'skip_check').replace('&&', ' and ').replace('||', ' or ')
    expression = re.sub(r'!(?!=)', ' not ', expression).strip()
    tree = ast.parse(expression, mode='eval')

    def visit(node):
        if isinstance(node, ast.Expression):
            return visit(node.body)
        if isinstance(node, ast.Constant):
            return node.value
        if isinstance(node, ast.Name):
            return context.get(node.id, {})
        if isinstance(node, ast.Attribute):
            parent = visit(node.value)
            return parent.get(node.attr, '') if isinstance(parent, dict) else ''
        if isinstance(node, ast.BoolOp):
            for value in node.values:
                result = visit(value)
                if isinstance(node.op, ast.And) and not result:
                    return result
                if isinstance(node.op, ast.Or) and result:
                    return result
            return result
        if isinstance(node, ast.Compare) and len(node.ops) == 1:
            left, right = visit(node.left), visit(node.comparators[0])
            return left == right if isinstance(node.ops[0], ast.Eq) else left != right
        if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.Not):
            return not visit(node.operand)
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == 'always':
            return True
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == 'cancelled':
            return False
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name) and node.func.id == 'format':
            args = [visit(a) for a in node.args]
            return args[0].format(*args[1:])
        raise AssertionError(f'Unsupported expression: {ast.dump(node)}')

    return visit(tree)


class Workflow(unittest.TestCase):
    def test_a_deferred_run_skips_every_job_that_tests(self):
        # Every job other than the scope, the matrix planner, the report and the status job
        # (which tests nothing and says so) must be skipped when `changes` says run=false,
        # whatever the planner says.
        deferred = {k: 'false' for k in ('run', 'code', 'bench', 'fleet', 'web')}
        context = {
            'needs': {'changes': {'outputs': deferred, 'result': 'success'},
                      'skip_check': {'outputs': {k: 'true' for k in ('host_run', 'host_root_run', 'container_run', 'skip')}},
                      'summary': {'result': 'success'}},
            'github': {'event_name': 'pull_request', 'event': {'inputs': {'job': ''},
                       'pull_request': {'base': {'ref': 'feature-a'}, 'head': {'repo': {'full_name': REPO}}},
                       'repository': {'default_branch': 'main'}}, 'repository': REPO},
        }
        for name, block in jobs(CI.read_text()).items():
            if name in ('changes', 'skip-check', 'summary', 'pool-status'):
                continue
            with self.subTest(job=name):
                gate = job_if(block)
                self.assertIsNotNone(gate, f'{name} has no if: and would run on a deferred PR')
                self.assertFalse(evaluate(gate, context), f'{name} runs on a deferred PR: {gate}')

    def test_a_merged_pr_closure_never_joins_mains_concurrency_group(self):
        # For a merged PR's `closed` event github.ref is the target branch; grouping by it
        # would cancel main's run (cancel-in-progress is on for pull_request) and leave the
        # PR's own runs alone.
        text = CI.read_text()
        group = re.search(r'^concurrency:\n  group: \$\{\{ (.*) \}\}$', text, re.M)[1]
        def g(ctx):
            # The group is "<workflow>-<expr>": evaluate the expression part.
            part = group.split('}}-${{', 1)[1] if '}}-${{' in group else group.split('-', 1)[1]
            return 'CI-' + str(evaluate(part.strip(), ctx))
        merged = {'github': {'ref': 'refs/heads/main', 'event_name': 'pull_request',
                             'event': {'pull_request': {'number': 1234}}}}
        opened = {'github': {'ref': 'refs/pull/1234/merge', 'event_name': 'pull_request',
                             'event': {'pull_request': {'number': 1234}}}}
        push = {'github': {'ref': 'refs/heads/main', 'event_name': 'push', 'event': {}}}
        self.assertEqual(g(merged), g(opened), 'a merged PR\'s closed run is not in its PR\'s group')
        self.assertNotEqual(g(merged), g(push), 'a merged PR\'s closed run joins main\'s group')

    def test_a_deferred_summary_is_not_named_summary(self):
        block = jobs(CI.read_text())['summary']
        name = re.search(r'^    name:\s*(.*)$', block, re.M)[1]
        self.assertEqual(name, "${{ needs.changes.outputs.run == 'false' && 'Summary (deferred)' || "
                               "(github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name "
                               "!= github.repository) && 'Summary (fork, no self-hosted lanes)' || "
                               "(github.event.inputs.lanes && 'Summary (some lanes)' || 'Summary') }}")
        # The name is `Summary` only for a run that deferred nothing, filtered no lane and is
        # not a fork's (whose run skips every self-hosted job).
        expression = name.removeprefix('${{').removesuffix('}}').strip()
        def named(run, lanes, event='push', head_repo=''):
            return evaluate(expression, {'needs': {'changes': {'outputs': {'run': run}}},
                                         'github': {'event_name': event, 'repository': 'ejc3/fcvm',
                                                    'event': {'inputs': {'lanes': lanes},
                                                              'pull_request': {'head': {'repo': {'full_name': head_repo}}}}}})
        self.assertEqual(named('true', ''), 'Summary')
        self.assertEqual(named('true', 'Host-arm64'), 'Summary (some lanes)')
        self.assertEqual(named('false', ''), 'Summary (deferred)')
        self.assertEqual(named('false', 'Host-arm64'), 'Summary (deferred)')
        self.assertEqual(named('true', '', 'pull_request', 'ejc3/fcvm'), 'Summary')
        self.assertEqual(named('true', '', 'pull_request', 'someone/fcvm'), 'Summary (fork, no self-hosted lanes)')
        self.assertEqual(named('false', '', 'pull_request', 'someone/fcvm'), 'Summary (deferred)')

    def test_the_scope_sees_draft_state_and_the_stack(self):
        block = jobs(CI.read_text())['changes']
        for env in ('DRAFT: ${{ github.event.pull_request.draft }}', 'HEAD_REF: ${{ github.event.pull_request.head.ref }}',
                    'HEAD_REPO: ${{ github.event.pull_request.head.repo.full_name }}',
                    'BASE_REF: ${{ github.event.pull_request.base.ref }}', 'run: bash scripts/ci-pr-scope.sh'):
            self.assertIn(env, block)

    def test_only_the_status_job_may_write_statuses(self):
        text = CI.read_text()
        self.assertEqual(text.count('statuses: write'), 1)
        # No job may cancel or rerun a run: a watcher that stopped runs was measured and
        # taken out (docs/ci-pool.md, "A run that was stopped").
        self.assertNotIn('actions: write', text)
        block = jobs(text)['pool-status']
        self.assertIn('statuses: write', block)
        self.assertIn('run: python3 scripts/ci-pool/ci_pool.py mark', block)
        for env in ('RAN: ${{ needs.changes.outputs.run }}', 'SUMMARY: ${{ needs.summary.result }}',
                    'HEAD_SHA: ${{ github.event.pull_request.head.sha }}', 'RUN_ID: ${{ github.run_id }}'):
            self.assertIn(env, block)

    def status_gate(self, **override):
        context = {
            'needs': {'changes': {'outputs': {'run': 'true'}, 'result': 'success'}, 'summary': {'result': 'success'}},
            'github': {'event_name': 'pull_request', 'repository': REPO,
                       'event': {'action': 'synchronize',
                                 'pull_request': {'base': {'ref': 'feature-a'}, 'head': {'repo': {'full_name': REPO}}},
                                 'repository': {'default_branch': 'main'}}},
        }
        context['github']['event'].update(override.pop('event', {}))
        context['github'].update(override)
        return evaluate(job_if(jobs(CI.read_text())['pool-status']), context)

    def test_the_status_job_runs_whatever_summary_waited_for_and_however_it_ended(self):
        # GitHub adds success() to an `if:` that names no status function, and success() is false
        # when a job anywhere before this one in the needs graph was skipped. Summary waits for
        # jobs most PRs skip (the bench and fleet tests), so a status job gated on the event alone
        # would be skipped on every pool. It also has to run after a failed Summary (to say so)
        # and on a run that tested nothing (to say that).
        blocks = jobs(CI.read_text())
        waited_for = re.search(r'^    needs: \[(.*)\]$', blocks['summary'], re.M)[1].split(', ')
        self.assertTrue([name for name in waited_for if job_if(blocks[name]) is not None])
        gate = job_if(blocks['pool-status'])
        self.assertTrue(gate.startswith('!cancelled() && '), gate)
        self.assertNotIn('needs.summary.result', gate)
        self.assertNotIn('needs.changes.outputs.run', gate)
        self.assertTrue(self.status_gate())

    def test_summary_reports_on_every_run_that_was_not_itself_cancelled(self):
        # A cancelled run's failed Summary stayed on the head for good: on a lower member of
        # a stack no later check has its name. So Summary does not report on a cancelled run.
        blocks = jobs(CI.read_text())
        self.assertEqual(job_if(blocks['summary']), '!cancelled()')
        # cancelled() is about the run. A lane that ended cancelled while the run went on
        # (its own timeout, a lost runner) must still fail Summary: Summary waits for every
        # lane job, and the step that fails it looks for a cancelled result as for a failed
        # one. Run 45830927225 (a throwaway probe, 2026-11-26): a job that hit its
        # timeout-minutes ended cancelled, and a job needing it with this `if:` ran and
        # read `needs.<job>.result == 'cancelled'`.
        waited_for = re.search(r'^    needs: \[(.*)\]$', blocks['summary'], re.M)[1].split(', ')
        for lane_job in ('host', 'host-root', 'container'):
            self.assertIn(lane_job, waited_for)
        gate = re.search(r"      - name: Fail if any gating job did not succeed\n        if: (.*)\n", blocks['summary'])
        self.assertEqual(gate[1], "contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled')")
        step = blocks['summary'][gate.end():].split('\n      - ', 1)[0]
        self.assertRegex(step, r'(?m)^\s+exit 1$')

    def test_the_status_job_never_runs_with_a_forks_code_or_outside_a_pull_request(self):
        fork = {'pull_request': {'base': {'ref': 'main'}, 'head': {'repo': {'full_name': 'someone/fork'}}}}
        self.assertFalse(self.status_gate(event=fork))
        self.assertFalse(self.status_gate(event={'action': 'closed'}))
        for event in ('push', 'workflow_dispatch', 'workflow_run', 'pull_request_target'):
            self.assertFalse(self.status_gate(event_name=event), event)



class TriggerPaths(unittest.TestCase):
    """Every job gated on the bench, fleet, web or docs output runs its steps through
    scripts/ci-trigger-paths.py and ends by checking that a change to each file they read
    runs it. Fleet Web runs in the Playwright image, which has no strace, so the
    fleet-web-reads job traces its tests in its place."""
    COVERED_BY = {'fleet-web': 'fleet-web-reads'}

    def jobs(self):
        text = CI.read_text()
        starts = [(m.start(), m.group(1)) for m in re.finditer(r'^  ([a-z][a-z0-9-]*):\n', text, re.M)]
        bodies = {}
        for i, (start, name) in enumerate(starts):
            end = starts[i + 1][0] if i + 1 < len(starts) else len(text)
            bodies[name] = text[start:end]
        return bodies

    # Steps of a traced job that run with their own shell and so are not traced: installing
    # the tracer, the check, and fleet-renderer's podman steps, which ptrace cannot follow.
    UNTRACED = {
        'bench-tests': {'Install strace', 'Build the patched strace', 'Every file the tests read runs this job'},
        'fleet-minecraft': {'Install strace', 'Build the patched strace', 'Every file the tests read runs this job'},
        'fleet-renderer': {'Install ffmpeg, nginx and strace', 'Build the patched strace',
                           'Every file the tests read runs this job',
                           'Load the phone app build image', 'Phone app scene tests (fleet/phone-app)',
                           'Export the phone app build image'},
        'documented-commands': {'Install strace', 'Build the patched strace', 'Build the document tests',
                                'Every file the tests read runs this job'},
        'fleet-web-reads': {'Install strace and ffmpeg', 'Build the patched strace',
                            'Every file the tests read runs fleet-web'},
    }

    def test_every_job_that_traces_builds_the_patched_strace_first(self):
        """Every released strace dies when a traced process group is killed right after a
        SIGTERM (#2410). Each job that traces with the real strace builds the patched one
        before its first traced step, and the patch is upstream's ESRCH fix."""
        jobs = self.jobs()
        # The tracer jobs, and the job whose test runs record under the real strace.
        tracing = [*self.UNTRACED, *[name for name, body in jobs.items() if 'make test-ci-scope' in body]]
        self.assertGreaterEqual(len(tracing), 5)
        for name in tracing:
            with self.subTest(job=name):
                steps = self.steps(jobs[name])
                names = [step for step, _ in steps]
                self.assertIn('Build the patched strace', names, f'{name} does not build the patched strace')
                build = names.index('Build the patched strace')
                self.assertIn('scripts/ci-install-strace.sh', steps[build][1])
                self.assertEqual(names[build - 1], 'Restore the patched strace')
                # Nothing that uses strace runs before it: in a tracer job every run step without
                # a shell of its own is traced; in the other, the step that runs the test.
                for step, text in steps[:build]:
                    traced = (name in self.UNTRACED and re.search(r'^        run:', text, re.M)
                              and not re.search(r'^        shell: ', text, re.M))
                    self.assertFalse(traced or 'test-ci-scope' in text,
                                     f'{name}: {step!r} runs before the patched strace is built')
        patch = (ROOT / 'scripts/strace/getsiginfo-esrch.patch').read_text()
        self.assertIn('+\t\t\t\t\t} else if (errno == ESRCH) {', patch)
        self.assertIn('+\t\t\t\t\t} else if (errno == EINVAL) {', patch)

    def steps(self, body):
        """Each step of a job body as (name, text), in order. The text is indented as in
        the file, so a step's own keys sit at eight spaces."""
        chunks = re.split(r'^      - ', body.split('\n    steps:\n', 1)[1], flags=re.M)[1:]
        out = []
        for chunk in chunks:
            text = '        ' + chunk
            name = re.search(r'^        name: (.+)$', text, re.M) or re.search(r'^        uses: (\S+)', text, re.M)
            out.append((name[1].strip() if name else '', text))
        return out

    def test_every_path_gated_job_checks_what_its_tests_read(self):
        jobs = self.jobs()
        # A job's if: with any continuation lines (a folded or literal block is valid YAML).
        conditions = {name: m.group(1) for name, body in jobs.items()
                      if (m := re.search(r'^    if: (.*(?:\n      .*)*)', body, re.M))}
        gated = {name: m.group(1) for name, condition in conditions.items()
                 if (m := re.search(r'needs\.changes\.outputs\.(bench|fleet|web|docs)\b', condition))}
        self.assertGreaterEqual(set(gated), {'bench-tests', 'documented-commands', 'fleet-web',
                                          'fleet-minecraft', 'fleet-renderer'})
        for name, output in sorted(gated.items()):
            tracer = self.COVERED_BY.get(name, name)
            body = jobs[tracer]
            with self.subTest(job=name):
                self.assertEqual(gated.get(tracer), output, f'{tracer} is not gated on {output}')
                self.assertRegex(body, rf'\n    defaults:\n      run:\n(        .*\n)*        shell: python3 (\.\./\.\./)?scripts/ci-trigger-paths\.py record --job {tracer} -- bash',
                                 f'{tracer} does not run its steps through the tracer')
                steps = self.steps(body)
                last_run = [s for s in steps if re.search(r'^        run:', s[1], re.M)][-1]
                self.assertIn(f'scripts/ci-trigger-paths.py check --job {tracer} --output {output}', last_run[1],
                              f'the last run step of {tracer} is not its check')
                for step, text in steps:
                    if re.search(r'^        shell: ', text, re.M) and re.search(r'^        run:', text, re.M):
                        self.assertIn(step, self.UNTRACED.get(tracer, set()), f'{tracer}: step {step!r} runs untraced')


class TriggerPathsTrace(unittest.TestCase):
    """What ci-trigger-paths.py counts as read from an strace log."""

    def tool(self):
        spec = importlib.util.spec_from_file_location('ci_trigger_paths', ROOT / 'scripts/ci-trigger-paths.py')
        tool = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tool)
        return tool

    def test_a_command_whose_status_is_unknown_never_exits_0(self):
        exit_code = self.tool().exit_code
        self.assertEqual(exit_code('7', 0), 7)
        self.assertEqual(exit_code('0', 1), 0)
        self.assertEqual(exit_code('', None), 1)
        self.assertEqual(exit_code('', 0), 1)
        self.assertEqual(exit_code('', 3), 3)
        self.assertEqual(exit_code('', -9), 137)

    FAKE_STRACE = textwrap.dedent("""\
        #!/bin/sh
        # Stands in for strace. The first $FAKE_STRACE_DIES runs die as a real strace does on
        # PTRACE_LISTEN's EIO: the command is started, the error is printed, the command is
        # killed with strace (PTRACE_O_EXITKILL) and the exit status is 1. Later runs, and
        # all runs when $FAKE_STRACE_SURVIVES is set (the wrapper then outlives strace),
        # report the command's status. With $FAKE_STRACE_ORPHAN the wrapper is killed without a
        # status and strace, as strace -f does, waits for the process the command left
        # ($FAKE_STRACE_CHILD names its pid) before it exits.
        while [ "$1" != -- ]; do
            [ "$1" = -o ] && : > "$2"
            shift
        done
        shift
        runs=$(cat "$FAKE_STRACE_RUNS" 2>/dev/null || echo 0)
        echo $((runs + 1)) > "$FAKE_STRACE_RUNS"
        export FAKE_RUN=$((runs + 1))
        if [ "$runs" -lt "${FAKE_STRACE_DIES:-0}" ] || [ -n "$FAKE_STRACE_SURVIVES" ] || [ -n "$FAKE_STRACE_ORPHAN" ]; then
            rm -f "$FAKE_STRACE_STARTED"
            "$@" &
            wrapper=$!
            # Die only once the command has started, as strace does mid-step.
            n=0
            until [ -e "$FAKE_STRACE_STARTED" ]; do
                sleep 0.01
                n=$((n + 1))
                [ "$n" -lt 12000 ] || { echo 'fake strace: the command never started' >&2; exit 2; }
            done
            if [ -n "$FAKE_STRACE_ORPHAN" ]; then
                kill -9 "$wrapper"
                tail --pid="$(cat "$FAKE_STRACE_CHILD")" -f /dev/null
                exit 1
            fi
            echo 'strace: ptrace(PTRACE_LISTEN,pid:1,sig:0): Input/output error' >&2
            [ -n "$FAKE_STRACE_SURVIVES" ] || { kids=$(pgrep -P "$wrapper"); kill -9 "$wrapper" $kids; }
            exit 1
        fi
        "$@"
        exit $?
        """)

    def record_under_fake_strace(self, command, dies=0, survives=False, gone_before_pidfd=False, orphan=False):
        """(exit status of `record`, number of strace runs) for `command` under the fake."""
        from unittest import mock
        tool = self.tool()
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / 'strace'
            fake.write_text(self.FAKE_STRACE)
            fake.chmod(0o755)
            env = {'PATH': f'{tmp}:{os.environ["PATH"]}', 'CI_TRIGGER_READS': tmp,
                   'FAKE_STRACE_STARTED': f'{tmp}/started', 'FAKE_STRACE_RUNS': f'{tmp}/runs',
                   'FAKE_STRACE_DIES': str(dies), 'FAKE_STRACE_SURVIVES': '1' if survives else '',
                   'FAKE_STRACE_ORPHAN': '1' if orphan else '', 'FAKE_STRACE_CHILD': f'{tmp}/child'}
            real_pidfd_open = os.pidfd_open
            calls = []

            def pidfd_open(pid):
                # The first call is for strace; the second, for the wrapper, finds it already gone.
                calls.append(pid)
                fd = real_pidfd_open(pid)
                if gone_before_pidfd and len(calls) == 2:
                    select.select([fd], [], [])
                    os.close(fd)
                    raise ProcessLookupError(pid)
                return fd

            # euid 0 keeps record from running strace through sudo, which would not find the fake.
            # `record` runs on a thread so that a record that waits for ever fails the test
            # (after 120 s, one hang guard) instead of hanging it. STRACE_EXIT_GUARD is cut to
            # 1 s here: the test drives the guard itself, not a slow machine.
            result = {}

            def run():
                try:
                    result['code'] = tool.record('fake', command)
                except BaseException as error:
                    result['error'] = error

            leftover = Path(tmp, 'child')
            try:
                with mock.patch.dict(os.environ, env), mock.patch.object(tool.os, 'geteuid', return_value=0), \
                        mock.patch.object(tool.os, 'pidfd_open', pidfd_open), \
                        mock.patch.object(tool, 'STRACE_EXIT_GUARD', 1, create=True):
                    worker = threading.Thread(target=run, daemon=True)
                    worker.start()
                    worker.join(120)
                    hung = worker.is_alive()
                    if hung:
                        subprocess.run(['pkill', '-9', '-f', f'{tmp}/strace'], capture_output=True)
            finally:
                # What the command left running is the test's to end, not record's.
                if leftover.exists() and leftover.read_text().strip().isdigit():
                    subprocess.run(['kill', '-9', leftover.read_text().strip()], capture_output=True)
            if hung:
                self.fail('record waited more than 120 s for strace after the command was gone')
            if 'error' in result:
                raise result['error']
            return result['code'], int((Path(tmp) / 'runs').read_text())

    # The command marks that it started. On a run the fake will kill it waits to be killed, so
    # its exit never races the kill; otherwise it exits as given.
    STARTED = ('touch "$FAKE_STRACE_STARTED"; '
               '[ "$FAKE_RUN" -le "$FAKE_STRACE_DIES" ] && exec sleep 1000; ')

    def test_a_strace_that_dies_with_the_command_does_not_fail_a_step_that_passes(self):
        # The run strace killed has no status; the step runs the command again and returns its own.
        self.assertEqual(self.record_under_fake_strace(['sh', '-c', self.STARTED + 'exit 0'], dies=1), (0, 2))

    def test_a_strace_that_dies_once_keeps_the_commands_own_failure(self):
        self.assertEqual(self.record_under_fake_strace(['sh', '-c', self.STARTED + 'exit 7'], dies=1), (7, 2))

    def test_a_strace_that_keeps_dying_fails_the_step(self):
        code, runs = self.record_under_fake_strace(['sh', '-c', self.STARTED + 'exit 0'], dies=99)
        self.assertNotEqual(code, 0)
        self.assertEqual(runs, self.tool().ATTEMPTS)

    def test_a_wrapper_killed_without_a_status_while_a_traced_process_lives_fails_the_step(self):
        # strace -f waits for the process the command left behind; record ends strace after
        # STRACE_EXIT_GUARD and the step fails, once, without a rerun.
        command = ['sh', '-c', 'sleep 1000 & echo $! > "$FAKE_STRACE_CHILD"; touch "$FAKE_STRACE_STARTED"; wait']
        code, runs = self.record_under_fake_strace(command, orphan=True)
        self.assertNotEqual(code, 0)
        self.assertEqual(runs, 1)

    # strace 6.8 can die of PTRACE_LISTEN's EIO (#2380) when it races the kill of a group-stopped
    # tracee; a loop of stop, continue, stop and kill makes that likely. It died in 7 to 46 ms
    # when it did, and in 2 of 8 actionlint jobs (#2396) it did not die in 20 s. No way to make
    # the real strace exit 1 on demand was found: -o /dev/full, a pipe with no reader and
    # RLIMIT_FSIZE only print an error and go on, and RLIMIT_AS changes nothing until strace
    # cannot load. SIGINT, SIGHUP, SIGTERM and SIGPIPE end it, but with 128 plus the signal, never 1.
    # So the rerun logic (die, rerun up to ATTEMPTS, then fail) is held by the fake-strace tests
    # above, and the real race is reproduced by scripts/probe-strace-ptrace-listen.sh, which is
    # not a gate. What the real strace can be made to do on demand is the test below.
    #
    # The command walks up to the strace above it (none is found only if strace is not the
    # tracer: it reports "none"), reports its pid, and waits for the test to say go. It then
    # writes to a descriptor opened before, because under --seccomp-bpf an untraced survivor can
    # no longer open a file: only a write to an open descriptor shows that it outlived strace.
    KILL_STRACE = ('echo run >> "$REAL_STRACE_RUNS"; p=$$; '
                   'exec 3> "$REAL_STRACE_DONE"; '
                   'while [ -n "$p" ] && [ "$p" != 1 ] && [ "$(cat /proc/$p/comm)" != strace ]; do '
                   "p=$(awk '{print $4}' /proc/$p/stat); done; "
                   '[ -n "$p" ] && [ "$p" != 1 ] || p=none; '
                   'echo $p > "$REAL_STRACE_PID"; read go < "$REAL_STRACE_GO"; echo ran >&3')

    def test_a_real_strace_killed_with_the_command_running_fails_the_step_without_a_rerun(self):
        # strace is installed by the job that runs this test; a missing one is a failure.
        self.assertIsNotNone(shutil.which('strace'), 'strace is not installed: this test needs the real tracer')
        with tempfile.TemporaryDirectory() as tmp:
            fifos = {}
            for name in ('pid', 'go'):
                fifos[name] = f'{tmp}/{name}'
                os.mkfifo(fifos[name])
            env = {**os.environ, 'CI_TRIGGER_READS': tmp, 'REAL_STRACE_RUNS': f'{tmp}/runs',
                   'REAL_STRACE_PID': fifos['pid'], 'REAL_STRACE_GO': fifos['go'], 'REAL_STRACE_DONE': f'{tmp}/done'}
            # Opened for reading and writing, so neither side blocks on the other.
            pid_fd = os.open(fifos['pid'], os.O_RDWR | os.O_NONBLOCK)
            go_fd = os.open(fifos['go'], os.O_RDWR | os.O_NONBLOCK)
            recorder = subprocess.Popen(
                [sys.executable, '-I', str(ROOT / 'scripts/ci-trigger-paths.py'), 'record', '--job', 'real',
                 '--', 'sh', '-c', self.KILL_STRACE],
                env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
            recorder_fd = os.pidfd_open(recorder.pid)
            stderr = ''
            try:
                # Waits for the command's report or for record to end first; one hang guard.
                ready = select.select([pid_fd, recorder_fd], [], [], 120)[0]
                if pid_fd not in ready:
                    if recorder_fd in ready:
                        try:
                            _, stderr = recorder.communicate(timeout=10)
                        except subprocess.TimeoutExpired:
                            stderr = 'record ended but its output did not'
                    self.fail(f'the command never reported its strace; record said: {stderr}')
                pid = os.read(pid_fd, 100).split()[0].decode()
                self.assertTrue(pid.isdigit(), f'no strace above the command: {pid}')
                strace_fd = os.pidfd_open(int(pid))
                # strace runs as root when record can use sudo.
                if subprocess.run(['kill', '-KILL', pid], capture_output=True).returncode != 0:
                    subprocess.run(['sudo', '-n', 'kill', '-KILL', pid], check=True, capture_output=True)
                # strace kills its tracees before it is gone, so once it is the command can run no
                # more code. Only then may it go on, so a command that outlived strace would write to fd 3.
                gone = select.select([strace_fd], [], [], 120)[0]
                os.close(strace_fd)
                self.assertTrue(gone, 'strace did not exit within 120 s of SIGKILL')
                os.write(go_fd, b'go\n')
                try:
                    # record ends when the wrapper does; communicate also waits for the end of its
                    # output, which a command that outlived strace would still hold open.
                    _, stderr = recorder.communicate(timeout=120)
                except subprocess.TimeoutExpired:
                    self.fail('record did not end within 120 s after strace was killed')
            finally:
                os.close(pid_fd)
                os.close(go_fd)
                os.close(recorder_fd)
                # Whatever record left in its session ends with it, also when record is gone.
                kill_session = ['pkill', '-9', '-s', str(recorder.pid)]
                if os.geteuid() != 0 and shutil.which('sudo'):
                    kill_session = ['sudo', '-n', *kill_session]
                subprocess.run(kill_session, capture_output=True)
                try:
                    os.killpg(recorder.pid, 9)
                except ProcessLookupError:
                    pass
                try:
                    recorder.communicate(timeout=10)
                except subprocess.TimeoutExpired:
                    pass
            runs = len(Path(tmp, 'runs').read_text().split())
            finished = Path(tmp, 'done').read_text() != ''
        # strace was killed by signal 9, which record reports as 137, and no status was reported:
        # the step fails and the command is not run again, because the tracer was killed and did
        # not die of its own error.
        self.assertEqual(recorder.returncode, 137, stderr)
        self.assertEqual(runs, 1, stderr)
        self.assertNotIn('before the command reported a status', stderr)
        self.assertFalse(finished, 'the command ran on after its strace was killed')

    # Every released strace (v7.3 and before) dies when PTRACE_GETSIGINFO on a signal-delivery
    # stop fails with ESRCH, which a SIGKILL right after a SIGTERM to a process group makes
    # happen (#2410). strace 6.8 and 7.3 died in 8 to 9 of 10 runs of 300 such kills; this
    # runs 1500 under record, which reruns a command whose strace died and says so.
    FORK_KILL = ("import os, signal, subprocess, time\n"
                 "for i in range(1500):\n"
                 "    p = subprocess.Popen(['bash', '-c', 'sleep 60 & sleep 60 & exec sleep 60'],\n"
                 "                         start_new_session=True)\n"
                 "    time.sleep(0.002 * (i % 5))\n"
                 "    os.killpg(p.pid, signal.SIGTERM)\n"
                 "    os.killpg(p.pid, signal.SIGKILL)\n"
                 "    p.wait()\n")

    def test_a_process_group_killed_right_after_a_sigterm_leaves_the_tracer_running(self):
        # `make test-ci-scope` and the CI jobs put the patched strace first on PATH
        # (scripts/ci-install-strace.sh); a released one fails this test by design.
        tracer = shutil.which('strace')
        self.assertIsNotNone(tracer, 'strace is not installed: this test needs the real tracer')
        self.assertIn('/.cache/fcvm-strace/', tracer,
                      f'{tracer} is not the patched strace: run this through make test-ci-scope')
        with tempfile.TemporaryDirectory() as tmp:
            recorder = subprocess.Popen(
                [sys.executable, '-I', str(ROOT / 'scripts/ci-trigger-paths.py'), 'record', '--job', 'fork-kill',
                 '--', sys.executable, '-I', '-c', self.FORK_KILL],
                env={**os.environ, 'CI_TRIGGER_READS': tmp}, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, start_new_session=True)
            try:
                _, stderr = recorder.communicate(timeout=120)
            except subprocess.TimeoutExpired:
                stderr = 'record did not end within 120 s'
            finally:
                # Whatever record left in its session ends with it; strace runs as root under sudo.
                kill_session = ['pkill', '-9', '-s', str(recorder.pid)]
                if os.geteuid() != 0 and shutil.which('sudo'):
                    subprocess.run(['sudo', '-n', *kill_session], capture_output=True)
                # Where sudo wants a password, strace ran as this user, and this reaches it.
                subprocess.run(kill_session, capture_output=True)
                try:
                    os.killpg(recorder.pid, 9)
                except (ProcessLookupError, PermissionError):
                    pass
                try:
                    recorder.communicate(timeout=10)
                except subprocess.TimeoutExpired:
                    pass
        self.assertNotIn('before the command reported a status', stderr)
        self.assertNotIn('PTRACE_LISTEN', stderr)
        self.assertEqual(recorder.returncode, 0, stderr)

    def test_a_wrapper_that_outlives_strace_reports_its_own_status(self):
        self.assertEqual(self.record_under_fake_strace(
            ['sh', '-c', self.STARTED + 'sleep 1; exit 7'], survives=True), (7, 1))

    def test_a_wrapper_gone_before_it_is_watched_still_reports_its_status(self):
        # The wrapper wrote its status and exited before record could open a pidfd on it.
        self.assertEqual(self.record_under_fake_strace(
            ['sh', '-c', self.STARTED + 'exit 0'], survives=True, gone_before_pidfd=True), (0, 1))

    def test_an_open_of_cached_bytecode_is_a_read_of_its_source(self):
        spec = importlib.util.spec_from_file_location('ci_trigger_paths', ROOT / 'scripts/ci-trigger-paths.py')
        tool = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(tool)
        root = str(ROOT.resolve())
        log = '\n'.join([
            f'1 openat(AT_FDCWD, "x", O_RDONLY) = 3<{root}/bench/chromium/__pycache__/renders_host_record.cpython-312.pyc>',
            f'1 openat(AT_FDCWD, "y", O_RDONLY) = 4<{root}/Makefile>',
            f'1 openat(AT_FDCWD, "z", O_RDONLY) = 5<{root}/untracked/__pycache__/gone.cpython-312.pyc>',
            '1 openat(AT_FDCWD, "w", O_RDONLY) = 6</usr/lib/python3.12/os.py>',
        ])
        with tempfile.TemporaryDirectory() as tmp:
            trace = Path(tmp) / 'trace'
            trace.write_text(log + '\n')
            found = tool.opened(trace, {'bench/chromium/renders_host_record.py', 'Makefile'})
        self.assertEqual(found, {'bench/chromium/renders_host_record.py', 'Makefile'})


if __name__ == '__main__':
    unittest.main(verbosity=1)
