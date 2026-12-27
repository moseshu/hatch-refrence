#!/usr/bin/env python3
"""Check the product API contract against the Rust source.

Compares crates/hatch-cli/api/openapi.json with the route table the server
authorizes by, the error codes and the SSE event names in
crates/hatch-cli/src/api, and the endpoint table in the README next to it, and
checks the contract's own examples against its schemas. What the server really
answers is compared by the Rust tests api::contract_schema_tests: a renamed
JSON field passes this check, not those.

Usage: check_api_contract.py [--write]   (--write refreshes the README table)
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
API = Path("crates/hatch-cli/src/api")
SPEC = Path("crates/hatch-cli/api/openapi.json")
README = Path("crates/hatch-cli/api/README.md")
BEGIN, END = "<!-- endpoints:begin -->", "<!-- endpoints:end -->"
METHODS = ("get", "post", "put", "patch", "delete")


def shape(segments):
    """Path shape with every parameter as `{}`: names are not compared."""
    out = []
    for s in (s.strip() for s in segments.split(",")):
        out.append(s.strip('"') if s.startswith('"') else "{}")
    return "/" + "/".join(out)


def source_routes(text):
    """(routes in the dispatcher, {route: access} in `ROUTES`)."""
    table = text[text.index("pub const ROUTES"):]
    rows = re.findall(r'\(\s*"([A-Z]+)",\s*"([^"]+)",\s*Access::(\w+)', table[:table.index("\n];")])
    arms = re.findall(r'\(\s*"([A-Z]+)"\s*,\s*\[([^\]]+)\]\s*\)\s*=>', text[text.index("pub fn dispatch_json"):])
    return {(m, shape(p)) for m, p in arms}, {(m, anonymous(p)): a for m, p, a in rows}


def anonymous(path):
    return re.sub(r"{\w+}", "{}", path)


def spec_operations(spec):
    for path, item in spec["paths"].items():
        for method in METHODS:
            if method in item:
                yield method.upper(), path, item[method]


def walk(node):
    if isinstance(node, dict):
        yield node
        for v in node.values():
            yield from walk(v)
    elif isinstance(node, list):
        for v in node:
            yield from walk(v)


TYPES = {
    "object": lambda v: isinstance(v, dict),
    "array": lambda v: isinstance(v, list),
    "string": lambda v: isinstance(v, str),
    "boolean": lambda v: isinstance(v, bool),
    "integer": lambda v: isinstance(v, int) and not isinstance(v, bool),
    "number": lambda v: isinstance(v, (int, float)) and not isinstance(v, bool),
    "null": lambda v: v is None,
}


def mismatches(spec, schema, value, at="$"):
    """How `value` departs from `schema`, for the keywords this contract uses.
    A property the schema does not name counts: an example must show it."""
    while "$ref" in schema:
        node = spec
        for part in schema["$ref"].removeprefix("#/").split("/"):
            node = node[part]
        schema = node
    if "oneOf" in schema:
        if sum(not mismatches(spec, s, value, at) for s in schema["oneOf"]) != 1:
            return [f"{at} 不符合 oneOf 中恰好一项"]
        return []
    types = schema.get("type", [])
    types = [types] if isinstance(types, str) else types
    if types and not any(TYPES[t](value) for t in types):
        return [f"{at} 类型不符"]
    if "enum" in schema and value not in schema["enum"] or "const" in schema and value != schema["const"]:
        return [f"{at} 的值 {value!r} 未声明"]
    out = []
    if isinstance(value, dict) and "properties" in schema:
        known = schema["properties"]
        # `x-always-sent`: optional for a client, yet this server sends it.
        sent = schema.get("required", []) + schema.get("x-always-sent", [])
        out += [f"{at}.{k} 缺失" for k in sent if k not in value]
        out += [f"{at}.{k} 未声明" for k in value if k not in known]
        for k in value.keys() & known.keys():
            out += mismatches(spec, known[k], value[k], f"{at}.{k}")
    if isinstance(value, list) and "items" in schema:
        for i, item in enumerate(value):
            out += mismatches(spec, schema["items"], item, f"{at}[{i}]")
    return out


def frames(text):
    """(event, data) of an SSE sample; comment blocks carry neither."""
    for block in text.split("\n\n"):
        fields = dict(line.split(": ", 1) for line in block.splitlines() if not line.startswith(":"))
        if fields:
            yield fields["event"], json.loads(fields["data"])


def example_problems(spec):
    replies = [r for _, _, op in spec_operations(spec) for r in op["responses"].values()]
    for reply in replies + list(spec["components"]["responses"].values()):
        for media, content in reply.get("content", {}).items():
            samples = {k: e["value"] for k, e in content.get("examples", {}).items()}
            if "example" in content:
                samples["example"] = content["example"]
            for name, value in samples.items():
                if media != "text/event-stream":
                    yield from (f"样例 {name}：{m}" for m in mismatches(spec, content["schema"], value))
                    continue
                events = {e["event"]: e["data"] for e in content["x-sse-events"]}
                for event, data in frames(value):
                    if event not in events:
                        yield f"样例 {name}：未声明的事件 {event}"
                    else:
                        yield from (f"样例 {name} 的 {event}：{m}" for m in mismatches(spec, events[event], data))


def diff(what, source, spec):
    return [f"{what}：代码有、契约没有 {x}" for x in sorted(source - spec)] + [
        f"{what}：契约有、代码没有 {x}" for x in sorted(spec - source)
    ]


def table(spec):
    rows = ["| 方法 | 路径 | operationId | 权限 | 成功 | 错误 | 说明 |", "|---|---|---|---|---|---|---|"]
    for method, path, op in spec_operations(spec):
        codes = [c for c in op["responses"]]
        good = "、".join(c for c in codes if c < "400")
        if any("text/event-stream" in r.get("content", {}) for r in op["responses"].values()):
            good += "（JSON / SSE）"
        bad = "、".join(c for c in codes if c >= "400")
        rows.append(
            f"| {method} | `{path}` | {op['operationId']} | {op['x-required-scope']} | {good} | {bad} | {op['summary']} |"
        )
    return "\n".join(rows)


def with_table(readme, spec):
    head, rest = readme.split(BEGIN, 1)
    _, tail = rest.split(END, 1)
    return f"{head}{BEGIN}\n{table(spec)}\n{END}{tail}"


def check(root):
    problems = []
    spec = json.loads((root / SPEC).read_text(encoding="utf-8"))
    sources = {p.name: p.read_text(encoding="utf-8") for p in sorted((root / API).glob("*.rs"))}

    routes, table_rows = source_routes(sources["routes.rs"])
    if not routes or not table_rows:
        problems.append("没有从 routes.rs 解析出任何路由，检查脚本需要更新")
    ops = list(spec_operations(spec))
    problems += diff("ROUTES", routes, set(table_rows))
    problems += diff("路由", set(table_rows), {(m, anonymous(p)) for m, p, _ in ops})

    ids = [op["operationId"] for _, _, op in ops]
    problems += [f"operationId 重复：{i}" for i in sorted({i for i in ids if ids.count(i) > 1})]
    for method, path, op in ops:
        access = table_rows.get((method, anonymous(path)))
        want = {"Public": "none", "Read": "read", "Write": "write"}.get(access)
        if want and op["x-required-scope"] != want:
            problems.append(f"{method} {path} 的权限应为 {want}")
        if want and (op["security"] == []) != (want == "none"):
            problems.append(f"{method} {path} 的 security 与服务端是否公开不符")
        named = {p["name"] for p in op.get("parameters", []) if p["in"] == "path"}
        if named != set(re.findall(r"{(\w+)}", path)):
            problems.append(f"{method} {path} 的路径参数与声明不符")

    responses = spec["components"]["responses"]
    codes = {(int(s), c) for t in sources.values() for s, c in re.findall(r'ApiError::new\(\s*(\d+),\s*"(\w+)"', t)}
    declared = {(r["x-http-status"], c) for r in responses.values() for c in r["x-error-codes"]}
    # 200 is the code of an error inside a stream that has already started.
    late = {(200, c) for n in walk(spec["paths"]) for e in n.get("x-sse-events", []) for c in e.get("x-error-codes", [])}
    problems += diff("错误码", codes, declared | late)
    for method, path, op in ops:
        for status, r in op["responses"].items():
            name = r.get("$ref", "").rsplit("/", 1)[-1]
            if name in responses and str(responses[name]["x-http-status"]) != status:
                problems.append(f"{method} {path} 的 {status} 引用了 {name}")

    events = set()
    for name in ("chat.rs", "task_events.rs"):
        events |= set(re.findall(r'\.event\(\s*"(\w+)"', sources[name]))
        events |= set(re.findall(r'\.event_with_id\(\s*[\w.]+,\s*"(\w+)"', sources[name]))
    shown = {e["event"] for n in walk(spec["paths"]) for e in n.get("x-sse-events", [])}
    problems += diff("SSE 事件", events, shown)

    used = {n["$ref"] for n in walk(spec) if isinstance(n.get("$ref"), str)}
    for ref in sorted(used):
        node = spec
        for part in ref.removeprefix("#/").split("/"):
            node = node.get(part) if isinstance(node, dict) else None
        if node is None:
            problems.append(f"引用不存在：{ref}")
    for name in spec["components"]["schemas"]:
        if f"#/components/schemas/{name}" not in used:
            problems.append(f"没有用到的 schema：{name}")

    for node in walk(spec["components"]["schemas"]):
        for name in node.get("x-always-sent", []):
            if name not in node["properties"] or name in node.get("required", []):
                problems.append(f"x-always-sent 的 {name} 须是已声明的可选字段")

    problems += example_problems(spec)

    readme = (root / README).read_text(encoding="utf-8")
    if with_table(readme, spec) != readme:
        problems.append("README 的接口表已过期，运行 scripts/check_api_contract.py --write")
    return problems


def main():
    if sys.argv[1:] == ["--write"]:
        spec = json.loads((ROOT / SPEC).read_text(encoding="utf-8"))
        path = ROOT / README
        path.write_text(with_table(path.read_text(encoding="utf-8"), spec), encoding="utf-8")
    elif sys.argv[1:]:
        sys.exit(__doc__)
    problems = check(ROOT)
    for p in problems:
        print(p, file=sys.stderr)
    if problems:
        sys.exit(1)
    print("API 契约与源码一致（真实响应由 Rust 测试核对）")


if __name__ == "__main__":
    main()
