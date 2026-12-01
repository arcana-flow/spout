
import json
import os
import subprocess

# A dependency banner must never enter the bridge's NDJSON stdout.
print("Browser Use test dependency loaded")

STATE_PATH = os.environ["SPOUT_E2E_STATE_FILE"]
ENGINE_PATH = os.environ["SPOUT_E2E_NODE_ENGINE"]
LOG_PATH = os.environ["SPOUT_E2E_LIFECYCLE_LOG"]

def _log(entry):
    with open(LOG_PATH, "a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\n")

def _load_state():
    with open(STATE_PATH, "r", encoding="utf-8") as f:
        return json.load(f)

def _save_state(st):
    with open(STATE_PATH, "w", encoding="utf-8") as f:
        json.dump(st, f)

class _NodeDOMClient:
    def __init__(self, page):
        self._page = page
        self.send = self
        self.DOM = self

    async def enable(self, session_id=None):
        _log({"call": "DOM.enable", "session_id": session_id})
        return {}

    async def getDocument(self, params=None, session_id=None):
        return {"root": {"nodeId": 1}}

    async def querySelector(self, params, session_id=None):
        sel = params.get("selector", "")
        st = _load_state()
        if "file-loader" in sel or "image" in sel:
            if st.get("wizard_open") and st.get("wizard_step") == "details" and st.get("details_ticks", 0) >= 2:
                return {"nodeId": 88}
            return {"nodeId": 0}
        if "Filedata" in sel or 'type="file"' in sel:
            if st.get("picker_ticks", 0) >= 2:
                return {"nodeId": 77}
            return {"nodeId": 0}
        return {"nodeId": 0}

    async def setFileInputFiles(self, params, session_id=None):
        node_id = params.get("nodeId")
        files = list(params.get("files") or [])
        _log({"call": "DOM.setFileInputFiles", "node_id": node_id, "files": files, "session_id": session_id})
        st = _load_state()
        if node_id == 88:
            st["thumbnail_files"].extend(files)
            _save_state(st)
            return {}
        st["video_files"].extend(files)
        if st.get("disconnect_after_file"):
            st["disconnect_after_file"] = False
            st["wizard_open"] = False
            st["picker_ticks"] = 0
            _save_state(st)
            raise ConnectionError("simulated browser disconnect immediately after file selection")
        st["wizard_open"] = True
        st["wizard_step"] = "details"
        st["details_ticks"] = 1  # Async: Details mounts on next poll tick!
        st["upload_percent"] = 45
        _save_state(st)
        return {}

class _NodeCDPSession:
    def __init__(self, page, session_id):
        self.cdp_client = _NodeDOMClient(page)
        self.session_id = session_id

class _NodePage:
    def __init__(self, target_id, url):
        self._target_id = target_id
        self._session_id = None  # Matches browser-use 0.13.14 lazy session_id
        self._url = url

    async def get_url(self):
        st = _load_state()
        t = st.get("tabs", {}).get(self._target_id)
        return (t or {}).get("url") or self._url

    async def goto(self, url):
        st = _load_state()
        st.setdefault("tabs", {})[self._target_id] = {"url": url, "is_list_tab": False}
        _save_state(st)
        self._url = url

    async def press(self, key):
        _log({"call": "page.press", "key": key})

    async def evaluate(self, js, *args):
        st = _load_state()
        if st.get("fail_next_ad_suitability") and "none-of-the-above" in js:
            st["fail_next_ad_suitability"] = False
            _save_state(st)
            raise ConnectionError("simulated browser disconnect during Ad Suitability step")
        if (
            st.get("fail_advancing_from") == st.get("wizard_step")
            and st.get("fail_advancing_from")
            and "next.click()" in js
        ):
            st["fail_advancing_from"] = None
            _save_state(st)
            raise ConnectionError("simulated browser disconnect before advancing")
        proc = subprocess.run(
            ["node", ENGINE_PATH],
            input=json.dumps({
                "statePath": STATE_PATH,
                "tabId": self._target_id,
                "fn": js,
                "args": list(args),
            }),
            encoding="utf-8",
            capture_output=True,
            check=True,
        )
        out = json.loads(proc.stdout)
        if out.get("disconnect"):
            raise ConnectionError(out["disconnect"])
        return out["result"]

class BrowserSession:
    def __init__(self, cdp_url=None, keep_alive=False, **kwargs):
        self.cdp_url = cdp_url
        self.keep_alive = keep_alive
        self._pages = []
        _log({"call": "BrowserSession.__init__", "cdp_url": cdp_url, "keep_alive": keep_alive})

    async def start(self):
        _log({"call": "BrowserSession.start", "cdp_url": self.cdp_url})
        st = _load_state()
        for tid, info in st.get("tabs", {}).items():
            self._pages.append(_NodePage(tid, info["url"]))

    async def new_page(self, url):
        st = _load_state()
        is_list = len(st.get("tabs", {})) > 0
        tid = f"tab_e2e_{len(st.get('tabs', {})) + 1}"
        nav_loading = (not is_list) and (st.get("nav_delay_ticks", 0) > 0)
        st.setdefault("tabs", {})[tid] = {
            "url": "about:blank" if nav_loading else url,
            "is_list_tab": is_list,
            "nav_loading": nav_loading,
        }
        _save_state(st)
        page = _NodePage(tid, "about:blank" if nav_loading else url)
        self._pages.append(page)
        _log({"call": "BrowserSession.new_page", "url": url, "target_id": tid})
        return page

    async def get_pages(self):
        st = _load_state()
        known = {p._target_id for p in self._pages}
        for tid, info in st.get("tabs", {}).items():
            if tid not in known:
                self._pages.append(_NodePage(tid, info["url"]))
        return list(self._pages)

    async def get_or_create_cdp_session(self, target_id=None, focus=True, **kwargs):
        _log({"call": "BrowserSession.get_or_create_cdp_session", "target_id": target_id, "focus": focus})
        for p in self._pages:
            if p._target_id == target_id:
                return _NodeCDPSession(p, f"cdp_sess_{target_id}")
        raise RuntimeError(f"unknown target_id: {target_id}")

    async def stop(self):
        _log({"call": "BrowserSession.stop", "keep_alive": self.keep_alive})

    async def kill(self):
        _log({"call": "BrowserSession.kill"})
        raise AssertionError("Bridge MUST NEVER call session.kill()")

    async def close_page(self, page):
        tid = page._target_id
        st = _load_state()
        del st["tabs"][tid]
        _save_state(st)
        self._pages.remove(page)
        _log({"call": "BrowserSession.close_page", "target_id": tid})
