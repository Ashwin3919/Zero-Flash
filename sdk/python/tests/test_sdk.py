"""The SDK against the real flash binary (FLASH_BIN, or the repository's target/debug/flash) and a local mock
model. Build flash first: `cargo build`."""

import os
import pathlib
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
sys.path.insert(0, str(HERE))

from flash_agent_sdk import FlashError, Result, run, stream  # noqa: E402
from mock_model import Mock, answer, status, tool_call  # noqa: E402

BIN = os.environ.get("FLASH_BIN") or str(HERE.parents[2] / "target" / "debug" / "flash")


class SdkTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = pathlib.Path(self.tmp.name)
        self.work, self.home = root / "work", root / "home"
        self.work.mkdir()
        self.mock = None

    def tearDown(self):
        if self.mock:
            self.mock.close()
        self.tmp.cleanup()

    def options(self, mock, **more):
        self.mock = mock
        base = dict(binary=BIN, provider="openai-chat", api_base=mock.base, api_key_env="FLASH_SDK_TEST_KEY",
                    model="mock", workdir=str(self.work), flash_home=str(self.home), env={"FLASH_SDK_TEST_KEY": "k"})
        base.update(more)
        return base

    def test_run_returns_the_result_and_the_files_changed(self):
        seen = []
        r = run("make a file", on_event=seen.append, **self.options(Mock([tool_call("echo made > made.txt"), answer("all done")])))
        self.assertIsInstance(r, Result)
        self.assertTrue(r.ok, r)
        self.assertEqual((r.status, r.exit_code, r.summary, r.turns), ("done", 0, "all done", 2))
        self.assertEqual((r.input_tokens, r.output_tokens, r.cost_usd), (220, 15, None))
        self.assertEqual(r.files_changed, [{"status": "A", "path": "made.txt"}])
        self.assertEqual((self.work / "made.txt").read_text().strip(), "made")
        self.assertTrue(pathlib.Path(r.session).is_dir())
        self.assertEqual([e["type"] for e in seen], [e["type"] for e in r.events])
        self.assertIn("tool_start", [e["type"] for e in r.events])

    def test_stream_yields_events_in_order_then_the_result(self):
        events = list(stream("make a file", **self.options(Mock([tool_call("echo hi"), answer("ok")]))))
        types = [e["type"] for e in events]
        self.assertEqual(types[-1], "result")
        self.assertLess(types.index("tool_start"), types.index("tool_end"))
        self.assertLess(types.index("tool_end"), types.index("text"))
        self.assertEqual(events[types.index("tool_start")]["command"], "echo hi")

    def test_a_failed_run_is_a_result_not_an_exception(self):
        r = run("hi", **self.options(Mock([status(401, '{"error": {"message": "bad key", "type": "authentication_error"}}')])))
        self.assertEqual((r.status, r.exit_code, r.ok), ("error", 1, False))
        self.assertIn("bad key", r.summary)

    def test_settings_and_limits_reach_the_run(self):
        mock = Mock([tool_call("true"), answer("never sent")])
        r = run("loop", **self.options(mock, max_turns=1, settings={"backup_model": "spare"}))
        self.assertEqual(r.status, "stopped_max_turns")
        self.assertEqual(len(mock.requests), 1)

    def test_a_session_can_be_continued(self):
        mock = Mock([answer("first"), answer("second")])
        first = run("hello", **self.options(mock))
        again = run("and again", **self.options(mock, resume=first.session))
        self.assertEqual((again.summary, again.session), ("second", first.session))
        self.assertIn("hello", str(mock.requests[1]["messages"]), "the continued run carries the first message")

    def test_stopping_early_interrupts_the_run_and_keeps_the_session(self):
        import json
        import time
        session = pathlib.Path(self.tmp.name) / "session"
        events = stream("wait", **self.options(Mock([tool_call("sleep 60"), answer("never")]), session_dir=str(session)))
        started = time.time()
        for e in events:
            if e["type"] == "tool_start":
                break
        events.close()
        self.assertLess(time.time() - started, 15, "the sleeping command was stopped")
        meta = json.loads((session / ".state" / "meta.json").read_text())
        self.assertEqual(meta["status"], "idle", "saved, ready to continue with resume=")
        self.assertIn('"interrupt"', (session / "log" / "journal.jsonl").read_text())
        self.assertIn("interrupted by the user", (session / "transcript.json").read_text())

    def test_flash_that_cannot_run_raises(self):
        with self.assertRaises(FlashError) as e:
            run("x", **self.options(Mock([]), settings={"hooks": {}}))
        self.assertIn("FLASH_HOME/config.json", str(e.exception))
        with self.assertRaises(FlashError):
            run("x", binary=str(self.work / "no-such-flash"))


if __name__ == "__main__":
    unittest.main()
