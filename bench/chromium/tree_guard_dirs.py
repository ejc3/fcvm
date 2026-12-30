#!/usr/bin/env python3
"""A tree-wide guard: every consumer of a VM's two directories treats them as two.

A VM has two directories (`fcvm::paths`): its runtime directory, which holds its sockets, pid
files and markers, and its disk directory on the store, which holds its disks. Every consumer of
either, in fcvm, its tests, the benches and the scripts, has to build a runtime file on the
runtime directory and a disk on the disk directory, and reap or check both. Four consumers did
not when the runtime directory moved to tmpfs (#2258): the bench forensics fixture put pasta.pid
in the disk directory, the start pieces put the clone's disks in the runtime directory, and the
bench's fast teardown and a signal test reaped and checked the disk directory only. This reads
the code and fails on each shape, and on a `reqbench` name reqbench.py does not define.

It runs in the actionlint job, which runs on every pull request that runs CI (the step
"Tree-wide guards"). As a Rust test in the VM jobs it did not run for a change to bench/ alone
(#3195). Run it locally with `cd bench/chromium && python3 -m unittest -v tree_guard_dirs`.
"""
import os
import re
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
# Not read: this file, whose patterns and examples are the shapes it finds, and the start trace
# tests, whose fixtures are strace lines and directory names.
UNREAD = ("bench/chromium/" + os.path.basename(__file__), "tests/test_start_dir_reads.rs")

# What fcvm keeps in a VM's runtime directory and nowhere else.
RUNTIME_FILES = ("pasta.pid", "firecracker.sock", "vsock.sock", "uffd.sock", "container-ready",
                 "container-health", "container-exit", "rdp.sock")
# What names a VM's disk directory, in the code that builds a path on it.
DISK_DIR = ("vm-disks", "vm_disk_dir", "disk_dir", "clone_data_dir(", "safe_vm_data_dir(")
# What is a VM's disk directory's and nowhere else.
DISK_FILES = ('"disks', "rootfs.raw", "disk.raw", "disk-dir-staging")
# What names a VM's runtime directory, in the code that builds a path on it.
RUNTIME_DIR = ("runtime_dir(", "vm_runtime_dir", ".runtime")
# What a file names when it handles the runtime directory at all.
NAMES_THE_RUNTIME_DIR = ("vm_runtime_dir", "runtime_dir", "runtime-vm-dir", "/vm/")
# The bench's reaps and checks of a VM's directories, which take both.
BENCH_PAIR_CALLS = ("reap_disk(", "left_on_disk(", "teardown_fast(", "teardown_normal(")

# A consumer whose shape is the rule's on purpose, with why. An empty text allows the whole file.
ALLOWED = (
    ("src/commands/vm.rs", 'source_vsock_socket_path = Some(disk_dir.join("vsock.sock"))',
     "a raw VM has no vsock; the path is the key a restore finds the source's disk directory by"),
    ("src/commands/snapshot.rs", 'socket_path: &data_dir.join("firecracker.sock")',
     "data_dir is the runtime directory there; the disk directory is the field above"),
    ("tests/test_reclaim.rs", 'disk_dir.join("pasta.pid")',
     "asserts that pasta.pid is not in the disk directory"),
    ("tests/test_reclaim.rs", 'runtime_dir.join("firecracker.sock").exists()',
     "the disk directory's check is the line above"),
    ("tests/test_race_gym_controller.rs", "", "lock names the gym masks, not paths it reaps"),
    ("tests/test_diff_snapshot.rs", "",
     "checks that the ancestors' disk directories are gone before a restore reads their disks (#608)"),
)

READ_ROOTS = ("src", "tests", "bench", "scripts")
# A recorded run's copies of the harness (results, report evidence) and captured pages are not code.
SKIPPED_DIRS = {"target", "corpus", "corpus-live", "results", "traces", "report", "evidence",
                "node_modules", "__pycache__"}
