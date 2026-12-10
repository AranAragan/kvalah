import argparse
import contextlib
import hashlib
import io
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import notary_resume as notary


JOB = "12345678-9abc-4def-8012-3456789abcde"
OTHER = "01234567-89ab-4cde-8012-0123456789ab"


class NotaryResumeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.stage = Path(self.temp.name)
        self.trial = self.stage / "owner-acceptance"
        self.trial.mkdir()
        self.signed = self.trial / "signed/notarization-input.zip"
        self.signed.parent.mkdir()
        self.signed.write_bytes(b"synthetic upload staging")
        self.input_sha = hashlib.sha256(self.signed.read_bytes()).hexdigest()
        self.args = argparse.Namespace(commit="1"*40, tree="2"*40, team="TESTTEAM01",
                                       certificate="3"*40, identity="Developer ID Application: Test (TESTTEAM01)",
                                       submission_id=None, verify_only=False, allow_submit=True)

    def advance(self):
        notary.resume_locked(self.args, self.stage, self.stage / "source", self.stage / "fixture.zip",
                             "4"*64, self.trial)

    def test_existing_receipts_disagree(self):
        with self.assertRaisesRegex(notary.NotaryError, "submission ID differs"):
            notary.resolve_submission({"submission_id": JOB}, JOB, OTHER)

    def test_apple_log_must_match_exact_upload_and_job(self):
        info = {"id": JOB, "status": "Accepted"}
        log = {"jobId": JOB, "sha256": self.input_sha, "status": "Accepted", "statusCode": 0}
        notary.verify_apple_record(info, log, JOB, self.input_sha)
        for changes in ({"sha256": "0"*64}, {"jobId": OTHER}, {"issues": [{"severity": "warning"}]}):
            with self.assertRaises(notary.NotaryError):
                notary.verify_apple_record(info, dict(log, **changes), JOB, self.input_sha)

    def test_ambiguous_submission_remains_durable_without_second_upload(self):
        with patch.object(notary, "run"), patch.object(notary, "verify_product"), patch.object(
                notary, "notary_request", side_effect=subprocess.TimeoutExpired("submit", 150)) as request:
            with self.assertRaises(subprocess.TimeoutExpired):
                self.advance()
            self.assertEqual(notary.read_json(self.trial / "resume-state.json")["phase"], "SUBMISSION_UNCERTAIN")
            with self.assertRaisesRegex(notary.NotaryError, "An upload may exist"):
                self.advance()
            self.assertEqual(request.call_count, 1)
            self.assertEqual(request.call_args.args[0], "submit")

    def test_known_id_is_polled_without_upload(self):
        notary.write_json(self.trial / "submission.json", {"id": JOB})
        with patch.object(notary, "notary_request", return_value={"id": JOB, "status": "In Progress"}) as request, \
                patch.object(notary.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
            self.advance()
        self.assertEqual([call.args for call in request.call_args_list], [("info", JOB)]*3)
        state = notary.read_json(self.trial / "resume-state.json")
        self.assertEqual(state["submission_id"], JOB)
        self.assertEqual(state["phase"], "IN_PROGRESS")

    def test_child_signing_inherits_the_terminal(self):
        self.signed.unlink()
        self.signed.parent.rmdir()
        self.args.allow_submit = False
        def sign(*_, **options):
            self.assertFalse(options.get("capture", True))
            self.signed.parent.mkdir()
            self.signed.write_bytes(b"locally signed fixture")
        with patch.object(notary, "run", side_effect=sign) as invoke, self.assertRaisesRegex(
                notary.NotaryError, "No known submission ID"):
            self.advance()
        self.assertIn("test-sign", invoke.call_args.args)
        self.assertEqual(notary.read_json(self.trial / "resume-state.json")["phase"], "SIGNED")


if __name__ == "__main__":
    unittest.main()
