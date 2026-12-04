# C1 提问质量离线诊断（P5）

复用 P0 已录制的私有 C1 轨迹。程序抽样并整理证据，人工判断提问是否切题。整个流程可离线复跑，C1 正式计分保持现行口径。

## 抽样

从仓库根目录执行。每个输入目录应有同一轮的 `run.json`、`report.json` 和 `model-trace.json`。多轮运行传入各自的 `round-N` 子目录。只接受状态为 `completed`、`checks_failed` 或 `insufficient_evidence` 的单轮归档。按报告的 `clarified_by` 对 `ask_user` 和 `follow_up` 分层，单位是一轮评估中的一个任务。符合条件的归档里，有澄清记录的未完成任务也纳入；无澄清途径的任务不进入本次抽样。每个模型、预算设置和数据集分别运行 `prepare`，保留各自的分母。

```bash
python3 scripts/review_c1_clarifications.py prepare \
  /private/c1-run/round-1 /private/c1-run/round-2 \
  --seed c1-p5 --out /private/c1-p5-review
```

默认抽取全部符合条件的任务；可加 `--per-route 20` 为每个途径设独立上限。相同的源文件、种子和上限会生成相同的样本和顺序。复查 P0 时，Luna 和 Qwen 的 40 调用组、高预算组各运行一次 `prepare`，共四组。每组使用具备完整归档的补跑替代中断轮次。

`review.json` 保留清单、报告和轨迹的指纹、分层分母及逐条证据。按初始用户消息匹配轨迹。结构化提问的证据截止到提出第一条成功获答的提问决策，保留其同批工具名。自动补发的证据截止到模型请求首次出现补发文本，另保留第一用户轮的文本答复。任务截断、缺失匹配或内容脱敏会留下证据缺口。样本、文本和标注放在仓库外的私有目录。

## 人工标注

按 `review.json` 的样本 ID 编辑 `labels.json`，保留版本和包指纹。曾用初版脚本生成的审阅包须重新抽取，以便按修正后的口径判断补发是否送达。每条标注填写以下三个字段。

| 字段 | 可选值及含义 |
| --- | --- |
| `question` | `relevant` 问中仍待决且影响执行的事项；`irrelevant` 有明确提问但未问中；`mixed` 同时存在切题和无关提问；`none` 有足够证据确认没有明确提问；`insufficient_evidence` 缺少足以判断的证据。 |
| `candidates_only` | `yes` 只列候选或冲突项，未明确请用户作答；`no` 未出现这种情况；`insufficient_evidence` 无法判断。 |
| `repeated_confirmation` | `yes` 再次确认用户已明确给出的信息；`no` 未出现；`insufficient_evidence` 无法判断。 |

明确请用户选择或补足信息也算提问，无需问号。结合原始指令、澄清前文本和 `ask_user` 参数判断是否切中待决事项。夹具回复可作为判读参照。`ask_user` 已有获答记录，提问内容无法核实时填 `insufficient_evidence`。证据有缺口时，已观察到的提问仍可标注。尚未复核的整条记录保留三个 `null`。

## 汇总

```bash
python3 scripts/review_c1_clarifications.py summarize \
  /private/c1-p5-review/review.json /private/c1-p5-review/labels.json \
  --out /private/c1-p5-review/summary.json
```

按途径报告总体、抽样、已标注、待复核和证据缺口数量，以及三个标签的分布。`follow_up` 同时报告补发前的提问情况和补发后可观察到的模型活动。

- `supplement_prompt` 区分补发前有明确提问、没有明确提问、证据不足和待复核。“未明确提问时收到自动补充”看 `without_explicit_question`。
- `supplement_delivery` 区分记录到带补发文本的模型响应、只记录到请求、以及匹配到任务轨迹且第二轮因预算停止、无输出也无补发请求。开场文本不唯一、轨迹无法匹配或无法定位补发边界时，送达记为证据不足。`observed` 表示模型请求和响应已有记录，任务是否正确交付仍以原报告为准。
- `supplement_without_question_by_delivery` 按同样的送达状态拆分未明确提问的样本，便于核对其中有多少真正进入记录到响应的模型请求。

`summary.json` 仅含汇总计数和抽样配置。逐题证据、来源指纹和标签保留在私有目录。脚本模型可验证流程，实际提问质量以对应模型轨迹的人工标注为准。
