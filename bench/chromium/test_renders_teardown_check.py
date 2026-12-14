"""renders_teardown_check counts both of a VM's directories as what a stage left."""
import os
import sys
import tempfile
import unittest
from types import SimpleNamespace
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import renders_teardown_check as check  # noqa: E402


class BothVmDirectoriesAreCounted(unittest.TestCase):
    """RED BEFORE THE FIX (#2258): the census listed only vm-disks, so a stage that left a
    VM's runtime directory (its sockets and pid files, apart from its disk directory) was
    reported clean."""

    def test_a_runtime_directory_left_behind_is_a_clone_left(self):
        with tempfile.TemporaryDirectory() as d:
            vm_disks = os.path.join(d, "vm-disks")
            runtime_vm = os.path.join(d, "run", "boot-0123456789abcdef", "vm")
            os.makedirs(os.path.join(vm_disks, "ab"))
            os.makedirs(runtime_vm)
            opts = SimpleNamespace(state_dir="", vm_dir=vm_disks, runtime_vm_dir=runtime_vm,
                                   port=[], data_dir="", snapshot_tag="",
                                   run_dir=os.path.join(d, "gone"))
            with mock.patch.object(check, "processes", return_value={}), \
                    mock.patch.object(check, "out", return_value=""), \
                    mock.patch.object(check, "hugepages_free", return_value=0), \
                    mock.patch.object(check, "listening", return_value=set()):
                before = check.census(opts)
                os.makedirs(os.path.join(runtime_vm, "ab", "0123456789ab"))
                after = check.census(opts)
                left = check.leftovers(opts, before, after, {}, [])
        self.assertEqual(left["clones"], ["ab/0123456789ab"])

    def test_the_same_name_in_another_bucket_is_another_vm(self):
        """RED BEFORE THE FIX: the census kept only the leaf, so a leaked directory whose
        name matched one that was there before cancelled out and the stage read clean."""
        with tempfile.TemporaryDirectory() as d:
            runtime_vm = os.path.join(d, "vm")
            os.makedirs(os.path.join(runtime_vm, "ab", "0123456789ab"))
            before = check.vm_dirs(runtime_vm)
            os.makedirs(os.path.join(runtime_vm, "cd", "0123456789ab"))
            after = check.vm_dirs(runtime_vm)
        self.assertEqual(after - before, {"cd/0123456789ab"})


    def test_a_retired_disk_directory_is_no_clone(self):
        """RED BEFORE THE FIX: teardown renames a VM's disk directory to `.trash-<vm_id>` in
        its bucket for a drain to delete. The census counted every bucket entry as a VM
        directory, so it read as a leaked clone."""
        with tempfile.TemporaryDirectory() as d:
            vm_disks = os.path.join(d, "vm-disks")
            os.makedirs(os.path.join(vm_disks, "ab"))
            before = check.vm_dirs(vm_disks)
            os.makedirs(os.path.join(vm_disks, "ab", ".trash-vm-" + "0123456789abcdef" * 2))
            os.makedirs(os.path.join(vm_disks, "ab", "vm-0456"))
            after = check.vm_dirs(vm_disks)
        self.assertEqual(after - before, {"ab/vm-0456"})

    def test_the_stores_own_directory_is_no_bucket(self):
        """RED BEFORE THE FIX: `vm-disks/.pool` holds the store's lock and mark files, and the
        census listed it as a bucket, so a teardown's first retire, which makes it, read as
        leaked clones `.pool/phase-1000.lock` and `.pool/pending-<uid>`."""
        with tempfile.TemporaryDirectory() as d:
            vm_disks = os.path.join(d, "vm-disks")
            os.makedirs(os.path.join(vm_disks, "ab"))
            before = check.vm_dirs(vm_disks)
            os.makedirs(os.path.join(vm_disks, ".pool"))
            for name in ("phase-1000.lock", "pending-1000"):
                open(os.path.join(vm_disks, ".pool", name), "w").close()
            after = check.vm_dirs(vm_disks)
        self.assertEqual(after - before, set())

    def test_only_the_stores_own_names_are_skipped(self):
        """RED BEFORE THE FIX: the census skipped every dot name, so a directory a stage left
        at `vm-disks/ab/.mydisks` (or a dot-named bucket's entries) was not reported, while
        the store's own rule (`VmDiskStore::is_internal`) treats it as any other entry. Then
        it skipped every `.trash-` name, where the store's rule names exactly
        `.trash-vm-<32 hex>` and `.trash-pool-<32 hex>`."""
        hex32 = "0123456789abcdef" * 2
        with tempfile.TemporaryDirectory() as d:
            vm_disks = os.path.join(d, "vm-disks")
            os.makedirs(os.path.join(vm_disks, "ab"))
            before = check.vm_dirs(vm_disks)
            for internal in (".trash-vm-" + hex32, ".trash-pool-" + hex32, ".pool",
                             ".pool-1000-" + hex32 + "-0"):
                os.makedirs(os.path.join(vm_disks, "ab", internal))
            os.makedirs(os.path.join(vm_disks, ".pool", "cd"))
            for other in (".mydisks", ".trash-mine", ".trash-vm-0123", ".pool-mine"):
                os.makedirs(os.path.join(vm_disks, "ab", other))
            os.makedirs(os.path.join(vm_disks, ".mydisks", "data"))
            after = check.vm_dirs(vm_disks)
        self.assertEqual(after - before, {"ab/.mydisks", "ab/.trash-mine", "ab/.trash-vm-0123",
                                          "ab/.pool-mine", ".mydisks/data"})


if __name__ == "__main__":
    unittest.main()
