#!/usr/bin/env python3
"""Minimal pinned local Browser Use bridge for Spout's YouTube Studio upload route.

Contract & Verified browser-use==0.13.14 Lifecycle:
- Speaks line-delimited JSON (NDJSON) over stdin/stdout with Spout's Rust orchestrator.
- Connects ONLY via CDP to a user-selected already-running local Chrome/Chromium instance
  using `browser-use==0.13.14`:
  - `BrowserSession(cdp_url=valid_url, keep_alive=True)` + `await session.start()` attaches
    over CDP without launching a browser.
  - `await session.new_page(url)` / `await session.get_pages()` returns actor `Page` handles
    with `page._target_id` (and lazy `_session_id`).
  - `await session.get_or_create_cdp_session(target_id=page._target_id, focus=False)` obtains
    the tab's `CDPSession` (`cdp_client`, `session_id`) for `DOM.setFileInputFiles` without
    stealing window focus.
  - `await session.stop()` dispatches `BrowserStopEvent(force=False)`, respecting
    `keep_alive=True` and closing our CDP client cleanly without closing the browser or tab.
    Status queries close only the temporary tabs they create. The bridge never kills the session.
- Fail-closed guarantees:
  - Verifies active Studio channel ID and auth gate BEFORE every DOM/CDP mutation.
  - Fails closed (`action_failed`) whenever a required selector or control is missing.
  - Never hardcodes receipt/step/status placeholders or claims `channel_list_checked`
    without actually loading and verifying the target channel's Studio video list.

Note on live selectors:
  YouTube Studio CSS selectors in `INSPECT_STATE_JS`, `INSPECT_CHANNEL_VIDEOS_JS`,
  `INSPECT_LIVE_STATUS_JS`, and `execute_action` reflect documented YouTube Studio polymer/
  `ytcp-*` DOM structure and are exercised against offline DOM fixtures, but still require
  live verification against current YouTube Studio markup on a user-designated test channel.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
from datetime import datetime
from pathlib import Path
from typing import Any
from urllib.parse import urlparse


STUDIO_OPERATION_TIMEOUT = 180
STUDIO_UI_WAIT_TIMEOUT = 30
FAST_ACTION = 0.3
SLOW_ACTION = 1.0
STUDIO_BRIDGE_TIMEOUT = STUDIO_OPERATION_TIMEOUT + 30
CDP_CONNECT_TIMEOUT = 15
STUDIO_ORIGIN = "https://studio.youtube.com"
ALLOWED_CDP_HOSTS = {"127.0.0.1", "localhost", "::1"}
CHANNEL_ID_RE = re.compile(r"^UC[A-Za-z0-9_-]{1,62}$")
VIDEO_ID_RE = re.compile(r"^[A-Za-z0-9_-]{4,32}$")
RFC3339_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})$"
)
TZ_OFFSET_RE = re.compile(r"(?:UTC|GMT)?\s*([+-])\s*(\d{1,2})(?::?(\d{2}))?", re.IGNORECASE)


class StudioActionCancelled(Exception):
    """The bridge stopped before starting another mutation."""


def validate_local_cdp_url(raw: str) -> str:
    parsed = urlparse((raw or "").strip())
    if parsed.scheme not in ("http", "ws"):
        raise ValueError(f"unsupported CDP scheme: {parsed.scheme}")
    host = (parsed.hostname or "").lower()
    if host not in ALLOWED_CDP_HOSTS:
        raise ValueError(f"non-loopback CDP host rejected: {host}")
    if parsed.port is None:
        raise ValueError("CDP URL must specify an explicit port")
    return raw.strip()


def validate_studio_url(raw: str, expected_channel_id: str) -> bool:
    parsed = urlparse((raw or "").strip())
    if (
        parsed.scheme != "https" or parsed.hostname != "studio.youtube.com"
        or parsed.port not in (None, 443) or parsed.username is not None
    ):
        return False
    parts = [p for p in parsed.path.split("/") if p]
    if "channel" in parts:
        idx = parts.index("channel")
        if idx + 1 < len(parts) and parts[idx + 1] != expected_channel_id:
            return False
    return True


def format_midroll_timestamp(seconds: int) -> str:
    if seconds < 0:
        raise ValueError(f"mid-roll timestamp must be non-negative: {seconds}")
    hours, rem = divmod(seconds, 3600)
    minutes, secs = divmod(rem, 60)
    return f"{hours:02d}:{minutes:02d}:{secs:02d}:00"


def format_utc_offset(offset_minutes: int) -> str:
    sign = "+" if offset_minutes >= 0 else "-"
    total = abs(offset_minutes)
    hours, mins = divmod(total, 60)
    return f"UTC{sign}{hours:02d}:{mins:02d}"


def parse_studio_schedule_to_rfc3339(
    date_str: str | None,
    time_str: str | None,
    tz_str: str | None,
) -> str | None:
    """Converts Studio's displayed date, time, and timezone/offset strings into RFC 3339.

    Fails closed (returns None) if any component is missing or lacks an explicit timezone/offset.
    """
    if isinstance(date_str, str) and RFC3339_RE.match(date_str.strip()):
        return date_str.strip()

    if not date_str or not time_str or not tz_str:
        return None

    date_clean = date_str.strip()
    parsed_date = None
    cjk_date = re.match(r"^(\d{4})\s*年\s*(\d{1,2})\s*月\s*(\d{1,2})\s*日?$", date_clean)
    if cjk_date:
        try:
            parsed_date = datetime(
                int(cjk_date.group(1)),
                int(cjk_date.group(2)),
                int(cjk_date.group(3)),
            )
        except ValueError:
            parsed_date = None
    if parsed_date is None:
        for fmt in ("%Y-%m-%d", "%Y/%m/%d", "%b %d, %Y", "%B %d, %Y", "%m/%d/%Y", "%d %b %Y"):
            try:
                parsed_date = datetime.strptime(date_clean, fmt)
                break
            except ValueError:
                continue
    if parsed_date is None:
        return None

    time_raw = re.sub(r"\s+", " ", time_str.strip())
    parsed_time = None
    cjk_time = re.match(
        r"^(上午|下午|中午|凌晨|晚上)\s*(\d{1,2}):(\d{2})(?::(\d{2}))?$",
        time_raw,
    )
    if cjk_time:
        period = cjk_time.group(1)
        hour = int(cjk_time.group(2))
        minute = int(cjk_time.group(3))
        second = int(cjk_time.group(4) or "0")
        if 0 <= hour <= 23 and 0 <= minute <= 59 and 0 <= second <= 59:
            if period in ("下午", "晚上") and 1 <= hour <= 11:
                hour += 12
            elif period in ("上午", "凌晨") and hour == 12:
                hour = 0
            elif period == "中午" and 1 <= hour <= 11:
                hour += 12
            parsed_time = datetime(2000, 1, 1, hour, minute, second)
    if parsed_time is None:
        time_clean = time_raw.upper()
        for fmt in ("%H:%M:%S", "%H:%M", "%I:%M %p", "%I:%M:%S %p", "%I:%M%p"):
            try:
                parsed_time = datetime.strptime(time_clean, fmt)
                break
            except ValueError:
                continue
    if parsed_time is None:
        return None

    tz_clean = tz_str.strip()
    offset_suffix: str | None = None
    m = TZ_OFFSET_RE.search(tz_clean)
    if m:
        sign = m.group(1)
        oh = int(m.group(2))
        om = int(m.group(3) or "0")
        if oh > 23 or om > 59:
            return None
        offset_suffix = f"{sign}{oh:02d}:{om:02d}"
    elif re.search(r"\b(?:UTC|GMT)\b|^Z$", tz_clean, re.IGNORECASE):
        offset_suffix = "Z"

    if offset_suffix is None:
        return None

    return (
        f"{parsed_date.year:04d}-{parsed_date.month:02d}-{parsed_date.day:02d}"
        f"T{parsed_time.hour:02d}:{parsed_time.minute:02d}:{parsed_time.second:02d}"
        f"{offset_suffix}"
    )


def _load_dom_script(filename: str) -> str:
    path = Path(__file__).resolve().parent / "dom" / filename
    return path.read_text(encoding="utf-8").removesuffix("\n")


_WIZARD_DOM_HELPERS_JS = _load_dom_script("wizard_helpers.js") + "\n"


def _load_wizard_script(filename: str) -> str:
    return _load_dom_script(filename).replace("/* studio-wizard-helpers */", _WIZARD_DOM_HELPERS_JS)


OPEN_UPLOAD_WIZARD_TRIGGER_JS = _load_wizard_script("wizard/open_upload_wizard.js")
POLL_UPLOAD_WIZARD_JS = _load_wizard_script("wizard/poll_upload_wizard.js")
POLL_POST_FILE_READY_JS = _load_wizard_script("wizard/poll_file_details.js")
CLICK_DETAILS_STEP_JS = _load_wizard_script("wizard/click_details_step.js")
REOPEN_DRAFT_JS = _load_wizard_script("wizard/reopen_draft.js")
FILL_BASIC_DETAILS_JS = _load_wizard_script("wizard/fill_basic_details.js")
INSPECT_STATE_JS = _load_wizard_script("observation/inspect_wizard.js")
INSPECT_CHANNEL_VIDEOS_JS = _load_wizard_script("observation/inspect_channel_videos.js")
INSPECT_LIVE_STATUS_JS = _load_wizard_script("observation/inspect_video_status.js")

ADS_EDIT_MIDROLL_SLOTS_JS = _load_wizard_script("ads/edit_midroll_slots.js")
ADS_ENABLE_AUTOMATIC_MIDROLLS_JS = _load_wizard_script("ads/enable_automatic_midrolls.js")
ADS_ENABLE_MONETIZATION_JS = _load_wizard_script("ads/enable_monetization.js")
ADS_OPEN_MIDROLL_EDITOR_JS = _load_wizard_script("ads/open_midroll_editor.js")
ADS_SELECT_BRANCH_JS = _load_wizard_script("ads/select_branch.js")
ADS_SELECT_NO_SUITABILITY_ISSUES_JS = _load_wizard_script("ads/select_no_suitability_issues.js")
ADS_SUBMIT_SUITABILITY_RATING_JS = _load_wizard_script("ads/submit_suitability_rating.js")
PUBLICATION_FILL_SCHEDULE_JS = _load_wizard_script("publication/fill_schedule.js")
PUBLICATION_OPEN_SCHEDULE_JS = _load_wizard_script("publication/open_schedule.js")
PUBLICATION_SELECT_VISIBILITY_JS = _load_wizard_script("publication/select_visibility.js")
PUBLICATION_SUBMIT_JS = _load_wizard_script("publication/submit.js")
PUBLICATION_CONFIRM_PUBLISH_ANYWAY_JS = _load_wizard_script("publication/confirm_publish_anyway.js")
WIZARD_ADVANCE_JS = _load_wizard_script("wizard/advance.js")
WIZARD_DISMISS_DIALOG_JS = _load_wizard_script("wizard/dismiss_dialog.js")
THUMBNAIL_STATE_JS = _load_wizard_script("wizard/thumbnail_state.js")

class StudioBridgeRuntime:
    """Manages one Browser Use 0.13.14 CDP session attached to an already-running local Chromium."""

    def __init__(
        self,
        browser_session_cls: Any | None = None,
        *,
        wizard_poll_interval: float = 0.15,
        wizard_max_polls: int | None = None,
        details_poll_interval: float = 0.25,
        details_max_polls: int | None = None,
    ) -> None:
        self._browser_session_cls = browser_session_cls
        env_poll_ms = os.environ.get("SPOUT_STUDIO_POLL_INTERVAL_MS")
        if env_poll_ms is not None and env_poll_ms.strip():
            try:
                override_sec = max(0.0, min(2.0, float(env_poll_ms.strip()) / 1000.0))
                wizard_poll_interval = override_sec
                details_poll_interval = override_sec
            except ValueError:
                pass
        self._wizard_poll_interval = max(0.0, float(wizard_poll_interval))
        self._wizard_max_polls = max(1, wizard_max_polls or 25)
        self._details_poll_interval = max(0.0, float(details_poll_interval))
        self._details_max_polls = max(1, details_max_polls or 40)
        self._next_mutation_at = 0.0
        self._use_poll_counts = wizard_max_polls is not None or details_max_polls is not None or self._wizard_poll_interval == 0
        self.session: Any = None
        self.cancel_event: asyncio.Event | None = None
        self.cdp_url: str | None = None
        self.pages_by_id: dict[str, Any] = {}

    def _import_browser_session(self) -> Any:
        if self._browser_session_cls is not None:
            return self._browser_session_cls
        try:
            from browser_use import BrowserSession  # type: ignore[import-not-found]
        except Exception as exc:
            raise RuntimeError(
                "browser-use==0.13.14 is not installed in this Python environment; "
                f"for slim, install with `python -m pip install --require-hashes -r bridge/requirements.lock` ({exc})"
            ) from exc
        return BrowserSession

    async def _cleanup_failed_session(self, session: Any) -> None:
        """Stop leaked BrowserSession event_bus / CDP client after a failed start() without killing Chrome."""
        cdp_root = getattr(session, "_cdp_client_root", None)
        if cdp_root is not None and hasattr(cdp_root, "stop"):
            try:
                await asyncio.wait_for(cdp_root.stop(), timeout=2.0)
            except Exception:
                pass
        event_bus = getattr(session, "event_bus", None)
        if event_bus is not None and hasattr(event_bus, "stop"):
            try:
                await asyncio.wait_for(event_bus.stop(clear=True, timeout=1), timeout=2.0)
            except Exception:
                pass

    async def _ensure_session(self, cdp_url: str) -> Any:
        valid_url = validate_local_cdp_url(cdp_url)
        if self.session is not None and self.cdp_url == valid_url:
            return self.session
        if self.session is not None:
            await self.detach()
        BrowserSession = self._import_browser_session()
        # Verified in browser-use==0.13.14 (`browser_use/browser/session.py`):
        # passing cdp_url + keep_alive=True attaches to the running local browser over CDP
        # without launching a browser process, and stop() keeps browser and tabs alive.
        session = BrowserSession(cdp_url=valid_url, keep_alive=True)
        try:
            async with asyncio.timeout(CDP_CONNECT_TIMEOUT):
                if self.cancel_event is None:
                    await session.start()
                else:
                    start = asyncio.create_task(session.start())
                    cancel = asyncio.create_task(self.cancel_event.wait())
                    try:
                        await asyncio.wait((start, cancel), return_when=asyncio.FIRST_COMPLETED)
                        self._check_cancelled()
                        await start
                    finally:
                        for task in (start, cancel):
                            if not task.done():
                                task.cancel()
                        await asyncio.gather(start, cancel, return_exceptions=True)
        except (asyncio.CancelledError, StudioActionCancelled):
            await self._cleanup_failed_session(session)
            raise
        except Exception as exc:
            await self._cleanup_failed_session(session)
            msg = str(exc)
            if isinstance(exc, TimeoutError) or "opening handshake" in msg:
                raise ConnectionError(
                    f"CDP WebSocket handshake timed out for {valid_url}; Chrome may be waiting for user approval in its remote debugging prompt ({msg})"
                ) from exc
            raise
        self.session = session
        self.cdp_url = valid_url
        return session

    def _page_target_id(self, page: Any, fallback_idx: int = 0) -> str:
        for attr in ("_target_id", "target_id"):
            val = getattr(page, attr, None)
            if isinstance(val, str) and val.strip():
                return val.strip()
        return f"tab_{fallback_idx}"

    async def _find_page(self, tab_id: str) -> Any | None:
        if tab_id in self.pages_by_id:
            return self.pages_by_id[tab_id]
        if self.session is None:
            return None
        pages = await self.session.get_pages()
        for idx, page in enumerate(pages):
            pid = self._page_target_id(page, idx)
            self.pages_by_id[pid] = page
            if pid == tab_id:
                return page
        return None

    async def _eval_json(
        self, page: Any, js: str, *args: Any, expected_video_id: str | None = None, pace: float = 0
    ) -> dict[str, Any]:
        self._check_cancelled()
        if expected_video_id is not None:
            # DOM actions and the identity check run together on the current page.
            js = (
                "(...args) => {\nconst expected = " + json.dumps(expected_video_id) + ";\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dialog = document.querySelector('ytcp-uploads-dialog');
                const link = dialog?.querySelector('a#video-link, ytcp-uploads-video-link a[href], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="]');
                const id = dialog?.videoId || dialog?.video?.videoId || dialog?.video?.id
                    || link?.getAttribute('href')?.match(/(?:youtu\.be\/|[?&]v=)([A-Za-z0-9_-]+)/)?.[1];
                if (!window.location.href.startsWith('https://studio.youtube.com/')
                    || !isWizardDialogVisible(dialog) || id !== expected) {
                    return JSON.stringify({ok: false, error: 'active upload dialog no longer matches expected draft'});
                }
                return ("""
                + js
                + ")(...args); }"
            )
        if pace:
            await self._wait_for_mutation_turn()
        raw = await page.evaluate(js, *args)
        parsed = json.loads(raw) if isinstance(raw, str) else raw
        if not isinstance(parsed, dict):
            raise RuntimeError(f"expected JSON object from page.evaluate, got {type(parsed).__name__}")
        if pace and not self._use_poll_counts and parsed.get("mutated", parsed.get("ok")):
            interval = SLOW_ACTION if parsed.get("status") == "saved" else pace
            self._next_mutation_at = asyncio.get_running_loop().time() + interval
        return parsed

    async def attach(self, req: dict[str, Any]) -> dict[str, Any]:
        self._check_cancelled()
        cdp_url = str(req.get("cdp_url") or "")
        channel_id = str(req.get("channel_id") or "")
        existing_tab_id = req.get("tab_id")

        if not CHANNEL_ID_RE.match(channel_id):
            raise ValueError(f"invalid target channel_id: {channel_id}")

        session = await self._ensure_session(cdp_url)
        studio_url = f"{STUDIO_ORIGIN}/channel/{channel_id}/videos/upload"

        if isinstance(existing_tab_id, str) and existing_tab_id.strip():
            found = await self._find_page(existing_tab_id.strip())
            if found is not None:
                url = await found.get_url()
                return {
                    "tab_id": existing_tab_id.strip(),
                    "url": url or "",
                    "reused_tab": True,
                }

        self._check_cancelled()
        page = await session.new_page(studio_url)
        tab_id = self._page_target_id(page, len(self.pages_by_id) + 1)
        self.pages_by_id[tab_id] = page
        url = await self._wait_for_new_tab_channel_or_gate(page, tab_id, studio_url)
        return {
            "tab_id": tab_id,
            "url": url or studio_url,
            "reused_tab": False,
        }

    def _check_cancelled(self) -> None:
        if self.cancel_event is not None and self.cancel_event.is_set():
            raise StudioActionCancelled("Studio action cancelled")

    async def _wait_for_mutation_turn(self) -> None:
        remaining = self._next_mutation_at - asyncio.get_running_loop().time()
        if remaining > 0:
            await self._wait_or_cancel(remaining)
        self._check_cancelled()

    async def _wait_or_cancel(self, delay: float) -> None:
        if self.cancel_event is None:
            await asyncio.sleep(delay)
        else:
            try:
                await asyncio.wait_for(self.cancel_event.wait(), delay)
            except TimeoutError:
                pass
            self._check_cancelled()

    async def _poll(
        self,
        max_polls: int,
        interval: float,
        *,
        bounded: bool = False,
        timeout: float | None = None,
    ):
        """Yield immediately, then back off to at most five seconds between probes."""
        effective_timeout = (
            timeout
            if timeout is not None
            else (10 if bounded else STUDIO_OPERATION_TIMEOUT)
        )
        deadline = asyncio.get_running_loop().time() + effective_timeout
        delay = max(interval, 0.001)
        attempt = 0
        while True:
            self._check_cancelled()
            yield attempt
            attempt += 1
            if (bounded or self._use_poll_counts) and attempt >= max_polls:
                return
            remaining = deadline - asyncio.get_running_loop().time()
            if remaining <= 0:
                return
            sleep_for = min(interval if self._use_poll_counts else delay, remaining)
            await self._wait_or_cancel(sleep_for)
            if asyncio.get_running_loop().time() >= deadline:
                return
            delay = min(delay * 2, 5.0)

    async def _wait_for_new_tab_channel_or_gate(
        self, page: Any, tab_id: str, fallback_url: str
    ) -> str:
        """Bounded readiness wait after session.new_page() so Chrome finishes initial navigation
        and hydrates either an active_channel_id (exact match OR mismatch) or an auth gate
        (sign-in / verification) before Rust runs strict channel verification. Never weakens
        exact channel verification or invents a channel ID."""
        max_ready_polls = max(1, min(40, self._details_max_polls))
        last_url = ""
        settled_empty_polls = 0
        async for _ in self._poll(max_ready_polls, self._details_poll_interval, bounded=True):
            try:
                cur_url = (await page.get_url()) or ""
                if cur_url:
                    last_url = cur_url
                obs = await self.inspect_state(tab_id)
                if obs.get("url"):
                    last_url = str(obs["url"])
                if (
                    obs.get("active_channel_id")
                    or obs.get("sign_in_required")
                    or obs.get("verification_required")
                ):
                    return last_url or fallback_url
                if urlparse(last_url).scheme in ("http", "https"):
                    settled_empty_polls += 1
                    if settled_empty_polls >= 4:
                        return last_url
                else:
                    settled_empty_polls = 0
            except (ConnectionError, StudioActionCancelled):
                raise
            except Exception:
                # Transient mid-navigation evaluation error while new tab is loading.
                pass
        return last_url or fallback_url

    async def inspect_state(self, tab_id: str) -> dict[str, Any]:
        page = await self._find_page(tab_id)
        if page is None:
            raise ConnectionError(f"attached Studio tab {tab_id} is no longer available")

        url = (await page.get_url()) or ""
        parsed = await self._eval_json(page, INSPECT_STATE_JS)
        if not parsed.get("url"):
            parsed["url"] = url

        displayed_schedule = parse_studio_schedule_to_rfc3339(
            parsed.get("schedule_date"),
            parsed.get("schedule_time"),
            parsed.get("schedule_tz"),
        )
        parsed["displayed_schedule_rfc3339"] = displayed_schedule
        return parsed

    async def _set_file_input(
        self, page: Any, selector: str, file_path: str, tab_id: str,
        expected_channel_id: str, expected_video_id: str | None,
    ) -> None:
        if self.session is None:
            raise ConnectionError("CDP session not attached")
        target_id = self._page_target_id(page)
        # Verified in browser-use==0.13.14: Page._session_id starts None on new_page/get_pages;
        # acquire the target's CDPSession explicitly via get_or_create_cdp_session(..., focus=False).
        if hasattr(self.session, "get_or_create_cdp_session"):
            cdp_session = await self.session.get_or_create_cdp_session(
                target_id=target_id, focus=False
            )
            cdp_client = cdp_session.cdp_client
            session_id = cdp_session.session_id
        else:
            cdp_client = getattr(page, "_client", None) or getattr(self.session, "cdp_client", None)
            session_id = getattr(page, "_session_id", None)
        if cdp_client is None or not session_id:
            raise RuntimeError("Browser Use CDP session unavailable for file input upload")

        if hasattr(cdp_client.send.DOM, "enable"):
            await cdp_client.send.DOM.enable(session_id=session_id)
        node_id = 0
        max_file_polls = max(1, min(10, self._details_max_polls))
        async for _ in self._poll(max_file_polls, self._details_poll_interval):
            doc = await cdp_client.send.DOM.getDocument(
                params={"depth": -1, "pierce": True}, session_id=session_id
            )
            root_id = doc["root"]["nodeId"]
            node = await cdp_client.send.DOM.querySelector(
                params={"nodeId": root_id, "selector": selector},
                session_id=session_id,
            )
            node_id = node.get("nodeId", 0)
            if node_id:
                break
        if not node_id:
            raise RuntimeError(f"missing required file input selector: {selector}")
        await self._wait_for_mutation_turn()
        await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
        self._check_cancelled()
        await cdp_client.send.DOM.setFileInputFiles(
            params={"files": [file_path], "nodeId": node_id},
            session_id=session_id,
        )
        if not self._use_poll_counts:
            self._next_mutation_at = asyncio.get_running_loop().time() + SLOW_ACTION

    async def _verify_channel_before_mutation(
        self, tab_id: str, expected_channel_id: str, expected_video_id: str | None = None
    ) -> dict[str, Any]:
        if not CHANNEL_ID_RE.match(expected_channel_id):
            raise RuntimeError(f"refused mutation: invalid expected_channel_id '{expected_channel_id}'")
        obs = await self.inspect_state(tab_id)
        if obs.get("sign_in_required"):
            raise RuntimeError("refused mutation: YouTube Studio sign-in required")
        if obs.get("verification_required"):
            raise RuntimeError("refused mutation: YouTube Studio user verification required")
        active = obs.get("active_channel_id")
        if active != expected_channel_id:
            raise RuntimeError(
                f"refused mutation: active Studio channel '{active}' does not match expected '{expected_channel_id}'"
            )
        cur_url = str(obs.get("url") or "")
        if cur_url and not validate_studio_url(cur_url, expected_channel_id):
            raise RuntimeError(f"refused mutation: current tab URL '{cur_url}' is outside target Studio scope")
        if expected_video_id is not None and (
            not VIDEO_ID_RE.fullmatch(expected_video_id)
            or obs.get("draft_video_id") != expected_video_id
            or obs.get("receipt_confirmed")
        ):
            raise RuntimeError(f"refused mutation: active Studio draft does not match {expected_video_id}")
        return obs

    async def _run_required_js(
        self, page: Any, js: str, *args: Any, expected_video_id: str | None = None, pace: float = 0
    ) -> None:
        res = await self._eval_json(page, js, *args, expected_video_id=expected_video_id, pace=pace)
        if not res.get("ok"):
            raise RuntimeError(str(res.get("error") or "Studio DOM action failed"))

    async def _open_upload_wizard(
        self, page: Any, tab_id: str, expected_channel_id: str, expected_video_id: str | None
    ) -> None:
        async for attempt in self._poll(
            self._wizard_max_polls,
            self._wizard_poll_interval,
            timeout=STUDIO_UI_WAIT_TIMEOUT,
        ):
            if attempt > 0:
                await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
            trigger_res = await self._eval_json(page, OPEN_UPLOAD_WIZARD_TRIGGER_JS, pace=SLOW_ACTION)
            if not trigger_res.get("ok"):
                raise RuntimeError(str(trigger_res.get("error") or "Studio upload trigger failed"))
            status = trigger_res.get("status")
            if status != "waiting_for_trigger":
                break
        else:
            raise RuntimeError("missing upload trigger in Studio header after waiting for it to appear")
        if status == "ready":
            return
        clicked_menu = status == "clicked_menu"

        async for _ in self._poll(
            self._wizard_max_polls,
            self._wizard_poll_interval,
            timeout=STUDIO_UI_WAIT_TIMEOUT,
        ):
            poll = await self._eval_json(page, POLL_UPLOAD_WIZARD_JS, clicked_menu, pace=SLOW_ACTION if not clicked_menu else 0)
            if not poll.get("ok"):
                raise RuntimeError(
                    str(poll.get("error") or "Studio upload wizard failed to open")
                )
            poll_status = poll.get("status")
            if poll_status == "ready":
                return
            if poll_status == "clicked_menu":
                clicked_menu = True

        if not clicked_menu:
            raise RuntimeError(
                "upload menu item (Upload videos / 上传视频) did not appear after clicking Create"
            )
        raise RuntimeError(
            "upload wizard file picker did not appear after selecting Upload videos"
        )

    async def _wait_for_post_file_transition(self, page: Any) -> None:
        """Bounded wait after DOM.setFileInputFiles so Studio mounts Details + draft link."""
        seen_title_polls = 0
        async for _ in self._poll(
            self._details_max_polls,
            self._details_poll_interval,
            timeout=STUDIO_UI_WAIT_TIMEOUT,
        ):
            ready = await self._eval_json(page, POLL_POST_FILE_READY_JS)
            if ready.get("blocking_dialog"):
                raise RuntimeError(f"blocking modal dialog: {ready['blocking_dialog']}")
            has_title = bool(ready.get("has_title"))
            has_draft = bool(ready.get("has_draft_id"))
            has_picker = bool(ready.get("has_file_picker"))
            if has_title and has_draft:
                return
            if not has_picker and not has_title:
                # Non-picker fixture or page already transitioned away; do not stall.
                return
            if has_title:
                seen_title_polls += 1
                if seen_title_polls >= 6:
                    return
        raise RuntimeError(
            "Studio upload dialog did not transition to Details after selecting video file"
        )

    async def _wait_for_details_inputs(
        self, page: Any, *, need_desc: bool, expected_video_id: str | None
    ) -> None:
        """Bounded wait for Details title (and description when required) controls.

        If an existing draft reopened directly on a later step (e.g. REVIEW / Visibility),
        switch back to the DETAILS stepper tab inside the same open draft dialog first.
        """
        switched_to_details = False
        async for _ in self._poll(
            self._details_max_polls,
            self._details_poll_interval,
            timeout=STUDIO_UI_WAIT_TIMEOUT,
        ):
            ready = await self._eval_json(page, POLL_POST_FILE_READY_JS)
            if ready.get("blocking_dialog"):
                raise RuntimeError(f"blocking modal dialog: {ready['blocking_dialog']}")
            if ready.get("has_title") and (not need_desc or ready.get("has_desc")):
                return
            if not switched_to_details and ready.get("dialog_open") and not ready.get("has_title"):
                active_step = str(ready.get("active_step") or "").lower()
                if "detail" not in active_step and "详细" not in active_step and "详情" not in active_step:
                    click_res = await self._eval_json(page, CLICK_DETAILS_STEP_JS, expected_video_id=expected_video_id, pace=SLOW_ACTION)
                    if click_res.get("clicked"):
                        switched_to_details = True
        raise RuntimeError("Studio Details inputs did not become ready")

    async def _reopen_draft(self, page: Any, tab_id: str, video_id: str) -> None:
        res = await self._eval_json(page, REOPEN_DRAFT_JS, video_id, pace=SLOW_ACTION)
        if not res.get("ok"):
            raise RuntimeError(str(res.get("error") or f"failed to reopen draft '{video_id}'"))
        if res.get("status") == "ready":
            return
        async for _ in self._poll(self._wizard_max_polls, self._wizard_poll_interval):
            obs = await self.inspect_state(tab_id)
            if obs.get("draft_video_id") == video_id:
                return
        raise RuntimeError(
            f"reopened draft dialog for video '{video_id}' did not become visible"
        )

    async def execute_action(
        self,
        tab_id: str,
        expected_channel_id: str,
        action: dict[str, Any],
        expected_video_id: str | None = None,
    ) -> dict[str, Any]:
        self._check_cancelled()
        page = await self._find_page(tab_id)
        if page is None:
            raise ConnectionError(f"attached Studio tab {tab_id} is no longer available")

        # Verify target channel identity and auth gate BEFORE EVERY mutation.
        before_action = await self._verify_channel_before_mutation(
            tab_id, expected_channel_id, expected_video_id
        )

        kind = action.get("kind")
        if kind == "open_upload_wizard":
            await self._open_upload_wizard(page, tab_id, expected_channel_id, expected_video_id)
        elif kind == "reopen_draft":
            vid = str(action.get("video_id") or "").strip()
            if not VIDEO_ID_RE.match(vid):
                raise ValueError(f"invalid draft video_id: {vid}")
            await self._reopen_draft(page, tab_id, vid)
        elif kind == "select_video_file":
            # Studio can render the picker before its overlay checks have settled.
            async for attempt in self._poll(
                self._wizard_max_polls, self._wizard_poll_interval, timeout=STUDIO_UI_WAIT_TIMEOUT
            ):
                state = await self._eval_json(page, POLL_UPLOAD_WIZARD_JS, True, attempt > 0, pace=SLOW_ACTION if attempt > 0 else 0)
                if not state.get("ok"):
                    raise RuntimeError(str(state.get("error") or "Studio file picker is blocked"))
                if attempt > 0 and state.get("status") == "ready":
                    break
            else:
                raise RuntimeError("Studio file picker did not settle")
            await self._set_file_input(
                page,
                'input[type="file"][name="Filedata"], ytcp-uploads-file-picker input[type="file"]',
                str(action["path"]),
                tab_id, expected_channel_id, expected_video_id,
            )
            await self._wait_for_post_file_transition(page)
        elif kind == "fill_basic_details":
            title_val = str(action.get("title", ""))
            desc_val = str(action.get("description", ""))
            audience_val = action.get("audience")
            await self._wait_for_details_inputs(
                page, need_desc=bool(desc_val.strip()), expected_video_id=expected_video_id
            )
            await self._run_required_js(
                page,
                FILL_BASIC_DETAILS_JS,
                title_val,
                desc_val,
                str(audience_val) if audience_val else "",
                pace=FAST_ACTION,
                expected_video_id=expected_video_id,
            )
        elif kind == "upload_thumbnail":
            before = await self._eval_json(page, THUMBNAIL_STATE_JS)
            await self._set_file_input(
                page,
                'input#file-loader[type="file"], input[type="file"][accept*="image"]',
                str(action["path"]),
                tab_id, expected_channel_id, expected_video_id,
            )
            async for _ in self._poll(
                self._details_max_polls, self._details_poll_interval, timeout=STUDIO_UI_WAIT_TIMEOUT
            ):
                state = await self._eval_json(page, THUMBNAIL_STATE_JS)
                if state.get("error"):
                    raise RuntimeError(str(state["error"]))
                if not state.get("busy") and state.get("preview") and state["preview"] != before.get("preview"):
                    break
            else:
                raise RuntimeError("Studio did not confirm the new thumbnail preview")
        elif kind == "configure_monetization":
            ad_slots_raw = action.get("ad_slots") or []
            formatted_slots = [format_midroll_timestamp(int(s)) for s in ad_slots_raw]
            max_polls = max(1, min(20, self._details_max_polls))

            # Phase 1: Bounded wait for monetization ON radio (or dropdown trigger that reveals it).
            mon_done = False
            opened_dropdown = False
            last_err = "missing monetization ON control"
            async for _ in self._poll(max_polls, self._details_poll_interval):
                res = await self._eval_json(
                    page, ADS_ENABLE_MONETIZATION_JS, opened_dropdown, pace=FAST_ACTION, expected_video_id=expected_video_id
                )
                if res.get("ok"):
                    if res.get("status") in ("done", "saved"):
                        mon_done = True
                        break
                    if res.get("status") == "opened_dropdown":
                        opened_dropdown = True
                elif not res.get("wait"):
                    raise RuntimeError(str(res.get("error") or last_err))
                else:
                    last_err = str(res.get("error") or last_err)
            if not mon_done:
                raise RuntimeError(last_err)

            # Optional predefined branch selection (when decision model chose one).
            # Phase 2: Manual mid-roll ad slots (with bounded waits for trigger + async editor modal)
            # OR default automatic mid-rolls.
            if formatted_slots:
                midroll_opened = False
                last_err = "missing mid-roll editor trigger (#manage-midrolls-button)"
                async for _ in self._poll(max_polls, self._details_poll_interval):
                    res = await self._eval_json(page, ADS_OPEN_MIDROLL_EDITOR_JS, expected_video_id=expected_video_id, pace=SLOW_ACTION)
                    if res.get("status") == "ineligible":
                        return {**await self.inspect_state(tab_id), "midrolls_skipped": True}
                    if res.get("ok"):
                        midroll_opened = True
                        break
                    last_err = str(res.get("error") or last_err)
                if not midroll_opened:
                    raise RuntimeError(last_err)

                # Read the editor rows themselves. A click can be rejected by Studio for an
                # invalid timestamp, and a retried step may already contain some of the slots.

                async def wait_midroll_state(predicate, detail):
                    async for _ in self._poll(max_polls, self._details_poll_interval):
                        state = await self._eval_json(page, ADS_EDIT_MIDROLL_SLOTS_JS, "inspect", "")
                        if predicate(state):
                            return state
                    raise RuntimeError(detail)

                async def update_midroll(operation, timestamp=""):
                    await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                    await self._run_required_js(page, ADS_EDIT_MIDROLL_SLOTS_JS, operation, timestamp, expected_video_id=expected_video_id,
                                                pace=SLOW_ACTION if operation in ("save", "back") else FAST_ACTION)

                initial_editor = await wait_midroll_state(
                    lambda state: state["ready"], "mid-roll editor controls did not become ready"
                )
                expected_slots = {int(slot) for slot in ad_slots_raw}
                if (initial_editor["automatic"] and set(initial_editor["slots"]) == expected_slots
                        and len(initial_editor["slots"]) == len(expected_slots) and not initial_editor["saveEnabled"]):
                    # Back discards any unsaved edits. Verify the stored settings in a freshly opened editor.
                    await update_midroll("back")
                    await wait_midroll_state(lambda state: not state["open"], "mid-roll editor did not close")
                    async for _ in self._poll(max_polls, self._details_poll_interval):
                        await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                        reopened = await self._eval_json(page, ADS_OPEN_MIDROLL_EDITOR_JS, expected_video_id=expected_video_id, pace=SLOW_ACTION)
                        if reopened.get("ok"):
                            break
                    else:
                        raise RuntimeError("could not reopen mid-roll editor to verify saved settings")
                    saved = await wait_midroll_state(lambda state: state["ready"], "reopened mid-roll editor did not load")
                    if saved["automatic"] and set(saved["slots"]) == expected_slots and len(saved["slots"]) == len(expected_slots):
                        await update_midroll("back")
                        await wait_midroll_state(lambda state: not state["open"], "mid-roll editor did not close")
                        return await self.inspect_state(tab_id)
                await update_midroll("enable_automatic")
                editor = await wait_midroll_state(
                    lambda state: state["ready"] and state["automatic"],
                    "Studio did not confirm Automatic ad slots is enabled",
                )
                if set(editor["slots"]) - expected_slots:
                    raise RuntimeError("Studio editor contains ad breaks outside the upload request")
                for value, timestamp in zip(ad_slots_raw, formatted_slots):
                    slot = int(value)
                    if slot not in editor["slots"]:
                        await update_midroll("enter", timestamp)
                        await wait_midroll_state(
                            lambda state: state["addEnabled"] and state["timecode"] == slot,
                            f"Studio did not accept mid-roll timestamp {timestamp}",
                        )
                        await update_midroll("add", timestamp)
                        editor = await wait_midroll_state(
                            lambda state: slot in state["slots"],
                            f"Studio did not confirm ad break at {timestamp}",
                        )
                if set(editor["slots"]) != expected_slots or len(editor["slots"]) != len(expected_slots):
                    raise RuntimeError("Studio mid-roll ad breaks do not match the upload request")
                await wait_midroll_state(
                    lambda state: state["automatic"] and state["saveEnabled"],
                    "Studio did not enable Continue with Automatic ad slots checked",
                )
                await update_midroll("save")
                await wait_midroll_state(lambda state: not state["open"], "Studio did not close the mid-roll editor after Save")
            else:
                clicked = False
                async for _ in self._poll(max_polls, self._details_poll_interval):
                    if not clicked:
                        await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                    automatic = await self._eval_json(
                        page, ADS_ENABLE_AUTOMATIC_MIDROLLS_JS, not clicked, pace=FAST_ACTION, expected_video_id=expected_video_id
                    )
                    clicked = clicked or bool(automatic.get("clicked"))
                    if automatic.get("status") == "ineligible":
                        return {**await self.inspect_state(tab_id), "midrolls_skipped": True}
                    if automatic.get("enabled"):
                        break
                else:
                    raise RuntimeError("Studio did not confirm automatic mid-roll ad breaks")
        elif kind == "certify_ad_suitability_none":
            max_polls = max(1, min(20, self._details_max_polls))
            existing = await self._eval_json(page, ADS_SUBMIT_SUITABILITY_RATING_JS, "existing")
            if existing.get("ok"):
                return await self.inspect_state(tab_id)
            checked_none = False
            last_err = 'missing ad suitability "None of the above" control'
            async for _ in self._poll(max_polls, self._details_poll_interval):
                res = await self._eval_json(page, ADS_SELECT_NO_SUITABILITY_ISSUES_JS, pace=FAST_ACTION, expected_video_id=expected_video_id)
                if res.get("ok"):
                    checked_none = True
                    break
                last_err = str(res.get("error") or last_err)
            if not checked_none:
                raise RuntimeError(last_err)

            submitted_rating = False
            last_err = 'missing ad suitability "Submit rating" button'
            async for _ in self._poll(max_polls, self._details_poll_interval):
                res = await self._eval_json(page, ADS_SUBMIT_SUITABILITY_RATING_JS, "submit", expected_video_id=expected_video_id, pace=SLOW_ACTION)
                if res.get("ok"):
                    submitted_rating = True
                    break
                last_err = str(res.get("error") or last_err)
            if not submitted_rating:
                raise RuntimeError(last_err)
            async for _ in self._poll(max_polls, self._details_poll_interval):
                rating = await self._eval_json(page, ADS_SUBMIT_SUITABILITY_RATING_JS, "confirm")
                if rating.get("ok"):
                    return await self.inspect_state(tab_id)
            raise RuntimeError('Studio did not confirm "Safe for ads" after submitting the rating')
        elif kind == "configure_visibility":
            vis = str(action.get("visibility", "")).upper()
            if vis not in ("PRIVATE", "UNLISTED", "PUBLIC"):
                raise ValueError(f"unsupported visibility: {vis}")
            max_polls = max(1, min(20, self._details_max_polls))
            clicked_vis = False
            last_err = f"missing visibility radio for {vis}"
            async for _ in self._poll(max_polls, self._details_poll_interval):
                res = await self._eval_json(page, PUBLICATION_SELECT_VISIBILITY_JS, vis, pace=FAST_ACTION, expected_video_id=expected_video_id)
                if res.get("ok"):
                    clicked_vis = True
                    break
                last_err = str(res.get("error") or last_err)
            if not clicked_vis:
                raise RuntimeError(last_err)
        elif kind == "configure_schedule":
            local_date = str(action.get("local_date") or "")
            local_time = str(action.get("local_time") or "")
            offset_str = format_utc_offset(int(action.get("offset_minutes", 0)))
            max_polls = max(1, min(20, self._details_max_polls))

            clicked_sched = False
            expanded_sched = False
            last_err = "missing Schedule radio button"
            async for _ in self._poll(max_polls, self._details_poll_interval, timeout=STUDIO_UI_WAIT_TIMEOUT):
                res = await self._eval_json(
                    page, PUBLICATION_OPEN_SCHEDULE_JS, expanded_sched, pace=FAST_ACTION, expected_video_id=expected_video_id
                )
                if res.get("ok"):
                    clicked_sched = True
                    break
                expanded_sched = expanded_sched or bool(res.get("expanded"))
                last_err = str(res.get("error") or last_err)
            if not clicked_sched:
                raise RuntimeError(last_err)

            filled_sched = False
            last_err = "missing schedule date/time inputs"
            async for _ in self._poll(max_polls, self._details_poll_interval, timeout=STUDIO_UI_WAIT_TIMEOUT):
                res = await self._eval_json(page, PUBLICATION_FILL_SCHEDULE_JS, local_date, local_time, offset_str, pace=FAST_ACTION, expected_video_id=expected_video_id)
                if res.get("ok"):
                    filled_sched = True
                    break
                last_err = str(res.get("error") or last_err)
            if not filled_sched:
                raise RuntimeError(last_err)
            requested = datetime.fromisoformat(f"{local_date}T{local_time}{offset_str.removeprefix('UTC')}")
            async for _ in self._poll(max_polls, self._details_poll_interval, timeout=STUDIO_UI_WAIT_TIMEOUT):
                displayed = (await self.inspect_state(tab_id)).get("displayed_schedule_rfc3339")
                if displayed and datetime.fromisoformat(displayed) == requested:
                    break
            else:
                raise RuntimeError("Studio did not confirm the requested schedule date, time and timezone")
        elif kind == "select_branch":
            branch_id = str(action.get("branch_id") or "")
            if not branch_id:
                raise ValueError("select_branch requires non-empty branch_id")
            await self._run_required_js(
                page, ADS_SELECT_BRANCH_JS, branch_id, True, pace=FAST_ACTION, expected_video_id=expected_video_id
            )
            async for _ in self._poll(12, self._details_poll_interval, bounded=True):
                selected = await self._eval_json(page, ADS_SELECT_BRANCH_JS, branch_id, False)
                if selected.get("confirmed"):
                    return await self.inspect_state(tab_id)
            raise RuntimeError(f"Studio did not confirm selected branch '{branch_id}'")
        elif kind == "submit_save_or_schedule":
            prev_draft_id = before_action.get("draft_video_id")
            visibility = action.get("visibility")
            schedule_utc = action.get("schedule_utc")
            schedule = None
            submit_js = PUBLICATION_SUBMIT_JS
            if schedule_utc:
                displayed = before_action.get("displayed_schedule_rfc3339")
                if not displayed or datetime.fromisoformat(displayed) != datetime.fromisoformat(schedule_utc):
                    raise RuntimeError("Studio schedule does not match the requested instant")
                schedule = {key: before_action.get(key) for key in ("schedule_date", "schedule_time", "schedule_tz")}
                submit_js = submit_js.replace("/* studio-schedule-observation */ null", INSPECT_STATE_JS)
            last_error = "Studio submit button did not become ready"
            async for attempt in self._poll(
                self._details_max_polls,
                self._details_poll_interval,
                timeout=STUDIO_UI_WAIT_TIMEOUT,
            ):
                if attempt:
                    await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                submit = await self._eval_json(page, submit_js, visibility, schedule, expected_video_id=expected_video_id, pace=SLOW_ACTION)
                if submit.get("ok"):
                    # The click may have reached YouTube. Finish checking the receipt even if cancelled.
                    self.cancel_event = None
                    break
                last_error = str(submit.get("error") or last_error)
                if not submit.get("wait"):
                    raise RuntimeError(last_error)
            else:
                raise RuntimeError(last_error)
            # Bounded wait for EITHER:
            # 1) A visible post-submit confirmation dialog (ytcp-video-share-dialog OR
            #    ytcp-uploads-still-processing-dialog with server non-draft receipt), OR
            # 2) The upload dialog closing after an in-flight save, in which case we also wait
            #    boundedly for the matching channel video row to transition from draft -> saved
            #    so orchestrator reconciliation sees the settled row without false pending_confirmation.
            max_receipt_polls = min(30, self._details_max_polls)
            receipt_timeout = max(STUDIO_UI_WAIT_TIMEOUT, STUDIO_OPERATION_TIMEOUT - STUDIO_UI_WAIT_TIMEOUT)
            confirmed_publish_anyway = False
            async for _ in self._poll(
                max_receipt_polls,
                self._details_poll_interval,
                timeout=receipt_timeout,
            ):
                obs_after = await self.inspect_state(tab_id)
                if obs_after.get("receipt_confirmed"):
                    return obs_after
                if not confirmed_publish_anyway and obs_after.get("dialog_message"):
                    await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                    confirm = await self._eval_json(
                        page,
                        PUBLICATION_CONFIRM_PUBLISH_ANYWAY_JS,
                        bool(schedule_utc),
                        pace=SLOW_ACTION,
                        expected_video_id=expected_video_id,
                    )
                    if confirm.get("clicked"):
                        confirmed_publish_anyway = True
                        continue
                if prev_draft_id and not obs_after.get("draft_video_id") and obs_after.get("wizard_step") is None:
                    row_polls = max(1, min(12, self._details_max_polls))
                    async for _ in self._poll(row_polls, self._details_poll_interval, bounded=True):
                        try:
                            list_data = await self._eval_json(page, INSPECT_CHANNEL_VIDEOS_JS)
                            rows = list_data.get("rows") or []
                            matched = next(
                                (r for r in rows if isinstance(r, dict) and r.get("video_id") == prev_draft_id),
                                None,
                            )
                            if matched is not None:
                                vis_text = str(matched.get("visibility_text") or "").lower()
                                row_text = str(matched.get("row_text") or "").lower()
                                is_draft_row = (
                                    bool(matched.get("has_edit_draft_button"))
                                    or any(d in vis_text for d in ("draft", "edit draft", "草稿", "编辑草稿", "編輯草稿"))
                                    or any(d in row_text for d in ("edit draft", "编辑草稿", "編輯草稿"))
                                )
                                has_saved_vis = any(
                                    k in vis_text
                                    for k in (
                                        "private",
                                        "unlisted",
                                        "public",
                                        "scheduled",
                                        "私享",
                                        "私人",
                                        "不公开列出",
                                        "不公開",
                                        "公开",
                                        "公開",
                                        "定时发布",
                                        "已定时",
                                        "已排程",
                                    )
                                )
                                if not is_draft_row and has_saved_vis:
                                    break
                        except ConnectionError:
                            raise
                        except Exception:
                            break
                    return obs_after
        elif kind == "advance_wizard_step":
            prev_obs = await self.inspect_state(tab_id)
            prev_step = prev_obs.get("wizard_step")
            max_next_polls = max(1, min(10, self._wizard_max_polls))
            clicked_next = False
            last_err = "missing Next button (#next-button)"
            async for _ in self._poll(max_next_polls, self._wizard_poll_interval):
                res = await self._eval_json(page, WIZARD_ADVANCE_JS, expected_video_id=expected_video_id, pace=SLOW_ACTION)
                if res.get("ok"):
                    clicked_next = True
                    break
                last_err = str(res.get("error") or last_err)
                if not res.get("wait"):
                    raise RuntimeError(last_err)
            if not clicked_next:
                raise RuntimeError(last_err)
            if prev_step is not None:
                max_step_polls = min(20, self._wizard_max_polls)
                async for _ in self._poll(max_step_polls, self._wizard_poll_interval):
                    obs_after = await self.inspect_state(tab_id)
                    if obs_after.get("wizard_step") != prev_step:
                        return obs_after
        elif kind == "dismiss_dialog":
            res = await self._eval_json(
                page,
                WIZARD_DISMISS_DIALOG_JS,
                pace=SLOW_ACTION,
            )
            if not res.get("ok"):
                raise RuntimeError(str(res.get("error") or "no open dialog to dismiss"))
            if not res.get("used_button"):
                self._check_cancelled()
                await page.press("Escape")
        elif kind == "navigate_studio":
            target_url = str(action.get("url") or "")
            if not validate_studio_url(target_url, expected_channel_id):
                raise ValueError(f"refused non-Studio or cross-channel URL: {target_url}")
            self._check_cancelled()
            current_url = (await page.get_url()) or ""
            if current_url.rstrip("/") == target_url.rstrip("/"):
                reload_marker = f"spout_reload_{id(page)}_{asyncio.get_running_loop().time()}"
                marker_set = False
                try:
                    stamped = await self._eval_json(
                        page,
                        "(tok) => { window.__spoutReloadMarker = tok; return JSON.stringify({marked: window.__spoutReloadMarker === tok}); }",
                        reload_marker,
                    )
                    marker_set = bool(stamped.get("marked"))
                except (ConnectionError, StudioActionCancelled):
                    raise
                except Exception:
                    marker_set = False
                if hasattr(page, "reload"):
                    await page.reload()
                else:
                    reloaded_via_cdp = False
                    if self.session is not None and hasattr(self.session, "get_or_create_cdp_session"):
                        target_id = self._page_target_id(page)
                        cdp_session = await self.session.get_or_create_cdp_session(
                            target_id=target_id, focus=False
                        )
                        cdp_client = getattr(cdp_session, "cdp_client", None)
                        session_id = getattr(cdp_session, "session_id", None)
                        page_domain = getattr(getattr(cdp_client, "send", None), "Page", None)
                        if cdp_client is not None and session_id and hasattr(page_domain, "reload"):
                            await page_domain.reload(session_id=session_id)
                            reloaded_via_cdp = True
                    if not reloaded_via_cdp:
                        await page.goto(target_url)
                if marker_set:
                    reloaded = False
                    async for _ in self._poll(20, self._details_poll_interval, bounded=True):
                        try:
                            probe = await self._eval_json(
                                page,
                                "(tok) => JSON.stringify({still_old: window.__spoutReloadMarker === tok})",
                                reload_marker,
                            )
                            if not probe.get("still_old"):
                                reloaded = True
                                break
                        except (ConnectionError, StudioActionCancelled):
                            raise
                        except Exception:
                            # Old execution context torn down during navigation/reload.
                            reloaded = True
                            break
                    if not reloaded:
                        raise RuntimeError("Studio page did not reload after navigate_studio")
            else:
                await page.goto(target_url)
            await self._wait_for_new_tab_channel_or_gate(page, tab_id, target_url)
        elif kind == "retry_current_step":
            pass
        else:
            raise ValueError(f"unsupported Studio action kind: {kind}")

        return await self.inspect_state(tab_id)

    async def _wait_for_observation(self, page, script, channel_id, is_ready, *args):
        """Allow SPA navigation and data hydration within the read-only request budget."""
        last = {}
        try:
            async with asyncio.timeout(8):
                for attempt in range(min(32, self._details_max_polls)):
                    try:
                        last = await self._eval_json(page, script, *args)
                    except ConnectionError:
                        raise
                    except Exception:
                        # Evaluation may briefly fail while Chrome replaces the page context.
                        pass
                    active = last.get("active_channel_id")
                    if (
                        last.get("sign_in_required")
                        or last.get("verification_required")
                        or (active and channel_id and active != channel_id)
                        or (active and is_ready(last))
                    ):
                        return last
                    if attempt + 1 < min(32, self._details_max_polls):
                        await asyncio.sleep(self._details_poll_interval)
        except TimeoutError:
            pass
        return last

    async def check_evidence(self, req: dict[str, Any]) -> dict[str, Any]:
        cdp_url = str(req.get("cdp_url") or "")
        channel_id = str(req.get("channel_id") or "")
        tab_id = req.get("tab_id")
        draft_video_id = req.get("draft_video_id")
        task_token = str(req.get("task_token") or "")
        video_filename = str(req.get("video_filename") or "")
        expected_title = str(req.get("title") or "").strip()

        session = await self._ensure_session(cdp_url)
        original_checked = False

        # 1) Check the original attached task tab first (strictly requiring target channel match
        #    and consistency with any bound draft_video_id).
        original_page = None
        original_url = ""
        if isinstance(tab_id, str) and tab_id.strip():
            page = await self._find_page(tab_id.strip())
            if page is not None:
                original_page = page
                original_checked = True
                obs = await self.inspect_state(tab_id.strip())
                original_url = str(obs.get("url") or "")
                obs_ch = obs.get("active_channel_id")
                confirmed_vid = obs.get("confirmed_video_id")
                draft_vid = obs.get("draft_video_id")
                receipt_ok = bool(obs.get("receipt_confirmed")) and isinstance(confirmed_vid, str) and bool(VIDEO_ID_RE.match(confirmed_vid))
                candidate_vid = confirmed_vid if receipt_ok else draft_vid
                if (
                    obs_ch == channel_id
                    and isinstance(candidate_vid, str)
                    and VIDEO_ID_RE.match(candidate_vid)
                    and not obs.get("sign_in_required")
                    and not obs.get("verification_required")
                    and (draft_video_id is None or candidate_vid == draft_video_id)
                ):
                    return {
                        "original_tab_checked": True,
                        "channel_list_checked": False,
                        "channel_id": obs_ch,
                        "video_id": candidate_vid,
                        "task_linked": True,
                        "title_match_only": False,
                        "submission_confirmed": receipt_ok,
                        "upload_percent": obs.get("upload_percent"),
                        "displayed_schedule_rfc3339": obs.get("displayed_schedule_rfc3339"),
                        "detail": "verified from original Studio task tab",
                    }

        # 2) Inspect the target channel's Studio videos list. Check the original tab first when it
        #    is already on `/channel/<channel_id>/videos` and already has rendered video rows so we
        #    avoid spawning an extra tab or blocking on a fresh SPA navigation.
        videos_url = f"{STUDIO_ORIGIN}/channel/{channel_id}/videos/upload"
        list_data = None
        if original_page is not None and f"/channel/{channel_id}/videos" in original_url:
            candidate_data = await asyncio.wait_for(
                self._eval_json(original_page, INSPECT_CHANNEL_VIDEOS_JS), timeout=10.0
            )
            if (
                not candidate_data.get("sign_in_required")
                and not candidate_data.get("verification_required")
                and candidate_data.get("active_channel_id") == channel_id
                and (candidate_data.get("list_ready") or candidate_data.get("rows"))
            ):
                list_data = candidate_data

        if list_data is None:
            list_page = await asyncio.wait_for(session.new_page(videos_url), timeout=15.0)
            list_tab_id = self._page_target_id(list_page, len(self.pages_by_id) + 1)
            self.pages_by_id[list_tab_id] = list_page
            list_data = await self._wait_for_observation(
                list_page, INSPECT_CHANNEL_VIDEOS_JS, channel_id,
                lambda obs: obs.get("list_ready") or obs.get("rows"),
            )
        active_ch = list_data.get("active_channel_id")
        if (
            list_data.get("sign_in_required")
            or list_data.get("verification_required")
            or active_ch != channel_id
            or not (list_data.get("list_ready") or list_data.get("rows"))
        ):
            return {
                "original_tab_checked": original_checked,
                "channel_list_checked": False,
                "channel_id": active_ch,
                "video_id": None,
                "task_linked": False,
                "title_match_only": False,
                "submission_confirmed": False,
                "upload_percent": None,
                "displayed_schedule_rfc3339": None,
                "detail": f"could not verify target channel video list (active channel: {active_ch})",
            }

        rows = list_data.get("rows") or []
        title_only_candidate: str | None = None
        for row in rows:
            if not isinstance(row, dict):
                continue
            vid = row.get("video_id")
            if not isinstance(vid, str) or not VIDEO_ID_RE.match(vid):
                continue
            row_token = str(row.get("task_token") or "")
            row_filename = str(row.get("filename") or "")
            row_title = str(row.get("title") or "").strip()
            vis_text = str(row.get("visibility_text") or "").lower()
            sched_text = str(row.get("schedule_text") or "").strip()

            linked_by_draft = bool(draft_video_id and vid == draft_video_id)
            linked_by_token = bool(task_token and row_token == task_token)
            linked_by_file = bool(
                video_filename and row_filename and row_filename == video_filename and draft_video_id == vid
            )
            if linked_by_draft or linked_by_token or linked_by_file:
                row_text = str(row.get("row_text") or "").lower()
                is_draft_row = (
                    bool(row.get("has_edit_draft_button"))
                    or any(
                        d in vis_text
                        for d in ("draft", "edit draft", "草稿", "编辑草稿", "編輯草稿")
                    )
                    or any(
                        d in row_text
                        for d in ("edit draft", "编辑草稿", "編輯草稿")
                    )
                )
                confirmed = (
                    not is_draft_row
                    and any(
                        k in vis_text
                        for k in (
                            "private",
                            "unlisted",
                            "public",
                            "scheduled",
                            "私享",
                            "私人",
                            "不公开列出",
                            "不公開",
                            "公开",
                            "公開",
                            "定时发布",
                            "已定时",
                            "已排程",
                        )
                    )
                )
                return {
                    "original_tab_checked": original_checked,
                    "channel_list_checked": True,
                    "channel_id": active_ch,
                    "video_id": vid,
                    "task_linked": True,
                    "title_match_only": False,
                    "submission_confirmed": confirmed,
                    "upload_percent": None,
                    "displayed_schedule_rfc3339": sched_text if RFC3339_RE.match(sched_text) else None,
                    "detail": "matched task-linked video in target channel Studio list",
                }
            if expected_title and row_title == expected_title:
                title_only_candidate = vid

        if title_only_candidate is not None:
            return {
                "original_tab_checked": original_checked,
                "channel_list_checked": True,
                "channel_id": active_ch,
                "video_id": title_only_candidate,
                "task_linked": False,
                "title_match_only": True,
                "submission_confirmed": False,
                "upload_percent": None,
                "displayed_schedule_rfc3339": None,
                "detail": "found title-only match in channel list; insufficient without task linkage",
            }

        return {
            "original_tab_checked": original_checked,
            "channel_list_checked": True,
            "channel_id": active_ch,
            "video_id": None,
            "task_linked": False,
            "title_match_only": False,
            "submission_confirmed": False,
            "upload_percent": None,
            "displayed_schedule_rfc3339": None,
            "detail": "checked target channel Studio list; no task-linked video found",
        }

    @staticmethod
    def _has_verifiable_status(obs: dict[str, Any]) -> bool:
        return any(
            obs.get(key) is not None
            for key in ("processing_state", "publish_state", "visibility", "upload_percent", "checks_state")
        )

    async def query_status(self, req: dict[str, Any]) -> dict[str, Any]:
        cdp_url = str(req.get("cdp_url") or "")
        channel_id = str(req.get("channel_id") or "")
        tab_id = req.get("tab_id")
        video_id = req.get("video_id")
        if video_id is not None:
            if not isinstance(video_id, str) or not VIDEO_ID_RE.fullmatch(video_id.strip()):
                raise ValueError("invalid Studio video ID")
            video_id = video_id.strip()

        session = await self._ensure_session(cdp_url)
        page = None
        resolved_tab_id = tab_id
        if isinstance(tab_id, str) and tab_id.strip():
            page = await self._find_page(tab_id.strip())
        if page is None and video_id is not None:
            page = await session.new_page(f"{STUDIO_ORIGIN}/video/{video_id}/edit")
            resolved_tab_id = None
            try:
                st = await self._wait_for_observation(
                    page, INSPECT_LIVE_STATUS_JS, channel_id,
                    lambda obs: obs.get("video_id") == video_id and self._has_verifiable_status(obs),
                    video_id,
                )
            finally:
                await asyncio.wait_for(session.close_page(page), timeout=4.0)
        elif page is None:
            return {
                "live_verified": False,
                "cdp_url": cdp_url,
                "tab_id": resolved_tab_id,
                "channel_id": channel_id,
                "video_id": video_id,
                "upload_percent": None,
                "processing_state": None,
                "publish_state": None,
                "visibility": None,
                "scheduled_publish_at": None,
                "checks_state": None,
                "note": "no Studio tab or video ID available to query",
            }

        else:
            st = await self._eval_json(page, INSPECT_LIVE_STATUS_JS, video_id or "")
        active_ch = st.get("active_channel_id")
        obs_vid = st.get("video_id")
        sched_rfc3339 = parse_studio_schedule_to_rfc3339(
            st.get("schedule_date"),
            st.get("schedule_time"),
            st.get("schedule_tz"),
        )

        if st.get("sign_in_required") or st.get("verification_required"):
            return {
                "live_verified": False,
                "cdp_url": cdp_url,
                "tab_id": resolved_tab_id,
                "channel_id": active_ch,
                "video_id": obs_vid or video_id,
                "studio_url": f"{STUDIO_ORIGIN}/video/{video_id}/edit" if video_id else st.get("url"),
                "upload_percent": None,
                "processing_state": None,
                "publish_state": None,
                "visibility": None,
                "scheduled_publish_at": None,
                "checks_state": None,
                "note": "YouTube Studio requires sign-in or verification",
            }

        if not active_ch or (channel_id and active_ch != channel_id):
            return {
                "live_verified": False,
                "cdp_url": cdp_url,
                "tab_id": resolved_tab_id,
                "channel_id": active_ch,
                "video_id": obs_vid or video_id,
                "studio_url": f"{STUDIO_ORIGIN}/video/{video_id}/edit" if video_id else st.get("url"),
                "upload_percent": None,
                "processing_state": None,
                "publish_state": None,
                "visibility": None,
                "scheduled_publish_at": None,
                "checks_state": None,
                "note": f"Studio active channel ({active_ch}) could not be verified against target channel ({channel_id})",
            }

        has_verifiable_state = self._has_verifiable_status(st) or sched_rfc3339 is not None
        vid_matches = (video_id is None) or (obs_vid == video_id)
        live_verified = bool(obs_vid and vid_matches and has_verifiable_state)

        return {
            "live_verified": live_verified,
            "cdp_url": cdp_url,
            "tab_id": resolved_tab_id,
            "channel_id": active_ch,
            "video_id": obs_vid or video_id,
            "studio_url": f"{STUDIO_ORIGIN}/video/{obs_vid or video_id}/edit"
            if (obs_vid or video_id)
            else st.get("url"),
            "upload_percent": st.get("upload_percent"),
            "processing_state": st.get("processing_state"),
            "publish_state": st.get("publish_state"),
            "visibility": st.get("visibility"),
            "scheduled_publish_at": sched_rfc3339,
            "checks_state": st.get("checks_state"),
            "note": None
            if live_verified
            else "YouTube Studio page did not expose verifiable video state",
        }

    async def detach(self) -> dict[str, Any]:
        if self.session is not None:
            session = self.session
            self.session = None
            self.cdp_url = None
            self.pages_by_id.clear()
            # Verified in browser-use==0.13.14: stop() dispatches BrowserStopEvent(force=False)
            # which honors keep_alive=True and keeps the browser and tabs alive (unlike kill()).
            try:
                await asyncio.wait_for(session.stop(), timeout=4.0)
            except Exception:
                await self._cleanup_failed_session(session)
        return {"detached": True, "browser_kept_alive": True, "tab_kept_alive": True}
