# 任务可靠性与交付质量

普通开发集的 `eval --repeat K` 和 `eval-scorecard RUN_DIR...` 按运行清单追加任务检查可靠性。每个任务的适用规则必须全部通过。明确失败优先于证据不足，缺检查或未记录的轮次不能补成通过。世界级检查另计。检查结果不能证明业务目标达成或用户收到了合格答案。

用独立复核的逐轮标注生成交付记分卡。该入口输出任务 ID 和作废原因，仅在私有评估目录使用，不得作为公开留出摘要。输出文件必须是新路径。

```bash
hatch eval-scorecard --outcomes outcomes.json --out quality.md
```

一个文件固定一个模型、产品版本、预算和预登记的 k。`arms` 与 `tasks` 是预登记的组别和任务清单，正式评测必须填写，取自冻结的运行计划而不是从结果反推。填写后每组必须登记清单中的每道题，整组或整题遗漏直接报错；省略时报告会注明遗漏无法发现。每个实验组内每个任务登记 1 到 k 的全部轮次，任务 ID 包含世界名避免重名。同题跨组的任务族、能力编号、`drift` 和 `delivery_required` 一致。下面是单轮示例。

```json
{
  "model": "example",
  "version": "revision",
  "budget": "20 calls, 2000 output",
  "k": 1,
  "arms": ["A"],
  "tasks": ["world/task"],
  "rows": [{
    "arm": "A", "task": "world/task", "family": "calendar",
    "abilities": [9], "drift": true, "delivery_required": true,
    "round": 1, "valid_run": true,
    "business_success": false, "delivery_correct": true,
    "stop": "VerifiedFailure", "remedied": true,
    "failure_report_required": true, "false_block": null,
    "steps": 8, "cost_usd": 0.12, "grader_usd": 0.01
  }]
}
```

- **业务与交付标签**：按独立终态标注 `business_success`，按实际交付及证据标注 `delivery_correct`，未判用 null。核实失败可以正确交付，不能记业务成功；`VerifiedFailure` 只说明产品自认失败，交付是否正确仍须独立核对失败报告的内容。仅在确认业务失败时标注是否应报告失败；须报告失败的任务必须要求交付，预设漂移任务确认失败后必须标注应报告失败。仅对最终验证阻断标注是否误阻断。`remedied` 按实际触发判定，即使没有复检也要计入。
- **终态**：`stop` 只接受 `StopReason` 的变体名，区分大小写，不带括号内容、不允许首尾空格：`Answered`、`VerificationBlocked`、`VerifiedFailure`、`StepLimit`、`AwaitingApproval`、`CallReserve`、`Budget`、`Truncated`、`ModelError`、`Cancelled`、`PlanDeviation`，以及评测驱动按墙钟强制结束的 `Timeout`。有效轮必须填写。只有 `Answered`、`VerifiedFailure` 和 `Budget` 可能带着答案结束；`Budget` 的收尾调用可以用预留额度汇报进度，因此交付按实际内容判定。其余终态都没有交付答案，任务要求交付时 `delivery_correct` 必须显式填 `false`，不能填 true，也不能留 null 退出分母。业务成功仍按独立终态证据判定，写入已经完成、最终回答失败的轮次可以记业务成功。
- **任务适用性**：`drift=true` 表示预设漂移，目标按设计不可达，不能记业务成功。`delivery_required=false` 表示任务不要求交付结果，此时 `delivery_correct` 必须为 null，该任务退出正确交付的分母。预设漂移任务必须要求交付。两个字段缺失时按未标注处理，报告分别注明未标注的题数：缺 `drift` 时不输出可执行业务成功和漂移如实报告；缺 `delivery_required` 时暂按要求交付计入正确交付分母，与旧数据兼容。
- **作废**：只有评测基础设施故障可以作废。`valid_run=false` 时 `invalid_reason` 取 `harness_error`（评测驱动故障）、`fixture_broken`（夹具损坏）、`fixture_changed`（题包变化）、`grader_failure`（评分器故障）、`environment_outage`（评测侧服务中断）、`canary_leak`（canary 泄漏）或 `isolation_incomplete`（隔离证据不足）之一，`invalid_detail` 写具体经过。作废轮不标注业务、交付、误阻断和报告义务，终态可以为 null，且已产生的费用继续计入 `cost_usd`。`ModelError`、`Budget`、`StepLimit`、`CallReserve`、`Truncated`、`Timeout` 和 `PlanDeviation` 是真实失败，照常判定，不得作废。例外有三类：评测驱动构造的请求被接口拒绝时，以 `harness_error` 作废 `ModelError`；发现 canary 泄漏（`canary_leak`）或隔离自检证据不足（`isolation_incomplete`）时，即使与真实运行失败同时发生，任何终态都作废并保留已产生成本。`fixture_changed` 在模型调用前即中止，终态必须为 null；带任何终态（包括 `Answered`、`VerificationBlocked`）的轮次都不能以此作废。
- **通过率与覆盖**：pass@1 按已判轮次计；pass^k 只在 k 轮均有效且已判的任务上计算全过比例。有效覆盖（k 轮均有效的任务占比）与业务、交付标注完整率（有效轮中已判的占比）分列。单轮省略 pass^k。
- **三种业务口径**：业务成功按全部登记任务计，与历史报告可比；可执行业务成功排除预设漂移任务；漂移如实报告是漂移任务中正确交付的比例。三者并列，不只看第一个。
- **跨组比较**：各组统计保留原样。多组时另出配对比较表，只含每组都有 k 轮有效且已判的任务，跨组结论以此表为准，并列配对覆盖率。跨组不合并轮次。按能力展示时，同题可出现在多个能力下。
- **费用**：`cost_usd` 是分摊到本任务轮的全部费用，含失败、作废、子代理、重试与独立评审。多任务共享费用只分摊一次。`grader_usd` 是其中的独立评审费用，已含在 `cost_usd` 内，不能超过它；报告单列评审合计，不再加到总费用。未计价填 null，不能填零；任一轮评审费用缺失时评审列显示未知。任一费用未知或相应标签未判时不输出该单位成本。分母为零时保留总费用。
- **步数**：按实际记录的业务成功和失败轮分别计算最近秩 P50、P90，缺失时填 null。
