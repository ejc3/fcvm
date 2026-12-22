#!/usr/bin/env python3
"""No committed benchmark record is larger than records.CAP_BYTES.

Raw records (per-request logs, analyzer dumps, server logs, traces) go to
ejc3/fcvm-bench-records and are listed in results/records-<campaign>.json;
results/ keeps the summaries. Without a cap the raw records of one campaign
(fe4d8666, 525 files, 813 MiB) were committed into every checkout of main.

RED BEFORE THE FIX: on 7c62d332 test_no_committed_record_exceeds_the_cap
failed with 312 files over 524288 bytes under bench/chromium/results, the
largest results/reqbench-40657613-s2/scale-20261105-020322-1485768/requests.jsonl
at 59,633,835 bytes.
"""

import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import records  # noqa: E402


def committed_sizes(prefixes):
    """{path: blob size} for every file the index holds under prefixes."""
    listing = subprocess.run(
        ["git", "ls-files", "-s", "-z", "--", *prefixes], cwd=records.REPO,
        check=True, capture_output=True, text=True,
    ).stdout.split("\0")[:-1]
    paths, blobs = [], []
    for line in listing:
        meta, path = line.split("\t", 1)
        paths.append(path)
        blobs.append(meta.split()[1])
    sizes = subprocess.run(
        ["git", "cat-file", "--batch-check=%(objectsize)"], cwd=records.REPO,
        input="\n".join(blobs) + "\n", check=True, capture_output=True, text=True,
    ).stdout.split()
    return dict(zip(paths, map(int, sizes)))


