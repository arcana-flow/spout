"""Newline-delimited JSON entry point for the local YouTube Studio bridge."""

from __future__ import annotations

import asyncio
import json
import sys
from typing import Any

_proto_out = sys.stdout


def _emit(payload: dict[str, Any]) -> None:
    _proto_out.write(json.dumps(payload, separators=(",", ":")) + "\n")
    _proto_out.flush()


def _ok(data: Any) -> None:
    _emit({"ok": True, "data": data})


def _err(code: str, message: str) -> None:
    _emit({"ok": False, "code": code, "error": message})


async def main() -> None:
    from studio_runtime import STUDIO_OPERATION_TIMEOUT, StudioActionCancelled, StudioBridgeRuntime

    runtime = StudioBridgeRuntime()
    requests = asyncio.Queue()

    async def read_requests() -> None:
        active = None
        while line := await asyncio.to_thread(sys.stdin.readline):
            if not line.strip():
                continue
            try:
                req = json.loads(line)
                op = req.get("op")
            except (ValueError, AttributeError) as exc:
                await requests.put((exc, None))
                continue
            if op == "cancel_action":
                if active is not None:
                    active.set()
                continue
            active = asyncio.Event() if op in ("attach", "execute_action") else None
            await requests.put((req, active))
            if op == "detach":
                return
        await requests.put((None, None))

    reader = asyncio.create_task(read_requests())
    try:
        while True:
            req, cancel_event = await requests.get()
            if req is None:
                break
            if isinstance(req, Exception):
                _err("action_failed", str(req))
                continue
            op = req.get("op")
            runtime.cancel_event = cancel_event
            try:
                if op == "attach":
                    async with asyncio.timeout(STUDIO_OPERATION_TIMEOUT):
                        _ok(await runtime.attach(req))
                elif op == "check_runtime":
                    from importlib.metadata import version

                    runtime._import_browser_session()
                    _ok({"python": sys.executable, "browser_use": version("browser-use")})
                elif op == "inspect_state":
                    _ok(await runtime.inspect_state(str(req.get("tab_id") or "")))
                elif op == "execute_action":
                    async with asyncio.timeout(STUDIO_OPERATION_TIMEOUT):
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
            except StudioActionCancelled as exc:
                _err("cancelled", str(exc))
            except TimeoutError:
                _err("action_failed", f"Studio {op} timed out waiting for Chrome or the page")
            except ConnectionError as exc:
                _err("disconnected", str(exc))
            except RuntimeError as exc:
                msg = str(exc)
                code = "launch_failed" if "browser-use==" in msg else "action_failed"
                _err(code, msg)
            except Exception as exc:
                _err("action_failed", str(exc))
            finally:
                runtime.cancel_event = None
    finally:
        await reader
        try:
            await runtime.detach()
        except Exception:
            pass


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout = sys.stderr
    asyncio.run(main())
