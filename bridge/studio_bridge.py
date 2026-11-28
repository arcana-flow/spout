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
    from studio_runtime import STUDIO_OPERATION_TIMEOUT, StudioBridgeRuntime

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
                    async with asyncio.timeout(STUDIO_OPERATION_TIMEOUT):
                        _ok(await runtime.attach(req))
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
        try:
            await runtime.detach()
        except Exception:
            pass


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout = sys.stderr
    asyncio.run(main())
