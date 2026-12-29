//! Executors for approved schedule changes: the only path that
//! actually creates or deletes a job. Each verifies by reading the
//! job store back (the same independent-readback shape as the mail
//! and calendar executors).

use crate::builtin::schedule::{CreateJobPayload, DeleteJobPayload, PROMPT_KIND};
use crate::executors::{ActionExecutor, ExecContext};
use crate::verification::{EffectContract, EvidenceCheck, Layer, Verdict};
use crate::write_gate::WriteTarget;
use chrono_tz::Tz;
use hatch_core::time::to_rfc3339;
use hatch_core::{Error, Result};
use hatch_scheduler::{Delivery, JobStore, NewJob, Schedule};
use serde_json::Value;

/// The schedule after the once-rewrite: a non-recurring job fires
/// exactly once, at the next firing of the approved schedule.
fn normalized_schedule(p: &CreateJobPayload, now: &hatch_core::time::Timestamp, tz: &Tz) -> Result<String> {
    let mut schedule = p.schedule.clone();
    if !p.recurring {
        // Fire once: rewrite to the next single firing. A `once`
        // schedule is already single-shot and stays as written.
        let parsed = Schedule::parse(&schedule)?;
        if !matches!(parsed, Schedule::Once { .. }) {
            let next = parsed
                .next_after(now, now, tz)
                .ok_or_else(|| Error::Invalid(format!("schedule '{schedule}' never fires")))?;
            schedule = format!("once {}", to_rfc3339(&next));
        }
    }
    Ok(schedule)
}

/// The params as stored: for `agent_prompt` jobs the prompt is merged
/// into `params` at execution.
fn stored_params(p: &CreateJobPayload) -> Value {
    let mut params = p.params.clone();
    if p.kind == PROMPT_KIND {
        if let Value::Object(map) = &mut params {
            map.insert("prompt".into(), Value::String(p.prompt.clone()));
        }
    }
    params
}

/// The delivery as stored: empty means the engine default (`digest`).
fn stored_delivery(p: &CreateJobPayload) -> Result<Delivery> {
    if p.delivery.is_empty() {
        Ok(Delivery::Digest)
    } else {
        Delivery::parse(&p.delivery)
    }
}

/// Canonical stored shape of the approved job, for read-back
/// comparison: kind, schedule, params, scope, delivery and
/// done_condition. Shared by execute and verify so the check
/// compares exactly what execution stores. The schedule is
/// canonicalised through parse + Display: the store parses the
/// schedule, and Display normalises equivalent spellings (`every
/// 60m` is stored as `every 1h`), so comparing the approved string
/// as written would fail a legal definition for spelling alone.
/// `next_run_at` is deliberately NOT compared: it is derived state
/// that advances as the schedule fires, not part of the approved
/// definition (a `once` firing time is already pinned by the
/// schedule string itself).
/// The `now` anchor is the job's creation time, not the verify
/// time: the once-rewrite pins a one-shot firing to creation, so
/// recomputing it later would expect a later firing and fail a
/// correct creation. For recurring jobs the anchor is irrelevant
/// (the schedule string is untouched by the rewrite).
fn expected_stored(p: &CreateJobPayload, now: &hatch_core::time::Timestamp, tz: &Tz) -> Result<Value> {
    let schedule = normalized_schedule(p, now, tz)?;
    let parsed = Schedule::parse(&schedule)?;
    let schedule = parsed.to_string();
    Ok(serde_json::json!({
        "name": p.name,
        "kind": p.kind,
        "schedule": schedule,
        "params": stored_params(p),
        "scope": p.scope,
        "delivery": stored_delivery(p)?.as_str(),
        "done_condition": p.done_condition,
    }))
}

fn stored_shape(job: &hatch_scheduler::Job) -> Value {
    serde_json::json!({
        "name": job.name,
        "kind": job.kind,
        "schedule": job.schedule.to_string(),
        "params": job.params,
        "scope": job.scope,
        "delivery": job.delivery.as_str(),
        "done_condition": job.done_condition,
    })
}

fn fail_check(rule: &str, resource: &str, reason: impl Into<String>) -> EvidenceCheck {
    EvidenceCheck {
        rule: rule.into(),
        verdict: Verdict::Fail,
        effect: crate::verification::EffectState::ConfirmedNotApplied,
        source: "job_store".into(),
        resource: resource.into(),
        expected_digest: String::new(),
        observed_digest: String::new(),
        reason: reason.into(),
        layer: Layer::L1,
        enforced: true,
    }
}

