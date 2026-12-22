"""Unit checks for the process-exit to Job-accounting boundary."""
import importlib.util
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch


@unittest.skipUnless(sys.platform == "win32", "AppContainer launcher requires Windows")
class JobDrainTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        path = Path(__file__).with_name("launch_fragment.py")
        spec = importlib.util.spec_from_file_location("fragment_test_launcher", path)
        cls.launcher = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.launcher)

    def test_signalled_process_can_precede_empty_job(self):
        status = [SimpleNamespace(total=1, active=1), SimpleNamespace(total=1, active=0)]
        clock = SimpleNamespace(monotonic=lambda: 9.9, sleep=lambda _: None)
        with patch.object(self.launcher, "snapshot", side_effect=status), \
                patch.object(self.launcher, "time", clock):
            final, rechecks = self.launcher.wait_for_own_job_exit(None, 10)
        self.assertEqual((final.total, final.active, rechecks), (1, 0, 1))

    def test_late_empty_job_does_not_authorize_a_terminal_proof(self):
        status = SimpleNamespace(total=1, active=0)
        with patch.object(self.launcher, "snapshot", return_value=status), \
                patch.object(self.launcher, "emit"), \
                patch.object(self.launcher, "time", SimpleNamespace(monotonic=lambda: 10.1)):
            with self.assertRaisesRegex(OSError, "deadline"):
                self.launcher.wait_for_own_job_exit(None, 10)

    def test_unexpected_job_member_is_rejected_without_waiting(self):
        status = SimpleNamespace(total=2, active=1)
        with patch.object(self.launcher, "snapshot", return_value=status), \
                patch.object(self.launcher, "emit"), \
                patch.object(self.launcher, "time", SimpleNamespace(monotonic=lambda: 9)):
            with self.assertRaisesRegex(OSError, "membership"):
                self.launcher.wait_for_own_job_exit(None, 10)


if __name__ == "__main__":
    unittest.main()