class RecordsCap(unittest.TestCase):
    def test_no_committed_record_exceeds_the_cap(self):
        sizes = committed_sizes(records.RECORD_DIRS)
        self.assertGreater(len(sizes), 100, "git ls-files found almost nothing; the check is vacuous")
        over = sorted(((size, path) for path, size in sizes.items() if size > records.CAP_BYTES),
                      reverse=True)
        if over:
            self.fail(f"{len(over)} committed records over {records.CAP_BYTES} bytes; raw records "
                      f"go to {records.RECORDS_REPOSITORY} (bench/chromium/records.py move, then "
                      f"manifest). Largest: {over[:5]}")

    def test_a_listed_record_is_not_also_committed(self):
        listed = set(records.listed())
        self.assertTrue(listed, "no manifest lists a moved record")
        committed = set(committed_sizes(records.RECORD_DIRS))
        self.assertEqual(sorted(listed & committed), [],
                         "a file is both committed and listed as moved")
        outside = [p for p in listed if not p.startswith(tuple(d + "/" for d in records.RECORD_DIRS))]
        self.assertEqual(outside, [], "a manifest lists a file outside the records directories")

    def test_a_moved_record_is_read_only_with_the_listed_bytes(self):
        path = records.listed("bench/chromium/results/reqbench-40657613-")[0]
        found = records.entry(os.path.join(records.REPO, path))
        data = records.read_moved(found)
        self.assertEqual(len(data), found["size"])
        with self.assertRaisesRegex(records.MissingRecord, "not the"):
            records.read_moved({**found, "sha256": "0" * 64})
        env = {k: v for k, v in os.environ.items() if k != records.RECORDS_ENV}
        with mock.patch.dict(os.environ, env, clear=True), \
                self.assertRaisesRegex(records.MissingRecord, "not in this checkout"):
            records.read_moved({**found, "fcvm_commit": "f" * 40})

    def test_a_listed_record_present_in_the_tree_is_held_to_the_manifest(self):
        """RED BEFORE THE FIX (codex review of 7c62d332..90c0c93e): a file at a
        listed path was returned from the tree unchecked, by records.read_bytes
        and by campaign_summary's Sources, so a regenerated or edited copy was
        read in place of the listed bytes."""
        import campaign_summary
        with tempfile.TemporaryDirectory() as run:
            path = os.path.join(run, "analysis.json")
            with open(path, "w") as handle:
                handle.write('{"run_id": "edited"}')
            listed = {records.repo_relative(path): {
                "path": records.repo_relative(path), "size": 2, "sha256": "0" * 64,
                "manifest": "results/records-test.json", "fcvm_commit": None,
                "repository": records.RECORDS_REPOSITORY, "records_commit": "f" * 40}}
            with mock.patch.object(records, "_manifests", return_value=listed):
                with self.assertRaisesRegex(records.MissingRecord, "not the 2 bytes"):
                    records.read_bytes(path)
                with self.assertRaisesRegex(campaign_summary.RunError, "not the 2 bytes"):
                    campaign_summary.Sources(run).read_json(path)

    def test_a_listed_record_that_is_a_symlink_is_held_to_the_manifest(self):
        """RED BEFORE THE FIX (codex review of 90c0c93e..a21361f1): the key
        resolved the file's own symlink, so a listed analysis.json linked to a
        file elsewhere was looked up under the target's path, found unlisted,
        and read unchecked."""
        with tempfile.TemporaryDirectory() as run, tempfile.TemporaryDirectory() as elsewhere:
            target = os.path.join(elsewhere, "analysis.json")
            with open(target, "w") as handle:
                handle.write('{"run_id": "edited"}')
            path = os.path.join(run, "analysis.json")
            os.symlink(target, path)
            # The name the manifests use: the directory resolved, the file not.
            key = os.path.relpath(os.path.join(os.path.realpath(run), "analysis.json"), records.REPO)
            listed = {key: {
                "path": key, "size": 2, "sha256": "0" * 64,
                "manifest": "results/records-test.json", "fcvm_commit": None,
                "repository": records.RECORDS_REPOSITORY, "records_commit": "f" * 40}}
            with mock.patch.object(records, "_manifests", return_value=listed):
                with self.assertRaisesRegex(records.MissingRecord, "not the 2 bytes"):
                    records.read_bytes(path)

    def test_a_dot_dot_after_an_alias_names_the_file_it_opens(self):
        """RED BEFORE THE FIX (codex review of a21361f1..eddc882f): abspath
        collapsed alias/.. before the alias was resolved, so the key named
        another file than the one opened and a listed record was read
        unchecked; and a run directory that is itself a symlink kept the
        link in its prefix, so `move` and `manifest` listed nothing under it."""
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "real", "x"))
            os.makedirs(os.path.join(tmp, "real", "run"))
            with open(os.path.join(tmp, "real", "run", "analysis.json"), "w") as handle:
                handle.write('{"run_id": "edited"}')
            os.symlink(os.path.join(tmp, "real", "x"), os.path.join(tmp, "alias"))
            key = os.path.relpath(os.path.join(os.path.realpath(tmp), "real", "run", "analysis.json"),
                                  records.REPO)
            listed = {key: {
                "path": key, "size": 2, "sha256": "0" * 64,
                "manifest": "results/records-test.json", "fcvm_commit": None,
                "repository": records.RECORDS_REPOSITORY, "records_commit": "f" * 40}}
            with mock.patch.object(records, "_manifests", return_value=listed):
                with self.assertRaisesRegex(records.MissingRecord, "not the 2 bytes"):
                    records.read_bytes(os.path.join(tmp, "alias", "..", "run", "analysis.json"))
            os.symlink(os.path.join(tmp, "real", "run"), os.path.join(tmp, "run-link"))
            real = os.path.relpath(os.path.join(os.path.realpath(tmp), "real", "run"), records.REPO)
            with mock.patch.object(records, "committed_files",
                                   side_effect=lambda prefix: [prefix + "analysis.json"]):
                self.assertEqual(records.run_raw_files(os.path.join(tmp, "run-link")),
                                 [real + "/analysis.json"])

    def test_a_run_named_through_a_directory_alias_finds_its_moved_records(self):
        """RED BEFORE THE FIX (codex review of 7c62d332..90c0c93e): the manifest
        key kept the alias's own path, so a run directory named through a
        symlink had no moved records and campaign_summary called its
        analysis.json missing."""
        import campaign_summary
        path = records.listed("bench/chromium/results/reqbench-40657613-r1-c8/analysis.json")[0]
        run = os.path.dirname(os.path.join(records.REPO, path))
        with tempfile.TemporaryDirectory() as tmp:
            alias = os.path.join(tmp, "run")
            os.symlink(run, alias)
            self.assertIsNotNone(records.entry(os.path.join(alias, "analysis.json")))
            self.assertTrue(campaign_summary.Sources(alias).exists(os.path.join(alias, "analysis.json")))

    def test_a_boot_race_campaign_moves_its_raw_files_and_keeps_its_summary(self):
        """bench/boot-race runs use their own raw patterns, and their manifest goes beside them. RED BEFORE
        THE CHANGE: run_raw_files matched the chromium patterns and listed none of a boot-race run's files."""
        run = os.path.join(records.BOOT_RACE_RESULTS, "boot-race-test")
        prefix = os.path.relpath(run, records.REPO) + "/"
        names = ["samples.jsonl", "lambda-reports.json", "setup.json"]
        with mock.patch.object(records, "committed_files", side_effect=lambda pre: [pre + n for n in names]):
            raw = records.run_raw_files(run)
        self.assertEqual(sorted(raw), sorted(prefix + n for n in names if n != "setup.json"))
        self.assertEqual(records.results_dir([run]), records.BOOT_RACE_RESULTS)
        self.assertEqual(records.results_dir([os.path.join(records.RESULTS, "x")]), records.RESULTS)
        with self.assertRaises(SystemExit):
            records.results_dir([run, os.path.join(records.RESULTS, "x")])

    def test_a_renders_campaign_moves_its_rows_and_keeps_what_a_summary_cites(self):
        """A pages-mode campaign (results/renders-<id>/<run>) moves each run's per-render rows and its samples;
        the run's own summary, teardown and host record stay. RED BEFORE THE CHANGE: run_raw_files matched the
        chromium patterns and listed neither file."""
        campaign = os.path.join(records.RESULTS, "renders-test")
        names = ["renders.jsonl", "samples.jsonl", "summary.json", "teardown.json", "host-record.txt"]
        for run in (os.path.join(campaign, "held-a"), campaign):
            prefix = os.path.relpath(run, records.REPO) + "/"
            mine = names if run != campaign else ["held-a/" + n for n in names] + ["transforms.json"]
            with mock.patch.object(records, "committed_files", side_effect=lambda pre, mine=mine: [pre + n for n in mine]):
                raw = records.run_raw_files(run)
            self.assertEqual(sorted(raw), sorted(prefix + n for n in mine if n.endswith(("renders.jsonl", "samples.jsonl"))))
        self.assertEqual(records.results_dir([campaign]), records.RESULTS)
        # another chromium run's top-level samples.jsonl is not a renders campaign's
        other = os.path.join(records.RESULTS, "campaign-x")
        with mock.patch.object(records, "committed_files", side_effect=lambda pre: [pre + "samples.jsonl"]):
            self.assertEqual(records.run_raw_files(other), [])

    def test_a_start_rate_campaign_moves_every_file(self):
        """bench/start-rate keeps nothing of a campaign but its manifest: the report, the scripts that recompute it
        and the cells all go to the records repository. RED BEFORE THE CHANGE: records.py had no
        START_RATE_RESULTS, and a start-rate run's files matched the chromium patterns."""
        run = os.path.join(records.START_RATE_RESULTS, "start-rate-test")
        prefix = os.path.relpath(run, records.REPO) + "/"
        names = ["REPORT.md", "recompute.py", "cb/results-mladder/M-c1/ol-r500-l1/s0/samples.jsonl"]
        with mock.patch.object(records, "committed_files", side_effect=lambda pre: [pre + n for n in names]):
            raw = records.run_raw_files(run)
        self.assertEqual(sorted(raw), sorted(prefix + n for n in names))
        self.assertEqual(records.results_dir([run]), records.START_RATE_RESULTS)
        with self.assertRaises(SystemExit):
            records.results_dir([run, os.path.join(records.BOOT_RACE_RESULTS, "x")])

    def test_the_start_rate_campaign_is_listed(self):
        """The index of the campaign behind the start-rate numbers in CLAUDE.md, kernel/README.md and REPORT.md:
        its report, the script that recomputes them and each reported cell's samples. RED BEFORE THE CHANGE:
        MANIFEST_DIRS did not name bench/start-rate/results, so none of them was listed."""
        campaign = "bench/start-rate/results/start-rate-20261214/"
        listed = set(records.listed(campaign))
        for name in ("REPORT.md", "README.md", "recompute.py", "redact.py", "numbers.md", "identities.txt"):
            self.assertIn(campaign + name, listed)
        for cell in ("cb/results-mladder/M-c1", "cb/results-mladder/X2-p2", "cb/results-mladder/X3-775",
                     "xkey/cb/results-mladder/X0-key", "prof775/cb/results-mladder/X3-700p",
                     "prof1000c/cb/results-mladder/X3-850p", "prof1000d/cb/results-mladder/X3-1000p"):
            self.assertTrue(any(p.startswith(f"{campaign}{cell}/") and p.endswith("/samples.jsonl") for p in listed),
                            f"no samples of {cell} are listed")

    def test_manifest_removes_staged_raw_files_that_were_never_committed(self):
        """A boot-race run's raw files are staged, never committed, then moved. RED BEFORE THE FIX (local codex
        review of the boot-race PR): manifest wrote the manifest and then failed in `git rm`, which refuses a file
        whose index differs from HEAD, so the files stayed and a retry refused the existing manifest."""
        with tempfile.TemporaryDirectory() as tmp:
            repo, recs = os.path.join(tmp, "fcvm"), os.path.join(tmp, "records")
            path = "bench/boot-race/results/c1/samples.jsonl"

            def git(cwd, *args):
                subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args], cwd=cwd,
                               check=True, capture_output=True)

            for d in (repo, recs):
                os.makedirs(os.path.join(d, os.path.dirname(path)))
                with open(os.path.join(d, path), "w") as f:
                    f.write('{"lane": "fcvm-file"}\n')
                git(d, "init", "-q")
            os.makedirs(os.path.join(repo, "bench/chromium"))
            with open(os.path.join(HERE, "records.py")) as src, \
                    open(os.path.join(repo, "bench/chromium/records.py"), "w") as dst:
                dst.write(src.read())
            git(repo, "add", "bench/chromium/records.py")
            git(repo, "commit", "-q", "-m", "base")
            git(repo, "add", path)
            git(recs, "add", path)
            git(recs, "commit", "-q", "-m", "records")
            r = subprocess.run([sys.executable, "bench/chromium/records.py", "manifest", "--campaign", "c1",
                                "--records", recs, "bench/boot-race/results/c1"], cwd=repo,
                               capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertTrue(os.path.exists(os.path.join(repo, "bench/boot-race/results/records-c1.json")))
            self.assertFalse(os.path.exists(os.path.join(repo, path)))
            listed = subprocess.run(["git", "ls-files", "--", path], cwd=repo, capture_output=True, text=True)
            self.assertEqual(listed.stdout, "")


if __name__ == "__main__":
    unittest.main()
