import importlib.machinery
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest

path = Path(__file__).resolve().parents[1] / "deploy/linux/alxprgs-quota"
loader = importlib.machinery.SourceFileLoader("quota", str(path))
spec = importlib.util.spec_from_loader(loader.name, loader)
quota = importlib.util.module_from_spec(spec)
loader.exec_module(quota)


class HelperTests(unittest.TestCase):
    def test_request_ranges_and_arity(self):
        uid = "01234567-aaaa-bbbb-cccc-112233445566"
        self.assertEqual(quota.request(["assign", "1010", uid]), ("assign", 1010, uid))
        self.assertEqual(quota.request(["set", "1010", "4096", "16"]), ("set", 1010, (4096, 16)))
        for args in (
            ["assign", "1010", "../not-a-uuid"], ["show", "1009"], ["clear", "1000000"],
            ["set", "1010", "-1", "3"], ["set", "1010", "0", "3"], ["set", "1010", "3", "10000001"],
            ["show", "1010", "extra"], ["exec", "1010"], ["show", "1;id"],
        ):
            with self.subTest(args=args), self.assertRaises(ValueError):
                quota.request(args)

    def test_report_and_ambiguity(self):
        rows = "#1020 -- 0 0 2048 0 200 200"
        expected = "1020 0 0 0 2097152 200 200"
        self.assertEqual(quota.parse_report(rows, 1020), expected)
        self.assertEqual(quota.parse_report(rows, 1021), "none")
        self.assertEqual(quota.parse_report("1020 1 0 2048 7days 3 200 200", 1020),
                         "1020 1024 3 0 2097152 200 200")
        with self.assertRaises(ValueError):
            quota.parse_report(rows + "\n" + rows, 1020)
        with self.assertRaises(ValueError):
            quota.parse_report(rows.replace("2048", "broken"), 1020)

    def test_scope_and_symlinks(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "workspaces").mkdir()
            (root / "workspaces/good").mkdir()
            (root / "other").mkdir()
            (root / "workspaces/bad").symlink_to(root / "other", target_is_directory=True)
            fd = os.open(root, quota.DIR_FLAGS)
            try:
                child = quota.workspace_fd(fd, "good", os.getuid())
                self.assertEqual(os.fstat(child).st_ino, (root / "workspaces/good").stat().st_ino)
                os.close(child)
                with self.assertRaises(OSError):
                    quota.workspace_fd(fd, "bad", os.getuid())
                with self.assertRaises(ValueError):
                    quota.workspace_fd(fd, "good", os.getuid() + 1)
            finally:
                os.close(fd)


if __name__ == "__main__":
    unittest.main()
