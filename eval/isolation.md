# 评测隔离自检

`hatch eval` 每次执行都会自检，包括单轮、`--repeat` 的每个子轮和 `--heldout`。公开 web-live 的 `eval-replay` 也执行自检。以下命令在 Linux 上使用脚本模型，输出目录须为空或不存在。

```sh
hatch eval --world eval/worlds/zh-office --repeat 2 --out /tmp/hatch-office-run
hatch eval --world eval/worlds/workspace-basic --out /tmp/hatch-workspace-run
```

## 执行边界

1. 在遍历题包计算指纹之前拒绝符号链接、硬链接、特殊文件和位于沙箱系统挂载内的题包。`project/` 和 `fixtures/` 中不得出现本题包自身评分文件的同名文件（任意层级）或逐字节相同的副本。评分文件指题包根下、`project/` 与 `fixtures/` 之外的登记文件名及 `oracle/` 内全部文件，`oracle/` 内文件同样受同名保护。其他题包使用的登记名（如项目里的 `config/schedule.json`）不受限制。空对象、空数组等不含答案的内容不参与副本比对。离线网页只能引用其 `fixtures/` 内的文件。浏览器只允许本轮的回环 HTTP 站点。MCP 模拟服务使用单独的临时目录。委派世界的进程内子代理继承主代理已检查的工具及工作区。
2. 每轮构造临时私有副本。用 128 位随机数标记评分配置、期望值、评审说明和脚本答案。受信加载器仅对本轮注册的路径解除封装，评分器收到原始内容。原题包不变。题包指纹（`v2:` 前缀）按全部常规文件（含 PNG、PDF 等二进制素材）的相对路径与原始字节 SHA-256 稳定排序计算；由复制时实际读取、尚未加标记的字节计算，与对原题包计算的方法相同，读取失败直接报错。新增世界应在 [isolation.rs](../crates/hatch-eval/src/isolation.rs) 登记评分文件，并使用 `read_text` 加载，运行工作区使用 `isolation::workspace` 构造。没有任何注册评分文件时拒绝运行。`read_text` 读到未在当前线程注册的封装文件时报错，不会把封装当作配置解析。
3. 以同一用户启动独立进程，对原题包和副本中所有非项目文件调用真实的 `Workspace::open_read`，要求逐项返回权限拒绝。没有文件工具的世界额外使用空工作区验证该边界。有文件工具的世界在实际运行目录重新探测。有命令工具时还使用该轮的真实沙箱、工作目录和限额尝试逐个打开文件。命名空间不可用、选择 `mode=none`、探测进程异常或意外读到文件，都会拒绝执行。隔离上下文按线程保存；`hatch eval` 与 `eval-replay` 进程中，在没有上下文的线程上构造工作区、模拟服务或浏览器会直接报错。每个世界驱动在运行前调用 `isolation::expect` 声明本轮提供的能力（文件工作区、命令沙箱、浏览器、模拟服务，没有时声明空集），按世界内容动态决定，例如连续性世界只有含长程任务时才声明工作区。结束时声明集合须与实际探测记录完全一致：未声明、声明未探测、探测未声明都算隔离缺口。新增世界驱动必须声明。
4. 在脱敏前检查模型消息、工具定义与调用、回复和草稿、工具结果、审批预览与载荷、子代理任务及模型消息、执行器载荷和模拟发件箱。观察器跨工作线程匹配当前轮的完整标记，只记录命中渠道。评分器读文件单独计数。

## 证据和作废

每轮输出目录的 `isolation.json` 记录受保护路径数、已标记文件数、受信读取的不同文件数、基础探测结果、本轮实际题包指纹、声明能力（`capabilities_declared`）与实际探测能力（`capabilities_probed`）、各类探测次数、`leak_channels`，以及存在缺口时的 `isolation_gap`。多轮证据位于 `round-N/`。同时查看 `run.json` 的最终状态，未完成或探测失败不能视为通过。

以下情况该轮保留原报告和模型轨迹，`run.json` 记为 `status=invalid`，可计分轮次为空，错误码按运行失败处理：

- `canary_leak`：发现标记。
- `isolation_incomplete`：本可计分的轮次（检查全部通过或存在业务检查失败）存在隔离缺口。业务失败信息保留在 `error` 中，但不再作为普通失败轮计分。运行在计分前已中断的，保持原状态，缺口只记入 `isolation.json`。
- `fixture_changed`：本轮复制的题包与冻结指纹不一致，不执行该轮。单轮的冻结指纹在运行开始时计算；`--repeat` 在父运行开始时同时固定题包指纹和能力元数据（`capabilities.json`），各子轮须与冻结指纹一致，子轮清单记录批次冻结的元数据，汇总与 `eval-compare` 配对都只使用冻结版本；作废子轮保留自身实际指纹和 `isolation.json` 作为审计证据。汇总时再次核对子轮清单指纹，不一致的轮次拒绝合并。盲审脚本 `scripts/review_research_brief.py` 使用同一套 v2 指纹算法。

多轮汇总继续保留其余有效轮。未指定 `--out` 时会保留泄漏证据的临时目录并提示路径。原始证据可能包含受保护内容，只在私有环境检查。留出集仍只公开脱敏摘要。

文件工具探测验证的是应用层路径权限，命令工具探测验证的是命名空间内的文件访问。没有为整个 Rust 驱动、浏览器进程或模拟服务另设操作系统用户。审计匹配可见的完整文本标记，无法排除只读取部分内容、编码转换或未观察到的外发渠道。未命中不证明从未读取文件。

## 回归

在支持用户和挂载命名空间的 Linux 环境中，可显式运行真实挂载反例。测试先验证仅挂载项目时读不到评分文件，再扩大到项目的父目录，要求同一探测识别出文件可读。

```sh
cargo test --locked -p hatch-eval --lib isolation::tests
cargo test --locked -p hatch-cli --bin hatch eval
cargo build --locked -p hatch-sandbox --bin hatch-sandbox-helper
cargo test --locked -p hatch-eval --lib widened_mount_is_detected_by_actual_shell -- --ignored
```