TEST_MODULE = "#[cfg" + "(test)]\nmod "


def allowed(path, line):
    return any(file == path and snippet and snippet in line for file, snippet, _ in ALLOWED)


def bench_test(path):
    """A bench test, which the directory rules leave out: its fixtures make stale layouts on purpose."""
    return path.startswith("bench/") and os.path.basename(path).startswith("test_")


def call_text(lines, at, start):
    """The call that begins at `start` of line `at`, up to its closing parenthesis (12 lines at most)."""
    rest = "\n".join(lines[at:at + 12])[start:]
    depth = 0
    for end, c in enumerate(rest):
        depth += {"(": 1, ")": -1}.get(c, 0)
        if c == ")" and depth == 0:
            return rest[:end]
    return rest


def reaps_or_checks(lines):
    """Whether some line near one that names a VM's disk directory removes or checks a path."""
    disk = ("vm_disk_dir(", "clone_data_dir(", "vm-disks/", "vm_disk_dir_under(")
    verbs = ("remove_dir_all", "rmtree", "rm -rf", ".is_dir()", ".exists()", "lexists", "isdir",
             "[ -d ", "[ -e ")
    return any(any(d in line for d in disk)
               and any(v in near for near in lines[max(at - 5, 0):at + 6] for v in verbs)
               for at, line in enumerate(lines))


def findings(path, text):
    """The findings of one file's `text` (its code only, for a source file of fcvm)."""
    if bench_test(path):
        return []
    lines = text.split("\n")
    found = []

    def near(at, markers):
        return any(marker in line for line in lines[max(at - 3, 0):at + 1] for marker in markers)

    for at, line in enumerate(lines):
        if allowed(path, line):
            continue
        if any(file in line for file in RUNTIME_FILES) and near(at, DISK_DIR):
            found.append(f"{path}:{at + 1}: a runtime directory file built on a disk directory: {line.strip()}")
        if any(file in line for file in DISK_FILES) and near(at, RUNTIME_DIR):
            found.append(f"{path}:{at + 1}: a disk directory file built on a runtime directory: {line.strip()}")
        if path.startswith("bench/") and path.endswith(".py") and not line.lstrip().startswith("def "):
            for call in BENCH_PAIR_CALLS:
                start = line.find(call)
                if start >= 0 and "runtime_dir" not in call_text(lines, at, start):
                    found.append(f"{path}:{at + 1}: {call}...) is given the disk directory and not the "
                                 "runtime directory")
    whole_file_allowed = any(file == path and not snippet for file, snippet, _ in ALLOWED)
    if reaps_or_checks(lines) and not any(m in text for m in NAMES_THE_RUNTIME_DIR) and not whole_file_allowed:
        found.append(f"{path}: reaps or checks VM disk directories and never names a runtime directory")
    return found


def consumers(root):
    """[(path, code)] of fcvm's sources (above the test module), its tests, and every script and
    harness under bench/ and scripts/. Bench tests are read for the reqbench name rule."""
    files = []
    stack = [os.path.join(root, d) for d in READ_ROOTS]
    while stack:
        with os.scandir(stack.pop()) as entries:
            for entry in entries:
                relative = os.path.relpath(entry.path, root)
                # The entry's own type: a link to a directory elsewhere (another checkout linked
                # under bench/) is not this tree's, and is not followed.
                if entry.is_dir(follow_symlinks=False):
                    if entry.name not in SKIPPED_DIRS:
                        stack.append(entry.path)
                    continue
                if not entry.name.endswith((".rs", ".py", ".sh")) or relative in UNREAD:
                    continue
                # A selected script that cannot be read fails the audit: skipping it would let
                # the others satisfy the count without it.
                with open(entry.path, "rb") as f:
                    text = f.read().decode("utf-8", errors="replace")
                if relative.startswith("src/"):
                    text = text.split(TEST_MODULE)[0]
                files.append((relative, text))
    return files


