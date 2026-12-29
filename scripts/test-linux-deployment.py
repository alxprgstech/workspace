import importlib.machinery
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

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
        header = (
            "Project,BlockStatus,FileStatus,BlockUsed,BlockSoftLimit,BlockHardLimit,"
            "BlockGrace,FileUsed,FileSoftLimit,FileHardLimit,FileGrace"
        )
        empty = "#1020,ok,ok,0,0,2048,0,0,200,200,0"
        expected = "1020 0 0 0 2097152 200 200"
        report = lambda *rows: "\n".join((header, *rows)) + "\n"
        self.assertEqual(quota.parse_report(report(empty), 1020), expected)
        self.assertEqual(quota.parse_report(report(empty), 1021), "none")
        self.assertEqual(quota.parse_report(report(), 1020), "none")
        # Explicit zero limits remain zero; the runtime must prove hard limits.
        self.assertEqual(quota.parse_report(report("#1020,ok,ok,0,0,0,0,0,0,0,0"), 1020),
                         "1020 0 0 0 0 0 0")

        # Independent grace fields are always present in raw CSV, whether
        # inactive (0), active or expired, and must never shift quota values.
        for block_grace, file_grace in ((0, 0), (1798490000, 0), (0, 1798490000),
                                         (1798490000, 1798500000)):
            with self.subTest(block_grace=block_grace, file_grace=file_grace):
                row = f"#1020,soft,hard,3,2,2048,{block_grace},5,4,6,{file_grace}"
                self.assertEqual(quota.parse_report(report(row), 1020),
                                 "1020 3072 5 2048 2097152 4 6")
        self.assertEqual(quota.parse_report(report("#0,ok,ok,0,0,0,0,0,0,0,0", empty),
                                            1020), expected)
        for row, output in (
            ("#1020,ok,ok,0,2048,2048,0,0,200,200,0", "1020 0 0 2097152 2097152 200 200"),
            ("#1020,soft,ok,2049,2048,4096,1798600000,3,200,200,0",
             "1020 2098176 3 2097152 4194304 200 200"),
            ("#1020,ok,soft,1,0,2048,0,201,200,400,1798600001",
             "1020 1024 201 0 2097152 200 400"),
            ("#1020,hard,hard,4097,2048,4096,1798600000,401,200,400,1798600001",
             "1020 4195328 401 2097152 4194304 200 400"),
        ):
            with self.subTest(row=row):
                self.assertEqual(quota.parse_report(report(row), 1020), output)

        for malformed in (
            "", "garbage", header.replace("BlockUsed", "SpaceUsed") + "\n" + empty,
            report(empty, empty), report(empty, header), report(empty.replace("2048", "broken")),
            report(empty.replace("2048", "2G")), report(empty.replace("2048", "-1")),
            report(empty.replace("2048", "2.5")), report(empty.replace("2048", "2,048")),
            report(empty.replace("2048", str(1 << 54))),
            report(empty.replace(",200,200,0", ",200,200,18446744073709551616")),
            report(empty + ",0"), report(empty.rsplit(",", 1)[0]),
            report(empty.replace("#1020", "project-name")), report(empty.replace("ok", "unknown")),
            report(empty.replace("#1020", "#01020")), report(empty.replace("#1020", "#4294967296")),
            report(empty[:-1] + "7days"),
            report(empty, "#1021,ok,ok,0,0,broken,0,0,0,0,0"),
            "#1020 -- 1 0 2048 3 200 200 7days",
        ):
            with self.subTest(malformed=malformed), self.assertRaises(ValueError):
                quota.parse_report(malformed, 1020)

    def test_report_command_checks_diagnostics(self):
        header = (
            "Project,BlockStatus,FileStatus,BlockUsed,BlockSoftLimit,BlockHardLimit,"
            "BlockGrace,FileUsed,FileSoftLimit,FileHardLimit,FileGrace"
        )
        data = header + "\n#1020,ok,ok,0,0,2048,0,0,200,200,0\n"
        with mock.patch.object(quota.subprocess, "run") as process:
            process.return_value = mock.Mock(stdout=data, stderr="")
            self.assertEqual(quota.read_report(1020), "1020 0 0 0 2097152 200 200")
            process.assert_called_once_with(
                ["/usr/sbin/repquota", "-P", "-n", "-v", "-p", "-O", "csv", quota.ROOT],
                env=quota.ENV, check=True, stdout=quota.subprocess.PIPE,
                stderr=quota.subprocess.PIPE, text=True, timeout=30,
            )
            process.return_value.stderr = "scan failed"
            with self.assertRaises(ValueError):
                quota.read_report(1020)
            process.side_effect = quota.subprocess.CalledProcessError(1, ["repquota"])
            with self.assertRaises(quota.subprocess.CalledProcessError):
                quota.read_report(1020)
            process.side_effect = quota.subprocess.TimeoutExpired(["repquota"], 30)
            with self.assertRaises(quota.subprocess.TimeoutExpired):
                quota.read_report(1020)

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
