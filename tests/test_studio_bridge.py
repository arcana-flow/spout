"""Production bridge unit & JS-DOM fixture tests for `bridge/studio_runtime.py`.

Exercises the REAL `StudioBridgeRuntime` class, real schedule/timestamp parsers,
real browser-use==0.13.14 `BrowserSession` + `get_or_create_cdp_session(..., focus=False)`
+ `stop()` lifecycle contract, and (when `node` is present) executes the ACTUAL
JavaScript snippets inside `bridge/studio_runtime.py` against realistic YouTube Studio DOM
documents.
"""

from __future__ import annotations

import asyncio
import json
import pathlib
import shutil
import subprocess
import sys
import unittest
from typing import Any
from types import SimpleNamespace
from unittest.mock import patch

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "bridge"))

import studio_runtime  # noqa: E402


class StudioPollingTest(unittest.IsolatedAsyncioTestCase):
    async def test_handshake_timeout_and_cancel_clean_up_session(self) -> None:
        for cancel in (False, True):
            with self.subTest(cancel=cancel):
                started = asyncio.Event()
                stopped = asyncio.Event()

                class HungSession:
                    def __init__(self, **kwargs):
                        pass

                    async def start(self):
                        started.set()
                        try:
                            await asyncio.Future()
                        finally:
                            stopped.set()

                runtime = studio_runtime.StudioBridgeRuntime(browser_session_cls=HungSession)
                runtime.cancel_event = asyncio.Event()
                with patch.object(studio_runtime, "CDP_CONNECT_TIMEOUT", 1 if cancel else 0.05):
                    task = asyncio.create_task(runtime._ensure_session("http://127.0.0.1:9222"))
                    await started.wait()
                    if cancel:
                        runtime.cancel_event.set()
                    expected = studio_runtime.StudioActionCancelled if cancel else ConnectionError
                    with self.assertRaises(expected):
                        await task
                self.assertTrue(stopped.is_set())
                self.assertIsNone(runtime.session)

    async def test_attach_readiness_exits_for_settled_page_without_channel(self) -> None:
        class UnidentifiedPage:
            async def get_url(self):
                return "https://studio.youtube.com/"

        runtime = studio_runtime.StudioBridgeRuntime()
        from unittest.mock import AsyncMock

        with (
            patch.object(runtime, "inspect_state", new_callable=AsyncMock, return_value={}) as inspect,
            patch.object(asyncio, "sleep", new_callable=AsyncMock),
        ):
            url = await runtime._wait_for_new_tab_channel_or_gate(UnidentifiedPage(), "tab", "")
        self.assertEqual(url, "https://studio.youtube.com/")
        self.assertEqual(inspect.await_count, 4)

    async def test_cancel_wakes_active_poll(self) -> None:
        runtime = studio_runtime.StudioBridgeRuntime()
        runtime.cancel_event = asyncio.Event()
        polls = runtime._poll(25, 5)
        self.assertEqual(await anext(polls), 0)
        asyncio.get_running_loop().call_soon(runtime.cancel_event.set)
        with self.assertRaises(studio_runtime.StudioActionCancelled):
            await asyncio.wait_for(anext(polls), 1)

    async def test_production_poll_backs_off_until_deadline(self) -> None:
        runtime = studio_runtime.StudioBridgeRuntime()
        elapsed = 0.0
        delays = []

        def now() -> float:
            return elapsed

        async def sleep(delay: float) -> None:
            nonlocal elapsed
            delays.append(delay)
            elapsed += delay

        with (
            patch.object(studio_runtime, "STUDIO_OPERATION_TIMEOUT", 15),
            patch.object(asyncio, "get_running_loop", return_value=SimpleNamespace(time=now)),
            patch.object(asyncio, "sleep", side_effect=sleep),
        ):
            probes = [attempt async for attempt in runtime._poll(2, 0.5)]
            short_probes = [attempt async for attempt in runtime._poll(2, 0.5, bounded=True)]

        self.assertEqual(probes, [0, 1, 2, 3, 4, 5])
        self.assertEqual(short_probes, [0, 1])
        self.assertEqual(delays, [0.5, 1, 2, 4, 5, 2.5, 0.5])


NODE_DOM_RUNNER = (REPO_ROOT / "tests" / "fixtures" / "studio" / "observation_dom.js").read_text(encoding="utf-8")


class FakeDomClient:
    """Implements browser-use 0.13.14 CDPSession.cdp_client.send.DOM.* calls."""

    def __init__(self, page: "NodeBackedPage") -> None:
        self._page = page
        self.calls: list[tuple[str, Any]] = []
        self.send = self
        self.DOM = self

    async def enable(self, session_id: str | None = None) -> dict[str, Any]:
        self.calls.append(("DOM.enable", {"session_id": session_id}))
        return {}

    async def getDocument(self, params: dict[str, Any] | None = None, session_id: str | None = None) -> dict[str, Any]:
        self.calls.append(("DOM.getDocument", {"params": params, "session_id": session_id}))
        return {"root": {"nodeId": 1}}

    async def querySelector(self, params: dict[str, Any], session_id: str | None = None) -> dict[str, Any]:
        self.calls.append(("DOM.querySelector", {"params": params, "session_id": session_id}))
        selector = params["selector"]
        if selector in self._page.file_input_selectors:
            return {"nodeId": 42}
        return {"nodeId": 0}

    async def setFileInputFiles(self, params: dict[str, Any], session_id: str | None = None) -> dict[str, Any]:
        self.calls.append(("DOM.setFileInputFiles", {"params": params, "session_id": session_id}))
        self._page.uploaded_files.append((params["nodeId"], list(params["files"])))
        return {}


class FakeCDPSession:
    def __init__(self, cdp_client: FakeDomClient, session_id: str) -> None:
        self.cdp_client = cdp_client
        self.session_id = session_id


class NodeBackedPage:
    """Matches browser-use==0.13.14 actor `Page` (`_target_id`, `_session_id=None`, `evaluate`, `get_url`, `goto`, `press`)."""

    def __init__(self, target_id: str, dom_state: dict[str, Any], file_input_selectors: set[str] | None = None) -> None:
        self._target_id = target_id
        self._session_id = None  # Mirrors browser-use 0.13.14 new_page()/get_pages() lazy session_id!
        self.dom_state = dom_state
        self.file_input_selectors = file_input_selectors if file_input_selectors is not None else {
            'input[type="file"][name="Filedata"], ytcp-uploads-file-picker input[type="file"]',
            'input#file-loader[type="file"], input[type="file"][accept*="image"]',
        }
        self.uploaded_files: list[tuple[int, list[str]]] = []
        self.midrolls_recorded: list[str] = []
        self.pressed_keys: list[str] = []
        self.cdp_client = FakeDomClient(self)

    async def get_url(self) -> str:
        return str(self.dom_state.get("url") or "")

    async def goto(self, url: str) -> None:
        self.dom_state["url"] = url

    async def press(self, key: str) -> None:
        self.pressed_keys.append(key)

    async def evaluate(self, js: str, *args: Any) -> str:
        proc = subprocess.run(
            ["node", "-e", NODE_DOM_RUNNER],
            input=json.dumps({"js": js, "args": list(args), "dom": self.dom_state}),
            text=True,
            capture_output=True,
            check=True,
        )
        out = json.loads(proc.stdout)
        self.dom_state = out["dom"]
        self.midrolls_recorded.extend(out.get("midrollsRecorded") or [])
        return out["result"]


class FakeBrowserSessionFactory:
    """Verifies exact browser-use==0.13.14 BrowserSession lifecycle."""

    def __init__(self, page_factory) -> None:
        self.page_factory = page_factory
        self.created_sessions: list["FakeBrowserSession"] = []

    def __call__(self, *, cdp_url: str, keep_alive: bool = False) -> "FakeBrowserSession":
        sess = FakeBrowserSession(cdp_url=cdp_url, keep_alive=keep_alive, page_factory=self.page_factory)
        self.created_sessions.append(sess)
        return sess


class FakeBrowserSession:
    def __init__(self, *, cdp_url: str, keep_alive: bool, page_factory) -> None:
        self.cdp_url = cdp_url
        self.keep_alive = keep_alive
        self._page_factory = page_factory
        self.started = False
        self.stopped = False
        self.killed = False
        self.closed_pages: list[Any] = []
        self.pages: list[NodeBackedPage] = []
        self.cdp_session_requests: list[tuple[str | None, bool]] = []

    async def start(self) -> None:
        self.started = True

    async def stop(self) -> None:
        self.stopped = True

    async def kill(self) -> None:
        self.killed = True
        raise AssertionError("bridge must NEVER call BrowserSession.kill()")

    async def close_page(self, page: Any) -> None:
        self.closed_pages.append(page)
        self.pages.remove(page)

    async def new_page(self, url: str | None = None) -> NodeBackedPage:
        page = self._page_factory(url or "about:blank", len(self.pages) + len(self.closed_pages) + 1)
        self.pages.append(page)
        return page

    async def get_pages(self) -> list[NodeBackedPage]:
        return list(self.pages)

    async def get_or_create_cdp_session(self, target_id: str | None = None, focus: bool = True) -> FakeCDPSession:
        self.cdp_session_requests.append((target_id, focus))
        for page in self.pages:
            if page._target_id == target_id:
                return FakeCDPSession(page.cdp_client, f"cdp_sess_{target_id}")
        raise RuntimeError(f"unknown target_id: {target_id}")


class StudioBridgePureHelpersTest(unittest.TestCase):
    def test_schedule_parser_reads_real_studio_date_time_tz_and_fails_closed(self) -> None:
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339("Dec 1, 2026", "3:30 PM", "(GMT+08:00) Taipei"),
            "2026-12-01T15:30:00+08:00",
        )
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339("2026-12-01", "07:30", "UTC"),
            "2026-12-01T07:30:00Z",
        )
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339("12/01/2026", "02:30 AM", "GMT-5"),
            "2026-12-01T02:30:00-05:00",
        )
        # Missing timezone/offset or missing date/time MUST fail closed to None.
        self.assertIsNone(studio_runtime.parse_studio_schedule_to_rfc3339("2026-12-01", "15:30", ""))
        self.assertIsNone(studio_runtime.parse_studio_schedule_to_rfc3339("2026-12-01", "15:30", "Local Time"))
        self.assertIsNone(studio_runtime.parse_studio_schedule_to_rfc3339(None, "15:30", "UTC+08:00"))

    def test_midroll_timestamp_formatting(self) -> None:
        self.assertEqual(studio_runtime.format_midroll_timestamp(0), "00:00:00:00")
        self.assertEqual(studio_runtime.format_midroll_timestamp(45), "00:00:45:00")
        self.assertEqual(studio_runtime.format_midroll_timestamp(125), "00:02:05:00")
        self.assertEqual(studio_runtime.format_midroll_timestamp(3665), "01:01:05:00")


