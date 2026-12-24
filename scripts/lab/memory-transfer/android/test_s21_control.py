"""Host tests. No key material, ADB process, phone, model or network required."""
import base64
import importlib.util
import json
import time
import unittest
from pathlib import Path
from unittest.mock import Mock

spec = importlib.util.spec_from_file_location("s21_control", Path(__file__).with_name("s21_control.py"))
c = importlib.util.module_from_spec(spec)
spec.loader.exec_module(c)
RUN = "123456789abcdef0"


class ControllerTests(unittest.TestCase):
    def test_proposal_can_never_open_the_general_server(self):
        plan = dict(scope="f"*64, run=RUN, expires_ms=int(time.time() * 1000) + 20000, cache=512)
        fields = c.command_fields("prepare", RUN, json.dumps(plan).encode())
        self.assertIn("mt013_scope", fields)
        self.assertNotIn("mt013_start", fields)
        for change in [dict(run="0"*16), dict(scope="0"), dict(cache=1), dict(cache=False),
                       dict(expires_ms=1), dict(expires_ms=int(time.time()*1000)+1000000),
                       dict(mt013_start="unexpected")]:
            with self.assertRaises(c.Refused):
                c.command_fields("prepare", RUN, json.dumps({**plan, **change}).encode())
        with self.assertRaises(c.Refused):
            c.command_fields("start", RUN, json.dumps(plan).encode())
        with self.assertRaises(c.Refused):
            c.command_fields("short", RUN + "\n", b"")

    def test_no_dispatch_without_user_permission(self):
        phone = c.Phone.__new__(c.Phone)
        phone.verify_image = Mock()
        phone.visible = Mock()
        phone.status = Mock(return_value={"state": "local_consent_required"})
        phone.send = Mock()
        with self.assertRaisesRegex(c.Refused, "local_consent_required"):
            phone.execute("short", RUN, b"")
        phone.send.assert_not_called()
        self.assertEqual(phone.execute("open", None, b"")["state"], "local_consent_required")
        phone.send.assert_not_called()

    def test_cache_qualification_and_legacy_consent_are_disjoint(self):
        phone = c.Phone.__new__(c.Phone)
        phone.verify_image = Mock()
        phone.visible = Mock()
        phone.status = Mock(return_value={"state": "armed"})
        phone.send = Mock(side_effect=c.Refused("controller_not_visible"))
        with self.assertRaisesRegex(c.Refused, "armed"):
            phone.execute("qualify-cache", RUN, b"")
        phone.send.assert_not_called()
        phone.status.return_value = {"state": "qualification_armed"}
        for action in ("short", "start"):
            with self.assertRaisesRegex(c.Refused, "qualification_armed|no_pending_session"):
                phone.execute(action, RUN, b"")
        phone.send.assert_not_called()
        with self.assertRaisesRegex(c.Refused, "controller_not_visible"):
            phone.execute("qualify-cache", RUN, b"")
        phone.send.assert_called_once()

    def test_unknown_or_locked_screen_is_a_refusal(self):
        p, t, w = "mWakefulness=Awake", "(current) deviceLocked=0", " showing=false"
        c.state_safe(p, t, w)
        for data in [("",t,w), (p,t,""), (p,t,w + "\nshowing=true"), (p,"",w),
                     (p,t + " deviceLocked=1",w), (p,t.replace("0","1"),w)]:
            with self.assertRaises(c.Refused):
                c.state_safe(*data)

    def test_do_not_hide_other_activity(self):
        phone = c.Phone.__new__(c.Phone)
        phone.shell = Mock(side_effect=["mWakefulness=Awake", "(current) deviceLocked=0",
                                      "showing=false", "mCurrentFocus=Window{123 u0 other/.Activity}"])
        with self.assertRaisesRegex(c.Refused, "phone_busy"):
            phone.visible(True)
        self.assertEqual(phone.shell.call_count, 4)

    def test_unknown_phone_or_ambiguous_receiver(self):
        phone = c.Phone.__new__(c.Phone)
        phone.reg = {"peer": "a" * 64}
        phone.shell = Mock(return_value="Broadcast completed: result=0")
        with self.assertRaises(c.Refused):
            phone.status()
        phone.shell.return_value = 'Broadcast completed: result=0, data="armed_' + "b"*64 + '"'
        with self.assertRaises(c.Refused):
            phone.status()

    def test_listener_and_saved_outcome_are_bound_to_the_requested_run(self):
        phone = c.Phone.__new__(c.Phone)
        phone.reg = {"peer": "a" * 64}
        phone.send = Mock(return_value="listening_" + phone.reg["peer"])
        self.assertEqual(phone.status(RUN), {"state": "listening"})
        with self.assertRaises(c.Refused):
            phone.status()
        phone.send.return_value = "listening_" + "b" * 64
        with self.assertRaises(c.Refused):
            phone.status(RUN)

        outcome = {"run": RUN, "event": "stopped", "native_wire_receipt": None}
        phone.send.return_value = "terminal_" + base64.b64encode(json.dumps(outcome).encode()).decode()
        self.assertEqual(phone.status(RUN), {"state": "saved_outcome", "outcome": outcome})
        with self.assertRaisesRegex(c.Refused, "outcome_scope"):
            phone.status("123456789abcdef1")

    def test_duplicate_fields_and_unknown_actions(self):
        with self.assertRaises(c.Refused):
            c.check_document(b'{"cache":0,"cache":512}')
        with self.assertRaises(c.Refused):
            c.command_fields("consent", RUN, b"")

    def test_ambiguous_reply_never_retries_the_start(self):
        phone = c.Phone.__new__(c.Phone)
        phone.verify_image = Mock()
        phone.visible = Mock()
        phone.status = Mock(return_value={"state": "armed"})
        phone.send = Mock(side_effect=c.Refused("controller_not_visible"))
        with self.assertRaises(c.Refused):
            phone.execute("short", RUN, b"")
        self.assertEqual(phone.send.call_count, 1)


if __name__ == "__main__":
    unittest.main()