def reqbench_names(reqbench):
    """The names bench/chromium/reqbench.py defines at its top level: its functions, classes,
    assignments and imports."""
    names = set()
    top = (r"(?m)^(?:(?:async\s+)?def\s+(\w+)|class\s+(\w+)|(\w+)\s*(?::[^=\n]*)?="
           r"|import\s+(\w+)(?:\s+as\s+(\w+))?)")
    for match in re.finditer(top, reqbench):
        names.update(filter(None, match.groups()))
    for match in re.finditer(r"(?m)^from\s+\S+\s+import\s+(\([^)]*\)|[^\n]*)", reqbench):
        names.update(re.findall(r"[A-Za-z_]\w*", re.sub(r"#[^\n]*", "", match[1])))
    return names


def undefined_reqbench_names(path, text, defined):
    """The reqbench names a bench file uses that reqbench.py does not define: a caller left
    behind by a rename (restore-matrix.py's `reqbench.vm_runtime_dir`)."""
    # Not Python, or a test that writes and imports a stand-in reqbench of its own.
    if not path.endswith(".py") or path == "bench/chromium/test_renders_worker.py":
        return []
    files = {"py", "sh", "jsonl", "json", "log", "txt"}
    used = set(re.findall(r"(?:^|[^/\w-])reqbench\.([A-Za-z_]\w*)", text)) - files
    # Each imported item's first word is the name reqbench exports; a word after `as` is this
    # file's own alias for it.
    for match in re.finditer(r"(?m)^\s*from\s+reqbench\s+import\s+(\([^)]*\)|[^\n]*)", text):
        for item in re.sub(r"#[^\n]*", "", match[1]).split(","):
            word = re.search(r"[A-Za-z_]\w*", item)
            if word:
                used.add(word[0])
    return [f"{path}: uses reqbench.{name}, which reqbench.py does not define"
            for name in sorted(used - defined)]