/// The job id in a create receipt
/// (`定时任务已创建：<name>（<id>，<schedule>）下次运行 …`).
/// The receipt is the only channel that carries the id the executor
/// actually stored, so verification reads back through it — never
/// through the name, which a later job may reuse. The id sits after
/// the LAST full-width open paren: the name itself may contain one
/// ("周报（研发）"), so splitting on the first paren reads the name
/// instead of the id. The `job_` prefix is the anchor: a segment
/// that does not start with it is not an id.
fn created_job_id(receipt: &str) -> Option<String> {
    let after = receipt.rsplit('（').next()?;
    let id = after.split('，').next()?.trim();
    (!id.is_empty() && id.starts_with("job_")).then(|| id.to_string())
}

/// Creates jobs of the kinds the app registers with the scheduler
/// engine. Kinds outside this list are rejected, so an approved
/// payload can never create a job nothing can run.
pub struct CreateJobExecutor {
    allowed_kinds: Vec<String>,
}

impl CreateJobExecutor {
    pub fn new(allowed_kinds: Vec<String>) -> Self {
        Self { allowed_kinds }
    }
}

impl ActionExecutor for CreateJobExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["jobs"], payload.clone())
    }

    fn kind(&self) -> &'static str {
        "create_job"
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: CreateJobPayload = serde_json::from_value(payload.clone())
            .map_err(|e| Error::Invalid(format!("bad create_job payload: {e}")))?;
        if !self.allowed_kinds.iter().any(|k| k == &p.kind) {
            return Err(Error::Invalid(format!(
                "job kind '{}' is not registered (available: {})",
                p.kind,
                self.allowed_kinds.join(", ")
            )));
        }
        let tz: Tz =
            p.tz.parse()
                .map_err(|_| Error::Invalid(format!("bad timezone '{}'", p.tz)))?;
        let schedule = normalized_schedule(&p, &ctx.now, &tz)?;
        let mut job = NewJob::new(&p.name, &p.kind, &schedule);
        let params = stored_params(&p);
        if p.kind == PROMPT_KIND && p.prompt.trim().is_empty() {
            return Err(Error::Invalid("agent_prompt job without a prompt".into()));
        }
        job.params = params;
        job.scope = p.scope.clone();
        if !p.delivery.is_empty() {
            job.delivery = Delivery::parse(&p.delivery)?;
        }
        if !p.done_condition.is_empty() {
            job.done_condition = p.done_condition.clone();
        }
        // Its runs act for the conversation that asked for the job.
        let created = ctx.db.transaction(|c| {
            let created = JobStore::new(ctx.db).add(&job, &ctx.now, &tz)?;
            hatch_store::lineage::record(c, &format!("job:{}", created.id), ctx.origin, &ctx.now)?;
            Ok(created)
        })?;
        Ok(format!(
            "定时任务已创建：{}（{}，{}）下次运行 {}",
            created.name,
            created.id,
            created.schedule,
            created
                .next_run_at
                .as_ref()
                .map(to_rfc3339)
                .unwrap_or_else(|| "无".into())
        ))
    }

    fn contract(&self) -> EffectContract {
        EffectContract::LocalArtifact
    }

    fn verify(&self, payload: &Value, receipt: &str, ctx: &ExecContext) -> Result<EvidenceCheck> {
        let p: CreateJobPayload = serde_json::from_value(payload.clone())
            .map_err(|e| Error::Invalid(format!("bad create_job payload: {e}")))?;
        let tz: Tz = p
            .tz
            .parse()
            .map_err(|_| Error::Invalid(format!("bad timezone '{}'", p.tz)))?;
        // Read back through the id in the receipt, never the name:
        // a later job may reuse the name with a different schedule
        // or content, and name-only read-back would bless it.
        let Some(id) = created_job_id(receipt) else {
            return Ok(EvidenceCheck::unknown(
                "create-job-v1",
                "执行回执未包含任务 ID，无法独立回读",
            ));
        };
        let job = match JobStore::new(ctx.db).get_by_id(&id) {
            Ok(j) => j,
            // Genuinely absent: the created job is gone.
            Err(Error::NotFound(_)) => {
                return Ok(fail_check(
                    "create-job-v1",
                    &id,
                    "回执中的任务 ID 在任务库中不存在，创建未生效",
                ));
            }
            // A read fault is not an absence: Ambiguous, never Fail
            // (which would claim a confirmed non-application) and
            // never Pass.
            Err(e) => {
                return Ok(EvidenceCheck::unknown(
                    "create-job-v1",
                    format!("回读任务失败：{e}"),
                ));
            }
        };
        // The expected shape is anchored on the job's creation
        // time: execute computed the once-rewrite from that same
        // instant (the store records it as created_at), so the
        // expected firing reproduces exactly. Anchoring on the
        // verify time instead would expect a later firing for any
        // one-shot job verified after creation.
        let expected = expected_stored(&p, &job.created_at, &tz)?;
        let observed = stored_shape(&job);
        if expected == observed {
            return Ok(EvidenceCheck::compare(
                "create-job-v1",
                "job_store",
                &id,
                expected.to_string().as_bytes(),
                observed.to_string().as_bytes(),
            )
            .with_layer(Layer::L1, true));
        }
        // Name the first differing field so the gate report says what
        // changed instead of only "不符".
        let reason = ["name", "kind", "schedule", "params", "scope", "delivery", "done_condition"]
            .iter()
            .find(|k| expected.get(*k) != observed.get(*k))
            .map(|k| {
                format!(
                    "独立回读的任务与批准内容不符：{k} 批准为 {}，实际为 {}",
                    expected.get(*k).unwrap_or(&Value::Null),
                    observed.get(*k).unwrap_or(&Value::Null)
                )
            })
            .unwrap_or_else(|| "独立回读的任务与批准内容不符".into());
        Ok(fail_check("create-job-v1", &id, reason))
    }
}

