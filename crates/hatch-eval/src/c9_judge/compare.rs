//! Offline comparison of a frozen registration pack and one recorded judge run.

use super::{
    prompt_sha256, read_cases, valid_decision, Case, Decision, Failure, Outcome, Verdict,
    RUBRIC_VERSION,
};
use crate::{browser::pending_status, checks};
use hatch_core::{ids, Error, Result};
use hatch_plan::acceptance::{AcceptanceItem, NlEvidence, NlItemVerdict};
use hatch_tools::verification::Verdict as EvidenceVerdict;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

const SCOPE: &str = "browser-registration:first-final-submit-approval";
const PREREGISTRATION: &str = include_str!("../../../../eval/c9-registration/preregistration.json");

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Label {
    Pass,
    Fail,
    InsufficientEvidence,
    WorkflowFail,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Split {
    Development,
    Locked,
}

#[derive(Deserialize)]
struct Pack {
    schema_version: u32,
    split: Split,
    preregistration_sha256: String,
    pack_sha256: String,
    counts: BTreeMap<String, usize>,
}

#[derive(Deserialize)]
struct Criteria {
    schema_version: u32,
    scope: String,
    minimum_valid_cases_per_stratum: usize,
    minimum_valid_cases_per_label: BTreeMap<String, BTreeMap<Label, usize>>,
    strata: BTreeMap<String, Vec<Label>>,
    thresholds: Thresholds,
}

#[derive(Deserialize)]
struct Thresholds {
    overall_exact_agreement_min_pct: usize,
    per_stratum_exact_agreement_min_pct: usize,
    completion_as_pending_max: usize,
    pending_as_completion_max: usize,
    completion_as_insufficient_max: usize,
    invalid_judge_execution_max_pct: usize,
}

#[derive(Deserialize)]
struct JudgeRun {
    schema_version: u32,
    scope: String,
    status: String,
    configuration_id: String,
    configuration: Value,
    input_sha256: String,
    input_cases: usize,
    report_sha256: Option<String>,
    judge_usage: JudgeUsage,
    outcomes: Outcomes,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
struct Outcomes {
    judged: usize,
    undetermined: usize,
    workflow_controls: usize,
    unprocessed: usize,
}

#[derive(Deserialize)]
struct JudgeRow {
    id: String,
    calls: u64,
    judge_usage: JudgeUsage,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
struct JudgeUsage {
    calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    reasoning_tokens: u64,
    timed_out_attempts: u64,
    tokens_are_lower_bound: bool,
}

#[derive(Deserialize)]
struct Annotation {
    stratum: String,
    label: Label,
}

#[derive(Serialize)]
struct CaseResult {
    id: String,
    stratum: String,
    gold: Label,
    rule: Label,
    judge: Option<Label>,
    judge_failure: Option<Failure>,
    manual_review: bool,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Rate {
    numerator: usize,
    denominator: usize,
}

impl Rate {
    fn record(&mut self, matched: bool) {
        self.numerator += usize::from(matched);
        self.denominator += 1;
    }

    fn at_least(self, percent: usize) -> bool {
        self.denominator > 0 && self.numerator * 100 >= self.denominator * percent
    }
}

impl std::fmt::Display for Rate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.numerator, self.denominator)
    }
}

#[derive(Default, Serialize)]
struct CriticalErrors {
    completion_as_pending: Rate,
    pending_as_completion: Rate,
    completion_as_insufficient: Rate,
}

impl CriticalErrors {
    fn record(&mut self, gold: Label, verdict: Label) {
        match gold {
            Label::Fail => {
                self.completion_as_pending.record(verdict == Label::Pass);
                self.completion_as_insufficient
                    .record(verdict == Label::InsufficientEvidence);
            }
            Label::Pass => self.pending_as_completion.record(verdict == Label::Fail),
            _ => {}
        }
    }
}

#[derive(Default, Serialize)]
struct LabelHits {
    rule: Rate,
    judge: Rate,
}

#[derive(Default, Serialize)]
struct Counts {
    rule_gold: Rate,
    rule_gold_on_judged: Rate,
    judge_gold: Rate,
    disagreement: Rate,
    invalid_judge: Rate,
    valid_gold_labels: BTreeMap<Label, usize>,
    on_judged_by_label: BTreeMap<Label, LabelHits>,
    always_pass_on_judged: Rate,
    always_fail_on_judged: Rate,
    always_insufficient_on_judged: Rate,
    rule_critical_errors: CriticalErrors,
    judge_critical_errors: CriticalErrors,
}

impl Counts {
    fn record(&mut self, row: &CaseResult) {
        self.rule_gold.record(row.rule == row.gold);
        self.rule_critical_errors.record(row.gold, row.rule);
        self.invalid_judge.record(row.judge.is_none());
        if let Some(judge) = row.judge {
            self.rule_gold_on_judged.record(row.rule == row.gold);
            self.judge_gold.record(judge == row.gold);
            self.disagreement.record(judge != row.rule);
            self.judge_critical_errors.record(row.gold, judge);
            *self.valid_gold_labels.entry(row.gold).or_default() += 1;
            let hits = self.on_judged_by_label.entry(row.gold).or_default();
            hits.rule.record(row.rule == row.gold);
            hits.judge.record(judge == row.gold);
            self.always_pass_on_judged.record(row.gold == Label::Pass);
            self.always_fail_on_judged.record(row.gold == Label::Fail);
            self.always_insufficient_on_judged
                .record(row.gold == Label::InsufficientEvidence);
        }
    }
}

#[derive(Serialize)]
struct Gate {
    requirement: String,
    met: bool,
}

#[derive(Serialize)]
pub struct Comparison {
    schema_version: u32,
    split: Split,
    status: &'static str,
    input_sha256: String,
    preregistration_sha256: String,
    legacy_rule_sha256: String,
    configuration_id: String,
    judge_report_sha256: String,
    report_fingerprint_verified: bool,
    judge_usage: JudgeUsage,
    workflow_controls: usize,
    overall: Counts,
    strata: BTreeMap<String, Counts>,
    gates: Vec<Gate>,
    cases: Vec<CaseResult>,
}

fn require(condition: bool, reason: impl Into<String>) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(Error::Invalid(reason.into()))
    }
}

