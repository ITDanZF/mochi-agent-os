#!/usr/bin/env python3
"""
Zero-dependency stdio -> Streamable HTTP bridge for Mochi OS MCP.
Allows legacy stdio-only MCP clients to connect to http://127.0.0.1:18765/mcp.

Usage:
  MOCHI_MCP_URL=http://127.0.0.1:18765/mcp MOCHI_MCP_TOKEN=mochi_mcp_xxx python scripts/mcp_stdio_bridge.py
"""
import json
import os
import sys
import urllib.error
import urllib.request

URL = os.environ.get("MOCHI_MCP_URL", "http://127.0.0.1:18765/mcp").strip()
TOKEN = os.environ.get("MOCHI_MCP_TOKEN", "").strip()
session_id = ""


def post_jsonrpc(payload: bytes) -> bytes | None:
    global session_id
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json",
    }
    if TOKEN:
        headers["Authorization"] = f"Bearer {TOKEN}"
    if session_id:
        headers["Mcp-Session-Id"] = session_id
    req = urllib.request.Request(URL, data=payload, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=65) as resp:
            sid = resp.headers.get("Mcp-Session-Id")
            if sid:
                session_id = sid.strip()
            body = resp.read()
            return body if body.strip() else None
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return json.dumps({
            "jsonrpc": "2.0",
            "id": None,
            "error": {"code": -32000, "message": f"HTTP {e.code}: {raw}"},
        }).encode("utf-8")


def main() -> None:
    for line in sys.stdin:
        s = line.strip()
        if not s:
            continue
        reply = post_jsonrpc(s.encode("utf-8"))
        if reply:
            sys.stdout.write(reply.decode("utf-8", "replace").strip() + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()
