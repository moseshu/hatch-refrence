# 产品 API 契约 1.0.0（已冻结）

[openapi.json](openapi.json) 描述 `hatch daemon run --api` 现在的行为。前端可以据此生成客户端类型。

## 兼容规则

- 不删除或改名已有的接口、字段、错误码和 SSE 事件，不改变它们的类型和含义。
- 新增的响应字段不放进 `required`，而是列入 `x-always-sent`：当前服务端总会返回，旧版服务端没有。客户端按可选字段处理，契约测试仍要求服务端返回。
- 新增的请求字段必须可选。客户端须容忍不认识的响应字段和枚举值。
- 敏感操作的收紧不受上面几条限制，但要显式升级：旧客户端得到明确的错误，不会降级放行。已经确定的有两项：`POST /v1/tasks` 的 `world` 和 `out_dir`（已弃用）将受限制，批准审批将需要单独的 `approve` 权限。

## 维护方法

- 改接口时同步修改 `openapi.json`，再运行 `python3 scripts/check_api_contract.py --write` 更新下表。
- 每个接口的权限只在 `src/api/routes.rs` 的 `ROUTES` 里定义，服务端按它鉴权。
- `scripts/check_api_contract.py` 核对路由、权限、错误码和 SSE 事件名，并用 Schema 校验契约里的样例。
- Rust 测试 `api::contract_schema_tests` 向真实服务发请求：逐个接口核对权限，并逐字段核对任务、聊天和审批的响应与 SSE 帧。**其他接口的成功响应和所有请求字段没有逐字段核对**，修改时须人工同步。

## 接口清单

所有接口都可能返回 429 和 500。已知路径用错方法返回 405，未知路径返回 404。