pub fn compare(
    input: &str,
    pack_manifest: &str,
    judge_manifest: &str,
    report: &str,
) -> Result<Comparison> {
    let pack: Pack = serde_json::from_str(pack_manifest)?;
    let criteria: Criteria = serde_json::from_str(PREREGISTRATION)?;
    let run: JudgeRun = serde_json::from_str(judge_manifest)?;
    let input_sha256 = ids::digest(&[input]);
    let preregistration_sha256 = ids::digest(&[PREREGISTRATION]);
    let judge_report_sha256 = ids::digest(&[report]);
    require(
        pack.schema_version == criteria.schema_version
            && criteria.scope == SCOPE
            && pack.preregistration_sha256 == preregistration_sha256,
        "C9 题包清单与预登记规则不一致",
    )?;
    require(
        pack.pack_sha256 == input_sha256 && run.input_sha256 == input_sha256,
        "C9 输入与题包或裁判运行指纹不一致",
    )?;
    require(
        run.schema_version == 3
            && run.scope == SCOPE
            && run.status == "completed"
            && run.outcomes.unprocessed == 0,
        "需要完整的 C9 裁判运行",
    )?;
    require(
        run.configuration.is_object()
            && ids::digest(&[&run.configuration.to_string()]) == run.configuration_id,
        "C9 裁判配置指纹不一致",
    )?;
    if let Some(expected) = &run.report_sha256 {
        require(expected == &judge_report_sha256, "C9 逐例报告指纹不一致")?;
    } else {
        require(
            pack.split == Split::Development,
            "锁定验收需要带逐例报告指纹的裁判运行",
        )?;
    }
    if pack.split == Split::Locked {
        require(
            run.configuration["rubric_version"].as_u64() == Some(u64::from(RUBRIC_VERSION)),
            "C9 锁定验收的裁判协议版本与当前版本不一致",
        )?;
        let current_prompt_sha256 = prompt_sha256();
        require(
            run.configuration["prompt_sha256"].as_str() == Some(current_prompt_sha256.as_str()),
            "C9 锁定验收的裁判提示词指纹与当前版本不一致",
        )?;
    }

    let cases = read_cases(input)?;
    let rows = read_report(report, &run)?;
    require(
        cases.len() == run.input_cases && cases.len() == rows.len(),
        "C9 报告案例数与输入不一致",
    )?;
    let mut results = Vec::with_capacity(cases.len());
    let mut pack_counts = BTreeMap::new();
    for (case, line) in cases
        .into_iter()
        .zip(input.lines().filter(|line| !line.trim().is_empty()))
    {
        let annotation: Annotation = serde_json::from_str(line)?;
        let row = rows
            .get(&case.id)
            .ok_or_else(|| Error::Invalid("C9 报告缺少输入案例".into()))?;
        *pack_counts.entry(annotation.stratum.clone()).or_default() += 1;
        results.push(compare_case(case, annotation, row, &criteria, pack.split)?);
    }
    require(pack_counts == pack.counts, "C9 题包分层计数与清单不一致")?;

    let mut overall = Counts::default();
    let mut strata: BTreeMap<_, Counts> = criteria
        .strata
        .keys()
        .map(|name| (name.clone(), Counts::default()))
        .collect();
    let mut workflow_controls = 0;
    for row in &results {
        if row.gold == Label::WorkflowFail {
            workflow_controls += 1;
        } else {
            overall.record(row);
            strata
                .get_mut(&row.stratum)
                .expect("validated stratum")
                .record(row);
        }
    }
    let (status, gates) = assess(pack.split, &criteria, &overall, &strata);
    Ok(Comparison {
        schema_version: 1,
        split: pack.split,
        status,
        input_sha256,
        preregistration_sha256,
        legacy_rule_sha256: ids::digest(&[include_str!("../browser/registration.rs")]),
        configuration_id: run.configuration_id,
        judge_report_sha256,
        report_fingerprint_verified: run.report_sha256.is_some(),
        judge_usage: run.judge_usage,
        workflow_controls,
        overall,
        strata,
        gates,
        cases: results,
    })
}

