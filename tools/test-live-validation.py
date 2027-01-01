#!/usr/bin/env -S uv run --script
"""Offline safety/workflow tests: uv run --offline --no-project python tools/test-live-validation.py."""

import contextlib
import copy
import importlib.util
import io
import json
import time
import os
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("live_validation", Path(__file__).with_name("run-live-validation.py"))
live = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = live
spec.loader.exec_module(live)


def snapshot():
    return {
        "formatVersion": 1, "capturedAt": "before", "tool": {"name": "fake"},
        "device": {"serial": 12345, "hwId": 10, "dspVersion": 100, "presetCount": 2},
        "transport": {"kind": "fake", "target": "offline"},
        "master": {"activePreset": 0, "source": "Usb", "volume": -18.0, "mute": False},
        "presets": [{"slot": slot, "token": f"token-{slot}", "complete": True,
                     "completeness": {"strict": True}, "shadow": {"scalar": {"1": slot}}, "firBlocks": []}
                    for slot in range(2)],
        "completeness": {"strict": True},
    }


class FakeDevice:
    """In-memory HTTP layer; never starts a server or opens a socket."""

    def __init__(self):
        self.state = snapshot()
        self.calls = []
        self.identity_serial = 12345
        self.reject_restore = False
        self.ignore_test_volume = False
        self.snapshot_status = 200
        self.playing = False
        self.hold_snapshot = False
        self.broken_guard = False
        self.board = False
        self.queued_board = False
        self.playback_stopped = False
        self.busy = threading.Event()
        self.release = threading.Event()
        self.mutations = 0
        self.settings = {"maxVolumeDb": None}
        self.fail_settings_post = False
        self.password_protected = False
        self.playback_last = None
        self.playback_terminal_state = "completed"
        self.playback_errors = {}
        self.playback_polls = 1
        self.playback_polls_remaining = 0
        self.rattle_last = None
        self.broken_rattle_ceiling = False
        self.firmware = {"version": "0.1.0", "build": "fake", "runningSlot": "ota_0", "slotState": "valid"}
        self.config_post_status = 200
        self.snapshot_client_delay = 0.0
        self.garbled_origin = False
        self.answer_mid_way = False
        self.answered = threading.Event()

    def response(self, status, data):
        return live.HttpResponse(status, {"Content-Type": "application/json"}, json.dumps(data).encode())

    def request(self, method, url, *, body=None, headers=None, timings=None, **kwargs):
        response = self.answer(method, url, body, timings)
        origin = (headers or {}).get("Origin")
        if origin:
            refused = self.garbled_origin and response.status == 409
            response.headers["Access-Control-Allow-Origin"] = "x\x11+<" if refused else origin
        return response

    def answer(self, method, url, body, timings):
        path = live.urllib.parse.urlparse(url).path
        payload = json.loads(body) if body else None
        self.calls.append((method, path, payload))
        if self.password_protected:
            return self.response(401, {"error": "password required"})
        response = self.handle_request(method, path, payload)
        if timings is not None:
            timings["headersAt"] = time.monotonic()
            if path.endswith("/snapshot"):
                self.answered.set()
        if path.endswith("/snapshot"):
            # A slow snapshot client: body read/decoding after the headers.
            time.sleep(self.snapshot_client_delay)
        return response

    def clamp_volume(self, value):
        ceiling = self.settings["maxVolumeDb"]
        return value if ceiling is None else min(value, ceiling)

    def handle_request(self, method, path, payload):
        if path == "/devices":
            return self.response(200, [{"url": "/devices/0", "version": {"serial": self.identity_serial, "hw_id": 10, "dsp_version": 100}}])
        if path.endswith("/snapshot"):
            if self.busy.is_set() and not self.broken_guard:
                return self.response(409, {"error": "device busy"})
            if self.hold_snapshot and not self.busy.is_set():
                self.busy.set()
                if not self.release.wait(4):
                    raise AssertionError("test did not release fake snapshot operation")
                self.busy.clear()
            if method == "POST":
                if payload["device"]["hwId"] != 10:
                    return self.response(400, {"error": "snapshot hw_id does not match"})
                if not payload["completeness"]["strict"]:
                    return self.response(409, {"error": "snapshot is incomplete"})
                if self.reject_restore:
                    return self.response(500, {"error": "fake restore failed"})
                self.state = copy.deepcopy(payload)
                self.state["master"]["volume"] = self.clamp_volume(self.state["master"]["volume"])
            return self.response(self.snapshot_status, self.state)
        if self.busy.is_set() and not (self.board and path == "/firmware"):
            if self.queued_board:
                # Answers only once the snapshot response has gone out.
                self.release.set()
                time.sleep(0.6)
                return self.response(409, {"error": "device busy"})
            if method == "POST":
                if self.answer_mid_way:
                    self.release.set()
                    if not self.answered.wait(4):
                        raise AssertionError("the fake export never answered")
                    return self.response(409, {"error": "device busy"})
                self.mutations += 1
                if not self.board and (self.mutations == 2 or self.broken_guard):
                    self.release.set()
                return self.response(200 if self.broken_guard else 409, {"error": "device busy"})
            if self.board:
                # The status probe is the harness's last concurrent request.
                self.release.set()
            return self.response(409, {"error": "device busy"})
        if path == "/settings":
            if method == "POST":
                self.settings = dict(payload)
                self.state["master"]["volume"] = self.clamp_volume(self.state["master"]["volume"])
                if self.fail_settings_post:
                    self.fail_settings_post = False
                    self.settings = {"maxVolumeDb": None}
                    return self.response(500, {"error": "fake settings persistence failed"})
            return self.response(200, self.settings)
        if path == "/firmware":
            return self.response(200, self.firmware)
        if path.endswith("/rattle/stop"):
            self.playing = False
            return self.response(200, {"stopped": True})
        if path.endswith("/rattle"):
            if method == "GET":
                return self.response(200, {"playing": self.playing, "last": self.rattle_last})
            ceiling = self.settings["maxVolumeDb"]
            if not self.broken_rattle_ceiling and ceiling is not None and any(v > ceiling for v in payload["volumesDb"]):
                return self.response(400, {"error": f"volumesDb exceeds maximum master volume of {ceiling} dB"})
            self.playing = True
            self.rattle_last = {"state": "playing"}
            return self.response(200, self.rattle_last)
        if path.endswith("/play/stop"):
            if not self.playback_polls_remaining:
                return self.response(409, {"error": "no /play signal is running"})
            self.playback_polls_remaining = 0
            self.playback_stopped = True
            return self.response(200, {"playing": True})
        if path.endswith("/play"):
            if method == "GET":
                playing = self.playing or self.playback_polls_remaining > 0
                if self.playback_polls_remaining:
                    self.playback_polls_remaining -= 1
                elif self.playback_last is not None:
                    state = "stopped" if self.playback_stopped else self.playback_terminal_state
                    self.playback_last.update({"state": state, **self.playback_errors})
                return self.response(200, {"playing": playing, "last": self.playback_last})
            if payload and "tailToneBurst" in payload:
                return self.response(400, {"error": "legacy field"})
            if self.state["master"]["volume"] != -35:
                raise AssertionError("fake audio attempted without verified -35 dB")
            result = {"startedAtUs": 10, "sweepOffsetSamples": 20, "toneBurstOffsetSamples": 0,
                      "totalSamples": 100, "sampleRate": 100}
            self.playback_last = {**result, "state": "playing"}
            self.playback_stopped = False
            self.playback_polls_remaining = self.playback_polls
            return self.response(200, result)
        if path == "/sync":
            return self.response(200, {"serverTimeUs": 1 if payload["clientTimeUs"] == 1 else 20})
        if path == "/devices/0/config":
            return self.response(self.config_post_status if method == "POST" else 200,
                                 {"inputs": [], "outputs": [{"index": 0, "gain": 0.0}]})
        if path == "/devices/0":
            if method == "POST" and not (self.ignore_test_volume and payload.get("volume") == -35):
                self.state["master"].update(payload)
                self.state["master"]["volume"] = self.clamp_volume(self.state["master"]["volume"])
            master = dict(self.state["master"])
            master["preset"] = master.pop("activePreset")
            return self.response(200, {"master": master})
        if path.endswith("reset") or path.endswith("reset-all"):
            self.state["presets"][0]["shadow"] = {"reset": True}
            return self.response(200, {"status": "reset"})
        if path.endswith("/reboot"):
            return self.response(200, {"status": "rebooted"})
        if path == "/api/2/devices":
            return self.response(200, {"master": {"slots": [{"id": "1", "last": "Empty"}]}})
        if path == "/api/1/devices/master/commands" and method == "PUT":
            # The ezBEQ upload shape the board accepts.
            valid = (payload.get("commandType") == "bq" and isinstance(payload.get("commands"), str)
                     and payload.get("slot") in ("1", "2", "3", "4") and isinstance(payload.get("overwrite"), bool)
                     and isinstance(payload.get("inputs"), list) and isinstance(payload.get("outputs"), list)
                     and bool(payload["inputs"] or payload["outputs"]))
            return self.response(200, {"master": {}}) if valid else self.response(400, {"message": "invalid upload"})
        if path == "/api/3/devices/master" and method == "PATCH":
            self.state["master"]["volume"] = self.clamp_volume(payload["masterVolume"])
            return self.response(200, {})
        raise AssertionError(f"unexpected fake request: {method} {path}")


class LiveValidationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.device = FakeDevice()
        self.real_http_request = live.http_request
        self.stack = contextlib.ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(patch.dict(os.environ, {"CI": "false"}))
        self.stack.enter_context(patch.object(live.urllib.request, "urlopen", side_effect=AssertionError("real HTTP forbidden")))
        self.stack.enter_context(patch.object(live.socket, "socket", side_effect=AssertionError("real sockets forbidden")))
        self.stack.enter_context(patch.object(live, "run_command", side_effect=AssertionError("CLI/USB forbidden")))
        self.stack.enter_context(patch.object(live, "http_request", side_effect=self.device.request))
        self.stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
        self.stack.enter_context(contextlib.redirect_stderr(io.StringIO()))

    def harness(self, *extra, kind="desktop"):
        args = live.parse_args([f"--{kind}-url", "http://fake.invalid", "--skip-static", "--skip-cli",
                                "--artifact-root", str(self.root / "runs"), *extra])
        harness = live.Harness(args)
        harness.run_dir = self.root
        return harness, live.build_targets(args)[0]

    def only_steps(self, harness, *names):
        run_step = harness.run_step
        return patch.object(harness, "run_step", side_effect=lambda section, name, fn, **kwargs:
                            run_step(section, name, fn, **kwargs) if name in names else True)

    def test_full_profile_and_plan_do_not_touch_any_target_or_artifacts(self):
        harness, _ = self.harness("--destructive-profile", "full", "--plan")
        self.assertTrue(harness.args.allow_audio and harness.args.allow_destructive and harness.args.restore_on_exit)
        with patch.object(sys, "argv", ["harness", "--desktop-url", "http://fake.invalid", "--destructive-profile", "full", "--plan"]), \
                patch.object(live, "prepare_run_artifact_dir", side_effect=AssertionError("plan wrote artifacts")), \
                patch.object(live, "run_static_checks", side_effect=AssertionError("plan built code")), \
                patch.object(live, "http_request", side_effect=AssertionError("plan used HTTP")):
            self.assertEqual(live.main(), 0)
        plan = "\n".join(live.plan_lines(harness.args))
        for phase in ("409", "reboot", "reset-all", "-35 dB", "combined", "direct-USB", "hard stop"):
            self.assertIn(phase, plan)

    def test_help_exits_without_io(self):
        with self.assertRaises(SystemExit) as exc:
            live.parse_args(["--help"])
        self.assertEqual(exc.exception.code, 0)
        self.assertEqual(self.device.calls, [])

    def test_dry_run_without_target_lists_both_lanes(self):
        args = live.parse_args(["--destructive-profile", "full", "--dry-run", "--manual-answers", "/nonexistent/answers.json"])
        plan = "\n".join(live.plan_lines(args))
        self.assertIn("desktop:", plan)
        self.assertIn("esp32:", plan)
        self.assertEqual(self.device.calls, [])

    def test_unbounded_or_nonpositive_timeouts_are_rejected(self):
        for value in ("nan", "inf", "0", "-1"):
            with self.subTest(value=value), self.assertRaises(SystemExit):
                live.parse_args(["--desktop-url", "http://fake.invalid", f"--reconnect-timeout={value}"])

    def test_baseline_failure_is_a_hard_stop_even_with_continue(self):
        for invalid in ("http-error", "partial", "missing-preset"):
            with self.subTest(invalid=invalid):
                self.device = FakeDevice()
                if invalid == "http-error":
                    self.device.snapshot_status = 500
                elif invalid == "partial":
                    self.device.state["completeness"]["strict"] = False
                else:
                    self.device.state["presets"].pop()
                harness, target = self.harness("--allow-destructive", "--continue-on-fail")
                with patch.object(live, "http_request", side_effect=self.device.request), \
                        patch.object(live, "run_common_http_suite") as mutations:
                    with self.assertRaises(live.SafetyStop):
                        live.run_target_suite(harness, target, self.root)
                mutations.assert_not_called()
                self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_restore_failure_stops_before_mutation_and_records_failure(self):
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        self.device.reject_restore = True
        with patch.object(live, "run_common_http_suite") as mutations:
            with self.assertRaises(live.SafetyStop):
                live.run_target_suite(harness, target, self.root)
        mutations.assert_not_called()
        self.assertFalse(json.loads((self.root / "desktop/restore-result.json").read_text())["restored"])

    def test_identity_mismatch_prevents_restore_post(self):
        artifacts = live.create_snapshot_artifacts(self.root, self.harness()[1])
        live.json_dump(artifacts.snapshot_before, snapshot())
        self.device.identity_serial = 999
        with self.assertRaises(live.SafetyStop):
            live.restore_snapshot(self.harness()[1], artifacts.snapshot_before, artifacts.restore_result)
        self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_post_restore_mismatch_marks_restore_artifact_failed(self):
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        live.restore_snapshot(target, artifacts.snapshot_before, artifacts.restore_result)
        self.device.state["presets"][0]["token"] = "wrong-token"
        with self.assertRaisesRegex(live.StepFailed, "did not match baseline"):
            live.verify_snapshot_restore(target, artifacts)
        result = json.loads(artifacts.restore_result.read_text())
        self.assertFalse(result["restored"])
        self.assertFalse(result["equalWithoutMetadata"])

    def test_active_playback_and_existing_snapshot_copy_stop_before_writes(self):
        path = self.root / "saved.json"
        path.write_text("existing backup")
        harness, target = self.harness("--snapshot-path", str(path), "--continue-on-fail")
        with self.assertRaises(live.SafetyStop):
            live.start_destructive_snapshot_guard(harness, target, self.root)
        self.assertEqual(path.read_text(), "existing backup")
        self.device.playing = True
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        with self.assertRaises(live.SafetyStop):
            live.start_destructive_snapshot_guard(harness, target, self.root)
        self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_manual_answers_are_structured_and_fail_marks_run_failed(self):
        answers = self.root / "answers.json"
        live.json_dump(answers, {"desktop.audio-sweep": {"status": "pass", "note": "clean"},
                                "desktop.device-console": {"status": "fail", "note": "disconnect prompt"}})
        harness, target = self.harness("--non-interactive", "--manual-answers", str(answers), "--continue-on-fail")
        self.assertEqual(harness.checkpoint(target, "audio-sweep", "Sweep approved?"), "pass")
        self.assertEqual(harness.checkpoint(target, "device-console", "Console approved?"), "fail")
        self.assertEqual(harness.checkpoint(target, "reconnect", "Recovery approved?"), "skip")
        records = json.loads((self.root / "manual-checkpoints.json").read_text())
        self.assertEqual(records[0]["source"], "file")
        self.assertEqual(records[0]["note"], "clean")
        self.assertEqual(harness.failures, 1)
        self.assertEqual(harness.summary_payload()["manualCheckpoints"], records)

    def test_interactive_checkpoint_and_ci_skip(self):
        harness, target = self.harness()
        with patch.object(sys.stdin, "isatty", return_value=True), patch("builtins.input", side_effect=["pass", "heard clean audio"]):
            self.assertEqual(harness.checkpoint(target, "audio-sweep", "Approved?"), "pass")
        ci, target = self.harness("--ci", "--manual-answers", str(self.root / "nonexistent.json"))
        with patch("builtins.input", side_effect=AssertionError("CI prompted")):
            self.assertEqual(ci.checkpoint(target, "device-console", "Approved?"), "skip")
        self.assertEqual(ci.manual_checkpoints[0]["source"], "ci")

    def test_invalid_manual_answer_is_recorded_as_failed(self):
        harness, target = self.harness("--continue-on-fail")
        harness.manual_answers = {"desktop.audio-sweep": {"status": [], "note": "bad schema"}}
        self.assertEqual(harness.checkpoint(target, "audio-sweep", "Approved?"), "fail")
        self.assertEqual(harness.failures, 1)

    def test_audio_confirmation_required_and_volume_restored_after_failure(self):
        harness, target = self.harness("--allow-audio", "--non-interactive")
        with self.assertRaises(live.SafetyStop):
            live.run_playback_suite(harness, target)
        self.assertEqual(self.device.calls, [])
        harness.args.yes_i_know = True
        with self.assertRaisesRegex(RuntimeError, "fake audio failed"):
            with live.safe_test_volume(harness, target):
                self.assertEqual(self.device.state["master"]["volume"], -35)
                raise RuntimeError("fake audio failed")
        self.assertEqual(self.device.state["master"]["volume"], -18)

    def test_interactive_confirmation_requires_exact_yes(self):
        harness, target = self.harness()
        with patch.object(sys.stdin, "isatty", return_value=True), patch("builtins.input", return_value="yes"):
            with self.assertRaises(live.SafetyStop):
                harness.confirm(target, "reboot")
        with patch.object(sys.stdin, "isatty", return_value=True), patch("builtins.input", return_value="YES"):
            harness.confirm(target, "reboot")
        self.assertEqual(self.device.calls, [])

    def test_failed_test_volume_verification_prevents_audio(self):
        harness, target = self.harness("--allow-audio", "--yes-i-know")
        self.device.ignore_test_volume = True
        with self.assertRaises(live.StepFailed):
            live.run_playback_suite(harness, target)
        self.assertFalse(any(m == "POST" and p.endswith("/play") for m, p, _ in self.device.calls))
        self.assertEqual(self.device.state["master"]["volume"], -18)

    def test_ceiling_below_test_level_stops_before_volume_writes_or_audio(self):
        for kind in ("desktop", "esp32"):
            with self.subTest(kind=kind):
                self.device.calls.clear()
                self.device.settings = {"maxVolumeDb": -40.0}
                self.device.state["master"]["volume"] = -45.0
                harness, target = self.harness("--allow-audio", "--yes-i-know", kind=kind)
                with self.assertRaisesRegex(live.SafetyStop, r"ceiling is -40.0 dB.*raise or clear"):
                    live.run_playback_suite(harness, target)
                self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))
                self.assertEqual(self.device.state["master"]["volume"], -45)

    def test_audio_three_passes_and_previous_volume_restore(self):
        harness, target = self.harness("--manual-audio", "--yes-i-know", "--non-interactive")
        self.device.settings = {"maxVolumeDb": -35.0}
        self.device.state["master"]["volume"] = -40.0
        with patch.object(live.time, "sleep"):
            live.run_playback_suite(harness, target)
        self.assertEqual([r["checkpoint"] for r in harness.manual_checkpoints], ["audio-sweep", "audio-marker", "audio-combined"])
        self.assertEqual(self.device.state["master"]["volume"], -40)
        self.assertEqual(harness.failures, 0)
        # The last run is the /play/stop check.
        self.assertEqual(self.device.playback_last["state"], "stopped")
        self.assertGreaterEqual(sum(m == "GET" and p.endswith("/play") for m, p, _ in self.device.calls), 6)
        self.assertEqual(sum(m == "GET" and p == "/settings" for m, p, _ in self.device.calls), 1)

    def test_desktop_playback_skips_a_minidsp_reached_over_the_network(self):
        harness, target = self.harness("--allow-audio", "--yes-i-know")
        original = self.device.handle_request

        def bridged(method, path, payload):
            if path == "/devices":
                return self.device.response(200, [{"url": "tcp://bridge.invalid:5333"}])
            return original(method, path, payload)

        self.device.handle_request = bridged
        live.run_playback_suite(harness, target)
        self.assertEqual(harness.failures, 0)
        self.assertEqual([r.status for r in harness.results], ["SKIP"])
        self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_failed_playback_terminal_state_and_restore_errors_fail_audio_steps(self):
        for terminal, errors in (("failed", {"error": "stream failed"}),
                                 ("completed", {"error": "stream failed"}),
                                 ("completed", {"sourceRestoreError": "source failed"}),
                                 ("completed", {"volumeRestoreError": "volume failed"})):
            with self.subTest(terminal=terminal, errors=errors):
                self.device.playback_terminal_state = terminal
                self.device.playback_errors = errors
                harness, target = self.harness("--manual-audio", "--yes-i-know", "--non-interactive", "--continue-on-fail")
                with patch.object(live.time, "sleep"):
                    live.run_playback_suite(harness, target)
                failures = [r for r in harness.results if r.status == "FAIL"]
                self.assertEqual(len(failures), 4)
                self.assertTrue(all(next(iter(errors.values())) in r.detail for r in failures))
                self.assertEqual(harness.manual_checkpoints, [])
                self.assertEqual(self.device.state["master"]["volume"], -18)

    def test_playback_completion_requires_matching_successful_last_run(self):
        _, target = self.harness()
        for last in (None, {"startedAtUs": 10, "state": "playing"}, {"startedAtUs": 9, "state": "completed"}):
            with self.subTest(last=last):
                self.device.playback_last = last
                self.device.playback_terminal_state = "playing" if last and last["state"] == "playing" else "completed"
                with self.assertRaises(live.StepFailed):
                    live.wait_for_playback_completion(target, {"startedAtUs": 10}, timeout=1)

    def test_audio_identity_swap_and_stuck_playback_prevent_volume_restore(self):
        harness, target = self.harness("--allow-audio", "--yes-i-know")
        with self.assertRaisesRegex(live.SafetyStop, "identity mismatch"):
            with live.safe_test_volume(harness, target):
                self.device.identity_serial = 999
        self.assertEqual(self.device.state["master"]["volume"], -35)
        self.device.identity_serial = 12345
        self.device.calls.clear()
        with patch.object(live.time, "monotonic", side_effect=[0, 2]):
            with self.assertRaises(live.SafetyStop):
                live.wait_for_idle_playback(target, 1)
        self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_volume_steps_respect_ceiling_and_reuse_settings_in_http_and_ezbeq(self):
        for kind in ("desktop", "esp32"):
            for ceiling, expected in ((None, -17.5), (-18.0, -18.5), (-17.5, -18.5), (-17.0, -17.5)):
                with self.subTest(kind=kind, ceiling=ceiling):
                    self.device.calls.clear()
                    self.device.settings = {"maxVolumeDb": ceiling}
                    harness, target = self.harness(kind=kind)
                    with self.only_steps(harness, "POST /devices/{id} volume change + restore",
                                         "PATCH /api/3/devices/master masterVolume"), \
                            patch.object(live, "find_catalogue_entry", return_value={"id": "fake"}):
                        live.run_common_http_suite(harness, target)
                        if kind == "esp32":
                            live.run_ezbeq_suite(harness, target)
                    volume_posts = [payload["volume"] for m, p, payload in self.device.calls if m == "POST" and p == "/devices/0"]
                    self.assertEqual(volume_posts, [expected, -18.0])
                    if kind == "esp32":
                        self.assertEqual([payload["masterVolume"] for m, _, payload in self.device.calls if m == "PATCH"],
                                         [expected, -18.0])
                    self.assertEqual(self.device.state["master"]["volume"], -18)
                    self.assertEqual(sum(m == "GET" and p == "/settings" for m, p, _ in self.device.calls), 1)

    def test_ezbeq_overwrite_uploads_bq_text_to_the_active_slot(self):
        harness, target = self.harness("--allow-destructive", kind="esp32")
        self.device.state["master"]["activePreset"] = 2
        with self.only_steps(harness, "PUT /api/1/devices/master/commands overwrite"), \
                patch.object(live, "find_catalogue_entry", return_value={"id": "fake"}):
            live.run_ezbeq_suite(harness, target)
        uploads = [payload for m, p, payload in self.device.calls if m == "PUT" and p == "/api/1/devices/master/commands"]
        self.assertEqual(len(uploads), 1)
        self.assertEqual((uploads[0]["commandType"], uploads[0]["slot"], uploads[0]["overwrite"], uploads[0]["inputs"]),
                         ("bq", "3", True, [1]))
        self.assertFalse(harness.failures)

    def test_fake_ceiling_clamps_master_ezbeq_and_snapshot_volume_writes(self):
        _, target = self.harness()
        self.device.settings = {"maxVolumeDb": -40.0}
        for method, path, payload in (("POST", "/devices/0", {"volume": -35.0}),
                                       ("PATCH", "/api/3/devices/master", {"masterVolume": -35.0}),
                                       ("POST", "/devices/0/snapshot", snapshot())):
            with self.subTest(path=path):
                live.http_json(method, target.path(path), payload)
                self.assertEqual(self.device.state["master"]["volume"], -40)

    def test_settings_shape_requires_a_number_or_null_ceiling(self):
        for invalid in ({}, {"maxVolumeDb": "-18"}, {"maxVolumeDb": True}, {"maxVolumeDb": float("inf")}, [], None):
            with self.subTest(invalid=invalid):
                self.device.settings = invalid
                _, target = self.harness()
                with self.assertRaises(live.StepFailed):
                    live.read_settings(target)

    def test_settings_round_trip_restores_null_and_numeric_values_and_is_gated(self):
        for kind in ("desktop", "esp32"):
            for ceiling in (None, -18.0):
                with self.subTest(kind=kind, ceiling=ceiling):
                    self.device.calls.clear()
                    original = {"maxVolumeDb": ceiling}
                    self.device.settings = dict(original)
                    harness, target = self.harness("--allow-destructive", kind=kind)
                    live.run_settings_suite(harness, target)
                    self.assertEqual(self.device.settings, original)
                    self.assertEqual([v for m, p, v in self.device.calls if m == "POST" and p == "/settings"],
                                     [original, original])
                    self.assertEqual(harness.failures, 0)
        self.device.calls.clear()
        harness, target = self.harness()
        live.run_settings_suite(harness, target)
        self.assertFalse(any(m == "POST" and p == "/settings" for m, p, _ in self.device.calls))
        self.assertTrue(any(r.status == "SKIP" and "POST /settings" in r.name for r in harness.results))

    def test_settings_are_restored_even_when_post_applies_then_fails(self):
        self.device.settings = {"maxVolumeDb": -18.0}
        self.device.fail_settings_post = True
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        live.run_settings_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertEqual(self.device.settings, {"maxVolumeDb": -18.0})
        self.assertEqual(live.read_settings(target), self.device.settings)
        self.assertEqual(sum(m == "POST" and p == "/settings" for m, p, _ in self.device.calls), 2)

    def test_settings_restore_failure_is_a_hard_stop(self):
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        settings_posts = 0

        def fail_restore(method, url, **kwargs):
            nonlocal settings_posts
            if method == "POST" and url.endswith("/settings"):
                settings_posts += 1
                if settings_posts == 2:
                    return self.device.response(500, {"error": "fake restore failed"})
            return self.device.request(method, url, **kwargs)

        with patch.object(live, "http_request", side_effect=fail_restore):
            with self.assertRaisesRegex(live.SafetyStop, "original settings could not be restored"):
                live.run_settings_suite(harness, target)

    def test_rattle_ceiling_rejection_runs_only_where_a_failure_stays_quiet(self):
        audio = ("--allow-audio", "--yes-i-know")
        cases = [
            (None, audio, False),
            (-40.0, (), False),  # no audio approval
            (-18.0, audio, False),  # a failed rejection would play above -35 dB
            (-35.0, audio, False),
            (-40.0, audio, True),
        ]
        for ceiling, extra, runs in cases:
            with self.subTest(ceiling=ceiling, extra=extra):
                self.device.calls.clear()
                self.device.settings = {"maxVolumeDb": ceiling}
                harness, target = self.harness(*extra)
                live.run_settings_suite(harness, target)
                posts = [(p, v) for m, p, v in self.device.calls if m == "POST" and p.endswith("/rattle")]
                if runs:
                    self.assertEqual(len(posts), 1)
                    self.assertEqual(posts[0][1]["volumesDb"], [ceiling + 0.5])
                else:
                    self.assertEqual(posts, [])
                    self.assertTrue(any(r.status == "SKIP" and "rattle" in r.name for r in harness.results))
                self.assertFalse(self.device.playing)
                self.assertIsNone(self.device.rattle_last)
                self.assertEqual(harness.failures, 0)

    def test_rattle_ceiling_rejection_stops_if_playback_starts(self):
        self.device.settings = {"maxVolumeDb": -40.0}
        self.device.broken_rattle_ceiling = True
        harness, target = self.harness("--continue-on-fail", "--allow-audio", "--yes-i-know")
        with self.assertRaisesRegex(live.SafetyStop, "changed playback state"):
            live.run_settings_suite(harness, target)
        self.assertIn(("POST", "/devices/0/rattle/stop", {}), self.device.calls)
        self.assertFalse(self.device.playing)

    def test_firmware_shape_on_esp32(self):
        harness, target = self.harness(kind="esp32")
        with self.only_steps(harness, "GET /firmware"):
            live.run_esp32_specific_suite(harness, target)
        self.assertEqual(harness.failures, 0)
        self.assertEqual(self.device.calls, [("GET", "/firmware", None)])
        for field in ("version", "build", "runningSlot", "slotState"):
            for invalid in (None, 1, ""):
                with self.subTest(field=field, invalid=invalid):
                    original = self.device.firmware[field]
                    self.device.firmware[field] = invalid
                    harness, target = self.harness("--continue-on-fail", kind="esp32")
                    with self.only_steps(harness, "GET /firmware"):
                        live.run_esp32_specific_suite(harness, target)
                    self.assertEqual(harness.failures, 1)
                    self.device.firmware[field] = original

    def test_firmware_check_runs_only_in_esp32_target_suite(self):
        for kind in ("desktop", "esp32"):
            with self.subTest(kind=kind), contextlib.ExitStack() as stack:
                self.device.calls.clear()
                harness, target = self.harness(kind=kind)
                for suite in ("run_common_http_suite", "run_transport_suite", "run_cli_suite", "run_playback_suite", "run_ezbeq_suite"):
                    stack.enter_context(patch.object(live, suite))
                stack.enter_context(self.only_steps(harness, "GET /firmware"))
                live.run_target_suite(harness, target, None)
                self.assertEqual(self.device.calls, [("GET", "/firmware", None)] if kind == "esp32" else [])

    def test_password_protection_is_a_clear_hard_stop_for_http_and_preflight(self):
        self.device.password_protected = True
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")

        def unauthorized(req, **kwargs):
            response = self.device.request(req.method, req.full_url, body=req.data)
            raise live.urllib.error.HTTPError(req.full_url, response.status, "Unauthorized", response.headers, io.BytesIO(response.body))

        with patch.object(live, "http_request", side_effect=self.real_http_request), \
                patch.object(live.urllib.request, "urlopen", side_effect=unauthorized):
            for call in (lambda: live.http_request("GET", target.path("/firmware")),
                         lambda: live.http_json("POST", target.path("/settings"), {"maxVolumeDb": None}),
                         lambda: live.read_devices(target),
                         lambda: live.wait_for_http(target.path("/devices"), timeout=1),
                         lambda: live.wait_for_upstream_ezbeq_catalogue(target.base_url, timeout=1),
                         lambda: live.start_destructive_snapshot_guard(harness, target, self.root)):
                with self.subTest(call=call), self.assertRaisesRegex(
                        live.SafetyStop, r"password-protected.*doesn't send credentials.*TCP bridge is off.*clear the password"):
                    harness.run_step("auth", "protected target", call)

    def test_optional_ezbeq_slot_count_read_does_not_hide_a_password_stop(self):
        harness, target = self.harness("--continue-on-fail")
        with self.only_steps(harness, "POST /devices/{id}/preset/{preset}"), \
                patch.object(live, "read_ezbeq_devices", side_effect=live.SafetyStop("target is password-protected")):
            with self.assertRaisesRegex(live.SafetyStop, "password-protected"):
                live.run_common_http_suite(harness, target)
        self.assertFalse(any(m == "POST" for m, _, _ in self.device.calls))

    def test_manual_rejection_aborts_without_continue(self):
        harness, target = self.harness()
        harness.manual_answers = {"desktop.audio-sweep": {"status": "fail", "note": "stop"}}
        with self.assertRaises(SystemExit):
            harness.checkpoint(target, "audio-sweep", "Approved?")
        self.assertEqual(json.loads((self.root / "manual-checkpoints.json").read_text())[0]["status"], "fail")

    def test_esp32_uses_http_guard_without_cli_and_ci_skips_physical_prompt(self):
        harness, target = self.harness("--allow-destructive", "--manual-reconnect", "--ci", kind="esp32")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        live.finish_destructive_snapshot_guard(harness, target, artifacts)
        with patch("builtins.input", side_effect=AssertionError("CI prompted")):
            live.run_recovery_suite(harness, target, artifacts)
        self.assertTrue((self.root / "esp32/ezbeq-before.json").exists())
        self.assertTrue((self.root / "esp32/ezbeq-after.json").exists())
        self.assertEqual(harness.manual_checkpoints[0]["status"], "skip")

    def test_suite_failure_restores_baseline(self):
        harness, target = self.harness("--allow-destructive")

        def fail_after_write(*_):
            self.device.state["master"]["volume"] = -50
            self.device.state["presets"][0]["shadow"] = {"changed": True}
            raise SystemExit(1)

        with patch.object(live, "run_common_http_suite", side_effect=fail_after_write):
            with self.assertRaises(SystemExit):
                live.run_target_suite(harness, target, self.root)
        self.assertEqual(self.device.state, snapshot())
        self.assertTrue(json.loads((self.root / "desktop/restore-result.json").read_text())["equalWithoutMetadata"])

    def test_snapshot_busy_assertions_export_and_import_and_missing_guard(self):
        harness, target = self.harness("--allow-destructive")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        for method in ("GET", "POST"):
            self.device.release.clear()
            self.device.mutations = 0
            self.device.hold_snapshot = True
            self.assertIn("409", live.assert_snapshot_busy(harness, target, artifacts, method))
            self.assertEqual(self.device.mutations, 2)
        self.device.release.clear()
        self.device.mutations = 0
        self.device.broken_guard = True
        with self.assertRaisesRegex(live.StepFailed, "expected 409, got 200"):
            live.assert_snapshot_busy(harness, target, artifacts, "POST")

    def test_unobserved_busy_window_is_not_a_pass(self):
        harness, target = self.harness("--allow-destructive")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        with self.assertRaisesRegex(live.StepFailed, "busy window not observed"):
            live.assert_snapshot_busy(harness, target, artifacts, "GET")

    def test_board_concurrency_export_and_import_require_409_while_the_snapshot_runs(self):
        harness, target = self.harness("--allow-destructive", kind="esp32")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        self.device.board = True
        self.device.hold_snapshot = True
        for method in ("GET", "POST"):
            with self.subTest(method=method):
                self.device.release.clear()
                self.assertIn("got 409", live.assert_snapshot_busy(harness, target, artifacts, method))
                evidence = json.loads((artifacts.root / f"snapshot-busy-{method.lower()}.json").read_text())
                self.assertEqual(evidence["concurrencyModel"], "worker-409")
                self.assertFalse(evidence["timedOut"])
                self.assertEqual(evidence["snapshot"], snapshot())
                self.assertEqual(len(evidence["mutations"]), 2)
                for request in [evidence["secondSnapshot"], *evidence["mutations"]]:
                    self.assertEqual(request["status"], 409)
                    self.assertLess(request["completedAt"], evidence["snapshotHeadersAt"])
                self.assertEqual(evidence["firmware"]["status"], 200)
        self.device.release.clear()
        self.device.garbled_origin = True
        with self.assertRaisesRegex(live.StepFailed, "can't read the answer to GET .*/snapshot"):
            live.assert_snapshot_busy(harness, target, artifacts, "POST")

    def test_a_cached_get_snapshot_skips_but_an_unproven_post_still_fails(self):
        harness, target = self.harness("--allow-destructive", kind="esp32")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        self.device.board = True
        for body_delay in (0.0, 0.7):
            with self.subTest(body_delay=body_delay):
                self.device.snapshot_client_delay = body_delay
                harness.run_step("esp32-snapshot", "GET snapshot concurrent mutations",
                                 lambda: live.assert_snapshot_busy(harness, target, artifacts, "GET"), hard_stop=True)
                self.assertEqual(harness.results[-1].status, "SKIP")
                self.assertIn("POST restore checks concurrency", harness.results[-1].detail)
        self.device.snapshot_client_delay = 0.0
        with self.assertRaisesRegex(live.StepFailed, "concurrency coverage is unproven"):
            live.assert_snapshot_busy(harness, target, artifacts, "POST")

    def test_snapshot_comparison_ignores_provenance_but_not_values(self):
        expected = snapshot()
        relabelled = json.loads(json.dumps(expected))
        for preset in relabelled["presets"]:
            preset["provenance"] = ["default-preset-image"]
        live.assert_snapshot_equal(expected, relabelled)
        changed = json.loads(json.dumps(relabelled))
        changed["presets"][0]["token"] = "00000000"
        with self.assertRaisesRegex(live.StepFailed, "presets"):
            live.assert_snapshot_equal(expected, changed)

    def test_volume_above_the_ceiling_is_left_alone(self):
        self.device.settings = {"maxVolumeDb": -30.0}
        self.device.state["master"]["volume"] = -18.0
        harness, target = self.harness("--allow-audio", "--yes-i-know")
        self.assertIsNotNone(live.unrestorable_volume(target, -18.0))
        self.assertIsNone(live.unrestorable_volume(target, -30.0))
        with self.assertRaisesRegex(live.SafetyStop, "refusing audio"):
            with live.safe_test_volume(harness, target):
                self.fail("audio must not start")
        self.assertFalse([c for c in self.device.calls if c[0] == "POST" and c[1] == "/devices/0"])

    def test_board_concurrency_rejects_admitted_or_queued_requests_and_changed_snapshot(self):
        for failure, expected in (("admitted", "expected 409, got 200"), ("queued", "waited for the snapshot"),
                                  ("changed", "did not match baseline"), ("incomplete", "strict snapshot incomplete")):
            with self.subTest(failure=failure):
                self.device.hold_snapshot = False
                self.device.state = snapshot()
                harness, target = self.harness("--allow-destructive", kind="esp32")
                artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
                self.device.release.clear()
                self.device.mutations = 0
                self.device.hold_snapshot = True
                self.device.board = True
                self.device.broken_guard = failure == "admitted"
                self.device.queued_board = failure == "queued"
                if failure == "changed":
                    self.device.state["master"]["volume"] = -19
                elif failure == "incomplete":
                    self.device.state["completeness"]["strict"] = False
                with self.assertRaisesRegex(live.StepFailed, expected):
                    live.assert_snapshot_busy(harness, target, artifacts, "GET")
                self.assertTrue((artifacts.root / "snapshot-busy-get.json").exists())

    def config_device(self, *, saves="as asked", refuses=True, backs_up=True):
        """A config route with working and saved gains, as a preset change sees them.
        `saves` is "as asked", or "never" or "always" for a server that ignores `persist`."""
        device = self.device
        saved = {"gain": 0.0}
        live_gain = {"gain": 0.0}
        original = device.handle_request

        def handle(method, path, payload):
            if path == "/devices/0/config":
                if method == "GET":
                    return device.response(200, {"write_options": ["persist"], "inputs": [],
                                                 "outputs": [{"index": 0, "gain": live_gain["gain"]}]})
                outputs = payload.get("outputs", [])
                if refuses and any(row["index"] == 200 or "peq" in row for row in outputs):
                    field = "outputs.0.peq.200.coeff" if "peq" in outputs[0] else "outputs.200"
                    return device.response(400, {"error": f"{field}: not available on this device"})
                if "gain" in outputs[0]:
                    live_gain["gain"] = outputs[0]["gain"]
                    if {"never": False, "always": True}.get(saves, payload.get("persist", True)):
                        saved["gain"] = outputs[0]["gain"]
                return device.response(200, {})
            if path == "/devices/0/snapshot" and method == "GET" and backs_up:
                state = copy.deepcopy(device.state)
                state["presets"][0]["shadow"]["scalar"]["1"] = saved["gain"]
                return device.response(200, state)
            if path == "/devices/0" and method == "POST" and payload.get("preset") == 200:
                return device.response(400, {"error": "master_status.preset: 200 is not below 4"})
            if path.startswith("/devices/0/preset/"):
                device.state["master"]["activePreset"] = int(path.rsplit("/", 1)[1])
                live_gain["gain"] = saved["gain"]
                return device.response(200, {})
            return original(method, path, payload)

        device.handle_request = handle
        return live_gain, saved

    def test_a_server_that_writes_a_refused_request_fails_and_gets_its_gain_back(self):
        for refuses in (True, False):
            with self.subTest(refuses=refuses):
                self.device = FakeDevice()
                gains, _ = self.config_device(refuses=refuses)
                harness, target = self.harness("--continue-on-fail")
                with patch.object(live, "http_request", side_effect=self.device.request), \
                        self.only_steps(harness, "refused writes name the field and write nothing"):
                    live.run_common_http_suite(harness, target)
                self.assertEqual(harness.failures, 0 if refuses else 1)
                self.assertEqual(gains["gain"], 0.0)

    def test_saved_gain_check_restores_the_preset_and_the_saved_gain(self):
        for saves, backs_up in (("as asked", True), ("never", True), ("always", True), ("as asked", False)):
            with self.subTest(saves=saves, backs_up=backs_up):
                self.device = FakeDevice()
                gains, saved = self.config_device(saves=saves, backs_up=backs_up)
                harness, target = self.harness("--allow-destructive", "--continue-on-fail")
                with patch.object(live, "http_request", side_effect=self.device.request), \
                        self.only_steps(harness, "a gain survives a preset change unless it is temporary"):
                    live.run_common_http_suite(harness, target)
                self.assertEqual(harness.failures, 0 if saves == "as asked" and backs_up else 1)
                self.assertEqual((gains["gain"], saved["gain"]), (0.0, 0.0))
                self.assertEqual(self.device.state["master"]["activePreset"], 0)

    def test_measurement_mode_is_left_when_a_check_fails_and_skipped_when_refused(self):
        for enter, failures in ((200, 1), (409, 0)):
            with self.subTest(enter=enter):
                self.device = FakeDevice()
                original = self.device.handle_request
                restores = []

                def handle(method, path, payload):
                    if path.endswith("/measurement-mode/restore"):
                        restores.append(path)
                        return self.device.response(200, {"status": "measurement_mode_restored"})
                    if path.endswith("/measurement-mode"):
                        if enter == 409:
                            return self.device.response(409, {"error": "it isn't known which filters of this preset are bypassed"})
                        return self.device.response(200, {"status": "measurement_mode_active"})
                    return original(method, path, payload)

                self.device.handle_request = handle
                harness, target = self.harness("--continue-on-fail")
                with patch.object(live, "http_request", side_effect=self.device.request), \
                        self.only_steps(harness, "measurement-mode enter/restore"):
                    live.run_common_http_suite(harness, target)
                self.assertEqual(harness.failures, failures)
                self.assertEqual(len(restores), 1 if enter == 200 else 0)

    def ezbeq_board(self, *, writes=True, clears=True):
        """Four presets with their own output filters; a film load or clear selects its slot."""
        device = self.device
        flat = {"b0": 1.0, "b1": 0.0, "b2": 0.0, "a1": 0.0, "a2": 0.0}
        film = {**flat, "b0": 1.5}
        presets = [[{"index": band, "bypass": False, "coeff": {**flat, "b0": 1.0 + (preset + 1) / 100}}
                    for band in range(2)] for preset in range(4)]
        original = device.handle_request

        def slots(last):
            active = device.state["master"]["activePreset"]
            return device.response(200, {"master": {"slots": [
                {"id": str(n + 1), "active": n == active, "last": last if n == active else "Empty"}
                for n in range(4)]}})

        def handle(method, path, payload):
            if path == "/devices/0/config":
                bands = presets[device.state["master"]["activePreset"]]
                return device.response(200, {"inputs": [], "outputs": [{"index": 0, "gain": 0.0, "peq": bands}]})
            if path.startswith("/api/1/devices/master/config/"):
                device.state["master"]["activePreset"] = int(path.split("/")[-2]) - 1
                return slots("Empty")
            if path.startswith("/api/1/devices/master/filter/"):
                preset = int(path.rsplit("/", 1)[1]) - 1
                device.state["master"]["activePreset"] = preset
                if method == "PUT" and writes:
                    presets[preset] = [{"index": 0, "bypass": False, "coeff": film},
                                       {"index": 1, "bypass": True, "coeff": flat}]
                if method == "DELETE" and writes and clears:
                    presets[preset] = [{"index": band, "bypass": True, "coeff": flat} for band in range(2)]
                return slots("Film" if method == "PUT" else "Empty")
            return original(method, path, payload)

        device.handle_request = handle

    def run_film_step(self, *extra):
        harness, target = self.harness("--continue-on-fail", *extra, kind="esp32")
        name = "PUT/DELETE /api/1/devices/master/filter/{slot}"
        with patch.object(live, "http_request", side_effect=self.device.request), \
                self.only_steps(harness, name), \
                patch.object(live, "find_catalogue_entry", return_value={"id": "fake"}):
            live.run_ezbeq_suite(harness, target)
        return harness, [result for result in harness.results if result.name == name]

    def test_film_load_and_clear_only_runs_with_allow_destructive(self):
        self.ezbeq_board()
        _, results = self.run_film_step()
        self.assertEqual([result.status for result in results], ["SKIP"])
        harness, target = self.harness("--continue-on-fail", kind="esp32")
        target.cli_bin = Path("fake-cli")
        with patch.object(live, "ensure_cli_available"), patch.object(live, "cleanup_spawned_ezbeq"), \
                patch.object(live, "spawn_upstream_ezbeq",
                             return_value=live.SpawnedEzbeq(None, "http://upstream.invalid", self.root)), \
                self.only_steps(harness, "PUT/DELETE filter through real upstream ezBEQ"):
            live.run_upstream_ezbeq_suite(harness, target)
        self.assertEqual([result.status for result in harness.results], ["SKIP"])
        self.assertFalse(any("/filter/" in p for _, p, _ in self.device.calls))

    def test_film_step_fails_when_nothing_is_written_or_the_film_stays_after_clear(self):
        for writes, clears, status in ((True, True, "PASS"), (False, True, "FAIL"), (True, False, "FAIL")):
            with self.subTest(writes=writes, clears=clears):
                self.device = FakeDevice()
                self.ezbeq_board(writes=writes, clears=clears)
                _, results = self.run_film_step("--allow-destructive")
                self.assertEqual([result.status for result in results], [status], results[0].detail)
                self.assertEqual(self.device.state["master"]["activePreset"], 0)

    def changing_device(self, *, breaks="read", sources=True):
        """Master state with every route that changes it. After the first change, either
        the next status read fails once, or every later change is refused."""
        device = self.device
        master = device.state["master"]
        original = device.handle_request
        changes = []
        failed_reads = []

        def handle(method, path, payload):
            if path == "/devices/0" and method == "GET" and breaks == "read" and changes and not failed_reads:
                failed_reads.append(path)
                return device.response(500, {"error": "fake read failed"})
            change = method in ("POST", "PUT", "PATCH") and path != "/sync"
            if change:
                changes.append(path)
                if breaks == "writes" and len(changes) > 1:
                    return device.response(500, {"error": "fake write failed"})
            if path == "/api/2/devices":
                return device.response(200, {"master": {"slots": [{"id": str(n), "last": "Empty"} for n in range(1, 5)]}})
            if path.endswith("/volume/toggle_mute"):
                master["mute"] = not master["mute"]
                return device.response(200, {})
            if path.startswith("/devices/0/preset/"):
                master["activePreset"] = int(path.rsplit("/", 1)[1])
                return device.response(200, {})
            if path.startswith("/devices/0/source/"):
                if sources:
                    master["source"] = path.rsplit("/", 1)[1].capitalize()
                return device.response(200, {})
            if path.startswith("/api/1/devices/master/config/"):
                master["activePreset"] = int(path.split("/")[-2]) - 1
                shown = path.split("/")[-2] if len(changes) > 1 or breaks == "writes" else "none"
                return device.response(200, {"master": {"slots": [{"id": shown, "active": True}]}})
            return original(method, path, payload)

        device.handle_request = handle

    def run_one_change_step(self, name):
        harness, target = self.harness("--continue-on-fail", kind="esp32")
        with patch.object(live, "http_request", side_effect=self.device.request), \
                self.only_steps(harness, name), \
                patch.object(live, "find_catalogue_entry", return_value={"id": "fake"}):
            ezbeq = "/api/" in name
            (live.run_ezbeq_suite if ezbeq else live.run_common_http_suite)(harness, target)
        return harness

    CHANGE_STEPS = ("POST /devices/{id} volume change + restore",
                    "POST /devices/{id} mute change + restore",
                    "POST /devices/{id}/volume/toggle_mute",
                    "POST /devices/{id}/preset/{preset}",
                    "POST /devices/{id}/source/{source}",
                    "PUT /api/1/devices/master/config/{slot}/active",
                    "PATCH /api/3/devices/master masterVolume")

    def test_a_step_that_fails_after_its_change_puts_the_old_value_back(self):
        for name in self.CHANGE_STEPS:
            with self.subTest(name=name):
                self.device = FakeDevice()
                self.changing_device()
                harness = self.run_one_change_step(name)
                self.assertEqual(harness.failures, 1)
                self.assertEqual(self.device.state["master"], snapshot()["master"])

    def test_a_change_that_cannot_be_put_back_stops_the_run(self):
        for name in self.CHANGE_STEPS:
            with self.subTest(name=name):
                self.device = FakeDevice()
                self.changing_device(breaks="writes")
                with self.assertRaisesRegex(live.SafetyStop, "could not be put back"):
                    self.run_one_change_step(name)

    def test_source_step_fails_when_the_source_never_changes(self):
        self.changing_device(breaks="nothing", sources=False)
        harness = self.run_one_change_step("POST /devices/{id}/source/{source}")
        self.assertEqual(harness.failures, 1)

    def test_measurement_mode_that_cannot_be_left_stops_the_run(self):
        original = self.device.handle_request

        def handle(method, path, payload):
            if path.endswith("/measurement-mode/restore"):
                return self.device.response(500, {"error": "fake restore failed"})
            if path.endswith("/measurement-mode"):
                return self.device.response(200, {"status": "measurement_mode_active"})
            return original(method, path, payload)

        self.device.handle_request = handle
        harness, target = self.harness("--continue-on-fail")
        with self.only_steps(harness, "measurement-mode enter/restore"), \
                self.assertRaisesRegex(live.SafetyStop, "could not be put back"):
            live.run_common_http_suite(harness, target)

    def test_config_gains_are_put_back_when_the_check_fails(self):
        gains = {"inputs": 0.0, "outputs": 0.0}
        original = self.device.handle_request

        def handle(method, path, payload):
            if path != "/devices/0/config":
                return original(method, path, payload)
            if method == "POST":
                for side in gains:
                    gains[side] = payload[side][0]["gain"]
                if not payload.get("persist") and gains["inputs"]:
                    return self.device.response(500, {"error": "fake failure after writing"})
                return self.device.response(200, {})
            return self.device.response(200, {side: [{"index": 0, "gain": gain}] for side, gain in gains.items()})

        self.device.handle_request = handle
        harness, target = self.harness("--continue-on-fail")
        with self.only_steps(harness, "POST /devices/{id}/config gain change + restore"):
            live.run_common_http_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertEqual(gains, {"inputs": 0.0, "outputs": 0.0})

    def test_cli_file_check_puts_the_volume_back_when_the_command_fails(self):
        def stops_halfway(*args, **kwargs):
            self.device.state["master"]["volume"] = -17.5
            raise live.StepFailed("fake CLI failed")

        harness, target = self.harness("--continue-on-fail")
        harness.args.skip_cli = False
        target.cli_bin = Path("fake-cli")
        with patch.object(live, "ensure_cli_available"), patch.object(live, "run_command", side_effect=stops_halfway), \
                self.only_steps(harness, "minidsp -f <file>"):
            live.run_cli_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertEqual(self.device.state["master"]["volume"], -18)

    def test_measurement_mode_that_failed_while_entering_is_left(self):
        for status, left, expected in ((500, 200, 1), (500, 404, 1), (409, 200, 0)):
            with self.subTest(status=status, left=left):
                self.device = FakeDevice()
                original = self.device.handle_request
                restores = []

                def handle(method, path, payload):
                    if path.endswith("/measurement-mode/restore"):
                        restores.append(path)
                        return self.device.response(left, {"error": "measurement mode is not active"} if left == 404
                                                    else {"status": "measurement_mode_restored"})
                    if path.endswith("/measurement-mode"):
                        return self.device.response(status, {"error": "fake enter failure"})
                    return original(method, path, payload)

                self.device.handle_request = handle
                harness, target = self.harness("--continue-on-fail")
                with patch.object(live, "http_request", side_effect=self.device.request), \
                        self.only_steps(harness, "measurement-mode enter/restore"):
                    live.run_common_http_suite(harness, target)
                self.assertEqual((harness.failures, len(restores)), (1, expected))

    def test_upstream_ezbeq_film_step_reactivates_the_previous_preset(self):
        original = self.device.handle_request

        def handle(method, path, payload):
            if path.startswith("/devices/0/preset/"):
                self.device.state["master"]["activePreset"] = int(path.rsplit("/", 1)[1])
                return self.device.response(200, {})
            if path == "/api/1/search":
                return self.device.response(200, [{"id": "fake", "title": "10 Cloverfield Lane"}])
            if path.startswith("/api/1/devices/master/filter/"):
                self.device.state["master"]["activePreset"] = 1
                return self.device.response(500, {"error": "fake load failed"})
            return original(method, path, payload)

        self.device.handle_request = handle
        harness, target = self.harness("--continue-on-fail", "--allow-destructive", kind="esp32")
        target.cli_bin = Path("fake-cli")
        with patch.object(live, "ensure_cli_available"), patch.object(live, "cleanup_spawned_ezbeq"), \
                patch.object(live, "spawn_upstream_ezbeq",
                             return_value=live.SpawnedEzbeq(None, "http://upstream.invalid", self.root)), \
                self.only_steps(harness, "PUT/DELETE filter through real upstream ezBEQ"):
            live.run_upstream_ezbeq_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertEqual(self.device.state["master"]["activePreset"], 0)

    def test_saved_gain_check_stops_the_run_when_the_preset_cannot_be_put_back(self):
        self.config_device()
        original = self.device.handle_request

        def handle(method, path, payload):
            if path == "/devices/0/preset/0":
                return self.device.response(500, {"error": "fake preset failure"})
            return original(method, path, payload)

        self.device.handle_request = handle
        harness, target = self.harness("--allow-destructive", "--continue-on-fail")
        with self.only_steps(harness, "a gain survives a preset change unless it is temporary"), \
                self.assertRaisesRegex(live.SafetyStop, "could not be put back"):
            live.run_common_http_suite(harness, target)

    def test_a_bad_request_that_muted_the_device_is_undone(self):
        original = self.device.handle_request

        def handle(method, path, payload):
            if path == "/devices/999":
                self.device.state["master"]["mute"] = True
                return self.device.response(200, {})
            return original(method, path, payload)

        self.device.handle_request = handle
        harness, target = self.harness("--continue-on-fail", kind="esp32")

        def answer(method, url, **kwargs):
            if kwargs.get("body") == b"{bad":
                return self.device.response(400, {"error": "invalid JSON"})
            return self.device.request(method, url, **kwargs)

        with patch.object(live, "http_request", side_effect=answer), self.only_steps(harness, "negative HTTP paths"):
            live.run_common_http_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertFalse(self.device.state["master"]["mute"])

    def test_refused_write_that_changed_preset_does_not_write_gains_into_the_other_preset(self):
        device = self.device
        gains = [0.0, -6.0]
        original = device.handle_request

        def handle(method, path, payload):
            preset = device.state["master"]["activePreset"]
            if path == "/devices/0/config":
                if method == "GET":
                    return device.response(200, {"write_options": ["persist"], "master_status": {"preset": preset},
                                                 "inputs": [], "outputs": [{"index": 0, "gain": gains[preset]}]})
                rows = payload["outputs"]
                if any(row["index"] == 200 or "peq" in row for row in rows):
                    field = "outputs.0.peq.200.coeff" if "peq" in rows[0] else "outputs.200"
                    return device.response(400, {"error": f"{field}: not available"})
                gains[preset] = rows[0]["gain"]
                return device.response(200, {})
            if path == "/devices/0" and payload == {"preset": 200}:
                device.state["master"]["activePreset"] = 1
                return device.response(200, {})
            if path.startswith("/devices/0/preset/"):
                device.state["master"]["activePreset"] = int(path.rsplit("/", 1)[1])
                return device.response(200, {})
            return original(method, path, payload)

        device.handle_request = handle
        harness, target = self.harness("--continue-on-fail")
        with self.only_steps(harness, "refused writes name the field and write nothing"):
            live.run_common_http_suite(harness, target)
        self.assertEqual(harness.failures, 1)
        self.assertEqual(gains, [0.0, -6.0])
        self.assertEqual(device.state["master"]["activePreset"], 0)

    def test_bundle_check_reads_the_catalogue_anew(self):
        original = self.device.handle_request

        def handle(method, path, payload):
            if path == "/database.json":
                return self.device.response(200, [{"title": "new"}, {"title": "newer"}])
            if path in ("/", "/version.txt"):
                return self.device.response(200, "ezbeq")
            return original(method, path, payload)

        self.device.handle_request = handle
        harness, target = self.harness(kind="esp32")
        with patch.dict(live.CATALOGUE_CACHE, {target.base_url: [{"title": "old"}]}), \
                self.only_steps(harness, "hosted bundle endpoints"):
            live.run_esp32_specific_suite(harness, target)
        self.assertIn("entries=2", harness.results[-1].detail)

    def test_film_list_is_waited_for_while_the_board_updates_it(self):
        original = self.device.handle_request
        answers, updating = [], True

        def handle(method, path, payload):
            if path == "/database.json":
                return self.device.response(*answers.pop(0))
            if path == "/debug/updater":
                return self.device.response(200, {"isUpdating": updating})
            return original(method, path, payload)

        self.device.handle_request = handle
        _, target = self.harness(kind="esp32")
        missing = (503, {"error": "the film list is being updated"})
        with patch.dict(live.CATALOGUE_CACHE, clear=True), patch.object(live.time, "sleep"):
            answers[:] = [missing, missing, (200, [{"title": "new"}])]
            self.assertEqual(live.read_catalogue_entries(target), [{"title": "new"}])
            live.CATALOGUE_CACHE.clear()
            answers[:], updating = [missing, missing], False
            with self.assertRaisesRegex(live.StepFailed, "returned 503"):
                live.read_catalogue_entries(target)

    def test_get_snapshot_that_answers_between_the_concurrent_requests_skips(self):
        harness, target = self.harness("--allow-destructive", kind="esp32")
        artifacts = live.start_destructive_snapshot_guard(harness, target, self.root)
        self.device.board = True
        self.device.hold_snapshot = True
        self.device.answer_mid_way = True
        self.device.answered.clear()
        with self.assertRaises(live.StepSkipped):
            live.assert_snapshot_busy(harness, target, artifacts, "GET")

    def test_reconnect_identity_and_timeout(self):
        harness, target = self.harness()
        with patch.object(live.time, "sleep"):
            self.assertIn("two consecutive", live.wait_for_reconnect(target, snapshot(), 1))
        self.device.identity_serial = 0
        with self.assertRaisesRegex(live.SafetyStop, "identity mismatch"):
            live.wait_for_reconnect(target, snapshot(), 1)
        with patch.object(live, "verify_target_identity", side_effect=live.StepFailed("offline")), \
                patch.object(live.time, "monotonic", side_effect=[0, 0, 0, 0.1, 2]), patch.object(live.time, "sleep"):
            with self.assertRaisesRegex(live.SafetyStop, "timed out"):
                live.wait_for_reconnect(target, snapshot(), 1)

    def test_full_new_workflow_fake_device_and_failure_cleanup(self):
        harness, target = self.harness("--destructive-profile", "full", "--yes-i-know", "--non-interactive")
        real_busy = live.assert_snapshot_busy

        def busy(*args):
            self.device.hold_snapshot = True
            self.device.mutations = 0
            self.device.release.clear()
            try:
                return real_busy(*args)
            finally:
                self.device.hold_snapshot = False

        with contextlib.ExitStack() as stack:
            for suite in ("run_common_http_suite", "run_transport_suite", "run_cli_suite"):
                stack.enter_context(patch.object(live, suite))
            stack.enter_context(patch.object(live, "assert_snapshot_busy", side_effect=busy))
            stack.enter_context(patch.object(live, "wait_for_playback_completion"))
            stack.enter_context(patch.object(live.time, "sleep"))
            live.run_target_suite(harness, target, self.root)
        self.assertEqual(harness.failures, 0)
        self.assertEqual(self.device.state, snapshot())
        paths = [p for m, p, _ in self.device.calls if m == "POST"]
        for route in ("preset/reset", "preset/1/reset", "preset/reset-all", "reboot"):
            self.assertIn(f"/devices/0/{route}", paths)

    def test_failure_reports_are_written_and_later_targets_do_not_run(self):
        args = ["harness", "--desktop-url", "http://fake.invalid", "--esp32-url", "http://another.invalid",
                "--allow-destructive", "--continue-on-fail", "--skip-static", "--skip-cli", "--artifact-root", str(self.root / "runs")]
        self.device.reject_restore = True
        with patch.object(sys, "argv", args):
            self.assertEqual(live.main(), 1)
        reports = list((self.root / "runs").glob("*/report.json"))
        self.assertEqual(len(reports), 1)
        report = json.loads(reports[0].read_text())
        self.assertGreater(report["summary"]["failed"], 0)
        self.assertFalse(any(r["section"].startswith("esp32") for r in report["results"]))


if __name__ == "__main__":
    unittest.main()
