#!/usr/bin/env python3
"""A tiny stdio MCP server used to exercise record, export and check.

It speaks newline-delimited JSON-RPC and offers one tool, `add`.
Set NOTES_MCP_REGRESSION=1 to make `add` return a wrong sum.
"""

import json
import os
import sys

TOOLS = [
    {
        "name": "add",
        "description": "Add two integers.",
        "inputSchema": {
            "type": "object",
            "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}},
            "required": ["a", "b"],
        },
    }
]


def answer(method, params):
    if method == "initialize":
        return {
            "protocolVersion": params.get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "notes-test-server", "version": "1.0.0"},
        }
    if method == "tools/list":
        return {"tools": TOOLS}
    if method == "tools/call" and params.get("name") == "add":
        arguments = params.get("arguments", {})
        total = arguments["a"] + arguments["b"]
        if os.environ.get("NOTES_MCP_REGRESSION") == "1":
            total += 1
        return {"content": [{"type": "text", "text": str(total)}]}
    return None


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        if "id" not in message:
            continue
        result = answer(message.get("method"), message.get("params") or {})
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        if result is None:
            reply["error"] = {"code": -32601, "message": "method not found"}
        else:
            reply["result"] = result
        sys.stdout.write(json.dumps(reply) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