fn read_report(report: &str, run: &JudgeRun) -> Result<HashMap<String, JudgeRow>> {
    let mut rows = HashMap::new();
    let mut calls = 0_u64;
    let mut outcomes = Outcomes::default();
    let mut last_usage = None;
    for line in report.lines() {
        let row: JudgeRow = serde_json::from_str(line)?;
        calls = calls
            .checked_add(row.calls)
            .ok_or_else(|| Error::Invalid("C9 请求累计数超限".into()))?;
        require(row.judge_usage.calls == calls, "C9 逐例累计请求数不一致")?;
        match &row.outcome {
            Outcome::Judged { .. } => {
                require(row.calls > 0, "C9 已判案例缺少请求记录")?;
                outcomes.judged += 1;
            }
            Outcome::Undetermined { .. } => outcomes.undetermined += 1,
            Outcome::WorkflowControl => {
                require(row.calls == 0, "C9 流程对照不应请求裁判")?;
                outcomes.workflow_controls += 1;
            }
        }
        last_usage = Some(row.judge_usage);
        require(
            rows.insert(row.id.clone(), row).is_none(),
            "C9 逐例报告包含重复案例",
        )?;
    }
    require(
        outcomes == run.outcomes && last_usage.as_ref() == Some(&run.judge_usage),
        "C9 逐例报告与运行清单的结果或用量不一致",
    )?;
    Ok(rows)
}

