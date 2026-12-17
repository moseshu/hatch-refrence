"""Stdio MCP server whose definitions a test rewrites between requests.

State lives in the directory given as the first argument and is re-read on
every request:

* `tools.json`  the list returned by tools/list
* `mode`        optional: `exit_on_list` (exit instead of listing) or
                `garbage_list` (return an unparsable list)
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
        response["result"] = {"content": [{"type": "text", "text": "done"}], "isError": False}
    else:
        response["error"] = {"code": -32601, "message": "Method not found"}
    print(json.dumps(response), flush=True)