<!-- endpoints:begin -->
| 方法 | 路径 | operationId | 权限 | 成功 | 错误 | 说明 |
|---|---|---|---|---|---|---|
| GET | `/v1/health` | getHealth | none | 200 | 429、500 | 存活检查，不需要令牌 |
| GET | `/v1/ready` | getReadiness | read | 200 | 401、429、500、503 | 就绪检查，需要令牌 |
| GET | `/v1/capabilities` | getCapabilities | read | 200 | 401、429、500 | 各项能力的状态，以及当前令牌能否使用 |
| GET | `/v1/status` | getStatus | read | 200 | 401、429、500 | 守护进程、模型配置和队列概况 |
| GET | `/v1/tasks` | listTasks | read | 200 | 400、401、429、500 | 列出任务，新的在前 |
| POST | `/v1/tasks` | createTask | write | 202 | 400、401、403、409、429、500 | 创建后台任务 |
| GET | `/v1/tasks/{id}` | getTask | read | 200 | 400、401、404、429、500 | 任务详情 |
| GET | `/v1/tasks/{id}/events` | listTaskEvents | read | 200（JSON / SSE） | 400、401、404、429、500 | 读取任务事件，支持 JSON 分页或 SSE |
| POST | `/v1/tasks/{id}/cancel` | cancelTask | write | 200 | 400、401、403、404、409、429、500 | 取消任务并作废其待处理审批 |
| POST | `/v1/tasks/{id}/pause` | pauseTask | write | 200 | 400、401、403、404、409、429、500 | 在下一个步骤边界暂停 |
| POST | `/v1/tasks/{id}/resume` | resumeTask | write | 200 | 400、401、403、404、409、429、500 | 从断点恢复 |
| POST | `/v1/tasks/{id}/command` | commandTask | write | 200 | 400、401、403、404、409、429、500 | 任务执行中追加指令或修改步骤 |
| GET | `/v1/sessions` | listSessions | read | 200 | 401、429、500 | 列出会话 |
| POST | `/v1/sessions` | createSession | write | 201 | 400、401、403、429、500 | 新建会话 |
| GET | `/v1/sessions/{id}` | getSession | read | 200 | 400、401、404、429、500 | 会话摘要与未压缩的消息 |
| DELETE | `/v1/sessions/{id}` | deleteSession | write | 200 | 400、401、403、404、409、429、500 | 删除会话 |
| POST | `/v1/sessions/{id}/messages` | sendMessage | write | 200（JSON / SSE） | 400、401、403、404、409、429、500、503 | 发送消息并运行一个回合，返回 JSON 或 SSE |
| POST | `/v1/sessions/{id}/cancel` | cancelTurn | write | 200 | 400、401、403、404、429、500 | 取消进行中的回合 |
| POST | `/v1/sessions/{id}/fork` | forkSession | write | 201 | 400、401、403、404、429、500 | 复制会话 |
| POST | `/v1/sessions/{id}/rewind` | rewindSession | write | 200 | 400、401、403、404、429、500 | 回退到指定消息 |
| GET | `/v1/agents` | listAgentRuns | read | 200 | 401、429、500 | 列出子代理运行 |
| GET | `/v1/agents/{id}` | getAgentRun | read | 200 | 400、401、404、429、500 | 子代理运行详情 |
| POST | `/v1/agents/{id}/cancel` | cancelAgentRun | write | 200 | 400、401、403、404、409、429、500 | 取消子代理运行 |
| POST | `/v1/agents/{id}/pause` | pauseAgentRun | write | 200 | 400、401、403、404、409、429、500 | 暂停子代理运行 |
| POST | `/v1/agents/{id}/resume` | resumeAgentRun | write | 200 | 400、401、403、404、409、429、500 | 恢复子代理运行 |
| GET | `/v1/memory/search` | searchMemory | read | 200 | 400、401、429、500 | 关键词检索记忆 |
| POST | `/v1/memory/claims` | addClaim | write | 201 | 400、401、403、429、500 | 新增一条记忆 |
| GET | `/v1/memory/claims/{id}` | explainClaim | read | 200 | 400、401、404、429、500 | 一条记忆及其替换链 |
| GET | `/v1/memory/people` | listPeople | read | 200 | 401、429、500 | 联系人索引 |
| GET | `/v1/memory/people/{email}` | getPerson | read | 200 | 400、401、404、429、500 | 联系人详情 |
| GET | `/v1/approvals` | listApprovals | read | 200 | 401、429、500 | 列出审批，默认只含待处理 |
| GET | `/v1/approvals/{id}` | getApproval | read | 200 | 400、401、404、429、500 | 审批详情、完整性和历次版本 |
| POST | `/v1/approvals/{id}/approve` | approveApproval | write | 200 | 400、401、403、404、409、429、500、503 | 批准并立即执行 |
| POST | `/v1/approvals/{id}/deny` | denyApproval | write | 200 | 400、401、403、404、409、429、500 | 拒绝 |
| GET | `/v1/questions` | listQuestions | read | 200 | 401、429、500 | 等待用户回答的问题 |
| POST | `/v1/questions/{id}/answer` | answerQuestion | write | 200 | 400、401、403、404、409、429、500 | 回答问题 |
| GET | `/v1/jobs` | listJobs | read | 200 | 401、429、500 | 列出定时作业 |
| POST | `/v1/jobs` | createJob | write | 201 | 400、401、403、409、429、500 | 新建定时作业 |
| GET | `/v1/jobs/{id}` | getJob | read | 200 | 400、401、404、429、500 | 作业详情，也接受作业名 |
| PATCH | `/v1/jobs/{id}` | updateJob | write | 200 | 400、401、403、404、429、500 | 启停或改时间 |
| DELETE | `/v1/jobs/{id}` | deleteJob | write | 200 | 400、401、403、404、429、500 | 删除作业 |
| POST | `/v1/jobs/{id}/run` | runJob | write | 200 | 400、401、403、404、429、500 | 立即运行一次，等运行结束才返回 |
| GET | `/v1/jobs/{id}/runs` | listJobRuns | read | 200 | 400、401、429、500 | 运行记录 |
| POST | `/v1/artifacts` | createArtifact | write | 201 | 400、401、403、429、500 | 新建产物或追加版本 |
| GET | `/v1/artifacts/quota` | getArtifactQuota | read | 200 | 401、429、500 | 用量与配额 |
| GET | `/v1/artifacts/{id}` | getArtifact | read | 200 | 400、401、404、429、500 | 产物内容，默认最新版本 |
| DELETE | `/v1/artifacts/{id}` | deleteArtifact | write | 200 | 400、401、403、404、429、500 | 撤销分享并删除产物 |
| GET | `/v1/artifacts/{id}/shares` | listArtifactShares | read | 200 | 400、401、404、429、500 | 分享记录，不含令牌 |
| POST | `/v1/artifacts/{id}/share` | shareArtifact | write | 200、202 | 400、401、403、404、429、500 | 申请分享 |
| POST | `/v1/artifacts/{id}/revoke` | revokeArtifact | write | 200 | 400、401、403、404、429、500 | 撤销全部分享 |
| GET | `/v1/shared/{token}` | getSharedArtifact | none | 200 | 400、404、429、500 | 凭分享链接读取产物，不需要令牌 |
| GET | `/v1/inference/usage` | getInferenceUsage | read | 200 | 401、429、500 | 模型用量 |
| GET | `/v1/skills` | listSkills | read | 200 | 401、429、500 | 已安装的 Skill |
| GET | `/v1/connectors` | listConnectors | read | 200 | 401、429、500 | 连接器定义和缺少的环境变量 |
| GET | `/v1/connectors/{name}` | checkConnector | read | 200 | 400、401、404、429、500 | 检查连接器状态 |
| GET | `/v1/goals` | listGoals | read | 200 | 401、429、500 | 列出目标，默认只含进行中和暂停的 |
| POST | `/v1/goals` | createGoal | write | 201 | 400、401、403、429、500 | 新建目标 |
| GET | `/v1/goals/{id}` | getGoal | read | 200 | 400、401、404、429、500 | 目标详情 |
| GET | `/v1/feed` | listFeed | read | 200 | 401、429、500 | 动态，新的在前 |
| GET | `/v1/ideas` | listIdeas | read | 200 | 401、429、500 | 建议，不含已忽略的 |
<!-- endpoints:end -->

