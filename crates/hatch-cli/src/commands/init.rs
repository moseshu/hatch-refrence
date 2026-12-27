//! `hatch init`

use crate::app::App;
use crate::config::{home_dir, EXAMPLE};
use anyhow::{bail, Result};
use std::path::Path;

pub fn run(home: Option<&Path>, force: bool) -> Result<()> {
    let dir = home_dir(home);
    std::fs::create_dir_all(&dir)?;
    let cfg = dir.join("config.toml");
    if cfg.exists() && !force {
        bail!("{} 已存在（使用 --force 覆盖）", cfg.display());
    }
    std::fs::write(&cfg, EXAMPLE)?;
    let app = App::open(Some(&dir))?;
    app.db.audit("user", "init", &dir.display().to_string())?;
    let created = crate::sched::ensure_default_jobs(&app)?;
    println!("已创建 {}", dir.display());
    println!("  配置：{}", cfg.display());
    println!("  数据库：{}", dir.join("hatch.db").display());
    println!("\n下一步：");
    println!("  1. 编辑配置中的 [user]，并设置模型 API key 的环境变量（或 HATCH_LLM_BASE_URL / HATCH_LLM_MODEL / HATCH_LLM_API_KEY）");
    println!("  2. hatch doctor   # 自检");
    println!("  3. hatch chat     # 开始对话；外部账户通过 MCP 连接器提供，默认全部关闭");
    if !created.is_empty() {
        println!(
            "\n已创建默认定时任务（全部处于停用状态）：{}",
            created.join("、")
        );
        println!("  启用：hatch jobs enable daily-brief   # 每天 08:30 生成每日简报");
        println!("  常驻：hatch daemon run                # 任务只在 daemon 运行时触发");
        println!("  定时任务提出的任何对外动作都进入审批队列，不会自动发信。");
    }
    Ok(())
}
