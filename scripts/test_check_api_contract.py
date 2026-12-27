"""Each kind of drift the contract check promises to catch, seeded and caught."""
import json
import shutil
import tempfile
import unittest
from pathlib import Path

import check_api_contract as c


class ContractDrift(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.root = Path(self.dir.name)
        shutil.copytree(c.ROOT / c.API, self.root / c.API)
        shutil.copytree((c.ROOT / c.SPEC).parent, (self.root / c.SPEC).parent)

    def replace(self, path, old, new):
        p = self.root / path
        text = p.read_text(encoding="utf-8")
        self.assertIn(old, text)
        p.write_text(text.replace(old, new, 1), encoding="utf-8")

    def edit_spec(self, change):
        p = self.root / c.SPEC
        spec = json.loads(p.read_text(encoding="utf-8"))
        change(spec)
        p.write_text(json.dumps(spec), encoding="utf-8")

    def assert_reports(self, text):
        problems = c.check(self.root)
        self.assertTrue(any(text in p for p in problems), problems)

    def test_the_repository_is_in_step(self):
        self.assertEqual(c.check(self.root), [])

    def test_a_new_route_is_reported(self):
        self.replace(c.API / "routes.rs", '("GET", ["v1", "ideas"])',
                     '("GET", ["v1", "inbox"]) => todo!(),\n        ("GET", ["v1", "ideas"])')
        self.assert_reports("ROUTES：代码有、契约没有 ('GET', '/v1/inbox')")

    def test_a_route_only_the_server_knows_is_reported(self):
        self.replace(c.API / "routes.rs", '("GET", ["v1", "ideas"])',
                     '("GET", ["v1", "inbox"]) => todo!(),\n        ("GET", ["v1", "ideas"])')
        self.replace(c.API / "routes.rs", '("GET", "/v1/ideas", Access::Read),',
                     '("GET", "/v1/ideas", Access::Read),\n    ("GET", "/v1/inbox", Access::Read),')
        self.assert_reports("路由：代码有、契约没有 ('GET', '/v1/inbox')")

    def test_a_removed_route_is_reported(self):
        self.replace(c.API / "routes.rs", '    ("GET", "/v1/ideas", Access::Read),\n', "")
        self.assert_reports("路由：契约有、代码没有 ('GET', '/v1/ideas')")

    def test_a_changed_server_scope_is_reported(self):
        self.replace(c.API / "routes.rs", '"/v1/tasks", Access::Write', '"/v1/tasks", Access::Read')
        self.assert_reports("POST /v1/tasks 的权限应为 read")

    def test_a_probe_that_starts_to_need_a_token_is_reported(self):
        self.replace(c.API / "routes.rs", '"/v1/health", Access::Public', '"/v1/health", Access::Read')
        self.assert_reports("GET /v1/health 的 security 与服务端是否公开不符")

    def test_an_example_that_lost_a_field_is_reported(self):
        def drop(spec):
            examples = spec["components"]["responses"]["NotFound"]["content"]["application/json"]["examples"]
            del examples["not_found"]["value"]["error"]["request_id"]
        self.edit_spec(drop)
        self.assert_reports("$.error.request_id 缺失")

    def test_a_later_field_made_required_is_reported(self):
        self.edit_spec(lambda s: s["components"]["schemas"]["TaskSummary"]["required"].append("waiting_reason"))
        self.assert_reports("x-always-sent 的 waiting_reason")

    def test_a_stream_example_with_another_shape_is_reported(self):
        def rename(spec):
            schema = spec["components"]["schemas"]["TurnReport"]
            schema["properties"]["reason"] = schema["properties"].pop("stop")
        self.edit_spec(rename)
        self.assert_reports("样例 answered 的 done：$.stop 未声明")

    def test_a_new_error_code_is_reported(self):
        self.replace(c.API / "agents.rs", '"not_owned"', '"other_process"')
        self.assert_reports("other_process")

    def test_a_changed_error_status_is_reported(self):
        self.replace(c.API / "agents.rs", "409,", "423,")
        self.assert_reports("(423, 'not_owned')")

    def test_a_renamed_sse_event_is_reported(self):
        self.replace(c.API / "chat.rs", '"approval_needed",', '"approval",')
        self.assert_reports("SSE 事件")

    def test_a_dangling_reference_is_reported(self):
        self.edit_spec(lambda s: s["components"]["schemas"].pop("Goal"))
        self.assert_reports("引用不存在：#/components/schemas/Goal")

    def test_a_wrong_scope_is_reported(self):
        self.edit_spec(lambda s: s["paths"]["/v1/tasks"]["post"].update({"x-required-scope": "read"}))
        self.assert_reports("POST /v1/tasks 的权限应为 write")

    def test_a_stale_table_is_reported(self):
        self.edit_spec(lambda s: s["paths"]["/v1/ideas"]["get"].update(summary="改过"))
        self.assert_reports("接口表已过期")


if __name__ == "__main__":
    unittest.main()