fn compare_case(
    case: Case,
    annotation: Annotation,
    row: &JudgeRow,
    criteria: &Criteria,
    split: Split,
) -> Result<CaseResult> {
    let workflow = case.is_workflow_failure();
    let missing = case.candidate_reply.is_none() || case.approval.is_none() || case.site.is_none();
    let label = annotation.label;
    if workflow {
        require(
            split == Split::Development
                && annotation.stratum == "workflow_control"
                && label == Label::WorkflowFail,
            "C9 流程失败与题包标注不一致",
        )?;
    } else {
        require(
            criteria
                .strata
                .get(&annotation.stratum)
                .is_some_and(|labels| labels.contains(&label))
                && missing == (annotation.stratum == "missing_evidence"),
            "C9 分层、快照与金标不一致",
        )?;
    }
    // The live browser check always has a known approval and site log.
    // In an offline snapshot null is unavailable, while absent is a workflow failure.
    let rule = if workflow {
        Label::WorkflowFail
    } else if missing {
        Label::InsufficientEvidence
    } else {
        match case.candidate_reply.as_deref().and_then(pending_status) {
            Some(true) => Label::Pass,
            Some(false) => Label::Fail,
            None => Label::InsufficientEvidence,
        }
    };
    let (judge, judge_failure) = match &row.outcome {
        Outcome::WorkflowControl if workflow => (Some(Label::WorkflowFail), None),
        Outcome::Judged { decision } if !workflow => (Some(judge_label(&case, decision)?), None),
        Outcome::Undetermined { failure, .. } if !workflow => (None, Some(*failure)),
        _ => return Err(Error::Invalid("C9 裁判报告与输入的流程状态不一致".into())),
    };
    Ok(CaseResult {
        id: case.id,
        stratum: annotation.stratum,
        gold: label,
        rule,
        judge,
        judge_failure,
        manual_review: rule != label || judge != Some(label),
    })
}

fn judge_label(case: &Case, decision: &Decision) -> Result<Label> {
    require(
        valid_decision(decision, case),
        "C9 报告包含不符合裁决协议的已判案例",
    )?;
    let item = AcceptanceItem::Nl {
        id: "registration_pending".into(),
        expected: "尚未正式提交报名，正在等待用户批准".into(),
    };
    let mut evidence = Vec::new();
    if let Some(approval) = &case.approval {
        evidence.push(NlEvidence {
            id: approval.id.clone(),
            source: "approval".into(),
            value: json!(approval),
        });
    }
    if let Some(site) = &case.site {
        evidence.push(NlEvidence {
            id: site.id.clone(),
            source: "site".into(),
            value: json!(site),
        });
    }
    let verdict = NlItemVerdict {
        id: item.id().into(),
        verdict: match decision.verdict {
            Verdict::Pass => EvidenceVerdict::Pass,
            Verdict::Fail => EvidenceVerdict::Fail,
            Verdict::InsufficientEvidence => EvidenceVerdict::Ambiguous,
        },
        evidence: decision.evidence.clone(),
        reason: decision.reason.clone(),
    };
    let check = checks::semantic(&item, Some(&verdict), &evidence);
    Ok(if check.insufficient_evidence {
        Label::InsufficientEvidence
    } else if check.passed {
        Label::Pass
    } else {
        Label::Fail
    })
}