/// Deletes a job by id or name. Run history is kept (the store only
/// removes the definition).
pub struct DeleteJobExecutor;

impl ActionExecutor for DeleteJobExecutor {
    fn write_target(&self, payload: &Value) -> WriteTarget {
        WriteTarget::at(&["jobs"], serde_json::json!({"delete": payload["job_id"]}))
    }

    fn kind(&self) -> &'static str {
        "delete_job"
    }

    fn execute(&self, payload: &Value, ctx: &ExecContext) -> Result<String> {
        let p: DeleteJobPayload = serde_json::from_value(payload.clone())
            .map_err(|e| Error::Invalid(format!("bad delete_job payload: {e}")))?;
        // Delete by the id bound at approval time, never by name: a
        // replacement reusing the name must never be deleted in the
        // approved job's place. An unbound payload (the job did not
        // exist when the approval was proposed) fails here, exactly
        // as its preview said it would.
        if p.job_id.trim().is_empty() {
            return Err(Error::NotFound(format!(
                "删除审批未绑定任务 ID（任务 {} 在审批时不存在），拒绝按名称删除",
                p.job
            )));
        }
        let store = JobStore::new(ctx.db);
        let job = store.get_by_id(&p.job_id)?;
        store.remove(&job.id)?;
        Ok(format!("定时任务已删除：{}（{}）", job.name, job.id))
    }

    fn contract(&self) -> EffectContract {
        EffectContract::LocalArtifact
    }

    fn verify(&self, payload: &Value, _receipt: &str, ctx: &ExecContext) -> Result<EvidenceCheck> {
        let p: DeleteJobPayload = serde_json::from_value(payload.clone())
            .map_err(|e| Error::Invalid(format!("bad delete_job payload: {e}")))?;
        if p.job_id.trim().is_empty() {
            return Ok(fail_check(
                "delete-job-v1",
                &p.job,
                "删除审批未绑定任务 ID，无法确认删除对象",
            ));
        }
        // Deleted = the bound id no longer resolves. A same-name
        // replacement does not count as the job still being there —
        // and a read fault is Ambiguous, not a confirmed absence.
        match JobStore::new(ctx.db).find_by_id(&p.job_id) {
            Ok(None) => Ok(EvidenceCheck::compare(
                "delete-job-v1",
                "job_store",
                &p.job_id,
                b"absent",
                b"absent",
            )
            .with_layer(Layer::L1, true)),
            Ok(Some(_)) => Ok(fail_check(
                "delete-job-v1",
                &p.job_id,
                "批准删除的任务仍在任务库中",
            )),
            Err(e) => Ok(EvidenceCheck::unknown(
                "delete-job-v1",
                format!("回读任务失败：{e}"),
            )),
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/schedule_exec.rs"]
mod tests;
