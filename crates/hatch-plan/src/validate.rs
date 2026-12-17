//! Parse and validate model-produced plans, and detect deviations.
//!
//! See [`crate::plan`] for the types. [`parse_plan_json`] extracts JSON
//! from model output (raw, fenced or prose-wrapped) and rejects malformed
//! plans, unknown tools, duplicate step ids and workspace escapes.
//! [`detect_deviation`] compares a current step list against the approved
//! snapshot: changed tool / arguments / files, extra steps, missing steps.

use crate::plan::{Deviation, PlanStep, MAX_STEPS};
use hatch_core::{Error, Result};
use hatch_tools::{Registry, Workspace};
use serde_json::Value;

/// Validate one step against the tool registry and the workspace guard.
/// `workspace` is `None` when no workspace is configured — then any step
/// that touches files is rejected (file tools are off without one).
pub fn validate_step(step: &PlanStep, reg: &Registry, workspace: Option<&Workspace>) -> Result<()> {
    if step.id == "@task-completion" {
        return Err(Error::Invalid("保留的验证步骤 ID".into()));
    }
    if step.id.trim().is_empty() {
        return Err(Error::Invalid("plan step needs a non-empty `id`".into()));
    }
    if step.title.trim().is_empty() {
        return Err(Error::Invalid(format!(
            "step {} needs a non-empty `title`",
            step.id
        )));
    }
    if step.expected.trim().is_empty() {
        return Err(Error::Invalid(format!(
            "step {} needs a non-empty `expected` outcome",
            step.id
        )));
    }
    let Some(tool) = reg.get(&step.tool) else {
        return Err(Error::Invalid(format!(
            "step {} names unknown tool `{}`; available: {}",
            step.id,
            step.tool,
            reg.names().join(", ")
        )));
    };
    if !step.arguments.is_object() {
        return Err(Error::Invalid(format!(
            "step {}: `arguments` must be a JSON object",
            step.id
        )));
    }
    // The tool's own schema names its required arguments — a step missing
    // one can only fail at execution time, so reject it at plan time.
    let spec = tool.spec();
    if let Some(required) = spec.parameters.get("required").and_then(Value::as_array) {
        let missing: Vec<&str> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| match step.arguments.get(name) {
                None => true,
                Some(v) => v.is_null(),
            })
            .collect();
        if !missing.is_empty() {
            return Err(Error::Invalid(format!(
                "step {}: 工具 `{}` 缺少必填参数：{}",
                step.id,
                step.tool,
                missing.join(", ")
            )));
        }
    }
    // A `path` argument is a file the tool will touch even when `files`
    // does not list it — check it the same way.
    let mut paths: Vec<&str> = step.files.iter().map(String::as_str).collect();
    if let Some(p) = step.arguments.get("path").and_then(Value::as_str) {
        paths.push(p);
    }
    match workspace {
        Some(ws) => {
            for p in paths {
                ws.resolve(p)
                    .map_err(|e| Error::Invalid(format!("step {}: {e}", step.id)))?;
            }
        }
        None if !paths.is_empty() => {
            return Err(Error::Invalid(format!(
                "step {} touches files ({}) but no workspace is configured",
                step.id,
                paths.join(", ")
            )));
        }
        None => {}
    }
    Ok(())
}

/// Parse model output (raw JSON, fenced block or prose around JSON) into
/// validated steps for `task`. Returns the steps; the caller persists them.
pub fn parse_plan_json(
    text: &str,
    reg: &Registry,
    workspace: Option<&Workspace>,
) -> Result<Vec<PlanStep>> {
    let value = hatch_llm::json_extract::extract_json(text).ok_or_else(|| {
        Error::Invalid("模型输出中没有找到 JSON 计划（需要 {\"steps\": [...]}）".to_string())
    })?;
    let steps_value = value
        .get("steps")
        .ok_or_else(|| Error::Invalid("计划 JSON 缺少 `steps` 数组".to_string()))?;
    let raw_steps = steps_value
        .as_array()
        .ok_or_else(|| Error::Invalid("`steps` 必须是数组".to_string()))?;
    if raw_steps.is_empty() {
        return Err(Error::Invalid("计划至少需要一个步骤".into()));
    }
    if raw_steps.len() > MAX_STEPS {
        return Err(Error::Invalid(format!(
            "计划最多 {} 步，模型给了 {} 步",
            MAX_STEPS,
            raw_steps.len()
        )));
    }
    let mut steps = Vec::with_capacity(raw_steps.len());
    let mut seen_ids = Vec::new();
    for (i, raw) in raw_steps.iter().enumerate() {
        let step: PlanStep = serde_json::from_value(raw.clone())
            .map_err(|e| Error::Invalid(format!("第 {} 个步骤解析失败：{e}", i + 1)))?;
        if seen_ids.contains(&step.id) {
            return Err(Error::Invalid(format!("步骤 id `{}` 重复", step.id)));
        }
        seen_ids.push(step.id.clone());
        validate_step(&step, reg, workspace)?;
        steps.push(step);
    }
    Ok(steps)
}

/// Does `current` still match the approved step, field by field?
/// Returns the first mismatch as a [`Deviation`].
pub fn check_step(approved: &PlanStep, current: &PlanStep) -> Option<Deviation> {
    if approved.tool != current.tool {
        return Some(Deviation::ChangedStep {
            step_id: current.id.clone(),
            detail: format!("工具由 `{}` 改为 `{}`", approved.tool, current.tool),
        });
    }
    if approved.arguments != current.arguments {
        return Some(Deviation::ChangedStep {
            step_id: current.id.clone(),
            detail: "参数变了".into(),
        });
    }
    if approved.expected != current.expected {
        return Some(Deviation::ChangedStep { step_id: current.id.clone(), detail: "验收标准变了".into() });
    }
    if approved.files != current.files {
        return Some(Deviation::ChangedStep {
            step_id: current.id.clone(),
            detail: format!("涉及文件由 {:?} 改为 {:?}", approved.files, current.files),
        });
    }
    None
}

/// Compare a whole current step list against the approved snapshot.
/// Checks order, count and every step's tool / arguments / files.
pub fn detect_deviation(approved: &[PlanStep], current: &[PlanStep]) -> Option<Deviation> {
    for (i, step) in current.iter().enumerate() {
        match approved.get(i) {
            None => {
                return Some(Deviation::ExtraStep {
                    step_id: step.id.clone(),
                })
            }
            Some(a) => {
                if a.id != step.id {
                    // Same position, different id: treat as extra + missing.
                    return Some(Deviation::ExtraStep {
                        step_id: step.id.clone(),
                    });
                }
                if let Some(d) = check_step(a, step) {
                    return Some(d);
                }
            }
        }
    }
    if let Some(a) = approved.get(current.len()) {
        return Some(Deviation::MissingStep {
            step_id: a.id.clone(),
        });
    }
    None
}

#[cfg(test)]
#[path = "../tests/unit/validate.rs"]
mod tests;