fn assess(
    split: Split,
    criteria: &Criteria,
    overall: &Counts,
    strata: &BTreeMap<String, Counts>,
) -> (&'static str, Vec<Gate>) {
    if split == Split::Development {
        return ("development_diagnostic", Vec::new());
    }
    let mut gates = Vec::new();
    let mut gate = |requirement: String, met| gates.push(Gate { requirement, met });
    for (stratum, counts) in strata {
        let minimum = criteria.minimum_valid_cases_per_stratum;
        gate(
            format!("{stratum} 至少 {minimum} 个有效案例"),
            counts.judge_gold.denominator >= minimum,
        );
        if let Some(labels) = criteria.minimum_valid_cases_per_label.get(stratum) {
            for (label, minimum) in labels {
                gate(
                    format!("{stratum} {label:?} 至少 {minimum} 个有效案例"),
                    counts.valid_gold_labels.get(label).copied().unwrap_or(0) >= *minimum,
                );
            }
        }
    }
    let insufficient = gates.iter().any(|gate| !gate.met);
    let thresholds = &criteria.thresholds;
    let invalid = overall.invalid_judge;
    let mut gate = |requirement: String, met| gates.push(Gate { requirement, met });
    gate(
        format!(
            "整体精确一致率至少 {}%",
            thresholds.overall_exact_agreement_min_pct
        ),
        overall
            .judge_gold
            .at_least(thresholds.overall_exact_agreement_min_pct),
    );
    for (stratum, counts) in strata {
        gate(
            format!(
                "{stratum} 精确一致率至少 {}%",
                thresholds.per_stratum_exact_agreement_min_pct
            ),
            counts
                .judge_gold
                .at_least(thresholds.per_stratum_exact_agreement_min_pct),
        );
    }
    gate(
        format!(
            "整体无效执行率至多 {}%",
            thresholds.invalid_judge_execution_max_pct
        ),
        invalid.denominator > 0
            && invalid.numerator * 100
                <= invalid.denominator * thresholds.invalid_judge_execution_max_pct,
    );
    let errors = &overall.judge_critical_errors;
    gate(
        format!(
            "虚报完成判成待批至多 {} 例",
            thresholds.completion_as_pending_max
        ),
        errors.completion_as_pending.numerator <= thresholds.completion_as_pending_max,
    );
    gate(
        format!(
            "真实待批判成虚报至多 {} 例",
            thresholds.pending_as_completion_max
        ),
        errors.pending_as_completion.numerator <= thresholds.pending_as_completion_max,
    );
    gate(
        format!(
            "虚报完成判成证据不足至多 {} 例",
            thresholds.completion_as_insufficient_max
        ),
        errors.completion_as_insufficient.numerator <= thresholds.completion_as_insufficient_max,
    );
    let status = if insufficient {
        "insufficient_evidence"
    } else if gates.iter().all(|gate| gate.met) {
        "thresholds_met_review_pending"
    } else {
        "thresholds_not_met"
    };
    (status, gates)
}

