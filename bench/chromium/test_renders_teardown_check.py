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
                os.makedirs(os.path.join(runtime_vm, "0123456789abcdef"))
                after = check.census(opts)
                left = check.leftovers(opts, before, after, {}, [])
        self.assertEqual(left["clones"], ["0123456789abcdef"])


if __name__ == "__main__":
    unittest.main()
