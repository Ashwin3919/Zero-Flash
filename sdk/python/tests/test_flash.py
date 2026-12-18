"""The Codex-shaped API (Flash, Thread, TurnHandle) against the real flash binary and a local mock model. The cases
follow the Codex SDK's own tests and examples, so code written for Codex behaves the same. Build flash first."""

import asyncio
import json
import os
import pathlib
import stat
import sys
import tempfile
import time
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
sys.path.insert(0, str(HERE))

from flash_agent_sdk import (  # noqa: E402
    AgentMessageThreadItem,
    ApprovalMode,
    AsyncFlash,
    CommandExecutionThreadItem,
    Flash,
    FlashConfig,
    FlashError,
    LocalImageInput,
    Sandbox,
    TextInput,
    TurnStatus,
)
from flash_agent_sdk.types import FileChangeThreadItem  # noqa: E402
from mock_model import Mock, answer, status, tool_call  # noqa: E402

BIN = os.environ.get("FLASH_BIN") or str(HERE.parents[2] / "target" / "debug" / "flash")


def user_text(request):
    return "\n".join(m["content"] if isinstance(m["content"], str) else json.dumps(m["content"])
                     for m in request["messages"] if m["role"] == "user")


class FlashTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.tmp.name)
        self.work, self.home = self.root / "work", self.root / "home"
        self.work.mkdir()
        self.mock = None
        # a stand-in binary that notes its arguments, then runs the real flash
        self.spy = self.root / "flash-spy"
        self.spy.write_text(f'#!/bin/sh\nprintf \'%s\\n\' "--run--" "$@" >> "{self.root / "args.log"}"\nexec "{BIN}" "$@"\n')
        self.spy.chmod(self.spy.stat().st_mode | stat.S_IEXEC)

    def tearDown(self):
        if self.mock:
            self.mock.close()
        self.tmp.cleanup()

    def flash(self, replies, **config):
        self.mock = Mock(replies)
        f = Flash(FlashConfig(flash_bin=str(self.spy), provider="openai-chat", api_base=self.mock.base,
                              flash_home=str(self.home), **config))
        f.login_api_key("secret-key")
        return f

    def runs(self):
        text = (self.root / "args.log").read_text()
        return [r.rstrip("\n").split("\n") for r in text.split("--run--\n")[1:]]

    def test_returns_thread_events(self):
        f = self.flash([answer("Hi!")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        self.assertIsInstance(thread.id, str)
        result = thread.run("Hello, world!")
        self.assertEqual(result.items, [AgentMessageThreadItem(result.items[0].id, "Hi!")])
        self.assertEqual(result.final_response, "Hi!")
        self.assertEqual(result.status, TurnStatus.completed)
        self.assertIsNone(result.error)
        self.assertEqual((result.usage.last.input_tokens, result.usage.last.output_tokens), (120, 5))
        self.assertEqual(result.flash["status"], "done")

    def test_stream_yields_codex_notifications_in_order(self):
        f = self.flash([tool_call("echo hi; echo made > made.txt"), answer("all done")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        seen = list(thread.turn("make a file").stream())
        names = [n.method + (":" + n.payload.item.type if n.method.startswith("item/") and hasattr(n.payload, "item") else "")
                 for n in seen]
        self.assertEqual(names, [
            "turn/started", "item/started:commandExecution", "item/completed:commandExecution", "item/started:agentMessage",
            "item/agentMessage/delta", "item/completed:agentMessage", "item/completed:fileChange", "thread/tokenUsage/updated",
            "turn/completed"])
        command = seen[2].payload.item
        self.assertIsInstance(command, CommandExecutionThreadItem)
        self.assertEqual((command.command, command.aggregated_output, command.exit_code, command.status.value),
                         ("echo hi; echo made > made.txt", "hi", 0, "completed"))
        self.assertEqual(seen[4].payload.delta, "all done")
        change = seen[6].payload.item
        self.assertIsInstance(change, FileChangeThreadItem)
        self.assertEqual([(c.path, c.kind.root.type) for c in change.changes], [("made.txt", "add")])
        self.assertEqual(seen[-1].payload.turn.status, TurnStatus.completed)
        self.assertEqual((self.work / "made.txt").read_text().strip(), "made", "ran in cwd")

    def test_run_twice_continues_the_thread_and_usage_is_per_turn(self):
        f = self.flash([answer("First response"), answer("Second response")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        thread.run("first input")
        second = thread.run("second input")
        self.assertEqual(second.final_response, "Second response")
        self.assertRegex(json.dumps(self.mock.requests[1]["messages"]), r"first input[\s\S]*First response[\s\S]*second input")
        self.assertEqual((second.usage.last.input_tokens, second.usage.total.input_tokens), (120, 240))
        first_run, second_run = self.runs()
        self.assertIn("--session-dir", first_run)
        self.assertIn("--resume", second_run)

    def test_resume_by_id_and_by_session_folder(self):
        f = self.flash([answer("First response"), answer("Second response"), answer("Third response")])
        original = f.thread_start(model="mock", cwd=str(self.work))
        first = original.run("first input")
        resumed = f.thread_resume(original.id, model="mock", cwd=str(self.work))
        second = resumed.run("second input")
        self.assertEqual(second.final_response, "Second response")
        self.assertRegex(json.dumps(self.mock.requests[1]["messages"]), r"first input[\s\S]*First response")
        self.assertEqual((second.usage.last.input_tokens, second.usage.total.input_tokens), (120, 240),
                         "this turn alone, though the session had more")
        third = f.thread_resume(first.flash["session"], model="mock").run("third input")
        self.assertEqual(third.final_response, "Third response")

    def test_options_and_config_reach_flash_and_turn_options_stay(self):
        f = self.flash([answer("a"), answer("b"), answer("c"), answer("d")], config_overrides=('chore_model="cheap"',))
        t = f.thread_start(model="mock", cwd=str(self.work), sandbox=Sandbox.workspace_write, approval_mode=ApprovalMode.deny_all,
                           effort="minimal", max_turns=5, max_cost=1.5, personality="pragmatic",
                           config={"model_reasoning_effort": "high", "backup_model": "spare"})
        t.run("go")
        t.run("again", model="other", sandbox=Sandbox.read_only)
        f.thread_start(model="mock", cwd=str(self.work), sandbox=Sandbox.read_only, network=True,
                       approval_mode=ApprovalMode.auto_review).run("go")
        f.thread_start(model="mock", cwd=str(self.work), sandbox=Sandbox.full_access).run("go")
        one, two, three, four = self.runs()

        def pair(args, flag, value):
            return any(a == flag and args[i + 1] == value for i, a in enumerate(args[:-1]))

        for flag, value in [("--sandbox", "workspace-write"), ("--permissions", "yolo"), ("--max-turns", "5"),
                            ("--max-cost", "1.5"), ("--model", "mock"), ("--provider", "openai-chat"),
                            ("--api-base", self.mock.base), ("--set", 'backup_model="spare"'), ("--set", 'chore_model="cheap"')]:
            self.assertTrue(pair(one, flag, value), f"{flag} {value}")
        self.assertIn("--no-network", one, "a sandbox is offline unless network=True")
        self.assertTrue(pair(one, "--effort", "low") and one.index("high") < len(one) - one[::-1].index("low"))
        self.assertTrue(pair(two, "--model", "other") and pair(two, "--sandbox", "read-only") and pair(two, "--permissions", "yolo"),
                        "a turn's options stay for the thread")
        self.assertTrue(pair(three, "--permissions", "auto") and "--no-network" not in three)
        self.assertTrue(pair(four, "--sandbox", "off") and "--permissions" not in four and "--no-network" not in four)

    def test_api_key_reaches_the_model_and_env_adds_to_the_environment(self):
        os.environ["FLASH_SDK_INHERITED"] = "inherited"
        try:
            f = self.flash([tool_call('echo "[$PROBE][$FLASH_SDK_INHERITED]"'), answer("ok")], env={"PROBE": "given"})
            result = f.thread_start(model="mock", cwd=str(self.work)).run("show")
        finally:
            del os.environ["FLASH_SDK_INHERITED"]
        self.assertEqual({k.lower(): v for k, v in self.mock.headers[0].items()}.get("authorization"), "Bearer secret-key")
        command = next(i for i in result.items if isinstance(i, CommandExecutionThreadItem))
        self.assertEqual(command.aggregated_output, "[given][inherited]")

    def test_output_schema_answer_is_json_and_asked_again_when_not(self):
        schema = {"type": "object", "properties": {"answer": {"type": "string"}}, "required": ["answer"]}
        f = self.flash([answer("Sure, here it is."), answer('```json\n{"answer": "42"}\n```'), answer("words"), answer("[1]")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        result = thread.run("structured", output_schema=schema)
        self.assertEqual(json.loads(result.final_response), {"answer": "42"})
        self.assertIn('"required":["answer"]', user_text(self.mock.requests[0]))
        self.assertIn("not a JSON value of that shape", user_text(self.mock.requests[1]))
        with self.assertRaisesRegex(RuntimeError, "not JSON of the requested shape"):
            thread.run("again", output_schema=schema)

    def test_text_inputs_combine_and_images_are_refused(self):
        f = self.flash([answer("ok")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        thread.run([TextInput("Describe file changes"), TextInput("Focus on impacted tests")])
        self.assertIn("Describe file changes\n\nFocus on impacted tests", user_text(self.mock.requests[0]))
        with self.assertRaises(FlashError):
            thread.run([TextInput("look"), LocalImageInput("ui.png")])
        self.assertEqual(len(self.mock.requests), 1)

    def test_failures_raise_with_the_reason_and_stream_reports_failed(self):
        bad = status(401, '{"error": {"message": "bad key", "type": "authentication_error"}}')
        f = self.flash([bad, bad])
        with self.assertRaisesRegex(RuntimeError, "bad key"):
            f.thread_start(model="mock", cwd=str(self.work)).run("fail")
        last = list(f.thread_start(model="mock", cwd=str(self.work)).turn("fail").stream())[-1]
        self.assertEqual((last.method, last.payload.turn.status), ("turn/completed", TurnStatus.failed))
        self.assertIn("bad key", last.payload.turn.error.message)

    def test_interrupt_keeps_the_session_and_the_thread_goes_on(self):
        f = self.flash([tool_call("sleep 60"), answer("back again")])
        thread = f.thread_start(model="mock", cwd=str(self.work))
        started = time.time()
        handle = thread.turn("wait")
        seen = []
        for n in handle.stream():
            seen.append(n)
            if n.method == "item/started":
                handle.interrupt()
        self.assertEqual((seen[-1].method, seen[-1].payload.turn.status), ("turn/completed", TurnStatus.interrupted))
        self.assertLess(time.time() - started, 15, "the sleeping command was stopped")
        meta = json.loads((self.home / "sessions" / thread.id / ".state" / "meta.json").read_text())
        self.assertEqual(meta["status"], "idle", "kept, ready to continue")
        self.assertEqual(thread.run("are you there?").final_response, "back again")

    def test_interrupt_right_after_starting_a_turn(self):
        # as in Codex's turn-controls example: whether flash has started yet or not, the turn ends interrupted, quickly
        f = self.flash([tool_call("sleep 60")] * 6)
        thread = f.thread_start(model="mock", cwd=str(self.work))
        for delay in (0, 0.05, 0.3):
            started = time.time()
            handle = thread.turn("wait")
            time.sleep(delay)
            handle.interrupt()
            self.assertEqual(handle.run().status, TurnStatus.interrupted)
            self.assertLess(time.time() - started, 15, f"stopped quickly (interrupt after {delay}s)")

    def test_async_has_the_same_shape(self):
        f = self.flash([answer("one"), answer("two")])

        async def main():
            async with AsyncFlash(f.config) as client:
                await client.login_api_key("secret-key")
                thread = await client.thread_start(model="mock", cwd=str(self.work))
                first = await thread.run("hello")
                handle = await thread.turn("again")
                methods = [n.method async for n in handle.stream()]
                return thread.id, first, methods

        thread_id, first, methods = asyncio.run(main())
        self.assertEqual(first.final_response, "one")
        self.assertEqual((methods[0], methods[-1]), ("turn/started", "turn/completed"))
        self.assertTrue(thread_id)

    def test_codex_getting_started_runs_with_only_the_import_changed(self):
        self.mock = Mock([answer("Hello there."), answer("Two bullets."), answer("For Python devs."), answer("Continued.")])
        (self.root / "config.json").write_text(json.dumps({"provider": "openai-chat", "api_base": self.mock.base,
                                                           "api_key_env": "MOCK_KEY", "model": "mock"}))
        saved = (os.getcwd(), dict(os.environ))
        os.environ.update({"FLASH_HOME": str(self.root), "FLASH_BIN": BIN, "MOCK_KEY": "k"})
        os.chdir(self.work)
        printed = []
        print = lambda *a: printed.append(a)  # noqa: E731,A001
        try:
            # ---- from the Codex SDK's getting-started guide; only the import differs (was: from openai_codex import Codex, Sandbox)
            from flash_agent_sdk import Flash as Codex, Sandbox

            with Codex() as codex:
                thread = codex.thread_start(sandbox=Sandbox.workspace_write)
                result = thread.run("Say hello in one sentence.")

                print("Thread:", thread.id)
                print("Text:", result.final_response)
                print("Items:", len(result.items))

            with Codex() as codex:
                thread = codex.thread_start()
                thread.run("Summarize Rust ownership in two bullets.")
                result = thread.run("Now explain it to a Python developer.")
                print(result.final_response)

            thread_id = thread.id
            with Codex() as codex:
                thread = codex.thread_resume(thread_id)
                print(thread.run("Continue where we left off.").final_response)
            # ---- end of the guide's code
        finally:
            os.chdir(saved[0])
            os.environ.clear()
            os.environ.update(saved[1])
        self.assertEqual([p[-1] for p in printed[1:]], ["Hello there.", 1, "For Python devs.", "Continued."])
        self.assertRegex(json.dumps(self.mock.requests[3]["messages"]), r"Rust ownership[\s\S]*Python developer[\s\S]*Continue")


if __name__ == "__main__":
    unittest.main()