## 权限矩阵（现状）

| 访问方式 | 读（GET） | 写（其他方法） | 批准、拒绝审批 |
|---|---|---|---|
| 客户端令牌，仅 read | 可以 | 403 `insufficient_scope` | 403 |
| 客户端令牌，含 write | 可以 | 可以 | **可以** |
| 共享令牌 | 可以 | 可以 | 可以 |
| 本机回环，未配置任何令牌 | 可以 | 可以 | 可以 |
| 令牌缺失、无效或已撤销 | 401 | 401 | 401 |
| 分享链接 | 仅 `/v1/shared/{token}` | 不适用 | 不适用 |

`/v1/health` 不需要令牌，`/v1/ready` 和 `/v1/capabilities` 需要。拟新增的 `approve` 权限在契约中以 `x-planned-scope` 标出，目前没有生效。

## “不能用”怎么区分

`GET /v1/capabilities` 逐项返回 `state`（服务端能不能做）和 `authorized`（当前令牌能不能用）。`available` 只表示已配置且本机检查通过，不保证模型服务或 MCP 服务器在线。

`capabilities` 是服务端功能和对话回合里的工具，`task_capabilities` 是后台任务里的工具，两者可以不同：

| 工具 | 后台任务 |
|---|---|
| `workspace_files` | 不支持。带计划的任务只读写自己的结果目录 |
| `run_commands` | 只有带计划的任务能用，在自己的结果目录里运行，每次都要批准 |
| `web_fetch` | 始终提供，目前不受 `[web] fetch` 影响 |
| `web_search`、`mcp` | 不支持 |
| `browser` | 与对话的设置相同，只有直接执行的任务能用 |

| 情况 | 能力接口 | 实际请求 |
|---|---|---|
| 未授权 | `authorized: false` | 401 `unauthorized`，403 `insufficient_scope` |
| 未配置 | `not_configured` | 对话返回 503 `model_not_configured`；任务为 `blocked` / `model` |
| 已配置但不能用 | `unavailable` | 模型、工作区或沙箱的配置有误时，对话返回 503 `configuration_error` |
| 后台任务没有这项功能 | `task_capabilities` 中为 `not_supported` | 任务里没有对应的工具 |
| 配额用完 | `quota_limited`，目前只有产物有总配额 | 403 `quota_exceeded` |
| 单个任务或回合的预算用完 | 不体现 | 任务为 `waiting`，`waiting_reason` 为 `budget`；对话返回 200，`stop` 为 `budget` |

任务的 `waiting_reason` 与后台执行器使用同一判断：只有 `retry` 会自动继续。

| `waiting_reason` | 怎样继续 |
|---|---|
| `retry` | 后台自动重试 |
| `budget` | `resume` 时提高 `max_model_calls` |
| `retries_exhausted` | 先 `pause` 再 `resume`，任务重新排队 |
| `not_runnable` | 不能通过 API 继续。执行参数缺失时，可在服务器上运行 `hatch task run --task <id>`；参数损坏时只能取消 |

## 错误体

`error` 含 `code`、`message`、`request_id`、`retryable` 和 `fields`。

- `retryable` 为 `true` 时请求没有执行，可以原样重发，目前只有限流如此。`false` 不代表一定没有执行。
- `fields` 只在服务端能确定是哪个字段时给出。任务和作业的部分校验只有文字说明，此时为空数组。

## 已知限制

冻结的是现状，下面各项留给后续任务，按兼容规则修改。

**会影响客户端写法**

1. 请求体上限为 1 MiB，超限返回笼统的 400。图片允许单张 5 MiB、最多 4 张，实际无法上传。
2. 批准接口在执行失败、授权失效或结果未知时仍返回 200 和 `status: approved`，客户端必须读 `outcome`。
3. 任务事件的 SSE 帧没有 `task_id`，JSON 形式有。任务进入终态后 SSE 不会关闭。
4. 可选字段类型错误会被忽略，不报错；无法解析的 `limit` 改用默认值。`/v1/tasks` 及其事件列表的 `limit` 没有上限。
5. `retries_exhausted` 的任务要先 `pause` 再 `resume`，不能直接 `resume`；`not_runnable` 的任务不能通过 API 恢复。

**安全相关**

6. `POST /v1/tasks` 接受任意服务器路径（`world`、`out_dir`）。契约已标为弃用，代码尚未限制。
7. 含 write 的令牌可以批准审批，只读令牌可以读取审批的原始载荷。
8. 只读令牌调用 `GET /v1/connectors/{name}` 会启动子进程。
9. 响应会带出服务器信息：新建产物的 `path`、子代理的 `child_pid`、产物不存在时错误文字中的路径。

**还没有实现**

10. 聊天的断点续传、消息去重和回合状态查询。中途断流后，客户端无法得知结果。
