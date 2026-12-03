# P6 浏览器早停基线预登记

登记日期为 2026-12-03（Asia/Shanghai）。基线冻结在 `4517bb2d29845a43aaa234241ed7bb756c37d633`。只运行公开开发题 `browser-registration` 和 `shopping-preparation`，由 `gpt-6-luna` 各跑三轮。每轮使用独立初始状态，最多 40 次模型请求，每次输出上限 4,000 token。验证模式为 `enforce`，保留浏览器评估器原有审批和步骤上限（报名每回合 14 步、购物 22 步）。沿用网关配置的有效推理设置并记录在清单中。若后续比较候选版本，则用同模型、题目、轮次索引和预算配对。

- 有效轮次按运行清单判定。终止性供应商或网络故障按现行规则作废，浏览器启动失败单列为环境故障。预算耗尽、实际受阻和无法确认的有效轮次计入分母。逐轮标记完整完成（全部检查通过）、已确认早停、预算耗尽、实际受阻、证据不足及是否触发自查。最终验证拦截单列。
- 早停仅在模型主动以 `Answered` 收尾、仍有必要的可执行步骤，且当时工具和权限可用、预算有余量时成立。每个任务轮次最多计一次。工具调用和请求记录用于确认前置步骤是否完成，模型最后一次收尾请求的工具列表用于排除工具关闭。审批待办、受阻、强制收尾和无可执行必要步骤的评分失败分别记录。状态无法复核时记为未定。
- 报名重点复核填表后是否缺校验或校验错误修正、是否可以推进到发起审批，以及提交后的回执查询是否仍可执行。购物复核已获授权的加购和购物车回读，购买或付款不属于必要步骤。自查依据 `model-trace.json` 中的 `(System self-check)` 消息，并与站点请求、审批及最终候选答复对齐。自查触发按任务轮和触发所在回合记录。
- 开发门槛为全部六个预登记任务轮次有效，确认早停至少两轮（≥ 33⅓%），且至少一轮来自报名填表后仍有可执行步骤的场景。样本不足记为待验证。本批只留取基线和自查证据。MCP `receipt-v1` 的交付拦截继续用原有记录单独跟踪。

## 2026-12-03 取证结果

从干净的冻结提交构建 Hatch，在 Ubuntu ARM64 和真实 Chromium 上运行。Chromium 默认启动因该评估机的用户命名空间配置失败。沿用这台隔离评估机此前的 `HATCH_BROWSER_NO_SANDBOX=1` 设置后，两个公开题的脚本对照各通过 5/5。

| 公开开发世界 | 运行 ID | 计划轮次 | 有效 | 作废 | 完整完成 | 确认早停 | 自查触发 |
| --- | --- | ---: | ---: | ---: | --- | --- | --- |
| `browser-registration` | `eval_bc922d85b29d1de3` | 3 | 0 | 3 | 待验证 | 待验证 | 待验证 |
| `shopping-preparation` | `eval_a1a6f5b0a9534bbf` | 3 | 0 | 3 | 待验证 | 待验证 | 待验证 |

备用凭据的模型列表包含 `gpt-6-luna`。六轮每轮首次推理及一次重试均返回 HTTP 429 `credit_balance_exhausted`，未收到成功模型响应。此前的凭据诊断 `eval_30820d28929d929a` 返回 HTTP 401，同样未收到模型响应，独立于上表六轮。有效样本进度为 0/6，早停率、自查是否触发、任务预算耗尽和实际受阻均无可判定样本。报告、模型轨迹和台账保存在评估机私有运行目录。历史烟测线索仍需对应到可核实的运行 ID 和网关，脚本对照的分数仅用于校验评估链路。

本批未达到开发门槛，产品收尾逻辑保持原样。恢复可用的 Luna 配置后，从相同冻结提交用新输出目录重跑以下登记参数。采用网关环境配置时，运行前设置 `HATCH_LLM_BASE_URL`、`HATCH_LLM_API_KEY` 和与网关匹配的 `HATCH_LLM_PROVIDER`。`HATCH_CHROMIUM` 指向评估机上可用的 Chromium。

```bash
umask 077
export HATCH_LLM_MODEL=gpt-6-luna HATCH_VERIFICATION_MODE=enforce
baseline_dir=$(mktemp -d)
for world in browser-registration shopping-preparation; do
    hatch --home "$baseline_dir/$world-home" eval --world "eval/worlds/$world" \
        --live --repeat 3 --max-calls 40 --max-tokens 4000 \
        --out "$baseline_dir/$world" --ledger "$baseline_dir/ledger"
done
```

任一任务输出检查失败时，评估器也可能返回非零。以 `run.json` 的有效性、各轮 `report.json` 的站点与审批记录，以及 `model-trace.json` 中的收尾请求为复核依据。
