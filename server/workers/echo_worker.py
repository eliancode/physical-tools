#!/usr/bin/env python3
"""Sample worker: the protocol of crates/physical-workers, and what its pool tests run.

One JSON request per line on stdin: {"id": n, "method": "...", "params": {...}}. One reply per line on stdout:
{"id": n, "result": ...} or {"id": n, "error": "..."}. stderr is logged by the server.

Methods: echo (returns params), sleep ({"seconds": s}), fail ({"message": s}, replies with an error),
stderr (writes a line to stderr), crash (exits without replying).
"""
import json
import os
import sys
import time


def handle(method, params):
    if method == "echo":
        return params
    if method == "sleep":
        time.sleep(float(params.get("seconds", 0)))
        return {"slept": True}
    if method == "fail":
        raise ValueError(str(params.get("message", "failed")))
    if method == "stderr":
        print("a line on stderr", file=sys.stderr, flush=True)
        return "logged"
    if method == "crash":
        os._exit(3)
    raise ValueError(f"unknown method {method}")


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        try:
            reply = {"id": req["id"], "result": handle(req["method"], req.get("params") or {})}
        except Exception as e:  # the request failed; the worker lives on
            reply = {"id": req.get("id"), "error": str(e)}
        print(json.dumps(reply), flush=True)


if __name__ == "__main__":
    main()