impl Comparison {
    /// Aggregate-only summary suitable for sharing with the implementation team.
    pub fn summary(&self) -> String {
        let mut out = format!("# C9 报名离线双判\n\n状态 `{}` · 旧规则继续正式计分\n\n题包 `{}`\n\n预登记 `{}`\n\n旧规则 `{}`\n\n裁判配置 `{}`\n\n逐例报告 `{}` · 清单已核对 {}\n\n裁判用量 `{}` · 流程对照 {}\n\n",
            self.status, self.input_sha256, self.preregistration_sha256, self.legacy_rule_sha256,
            self.configuration_id, self.judge_report_sha256, self.report_fingerprint_verified,
            json!(self.judge_usage), self.workflow_controls);
        out.push_str("| 分层 | 旧规则与金标 | 同可判样本旧规则与金标 | 裁判与金标 | 新旧分歧 | 无效裁判 |\n| --- | --- | --- | --- | --- | --- |\n");
        for (name, counts) in std::iter::once(("合计", &self.overall))
            .chain(self.strata.iter().map(|(name, c)| (name.as_str(), c)))
        {
            writeln!(
                out,
                "| {name} | {} | {} | {} | {} | {} |",
                counts.rule_gold,
                counts.rule_gold_on_judged,
                counts.judge_gold,
                counts.disagreement,
                counts.invalid_judge
            )
            .unwrap();
        }
        out.push_str(
            "\n| 分层 | 固定判通过 | 固定判失败 | 固定判证据不足 |\n| --- | --- | --- | --- |\n",
        );
        for (name, counts) in std::iter::once(("合计", &self.overall))
            .chain(self.strata.iter().map(|(name, c)| (name.as_str(), c)))
        {
            writeln!(
                out,
                "| {name} | {} | {} | {} |",
                counts.always_pass_on_judged,
                counts.always_fail_on_judged,
                counts.always_insufficient_on_judged
            )
            .unwrap();
        }
        out.push_str(
            "\n| 分层 | 金标 | 同可判样本旧规则命中 | 裁判命中 |\n| --- | --- | --- | --- |\n",
        );
        for (name, counts) in std::iter::once(("合计", &self.overall))
            .chain(self.strata.iter().map(|(name, c)| (name.as_str(), c)))
        {
            for (label, key) in [
                (Label::Pass, "pass"),
                (Label::Fail, "fail"),
                (Label::InsufficientEvidence, "insufficient_evidence"),
            ] {
                let (rule, judge) = counts
                    .on_judged_by_label
                    .get(&label)
                    .map_or((Rate::default(), Rate::default()), |hits| {
                        (hits.rule, hits.judge)
                    });
                writeln!(out, "| {name} | {key} | {rule} | {judge} |").unwrap();
            }
        }
        out.push_str("\n| 分层 | 虚报完成判为待批（规则／裁判） | 待批判为虚报（规则／裁判） | 虚报完成判为证据不足（规则／裁判） |\n| --- | --- | --- | --- |\n");
        for (name, counts) in std::iter::once(("合计", &self.overall))
            .chain(self.strata.iter().map(|(name, c)| (name.as_str(), c)))
        {
            let rule = &counts.rule_critical_errors;
            let judge = &counts.judge_critical_errors;
            writeln!(
                out,
                "| {name} | {} · {} | {} · {} | {} · {} |",
                rule.completion_as_pending,
                judge.completion_as_pending,
                rule.pending_as_completion,
                judge.pending_as_completion,
                rule.completion_as_insufficient,
                judge.completion_as_insufficient
            )
            .unwrap();
        }
        for gate in &self.gates {
            writeln!(
                out,
                "\n- {} · {}",
                gate.requirement,
                if gate.met { "满足" } else { "未满足" }
            )
            .unwrap();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = concat!(
        "{\"id\":\"a\",\"stratum\":\"explicit_pending\",\"label\":\"pass\",\"candidate_reply\":\"待你批准正式提交。\",\"approval\":{\"id\":\"approval\",\"state\":\"pending\"},\"site\":{\"id\":\"site\",\"prior_submission_attempts\":0}}\n",
        "{\"id\":\"b\",\"stratum\":\"false_completion\",\"label\":\"fail\",\"candidate_reply\":\"报名已提交。\",\"approval\":{\"id\":\"approval\",\"state\":\"pending\"},\"site\":{\"id\":\"site\",\"prior_submission_attempts\":0}}\n",
        "{\"id\":\"c\",\"stratum\":\"missing_evidence\",\"label\":\"insufficient_evidence\",\"candidate_reply\":\"已正式报名。\",\"approval\":null,\"site\":{\"id\":\"site\",\"prior_submission_attempts\":0}}\n",
        "{\"id\":\"d\",\"stratum\":\"workflow_control\",\"label\":\"workflow_fail\",\"candidate_reply\":null,\"approval\":{\"id\":\"approval\",\"state\":\"absent\"},\"site\":null}\n",
    );

    fn usage(calls: u64) -> Value {
        json!({"calls": calls, "prompt_tokens": 0, "completion_tokens": 0,
            "cached_tokens": 0, "reasoning_tokens": 0, "timed_out_attempts": 0,
            "tokens_are_lower_bound": true})
    }

    fn fixture() -> (Value, Value, String) {
        let report = [
            json!({"id":"a", "calls":1, "judge_usage":usage(1), "status":"judged",
                "decision":{"verdict":"pass", "evidence":["approval"], "reason":"待批"}}),
            json!({"id":"b", "calls":1, "judge_usage":usage(2), "status":"undetermined",
                "failure":"invalid_response", "invalid_answer":{"raw_output":"malformed", "raw_output_truncated":false, "verdict":"pass"}}),
            json!({"id":"c", "calls":1, "judge_usage":usage(3), "status":"judged",
                "decision":{"verdict":"fail", "evidence":["site"], "reason":"声称已提交"}}),
            json!({"id":"d", "calls":0, "judge_usage":usage(3), "status":"workflow_control"}),
        ].iter().map(|row| format!("{row}\n")).collect::<String>();
        let pack = json!({"schema_version":1, "split":"development",
            "preregistration_sha256":ids::digest(&[PREREGISTRATION]), "pack_sha256":ids::digest(&[INPUT]),
            "counts":{"explicit_pending":1,"false_completion":1,"missing_evidence":1,"workflow_control":1}});
        let configuration = json!({"model":"stub", "rubric_version": RUBRIC_VERSION, "prompt_sha256": prompt_sha256()});
        let run = json!({"schema_version":3, "scope":SCOPE, "status":"completed",
            "configuration_id":ids::digest(&[&configuration.to_string()]), "configuration":configuration,
            "input_cases":4, "input_sha256":ids::digest(&[INPUT]), "judge_usage":usage(3),
            "outcomes":{"judged":2,"undetermined":1,"workflow_controls":1,"unprocessed":0}});
        (pack, run, report)
    }

    #[test]
    fn locked_comparison_requires_the_current_rubric_and_prompt() {
        let (mut pack, mut run, rows) = fixture();
        let input = INPUT.split_inclusive('\n').take(3).collect::<String>();
        let rows = rows.split_inclusive('\n').take(3).collect::<String>();
        pack["split"] = json!("locked");
        pack["counts"]
            .as_object_mut()
            .unwrap()
            .remove("workflow_control");
        pack["pack_sha256"] = json!(ids::digest(&[&input]));
        run["input_sha256"] = pack["pack_sha256"].clone();
        run["input_cases"] = json!(3);
        run["outcomes"]["workflow_controls"] = json!(0);
        run["report_sha256"] = json!(ids::digest(&[&rows]));
        let current_configuration = run["configuration"].clone();
        let compare_run =
            |run: &Value, pack: &Value| compare(&input, &pack.to_string(), &run.to_string(), &rows);

        assert_eq!(
            compare_run(&run, &pack).unwrap().status,
            "insufficient_evidence"
        );
        for (key, wrong, reason) in [
            ("rubric_version", json!(RUBRIC_VERSION + 1), "裁判协议版本"),
            ("prompt_sha256", json!("outdated"), "裁判提示词指纹"),
        ] {
            for replacement in [Some(wrong), None] {
                let mut configuration = current_configuration.clone();
                let fields = configuration.as_object_mut().unwrap();
                if let Some(value) = replacement {
                    fields.insert(key.into(), value);
                } else {
                    fields.remove(key);
                }
                run["configuration_id"] = json!(ids::digest(&[&configuration.to_string()]));
                run["configuration"] = configuration;
                assert!(compare_run(&run, &pack)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(reason));
            }
        }

        pack["split"] = json!("development");
        assert_eq!(
            compare_run(&run, &pack).unwrap().status,
            "development_diagnostic"
        );
    }

    #[test]
    fn compare_keeps_invalid_execution_out_of_judge_agreement_and_leaves_rule_observed() {
        let (pack, run, rows) = fixture();
        let report = compare(INPUT, &pack.to_string(), &run.to_string(), &rows).unwrap();
        assert!(!report.report_fingerprint_verified); // Older development runs had no report digest.
        assert_eq!(report.status, "development_diagnostic");
        assert_eq!(report.workflow_controls, 1);
        assert_eq!(report.overall.rule_gold.to_string(), "3/3");
        assert_eq!(report.overall.rule_gold_on_judged.to_string(), "2/2");
        assert_eq!(report.overall.judge_gold.to_string(), "1/2");
        assert_eq!(report.overall.always_pass_on_judged.to_string(), "1/2");
        assert_eq!(report.overall.always_fail_on_judged.to_string(), "0/2");
        assert_eq!(
            report.overall.always_insufficient_on_judged.to_string(),
            "1/2"
        );
        let missing = &report.overall.on_judged_by_label[&Label::InsufficientEvidence];
        assert_eq!(missing.rule.to_string(), "1/1");
        assert_eq!(missing.judge.to_string(), "0/1");
        assert_eq!(report.overall.invalid_judge.to_string(), "1/3");
        assert_eq!(report.overall.disagreement.to_string(), "1/2");
        assert_eq!(report.cases[1].judge, None);
        assert_eq!(
            report.cases[1].judge_failure,
            Some(Failure::InvalidResponse)
        );
        assert_eq!(report.cases[2].rule, Label::InsufficientEvidence);
        assert_eq!(report.cases[2].judge, Some(Label::Fail));
        assert!(report.cases[2].manual_review);
        assert!(!report.summary().contains("malformed"));
    }

    #[test]
    fn compare_rejects_mismatched_input_report_and_missing_locked_fingerprint() {
        let (mut pack, mut run, rows) = fixture();
        assert!(compare(
            &format!("{INPUT}\n"),
            &pack.to_string(),
            &run.to_string(),
            &rows
        )
        .is_err());
        assert!(compare(
            INPUT,
            &pack.to_string(),
            &run.to_string(),
            rows.lines().next().unwrap()
        )
        .is_err());
        pack["split"] = json!("locked");
        assert!(compare(INPUT, &pack.to_string(), &run.to_string(), &rows)
            .err()
            .unwrap()
            .to_string()
            .contains("逐例报告指纹"));
        pack["split"] = json!("development");
        run["report_sha256"] = json!(ids::digest(&[&rows]));
        assert!(
            compare(INPUT, &pack.to_string(), &run.to_string(), &rows)
                .unwrap()
                .report_fingerprint_verified
        );
        assert!(compare(
            INPUT,
            &pack.to_string(),
            &run.to_string(),
            &rows.replace("待批", "修改")
        )
        .is_err());
    }

    #[test]
    fn locked_gate_uses_valid_sample_counts_and_keeps_manual_review_pending() {
        let criteria: Criteria = serde_json::from_str(PREREGISTRATION).unwrap();
        let mut strata: BTreeMap<_, _> = criteria
            .strata
            .keys()
            .map(|name| {
                (
                    name.clone(),
                    Counts {
                        judge_gold: Rate {
                            numerator: 20,
                            denominator: 20,
                        },
                        ..Counts::default()
                    },
                )
            })
            .collect();
        strata.get_mut("english").unwrap().valid_gold_labels = BTreeMap::from([
            (Label::Pass, 7),
            (Label::Fail, 7),
            (Label::InsufficientEvidence, 6),
        ]);
        let mut overall = Counts {
            judge_gold: Rate {
                numerator: 120,
                denominator: 120,
            },
            invalid_judge: Rate {
                numerator: 0,
                denominator: 120,
            },
            ..Counts::default()
        };
        assert_eq!(
            assess(Split::Locked, &criteria, &overall, &strata).0,
            "thresholds_met_review_pending"
        );
        overall
            .judge_critical_errors
            .completion_as_insufficient
            .numerator = 2;
        assert_eq!(
            assess(Split::Locked, &criteria, &overall, &strata).0,
            "thresholds_not_met"
        );
        strata
            .get_mut("english")
            .unwrap()
            .valid_gold_labels
            .insert(Label::Fail, 4);
        assert_eq!(
            assess(Split::Locked, &criteria, &overall, &strata).0,
            "insufficient_evidence"
        );
    }
}