@unittest.skipUnless(shutil.which("node"), "node required to execute Studio bridge JS fixtures")
class StudioBridgeProductionJsDomTest(unittest.TestCase):
    def test_branch_click_requires_observable_selection(self) -> None:
        page = NodeBackedPage("tab_branch", {
            "url": "https://studio.youtube.com/channel/UC_BRANCH/videos/upload",
            "nodes": [
                {"tag": "BUTTON", "attrs": {"data-branch-id": "unconfirmed"}},
                {"tag": "TP-YT-PAPER-RADIO-BUTTON", "attrs": {"data-branch-id": "confirmed"}},
            ],
        })
        runtime = studio_runtime.StudioBridgeRuntime(details_poll_interval=0, details_max_polls=2)
        runtime.pages_by_id["tab_branch"] = page

        async def scenario():
            for branch in ("missing", "unconfirmed"):
                with self.assertRaisesRegex(RuntimeError, "missing predefined branch|did not confirm"):
                    await runtime.execute_action("tab_branch", "UC_BRANCH", {
                        "kind": "select_branch", "branch_id": branch,
                    })
            await runtime.execute_action("tab_branch", "UC_BRANCH", {
                "kind": "select_branch", "branch_id": "confirmed",
            })
            self.assertEqual([node["clicks"] for node in page.dom_state["nodes"]], [1, 1])

        asyncio.run(scenario())

    def _run(self, coro):
        return asyncio.run(coro)

    def test_real_receipt_schedule_monetization_midrolls_and_cdp_file_upload(self) -> None:
        dom = {
            "url": "https://studio.youtube.com/channel/UC_PROD_1/videos/upload",
            "ytcfgChannelId": "UC_PROD_1",
            "bodyText": "45% uploaded",
            "confirmVideoId": "vid_real_rcpt1",
            "nodes": [
                {"tag": "INPUT", "attrs": {"type": "file", "name": "Filedata"}},
                {"tag": "YTCP-STEPPER", "children": [
                    {"tag": "DIV", "attrs": {"step-id": "MONETIZATION", "active": ""}},
                ]},
                {"tag": "DIV", "id": "step-badge-MONETIZATION"},
                {"tag": "DIV", "id": "step-badge-CONTENT_RATINGS"},
                {"tag": "TP-YT-PAPER-RADIO-BUTTON", "attrs": {"name": "MONETIZATION_ON"}},
                {"tag": "YTCP-BUTTON", "id": "save-button", "attrs": {"label": "Done"}},
                {"tag": "DIV", "id": "auto-midrolls-radio", "text": "Automatic mid-rolls"},
                {"tag": "BUTTON", "id": "manage-midrolls-button", "text": "Manage mid-rolls"},
                {"tag": "BUTTON", "id": "continue-button"},
                {"tag": "DIV", "id": "midroll-editor", "attrs": {"role": "dialog", "aria-label": "插播广告时段"}, "children": [
                    {"tag": "INPUT", "id": "ad-break-timestamp-input"},
                    {"tag": "YTCP-CHECKBOX-LIT", "id": "auto-midrolls-checkbox"},
                    {"tag": "BUTTON", "id": "add-ad-break-button", "attrs": {"data-on-click": "record_midroll"}},
                    {"tag": "BUTTON", "text": "继续", "attrs": {"data-on-click": "close_midroll_editor"}},
                ]},
                {"tag": "YTCP-CHECKBOX-LIT", "id": "none-of-the-above"},
                {"tag": "BUTTON", "id": "submit-questionnaire-button"},
                {"tag": "TP-YT-PAPER-RADIO-BUTTON", "id": "schedule-radio-button", "attrs": {"name": "SCHEDULE"}},
                {"tag": "DIV", "id": "datepicker-trigger", "children": [{"tag": "INPUT", "value": ""}]},
                {"tag": "DIV", "id": "time-of-day-trigger", "children": [{"tag": "INPUT", "value": ""}]},
                {"tag": "SELECT", "id": "timezone-select-button", "value": "UTC+08:00"},
                {"tag": "BUTTON", "id": "done-button", "attrs": {"data-on-click": "confirm_receipt"}},
            ],
        }
        class ScheduleDriftPage(NodeBackedPage):
            change_schedule_on_submit = False
            cancel_after_submit = False

            async def evaluate(self, js: str, *args: Any) -> str:
                if self.uploaded_files:
                    self.dom_state["nodes"] = [
                        node for node in self.dom_state["nodes"]
                        if node.get("attrs", {}).get("name") != "Filedata"
                    ]
                submitting = "Studio schedule changed before submission" in js
                if submitting and self.change_schedule_on_submit:
                    time_input = next(node for node in self.dom_state["nodes"] if node["id"] == "time-of-day-trigger")
                    time_input["children"][0]["value"] = "15:31"
                result = await super().evaluate(js, *args)
                if submitting and self.cancel_after_submit and rt.cancel_event is not None:
                    rt.cancel_event.set()
                return result

        factory = FakeBrowserSessionFactory(lambda url, idx: ScheduleDriftPage(f"target_{idx}", dom))
        rt = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory, wizard_poll_interval=0, details_poll_interval=0)

        async def scenario():
            attached = await rt.attach({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_PROD_1",
                "tab_id": None,
            })
            tab_id = attached["tab_id"]
            self.assertEqual(tab_id, "target_1")

            # Inspect sees real wizard_step, upload_percent, monetization_enabled, and BOTH predefined branches!
            obs0 = await rt.inspect_state(tab_id)
            self.assertEqual(obs0["wizard_step"], "monetization")
            self.assertEqual(obs0["upload_percent"], 45)
            self.assertTrue(obs0["monetization_enabled"])
            self.assertEqual(
                [b["id"] for b in obs0["available_branches"]],
                ["auto_midrolls", "manual_midroll_editor"],
            )
            self.assertFalse(obs0["receipt_confirmed"])

            # File upload acquires CDPSession via get_or_create_cdp_session(target_id=..., focus=False)
            await rt.execute_action(tab_id, "UC_PROD_1", {"kind": "select_video_file", "path": "/tmp/demo.mp4"})
            sess = factory.created_sessions[0]
            self.assertEqual(sess.cdp_session_requests, [("target_1", False)])
            self.assertEqual(sess.pages[0].uploaded_files, [(42, ["/tmp/demo.mp4"])])

            # Clicking Add without an accepted editor row must never complete monetization.
            page = sess.pages[0]
            def add_button():
                editor = next(node for node in page.dom_state["nodes"] if node["id"] == "midroll-editor")
                return next(node for node in editor["children"] if node["id"] == "add-ad-break-button")

            add = add_button()
            add["attrs"].pop("data-on-click")
            with self.assertRaisesRegex(RuntimeError, "did not confirm ad break"):
                await rt.execute_action(
                    tab_id, "UC_PROD_1",
                    {"kind": "configure_monetization", "enable_ads": True, "ad_slots": [45]},
                )
            self.assertEqual(page.midrolls_recorded, [])
            add_button()["attrs"]["data-on-click"] = "record_midroll"

            # Monetization action configures manual mid-roll positions!
            await rt.execute_action(
                tab_id,
                "UC_PROD_1",
                {
                    "kind": "configure_monetization",
                    "enable_ads": True,
                    "ad_slots": [45, 125],
                },
            )
            self.assertEqual(sess.pages[0].midrolls_recorded, ["00:00:45:00", "00:02:05:00"])
            with self.assertRaisesRegex(RuntimeError, "mid-roll editor dialog is not visible"):
                await rt._run_required_js(page, studio_runtime.ADS_EDIT_MIDROLL_SLOTS_JS, "save", "")
            decoy = next(node for node in page.dom_state["nodes"] if node["id"] == "continue-button")
            self.assertEqual(decoy["clicks"], 0)

            # Clicking Submit alone does not confirm the questionnaire.
            with self.assertRaisesRegex(RuntimeError, 'did not confirm "Safe for ads"'):
                await rt.execute_action(tab_id, "UC_PROD_1", {"kind": "certify_ad_suitability_none"})
            submit = next(node for node in page.dom_state["nodes"] if node["id"] == "submit-questionnaire-button")
            page.dom_state["nodes"].remove(submit)
            page.dom_state["nodes"].append({"tag": "DIV", "text": "Safe for ads"})
            await rt.execute_action(tab_id, "UC_PROD_1", {"kind": "certify_ad_suitability_none"})

            # Schedule configures real date/time/timezone inputs and inspect_state parses RFC 3339 (no data-spout!).
            obs_sched = await rt.execute_action(
                tab_id,
                "UC_PROD_1",
                {
                    "kind": "configure_schedule",
                    "local_date": "2026-12-01",
                    "local_time": "15:30",
                    "offset_minutes": 480,
                },
            )
            self.assertEqual(obs_sched["displayed_schedule_rfc3339"], "2026-12-01T15:30:00+08:00")

            # Submit opens confirmation dialog and inspect_state reports genuine receipt_confirmed + confirmed_video_id!
            with self.assertRaisesRegex(RuntimeError, "requested instant"):
                await rt.execute_action(tab_id, "UC_PROD_1", {
                    "kind": "submit_save_or_schedule", "schedule_utc": "2026-12-01T07:31:00Z",
                })
            page.change_schedule_on_submit = True
            with self.assertRaisesRegex(RuntimeError, "changed before submission"):
                await rt.execute_action(tab_id, "UC_PROD_1", {
                    "kind": "submit_save_or_schedule", "schedule_utc": "2026-12-01T07:30:00Z",
                })
            page.change_schedule_on_submit = False
            time_input = next(node for node in page.dom_state["nodes"] if node["id"] == "time-of-day-trigger")
            time_input["children"][0]["value"] = "15:30"
            page.cancel_after_submit = True
            rt.cancel_event = asyncio.Event()
            obs_done = await rt.execute_action(tab_id, "UC_PROD_1", {
                "kind": "submit_save_or_schedule", "schedule_utc": "2026-12-01T07:30:00Z",
            })
            self.assertTrue(obs_done["receipt_confirmed"])
            self.assertEqual(obs_done["confirmed_video_id"], "vid_real_rcpt1")
            # Receipt dialog has no schedule date inputs -> displayed_schedule_rfc3339 is None (not stale background inputs).
            self.assertIsNone(obs_done["displayed_schedule_rfc3339"])

            # Detach calls stop() with keep_alive=True and NEVER kill() or close_page().
            await rt.detach()
            self.assertTrue(sess.keep_alive)
            self.assertTrue(sess.stopped)
            self.assertFalse(sess.killed)
            self.assertEqual(sess.closed_pages, [])

        self._run(scenario())

    def test_ignores_unrelated_page_links_hidden_dialogs_and_generic_processing_text(self) -> None:
        # 1) Channel page with unrelated background video links + wizard without a link yet ->
        #    draft_video_id MUST stay None (no document-wide fallback!).
        dom_unrelated = {
            "url": "https://studio.youtube.com/channel/UC_SCOPE/videos/upload",
            "ytcfgChannelId": "UC_SCOPE",
            "bodyText": "Your channel content",
            "nodes": [
                {"tag": "YTCP-VIDEO-ROW", "children": [
                    {"tag": "A", "attrs": {"href": "https://studio.youtube.com/video/vid_unrelated_bg/edit"}},
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_unrelated_bg"}},
                ]},
                # Hidden confirmation dialog with link MUST be ignored!
                {"tag": "YTCP-VIDEO-SHARE-DIALOG", "attrs": {"hidden": ""}, "innerText": "Video published", "children": [
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_hidden_old"}},
                ]},
                # Style-hidden confirmation dialog MUST also be ignored!
                {"tag": "YTCP-VIDEO-SHARE-DIALOG", "style": {"display": "none"}, "innerText": "Video saved", "children": [
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_css_hidden"}},
                ]},
                # Visible dialog with ONLY generic uploading/processing text MUST NOT confirm a draft!
                {"tag": "YTCP-UPLOADS-STILL-PROCESSING-DIALOG", "innerText": "Video uploading... Processing will begin shortly.", "children": [
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_draft_only"}},
                ]},
            ],
        }
        factory1 = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", dom_unrelated))
        rt1 = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory1, wizard_poll_interval=0, details_poll_interval=0)

        async def scenario1():
            attached = await rt1.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_SCOPE"})
            obs = await rt1.inspect_state(attached["tab_id"])
            self.assertIsNone(obs["draft_video_id"])
            self.assertFalse(obs["receipt_confirmed"])
            self.assertIsNone(obs["confirmed_video_id"])
            await rt1.detach()

        self._run(scenario1())

        # 2) Active wizard has its own scoped draft link, background has unrelated link,
        #    and visible confirmation dialog has heading WITHOUT its own video link ->
        #    draft_video_id is strictly the wizard's ID, and receipt MUST NOT fall back to draft_video_id!
        dom_no_dialog_id = {
            "url": "https://studio.youtube.com/channel/UC_SCOPE/videos/upload",
            "ytcfgChannelId": "UC_SCOPE",
            "nodes": [
                {"tag": "YTCP-VIDEO-ROW", "children": [
                    {"tag": "A", "attrs": {"href": "https://studio.youtube.com/video/vid_unrelated_bg/edit"}},
                ]},
                {"tag": "YTCP-UPLOADS-DIALOG", "children": [
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_scoped_draft"}},
                ]},
                {"tag": "YTCP-VIDEO-SHARE-DIALOG", "innerText": "Video saved", "children": []},
            ],
        }
        factory2 = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", dom_no_dialog_id))
        rt2 = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory2, wizard_poll_interval=0, details_poll_interval=0)

        async def scenario2():
            attached = await rt2.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_SCOPE"})
            obs = await rt2.inspect_state(attached["tab_id"])
            self.assertEqual(obs["draft_video_id"], "vid_scoped_draft")
            self.assertFalse(obs["receipt_confirmed"])
            self.assertIsNone(obs["confirmed_video_id"])
            await rt2.detach()

        self._run(scenario2())

    def test_fails_closed_on_missing_selectors_and_wrong_channel_before_mutation(self) -> None:
        empty_dom = {
            "url": "https://studio.youtube.com/channel/UC_PROD_1/videos/upload",
            "ytcfgChannelId": "UC_PROD_1",
            "nodes": [],
        }
        factory = FakeBrowserSessionFactory(
            lambda url, idx: NodeBackedPage(f"target_{idx}", empty_dom, file_input_selectors=set())
        )
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=2,
            details_poll_interval=0.0,
            details_max_polls=2,
        )

        async def scenario():
            attached = await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_PROD_1"})
            tab_id = attached["tab_id"]

            # Missing controls MUST fail closed (raise RuntimeError), never silently succeed.
            for action in [
                {"kind": "open_upload_wizard"},
                {"kind": "select_video_file", "path": "/tmp/v.mp4"},
                {"kind": "fill_basic_details", "title": "Demo", "description": "Desc"},
                {"kind": "configure_monetization", "enable_ads": True, "ad_slots": [30]},
                {"kind": "certify_ad_suitability_none"},
                {"kind": "configure_visibility", "visibility": "private"},
                {"kind": "configure_schedule", "local_date": "2026-12-01", "local_time": "15:00", "offset_minutes": 0},
                {"kind": "submit_save_or_schedule"},
                {"kind": "advance_wizard_step"},
                {"kind": "select_branch", "branch_id": "auto_midrolls"},
                {"kind": "dismiss_dialog"},
            ]:
                with self.assertRaises(RuntimeError, msg=f"expected fail-closed for {action}"):
                    await rt.execute_action(tab_id, "UC_PROD_1", action)

            # Wrong active channel MUST be refused before ANY mutation!
            with self.assertRaisesRegex(RuntimeError, "does not match expected"):
                await rt.execute_action(tab_id, "UC_OTHER_CHANNEL", {"kind": "open_upload_wizard"})

            await rt.detach()

        self._run(scenario())

    def test_live_zh_hans_create_menu_opens_upload_wizard_and_waits_for_file_picker(self) -> None:
        """Regression test mirroring exact live Chrome 158 /channel/<id>/videos/upload zh-Hans-CN DOM."""
        live_dom = {
            "url": "https://studio.youtube.com/channel/UCqBh95liOH35EUQNGeE6nQQ/videos/upload?filter=%5B%5D",
            "ytcfgChannelId": "UCqBh95liOH35EUQNGeE6nQQ",
            "nodes": [
                # Left sidebar nav with role="menuitem" links that MUST NOT be confused with Create menu.
                {"tag": "YTCP-NAVIGATION-DRAWER", "children": [
                    {"tag": "A", "id": "menu-item-0", "attrs": {"role": "menuitem"}, "text": "信息中心"},
                    {"tag": "A", "id": "menu-item-1", "attrs": {"role": "menuitem"}, "text": "内容"},
                ]},
                # Live Studio header Create button: NO #create-icon / #upload-icon ID!
                {"tag": "HEADER", "children": [
                    {"tag": "YTCP-BUTTON", "classes": ["ytcpAppHeaderCreateIcon"], "children": [
                        {"tag": "BUTTON", "attrs": {"aria-label": "创建", "aria-disabled": "false", "data-on-click": "open_create_menu"}, "text": "创建"},
                    ]},
                ]},
                # Initially hidden Create dropdown menu with locale-independent test-id="upload".
                {"tag": "TP-YT-PAPER-DIALOG", "classes": ["ytcp-text-menu"], "attrs": {"hidden": ""}, "style": {"display": "none"}, "children": [
                    {"tag": "TP-YT-PAPER-LISTBOX", "classes": ["ytcp-text-menu"], "children": [
                        {"tag": "TP-YT-PAPER-ITEM", "id": "text-item-0", "attrs": {"test-id": "upload", "role": "menuitem", "data-on-click": "open_upload_dialog"}, "text": "上传视频"},
                        {"tag": "TP-YT-PAPER-ITEM", "id": "text-item-1", "attrs": {"test-id": "live", "role": "menuitem"}, "text": "开始直播"},
                    ]},
                ]},
            ],
        }
        class LiveZhPage(NodeBackedPage):
            async def evaluate(self, js: str, *args: Any) -> str:
                if "postFileTransitionReady" in js and self.uploaded_files:
                    for node in self.dom_state.get("nodes", []):
                        if str(node.get("tag", "")).upper() == "YTCP-UPLOADS-DIALOG":
                            node["children"] = [
                                {
                                    "tag": "DIV",
                                    "id": "textbox",
                                    "attrs": {
                                        "contenteditable": "true",
                                        "role": "textbox",
                                        "aria-disabled": "false",
                                        "aria-label": "标题",
                                    },
                                    "text": "test",
                                },
                                {
                                    "tag": "A",
                                    "id": "video-link",
                                    "attrs": {"href": "https://youtu.be/vid_zh_live_1"},
                                    "text": "https://youtu.be/vid_zh_live_1",
                                },
                            ]
                return await super().evaluate(js, *args)

        factory = FakeBrowserSessionFactory(lambda url, idx: LiveZhPage(f"target_{idx}", live_dom))
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=4,
            details_poll_interval=0.0,
            details_max_polls=2,
        )

        async def scenario():
            attached = await rt.attach({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
            })
            obs = await rt.execute_action(
                attached["tab_id"],
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "open_upload_wizard"},
            )
            self.assertEqual(obs["wizard_step"], "upload")
            # Left sidebar nav role="menuitem" links must NEVER have been clicked.
            nav_nodes = factory.created_sessions[0].pages[0].dom_state["nodes"][0]["children"]
            self.assertEqual([n["clicks"] for n in nav_nodes], [0, 0])
            # Subsequent select_video_file must work once wizard file picker appeared.
            await rt.execute_action(
                attached["tab_id"],
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "select_video_file", "path": "/tmp/test.mp4"},
            )
            await rt.detach()

        self._run(scenario())

    def test_open_upload_wizard_waits_for_async_menu_and_file_picker_and_fails_closed(self) -> None:
        """Verifies bounded polling for the trigger, menu, and file picker, plus disabled trigger rejection."""
        # 1) Async delayed menu (appears on poll 2) + delayed upload dialog (appears 2 polls after menu click),
        #    with a hidden <input type="file"> inside a visible <ytcp-uploads-dialog> (real Studio CSS).
        class DelayedStudioPage(NodeBackedPage):
            def __init__(self, target_id: str, dom_state: dict[str, Any]) -> None:
                super().__init__(target_id, dom_state)
                self._trigger_probes = 0
                self._polls_after_trigger = 0
                self._polls_after_menu = 0

            async def evaluate(self, js: str, *args: Any) -> str:
                if "waiting_for_trigger" in js:
                    self._trigger_probes += 1
                    if self._trigger_probes == 2:
                        self.dom_state["nodes"][1]["children"].append(
                            {"tag": "BUTTON", "attrs": {"aria-label": "Create"}, "text": "Create"}
                        )
                if "menuAlreadyClicked" in js:
                    clicked_menu = bool(args[0]) if args else False
                    if not clicked_menu:
                        self._polls_after_trigger += 1
                        if self._polls_after_trigger == 2:
                            self.dom_state["nodes"].append({
                                "tag": "TP-YT-PAPER-DIALOG",
                                "classes": ["ytcp-text-menu"],
                                "children": [{
                                    "tag": "TP-YT-PAPER-LISTBOX",
                                    "classes": ["ytcp-text-menu"],
                                    "children": [{
                                        "tag": "TP-YT-PAPER-ITEM",
                                        "id": "text-item-0",
                                        "attrs": {"test-id": "upload", "role": "menuitem"},
                                        "text": "Upload videos",
                                    }],
                                }],
                            })
                    else:
                        self._polls_after_menu += 1
                        if self._polls_after_menu == 2:
                            self.dom_state["nodes"].append({
                                "tag": "YTCP-UPLOADS-DIALOG",
                                "children": [{
                                    "tag": "INPUT",
                                    "attrs": {"type": "file", "name": "Filedata"},
                                    "style": {"display": "none"},
                                }],
                            })
                return await super().evaluate(js, *args)

        async_dom = {
            "url": "https://studio.youtube.com/channel/UC_ASYNC_1/videos/upload",
            "ytcfgChannelId": "UC_ASYNC_1",
            "nodes": [
                {"tag": "YTCP-NAVIGATION-DRAWER", "children": [
                    {"tag": "A", "id": "menu-item-0", "attrs": {"role": "menuitem"}, "text": "Dashboard"},
                ]},
                {"tag": "HEADER", "children": [
                    # Disabled decoy button MUST be skipped!
                    {"tag": "BUTTON", "attrs": {"aria-label": "Create", "aria-disabled": "true"}, "text": "Create"},
                ]},
            ],
        }
        factory1 = FakeBrowserSessionFactory(lambda url, idx: DelayedStudioPage(f"target_{idx}", async_dom))
        rt1 = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory1, wizard_poll_interval=0.0, wizard_max_polls=6
        )

        async def scenario_async_ok():
            attached = await rt1.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_ASYNC_1"})
            obs = await rt1.execute_action(attached["tab_id"], "UC_ASYNC_1", {"kind": "open_upload_wizard"})
            self.assertEqual(obs["wizard_step"], "upload")
            header_btns = factory1.created_sessions[0].pages[0].dom_state["nodes"][1]["children"]
            self.assertEqual(header_btns[0]["clicks"], 0)
            self.assertEqual(header_btns[1]["clicks"], 1)
            await rt1.detach()

        self._run(scenario_async_ok())

        # 2) Disabled-only Create trigger MUST fail closed.
        disabled_dom = {
            "url": "https://studio.youtube.com/channel/UC_ASYNC_1/videos/upload",
            "ytcfgChannelId": "UC_ASYNC_1",
            "nodes": [
                {"tag": "HEADER", "children": [
                    {"tag": "YTCP-BUTTON", "classes": ["ytcpAppHeaderCreateIcon"], "attrs": {"aria-disabled": "true"}, "children": [
                        {"tag": "BUTTON", "attrs": {"aria-label": "创建", "aria-disabled": "true"}, "text": "创建"},
                    ]},
                ]},
            ],
        }
        factory2 = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", disabled_dom))
        rt2 = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory2, wizard_poll_interval=0.0, wizard_max_polls=2
        )

        async def scenario_disabled_rejected():
            attached = await rt2.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_ASYNC_1"})
            with self.assertRaisesRegex(RuntimeError, "missing upload trigger"):
                await rt2.execute_action(attached["tab_id"], "UC_ASYNC_1", {"kind": "open_upload_wizard"})
            await rt2.detach()

        self._run(scenario_disabled_rejected())

        # 3) Create menu clicks upload item, but file picker NEVER appears -> MUST fail closed!
        stuck_dom = {
            "url": "https://studio.youtube.com/channel/UC_ASYNC_1/videos/upload",
            "ytcfgChannelId": "UC_ASYNC_1",
            "nodes": [
                {"tag": "HEADER", "children": [
                    {"tag": "BUTTON", "attrs": {"aria-label": "创建", "data-on-click": "open_create_menu"}, "text": "创建"},
                ]},
                {"tag": "TP-YT-PAPER-DIALOG", "classes": ["ytcp-text-menu"], "attrs": {"hidden": ""}, "style": {"display": "none"}, "children": [
                    {"tag": "TP-YT-PAPER-LISTBOX", "classes": ["ytcp-text-menu"], "children": [
                        {"tag": "TP-YT-PAPER-ITEM", "attrs": {"test-id": "upload", "role": "menuitem"}, "text": "上传视频"},
                    ]},
                ]},
            ],
        }
        factory3 = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", stuck_dom))
        rt3 = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory3, wizard_poll_interval=0.0, wizard_max_polls=2
        )

        async def scenario_stuck_fails_closed():
            attached = await rt3.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_ASYNC_1"})
            with self.assertRaisesRegex(RuntimeError, "file picker did not appear"):
                await rt3.execute_action(attached["tab_id"], "UC_ASYNC_1", {"kind": "open_upload_wizard"})
            await rt3.detach()

        self._run(scenario_stuck_fails_closed())

    def test_live_zh_hans_details_progress_draft_and_explicit_audience_control(self) -> None:
        """Mirrors live Chrome 158 zh-Hans-CN YTCP-UPLOADS-DIALOG: delayed Details mount, hidden/slider progressbars, draft vs receipt, and no audience guessing."""
        class DelayedDetailsZhPage(NodeBackedPage):
            def __init__(self, target_id: str, dom_state: dict[str, Any]) -> None:
                super().__init__(target_id, dom_state)
                self._details_polls = 0

            async def evaluate(self, js: str, *args: Any) -> str:
                if "postFileTransitionReady" in js:
                    self._details_polls += 1
                    if self._details_polls == 2:
                        # Mount realistic zh-Hans-CN Details dialog after async upload transition.
                        self.dom_state["nodes"] = [{
                            "tag": "YTCP-UPLOADS-DIALOG",
                            "innerText": "test 已保存为私享视频 详细信息 视频元素 初步检查 公开范围 视频链接 https://youtu.be/JUmN4yXUIas 文件名 test.mp4 正在检查：6% ... 还剩 5 分钟",
                            "children": [
                                # Hidden 0% progress bar that previously shadowed real upload completion.
                                {"tag": "TP-YT-PAPER-PROGRESS", "attrs": {"role": "progressbar", "value": "0", "hidden": ""}, "style": {"display": "none"}},
                                # Video player volume sliderbar (100%) that must NEVER be read as upload progress.
                                {"tag": "TP-YT-PAPER-SLIDER", "children": [
                                    {"tag": "TP-YT-PAPER-PROGRESS", "id": "sliderBar", "attrs": {"role": "progressbar", "value": "100", "aria-valuenow": "100"}},
                                ]},
                                # Stepper with localized zh-Hans-CN labels and test-id="DETAILS".
                                {"tag": "YTCP-STEPPER", "children": [
                                    {"tag": "BUTTON", "id": "step-badge-0", "attrs": {"test-id": "DETAILS", "active": ""}, "text": "详细信息"},
                                    {"tag": "BUTTON", "id": "step-badge-1", "attrs": {"test-id": "VIDEO_ELEMENTS"}, "text": "视频元素"},
                                    {"tag": "BUTTON", "id": "step-badge-2", "attrs": {"test-id": "CHECKS"}, "text": "初步检查"},
                                    {"tag": "BUTTON", "id": "step-badge-3", "attrs": {"test-id": "REVIEW"}, "text": "公开范围"},
                                ]},
                                # Live upload progress widget: checks 6% text + hidden tooltip "视频上传完毕".
                                {"tag": "YTCP-VIDEO-UPLOAD-PROGRESS", "innerText": "正在检查：6% ... 还剩 5 分钟", "children": [
                                    {"tag": "YTCP-PAPER-TOOLTIP", "id": "uploading-tooltip", "style": {"display": "none"}, "text": "视频上传完毕"},
                                ]},
                                # Title and description contenteditable boxes with Chinese aria-labels.
                                {"tag": "DIV", "id": "textbox", "attrs": {"contenteditable": "true", "role": "textbox", "aria-disabled": "false", "aria-label": "添加一个可描述你视频的标题（输入 @ 可提及某个频道）"}, "text": "test"},
                                {"tag": "DIV", "id": "textbox", "attrs": {"contenteditable": "true", "role": "textbox", "aria-disabled": "false", "aria-label": "向观看者介绍你的视频（输入 @ 可提及频道）"}, "text": "Default description", "innerText": "First line\nSecond line"},
                                # Audience radios: BOTH initially unchecked (unset)!
                                {"tag": "TP-YT-PAPER-RADIO-BUTTON", "attrs": {"name": "VIDEO_MADE_FOR_KIDS_MFK", "role": "radio", "aria-checked": "false"}},
                                {"tag": "TP-YT-PAPER-RADIO-BUTTON", "attrs": {"name": "VIDEO_MADE_FOR_KIDS_NOT_MFK", "role": "radio", "aria-checked": "false"}},
                                # Scoped draft video link inside dialog.
                                {"tag": "A", "id": "video-link", "attrs": {"href": "https://youtu.be/JUmN4yXUIas"}, "text": "https://youtu.be/JUmN4yXUIas"},
                            ],
                        }]
                return await super().evaluate(js, *args)

        picker_dom = {
            "url": "https://studio.youtube.com/channel/UCqBh95liOH35EUQNGeE6nQQ/videos/upload?d=ud",
            "ytcfgChannelId": "UCqBh95liOH35EUQNGeE6nQQ",
            "nodes": [{
                "tag": "YTCP-UPLOADS-DIALOG",
                "children": [{"tag": "INPUT", "attrs": {"type": "file", "name": "Filedata"}}],
            }],
        }
        factory = FakeBrowserSessionFactory(lambda url, idx: DelayedDetailsZhPage(f"target_{idx}", picker_dom))
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=3,
            details_poll_interval=0.0,
            details_max_polls=5,
        )

        async def scenario():
            attached = await rt.attach({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
            })
            tab_id = attached["tab_id"]

            # 1) select_video_file waits for Details mount and immediately sees localized progress, draft ID, and unset audience.
            obs_after_file = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "select_video_file", "path": "/home/qlan/Downloads/test.mp4"},
            )
            self.assertEqual(obs_after_file["wizard_step"], "details")
            self.assertEqual(obs_after_file["draft_video_id"], "JUmN4yXUIas")
            self.assertEqual(obs_after_file["upload_percent"], 100)
            self.assertFalse(obs_after_file["receipt_confirmed"])
            self.assertIsNone(obs_after_file["confirmed_video_id"])
            self.assertTrue(obs_after_file["audience_required"])
            self.assertIsNone(obs_after_file["displayed_audience"])

            # 2) query_status on open wizard MUST report publish_state="draft" (never "saved")!
            live_st = await rt.query_status({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
                "tab_id": tab_id,
                "video_id": "JUmN4yXUIas",
            })
            self.assertEqual(live_st["publish_state"], "draft")
            self.assertEqual(live_st["upload_percent"], 100)

            # 3) fill_basic_details with audience=None fills title/description and MUST NOT guess NOT_MFK!
            obs_no_aud = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "fill_basic_details", "title": "中文标题", "description": "中文简介", "audience": None},
            )
            self.assertTrue(obs_no_aud["audience_required"])
            self.assertIsNone(obs_no_aud["displayed_audience"])

            # 4) fill_basic_details with explicit audience="not_made_for_kids" selects ONLY that radio,
            #    and explicit audience="made_for_kids" selects VIDEO_MADE_FOR_KIDS_MFK.
            obs_with_aud = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "fill_basic_details", "title": "中文标题", "description": "中文简介", "audience": "not_made_for_kids"},
            )
            self.assertEqual(obs_with_aud["displayed_audience"], "not_made_for_kids")
            obs_mfk = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "fill_basic_details", "title": "中文标题", "description": "中文简介", "audience": "made_for_kids"},
            )
            self.assertEqual(obs_mfk["displayed_audience"], "made_for_kids")

            page = factory.created_sessions[0].pages[0]
            await rt.execute_action(tab_id, "UCqBh95liOH35EUQNGeE6nQQ", {"kind": "fill_basic_details"})
            fields = [node["innerText"] for node in page.dom_state["nodes"][0]["children"] if node["id"] == "textbox"]
            self.assertEqual(fields, ["test 中文标题", "First line\nSecond line\n\n中文简介"])

            with self.assertRaisesRegex(RuntimeError, "title exceeds"):
                await rt.execute_action(
                    tab_id, "UCqBh95liOH35EUQNGeE6nQQ",
                    {"kind": "fill_basic_details", "title": "A" * 100, "description": "Do not append"},
                )
            fields = [node["innerText"] for node in page.dom_state["nodes"][0]["children"] if node["id"] == "textbox"]
            self.assertEqual(fields, ["test 中文标题", "First line\nSecond line\n\n中文简介"])

            # 5) Visible zh-Hans-CN post-submit share dialog confirms receipt with video ID.
            page.dom_state["nodes"].append({
                "tag": "YTCP-VIDEO-SHARE-DIALOG",
                "innerText": "视频已保存 你的视频已设为私享",
                "children": [{"tag": "A", "attrs": {"href": "https://youtu.be/JUmN4yXUIas"}}],
            })
            obs_rcpt = await rt.inspect_state(tab_id)
            self.assertTrue(obs_rcpt["receipt_confirmed"])
            self.assertEqual(obs_rcpt["confirmed_video_id"], "JUmN4yXUIas")

            await rt.detach()

        self._run(scenario())

    def test_reopen_draft_by_exact_row_video_obj_id_and_switch_from_visibility_to_details(self) -> None:
        """Mirrors live Chrome 158: closed stale YTCP-UPLOADS-DIALOG, row.video.videoId='JUmN4yXUIas', hidden 0x0 buttons, reopen onto REVIEW step, switch to DETAILS."""
        dom = {
            "url": "https://studio.youtube.com/channel/UCqBh95liOH35EUQNGeE6nQQ/videos/upload",
            "ytcfgChannelId": "UCqBh95liOH35EUQNGeE6nQQ",
            "nodes": [
                # Stale closed YTCP-UPLOADS-DIALOG (outer flex 1373x0, inner tp-yt-paper-dialog hidden 0x0).
                {"tag": "YTCP-UPLOADS-DIALOG", "rect": {"w": 1373, "h": 0}, "children": [
                    {"tag": "TP-YT-PAPER-DIALOG", "id": "dialog", "style": {"display": "none"}, "rect": {"w": 0, "h": 0}, "children": [
                        {"tag": "YTCP-STEPPER", "children": [
                            {"tag": "BUTTON", "id": "step-badge-0", "attrs": {"test-id": "DETAILS", "data-on-click": "switch_to_details"}, "text": "详细信息"},
                            {"tag": "BUTTON", "id": "step-badge-3", "attrs": {"test-id": "REVIEW", "active": ""}, "text": "公开范围"},
                        ]},
                        {"tag": "A", "id": "video-link", "attrs": {"href": "https://youtu.be/JUmN4yXUIas"}},
                    ]},
                ]},
                # Unrelated row MUST NOT be matched.
                {"tag": "YTCP-VIDEO-ROW", "video": {"videoId": "ICN3cn6SvJI"}, "children": [
                    {"tag": "A", "id": "video-title", "text": "test"},
                    {"tag": "YTCP-BUTTON", "classes": ["edit-draft-button"], "text": "编辑草稿", "rect": {"w": 88, "h": 36}},
                ]},
                # Exact JUmN4yXUIas draft row (no data-video-id, no link — ONLY row.video.videoId!).
                {"tag": "YTCP-VIDEO-ROW", "video": {"videoId": "JUmN4yXUIas"}, "children": [
                    {"tag": "A", "id": "video-title", "text": "test"},
                    {"tag": "YTCP-BUTTON", "classes": ["resume-upload-button"], "text": "继续上传", "rect": {"w": 0, "h": 0}},
                    {"tag": "YTCP-BUTTON", "classes": ["edit-draft-button"], "attrs": {"data-on-click": "reopen_draft_on_review"}, "text": "编辑草稿", "rect": {"w": 88, "h": 36}},
                ]},
            ],
        }
        factory = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", dom))
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=4,
            details_poll_interval=0.0,
            details_max_polls=4,
        )

        async def scenario():
            attached = await rt.attach({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
            })
            tab_id = attached["tab_id"]

            # 1) Stale closed dialog MUST NOT report draft_video_id.
            obs0 = await rt.inspect_state(tab_id)
            self.assertIsNone(obs0["draft_video_id"])

            # 2) Non-existent video ID MUST fail closed (never match by title!).
            with self.assertRaisesRegex(RuntimeError, "exact draft row"):
                await rt.execute_action(
                    tab_id,
                    "UCqBh95liOH35EUQNGeE6nQQ",
                    {"kind": "reopen_draft", "video_id": "NO_SUCH_VID"},
                )

            # 3) Exact ID JUmN4yXUIas reopens dialog directly on REVIEW (visibility) step!
            obs_reopened = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "reopen_draft", "video_id": "JUmN4yXUIas"},
            )
            self.assertEqual(obs_reopened["draft_video_id"], "JUmN4yXUIas")
            self.assertEqual(obs_reopened["wizard_step"], "visibility")

            # 4) fill_basic_details automatically clicks DETAILS stepper tab, mounts textboxes, and applies audience!
            obs_filled = await rt.execute_action(
                tab_id,
                "UCqBh95liOH35EUQNGeE6nQQ",
                {"kind": "fill_basic_details", "title": "test", "description": "", "audience": "not_made_for_kids"},
            )
            self.assertEqual(obs_filled["wizard_step"], "details")
            self.assertEqual(obs_filled["displayed_audience"], "not_made_for_kids")

            await rt.detach()

        self._run(scenario())

    def test_bounded_stepper_transition_and_delayed_private_save_receipt_and_row_status(self) -> None:
        """Verifies bounded async stepper transition, in-flight private Save wait, and exact-ID channel-row saved vs draft verification."""
        class DelayedTransitionAndSavePage(NodeBackedPage):
            def __init__(self, target_id: str, dom_state: dict[str, Any]) -> None:
                super().__init__(target_id, dom_state)
                self._step_polls = 0
                self._save_polls = 0
                self._next_clicked = False
                self._done_clicked = False

            async def evaluate(self, js: str, *args: Any) -> str:
                if "#next-button" in js:
                    self._next_clicked = True
                if "#done-button" in js:
                    self._done_clicked = True
                if "receiptDialog" in js:
                    if self._next_clicked and not self._done_clicked:
                        self._step_polls += 1
                        if self._step_polls == 3:
                            # Transition stepper from CHECKS -> REVIEW on poll 3.
                            stepper = self.dom_state["nodes"][0]["children"][0]["children"][0]["children"]
                            stepper[0]["attrs"].pop("active", None)
                            stepper[1]["attrs"]["active"] = ""
                    if self._done_clicked:
                        self._save_polls += 1
                        if self._save_polls == 3:
                            # Close upload dialog (aria-hidden=true) and flip JUmN4yXUIas row from 草稿 -> 私享.
                            inner_dlg = self.dom_state["nodes"][0]["children"][0]
                            inner_dlg["attrs"]["aria-hidden"] = "true"
                            row = self.dom_state["nodes"][1]
                            row["innerText"] = "0:09 test 添加说明 — 私享 2026年11月28日 上传 0 0"
                            row["children"][1]["text"] = "私享"
                return await super().evaluate(js, *args)

        dom = {
            "url": "https://studio.youtube.com/channel/UCqBh95liOH35EUQNGeE6nQQ/videos/upload",
            "ytcfgChannelId": "UCqBh95liOH35EUQNGeE6nQQ",
            "nodes": [
                {"tag": "YTCP-UPLOADS-DIALOG", "rect": {"w": 1373, "h": 0}, "children": [
                    {"tag": "TP-YT-PAPER-DIALOG", "id": "dialog", "rect": {"w": 960, "h": 689}, "children": [
                        {"tag": "YTCP-STEPPER", "children": [
                            {"tag": "BUTTON", "id": "step-badge-2", "attrs": {"test-id": "CHECKS", "active": ""}, "text": "初步检查"},
                            {"tag": "BUTTON", "id": "step-badge-3", "attrs": {"test-id": "REVIEW"}, "text": "公开范围"},
                        ]},
                        {"tag": "A", "id": "video-link", "attrs": {"href": "https://youtu.be/JUmN4yXUIas"}},
                        {"tag": "YTCP-BUTTON", "id": "next-button", "text": "继续"},
                        {"tag": "TP-YT-PAPER-RADIO-BUTTON", "attrs": {"name": "PRIVATE"}, "checked": True},
                        {"tag": "YTCP-BUTTON", "id": "done-button", "text": "保存"},
                    ]},
                ]},
                # Exact JUmN4yXUIas row starting as 草稿, then flipping to 私享 via .label-span after Save settles.
                {"tag": "YTCP-VIDEO-ROW", "video": {"videoId": "JUmN4yXUIas"}, "innerText": "0:09 test 添加说明 — 草稿 编辑草稿", "children": [
                    {"tag": "A", "id": "video-title", "text": "test"},
                    {"tag": "SPAN", "classes": ["label-span"], "text": "草稿"},
                ]},
            ],
        }
        factory = FakeBrowserSessionFactory(lambda url, idx: DelayedTransitionAndSavePage(f"target_{idx}", dom))
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=6,
            details_poll_interval=0.0,
            details_max_polls=6,
        )

        async def scenario():
            attached = await rt.attach({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
            })
            tab_id = attached["tab_id"]

            # 1) advance_wizard_step waits across delayed polls until stepper transitions checks -> visibility.
            obs_step = await rt.execute_action(tab_id, "UCqBh95liOH35EUQNGeE6nQQ", {"kind": "advance_wizard_step"})
            self.assertEqual(obs_step["wizard_step"], "visibility")

            # Switching to another draft on the same channel must block metadata and Save.
            for action in [
                {"kind": "fill_basic_details", "title": "Must not change"},
                {"kind": "submit_save_or_schedule", "visibility": "private"},
            ]:
                with self.assertRaisesRegex(RuntimeError, "active Studio draft does not match"):
                    await rt.execute_action(
                        tab_id, "UCqBh95liOH35EUQNGeE6nQQ", action, "different_draft_id"
                    )

            # 2) submit_save_or_schedule waits while Save is in flight until dialog closes cleanly.
            obs_save = await rt.execute_action(tab_id, "UCqBh95liOH35EUQNGeE6nQQ", {
                "kind": "submit_save_or_schedule", "visibility": "private",
            })
            self.assertIsNone(obs_save["wizard_step"])
            self.assertIsNone(obs_save["draft_video_id"])

            # 3) check_evidence confirms exact-ID JUmN4yXUIas is saved (私享, NOT 草稿)!
            ev = await rt.check_evidence({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
                "tab_id": tab_id,
                "draft_video_id": "JUmN4yXUIas",
                "task_token": "tok_1",
                "video_filename": "test.mp4",
                "title": "test",
            })
            self.assertTrue(ev["task_linked"])
            self.assertTrue(ev["submission_confirmed"])
            self.assertEqual(ev["video_id"], "JUmN4yXUIas")

            # 4) query_status on the same content-list tab verifies private + saved (NOT draft)!
            st = await rt.query_status({
                "cdp_url": "ws://127.0.0.1:9222/devtools/browser/test-uuid",
                "channel_id": "UCqBh95liOH35EUQNGeE6nQQ",
                "tab_id": tab_id,
                "video_id": "JUmN4yXUIas",
            })
            self.assertTrue(st["live_verified"])
            self.assertEqual(st["video_id"], "JUmN4yXUIas")
            self.assertEqual(st["visibility"], "private")
            self.assertEqual(st["publish_state"], "saved")

            await rt.detach()

        self._run(scenario())

    def test_check_evidence_and_query_status_are_honest_and_fail_closed(self) -> None:
        class DelayedPage(NodeBackedPage):
            remaining_blank_polls = 2

            async def evaluate(self, js: str, *args: Any) -> str:
                if self.remaining_blank_polls:
                    self.remaining_blank_polls -= 1
                    if self.remaining_blank_polls == 1:
                        raise json.JSONDecodeError("navigation replaced the page context", "", 0)
                    return json.dumps({"url": "about:blank", "active_channel_id": None, "rows": []})
                return await super().evaluate(js, *args)

        def make_page(url: str, idx: int) -> NodeBackedPage:
            if idx == 1:
                # Original tab has no video ID (lost before receipt).
                return NodeBackedPage("tab_orig", {
                    "url": "https://studio.youtube.com/channel/UC_EV_1/videos/upload",
                    "ytcfgChannelId": "UC_EV_1",
                    "nodes": [],
                })
            if idx == 2:
                # Channel video list with ONLY a title match (no draft_video_id / task_token linkage).
                return DelayedPage("tab_list_title_only", {
                    "url": "https://studio.youtube.com/channel/UC_EV_1/videos/upload",
                    "ytcfgChannelId": "UC_EV_1",
                    "nodes": [{
                        "tag": "YTCP-VIDEO-ROW",
                        "attrs": {"data-video-id": "vid_unrelated_9"},
                        "children": [
                            {"tag": "A", "id": "video-title", "text": "Same Title"},
                            {"tag": "SPAN", "classes": ["visibility-label"], "text": "Private"},
                        ],
                    }],
                })
            if idx == 3:
                # Channel video list gated by sign-in -> MUST NOT claim channel_list_checked=True!
                return NodeBackedPage("tab_list_signin", {
                    "url": "https://accounts.google.com/ServiceLogin",
                    "title": "Sign in - Google Accounts",
                    "nodes": [],
                })
            if idx == 5:
                return DelayedPage("tab_status_ready", {
                    "url": url,
                    "ytcfgChannelId": "UC_EV_1",
                    "nodes": [
                        {"tag": "SPAN", "id": "visibility-text", "text": "不公开"},
                        {"tag": "SPAN", "classes": ["publish-status"], "text": "saved"},
                    ],
                })
            # Status page with missing video evidence -> MUST NOT infer processing="processing" or publish="saved"!
            return NodeBackedPage("tab_status_empty", {
                "url": "https://studio.youtube.com/channel/UC_EV_1/videos",
                "ytcfgChannelId": "UC_EV_1",
                "nodes": [],
            })

        factory = FakeBrowserSessionFactory(make_page)
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory, details_poll_interval=0, details_max_polls=4
        )

        async def scenario():
            await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_EV_1"})

            # 1) Title-only match actually checks channel list and sets title_match_only=True, task_linked=False.
            ev1 = await rt.check_evidence({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_EV_1",
                "tab_id": "tab_orig",
                "draft_video_id": "vid_draft_expected",
                "task_token": "st_tok_1",
                "video_filename": "clip.mp4",
                "title": "Same Title",
            })
            self.assertTrue(ev1["original_tab_checked"])
            self.assertTrue(ev1["channel_list_checked"])
            self.assertTrue(ev1["title_match_only"])
            self.assertFalse(ev1["task_linked"])

            # 2) Sign-in gated channel list MUST report channel_list_checked=False!
            ev2 = await rt.check_evidence({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_EV_1",
                "tab_id": "tab_orig",
                "draft_video_id": "vid_draft_expected",
                "task_token": "st_tok_1",
                "video_filename": "clip.mp4",
                "title": "Same Title",
            })
            self.assertFalse(ev2["channel_list_checked"])
            self.assertFalse(ev2["task_linked"])

            # 3) query_status on page without video evidence fails closed (live_verified=False, None states).
            st = await rt.query_status({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_EV_1",
                "tab_id": None,
                "video_id": "vid_missing_1",
            })
            self.assertFalse(st["live_verified"])
            self.assertIsNone(st["processing_state"])
            self.assertIsNone(st["publish_state"])

            with self.assertRaisesRegex(ValueError, "invalid Studio video ID"):
                await rt.query_status({
                    "cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_EV_1",
                    "video_id": "vid/other?x=1",
                })
            ready = await rt.query_status({
                "cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_EV_1",
                "video_id": "vid_unlisted",
            })
            self.assertTrue(ready["live_verified"])
            self.assertEqual(ready["visibility"], "unlisted")
            self.assertIsNone(ready["tab_id"])
            session = factory.created_sessions[0]
            self.assertEqual(
                [page._target_id for page in session.closed_pages],
                ["tab_status_empty", "tab_status_ready"],
            )
            self.assertIn("tab_orig", [page._target_id for page in session.pages])

            async def fail_observation(*args):
                raise RuntimeError("observation failed")

            rt._wait_for_observation = fail_observation
            with self.assertRaisesRegex(RuntimeError, "observation failed"):
                await rt.query_status({
                    "cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_EV_1",
                    "tab_id": "closed_tab", "video_id": "vid_unlisted",
                })
            self.assertEqual(len(session.closed_pages), 3)
            self.assertIn("tab_orig", [page._target_id for page in session.pages])

            await rt.detach()

        self._run(scenario())

    def test_parse_studio_schedule_supports_cjk_and_fails_closed(self) -> None:
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339(
                "2026年12月1日", "下午3:30", "(GMT+08:00) 中国标准时间"
            ),
            "2026-12-01T15:30:00+08:00",
        )
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339(
                "2026/01/05", "上午9:05", "UTC+08:00"
            ),
            "2026-01-05T09:05:00+08:00",
        )
        self.assertEqual(
            studio_runtime.parse_studio_schedule_to_rfc3339(
                "2026年6月10日", "凌晨12:15", "GMT+08:00"
            ),
            "2026-06-10T00:15:00+08:00",
        )
        # Missing explicit offset or unparseable components must still fail closed.
        self.assertIsNone(
            studio_runtime.parse_studio_schedule_to_rfc3339("2026年12月1日", "下午3:30", "本地时间")
        )
        self.assertIsNone(
            studio_runtime.parse_studio_schedule_to_rfc3339("2026年13月99日", "下午3:30", "GMT+08:00")
        )

    def test_async_monetization_ad_suitability_and_schedule_waits(self) -> None:
        """Exercises real bridge JS against async dropdown-first monetization, mid-roll modal,
        delayed ad-suitability rating enable, and delayed schedule picker expansion."""
        state = {
            "mon_dropdown_open": 0,
            "mon_done": False,
            "mon_on_selected": False,
            "midroll_ineligible": False,
            "midroll_modal_ticks": 0,
            "midrolls": [],
            "midroll_input": "",
            "midrolls_saved": False,
            "automatic_slots": False,
            "auto_only_probe": 0,
            "auto_only_clicks": 0,
            "verify_saved": False,
            "midroll_back_clicks": 0,
            "ad_none_checked": False,
            "ad_submit_ticks": 0,
            "ad_submitted": False,
            "sched_expanded_ticks": 0,
            "sched_date": "",
            "sched_time": "",
            "sched_tz": "UTC+08:00",
            "step": "monetization",
        }

        class AsyncStepPage:
            def __init__(self) -> None:
                self._target_id = "tab_async_mon"
                self._session_id = None

            async def get_url(self) -> str:
                return "https://studio.youtube.com/channel/UC_ASYNC_MON/videos/upload"

            async def evaluate(self, js: str, *args: Any) -> str:
                # Advance delayed async mounts on each poll tick.
                if state["auto_only_probe"] and "const clicked = enable" in js:
                    state["auto_only_probe"] += 1
                if state["mon_dropdown_open"] > 0:
                    state["mon_dropdown_open"] += 1
                if state["midroll_modal_ticks"] > 0:
                    state["midroll_modal_ticks"] += 1
                if state["ad_none_checked"]:
                    state["ad_submit_ticks"] += 1
                if state["sched_expanded_ticks"] > 0:
                    state["sched_expanded_ticks"] += 1

                # Build realistic DOM spec for current tick and run REAL JS in node.
                step_attr = {
                    "monetization": "MONETIZATION",
                    "ad_suitability": "CONTENT_RATINGS",
                    "visibility": "REVIEW",
                }[state["step"]]
                children: list[dict[str, Any]] = [
                    {"tag": "YTCP-STEPPER", "children": [
                        {"tag": "BUTTON", "classes": ["step"], "attrs": {"test-id": "MONETIZATION", "state": "active" if step_attr == "MONETIZATION" else "complete"}},
                        {"tag": "BUTTON", "classes": ["step"], "attrs": {"test-id": "CONTENT_RATINGS", "state": "active" if step_attr == "CONTENT_RATINGS" else "incomplete"}},
                        {"tag": "BUTTON", "classes": ["step"], "attrs": {"test-id": "REVIEW", "state": "active" if step_attr == "REVIEW" else "incomplete"}},
                    ]},
                    {"tag": "A", "attrs": {"href": "https://youtu.be/vid_async_mon_1"}, "text": "https://youtu.be/vid_async_mon_1"},
                ]
                if state["step"] == "monetization":
                    children.append({
                        "tag": "YTCP-VIDEO-MONETIZATION",
                        "children": [{
                            "tag": "YTCP-ICON-BUTTON",
                            "attrs": {"role": "button", "aria-label": "修改视频创收状态", "data-on-click": "open_mon_dd"},
                        }],
                    })
                    if state["mon_dropdown_open"] >= 3:
                        children.extend([
                            {"tag": "TP-YT-PAPER-RADIO-BUTTON", "checked": state["mon_on_selected"], "attrs": {"name": "ON", "role": "radio", "data-on-click": "select_mon_on"}, "text": "On"},
                            {"tag": "BUTTON", "attrs": {"aria-label": "Done", "data-on-click": "mon_done"}, "text": "Done"},
                        ])
                    if state["mon_done"]:
                        children.append({
                            "tag": "YTCP-BUTTON",
                            "id": "manage-midrolls-button",
                            "attrs": {"data-on-click": "open_midrolls"},
                            "text": "Manage mid-rolls",
                        })
                    if state["auto_only_probe"] >= 3:
                        children.append({
                            "tag": "YTCP-CHECKBOX-LIT", "id": "auto-midrolls-checkbox",
                            "checked": bool(state["auto_only_clicks"]),
                            "attrs": {"data-on-click": "enable_auto_only"},
                        })
                    if state["midroll_ineligible"]:
                        children.append({
                            "tag": "DIV",
                            "text": "只有时长超过 8 分钟的视频才能插播广告。",
                        })
                    if state["midroll_modal_ticks"] >= 2 and not state["midrolls_saved"]:
                        children.append({
                            "tag": "DIV", "attrs": {"role": "dialog", "aria-label": "Mid-roll ad slots"},
                            "children": [
                                {"tag": "DIV", "classes": ["ad-break-row"], "text": "广告位（自动）",
                                 "children": [{"tag": "INPUT", "value": "4:29:05"}]},
                                *({"tag": "DIV", "classes": ["ad-break-row"], "text": "广告位（手动）",
                                   "children": [{"tag": "INPUT", "value": slot[3:-2] + "01"}]}
                                  for slot in state["midrolls"]),
                                {"tag": "INPUT", "id": "timeline", "value": state["midroll_input"]},
                                {"tag": "YTCP-CHECKBOX-LIT", "checked": state["automatic_slots"],
                                 "attrs": {"role": "checkbox", "aria-label": "Automatic ad slots", "data-on-click": "enable_auto"}},
                                {"tag": "BUTTON", "attrs": {"data-on-click": "record_midroll"}, "text": "Insert ad slot"},
                                {"tag": "BUTTON", "attrs": {"data-on-click": "save_midrolls",
                                 "aria-disabled": "false" if not state["verify_saved"] and state["automatic_slots"] and len(state["midrolls"]) == 4 else "true"},
                                 "text": "Continue"},
                                {"tag": "BUTTON", "attrs": {"data-on-click": "midroll_back"}, "text": "Back"},
                            ],
                        })
                elif state["step"] == "ad_suitability":
                    submit_attrs: dict[str, str] = {"data-on-click": "submit_ad"}
                    if state["ad_submit_ticks"] < 2:
                        submit_attrs["aria-disabled"] = "true"
                    children.extend([
                        {"tag": "YTCP-CHECKBOX-LIT", "text": "以上都没有", "children": [
                            {"tag": "DIV", "checked": state["ad_none_checked"], "attrs": {
                                "role": "checkbox", "aria-label": "以上都没有", "data-on-click": "check_ad_none",
                            }},
                        ]},
                        ({"tag": "DIV", "text": "Safe for ads"} if state["ad_submitted"] else
                         {"tag": "BUTTON", "attrs": submit_attrs, "text": "Submit rating"}),
                    ])
                elif state["step"] == "visibility":
                    children.append({
                        "tag": "TP-YT-PAPER-RADIO-BUTTON",
                        "id": "schedule-radio-button",
                        "checked": state["sched_expanded_ticks"] > 0,
                        "attrs": {"name": "SCHEDULE", "data-on-click": "expand_sched"},
                    })
                    if state["sched_expanded_ticks"] >= 2:
                        children.extend([
                            {"tag": "DIV", "id": "datepicker-trigger", "children": [{"tag": "INPUT", "attrs": {"aria-label": "日期"}, "value": state["sched_date"]}]},
                            {"tag": "DIV", "id": "time-of-day-trigger", "children": [{"tag": "INPUT", "attrs": {"aria-label": "时间"}, "value": state["sched_time"]}]},
                            {"tag": "SELECT", "id": "timezone-select-button", "attrs": {"aria-label": "时区"}, "value": state["sched_tz"]},
                        ])

                doc = {
                    "url": "https://studio.youtube.com/channel/UC_ASYNC_MON/videos/upload",
                    "ytcfgChannelId": "UC_ASYNC_MON",
                    "nodes": [{"tag": "YTCP-UPLOADS-DIALOG", "children": children}],
                }
                # Augment NODE_DOM_RUNNER with click hooks via tiny wrapper.
                runner = NODE_DOM_RUNNER.replace(
                    "if (this.attrs['data-on-click'] === 'switch_to_details') {",
                    """if (this.attrs['data-on-click'] === 'open_mon_dd') { global.__events.push('open_mon_dd'); }
                    if (this.attrs['data-on-click'] === 'select_mon_on') { global.__events.push('select_mon_on'); }
                    if (this.attrs['data-on-click'] === 'mon_done') { global.__events.push('mon_done'); }
                    if (this.attrs['data-on-click'] === 'open_midrolls') { global.__events.push('open_midrolls'); }
                    if (this.attrs['data-on-click'] === 'save_midrolls') { global.__events.push('save_midrolls'); }
                    if (this.attrs['data-on-click'] === 'enable_auto') { global.__events.push('enable_auto'); }
                    if (this.attrs['data-on-click'] === 'enable_auto_only') { global.__events.push('enable_auto_only'); }
                    if (this.attrs['data-on-click'] === 'midroll_back') { global.__events.push('midroll_back'); }
                    if (this.attrs['data-on-click'] === 'record_midroll') { global.__events.push('record_semantic_midroll'); }
                    if (this.attrs['data-on-click'] === 'check_ad_none') { global.__events.push('check_ad_none'); }
                    if (this.attrs['data-on-click'] === 'submit_ad') { global.__events.push('submit_ad'); }
                    if (this.attrs['data-on-click'] === 'expand_sched') { global.__events.push('expand_sched'); }
                    if (this.attrs['data-on-click'] === 'switch_to_details') {""",
                ).replace(
                    "const midrollsRecorded = [];",
                    "const midrollsRecorded = []; global.__events = [];",
                ).replace(
                    "midrollsRecorded,",
                    "midrollsRecorded, events: global.__events, midrollInput: (document.querySelector('#timeline') || {}).value || '', schedDate: (document.querySelector('#datepicker-trigger input') || {}).value || '', schedTime: (document.querySelector('#time-of-day-trigger input') || {}).value || '', schedTz: (document.querySelector('#timezone-select-button') || {}).value || '',",
                )
                proc = subprocess.run(
                    ["node", "-e", runner],
                    input=json.dumps({"dom": doc, "js": js, "args": list(args)}),
                    text=True,
                    capture_output=True,
                    check=True,
                )
                out = json.loads(proc.stdout)
                for ev in out.get("events", []):
                    if ev == "open_mon_dd" and state["mon_dropdown_open"] == 0:
                        state["mon_dropdown_open"] = 1
                    elif ev == "select_mon_on":
                        state["mon_on_selected"] = True
                    elif ev == "mon_done":
                        state["mon_done"] = True
                    elif ev == "open_midrolls" and state["midroll_modal_ticks"] == 0:
                        state["midroll_modal_ticks"] = 1
                        if state["verify_saved"]:
                            state["midrolls_saved"] = False
                    elif ev == "save_midrolls":
                        state["midrolls_saved"] = True
                    elif ev == "enable_auto":
                        state["automatic_slots"] = True
                    elif ev == "enable_auto_only":
                        state["auto_only_clicks"] += 1
                    elif ev == "midroll_back":
                        state["midroll_back_clicks"] += 1
                        state["midroll_modal_ticks"] = 0
                        state["midrolls_saved"] = True
                    elif ev == "record_semantic_midroll":
                        state["midrolls"].append(out["midrollInput"])
                    elif ev == "check_ad_none":
                        state["ad_none_checked"] = True
                    elif ev == "submit_ad":
                        state["ad_submitted"] = True
                    elif ev == "expand_sched" and state["sched_expanded_ticks"] == 0:
                        state["sched_expanded_ticks"] = 1
                state["midroll_input"] = out["midrollInput"]
                if out.get("midrollsRecorded"):
                    state["midrolls"].extend(out["midrollsRecorded"])
                if out.get("schedDate"):
                    state["sched_date"] = out["schedDate"]
                if out.get("schedTime"):
                    state["sched_time"] = out["schedTime"]
                if out.get("schedTz"):
                    state["sched_tz"] = out["schedTz"]
                return out["result"]

        factory = FakeBrowserSessionFactory(lambda _url, _idx: AsyncStepPage())
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            details_poll_interval=0.0,
        )

        async def scenario():
            att = await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_ASYNC_MON"})
            tab_id = att["tab_id"]
            await rt.execute_action(
                tab_id,
                "UC_ASYNC_MON",
                {"kind": "configure_monetization", "enable_ads": True, "ad_slots": [0, 180, 360, 540]},
            )
            self.assertTrue(state["mon_done"])
            self.assertTrue(state["midrolls_saved"])
            self.assertTrue(state["automatic_slots"])
            self.assertEqual(state["midrolls"], ["00:00:00:00", "00:03:00:00", "00:06:00:00", "00:09:00:00"])

            state["verify_saved"] = True
            state["midroll_modal_ticks"] = 0
            await rt.execute_action(tab_id, "UC_ASYNC_MON", {
                "kind": "configure_monetization", "enable_ads": True, "ad_slots": [0, 180, 360, 540],
            })
            self.assertEqual(state["midroll_back_clicks"], 2)
            self.assertEqual(len(state["midrolls"]), 4)

            state["auto_only_probe"] = 1
            await rt.execute_action(tab_id, "UC_ASYNC_MON", {
                "kind": "configure_monetization", "enable_ads": True, "ad_slots": [],
            })
            self.assertEqual(state["auto_only_clicks"], 1)

            state["midroll_ineligible"] = True
            state["midroll_modal_ticks"] = 0
            for slots in ([30, 60], []):
                obs = await rt.execute_action(
                    tab_id,
                    "UC_ASYNC_MON",
                    {"kind": "configure_monetization", "enable_ads": True, "ad_slots": slots},
                )
                self.assertTrue(obs["midrolls_skipped"])
                self.assertEqual(state["midroll_modal_ticks"], 0)

            state["step"] = "ad_suitability"
            await rt.execute_action(tab_id, "UC_ASYNC_MON", {"kind": "certify_ad_suitability_none"})
            self.assertTrue(state["ad_none_checked"])
            self.assertTrue(state["ad_submitted"])

            state["step"] = "visibility"
            obs = await rt.execute_action(
                tab_id,
                "UC_ASYNC_MON",
                {
                    "kind": "configure_schedule",
                    "local_date": "2026-12-01",
                    "local_time": "15:30",
                    "offset_minutes": 480,
                },
            )
            self.assertEqual(obs["displayed_schedule_rfc3339"], "2026-12-01T15:30:00+08:00")
            await rt.detach()

        self._run(scenario())

    def test_new_tab_channel_readiness_and_still_processing_dialog_fail_closed(self) -> None:
        """Verifies bounded new-tab channel readiness (never weakening exact channel mismatch)
        and real live Chrome 158 ytcp-uploads-still-processing-dialog positive vs draftStatus fail-closed."""
        if not shutil.which("node"):
            self.skipTest("node is required to execute real bridge JS snippets")

        nav_ticks = {"n": 0}

        class DelayedNewTabPage(NodeBackedPage):
            async def get_url(self) -> str:
                return "about:blank" if nav_ticks["n"] < 2 else self.dom_state["url"]

            async def evaluate(self, js: str, *args: Any) -> str:
                nav_ticks["n"] += 1
                if nav_ticks["n"] < 2:
                    saved_url = self.dom_state["url"]
                    saved_ch = self.dom_state.get("ytcfgChannelId")
                    saved_nodes = self.dom_state.get("nodes")
                    self.dom_state["url"] = "about:blank"
                    self.dom_state["ytcfgChannelId"] = None
                    self.dom_state["nodes"] = []
                    try:
                        return await super().evaluate(js, *args)
                    finally:
                        self.dom_state["url"] = saved_url
                        self.dom_state["ytcfgChannelId"] = saved_ch
                        self.dom_state["nodes"] = saved_nodes
                return await super().evaluate(js, *args)

        still_proc_doc = {
            "url": "https://studio.youtube.com/channel/UC_LIVE_158/videos/upload",
            "ytcfgChannelId": "UC_LIVE_158",
            "nodes": [
                {
                    "tag": "TP-YT-PAPER-PROGRESS",
                    "classes": ["style-scope", "ytcp-uploads-dialog"],
                    "attrs": {"value": "0"},
                    "rect": {"w": 960, "h": 4},
                },
                {
                    "tag": "YTCP-UPLOADS-STILL-PROCESSING-DIALOG",
                    "videoId": "CHnisneggDE",
                    "video": {
                        "channelId": "UC_LIVE_158",
                        "draftStatus": "DRAFT_STATUS_NONE",
                        "visibility": {"userSetVisibility": "VIDEO_USER_SET_VISIBILITY_PRIVATE"},
                    },
                    "innerText": "正在处理视频\n系统仍在处理你私享视频的标清 (SD) 画质。\n检查完毕。未发现任何问题。",
                    "children": [
                        {
                            "tag": "TP-YT-PAPER-DIALOG",
                            "id": "dialog",
                            "attrs": {"aria-modal": "true"},
                            "innerText": "正在处理视频\n系统仍在处理你私享视频的标清 (SD) 画质。",
                        }
                    ],
                },
            ],
        }

        page_holder: list[DelayedNewTabPage] = []

        def make_page(_url: str, _idx: int) -> DelayedNewTabPage:
            p = DelayedNewTabPage("tab_delayed_158", still_proc_doc)
            page_holder.append(p)
            return p

        factory = FakeBrowserSessionFactory(make_page)
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            details_poll_interval=0.0,
        )

        async def scenario():
            att = await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_LIVE_158"})
            self.assertEqual(att["url"], "https://studio.youtube.com/channel/UC_LIVE_158/videos/upload")
            self.assertGreaterEqual(nav_ticks["n"], 2)

            obs = await rt.inspect_state(att["tab_id"])
            self.assertEqual(obs["active_channel_id"], "UC_LIVE_158")
            self.assertTrue(obs["receipt_confirmed"])
            self.assertEqual(obs["confirmed_video_id"], "CHnisneggDE")
            self.assertEqual(obs["upload_percent"], 100)
            self.assertIsNone(obs["dialog_message"])

            live = await rt.query_status({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_LIVE_158",
                "tab_id": att["tab_id"],
                "video_id": "CHnisneggDE",
            })
            self.assertTrue(live["live_verified"])
            self.assertEqual(live["publish_state"], "saved")
            self.assertEqual(live["visibility"], "private")
            self.assertEqual(live["upload_percent"], 100)

            # Fail closed if server explicitly reports draftStatus != DRAFT_STATUS_NONE!
            page_holder[0].dom_state["nodes"][1]["video"]["draftStatus"] = "DRAFT_STATUS_DRAFT"
            obs_draft = await rt.inspect_state(att["tab_id"])
            self.assertFalse(obs_draft["receipt_confirmed"])
            self.assertIsNone(obs_draft["confirmed_video_id"])
            live_draft = await rt.query_status({
                "cdp_url": "http://127.0.0.1:9222",
                "channel_id": "UC_LIVE_158",
                "tab_id": att["tab_id"],
                "video_id": "CHnisneggDE",
            })
            self.assertEqual(live_draft["publish_state"], "draft")
            await rt.detach()

        self._run(scenario())

    def test_timeout_constants_and_blocking_modal_fail_fast_and_dismiss(self) -> None:
        self.assertEqual(studio_runtime.STUDIO_OPERATION_TIMEOUT, 180)
        self.assertEqual(studio_runtime.STUDIO_UI_WAIT_TIMEOUT, 30)
        self.assertEqual(studio_runtime.STUDIO_BRIDGE_TIMEOUT, 210)

        if not shutil.which("node"):
            self.skipTest("node is required to execute real bridge JS snippets")

        modal_dom = {
            "url": "https://studio.youtube.com/channel/UC_MODAL_1/videos/upload",
            "ytcfgChannelId": "UC_MODAL_1",
            "nodes": [
                {
                    "tag": "YTCP-UPLOADS-DIALOG",
                    "children": [
                        {"tag": "INPUT", "attrs": {"type": "file", "name": "Filedata"}},
                    ],
                },
                {
                    "tag": "TP-YT-PAPER-DIALOG",
                    "attrs": {"opened": ""},
                    "innerText": "大功告成\n你已经可以使用此功能。\n请尝试刷新页面。\n知道了",
                    "children": [
                        {
                            "tag": "YTCP-BUTTON",
                            "text": "知道了",
                            "attrs": {"data-on-click": "dismiss_parent_dialog"},
                        },
                    ],
                },
            ],
        }
        factory = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", modal_dom))
        rt = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory,
            wizard_poll_interval=0.0,
            wizard_max_polls=3,
            details_poll_interval=0.0,
            details_max_polls=3,
        )

        async def scenario():
            attached = await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_MODAL_1"})
            tab_id = attached["tab_id"]

            obs = await rt.inspect_state(tab_id)
            self.assertIn("大功告成", obs["dialog_message"])

            # 1) open_upload_wizard MUST fail fast when a blocking modal overlays the picker.
            with self.assertRaisesRegex(RuntimeError, "blocking modal dialog.*大功告成"):
                await rt.execute_action(tab_id, "UC_MODAL_1", {"kind": "open_upload_wizard"})

            # 2) _wait_for_post_file_transition MUST fail fast on blocking modal instead of waiting.
            page = factory.created_sessions[0].pages[0]
            with self.assertRaisesRegex(RuntimeError, "blocking modal dialog.*大功告成"):
                await rt._wait_for_post_file_transition(page)

            # 3) dismiss_dialog clicks "知道了" (and "Got it") button via used_button=True.
            res = await rt._eval_json(page, studio_runtime.WIZARD_DISMISS_DIALOG_JS)
            self.assertTrue(res["ok"])
            self.assertTrue(res["used_button"])
            self.assertEqual(page.dom_state["nodes"][1]["children"][0]["clicks"], 1)

            # Also verify English "Got it" button.
            page.dom_state["nodes"][1] = {
                "tag": "TP-YT-PAPER-DIALOG",
                "attrs": {"aria-modal": "true"},
                "innerText": "You're all set. Try refreshing the page. Got it",
                "children": [
                    {"tag": "BUTTON", "text": "Got it"},
                ],
            }
            res_en = await rt._eval_json(page, studio_runtime.WIZARD_DISMISS_DIALOG_JS)
            self.assertTrue(res_en["ok"])
            self.assertTrue(res_en["used_button"])
            self.assertEqual(page.dom_state["nodes"][1]["children"][0]["clicks"], 1)

            # 4) Remove modal, keep picker stuck without Details transition -> MUST raise RuntimeError on timeout!
            page.dom_state["nodes"].pop(1)
            with self.assertRaisesRegex(RuntimeError, "did not transition to Details"):
                await rt._wait_for_post_file_transition(page)

            # 5) navigate_studio on same URL triggers reload/navigation and waits for hydration.
            reloaded = {"count": 0}

            async def fake_reload():
                reloaded["count"] += 1

            page.reload = fake_reload  # type: ignore[attr-defined]
            nav_obs = await rt.execute_action(
                tab_id,
                "UC_MODAL_1",
                {"kind": "navigate_studio", "url": "https://studio.youtube.com/channel/UC_MODAL_1/videos/upload"},
            )
            self.assertEqual(reloaded["count"], 1)
            self.assertEqual(nav_obs["active_channel_id"], "UC_MODAL_1")

            await rt.detach()

        self._run(scenario())

    def test_submit_confirms_publish_anyway_when_still_checking_modal_appears(self) -> None:
        if not shutil.which("node"):
            self.skipTest("node is required to execute real bridge JS snippets")

        class StillCheckingPage(NodeBackedPage):
            def __init__(self, target_id: str, dom_state: dict[str, Any], modal_spec: dict[str, Any]) -> None:
                super().__init__(target_id, dom_state)
                self._modal_spec = modal_spec
                self._injected = False

            async def evaluate(self, js: str, *args: Any) -> str:
                out = await super().evaluate(js, *args)
                if not self._injected and "done.click()" in js:
                    res = json.loads(out)
                    if res.get("ok"):
                        self._injected = True
                        self.dom_state["nodes"].append(self._modal_spec)
                return out

        for label, modal_spec in [
            (
                "en",
                {
                    "tag": "TP-YT-PAPER-DIALOG",
                    "attrs": {"aria-modal": "true"},
                    "innerText": "We're still checking your content\nWe recommend keeping your content private until checks have been completed.\nPublish anyway\nGo back",
                    "children": [
                        {
                            "tag": "YTCP-BUTTON",
                            "text": "Publish anyway",
                            "attrs": {"data-on-click": "confirm_receipt"},
                        },
                        {
                            "tag": "YTCP-BUTTON",
                            "text": "Go back",
                        },
                    ],
                },
            ),
            (
                "zh",
                {
                    "tag": "TP-YT-PAPER-DIALOG",
                    "attrs": {"opened": ""},
                    "innerText": "我们仍在检查你的内容\n建议你先将视频设为私享，直到检查完成。\n仍然发布\n返回",
                    "children": [
                        {
                            "tag": "YTCP-BUTTON",
                            "text": "仍然发布",
                            "attrs": {"data-on-click": "confirm_receipt"},
                        },
                        {
                            "tag": "YTCP-BUTTON",
                            "text": "返回",
                        },
                    ],
                },
            ),
        ]:
            with self.subTest(locale=label):
                dom = {
                    "url": "https://studio.youtube.com/channel/UC_CHK_1/videos/upload",
                    "ytcfgChannelId": "UC_CHK_1",
                    "confirmVideoId": f"vid_pub_any_{label}",
                    "nodes": [
                        {
                            "tag": "YTCP-UPLOADS-DIALOG",
                            "videoId": f"vid_pub_any_{label}",
                            "children": [
                                {
                                    "tag": "TP-YT-PAPER-RADIO-BUTTON",
                                    "attrs": {"name": "UNLISTED", "role": "radio", "aria-checked": "true"},
                                    "checked": True,
                                },
                                {
                                    "tag": "YTCP-BUTTON",
                                    "id": "done-button",
                                    "text": "Save",
                                },
                            ],
                        }
                    ],
                }
                factory = FakeBrowserSessionFactory(
                    lambda url, idx, d=dom, m=modal_spec: StillCheckingPage(f"target_{idx}", d, m)
                )
                rt = studio_runtime.StudioBridgeRuntime(
                    browser_session_cls=factory,
                    wizard_poll_interval=0.0,
                    wizard_max_polls=3,
                    details_poll_interval=0.0,
                    details_max_polls=5,
                )

                async def scenario():
                    attached = await rt.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_CHK_1"})
                    tab_id = attached["tab_id"]
                    obs = await rt.execute_action(
                        tab_id,
                        "UC_CHK_1",
                        {"kind": "submit_save_or_schedule", "visibility": "unlisted", "schedule_utc": None},
                        expected_video_id=f"vid_pub_any_{label}",
                    )
                    self.assertTrue(obs["receipt_confirmed"])
                    self.assertEqual(obs["confirmed_video_id"], f"vid_pub_any_{label}")
                    page = factory.created_sessions[0].pages[0]
                    modal_btns = page.dom_state["nodes"][1]["children"]
                    self.assertEqual(modal_btns[0]["clicks"], 1)
                    self.assertEqual(modal_btns[1]["clicks"], 0)
                    await rt.detach()

                self._run(scenario())

        # Unrelated modal MUST NOT be clicked by confirm_publish_anyway.js.
        unrelated_dom = {
            "url": "https://studio.youtube.com/channel/UC_CHK_1/videos/upload",
            "ytcfgChannelId": "UC_CHK_1",
            "nodes": [
                {
                    "tag": "TP-YT-PAPER-DIALOG",
                    "attrs": {"aria-modal": "true"},
                    "innerText": "Delete this video permanently?\nPublish anyway",
                    "children": [{"tag": "BUTTON", "text": "Delete"}],
                }
            ],
        }
        # Only dialogs matching the still-checking text AND having Publish/Save anyway button are clicked.
        unrelated_dom["nodes"][0]["innerText"] = "Delete this video permanently?"
        factory_unrel = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", unrelated_dom))
        rt_unrel = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory_unrel, details_poll_interval=0.0)

        async def scenario_unrelated():
            attached = await rt_unrel.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_CHK_1"})
            page = factory_unrel.created_sessions[0].pages[0]
            res = await rt_unrel._eval_json(page, studio_runtime.PUBLICATION_CONFIRM_PUBLISH_ANYWAY_JS)
            self.assertTrue(res["ok"])
            self.assertFalse(res["clicked"])
            self.assertEqual(page.dom_state["nodes"][0]["children"][0]["clicks"], 0)
            await rt_unrel.detach()

        self._run(scenario_unrelated())

    def test_scheduled_submit_acknowledges_still_checking_notice(self) -> None:
        dom = {
            "url": "https://studio.youtube.com/channel/UC_CHK_1/videos/upload",
            "ytcfgChannelId": "UC_CHK_1",
            "nodes": [{
                "tag": "TP-YT-PAPER-DIALOG",
                "attrs": {"aria-modal": "true"},
                "innerText": "We’re still checking your content\nCome back before your video is published on Dec 17, 2026.\nGot it",
                "children": [{"tag": "YTCP-BUTTON", "id": "primary-action-button", "text": "Got it"}],
            }],
        }
        factory = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", dom))
        runtime = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory)

        async def scenario():
            await runtime.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_CHK_1"})
            page = factory.created_sessions[0].pages[0]
            script = studio_runtime.PUBLICATION_CONFIRM_PUBLISH_ANYWAY_JS
            self.assertFalse((await runtime._eval_json(page, script, False))["clicked"])
            self.assertTrue((await runtime._eval_json(page, script, True))["clicked"])
            self.assertEqual(page.dom_state["nodes"][0]["children"][0]["clicks"], 1)
            notice = page.dom_state["nodes"][0]
            notice["innerText"] = "我们仍在检查你的内容\n请在你的视频于 2026年12月17日发布之前保持关注，以便确保没有任何问题。\n知道了"
            notice["children"][0]["text"] = "知道了"
            self.assertTrue((await runtime._eval_json(page, script, True))["clicked"])
            self.assertEqual(page.dom_state["nodes"][0]["children"][0]["clicks"], 2)
            await runtime.detach()

        self._run(scenario())

    def test_submit_timeout_budget_reload_waits_for_new_doc_and_dismiss_restricts_ok(self) -> None:
        if not shutil.which("node"):
            self.skipTest("node is required to execute real bridge JS snippets")

        # 1) submit_save_or_schedule passes short STUDIO_UI_WAIT_TIMEOUT (30s) pre-submit
        #    and reserved receipt budget (150s) post-submit.
        submit_dom = {
            "url": "https://studio.youtube.com/channel/UC_BUD_1/videos/upload",
            "ytcfgChannelId": "UC_BUD_1",
            "confirmVideoId": "vid_budget_1",
            "nodes": [
                {
                    "tag": "YTCP-UPLOADS-DIALOG",
                    "videoId": "vid_budget_1",
                    "children": [
                        {
                            "tag": "TP-YT-PAPER-RADIO-BUTTON",
                            "attrs": {"name": "PRIVATE", "role": "radio", "aria-checked": "true"},
                            "checked": True,
                        },
                        {
                            "tag": "YTCP-BUTTON",
                            "id": "done-button",
                            "text": "Save",
                            "attrs": {"data-on-click": "confirm_receipt"},
                        },
                    ],
                }
            ],
        }
        factory_budget = FakeBrowserSessionFactory(lambda url, idx: NodeBackedPage(f"target_{idx}", submit_dom))
        rt_budget = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory_budget,
            wizard_poll_interval=0.0,
            details_poll_interval=0.0,
            details_max_polls=5,
        )
        poll_timeouts: list[float | None] = []
        orig_poll = rt_budget._poll

        def tracked_poll(max_polls, interval, *, bounded=False, timeout=None):
            poll_timeouts.append(timeout)
            return orig_poll(max_polls, interval, bounded=bounded, timeout=timeout)

        async def scenario_budget():
            attached = await rt_budget.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_BUD_1"})
            poll_timeouts.clear()
            with patch.object(rt_budget, "_poll", side_effect=tracked_poll):
                obs = await rt_budget.execute_action(
                    attached["tab_id"],
                    "UC_BUD_1",
                    {"kind": "submit_save_or_schedule", "visibility": "private", "schedule_utc": None},
                    expected_video_id="vid_budget_1",
                )
            self.assertTrue(obs["receipt_confirmed"])
            self.assertEqual(poll_timeouts, [30, 150])
            await rt_budget.detach()

        self._run(scenario_budget())

        # 2) navigate_studio on same URL waits for the old document's reload marker to clear
        #    before inspecting the new document.
        class StatefulReloadPage(NodeBackedPage):
            def __init__(self, target_id: str, dom_state: dict[str, Any], stale_probes: int = 2) -> None:
                super().__init__(target_id, dom_state)
                self._marker: str | None = None
                self._stale_probes_init = stale_probes
                self._stale_probes_left = 0

            async def reload(self) -> None:
                self._stale_probes_left = self._stale_probes_init

            async def evaluate(self, js: str, *args: Any) -> str:
                if "__spoutReloadMarker = tok" in js:
                    self._marker = str(args[0])
                    return json.dumps({"marked": True})
                if "window.__spoutReloadMarker === tok" in js:
                    if self._stale_probes_left > 0:
                        self._stale_probes_left -= 1
                        return json.dumps({"still_old": self._marker == str(args[0])})
                    # New document replaced old one: marker gone and old modal cleared!
                    self._marker = None
                    self.dom_state["nodes"] = [
                        n for n in self.dom_state.get("nodes", []) if str(n.get("tag", "")).upper() != "TP-YT-PAPER-DIALOG"
                    ]
                    return json.dumps({"still_old": False})
                return await super().evaluate(js, *args)

        reload_dom = {
            "url": "https://studio.youtube.com/channel/UC_REL_1/videos/upload",
            "ytcfgChannelId": "UC_REL_1",
            "nodes": [
                {
                    "tag": "TP-YT-PAPER-DIALOG",
                    "attrs": {"opened": ""},
                    "innerText": "大功告成\n你已经可以使用此功能。\n请尝试刷新页面。\n知道了",
                    "children": [{"tag": "YTCP-BUTTON", "text": "知道了"}],
                }
            ],
        }
        factory_rel = FakeBrowserSessionFactory(lambda url, idx: StatefulReloadPage(f"target_{idx}", reload_dom))
        rt_rel = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory_rel,
            wizard_poll_interval=0.0,
            details_poll_interval=0.0,
            details_max_polls=5,
        )

        async def scenario_reload():
            attached = await rt_rel.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_REL_1"})
            obs = await rt_rel.execute_action(
                attached["tab_id"],
                "UC_REL_1",
                {"kind": "navigate_studio", "url": "https://studio.youtube.com/channel/UC_REL_1/videos/upload"},
            )
            self.assertEqual(obs["active_channel_id"], "UC_REL_1")
            self.assertIsNone(obs["dialog_message"])
            await rt_rel.detach()

        self._run(scenario_reload())

        # 2b) Persistent reload marker -> MUST fail closed instead of inspecting stale old page.
        stale_dom = {
            "url": "https://studio.youtube.com/channel/UC_REL_1/videos/upload",
            "ytcfgChannelId": "UC_REL_1",
            "nodes": [],
        }
        factory_stale = FakeBrowserSessionFactory(
            lambda url, idx: StatefulReloadPage(f"target_{idx}", stale_dom, stale_probes=999)
        )
        rt_stale = studio_runtime.StudioBridgeRuntime(
            browser_session_cls=factory_stale,
            wizard_poll_interval=0.0,
            details_poll_interval=0.0,
            details_max_polls=3,
        )

        async def scenario_reload_stuck():
            attached = await rt_stale.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_REL_1"})
            with self.assertRaisesRegex(RuntimeError, "did not reload"):
                await rt_stale.execute_action(
                    attached["tab_id"],
                    "UC_REL_1",
                    {"kind": "navigate_studio", "url": "https://studio.youtube.com/channel/UC_REL_1/videos/upload"},
                )
            await rt_stale.detach()

        self._run(scenario_reload_stuck())

        # 3) dismiss_dialog MUST NOT click OK/确定/確定 on non-feature-notice or destructive dialogs.
        for non_notice in [
            {"innerText": "Delete draft?\nOK\nCancel", "btn": "OK"},
            {"innerText": "确认执行此操作？\n确定\n取消", "btn": "确定"},
            {"innerText": "Confirm permanent removal?\n確定", "btn": "確定"},
        ]:
            with self.subTest(btn=non_notice["btn"]):
                dom = {
                    "url": "https://studio.youtube.com/channel/UC_REL_1/videos/upload",
                    "ytcfgChannelId": "UC_REL_1",
                    "nodes": [
                        {
                            "tag": "TP-YT-PAPER-DIALOG",
                            "attrs": {"aria-modal": "true"},
                            "innerText": non_notice["innerText"],
                            "children": [{"tag": "BUTTON", "text": non_notice["btn"]}],
                        }
                    ],
                }
                factory_d = FakeBrowserSessionFactory(lambda url, idx, d=dom: NodeBackedPage(f"target_{idx}", d))
                rt_d = studio_runtime.StudioBridgeRuntime(browser_session_cls=factory_d, details_poll_interval=0.0)

                async def scenario_dismiss_safe():
                    await rt_d.attach({"cdp_url": "http://127.0.0.1:9222", "channel_id": "UC_REL_1"})
                    page = factory_d.created_sessions[0].pages[0]
                    res = await rt_d._eval_json(page, studio_runtime.WIZARD_DISMISS_DIALOG_JS)
                    self.assertTrue(res["ok"])
                    self.assertFalse(res["used_button"])
                    self.assertEqual(page.dom_state["nodes"][0]["children"][0]["clicks"], 0)
                    await rt_d.detach()

                self._run(scenario_dismiss_safe())


if __name__ == "__main__":
    unittest.main()
