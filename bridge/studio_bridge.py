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
    NEVER calls `session.kill()` or `session.close_page(...)`.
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
import sys
from datetime import datetime
from typing import Any
from urllib.parse import urlparse


STUDIO_ORIGIN = "https://studio.youtube.com"
ALLOWED_CDP_HOSTS = {"127.0.0.1", "localhost", "::1"}
CHANNEL_ID_RE = re.compile(r"^UC[A-Za-z0-9_-]{1,62}$")
VIDEO_ID_RE = re.compile(r"^[A-Za-z0-9_-]{4,32}$")
RFC3339_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:[Zz]|[+-]\d{2}:\d{2})$"
)
TZ_OFFSET_RE = re.compile(r"(?:UTC|GMT)?\s*([+-])\s*(\d{1,2})(?::?(\d{2}))?", re.IGNORECASE)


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
    if parsed.scheme != "https" or parsed.hostname != "studio.youtube.com":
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
    if hours > 0:
        return f"{hours}:{minutes:02d}:{secs:02d}"
    return f"{minutes}:{secs:02d}"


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


def _emit(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def _ok(data: Any) -> None:
    _emit({"ok": True, "data": data})


def _err(code: str, message: str) -> None:
    _emit({"ok": False, "code": code, "error": message})


_WIZARD_DOM_HELPERS_JS = r"""
    const norm = (s) => (s || "").replace(/\s+/g, " ").trim().toLowerCase();
    const isNav = (el) => Boolean(el && el.closest && el.closest("ytcp-navigation-drawer, nav"));
    const isVisible = (el) => {
        let cur = el;
        while (cur) {
            if (cur.hasAttribute && (cur.hasAttribute("hidden") || cur.getAttribute("aria-hidden") === "true")) return false;
            if (cur.style && (cur.style.display === "none" || cur.style.visibility === "hidden")) return false;
            if (typeof getComputedStyle === "function" && cur.tagName && cur.tagName !== "HTML") {
                const cs = getComputedStyle(cur);
                if (cs && (cs.display === "none" || cs.visibility === "hidden")) return false;
            }
            cur = cur.parentElement;
        }
        if (el && typeof el.getClientRects === "function") {
            const rects = el.getClientRects();
            if (!rects || rects.length === 0) return false;
        }
        return Boolean(el);
    };
    const isWizardDialogVisible = (dlg) => {
        if (!dlg) return false;
        const inner = dlg.querySelector ? dlg.querySelector('tp-yt-paper-dialog#dialog, tp-yt-paper-dialog') : null;
        if (inner) return isVisible(inner);
        return isVisible(dlg);
    };
    const hasNonZeroRect = (el) => {
        if (!el) return false;
        if (typeof el.getBoundingClientRect !== "function") return true;
        const r = el.getBoundingClientRect();
        return Boolean(r && r.width > 0 && r.height > 0);
    };
    const isDisabled = (el) => {
        if (!el) return true;
        const host = el.closest ? el.closest("ytcp-button, tp-yt-paper-item, button") : null;
        for (const node of [el, host]) {
            if (!node) continue;
            if (node.disabled === true) return true;
            if (node.hasAttribute && (node.hasAttribute("disabled") || node.getAttribute("aria-disabled") === "true")) return true;
        }
        return false;
    };
    const isCheckedRadio = (el) => Boolean(
        el && (el.hasAttribute("checked") || el.getAttribute("aria-checked") === "true" || el.checked === true)
    );
    const isUsable = (el) => Boolean(el && !isNav(el) && isVisible(el) && !isDisabled(el));
    const isFilePickerReady = () => {
        const inputs = document.querySelectorAll(
            'ytcp-uploads-dialog input[type="file"][name="Filedata"], ytcp-uploads-file-picker input[type="file"], input[type="file"][name="Filedata"]'
        );
        for (const input of inputs) {
            const host = input.closest ? input.closest("ytcp-uploads-dialog, ytcp-uploads-file-picker") : null;
            if (!host || isVisible(host)) return true;
        }
        const picker = document.querySelector("ytcp-uploads-file-picker");
        return Boolean(picker && isVisible(picker));
    };
    const UPLOAD_MENU_LABELS = new Set(["upload videos", "上传视频"]);
    const clickUploadMenuItem = () => {
        const menus = document.querySelectorAll(
            "tp-yt-paper-dialog.ytcp-text-menu, ytcp-text-menu, tp-yt-paper-listbox.ytcp-text-menu, tp-yt-iron-dropdown"
        );
        for (const menu of menus) {
            if (isNav(menu) || !isVisible(menu)) continue;
            const byTestId = menu.querySelectorAll('[test-id="upload"], [test-id="upload-videos-menu-item"]');
            for (const item of byTestId) {
                if (isUsable(item)) {
                    item.click();
                    return true;
                }
            }
            const items = menu.querySelectorAll('tp-yt-paper-item, [role="menuitem"], button');
            for (const item of items) {
                if (!isUsable(item)) continue;
                const aria = norm(item.getAttribute && item.getAttribute("aria-label"));
                const text = norm(item.textContent);
                if (UPLOAD_MENU_LABELS.has(aria) || UPLOAD_MENU_LABELS.has(text)) {
                    item.click();
                    return true;
                }
            }
        }
        return false;
    };
"""


OPEN_UPLOAD_WIZARD_TRIGGER_JS = (
    "() => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    let trigger = null;
    const headers = document.querySelectorAll("header, ytcp-header");
    for (const hdr of headers) {
        if (!isVisible(hdr)) continue;
        const scoped = hdr.querySelectorAll(".ytcpAppHeaderCreateIcon button, .ytcpAppHeaderCreateIcon");
        for (const cand of scoped) {
            if (isUsable(cand)) {
                trigger = cand;
                break;
            }
        }
        if (trigger) break;
    }
    if (!trigger) {
        const legacy = document.querySelectorAll('#create-icon, ytcp-button#upload-icon, [test-id="upload-icon"]');
        for (const cand of legacy) {
            if (isUsable(cand)) {
                trigger = cand;
                break;
            }
        }
    }
    if (!trigger) {
        const CREATE_LABELS = new Set(["create", "创建", "upload videos", "上传视频"]);
        for (const hdr of headers) {
            if (!isVisible(hdr)) continue;
            const buttons = hdr.querySelectorAll("button, ytcp-button");
            for (const cand of buttons) {
                if (!isUsable(cand)) continue;
                const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
                const text = norm(cand.textContent);
                if (CREATE_LABELS.has(aria) || CREATE_LABELS.has(text)) {
                    trigger = cand;
                    break;
                }
            }
            if (trigger) break;
        }
    }
    if (!trigger) {
        return JSON.stringify({ok: false, error: "missing upload trigger in Studio header (Create / #create-icon / #upload-icon)"});
    }
    trigger.click();
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    if (clickUploadMenuItem()) {
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting"});
}"""
)


POLL_UPLOAD_WIZARD_JS = (
    "(menuAlreadyClicked) => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    if (!menuAlreadyClicked && clickUploadMenuItem()) {
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting"});
}"""
)


POLL_POST_FILE_READY_JS = (
    "() => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    const postFileTransitionReady = true;
    const dlg = document.querySelector("ytcp-uploads-dialog");
    const dlgOpen = Boolean(dlg && isWizardDialogVisible(dlg));
    const root = dlgOpen ? dlg : document;
    const boxes = [...root.querySelectorAll('#textbox[contenteditable="true"]')].filter(isUsable);
    const titleBox = boxes[0]
        || [...root.querySelectorAll('[aria-label*="title" i][contenteditable="true"], [aria-label*="标题"][contenteditable="true"], [aria-label*="標題"][contenteditable="true"], input[name="title"]')].find(isUsable)
        || null;
    const descBox = boxes[1]
        || [...root.querySelectorAll('[aria-label*="description" i][contenteditable="true"], [aria-label*="说明"][contenteditable="true"], [aria-label*="介绍"][contenteditable="true"], [aria-label*="說明"][contenteditable="true"], textarea[name="description"]')].find(isUsable)
        || null;
    const link = root.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
    const propVid = dlgOpen && (
        (typeof dlg.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(dlg.videoId.trim()))
        || (dlg.video && typeof dlg.video === "object" && typeof (dlg.video.videoId || dlg.video.id) === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(String(dlg.video.videoId || dlg.video.id).trim()))
    );
    const hasDraftId = Boolean(
        propVid
        || (dlgOpen && link && /(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/.test(link.getAttribute("href") || ""))
    );
    const pickerEl = document.querySelector('ytcp-uploads-file-picker, input[type="file"][name="Filedata"]');
    const pickerHost = pickerEl && pickerEl.closest ? pickerEl.closest("ytcp-uploads-dialog, ytcp-uploads-file-picker") : pickerEl;
    const hasFilePicker = Boolean(pickerEl && (!pickerHost || isWizardDialogVisible(pickerHost)) && !titleBox);
    let activeStepId = null;
    if (dlgOpen) {
        const activeBadge = dlg.querySelector('ytcp-stepper [active], [step-id][active], [aria-current="step"]');
        if (activeBadge) {
            activeStepId = (activeBadge.getAttribute("test-id") || activeBadge.getAttribute("step-id") || activeBadge.textContent || "").trim();
        }
    }
    return JSON.stringify({
        ok: postFileTransitionReady,
        dialog_open: dlgOpen,
        active_step: activeStepId,
        has_title: Boolean(titleBox),
        has_desc: Boolean(descBox),
        has_draft_id: hasDraftId,
        has_file_picker: hasFilePicker
    });
}"""
)


CLICK_DETAILS_STEP_JS = (
    "() => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    const dlg = document.querySelector("ytcp-uploads-dialog");
    if (!dlg || !isWizardDialogVisible(dlg)) {
        return JSON.stringify({ok: false, clicked: false});
    }
    const candidates = dlg.querySelectorAll('ytcp-stepper [test-id="DETAILS"], ytcp-stepper #step-badge-0, [step-id="DETAILS"]');
    for (const btn of candidates) {
        if (isUsable(btn) && hasNonZeroRect(btn)) {
            btn.click();
            return JSON.stringify({ok: true, clicked: true});
        }
    }
    return JSON.stringify({ok: false, clicked: false});
}"""
)


REOPEN_DRAFT_JS = (
    "(expectedVideoId) => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    const extractRowVideoId = (row) => {
        if (!row) return null;
        const fromAttr = row.getAttribute && row.getAttribute("data-video-id");
        if (fromAttr) return String(fromAttr).trim();
        if (typeof row.videoId === "string" && row.videoId.trim()) return row.videoId.trim();
        if (row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) return row.video.videoId.trim();
        const link = row.querySelector ? row.querySelector('a[href*="/video/"], a[href*="youtu.be/"]') : null;
        if (link) {
            const m = (link.getAttribute("href") || "").match(/(?:\/video\/|youtu\.be\/)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        return null;
    };
    const dlg = document.querySelector("ytcp-uploads-dialog");
    if (dlg && isWizardDialogVisible(dlg)) {
        const dlgPropVid = (typeof dlg.videoId === "string" && dlg.videoId.trim())
            || (dlg.video && typeof dlg.video === "object" && String(dlg.video.videoId || dlg.video.id || "").trim())
            || null;
        if (dlgPropVid === expectedVideoId) {
            return JSON.stringify({ok: true, status: "ready"});
        }
        const link = dlg.querySelector('a#video-link[href*="youtu.be/"], a[href*="youtu.be/"], a[href*="/video/"]');
        const m = link ? (link.getAttribute("href") || "").match(/(?:youtu\.be\/|\/video\/)([A-Za-z0-9_-]{4,32})/) : null;
        if (m && m[1] === expectedVideoId) {
            return JSON.stringify({ok: true, status: "ready"});
        }
    }
    const rows = document.querySelectorAll("ytcp-video-row, [data-video-id]");
    let matchedRow = null;
    for (const row of rows) {
        if (extractRowVideoId(row) === expectedVideoId) {
            matchedRow = row;
            break;
        }
    }
    if (!matchedRow) {
        return JSON.stringify({ok: false, error: `exact draft row for video '${expectedVideoId}' not found in Studio content list`});
    }
    const EDIT_DRAFT_LABELS = new Set(["编辑草稿", "edit draft", "編輯草稿"]);
    const scopedBtns = matchedRow.querySelectorAll(".edit-draft-button button, .edit-draft-button");
    let editBtn = null;
    for (const cand of scopedBtns) {
        if (isUsable(cand) && hasNonZeroRect(cand)) {
            editBtn = cand;
            break;
        }
    }
    if (!editBtn) {
        const allBtns = matchedRow.querySelectorAll("button, ytcp-button");
        for (const cand of allBtns) {
            if (!isUsable(cand) || !hasNonZeroRect(cand)) continue;
            const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
            const text = norm(cand.textContent);
            if (EDIT_DRAFT_LABELS.has(aria) || EDIT_DRAFT_LABELS.has(text)) {
                editBtn = cand;
                break;
            }
        }
    }
    if (!editBtn) {
        return JSON.stringify({ok: false, error: `visible Edit draft button not found on row for video '${expectedVideoId}'`});
    }
    editBtn.click();
    return JSON.stringify({ok: true, status: "clicked"});
}"""
)


FILL_BASIC_DETAILS_JS = (
    "(title, desc, audience) => {"
    + _WIZARD_DOM_HELPERS_JS
    + r"""
    const dlg = document.querySelector("ytcp-uploads-dialog");
    const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
    const boxes = [...root.querySelectorAll('#textbox[contenteditable="true"]')].filter(isUsable);
    const titleBox = boxes[0]
        || [...root.querySelectorAll('[aria-label*="title" i][contenteditable="true"], [aria-label*="标题"][contenteditable="true"], [aria-label*="標題"][contenteditable="true"], input[name="title"]')].find(isUsable)
        || null;
    if (!titleBox) return JSON.stringify({ok: false, error: "missing title input in Studio details step"});
    if (titleBox.tagName === "INPUT" || titleBox.tagName === "TEXTAREA") titleBox.value = title;
    else titleBox.textContent = title;
    titleBox.dispatchEvent(new Event("input", {bubbles: true}));
    titleBox.dispatchEvent(new Event("change", {bubbles: true}));

    const descBox = boxes[1]
        || [...root.querySelectorAll('[aria-label*="description" i][contenteditable="true"], [aria-label*="说明"][contenteditable="true"], [aria-label*="介绍"][contenteditable="true"], [aria-label*="說明"][contenteditable="true"], textarea[name="description"]')].find(isUsable)
        || null;
    if (desc && !descBox) return JSON.stringify({ok: false, error: "missing description input in Studio details step"});
    if (descBox) {
        if (descBox.tagName === "INPUT" || descBox.tagName === "TEXTAREA") descBox.value = desc;
        else descBox.textContent = desc;
        descBox.dispatchEvent(new Event("input", {bubbles: true}));
        descBox.dispatchEvent(new Event("change", {bubbles: true}));
    }

    // Apply explicit COPPA / Made for Kids audience intent when the Studio audience radio group is present
    // (or fail closed when explicitly requesting made_for_kids and controls are missing).
    if (audience === "made_for_kids" || audience === "not_made_for_kids") {
        const mfkRadio = root.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_MFK"]');
        const notMfkRadio = root.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_NOT_MFK"]');
        const hasAudienceGroup = Boolean(mfkRadio || notMfkRadio);
        const targetName = audience === "made_for_kids"
            ? "VIDEO_MADE_FOR_KIDS_MFK"
            : "VIDEO_MADE_FOR_KIDS_NOT_MFK";
        const radio = audience === "made_for_kids" ? mfkRadio : notMfkRadio;
        if (hasAudienceGroup || audience === "made_for_kids") {
            if (!radio || !isUsable(radio)) {
                return JSON.stringify({ok: false, error: `missing required audience control (${targetName})`});
            }
            const alreadyChecked = radio.hasAttribute("checked") || radio.getAttribute("aria-checked") === "true" || radio.checked === true;
            if (!alreadyChecked) radio.click();
        }
    }
    return JSON.stringify({ok: true});
}"""
)


INSPECT_STATE_JS = r"""() => {
    const href = window.location.href || "";
    const title = document.title || "";
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    const isSignIn = href.includes("accounts.google.com") || /sign in/i.test(title) || Boolean(document.querySelector('input[type="email"][name="identifier"]'));
    const isVerify = /verify it'?s you|confirm your identity|2-step verification|additional verification/i.test(bodyText);

    let channelId = null;
    const chanMatch = href.match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
    if (chanMatch) channelId = chanMatch[1];
    if (!channelId && window.ytcfg && typeof window.ytcfg.get === "function") {
        channelId = window.ytcfg.get("CHANNEL_ID") || null;
    }
    if (!channelId) {
        const chAttr = document.querySelector('[data-channel-id]');
        if (chAttr) channelId = chAttr.getAttribute('data-channel-id') || null;
    }
    if (!channelId) {
        const chLink = document.querySelector('a[href*="/channel/UC"]');
        if (chLink) {
            const lm = (chLink.getAttribute('href') || "").match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
            if (lm) channelId = lm[1];
        }
    }

    const isVisible = (el) => {
        let cur = el;
        while (cur) {
            if (cur.hasAttribute && (cur.hasAttribute("hidden") || cur.getAttribute("aria-hidden") === "true")) return false;
            if (cur.style && (cur.style.display === "none" || cur.style.visibility === "hidden")) return false;
            if (typeof getComputedStyle === "function" && cur.tagName && cur.tagName !== "HTML") {
                const cs = getComputedStyle(cur);
                if (cs && (cs.display === "none" || cs.visibility === "hidden")) return false;
            }
            cur = cur.parentElement;
        }
        if (el && typeof el.getClientRects === "function") {
            const rects = el.getClientRects();
            if (!rects || rects.length === 0) return false;
        }
        return Boolean(el);
    };

    const isWizardDialogVisible = (dlg) => {
        if (!dlg) return false;
        const inner = dlg.querySelector ? dlg.querySelector('tp-yt-paper-dialog#dialog, tp-yt-paper-dialog') : null;
        if (inner) return isVisible(inner);
        return isVisible(dlg);
    };

    const isCheckedRadio = (el) => Boolean(
        el && (el.hasAttribute("checked") || el.getAttribute("aria-checked") === "true" || el.checked === true)
    );

    const extractVideoId = (root, allowThumbImg = false) => {
        if (!root) return null;
        if (typeof root.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(root.videoId.trim())) {
            return root.videoId.trim();
        }
        if (root.video && typeof root.video === "object") {
            const rv = root.video.videoId || root.video.id;
            if (typeof rv === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(rv.trim())) {
                return rv.trim();
            }
        }
        const primaryLink = root.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="]');
        const link = primaryLink || root.querySelector('a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
        if (link) {
            const lh = link.getAttribute("href") || "";
            const m = lh.match(/(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        const shareInput = root.querySelector('input[value*="youtu.be/"], input[value*="youtube.com/watch?v="]');
        if (shareInput) {
            const m = (shareInput.value || "").match(/(?:youtu\.be\/|v=)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        if (allowThumbImg) {
            const thumb = root.querySelector('img[src*="/vi/"]');
            if (thumb) {
                const tm = (thumb.getAttribute("src") || "").match(/\/vi\/([A-Za-z0-9_-]{4,32})\//);
                if (tm) return tm[1];
            }
        }
        return null;
    };

    // Scope draftVideoId strictly to the active visible upload wizard container or a /video/<id> URL.
    // Ignore stale closed ytcp-uploads-dialog instances whose inner tp-yt-paper-dialog is hidden.
    let draftVideoId = null;
    const urlVidMatch = href.match(/\/video\/([A-Za-z0-9_-]{4,32})/);
    if (urlVidMatch) draftVideoId = urlVidMatch[1];
    const wizardRoot = document.querySelector(
        'ytcp-uploads-dialog, [test-id="uploads-dialog"], ytcp-uploads-video-link, .video-url-fadeable'
    );
    const wizardVisible = Boolean(wizardRoot && isWizardDialogVisible(wizardRoot));
    if (!draftVideoId && wizardVisible) {
        draftVideoId = extractVideoId(wizardRoot, false);
    }

    // Scope receipt detection strictly to a VISIBLE post-submit confirmation dialog with
    // platform-specific positive save/publish/schedule confirmation AND a video ID inside that dialog.
    // Handles both ytcp-video-share-dialog and ytcp-uploads-still-processing-dialog (real Chrome 158
    // private/processing save receipt, which exposes videoId + video.draftStatus="DRAFT_STATUS_NONE"
    // without an anchor link). Generic uploading/draft text must never confirm an unsubmitted draft.
    const receiptCandidates = document.querySelectorAll(
        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
    );
    let receiptDialog = null;
    for (const candidate of receiptCandidates) {
        if (isWizardDialogVisible(candidate)) {
            receiptDialog = candidate;
            break;
        }
    }
    let receiptConfirmed = false;
    let confirmedVideoId = null;
    if (receiptDialog) {
        const dText = receiptDialog.innerText || "";
        const spVideo = receiptDialog.video && typeof receiptDialog.video === "object" ? receiptDialog.video : null;
        const spDraftStatus = spVideo && typeof spVideo.draftStatus === "string" ? spVideo.draftStatus : null;
        const explicitNonDraft = spDraftStatus === "DRAFT_STATUS_NONE";
        const explicitStillDraft = Boolean(spDraftStatus && spDraftStatus !== "DRAFT_STATUS_NONE");
        if (spVideo && typeof spVideo.channelId === "string" && /^UC[A-Za-z0-9_-]{1,62}$/.test(spVideo.channelId)) {
            channelId = spVideo.channelId;
        }
        const isStillProcessingDialog = receiptDialog.tagName === "YTCP-UPLOADS-STILL-PROCESSING-DIALOG";
        const hasPositiveReceipt = /video published|video saved|video scheduled|your video will be published|your video is set to (?:private|unlisted|public)|视频已发布|视频已保存|视频已设为定时发布|视频将于.+发布|你的视频已设为(?:私享|不公开列出|公开)|影片已發布|影片已儲存|你的影片已設為(?:私人|不公開|公開)/i.test(dText)
            || (isStillProcessingDialog && /video processing|still processing.*(?:private|unlisted|public) video|正在处理视频|系统仍在处理你(?:私享|不公开列出|公开)视频|正在處理影片|系統仍在處理你(?:私人|不公開|公開)影片/i.test(dText));
        const isDraftOnly = explicitStillDraft
            || (/\bdraft\b|草稿/i.test(dText) && !explicitNonDraft && !/video published|video scheduled|视频已发布|视频已设为定时发布|影片已發布/i.test(dText));
        const dialogVid = extractVideoId(receiptDialog, true);
        if ((hasPositiveReceipt || explicitNonDraft) && !isDraftOnly && dialogVid) {
            receiptConfirmed = true;
            confirmedVideoId = dialogVid;
        }
    }

    // Detect active Studio wizard step from stepper badges / active step panels (English + zh-Hans/zh-Hant).
    const normalizeStep = (raw) => {
        const s = (raw || "").toLowerCase();
        if (s.includes("detail") || s.includes("详细") || s.includes("详情") || s.includes("詳細")) return "details";
        if (s.includes("monetiz") || s.includes("获利") || s.includes("创收") || s.includes("營利")) return "monetization";
        if (s.includes("suitab") || s.includes("rating") || s.includes("广告适宜性") || s.includes("廣告適宜性")) return "ad_suitability";
        if (s.includes("element") || s.includes("视频元素") || s.includes("影片元素")) return "elements";
        if (s.includes("check") || s.includes("检查") || s.includes("檢查")) return "checks";
        if (s.includes("visib") || s.includes("review") || s.includes("公开范围") || s.includes("浏览权限") || s.includes("公開範圍")) return "visibility";
        if (s.includes("upload") || s.includes("上传") || s.includes("上傳")) return "upload";
        return null;
    };
    let wizardStep = null;
    const activeBadge = document.querySelector(
        'ytcp-stepper [active], ytcp-stepper [state="active"], [step-id][active], [step-id][selected], [aria-current="step"], .step-badge[active]'
    );
    if (activeBadge && isVisible(activeBadge)) {
        wizardStep = normalizeStep(
            activeBadge.getAttribute("step-id")
            || activeBadge.getAttribute("test-id")
            || activeBadge.getAttribute("id")
            || activeBadge.textContent
        );
    }
    if (!wizardStep && wizardVisible && wizardRoot.querySelector('ytcp-uploads-file-picker, input[type="file"][name="Filedata"]')) {
        wizardStep = "upload";
    }

    // Detect Studio transfer percentage conservatively:
    // - Ignore hidden progressbars and top-of-dialog loading bars (value="0" outside ytcp-video-upload-progress).
    // - Ignore media slider progressbars (tp-yt-paper-slider / #sliderBar volume=100%).
    // - Read localized upload progress and #uploading-tooltip ("视频上传完毕") without confusing checks %.
    let uploadPercent = null;
    const progressCandidates = document.querySelectorAll(
        'ytcp-video-upload-progress [aria-valuenow], tp-yt-paper-progress[value], [role="progressbar"][aria-valuenow]'
    );
    for (const el of progressCandidates) {
        if (!isVisible(el)) continue;
        if (el.id === "sliderBar" || (el.closest && el.closest("tp-yt-paper-slider"))) continue;
        const val = parseInt(el.getAttribute("aria-valuenow") || el.getAttribute("value") || "", 10);
        if (Number.isNaN(val)) continue;
        const inUploadProgress = Boolean(el.closest && el.closest("ytcp-video-upload-progress"));
        if (!inUploadProgress && el.tagName === "TP-YT-PAPER-PROGRESS" && val === 0) {
            continue;
        }
        uploadPercent = Math.max(0, Math.min(100, val));
        break;
    }
    if (uploadPercent === null) {
        const progressEl = document.querySelector("ytcp-video-upload-progress");
        const tooltipEl = document.querySelector("ytcp-video-upload-progress #uploading-tooltip, #uploading-tooltip");
        const progressText = [
            progressEl ? (progressEl.innerText || progressEl.textContent || "") : "",
            tooltipEl ? (tooltipEl.textContent || "") : "",
            wizardVisible ? (wizardRoot.innerText || "") : "",
            bodyText
        ].join(" ");
        const pctMatch = progressText.match(/(\d{1,3})%\s*(?:uploaded|uploading|已上传|上传中|已上傳|上傳中)/i)
            || progressText.match(/(?:已上传|正在上传|已上傳|正在上傳)\s*[:：]?\s*(\d{1,3})%/i);
        if (pctMatch) {
            uploadPercent = Math.max(0, Math.min(100, parseInt(pctMatch[1], 10)));
        } else if (receiptConfirmed || /upload complete|checks complete|finished processing|视频上传完毕|上传完毕|上传完成|检查完毕|处理完毕|影片上傳完畢|上傳完畢|上傳完成/i.test(progressText)) {
            uploadPercent = 100;
        }
    }

    const stepScope = wizardVisible ? wizardRoot : document;
    const hasVisibleMatch = (root, sel) => {
        for (const el of root.querySelectorAll(sel)) {
            if (isVisible(el)) return true;
        }
        return false;
    };
    const monetizationEnabled = hasVisibleMatch(
        stepScope,
        '[test-id="MONETIZATION"], #step-badge-MONETIZATION, ytcp-video-monetization-edit-dialog, ytcp-video-monetization'
    );
    const adSuitabilityRequired = hasVisibleMatch(
        stepScope,
        '[test-id="CONTENT_RATINGS"], #step-badge-CONTENT_RATINGS, ytcp-uploads-content-ratings'
    );

    // Detect COPPA / Made for Kids audience classification state (without guessing).
    const audienceRoot = wizardVisible ? wizardRoot : document;
    const mfkRadio = audienceRoot.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_MFK"]');
    const notMfkRadio = audienceRoot.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_NOT_MFK"]');
    const audienceRequired = Boolean((mfkRadio && isVisible(mfkRadio)) || (notMfkRadio && isVisible(notMfkRadio)));
    let displayedAudience = null;
    if (mfkRadio && isCheckedRadio(mfkRadio)) displayedAudience = "made_for_kids";
    else if (notMfkRadio && isCheckedRadio(notMfkRadio)) displayedAudience = "not_made_for_kids";

    // Detect selected visibility radio button (only when visible, never from stale closed dialog).
    let displayedVisibility = null;
    for (const [name, out] of [["PRIVATE", "private"], ["UNLISTED", "unlisted"], ["PUBLIC", "public"]]) {
        const radio = stepScope.querySelector(`tp-yt-paper-radio-button[name="${name}"]`);
        if (radio && isVisible(radio) && isCheckedRadio(radio)) {
            displayedVisibility = out;
            break;
        }
    }

    if (receiptDialog) {
        const actual = receiptDialog.video?.visibility?.userSetVisibility;
        const text = (receiptDialog.innerText || "").toLowerCase();
        displayedVisibility = null;
        if (/PRIVATE$/.test(actual || "")) displayedVisibility = "private";
        else if (/UNLISTED$/.test(actual || "")) displayedVisibility = "unlisted";
        else if (/PUBLIC$/.test(actual || "")) displayedVisibility = "public";
        else if (/(?:set to|processing).*\bprivate\b|(?:已设为|处理你)私享|(?:已設為|處理你)私人/.test(text)) displayedVisibility = "private";
        else if (/(?:set to|processing).*\bunlisted\b|(?:已设为|处理你)不公开列出|(?:已設為|處理你)不公開/.test(text)) displayedVisibility = "unlisted";
        else if (/video published|set to public|视频已发布|影片已發布/.test(text)) displayedVisibility = "public";
    }

    // Read Studio's real displayed schedule date, time, and timezone controls.
    // When a post-submit receipt dialog is visible, read schedule evidence ONLY from inside
    // that dialog (not stale background controls); if the receipt dialog omits date fields,
    // return nulls so the Rust orchestrator preserves the pre-submit verified instant.
    const firstVisible = (root, sel) => {
        for (const el of root.querySelectorAll(sel)) {
            if (isVisible(el)) return el;
        }
        return null;
    };
    let scheduleDate = null;
    let scheduleTime = null;
    let scheduleTz = null;
    if (receiptDialog) {
        const dEl = receiptDialog.querySelector('[test-id="schedule-date"]');
        const tEl = receiptDialog.querySelector('[test-id="schedule-time"]');
        const zEl = receiptDialog.querySelector('[test-id="schedule-timezone"]');
        scheduleDate = dEl ? (dEl.value || dEl.textContent || "").trim() || null : null;
        scheduleTime = tEl ? (tEl.value || tEl.textContent || "").trim() || null : null;
        scheduleTz = zEl ? (zEl.value || zEl.getAttribute("data-timezone-offset") || zEl.textContent || "").trim() || null : null;
    } else {
        const scheduleRadio = firstVisible(stepScope, '#schedule-radio-button, tp-yt-paper-radio-button[name="SCHEDULE"]');
        const scheduleSelected = Boolean(scheduleRadio && isCheckedRadio(scheduleRadio));
        const dateInput = firstVisible(stepScope, '#datepicker-trigger input, ytcp-date-picker input, input[aria-label*="date" i], input[aria-label*="日期"]');
        const timeInput = firstVisible(stepScope, '#time-of-day-trigger input, input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
        const tzEl = firstVisible(stepScope, '#timezone-select-button, ytcp-timezone-select, select[aria-label*="time zone" i], select[aria-label*="时区"], select[aria-label*="時區"], .timezone-label, [aria-label*="time zone" i], [aria-label*="时区"]');
        scheduleDate = scheduleSelected && dateInput ? (dateInput.value || dateInput.textContent || "").trim() || null : null;
        scheduleTime = scheduleSelected && timeInput ? (timeInput.value || timeInput.textContent || "").trim() || null : null;
        scheduleTz = scheduleSelected && tzEl ? (tzEl.value || tzEl.getAttribute("data-timezone-offset") || tzEl.textContent || "").trim() || null : null;
    }

    // Detect predefined multi-branch options when multiple selectable branches are present.
    const availableBranches = [];
    const seenBranches = new Set();
    const addBranch = (id, label) => {
        if (!id || seenBranches.has(id)) return;
        seenBranches.add(id);
        availableBranches.push({ id, label: (label || id).trim().slice(0, 120) });
    };
    stepScope.querySelectorAll('[data-branch-id]').forEach((el) => {
        if (isVisible(el)) {
            addBranch(el.getAttribute('data-branch-id'), el.getAttribute('aria-label') || el.textContent);
        }
    });
    if (availableBranches.length === 0 && wizardStep === "monetization") {
        const autoEl = firstVisible(stepScope, '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]');
        const manualEl = firstVisible(stepScope, '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]');
        if (autoEl && manualEl) {
            addBranch("auto_midrolls", autoEl.textContent || "Automatic mid-roll placements");
            addBranch("manual_midroll_editor", manualEl.textContent || "Manual mid-roll timestamp editor");
        }
    }

    let dialogText = null;
    for (const dlg of document.querySelectorAll('ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"]')) {
        if (dlg === receiptDialog || dlg === wizardRoot) continue;
        if (receiptDialog && receiptDialog.contains && receiptDialog.contains(dlg)) continue;
        if (wizardRoot && wizardRoot.contains && wizardRoot.contains(dlg) && dlg.id === "dialog") continue;
        if (isVisible(dlg)) {
            const txt = (dlg.innerText || "").trim().slice(0, 300);
            if (txt) {
                dialogText = txt;
                break;
            }
        }
    }

    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        verification_detail: isVerify ? "Google account verification challenge detected" : null,
        wizard_step: wizardStep,
        upload_percent: uploadPercent,
        monetization_enabled: monetizationEnabled,
        ad_suitability_required: adSuitabilityRequired,
        draft_video_id: draftVideoId,
        confirmed_video_id: confirmedVideoId,
        receipt_confirmed: receiptConfirmed,
        displayed_visibility: displayedVisibility,
        audience_required: audienceRequired,
        displayed_audience: displayedAudience,
        schedule_date: scheduleDate,
        schedule_time: scheduleTime,
        schedule_tz: scheduleTz,
        available_branches: availableBranches,
        dialog_message: dialogText || null,
        page_summary: bodyText.slice(0, 500)
    });
}"""


INSPECT_CHANNEL_VIDEOS_JS = r"""() => {
    const href = window.location.href || "";
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    const isSignIn = href.includes("accounts.google.com") || /sign in/i.test(document.title || "");
    const isVerify = /verify it'?s you|confirm your identity|2-step verification/i.test(bodyText);
    let channelId = null;
    const chanMatch = href.match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
    if (chanMatch) channelId = chanMatch[1];
    if (!channelId && window.ytcfg && typeof window.ytcfg.get === "function") {
        channelId = window.ytcfg.get("CHANNEL_ID") || null;
    }

    const rows = [];
    document.querySelectorAll('ytcp-video-row, [data-video-id]').forEach((row) => {
        let vid = row.getAttribute('data-video-id') || null;
        if (!vid && typeof row.videoId === "string" && row.videoId.trim()) {
            vid = row.videoId.trim();
        }
        if (!vid && row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) {
            vid = row.video.videoId.trim();
        }
        if (!vid) {
            const link = row.querySelector('a[href*="/video/"]');
            if (link) {
                const m = (link.getAttribute('href') || "").match(/\/video\/([A-Za-z0-9_-]{4,32})/);
                if (m) vid = m[1];
            }
        }
        const titleEl = row.querySelector('#video-title, a#video-title, [test-id="video-title"]');
        const visEl = row.querySelector('.visibility-label, [test-id="visibility-label"], #visibility-text, ytcp-video-list-cell-visibility .label-span, .label-span');
        const schedEl = row.querySelector('.schedule-date-label, [test-id="schedule-label"]');
        const hasEditDraftBtn = Boolean(
            row.querySelector('.edit-draft-button, [test-id="edit-draft-button"]')
            || Array.from(row.querySelectorAll('ytcp-button, button')).some((btn) => /^(?:edit draft|编辑草稿|編輯草稿)$/i.test((btn.textContent || "").trim()))
        );
        const rowText = (row.innerText || "").trim();
        rows.push({
            video_id: vid,
            title: titleEl ? (titleEl.textContent || "").trim() : "",
            filename: row.getAttribute('data-filename') || "",
            task_token: row.getAttribute('data-task-token') || "",
            visibility_text: visEl ? (visEl.textContent || "").trim() : "",
            schedule_text: schedEl ? (schedEl.textContent || "").trim() : "",
            has_edit_draft_button: hasEditDraftBtn,
            row_text: rowText.slice(0, 400)
        });
    });

    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        rows: rows
    });
}"""


INSPECT_LIVE_STATUS_JS = r"""(expectedVideoId) => {
    const href = window.location.href || "";
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    const isSignIn = href.includes("accounts.google.com") || /sign in/i.test(document.title || "");
    const isVerify = /verify it'?s you|confirm your identity|2-step verification/i.test(bodyText);
    let channelId = null;
    const chanMatch = href.match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
    if (chanMatch) channelId = chanMatch[1];
    if (!channelId && window.ytcfg && typeof window.ytcfg.get === "function") {
        channelId = window.ytcfg.get("CHANNEL_ID") || null;
    }
    if (!channelId) {
        const chAttr = document.querySelector('[data-channel-id]');
        if (chAttr) channelId = chAttr.getAttribute('data-channel-id') || null;
    }

    const isVisible = (el) => {
        let cur = el;
        while (cur) {
            if (cur.hasAttribute && (cur.hasAttribute("hidden") || cur.getAttribute("aria-hidden") === "true")) return false;
            if (cur.style && (cur.style.display === "none" || cur.style.visibility === "hidden")) return false;
            if (typeof getComputedStyle === "function" && cur.tagName && cur.tagName !== "HTML") {
                const cs = getComputedStyle(cur);
                if (cs && (cs.display === "none" || cs.visibility === "hidden")) return false;
            }
            cur = cur.parentElement;
        }
        if (el && typeof el.getClientRects === "function") {
            const rects = el.getClientRects();
            if (!rects || rects.length === 0) return false;
        }
        return Boolean(el);
    };
    const isWizardDialogVisible = (dlg) => {
        if (!dlg) return false;
        const inner = dlg.querySelector ? dlg.querySelector('tp-yt-paper-dialog#dialog, tp-yt-paper-dialog') : null;
        if (inner) return isVisible(inner);
        return isVisible(dlg);
    };

    const openWizard = document.querySelector("ytcp-uploads-dialog");
    let openShareDialog = null;
    for (const cand of document.querySelectorAll(
        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
    )) {
        if (isWizardDialogVisible(cand)) {
            openShareDialog = cand;
            break;
        }
    }
    const inOpenDraftWizard = Boolean(openWizard && isWizardDialogVisible(openWizard) && !openShareDialog);

    let videoId = null;
    const vidMatch = href.match(/\/video\/([A-Za-z0-9_-]{4,32})/);
    if (vidMatch) videoId = vidMatch[1];
    if (!videoId && openShareDialog) {
        if (typeof openShareDialog.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(openShareDialog.videoId.trim())) {
            videoId = openShareDialog.videoId.trim();
        } else if (openShareDialog.video && typeof openShareDialog.video === "object") {
            const rv = openShareDialog.video.videoId || openShareDialog.video.id;
            if (typeof rv === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(rv.trim())) videoId = rv.trim();
        }
        if (!videoId) {
            const slink = openShareDialog.querySelector('a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
            if (slink) {
                const sm = (slink.getAttribute("href") || "").match(/(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/);
                if (sm) videoId = sm[1];
            }
        }
        if (!videoId) {
            const simg = openShareDialog.querySelector('img[src*="/vi/"]');
            if (simg) {
                const tm = (simg.getAttribute("src") || "").match(/\/vi\/([A-Za-z0-9_-]{4,32})\//);
                if (tm) videoId = tm[1];
            }
        }
        if (openShareDialog.video && typeof openShareDialog.video.channelId === "string" && /^UC[A-Za-z0-9_-]{1,62}$/.test(openShareDialog.video.channelId)) {
            channelId = openShareDialog.video.channelId;
        }
    }
    if (!videoId) {
        const searchRoot = inOpenDraftWizard ? openWizard : openShareDialog;
        const link = searchRoot?.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="]');
        if (link && (inOpenDraftWizard || isVisible(link))) {
            const m = (link.getAttribute("href") || "").match(/(?:youtu\.be\/|v=)([A-Za-z0-9_-]{4,32})/);
            if (m) videoId = m[1];
        }
    }

    // If on the channel content list (no open upload dialog) and an expected video ID was supplied,
    // verify strictly against the exact matching YTCP-VIDEO-ROW (via row.video.videoId / row.videoId / attr).
    const expectedVid = typeof expectedVideoId === "string" ? expectedVideoId.trim() : "";
    let matchedRow = null;
    if (!videoId && expectedVid && !inOpenDraftWizard) {
        const rows = document.querySelectorAll('ytcp-video-row, [data-video-id]');
        for (const row of rows) {
            let rv = row.getAttribute('data-video-id') || null;
            if (!rv && typeof row.videoId === "string" && row.videoId.trim()) rv = row.videoId.trim();
            if (!rv && row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) rv = row.video.videoId.trim();
            if (!rv) {
                const rlink = row.querySelector('a[href*="/video/"]');
                if (rlink) {
                    const rm = (rlink.getAttribute('href') || "").match(/\/video\/([A-Za-z0-9_-]{4,32})/);
                    if (rm) rv = rm[1];
                }
            }
            if (rv === expectedVid) {
                matchedRow = row;
                videoId = rv;
                break;
            }
        }
    }

    if (matchedRow) {
        const rVisEl = matchedRow.querySelector('.visibility-label, [test-id="visibility-label"], #visibility-text, ytcp-video-list-cell-visibility .label-span, .label-span');
        const rVisText = (rVisEl ? (rVisEl.textContent || "") : "").toLowerCase();
        const rEditBtn = matchedRow.querySelector('.edit-draft-button, [test-id="edit-draft-button"]');
        const hasEditDraftBtn = Boolean(
            (rEditBtn && isVisible(rEditBtn))
            || Array.from(matchedRow.querySelectorAll('ytcp-button, button')).some((btn) => isVisible(btn) && /^(?:edit draft|编辑草稿|編輯草稿)$/i.test((btn.textContent || "").trim()))
        );
        const isDraftRow = hasEditDraftBtn || /\bdraft\b|edit draft|草稿|编辑草稿|編輯草稿/i.test(rVisText);
        let rVis = null;
        if (rVisText.includes("private") || rVisText.includes("私享") || rVisText.includes("私人")) rVis = "private";
        else if (rVisText.includes("unlisted") || rVisText.includes("不公开列出") || rVisText.includes("不公開")) rVis = "unlisted";
        else if (rVisText.includes("public") || rVisText.includes("公开") || rVisText.includes("公開")) rVis = "public";
        let rPub = null;
        if (isDraftRow) rPub = "draft";
        else if (/scheduled|已定时|定时发布|已排程/i.test(rVisText)) rPub = "scheduled";
        else if (rVis === "public") rPub = "published";
        else if (rVis) rPub = "saved";
        const rSchedEl = matchedRow.querySelector('.schedule-date-label, [test-id="schedule-label"]');
        return JSON.stringify({
            url: href,
            active_channel_id: channelId,
            sign_in_required: isSignIn,
            verification_required: isVerify,
            video_id: videoId,
            upload_percent: rPub && rPub !== "draft" ? 100 : null,
            processing_state: null,
            publish_state: rPub,
            visibility: rVis,
            schedule_date: rSchedEl ? (rSchedEl.textContent || "").trim() || null : null,
            schedule_time: null,
            schedule_tz: null,
            checks_state: null
        });
    }

    let uploadPercent = null;
    const progressCandidates = document.querySelectorAll(
        'ytcp-video-upload-progress [aria-valuenow], tp-yt-paper-progress[value], [role="progressbar"][aria-valuenow]'
    );
    for (const el of progressCandidates) {
        if (!isVisible(el)) continue;
        if (el.id === "sliderBar" || (el.closest && el.closest("tp-yt-paper-slider"))) continue;
        const val = parseInt(el.getAttribute("aria-valuenow") || el.getAttribute("value") || "", 10);
        if (Number.isNaN(val)) continue;
        const inUploadProgress = Boolean(el.closest && el.closest("ytcp-video-upload-progress"));
        if (!inUploadProgress && el.tagName === "TP-YT-PAPER-PROGRESS" && val === 0) {
            continue;
        }
        uploadPercent = Math.max(0, Math.min(100, val));
        break;
    }
    const shareText = openShareDialog ? (openShareDialog.innerText || openShareDialog.textContent || "") : "";
    const shareVideo = openShareDialog && openShareDialog.video && typeof openShareDialog.video === "object" ? openShareDialog.video : null;
    const shareNonDraft = Boolean(shareVideo && shareVideo.draftStatus === "DRAFT_STATUS_NONE");
    const shareStillDraft = Boolean(shareVideo && typeof shareVideo.draftStatus === "string" && shareVideo.draftStatus !== "DRAFT_STATUS_NONE");

    const progressWidget = document.querySelector("ytcp-video-upload-progress");
    const tooltipWidget = document.querySelector("ytcp-video-upload-progress #uploading-tooltip, #uploading-tooltip");
    const progressText = [
        progressWidget ? (progressWidget.innerText || progressWidget.textContent || "") : "",
        tooltipWidget ? (tooltipWidget.textContent || "") : "",
        shareText,
        bodyText
    ].join(" ");
    if (uploadPercent === null) {
        const pctMatch = progressText.match(/(\d{1,3})%\s*(?:uploaded|uploading|已上传|上传中|已上傳|上傳中)/i)
            || progressText.match(/(?:已上传|正在上传|已上傳|正在上傳)\s*[:：]?\s*(\d{1,3})%/i);
        if (pctMatch) uploadPercent = Math.max(0, Math.min(100, parseInt(pctMatch[1], 10)));
        else if (shareNonDraft || openShareDialog || /upload complete|finished processing|checks complete|视频上传完毕|上传完毕|上传完成|检查完毕|处理完毕|影片上傳完畢|上傳完畢/i.test(progressText)) uploadPercent = 100;
    }

    const procEl = document.querySelector('[test-id="processing-status"], .processing-status, ytcp-video-upload-progress .progress-label');
    let processingState = procEl ? (procEl.textContent || "").trim() : null;
    if (!processingState) {
        const m = progressText.match(/(processing (?:hd|sd|4k)|finished processing|checks complete|upload complete|视频上传完毕|上传完毕|处理完毕|正在处理)/i);
        if (m) processingState = m[1].trim();
    }

    const checksEl = document.querySelector('[test-id="checks-status"], .checks-status');
    let checksState = checksEl ? (checksEl.textContent || "").trim() : null;
    if (!checksState) {
        const m = progressText.match(/(no issues found|checks complete|checking|未发现问题|沒有發現問題|检查完毕|正在检查(?:[：:]\s*\d{1,3}%)?)/i);
        if (m) checksState = m[1].trim();
    }

    let visibility = null;
    if (shareVideo && shareVideo.visibility && typeof shareVideo.visibility.userSetVisibility === "string") {
        const uv = shareVideo.visibility.userSetVisibility.toUpperCase();
        if (uv.includes("PRIVATE")) visibility = "private";
        else if (uv.includes("UNLISTED")) visibility = "unlisted";
        else if (uv.includes("PUBLIC")) visibility = "public";
    }
    const visBadge = document.querySelector('[test-id="visibility-status"], #visibility-text, .visibility-label');
    const visText = visBadge ? (visBadge.textContent || "").toLowerCase() : "";
    if (!visibility) {
        const combinedVis = (visText + " " + shareText).toLowerCase();
        if (combinedVis.includes("private") || combinedVis.includes("私享") || combinedVis.includes("私人")) visibility = "private";
        else if (combinedVis.includes("unlisted") || combinedVis.includes("不公开列出") || combinedVis.includes("不公開")) visibility = "unlisted";
        else if (combinedVis.includes("public") || combinedVis.includes("公开") || combinedVis.includes("公開")) visibility = "public";
    }
    if (!visibility) {
        for (const [name, out] of [["PRIVATE", "private"], ["UNLISTED", "unlisted"], ["PUBLIC", "public"]]) {
            const radio = document.querySelector(`tp-yt-paper-radio-button[name="${name}"]`);
            if (radio && isVisible(radio) && (radio.hasAttribute("checked") || radio.getAttribute("aria-checked") === "true" || radio.checked === true)) {
                visibility = out;
                break;
            }
        }
    }

    const firstVisibleLive = (sel) => {
        for (const el of document.querySelectorAll(sel)) {
            if (isVisible(el)) return el;
        }
        return null;
    };
    const dateInput = firstVisibleLive('#datepicker-trigger input, ytcp-date-picker input, [test-id="schedule-date"], input[aria-label*="date" i], input[aria-label*="日期"]');
    const timeInput = firstVisibleLive('#time-of-day-trigger input, [test-id="schedule-time"], input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
    const tzEl = firstVisibleLive('#timezone-select-button, ytcp-timezone-select, .timezone-label, [test-id="schedule-timezone"], select[aria-label*="time zone" i], select[aria-label*="时区"]');
    const scheduleDate = dateInput ? (dateInput.value || dateInput.textContent || "").trim() : null;
    const scheduleTime = timeInput ? (timeInput.value || timeInput.textContent || "").trim() : null;
    const scheduleTz = tzEl ? (tzEl.value || tzEl.getAttribute("data-timezone-offset") || tzEl.textContent || "").trim() : null;

    let publishState = null;
    const pubBadge = document.querySelector('[test-id="publish-status"], .publish-status');
    if (shareStillDraft || (inOpenDraftWizard && !openShareDialog)) {
        publishState = "draft";
    } else if (openShareDialog && (shareNonDraft || /video processing|still processing.*(?:private|unlisted|public) video|正在处理视频|系统仍在处理你(?:私享|不公开列出|公开)视频|video saved|video published|video scheduled|视频已保存|视频已发布|视频已设为定时发布/i.test(shareText))) {
        if (/video scheduled|\bscheduled\b|已设为定时发布|定时发布|已排程/i.test(shareText)) publishState = "scheduled";
        else if (visibility === "public" || /video published|视频已发布|影片已發布/i.test(shareText)) publishState = "published";
        else publishState = "saved";
    } else if (pubBadge && (pubBadge.textContent || "").trim()) {
        publishState = (pubBadge.textContent || "").trim().toLowerCase();
    }
    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        video_id: videoId,
        upload_percent: uploadPercent,
        processing_state: processingState || null,
        publish_state: publishState || null,
        visibility: visibility,
        schedule_date: scheduleDate || null,
        schedule_time: scheduleTime || null,
        schedule_tz: scheduleTz || null,
        checks_state: checksState || null
    });
}"""


class StudioBridgeRuntime:
    """Manages one Browser Use 0.13.14 CDP session attached to an already-running local Chromium."""

    def __init__(
        self,
        browser_session_cls: Any | None = None,
        *,
        wizard_poll_interval: float = 0.15,
        wizard_max_polls: int = 25,
        details_poll_interval: float = 0.25,
        details_max_polls: int = 40,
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
        self._wizard_max_polls = max(1, int(wizard_max_polls))
        self._details_poll_interval = max(0.0, float(details_poll_interval))
        self._details_max_polls = max(1, int(details_max_polls))
        self.session: Any = None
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
                f"install with `pip install -r bridge/requirements.txt` ({exc})"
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
            await asyncio.wait_for(session.start(), timeout=15.0)
        except TimeoutError as exc:
            await self._cleanup_failed_session(session)
            raise ConnectionError(
                f"CDP connect timed out after 15s for {valid_url}; Chrome may be waiting for user approval in its remote debugging prompt"
            ) from exc
        except Exception as exc:
            await self._cleanup_failed_session(session)
            msg = str(exc)
            if "timed out during opening handshake" in msg or "opening handshake" in msg:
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
        self, page: Any, js: str, *args: Any, expected_video_id: str | None = None
    ) -> dict[str, Any]:
        if expected_video_id is not None:
            # DOM actions and the identity check run together on the current page.
            js = (
                "(...args) => {\nconst expected = " + json.dumps(expected_video_id) + ";\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dialog = document.querySelector('ytcp-uploads-dialog');
                const link = dialog?.querySelector('a#video-link, ytcp-uploads-video-link a[href], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="]');
                const id = dialog?.videoId || dialog?.video?.videoId
                    || link?.getAttribute('href')?.match(/(?:youtu\.be\/|[?&]v=)([A-Za-z0-9_-]+)/)?.[1];
                if (!window.location.href.startsWith('https://studio.youtube.com/')
                    || !isWizardDialogVisible(dialog) || id !== expected) {
                    return JSON.stringify({ok: false, error: 'active upload dialog no longer matches expected draft'});
                }
                return ("""
                + js
                + ")(...args); }"
            )
        raw = await page.evaluate(js, *args)
        parsed = json.loads(raw) if isinstance(raw, str) else raw
        if not isinstance(parsed, dict):
            raise RuntimeError(f"expected JSON object from page.evaluate, got {type(parsed).__name__}")
        return parsed

    async def attach(self, req: dict[str, Any]) -> dict[str, Any]:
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

        page = await session.new_page(studio_url)
        tab_id = self._page_target_id(page, len(self.pages_by_id) + 1)
        self.pages_by_id[tab_id] = page
        url = await self._wait_for_new_tab_channel_or_gate(page, tab_id, studio_url)
        return {
            "tab_id": tab_id,
            "url": url or studio_url,
            "reused_tab": False,
        }

    async def _wait_for_new_tab_channel_or_gate(
        self, page: Any, tab_id: str, fallback_url: str
    ) -> str:
        """Bounded readiness wait after session.new_page() so Chrome finishes initial navigation
        and hydrates either an active_channel_id (exact match OR mismatch) or an auth gate
        (sign-in / verification) before Rust runs strict channel verification. Never weakens
        exact channel verification or invents a channel ID."""
        max_ready_polls = max(1, min(40, self._details_max_polls))
        settled_empty_polls = 0
        last_url = ""
        for attempt in range(max_ready_polls):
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
                # If the page is already loaded on a non-blank URL (not mid-navigation), stop early
                # after a few polls so broken/unauthenticated fixtures fail closed promptly.
                is_blank_or_nav = (
                    not last_url
                    or last_url.startswith("about:")
                    or last_url.startswith("chrome://")
                )
                if not is_blank_or_nav:
                    settled_empty_polls += 1
                    if settled_empty_polls >= 4:
                        return last_url
            except ConnectionError:
                raise
            except Exception:
                # Transient mid-navigation evaluation error while new tab is loading.
                pass
            if attempt + 1 < max_ready_polls and self._details_poll_interval > 0:
                await asyncio.sleep(self._details_poll_interval)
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
            parsed.pop("schedule_date", None),
            parsed.pop("schedule_time", None),
            parsed.pop("schedule_tz", None),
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
        for attempt in range(max_file_polls):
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
            if attempt + 1 < max_file_polls and self._details_poll_interval > 0:
                await asyncio.sleep(self._details_poll_interval)
        if not node_id:
            raise RuntimeError(f"missing required file input selector: {selector}")
        await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
        await cdp_client.send.DOM.setFileInputFiles(
            params={"files": [file_path], "nodeId": node_id},
            session_id=session_id,
        )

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
        self, page: Any, js: str, *args: Any, expected_video_id: str | None = None
    ) -> None:
        res = await self._eval_json(page, js, *args, expected_video_id=expected_video_id)
        if not res.get("ok"):
            raise RuntimeError(str(res.get("error") or "Studio DOM action failed"))

    async def _open_upload_wizard(self, page: Any) -> None:
        trigger_res = await self._eval_json(page, OPEN_UPLOAD_WIZARD_TRIGGER_JS)
        if not trigger_res.get("ok"):
            raise RuntimeError(
                str(trigger_res.get("error") or "missing upload trigger in Studio header")
            )
        status = trigger_res.get("status")
        if status == "ready":
            return
        clicked_menu = status == "clicked_menu"

        for _ in range(self._wizard_max_polls):
            if self._wizard_poll_interval > 0:
                await asyncio.sleep(self._wizard_poll_interval)
            poll = await self._eval_json(page, POLL_UPLOAD_WIZARD_JS, clicked_menu)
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
        for attempt in range(self._details_max_polls):
            ready = await self._eval_json(page, POLL_POST_FILE_READY_JS)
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
            if attempt + 1 < self._details_max_polls and self._details_poll_interval > 0:
                await asyncio.sleep(self._details_poll_interval)

    async def _wait_for_details_inputs(
        self, page: Any, *, need_desc: bool, expected_video_id: str | None
    ) -> None:
        """Bounded wait for Details title (and description when required) controls.

        If an existing draft reopened directly on a later step (e.g. REVIEW / Visibility),
        switch back to the DETAILS stepper tab inside the same open draft dialog first.
        """
        switched_to_details = False
        for attempt in range(self._details_max_polls):
            ready = await self._eval_json(page, POLL_POST_FILE_READY_JS)
            if ready.get("has_title") and (not need_desc or ready.get("has_desc")):
                return
            if not switched_to_details and ready.get("dialog_open") and not ready.get("has_title"):
                active_step = str(ready.get("active_step") or "").lower()
                if "detail" not in active_step and "详细" not in active_step and "详情" not in active_step:
                    click_res = await self._eval_json(page, CLICK_DETAILS_STEP_JS, expected_video_id=expected_video_id)
                    if click_res.get("clicked"):
                        switched_to_details = True
            if attempt + 1 < self._details_max_polls and self._details_poll_interval > 0:
                await asyncio.sleep(self._details_poll_interval)

    async def _reopen_draft(self, page: Any, tab_id: str, video_id: str) -> None:
        res = await self._eval_json(page, REOPEN_DRAFT_JS, video_id)
        if not res.get("ok"):
            raise RuntimeError(str(res.get("error") or f"failed to reopen draft '{video_id}'"))
        if res.get("status") == "ready":
            return
        for attempt in range(self._wizard_max_polls):
            if self._wizard_poll_interval > 0:
                await asyncio.sleep(self._wizard_poll_interval)
            obs = await self.inspect_state(tab_id)
            if obs.get("draft_video_id") == video_id:
                return
            if attempt + 1 >= self._wizard_max_polls:
                break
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
        page = await self._find_page(tab_id)
        if page is None:
            raise ConnectionError(f"attached Studio tab {tab_id} is no longer available")

        # Verify target channel identity and auth gate BEFORE EVERY mutation.
        before_action = await self._verify_channel_before_mutation(
            tab_id, expected_channel_id, expected_video_id
        )

        kind = action.get("kind")
        if kind == "open_upload_wizard":
            await self._open_upload_wizard(page)
        elif kind == "reopen_draft":
            vid = str(action.get("video_id") or "").strip()
            if not VIDEO_ID_RE.match(vid):
                raise ValueError(f"invalid draft video_id: {vid}")
            await self._reopen_draft(page, tab_id, vid)
        elif kind == "select_video_file":
            await self._set_file_input(
                page,
                'input[type="file"][name="Filedata"], input[type="file"]',
                str(action["path"]),
                tab_id, expected_channel_id, expected_video_id,
            )
            await self._wait_for_post_file_transition(page)
        elif kind == "fill_basic_details":
            title_val = str(action.get("title", ""))
            desc_val = str(action.get("description", ""))
            audience_val = action.get("audience")
            await self._wait_for_details_inputs(
                page, need_desc=bool(desc_val), expected_video_id=expected_video_id
            )
            await self._run_required_js(
                page,
                FILL_BASIC_DETAILS_JS,
                title_val,
                desc_val,
                str(audience_val) if audience_val else "",
                expected_video_id=expected_video_id,
            )
        elif kind == "upload_thumbnail":
            await self._set_file_input(
                page,
                'input#file-loader[type="file"], input[type="file"][accept*="image"]',
                str(action["path"]),
                tab_id, expected_channel_id, expected_video_id,
            )
        elif kind == "configure_monetization":
            ad_slots_raw = action.get("ad_slots") or []
            formatted_slots = [format_midroll_timestamp(int(s)) for s in ad_slots_raw]
            branch_id = str(action.get("branch_id") or "")
            max_polls = max(1, min(20, self._details_max_polls))

            # Phase 1: Bounded wait for monetization ON radio (or dropdown trigger that reveals it).
            mon_on_js = (
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const firstUsable = (sel) => {
                    for (const el of document.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) return el;
                    }
                    return null;
                };
                const onRadio = firstUsable('tp-yt-paper-radio-button[name="MONETIZATION_ON"], #radio-on, [test-id="monetization-on"]');
                if (onRadio) {
                    onRadio.click();
                    const doneBtn = firstUsable('#save-button, ytcp-button[label="Done"], ytcp-button[label="完成"], [test-id="monetization-done"]');
                    if (!doneBtn) return JSON.stringify({ok: false, wait: false, error: 'missing monetization Done button'});
                    doneBtn.click();
                    return JSON.stringify({ok: true, status: 'done'});
                }
                const trigger = firstUsable('ytcp-video-monetization #trigger, ytcp-video-monetization ytcp-dropdown-trigger, #monetization-dropdown-trigger, [test-id="monetization-dropdown"]');
                if (trigger) {
                    trigger.click();
                    return JSON.stringify({ok: true, status: 'opened_dropdown'});
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing monetization ON control'});
            }"""
            )
            mon_done = False
            opened_dropdown = False
            last_err = "missing monetization ON control"
            for attempt in range(max_polls):
                res = await self._eval_json(page, mon_on_js, expected_video_id=expected_video_id)
                if res.get("ok"):
                    if res.get("status") == "done":
                        mon_done = True
                        break
                    if res.get("status") == "opened_dropdown":
                        opened_dropdown = True
                elif not res.get("wait"):
                    raise RuntimeError(str(res.get("error") or last_err))
                else:
                    last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not mon_done:
                if opened_dropdown:
                    raise RuntimeError("monetization ON control did not appear after opening dropdown")
                raise RuntimeError(last_err)

            # Optional predefined branch selection (when decision model chose one).
            if branch_id:
                branch_js = (
                    "(branchId) => {\n"
                    + _WIZARD_DOM_HELPERS_JS
                    + r"""
                    const map = {
                        auto_midrolls: '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]',
                        manual_midroll_editor: '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]'
                    };
                    const sel = `[data-branch-id="${branchId}"], [test-id="${branchId}"], #${branchId}` + (map[branchId] ? `, ${map[branchId]}` : '');
                    for (const el of document.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) {
                            el.click();
                            return JSON.stringify({ok: true});
                        }
                    }
                    return JSON.stringify({ok: false});
                }"""
                )
                await self._eval_json(page, branch_js, branch_id, expected_video_id=expected_video_id)

            # Phase 2: Manual mid-roll ad slots (with bounded waits for trigger + async editor modal)
            # OR default automatic mid-rolls.
            if formatted_slots:
                open_midrolls_js = (
                    "() => {\n"
                    + _WIZARD_DOM_HELPERS_JS
                    + r"""
                    const firstUsable = (sel) => {
                        for (const el of document.querySelectorAll(sel)) {
                            if (isVisible(el) && !isDisabled(el)) return el;
                        }
                        return null;
                    };
                    // If the mid-roll editor modal is already visible (e.g. opened by branch click), skip re-clicking.
                    if (firstUsable('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]')) {
                        return JSON.stringify({ok: true, status: 'editor_open'});
                    }
                    const manageBtn = firstUsable('#manage-midrolls-button, [test-id="manage-midrolls"]');
                    if (!manageBtn) return JSON.stringify({ok: false, wait: true, error: 'missing mid-roll editor trigger (#manage-midrolls-button)'});
                    manageBtn.click();
                    return JSON.stringify({ok: true, status: 'clicked_manage'});
                }"""
                )
                midroll_opened = False
                last_err = "missing mid-roll editor trigger (#manage-midrolls-button)"
                for attempt in range(max_polls):
                    res = await self._eval_json(page, open_midrolls_js, expected_video_id=expected_video_id)
                    if res.get("ok"):
                        midroll_opened = True
                        break
                    last_err = str(res.get("error") or last_err)
                    if attempt + 1 < max_polls and self._details_poll_interval > 0:
                        await asyncio.sleep(self._details_poll_interval)
                if not midroll_opened:
                    raise RuntimeError(last_err)

                # Read the editor rows themselves. A click can be rejected by Studio for an
                # invalid timestamp, and a retried step may already contain some of the slots.
                midroll_js = (
                    "(operation, timestamp) => {\n"
                    + _WIZARD_DOM_HELPERS_JS
                    + r"""
                    const firstUsable = (selector) =>
                        Array.from(document.querySelectorAll(selector)).find(el => isVisible(el) && !isDisabled(el));
                    const input = firstUsable('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]');
                    const seconds = value => {
                        const stamp = String(value || "").trim().match(/^\d{1,3}(?::\d{2}){1,2}(?:\.0+)?$/);
                        if (!stamp) return null;
                        return stamp[0].split(":").reduce((total, part) => total * 60 + Number(part), 0);
                    };
                    const slots = Array.from(document.querySelectorAll(
                        'ytcp-ad-break-row, ytcp-video-ad-break, [data-ad-break-timestamp], [test-id="ad-break-row"]'
                    )).filter(isVisible).map(row => seconds(
                        row.getAttribute("data-ad-break-timestamp") ||
                        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp, input')?.value ||
                        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp')?.textContent ||
                        row.textContent
                    )).filter(slot => slot !== null);
                    const automatic = Array.from(document.querySelectorAll(
                        '#auto-midrolls-checkbox, [name="AUTO_MIDROLLS"]'
                    )).find(isVisible);
                    const add = firstUsable('#add-ad-break-button, [test-id="add-ad-break"]');
                    if (operation === "inspect") {
                        return JSON.stringify({ok: true, open: Boolean(input), slots, addEnabled: Boolean(add),
                            automatic: Boolean(automatic && isCheckedRadio(automatic))});
                    }
                    if (!input) return JSON.stringify({ok: false, error: "mid-roll editor is not ready"});
                    if (operation === "manual") {
                        if (automatic && isCheckedRadio(automatic) && !isDisabled(automatic)) automatic.click();
                    } else if (operation === "enter") {
                        input.value = timestamp;
                        input.dispatchEvent(new Event('input', {bubbles: true}));
                        input.dispatchEvent(new Event('change', {bubbles: true}));
                    } else if (operation === "add") {
                        if (!add || seconds(input.value) !== seconds(timestamp)) {
                            return JSON.stringify({ok: false, error: "Studio rejected the mid-roll timestamp"});
                        }
                        add.click();
                    } else {
                        const save = firstUsable('#save-midrolls-button, [test-id="save-midrolls"], #continue-button');
                        if (!save) return JSON.stringify({ok: false, error: "missing enabled mid-roll editor Save button"});
                        save.click();
                    }
                    return JSON.stringify({ok: true});
                }"""
                )

                async def wait_midroll_state(predicate, detail):
                    for attempt in range(max_polls):
                        state = await self._eval_json(page, midroll_js, "inspect", "")
                        if predicate(state):
                            return state
                        if attempt + 1 < max_polls:
                            await asyncio.sleep(self._details_poll_interval)
                    raise RuntimeError(detail)

                async def update_midroll(operation, timestamp=""):
                    await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                    await self._run_required_js(page, midroll_js, operation, timestamp, expected_video_id=expected_video_id)

                await wait_midroll_state(lambda state: state["open"], "mid-roll editor did not open")
                await update_midroll("manual")
                editor = await wait_midroll_state(
                    lambda state: state["open"] and not state["automatic"],
                    "Studio did not switch to manual ad breaks",
                )
                expected_slots = {int(slot) for slot in ad_slots_raw}
                if set(editor["slots"]) - expected_slots:
                    raise RuntimeError("Studio editor contains ad breaks outside the upload request")
                for value, timestamp in zip(ad_slots_raw, formatted_slots):
                    slot = int(value)
                    if slot not in editor["slots"]:
                        await update_midroll("enter", timestamp)
                        await wait_midroll_state(
                            lambda state: state["addEnabled"],
                            f"Studio did not accept mid-roll timestamp {timestamp}",
                        )
                        await update_midroll("add", timestamp)
                        editor = await wait_midroll_state(
                            lambda state: slot in state["slots"],
                            f"Studio did not confirm ad break at {timestamp}",
                        )
                if sorted(editor["slots"]) != sorted(expected_slots):
                    raise RuntimeError("Studio mid-roll ad breaks do not match the upload request")
                await update_midroll("save")
                await wait_midroll_state(lambda state: not state["open"], "Studio did not close the mid-roll editor after Save")
            else:
                auto_js = (
                    "(enable) => {\n"
                    + _WIZARD_DOM_HELPERS_JS
                    + r"""
                    for (const el of document.querySelectorAll('#auto-midrolls-checkbox, #auto-midrolls-radio, [name="AUTO_MIDROLLS"]')) {
                        if (!isVisible(el)) continue;
                        const checked = isCheckedRadio(el);
                        if (enable && !checked && !isDisabled(el)) el.click();
                        return JSON.stringify({ok: true, enabled: checked});
                    }
                    return JSON.stringify({ok: true, enabled: false});
                }"""
                )
                await self._verify_channel_before_mutation(tab_id, expected_channel_id, expected_video_id)
                await self._run_required_js(page, auto_js, True, expected_video_id=expected_video_id)
                for attempt in range(max_polls):
                    automatic = await self._eval_json(page, auto_js, False)
                    if automatic.get("enabled"):
                        break
                    if attempt + 1 < max_polls:
                        await asyncio.sleep(self._details_poll_interval)
                else:
                    raise RuntimeError("Studio did not confirm automatic mid-roll ad breaks")
        elif kind == "certify_ad_suitability_none":
            max_polls = max(1, min(20, self._details_max_polls))
            click_none_js = (
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                for (const el of document.querySelectorAll('ytcp-checkbox-lit#none-of-the-above, [name="NONE_OF_THE_ABOVE"], [test-id="none-of-the-above"]')) {
                    if (isVisible(el) && !isDisabled(el)) {
                        const checked = el.hasAttribute('checked') || el.checked === true || el.getAttribute('aria-checked') === 'true';
                        if (!checked) el.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "None of the above" control'});
            }"""
            )
            checked_none = False
            last_err = 'missing ad suitability "None of the above" control'
            for attempt in range(max_polls):
                res = await self._eval_json(page, click_none_js, expected_video_id=expected_video_id)
                if res.get("ok"):
                    checked_none = True
                    break
                last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not checked_none:
                raise RuntimeError(last_err)

            submit_rating_js = (
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                for (const el of document.querySelectorAll('#submit-questionnaire-button, ytcp-button[label="Submit rating"], ytcp-button[label="提交评分"], ytcp-button[label="提交評分"], [test-id="submit-rating"]')) {
                    if (isVisible(el)) {
                        if (isDisabled(el)) {
                            return JSON.stringify({ok: false, wait: true, error: 'ad suitability "Submit rating" button is disabled'});
                        }
                        el.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing ad suitability "Submit rating" button'});
            }"""
            )
            submitted_rating = False
            last_err = 'missing ad suitability "Submit rating" button'
            for attempt in range(max_polls):
                res = await self._eval_json(page, submit_rating_js, expected_video_id=expected_video_id)
                if res.get("ok"):
                    submitted_rating = True
                    break
                last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not submitted_rating:
                raise RuntimeError(last_err)
        elif kind == "configure_visibility":
            vis = str(action.get("visibility", "")).upper()
            if vis not in ("PRIVATE", "UNLISTED", "PUBLIC"):
                raise ValueError(f"unsupported visibility: {vis}")
            max_polls = max(1, min(20, self._details_max_polls))
            vis_js = (
                "(vis) => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                for (const radio of root.querySelectorAll(`tp-yt-paper-radio-button[name="${vis}"]`)) {
                    if (isVisible(radio) && !isDisabled(radio)) {
                        radio.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: `missing visibility radio for ${vis}`});
            }"""
            )
            clicked_vis = False
            last_err = f"missing visibility radio for {vis}"
            for attempt in range(max_polls):
                res = await self._eval_json(page, vis_js, vis, expected_video_id=expected_video_id)
                if res.get("ok"):
                    clicked_vis = True
                    break
                last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not clicked_vis:
                raise RuntimeError(last_err)
        elif kind == "configure_schedule":
            local_date = str(action.get("local_date") or "")
            local_time = str(action.get("local_time") or "")
            offset_str = format_utc_offset(int(action.get("offset_minutes", 0)))
            max_polls = max(1, min(20, self._details_max_polls))

            click_sched_js = (
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                for (const radio of root.querySelectorAll('#schedule-radio-button, tp-yt-paper-radio-button[name="SCHEDULE"]')) {
                    if (isVisible(radio) && !isDisabled(radio)) {
                        radio.click();
                        return JSON.stringify({ok: true});
                    }
                }
                return JSON.stringify({ok: false, wait: true, error: 'missing Schedule radio button'});
            }"""
            )
            clicked_sched = False
            last_err = "missing Schedule radio button"
            for attempt in range(max_polls):
                res = await self._eval_json(page, click_sched_js, expected_video_id=expected_video_id)
                if res.get("ok"):
                    clicked_sched = True
                    break
                last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not clicked_sched:
                raise RuntimeError(last_err)

            fill_sched_js = (
                "(localDate, localTime, offsetLabel) => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                const firstVis = (sel) => {
                    for (const el of root.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) return el;
                    }
                    return null;
                };
                const dateInput = firstVis('#datepicker-trigger input, ytcp-date-picker input, input[aria-label*="date" i], input[aria-label*="日期"]');
                const timeInput = firstVis('#time-of-day-trigger input, input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
                if (!dateInput) return JSON.stringify({ok: false, wait: true, error: 'missing schedule date input'});
                if (!timeInput) return JSON.stringify({ok: false, wait: true, error: 'missing schedule time input'});
                dateInput.value = localDate;
                dateInput.dispatchEvent(new Event('input', {bubbles: true}));
                dateInput.dispatchEvent(new Event('change', {bubbles: true}));
                timeInput.value = localTime;
                timeInput.dispatchEvent(new Event('input', {bubbles: true}));
                timeInput.dispatchEvent(new Event('change', {bubbles: true}));
                const tzEl = firstVis('#timezone-select-button, select[aria-label*="time zone" i], select[aria-label*="时区"], select[aria-label*="時區"], ytcp-timezone-select');
                if (tzEl && (tzEl.tagName === 'SELECT' || tzEl.tagName === 'INPUT')) {
                    tzEl.value = offsetLabel;
                    tzEl.dispatchEvent(new Event('change', {bubbles: true}));
                }
                return JSON.stringify({ok: true});
            }"""
            )
            filled_sched = False
            last_err = "missing schedule date/time inputs"
            for attempt in range(max_polls):
                res = await self._eval_json(page, fill_sched_js, local_date, local_time, offset_str, expected_video_id=expected_video_id)
                if res.get("ok"):
                    filled_sched = True
                    break
                last_err = str(res.get("error") or last_err)
                if attempt + 1 < max_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
            if not filled_sched:
                raise RuntimeError(last_err)
        elif kind == "select_branch":
            branch_id = str(action.get("branch_id") or "")
            if not branch_id:
                raise ValueError("select_branch requires non-empty branch_id")
            await self._run_required_js(
                page,
                "(branchId) => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                    const map = {
                        auto_midrolls: '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]',
                        manual_midroll_editor: '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]'
                    };
                    const sel = `[data-branch-id="${branchId}"]`
                        + (map[branchId] ? `, ${map[branchId]}` : '')
                        + `, [test-id="${branchId}"]`;
                    for (const el of document.querySelectorAll(sel)) {
                        if (isVisible(el) && !isDisabled(el)) {
                            el.click();
                            return JSON.stringify({ok: true});
                        }
                    }
                    return JSON.stringify({ok: false, error: `missing predefined branch element '${branchId}'`});
                }""",
                branch_id,
                expected_video_id=expected_video_id,
            )
        elif kind == "submit_save_or_schedule":
            prev_draft_id = before_action.get("draft_video_id")
            visibility = action.get("visibility")
            submit_js = (
                "(visibility) => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                if (visibility) {
                    const radios = Array.from(root.querySelectorAll('tp-yt-paper-radio-button[name]'))
                        .filter(el => isVisible(el) && isCheckedRadio(el));
                    const actual = radios.filter(el => /^(?:PRIVATE|UNLISTED|PUBLIC)$/.test(el.getAttribute("name") || ""));
                    if (actual.length !== 1 || actual[0].getAttribute("name").toLowerCase() !== visibility
                        || radios.some(el => el.getAttribute("name") === "SCHEDULE")) {
                        return JSON.stringify({ok: false, error: 'Studio visibility no longer matches the upload request'});
                    }
                }
                let done = null;
                for (const el of root.querySelectorAll('#done-button')) {
                    if (isVisible(el)) { done = el; break; }
                }
                if (!done) return JSON.stringify({ok: false, error: 'missing submit button (#done-button)'});
                if (isDisabled(done)) {
                    return JSON.stringify({ok: false, error: 'submit button (#done-button) is disabled'});
                }
                done.click();
                return JSON.stringify({ok: true});
            }"""
            )
            await self._run_required_js(page, submit_js, visibility, expected_video_id=expected_video_id)
            # Bounded wait for EITHER:
            # 1) A visible post-submit confirmation dialog (ytcp-video-share-dialog OR
            #    ytcp-uploads-still-processing-dialog with server non-draft receipt), OR
            # 2) The upload dialog closing after an in-flight save, in which case we also wait
            #    boundedly for the matching channel video row to transition from draft -> saved
            #    so orchestrator reconciliation sees the settled row without false pending_confirmation.
            max_receipt_polls = min(30, self._details_max_polls)
            for attempt in range(max_receipt_polls):
                obs_after = await self.inspect_state(tab_id)
                if obs_after.get("receipt_confirmed"):
                    return obs_after
                if prev_draft_id and not obs_after.get("draft_video_id") and obs_after.get("wizard_step") is None:
                    row_polls = max(1, min(12, self._details_max_polls))
                    for r_attempt in range(row_polls):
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
                        if r_attempt + 1 < row_polls and self._details_poll_interval > 0:
                            await asyncio.sleep(self._details_poll_interval)
                    return obs_after
                if attempt + 1 < max_receipt_polls and self._details_poll_interval > 0:
                    await asyncio.sleep(self._details_poll_interval)
        elif kind == "advance_wizard_step":
            prev_obs = await self.inspect_state(tab_id)
            prev_step = prev_obs.get("wizard_step")
            next_js = (
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                const dlg = document.querySelector('ytcp-uploads-dialog');
                const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
                let next = null;
                for (const el of root.querySelectorAll('#next-button')) {
                    if (isVisible(el)) { next = el; break; }
                }
                if (!next) return JSON.stringify({ok: false, wait: false, error: 'missing Next button (#next-button)'});
                if (isDisabled(next)) {
                    return JSON.stringify({ok: false, wait: true, error: 'Next button (#next-button) is disabled'});
                }
                next.click();
                return JSON.stringify({ok: true});
            }"""
            )
            max_next_polls = max(1, min(10, self._wizard_max_polls))
            clicked_next = False
            last_err = "missing Next button (#next-button)"
            for attempt in range(max_next_polls):
                res = await self._eval_json(page, next_js, expected_video_id=expected_video_id)
                if res.get("ok"):
                    clicked_next = True
                    break
                last_err = str(res.get("error") or last_err)
                if not res.get("wait"):
                    raise RuntimeError(last_err)
                if attempt + 1 < max_next_polls and self._wizard_poll_interval > 0:
                    await asyncio.sleep(self._wizard_poll_interval)
            if not clicked_next:
                raise RuntimeError(last_err)
            if prev_step is not None:
                max_step_polls = min(20, self._wizard_max_polls)
                for attempt in range(max_step_polls):
                    obs_after = await self.inspect_state(tab_id)
                    if obs_after.get("wizard_step") != prev_step:
                        return obs_after
                    if attempt + 1 < max_step_polls and self._wizard_poll_interval > 0:
                        await asyncio.sleep(self._wizard_poll_interval)
        elif kind == "dismiss_dialog":
            res = await self._eval_json(
                page,
                "() => {\n"
                + _WIZARD_DOM_HELPERS_JS
                + r"""
                    const wizardRoot = document.querySelector('ytcp-uploads-dialog');
                    const receiptDialog = document.querySelector('ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog');
                    let dlg = null;
                    for (const cand of document.querySelectorAll('ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"]')) {
                        if (cand === receiptDialog || cand === wizardRoot) continue;
                        if (wizardRoot && wizardRoot.contains && wizardRoot.contains(cand) && cand.id === 'dialog') continue;
                        if (isVisible(cand)) { dlg = cand; break; }
                    }
                    if (!dlg) return JSON.stringify({ok: false, error: 'no open modal dialog to dismiss'});
                    const closeBtn = dlg.querySelector('#close-button, [aria-label="Close"], [aria-label="关闭"], [aria-label="關閉"], ytcp-button[label="Dismiss"]');
                    if (closeBtn && isVisible(closeBtn) && !isDisabled(closeBtn)) {
                        closeBtn.click();
                        return JSON.stringify({ok: true, used_button: true});
                    }
                    return JSON.stringify({ok: true, used_button: false});
                }""",
            )
            if not res.get("ok"):
                raise RuntimeError(str(res.get("error") or "no open dialog to dismiss"))
            if not res.get("used_button"):
                await page.press("Escape")
        elif kind == "navigate_studio":
            target_url = str(action.get("url") or "")
            if not validate_studio_url(target_url, expected_channel_id):
                raise ValueError(f"refused non-Studio or cross-channel URL: {target_url}")
            await page.goto(target_url)
        elif kind == "retry_current_step":
            pass
        else:
            raise ValueError(f"unsupported Studio action kind: {kind}")

        return await self.inspect_state(tab_id)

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
                and (candidate_data.get("rows") or [])
            ):
                list_data = candidate_data

        if list_data is None:
            list_page = await asyncio.wait_for(session.new_page(videos_url), timeout=15.0)
            list_tab_id = self._page_target_id(list_page, len(self.pages_by_id) + 1)
            self.pages_by_id[list_tab_id] = list_page
            list_data = await asyncio.wait_for(
                self._eval_json(list_page, INSPECT_CHANNEL_VIDEOS_JS), timeout=10.0
            )
        active_ch = list_data.get("active_channel_id")
        if (
            list_data.get("sign_in_required")
            or list_data.get("verification_required")
            or active_ch != channel_id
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

    async def query_status(self, req: dict[str, Any]) -> dict[str, Any]:
        cdp_url = str(req.get("cdp_url") or "")
        channel_id = str(req.get("channel_id") or "")
        tab_id = req.get("tab_id")
        video_id = req.get("video_id")

        session = await self._ensure_session(cdp_url)
        page = None
        resolved_tab_id = tab_id
        if isinstance(tab_id, str) and tab_id.strip():
            page = await self._find_page(tab_id.strip())
        if page is None and isinstance(video_id, str) and video_id.strip():
            page = await session.new_page(f"{STUDIO_ORIGIN}/video/{video_id.strip()}/edit")
            resolved_tab_id = self._page_target_id(page, len(self.pages_by_id) + 1)
            self.pages_by_id[resolved_tab_id] = page
        if page is None:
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

        st = await self._eval_json(
            page,
            INSPECT_LIVE_STATUS_JS,
            str(video_id).strip() if isinstance(video_id, str) else "",
        )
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

        has_verifiable_state = any(
            st.get(k) is not None
            for k in ("processing_state", "publish_state", "visibility", "upload_percent", "checks_state")
        ) or sched_rfc3339 is not None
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


async def main() -> None:
    runtime = StudioBridgeRuntime()
    loop = asyncio.get_running_loop()
    try:
        while True:
            raw_line = await loop.run_in_executor(None, sys.stdin.readline)
            if not raw_line:
                break
            line = raw_line.strip()
            if not line:
                continue
            try:
                req = json.loads(line)
                op = req.get("op")
                if op == "attach":
                    _ok(await runtime.attach(req))
                elif op == "inspect_state":
                    _ok(await runtime.inspect_state(str(req.get("tab_id") or "")))
                elif op == "execute_action":
                    _ok(
                        await runtime.execute_action(
                            str(req.get("tab_id") or ""),
                            str(req.get("expected_channel_id") or ""),
                            req.get("action") or {},
                            req.get("expected_video_id"),
                        )
                    )
                elif op == "check_evidence":
                    _ok(await runtime.check_evidence(req))
                elif op == "query_status":
                    _ok(await runtime.query_status(req))
                elif op == "detach":
                    _ok(await runtime.detach())
                    break
                else:
                    _err("unsupported", f"unknown bridge op: {op}")
            except ConnectionError as exc:
                _err("disconnected", str(exc))
            except RuntimeError as exc:
                msg = str(exc)
                code = "launch_failed" if "browser-use==" in msg else "action_failed"
                _err(code, msg)
            except Exception as exc:
                _err("action_failed", str(exc))
    finally:
        try:
            await runtime.detach()
        except Exception:
            pass


if __name__ == "__main__":
    asyncio.run(main())
