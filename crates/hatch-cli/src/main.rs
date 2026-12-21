//! `hatch` — a personal agent assistant for mail and calendar.

mod api;
mod app;
mod commands;
mod config;
mod interrupt;
mod sched;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "hatch",
    version,
    about = "hatch — 个人 Agent 助手（邮件与日程、记忆、工具、浏览器、子代理、定时任务、技能、MCP、审批）"
)]
struct Cli {
    /// 数据目录（默认 $HATCH_HOME 或 ~/.hatch）
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// See `TaskCmd`: the `Task` variant holds the large task command.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// 创建数据目录、配置文件与数据库
    Init {
        #[arg(long)]
        force: bool,
    },
    /// 邮件 + 日程分诊
    Triage {
        #[command(subcommand)]
        cmd: commands::triage::TriageCmd,
    },
    /// 审批队列
    Approvals {
        #[command(subcommand)]
        cmd: commands::approvals::ApprovalsCmd,
    },
    /// 回答 ask_user 提问
    Questions {
        #[command(subcommand)]
        cmd: commands::questions::QuestionsCmd,
    },
    /// 常设授权
    Grants {
        #[command(subcommand)]
        cmd: commands::grants::GrantsCmd,
    },
    /// 长期记忆与联系人
    Memory {
        #[command(subcommand)]
        cmd: commands::memory::MemoryCmd,
    },
    /// 日历
    Calendar {
        #[command(subcommand)]
        cmd: commands::calendar::CalendarCmd,
    },
    /// 交互式对话（Ctrl-C 停止当前任务，连按两次退出）
    Chat {
        /// 继续指定会话（同 --resume）
        #[arg(long, alias = "resume")]
        session: Option<String>,
        /// 允许文件与命令工具访问的目录（覆盖配置 [workspace] root）
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// 开启新会话（默认继续最近一次）
        #[arg(long)]
        new: bool,
        /// 流式输出回答（也可在配置 [limits] stream = true）
        #[arg(long)]
        stream: bool,
        /// 计划模式：先制定结构化计划、等批准后再执行（也可在配置 [agent] plan_mode = true）
        #[arg(long)]
        plan: bool,
        /// 绑定已有计划：每 N 步重锚定、偏离即停（D2）。计划须已批准或执行中
        #[arg(long)]
        plan_id: Option<String>,
    },
    /// 单次提问
    Ask {
        text: String,
        /// 本次命令的模型调用上限（含重试）
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_calls: Option<u64>,
        /// 工作模型每次输出上限，独立语义裁判使用 limits.grader_max_tokens
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_tokens: Option<u32>,
        #[arg(long, alias = "resume")]
        session: Option<String>,
        /// 允许文件与命令工具访问的目录（覆盖配置 [workspace] root）
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// 流式输出回答（也可在配置 [limits] stream = true）
        #[arg(long)]
        stream: bool,
        /// 计划模式：先制定结构化计划、等批准后再执行（也可在配置 [agent] plan_mode = true）
        #[arg(long)]
        plan: bool,
        /// 附带的图片文件（可重复，最多 4 张；PNG/JPEG/GIF/WebP，单张 ≤5MiB）
        #[arg(long = "image")]
        images: Vec<PathBuf>,
        /// 绑定已有计划：每 N 步重锚定、偏离即停（D2）。计划须已批准或执行中
        #[arg(long)]
        plan_id: Option<String>,
    },
    /// 查看未读通知摘要
    Digest {
        /// 包含静默通知
        #[arg(long)]
        all: bool,
        /// 标记为已读
        #[arg(long)]
        mark_read: bool,
    },
    /// 运行沙盒评估
    Eval {
        /// 评估世界目录（默认 eval/worlds/zh-office）
        #[arg(long)]
        world: Option<PathBuf>,
        /// 使用真实模型（会产生费用）
        #[arg(long)]
        live: bool,
        /// live 模式下每个独立任务的模型调用上限，定时任务按每次运行计（默认不限制）
        #[arg(long)]
        max_calls: Option<u64>,
        /// live 工作模型的输出上限（含推理 token），独立语义裁判使用 limits.grader_max_tokens
        #[arg(long, default_value_t = 4000)]
        max_tokens: u32,
        /// 推理模型的推理强度：low / medium / high（默认取配置或环境变量）
        #[arg(long)]
        reasoning_effort: Option<String>,
        /// L0 Observe（目前用于多轮外部协调）。指定评审模型配置名，或在环境变量模式下指定评审模型 ID。
        #[arg(long, requires_all = ["live", "out"])]
        intent_review_model: Option<String>,
        /// L0 评审独立请求上限，包含重试（默认 12）。
        #[arg(long, requires = "intent_review_model")]
        intent_review_max_calls: Option<u64>,
        /// 公开报名 --live 默认用 HATCH_C9_JUDGE_*。可指定 config.toml 中的裁判名。显式 env 缺少独立配置时会使用 HATCH_LLM_*。
        #[arg(long)]
        c9_judge_model: Option<String>,
        /// 公开报名 --live 复现旧规则评分，跳过语义裁判。
        #[arg(long, requires = "live", conflicts_with_all = ["c9_judge_model", "heldout"])]
        c9_rule_only: bool,
        /// 浏览器世界：验证拦截后给模型一次有界自主补救机会（默认关；留出集不支持）。
        #[arg(long, conflicts_with = "heldout")]
        verification_remediation: bool,
        /// C9 语义裁判独立请求上限，包含重试（默认 4）。
        #[arg(long, requires = "c9_judge_model")]
        c9_judge_max_calls: Option<u64>,
        /// C9 语义裁判每次请求的输出 token 上限（默认 2048，为推理模型预留思考与 JSON 空间）。
        #[arg(long, requires = "c9_judge_model")]
        c9_judge_max_tokens: Option<u32>,
        /// 新的空输出目录（运行清单、报告和诊断轨迹）
        #[arg(long)]
        out: Option<PathBuf>,
        /// 同一世界独立运行 N 次，每轮重新初始化状态和调用预算（默认 1）
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// 仅记忆世界：自动召回方式 auto / off / legacy（对照实验用；产品始终是 auto）
        #[arg(long)]
        recall: Option<String>,
        /// 把 --world 当作仓库外的留出集运行：先查独立性，终端只显示汇总，完整报告写入 --out
        #[arg(long)]
        heldout: bool,
        /// 运行台账目录（可用 HATCH_EVAL_LEDGER 为开发集长期配置）
        #[arg(long)]
        ledger: Option<PathBuf>,
        /// 为台账预登记假设、改动及预期影响的 JSON 文件
        #[arg(long)]
        attempt: Option<PathBuf>,
    },
    /// 预检或独立运行 C9 报名离线裁判
    EvalC9Judge(commands::eval_c9_judge::Options),
    /// 将同一批 C9 审批点快照的旧规则与已保存裁判结果做离线双判
    EvalC9Compare(commands::eval_c9_compare::Options),
    /// 汇总一批评估运行的能力记分卡
    EvalScorecard {
        /// 用逐任务标注的 JSON 批次统计可靠性、交付质量与单位成本
        #[arg(long, conflicts_with_all = ["runs", "by_model"])]
        outcomes: Option<PathBuf>,
        /// 一个或多个含 run.json 的运行目录
        #[arg(required_unless_present = "outcomes")]
        runs: Vec<PathBuf>,
        /// 将 Markdown 记分卡写入此文件
        #[arg(long)]
        out: Option<PathBuf>,
        /// 按实际模型并排显示同一版本的能力结果
        #[arg(long)]
        by_model: bool,
    },
    /// 按题目和轮次比较同一模型的基线与候选运行
    EvalCompare {
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        /// 将完整配对报告写入 JSON 文件
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 按预登记门槛对比同一版本的开发集与留出集
    EvalTransfer {
        /// 开发集顶层运行目录，可重复传入
        #[arg(long, required = true)]
        development: Vec<PathBuf>,
        /// 留出集顶层运行目录，可重复传入
        #[arg(long, required = true)]
        heldout: Vec<PathBuf>,
        /// 预登记判定规则 JSON 文件
        #[arg(long)]
        criteria: PathBuf,
        /// 将汇总写入 Markdown 文件
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 将评分组件输出与人工锚点及退化对照比较
    EvalCalibrate {
        #[arg(long)]
        anchors: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 按首个差异阶段、失败类别和稳定特征归组开发集回放
    EvalGroup {
        #[arg(long)]
        cases: PathBuf,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 用固定种子为离线网页研究生成独立的开发用例
    EvalVariant {
        #[arg(long, default_value = "eval/worlds/web-live")]
        template: PathBuf,
        #[arg(long)]
        seed: u64,
        #[arg(long)]
        out: PathBuf,
    },
    /// 离线重放 web-live 的脚本模型响应，定位首个差异
    EvalReplay {
        #[arg(long, default_value = "eval/worlds/web-live")]
        world: PathBuf,
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// 预先登记应出现差异的阶段
        #[arg(long, default_value = "identical")]
        expect_stage: String,
    },
    /// 文件检查点：查看与回退 hatch 做过的文件修改
    Checkpoint {
        #[command(subcommand)]
        cmd: commands::checkpoint::CheckpointCmd,
    },
    /// 子代理：类型与运行记录
    Agents {
        #[command(subcommand)]
        cmd: commands::agents::AgentsCmd,
    },
    /// 会话：列表、查看、复制（fork）、回退（rewind）
    Session {
        #[command(subcommand)]
        cmd: commands::session::SessionCmd,
    },
    /// 定时任务：新建、列表、启停、立即运行、运行记录
    Jobs {
        #[command(subcommand)]
        cmd: commands::jobs::JobsCmd,
    },
    /// 每日简报
    Brief {
        #[command(subcommand)]
        cmd: commands::brief::BriefCmd,
    },
    /// 目标：创建、列表、查看、完成/暂停/恢复/放弃
    Goal {
        #[command(subcommand)]
        cmd: commands::goal::GoalCmd,
    },
    /// 持久任务：创建、查看、事件、运行（M0）
    Task {
        #[command(subcommand)]
        cmd: commands::task::TaskCmd,
    },
    /// 发布管理：版本、灰度、开关、发布前检查（任务 9）
    Release {
        #[command(subcommand)]
        cmd: commands::release::ReleaseCmd,
    },
    /// 点子库：记录、列表、忽略（已忽略永不出现）、采纳
    Ideas {
        #[command(subcommand)]
        cmd: commands::ideas::IdeasCmd,
    },
    /// 每日动态（feed）：列表、查看
    Feed {
        #[command(subcommand)]
        cmd: commands::feed::FeedCmd,
    },
    /// 常驻进程：按计划运行任务
    Daemon {
        #[command(subcommand)]
        cmd: commands::daemon::DaemonCmd,
    },
    /// 浏览器：进程状态、会话、接管与恢复
    Browser {
        #[command(subcommand)]
        cmd: commands::browser::BrowserCmd,
    },
    /// 技能：列表、查看、激活与取消
    Skills {
        #[command(subcommand)]
        cmd: commands::skills::SkillsCmd,
    },
    /// MCP 服务器：列表、测试与调用（stdio/HTTP），以及作为服务端运行（stdio）
    Mcp {
        #[command(subcommand)]
        cmd: commands::mcp::McpCmd,
    },
    /// 凭据保管（vault helper 进程 + 0600 文件）：存入、列表（只显示名字）、删除、状态、停止、OAuth
    Vault {
        #[command(subcommand)]
        cmd: commands::vault::VaultCmd,
    },
    /// 连接器：列表、状态检查与调用（清单在 $HATCH_HOME/connectors/*.toml）
    Connectors {
        #[command(subcommand)]
        cmd: commands::connectors::ConnectorsCmd,
    },
    /// 计划模式：先制定结构化计划、等批准后再执行
    Plan {
        #[command(subcommand)]
        cmd: commands::plan::PlanCmd,
    },
    /// 推理代理：运行本地代理、查看用量记账
    Inference {
        #[command(subcommand)]
        cmd: commands::inference::InferenceCmd,
    },
    /// 交付物：带版本的文档/HTML 卡片（创建、列表、查看、分享、交付）
    Artifact {
        #[command(subcommand)]
        cmd: commands::artifact::ArtifactCmd,
    },
    /// 多通道传输：pipe 参考传输、每聊天分享规则、设备能力清单
    Transport {
        #[command(subcommand)]
        cmd: commands::transport::TransportCmd,
    },
    /// 自检：配置、数据库、模型、邮箱、沙箱、浏览器与定时任务
    Doctor,
}

fn main() {
    // The same binary doubles as the sandbox helper (spawned by `shell_run`)
    // and as a sub-agent child process (spawned by `delegate`).
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(app::HELPER_SUBCOMMAND) {
        hatch_sandbox::helper_main(&args[2..]);
    }
    if args.get(1).map(String::as_str) == Some(commands::subagent_run::SUBCOMMAND) {
        std::process::exit(commands::subagent_run::main());
    }
    if args.get(1).map(String::as_str) == Some(hatch_eval::isolation::PROBE) {
        if hatch_eval::isolation::probe_files(&args[2..]).is_err() {
            std::process::exit(1);
        }
        print!("probe-ok");
        return;
    }
    let cli = Cli::parse();
    let home = cli.home.as_deref();
    let result = match cli.cmd {
        Cmd::Init { force } => commands::init::run(home, force),
        Cmd::Triage { cmd } => commands::triage::run(home, cmd),
        Cmd::Approvals { cmd } => commands::approvals::run(home, cmd),
        Cmd::Questions { cmd } => commands::questions::run(home, cmd),
        Cmd::Grants { cmd } => commands::grants::run(home, cmd),
        Cmd::Memory { cmd } => commands::memory::run(home, cmd),
        Cmd::Calendar { cmd } => commands::calendar::run(home, cmd),
        Cmd::Chat {
            session,
            workspace,
            new,
            stream,
            plan,
            plan_id,
        } => commands::chat::repl(home, session, new, stream, workspace.as_deref(), plan, plan_id),
        Cmd::Ask {
            text,
            max_calls,
            max_tokens,
            session,
            workspace,
            stream,
            plan,
            plan_id,
            images,
        } => commands::chat::ask(home, &text, session, stream, workspace.as_deref(), plan, plan_id, &images, max_calls, max_tokens),
        Cmd::Checkpoint { cmd } => commands::checkpoint::run(home, cmd),
        Cmd::Digest { all, mark_read } => commands::digest::run(home, all, mark_read),
        Cmd::Eval {
            world,
            live,
            max_calls,
            max_tokens,
            reasoning_effort,
            intent_review_model,
            intent_review_max_calls,
            c9_judge_model,
            c9_rule_only,
            verification_remediation,
            c9_judge_max_calls,
            c9_judge_max_tokens,
            out,
            repeat,
            recall,
            heldout,
            ledger,
            attempt,
        } => {
            let ledger = ledger.or_else(|| {
                if heldout || out.is_none() {
                    None
                } else {
                    std::env::var_os("HATCH_EVAL_LEDGER").map(PathBuf::from)
                }
            });
            hatch_eval::isolation::enforce();
            commands::eval::run(home, commands::eval::Options {
                world, live, max_calls, max_tokens, reasoning_effort, out, repeat, recall, heldout,
                ledger, attempt,
                intent_review: intent_review_model.map(|model| commands::eval::IntentReviewOptions {
                    model,
                    max_calls: intent_review_max_calls.unwrap_or(12),
                }),
                c9_rule_only,
                verification_remediation,
                c9_judge: c9_judge_model.map(|model| commands::eval::C9JudgeOptions {
                    model,
                    max_calls: c9_judge_max_calls.unwrap_or(4),
                    max_tokens: c9_judge_max_tokens.unwrap_or(2048),
                }),
            })
        }
        Cmd::EvalC9Judge(options) => commands::eval_c9_judge::run(home, options),
        Cmd::EvalC9Compare(options) => commands::eval_c9_compare::run(options),
        Cmd::EvalScorecard { outcomes: Some(path), out, .. } => {
            commands::eval_p1::outcomes(&path, out.as_deref())
        }
        Cmd::EvalScorecard { runs, out, by_model, .. } => {
            commands::eval_p1::scorecard(&runs, out.as_deref(), by_model)
        }
        Cmd::EvalCompare { baseline, candidate, out } => {
            commands::eval_p3::compare(&baseline, &candidate, out.as_deref())
        }
        Cmd::EvalTransfer { development, heldout, criteria, out } => {
            commands::eval_p1::transfer(&development, &heldout, &criteria, out.as_deref())
        }
        Cmd::EvalCalibrate { anchors, out } => {
            commands::eval_p3::calibrate(&anchors, out.as_deref())
        }
        Cmd::EvalGroup { cases, out } => {
            commands::eval_p3::group(&cases, out.as_deref())
        }
        Cmd::EvalVariant { template, seed, out } => commands::eval_p1::variant(&template, &out, seed),
        Cmd::EvalReplay { world, baseline, out, expect_stage } => {
            hatch_eval::isolation::enforce();
            commands::eval_p1::replay(&world, &baseline, &out, &expect_stage)
        }
        Cmd::Agents { cmd } => commands::agents::run(home, cmd),
        Cmd::Session { cmd } => commands::session::run(home, cmd),
        Cmd::Jobs { cmd } => commands::jobs::run(home, cmd),
        Cmd::Brief { cmd } => commands::brief::run(home, cmd),
        Cmd::Goal { cmd } => commands::goal::run(home, cmd),
        Cmd::Task { cmd } => commands::task::run(home, cmd),
        Cmd::Release { cmd } => commands::release::run(home, cmd),
        Cmd::Ideas { cmd } => commands::ideas::run(home, cmd),
        Cmd::Feed { cmd } => commands::feed::run(home, cmd),
        Cmd::Daemon { cmd } => commands::daemon::run(home, cmd),
        Cmd::Browser { cmd } => commands::browser::run(home, cmd),
        Cmd::Skills { cmd } => commands::skills::run(home, cmd),
        Cmd::Mcp { cmd } => commands::mcp::run(home, cmd),
        Cmd::Vault { cmd } => commands::vault::run(home, cmd),
        Cmd::Connectors { cmd } => commands::connectors::run(home, cmd),
        Cmd::Plan { cmd } => commands::plan::run(home, cmd),
        Cmd::Inference { cmd } => commands::inference::run(home, cmd),
        Cmd::Artifact { cmd } => commands::artifact::run(home, cmd),
        Cmd::Transport { cmd } => commands::transport::run(home, cmd),
        Cmd::Doctor => commands::doctor::run(home),
    };
    if let Err(e) = result {
        eprintln!("错误：{e:#}");
        std::process::exit(1);
    }
}