class VmDirectoryConsumers(unittest.TestCase):
    def test_every_consumer_treats_the_two_vm_directories_as_two(self):
        files = consumers(ROOT)
        self.assertGreater(len(files), 300, f"read only {len(files)} files")
        with open(os.path.join(ROOT, "bench/chromium/reqbench.py"), encoding="utf-8") as f:
            defined = reqbench_names(f.read())
        self.assertGreater(len(defined), 100, f"read {len(defined)} reqbench names")
        found = [line for path, text in files
                 for line in findings(path, text) + undefined_reqbench_names(path, text, defined)]
        self.assertEqual(found, [], "\n".join(found))
        for file, _, _ in ALLOWED:
            self.assertTrue(os.path.exists(os.path.join(ROOT, file)),
                            f"{file} is allowed and no longer exists: remove its entry")

    def test_the_start_rate_bench_makes_the_vm_directory_as_a_start_does(self):
        # A root run of the bench made the shared vm/ with create_dir_all, root's, and the store owner's
        # later starts could not make their directories in it (#2258).
        with open(os.path.join(ROOT, "bench/start-rate/pieces/src/pieces.rs"), encoding="utf-8") as f:
            source = f.read()
        body = source.split("async fn runtime_dir(held: &mut Held)", 1)[1].split("\n}\n", 1)[0]
        made, own = body.find("make_vm_dir("), body.find("make_own_vm_dir(")
        self.assertTrue(0 <= made < own, f"vm/ is made before the VM's own directory:\n{body}")

    def test_each_shape_is_found_where_it_was_and_not_in_its_fix(self):
        old = '        path = os.path.join(args.data_root, "vm-disks", bucket, clone["vm_id"], "pasta.pid")'
        self.assertEqual(len(findings("bench/chromium/corpus_mem.py", old)), 1)
        self.assertEqual(findings("bench/chromium/corpus_mem.py",
                                  '        path = os.path.join(clone["vm_runtime_dir"], "pasta.pid")'), [])
        old = '    let vm_dir = runtime_dir(held).await?.join("disks");'
        self.assertEqual(len(findings("bench/start-rate/pieces/src/pieces.rs", old)), 1)
        self.assertEqual(findings("bench/start-rate/pieces/src/pieces.rs",
                                  '    let vm_dir = disk_dir(held).await?.join("disks");'), [])
        old = "    reaped = reap_disk(out, data_root, state_path, data_dir, expected_owner)"
        self.assertEqual(len(findings("bench/chromium/reqbench.py", old)), 1)
        self.assertEqual(findings("bench/chromium/reqbench.py",
                                  "    reaped = reap_disk(out, data_root, state_path, data_dir, expected_owner,\n"
                                  "                       runtime_dir=runtime_dir)"), [])
        old = ("        let dir = fcvm::paths::vm_disk_dir(&vm_id);\n"
               "        std::fs::remove_dir_all(&dir).ok();")
        self.assertEqual(len(findings("tests/test_signal_cleanup.rs", old)), 1)
        fixed = old + "\n        std::fs::remove_dir_all(state.vm_runtime_dir()).ok();"
        self.assertEqual(findings("tests/test_signal_cleanup.rs", fixed), [])

    def test_a_reqbench_name_the_harness_does_not_define_is_found(self):
        defined = reqbench_names("import os\ndef vm_disk_dir(data_root, vm_id):\n    pass\n"
                                 "STATE_LOCK_WAIT_S = 5.0\nfrom x import (\n    a,  # why\n    b,\n)\n")
        self.assertLessEqual({"os", "vm_disk_dir", "STATE_LOCK_WAIT_S", "a", "b"}, defined)
        self.assertNotIn("why", defined)
        old = "        disk = Path(reqbench.vm_runtime_dir(str(self.data_root), vm_id))"
        self.assertEqual(len(undefined_reqbench_names("bench/restore-matrix.py", old, defined)), 1)
        fine = ("x = reqbench.vm_disk_dir(r, v); reqbench.os.kill; reqbench.STATE_LOCK_WAIT_S\n"
                "from reqbench import (a, b)  # reqbench.py")
        self.assertEqual(undefined_reqbench_names("bench/restore-matrix.py", fine, defined), [])
        # An alias names nothing in reqbench.
        aliased = ("from reqbench import vm_disk_dir as disk_path\n"
                   "from reqbench import (\n    a as first,  # why\n    b,\n)\n")
        self.assertEqual(undefined_reqbench_names("bench/restore-matrix.py", aliased, defined), [])
        wrong = "from reqbench import vm_runtime_dir as disk_path\n"
        self.assertEqual(
            undefined_reqbench_names("bench/restore-matrix.py", wrong, defined),
            ["bench/restore-matrix.py: uses reqbench.vm_runtime_dir, which reqbench.py does not define"])

    def scratch_tree(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        for d in READ_ROOTS:
            os.mkdir(os.path.join(root.name, d))
        return root.name

    def test_the_consumer_scan_does_not_follow_a_linked_directory(self):
        root, elsewhere = self.scratch_tree(), self.scratch_tree()
        for path in (os.path.join(root, "bench/own.py"), os.path.join(elsewhere, "theirs.py")):
            with open(path, "w", encoding="utf-8") as f:
                f.write("x = 1\n")
        os.symlink(elsewhere, os.path.join(root, "bench/linked"))
        self.assertEqual([path for path, _ in consumers(root)], ["bench/own.py"])

    def test_the_consumer_scan_fails_on_a_script_it_cannot_read(self):
        root = self.scratch_tree()
        # A link to nothing: reading it fails as root too.
        os.symlink(os.path.join(root, "nothing"), os.path.join(root, "bench/gone.py"))
        with self.assertRaisesRegex(OSError, "gone.py"):
            consumers(root)


if __name__ == "__main__":
    unittest.main()
