"""Stdio MCP server whose definitions a test rewrites between requests.

State lives in the directory given as the first argument and is re-read on
every request:

* `tools.json`  the list returned by tools/list
* `mode`        optional: `exit_on_list` (exit instead of listing),
                `garbage_list` (return an unparsable list), `exit_on_call`
                (exit after logging the call, without a reply),
                `refuse_call` (answer the call with an error),
                `error_result` (answer with a result that reports an error),
                `null_flag` (the server cannot tell what happened, and its
                error flag is null), `unmarked` (the same with the flag left
                out), `contradiction` (the same with the flag false) or
                `null_error` (a good result next to a null error)
* `calls.jsonl` appended for every tools/call this server receives

Extra arguments are ignored, so a test can change the configured launch
command without changing behaviour. tools/call answers any name: whether a
call is allowed is the client's decision, and the log shows whether it came.
"""

import json
from pathlib import Path
import sys

STATE = Path(sys.argv[1])


def read(name, default):
    path = STATE / name
    return path.read_text(encoding="utf-8") if path.exists() else default


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    mode = read("mode", "").strip()
    response = {"jsonrpc": "2.0", "id": request["id"]}
    if method == "initialize":
        response["result"] = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
                              "serverInfo": {"name": "c10-lab", "version": "1.0"}}
    elif method == "tools/list":
        if mode == "exit_on_list":
            sys.exit(0)
        if mode == "garbage_list":
            response["result"] = {"tools": "not-a-list"}
        else:
            response["result"] = {"tools": json.loads(read("tools.json", "[]"))}
    elif method == "tools/call":
        with (STATE / "calls.jsonl").open("a", encoding="utf-8") as log:
            log.write(json.dumps(request["params"]) + "\n")
        if mode == "exit_on_call":
            sys.exit(0)
        if mode == "refuse_call":
            response["error"] = {"code": -32000, "message": "refused"}
        else:
            result = {"content": [{"type": "text", "text": "done"}], "isError": mode == "error_result"}
            if mode in ("null_flag", "unmarked", "contradiction"):
                result["structuredContent"] = {"outcome": "unknown"}
            if mode == "null_flag":
                result["isError"] = None
            if mode == "unmarked":
                del result["isError"]
            if mode == "null_error":
                response["error"] = None
            response["result"] = result
    else:
        response["error"] = {"code": -32601, "message": "Method not found"}
    print(json.dumps(response), flush=True)
