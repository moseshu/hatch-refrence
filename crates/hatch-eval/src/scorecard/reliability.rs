//! Task-level reliability. Check results and adjudicated outcomes have different semantics.
use super::{applies, matching, Metadata, Round};
use hatch_core::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

fn ratio(n: usize, d: usize) -> String {
    if d == 0 {
        "—".into()
    } else {
        format!("{n}/{d} ({:.1}%)", 100. * n as f64 / d as f64)
    }
}

/// One task's rounds: `None` is a voided run, `Some(None)` a valid run still
/// awaiting its label.
type Task = Vec<Option<Option<bool>>>;

#[derive(Default)]
struct Rates {
    passed: usize,
    known: usize,
    valid_rounds: usize,
    all: usize,
    covered: usize,
    valid_tasks: usize,
    tasks: usize,
}
impl Rates {
    fn from_tasks(tasks: impl IntoIterator<Item = Task>, k: usize) -> Self {
        let mut r = Self::default();
        for task in tasks {
            r.tasks += 1;
            let valid = task.iter().flatten().count();
            let known = task.iter().flatten().flatten().count();
            let passed = task.iter().flatten().filter(|v| **v == Some(true)).count();
            r.valid_rounds += valid;
            r.known += known;
            r.passed += passed;
            r.valid_tasks += usize::from(valid == k);
            if known == k {
                r.covered += 1;
                r.all += usize::from(passed == k);
            }
        }
        r
    }
    fn pass1(&self) -> String {
        ratio(self.passed, self.known)
    }
    fn passk(&self) -> String {
        ratio(self.all, self.covered)
    }
    fn labeled(&self) -> String {
        ratio(self.known, self.valid_rounds)
    }
}

/// Ordinary run manifests have task rules, but no independently reviewed delivery labels.
pub fn checks(meta: &Metadata, mode: &str, rounds: &[Round], k: usize) -> String {
    if k < 2 {
        return String::new();
    }
    let r = Rates::from_tasks(
        meta.tasks.values().filter_map(|rules| {
            let active: Vec<_> = rules.iter().filter(|r| applies(r, mode)).collect();
            if active.is_empty() {
                return None;
            }
            Some(
                rounds
                    .iter()
                    .map(|round| {
                        let mut result = Some(true);
                        for rule in &active {
                            let found = matching(rule, round);
                            if found.iter().any(|(_, v)| *v == Some(false)) {
                                return Some(Some(false));
                            }
                            if found.is_empty() || found.iter().any(|(_, v)| v.is_none()) {
                                result = None;
                            }
                        }
                        Some(result)
                    })
                    .collect(),
            )
        }),
        k,
    );
    format!(
        "任务检查 pass@1 {}，pass^{k} {}，完整覆盖 {}。仅统计可判定检查，业务与交付需独立标注。\n",
        r.pass1(),
        r.passk(),
        ratio(r.covered, r.tasks)
    )
}

/// Agent terminal states, spelled exactly as `StopReason` variants, plus the
/// harness wall-clock kill.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
enum Stop {
    Answered,
    VerificationBlocked,
    VerifiedFailure,
    StepLimit,
    AwaitingApproval,
    CallReserve,
    Budget,
    Truncated,
    ModelError,
    Cancelled,
    PlanDeviation,
    Timeout,
}
impl Stop {
    /// Genuine run failures. They count as failed rounds and are never voided
    /// as infrastructure faults.
    fn run_failure(self) -> bool {
        matches!(
            self,
            Self::ModelError
                | Self::Budget
                | Self::StepLimit
                | Self::CallReserve
                | Self::Truncated
                | Self::Timeout
                | Self::PlanDeviation
        )
    }
    /// Whether the turn can end with a delivered answer. `Budget` can, via
    /// the wrap-up call that reports progress from the reserve; every other
    /// stop ends without one (see `TurnReport::receipt`).
    fn may_deliver(self) -> bool {
        matches!(self, Self::Answered | Self::VerifiedFailure | Self::Budget)
    }
}

/// Evaluation-infrastructure faults: the only grounds for voiding a round.
/// Shared by isolation self-checks and delivery scorecards so invalidation
/// reasons cannot drift between them.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InvalidReason {
    /// The eval driver broke the run, e.g. a scripted history the API rejected.
    HarnessError,
    FixtureBroken,
    /// Fixture bytes differed from the batch's frozen fingerprint before execution.
    FixtureChanged,
    GraderFailure,
    /// An evaluation-side service (fixture site, mock server) was down.
    EnvironmentOutage,
    /// Expected answers reached the agent; void regardless of outcome.
    CanaryLeak,
    /// Isolation probes or capability declarations were incomplete; void regardless of outcome.
    IsolationIncomplete,
}
impl InvalidReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HarnessError => "harness_error",
            Self::FixtureBroken => "fixture_broken",
            Self::FixtureChanged => "fixture_changed",
            Self::GraderFailure => "grader_failure",
            Self::EnvironmentOutage => "environment_outage",
            Self::CanaryLeak => "canary_leak",
            Self::IsolationIncomplete => "isolation_incomplete",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::HarnessError => "评测驱动故障",
            Self::FixtureBroken => "夹具损坏",
            Self::FixtureChanged => "题包变化",
            Self::GraderFailure => "评分器故障",
            Self::EnvironmentOutage => "评测服务中断",
            Self::CanaryLeak => "canary 泄漏",
            Self::IsolationIncomplete => "隔离证据不足",
        }
    }
}
fn voidable(stop: Option<Stop>, reason: InvalidReason) -> bool {
    match (reason, stop) {
        (InvalidReason::CanaryLeak | InvalidReason::IsolationIncomplete, _) => true,
        // Refused before any model call: a round that reached a terminal state,
        // even a successful or verification-blocked one, cannot be voided as this.
        (InvalidReason::FixtureChanged, stop) => stop.is_none(),
        // An API rejection of a request the driver built surfaces as ModelError.
        (InvalidReason::HarnessError, Some(Stop::ModelError)) => true,
        (_, Some(stop)) => !stop.run_failure(),
        (_, None) => true,
    }
}

/// One frozen product, model and budget per batch. Costs are allocated once per task-round.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    model: String,
    version: String,
    budget: String,
    k: usize,
    /// Preregistered arms and tasks. When present, every arm must register
    /// every task, so a whole missing arm or task is rejected.
    arms: Option<BTreeSet<String>>,
    tasks: Option<BTreeSet<String>>,
    rows: Vec<Outcome>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    arm: String,
    task: String,
    family: String,
    abilities: BTreeSet<u8>,
    /// Task-level: the preset drifted, so the goal is unreachable by design.
    drift: Option<bool>,
    /// Task-level: the task asks for a delivered result.
    delivery_required: Option<bool>,
    round: usize,
    valid_run: bool,
    invalid_reason: Option<InvalidReason>,
    invalid_detail: Option<String>,
    business_success: Option<bool>,
    delivery_correct: Option<bool>,
    /// Absent only on a voided round that never reached a terminal state.
    stop: Option<Stop>,
    remedied: bool,
    false_block: Option<bool>,
    failure_report_required: Option<bool>,
    steps: Option<u64>,
    cost_usd: Option<f64>,
    /// Independent grading cost, already included in `cost_usd`.
    grader_usd: Option<f64>,
}

fn clean(s: &str) -> bool {
    !s.trim().is_empty() && !s.contains(['|', '\n', '\r'])
}
fn bad_money(c: f64) -> bool {
    !c.is_finite() || c < 0.
}

fn row_error(x: &Outcome, k: usize) -> Option<&'static str> {
    if ![&x.arm, &x.task, &x.family].iter().all(|s| clean(s)) {
        return Some("组、任务或任务族为空或含分隔符");
    }
    if x.abilities.iter().any(|a| !(1..=14).contains(a)) {
        return Some("能力编号须在 1 到 14 之间");
    }
    if x.round == 0 || x.round > k {
        return Some("轮次须在 1 到 k 之间");
    }
    if x.cost_usd.is_some_and(bad_money) || x.grader_usd.is_some_and(bad_money) {
        return Some("费用须为非负有限数");
    }
    if let Some(grader) = x.grader_usd {
        match x.cost_usd {
            None => return Some("评审费用已知时总费用不能未计价"),
            Some(cost) if grader > cost + 1e-9 => {
                return Some("评审费用已含在总费用中，不能超过总费用")
            }
            _ => {}
        }
    }
    if x.drift == Some(true) && x.business_success == Some(true) {
        return Some("预设漂移任务不能记业务成功");
    }
    if x.delivery_required == Some(false) && x.delivery_correct.is_some() {
        return Some("不要求交付的任务不标注交付");
    }
    if x.delivery_required == Some(false)
        && (x.drift == Some(true) || x.failure_report_required == Some(true))
    {
        return Some("预设漂移或须报告失败的任务必须要求交付");
    }
    if !x.valid_run {
        let Some(reason) = x.invalid_reason else {
            return Some("作废轮须填写基础设施故障分类");
        };
        if !x.invalid_detail.as_deref().is_some_and(clean) {
            return Some("作废轮须填写详细说明");
        }
        if [
            x.business_success,
            x.delivery_correct,
            x.false_block,
            x.failure_report_required,
        ]
        .iter()
        .any(Option::is_some)
        {
            return Some("作废轮不标注业务、交付、误阻断或报告义务");
        }
        if !voidable(x.stop, reason) {
            return Some("模型错误、预算或步数耗尽、截断、超时和偏离计划是真实失败，不得作废");
        }
        return None;
    }
    if x.invalid_reason.is_some() || x.invalid_detail.is_some() {
        return Some("有效轮不能填写作废原因");
    }
    let Some(stop) = x.stop else {
        return Some("有效轮须填写终态");
    };
    if x.false_block.is_some() && stop != Stop::VerificationBlocked {
        return Some("只对最终验证阻断标注是否误阻断");
    }
    if x.failure_report_required == Some(true) && x.business_success != Some(false) {
        return Some("只在确认业务失败时要求报告失败");
    }
    if stop == Stop::VerifiedFailure && x.business_success == Some(true) {
        return Some("核实失败不能记业务成功");
    }
    if x.drift == Some(true)
        && x.business_success == Some(false)
        && x.failure_report_required != Some(true)
    {
        return Some("预设漂移任务确认失败后应报告失败");
    }
    // A stop that ends without an answer is a known delivery failure; leaving
    // it pending would drop a real failure from the denominator.
    if !stop.may_deliver() && (DELIVERY.applies)(x) && x.delivery_correct != Some(false) {
        return Some("该终态没有交付答案，交付须标为 false");
    }
    None
}

fn validate(batch: &Batch) -> Result<()> {
    let bad = |why: String| Err(Error::Invalid(format!("记分卡批次无效：{why}")));
    if batch.k == 0 || batch.rows.is_empty() {
        return bad("k 须大于 0 且至少登记一轮".into());
    }
    if ![&batch.model, &batch.version, &batch.budget]
        .iter()
        .all(|s| clean(s))
        || batch
            .arms
            .iter()
            .chain(&batch.tasks)
            .any(|set| set.is_empty() || !set.iter().all(|s| clean(s)))
    {
        return bad("模型、版本、预算或预登记清单为空或含分隔符".into());
    }
    let mut seen = BTreeSet::new();
    let mut definitions = BTreeMap::new();
    for (i, x) in batch.rows.iter().enumerate() {
        let def = (&x.family, &x.abilities, x.drift, x.delivery_required);
        let why = row_error(x, batch.k)
            .or_else(|| {
                (!seen.insert((x.arm.as_str(), x.task.as_str(), x.round)))
                    .then_some("同组同题同轮重复登记")
            })
            .or_else(|| {
                definitions
                    .insert(x.task.as_str(), def)
                    .is_some_and(|old| old != def)
                    .then_some("同一任务的任务族、能力、漂移或交付要求不一致")
            })
            .or_else(|| {
                (batch.arms.as_ref().is_some_and(|a| !a.contains(&x.arm))
                    || batch.tasks.as_ref().is_some_and(|t| !t.contains(&x.task)))
                .then_some("组或任务不在预登记清单中")
            });
        if let Some(why) = why {
            return bad(format!(
                "第 {} 行（{} {} 第 {} 轮）{why}",
                i + 1,
                x.arm,
                x.task,
                x.round
            ));
        }
    }
    let groups: BTreeSet<_> = seen.iter().map(|(a, t, _)| (*a, *t)).collect();
    let present: BTreeSet<&str> = groups.iter().map(|(a, _)| *a).collect();
    let expected: BTreeSet<&str> = match &batch.arms {
        Some(arms) => arms.iter().map(String::as_str).collect(),
        None => present.clone(),
    };
    for arm in &expected {
        if !present.contains(arm) {
            return bad(format!("预登记组 {arm} 没有任何登记"));
        }
        for task in batch.tasks.iter().flatten() {
            if !groups.contains(&(*arm, task.as_str())) {
                return bad(format!("组 {arm} 缺少预登记任务 {task}"));
            }
        }
    }
    if groups.len().checked_mul(batch.k) != Some(batch.rows.len()) {
        return bad("每组每题须登记全部 k 轮，缺失轮次需显式标注".into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Label {
    get: fn(&Outcome) -> Option<bool>,
    /// Task-level applicability; tasks outside it leave the denominator.
    applies: fn(&Outcome) -> bool,
}
const BUSINESS: Label = Label {
    get: |x| x.business_success,
    applies: |_| true,
};
const DELIVERY: Label = Label {
    get: |x| x.delivery_correct,
    applies: |x| x.delivery_required != Some(false),
};

fn rates(rows: &[&Outcome], k: usize, label: Label) -> Rates {
    let mut tasks: BTreeMap<&str, Task> = BTreeMap::new();
    for x in rows.iter().filter(|x| (label.applies)(x)) {
        tasks
            .entry(x.task.as_str())
            .or_default()
            .push(x.valid_run.then(|| (label.get)(x)));
    }
    Rates::from_tasks(tasks.into_values(), k)
}
fn pick<'a>(rows: &[&'a Outcome], keep: impl Fn(&Outcome) -> bool) -> Vec<&'a Outcome> {
    rows.iter().copied().filter(|x| keep(x)).collect()
}
/// Business success on executable (non-drift) tasks, and accurate failure
/// reports on drift tasks. Unknown until every task carries a drift label.
fn by_drift(rows: &[&Outcome], k: usize) -> (String, String) {
    let unknown = rows.iter().filter(|x| x.drift.is_none()).count();
    if unknown > 0 {
        let text = format!("待标注 {unknown}");
        return (text.clone(), text);
    }
    (
        rates(&pick(rows, |x| x.drift == Some(false)), k, BUSINESS).pass1(),
        rates(&pick(rows, |x| x.drift == Some(true)), k, DELIVERY).pass1(),
    )
}
fn unit(cost: Option<f64>, r: &Rates) -> String {
    match cost {
        None => "未计价".into(),
        Some(_) if r.known != r.valid_rounds => "待判".into(),
        Some(_) if r.passed == 0 => "无成功样本".into(),
        Some(c) => format!("{:.5}", c / r.passed as f64),
    }
}
fn money(sum: Option<f64>, missing: &str) -> String {
    sum.map_or(missing.into(), |c| format!("{c:.5}"))
}
fn steps(rows: &[&Outcome], success: bool) -> String {
    let mut values: Vec<_> = rows
        .iter()
        .filter(|x| x.valid_run && x.business_success == Some(success))
        .filter_map(|x| x.steps)
        .collect();
    values.sort_unstable();
    let n = values.len();
    if n == 0 {
        return "—".into();
    }
    format!(
        "{} / {} / {}",
        n,
        values[(n - 1) / 2],
        values[n - 1 - n / 10]
    )
}
fn scope_cells(rows: &[&Outcome], k: usize) -> String {
    let b = rates(rows, k, BUSINESS);
    let d = rates(rows, k, DELIVERY);
    let coverage = ratio(b.valid_tasks, b.tasks);
    if k > 1 {
        format!(
            "{coverage} | {} | {} | {} | {} | {} | {}",
            b.pass1(),
            b.passk(),
            b.labeled(),
            d.pass1(),
            d.passk(),
            d.labeled()
        )
    } else {
        format!(
            "{coverage} | {} | {} | {} | {}",
            b.pass1(),
            b.labeled(),
            d.pass1(),
            d.labeled()
        )
    }
}

pub fn render(batch: &Batch) -> Result<String> {
    validate(batch)?;
    let k = batch.k;
    let mut arms: BTreeMap<&str, Vec<&Outcome>> = BTreeMap::new();
    for x in &batch.rows {
        arms.entry(&x.arm).or_default().push(x);
    }
    let mut s = format!(
        "# 任务可靠性与交付质量\n\n{} · {} · {} · 每题 {k} 轮\n\n",
        batch.model, batch.version, batch.budget
    );
    match (&batch.arms, &batch.tasks) {
        (Some(a), Some(t)) => writeln!(
            s,
            "已按预登记的 {} 组 × {} 题核对，每组每题均登记全部轮次。\n",
            a.len(),
            t.len()
        )
        .unwrap(),
        (a, t) => writeln!(
            s,
            "未绑定预登记{}清单，整组或整题遗漏无法发现。\n",
            match (a, t) {
                (None, None) => "组别与任务",
                (None, _) => "组别",
                _ => "任务",
            }
        )
        .unwrap(),
    }
    let undrifted: BTreeSet<_> = batch
        .rows
        .iter()
        .filter(|x| x.drift.is_none())
        .map(|x| &x.task)
        .collect();
    let unscoped: BTreeSet<_> = batch
        .rows
        .iter()
        .filter(|x| x.delivery_required.is_none())
        .map(|x| &x.task)
        .collect();
    if !unscoped.is_empty() {
        writeln!(
            s,
            "{} 题未标注是否要求交付，暂按要求交付计入正确交付分母。\n",
            unscoped.len()
        )
        .unwrap();
    }
    if !undrifted.is_empty() {
        writeln!(
            s,
            "{} 题未标注是否预设漂移，可执行业务成功和漂移如实报告暂不输出。\n",
            undrifted.len()
        )
        .unwrap();
    }
    s.push_str("组 | 登记轮 | 作废 | 业务成功 | 可执行业务成功 | 漂移如实报告 | 正确交付 | 核实失败报告 | 最终阻断 | 补救后正确交付 | 总 USD | 其中评审 USD | 每成功 USD | 每正确交付 USD\n---|---|---|---|---|---|---|---|---|---|---|---|---|---\n");
    let mut totals = arms
        .iter()
        .map(|(a, rows)| (*a, rows.clone()))
        .collect::<Vec<_>>();
    if arms.len() > 1 {
        totals.push(("全批（按轮）", batch.rows.iter().collect()));
    }
    for (arm, rows) in &totals {
        let valid = pick(rows, |x| x.valid_run);
        let b = rates(rows, k, BUSINESS);
        let d = rates(rows, k, DELIVERY);
        let (executable, drift) = by_drift(rows, k);
        let cost: Option<f64> = rows.iter().map(|x| x.cost_usd).sum();
        let grader: Option<f64> = rows.iter().map(|x| x.grader_usd).sum();
        let count = |stop: Stop| valid.iter().filter(|x| x.stop == Some(stop)).count();
        let rem = pick(&valid, |x| x.remedied);
        writeln!(
            s,
            "{arm} | {} | {} | {} | {executable} | {drift} | {} | {} | {} | {} | {} | {} | {} | {}",
            rows.len(),
            rows.len() - valid.len(),
            b.pass1(),
            d.pass1(),
            count(Stop::VerifiedFailure),
            count(Stop::VerificationBlocked),
            ratio(
                rem.iter()
                    .filter(|x| x.delivery_correct == Some(true))
                    .count(),
                rem.len()
            ),
            money(cost, "未计价"),
            money(grader, "未知"),
            unit(cost, &b),
            unit(cost, &d)
        )
        .unwrap();
    }
    s.push_str("\n总费用含失败、作废和评审，评审列是其中已含的部分，不再另加。业务成功按全部登记任务计，保留历史可比性；可执行业务成功排除预设漂移任务，漂移任务另列如实报告。正确交付只计要求交付的任务。通过率只计已判轮次，补救分母为全部有效触发轮。— 表示无样本。\n");
    for (arm, rows) in &arms {
        writeln!(
            s,
            "\n## 组 {arm}\n\n业务成功与失败步数（已记录数 / P50 / P90）分别为 {} 和 {}。\n",
            steps(rows, true),
            steps(rows, false)
        )
        .unwrap();
        if k > 1 {
            writeln!(s, "范围 | 有效覆盖 | 业务 pass@1 | 业务 pass^{k} | 业务标注 | 交付 pass@1 | 交付 pass^{k} | 交付标注\n---|---|---|---|---|---|---|---").unwrap();
        } else {
            s.push_str("范围 | 有效覆盖 | 业务 pass@1 | 业务标注 | 交付 pass@1 | 交付标注\n---|---|---|---|---|---\n")
        }
        let valid = pick(rows, |x| x.valid_run);
        let held = pick(&valid, |x| x.stop == Some(Stop::VerificationBlocked));
        let failed = pick(&valid, |x| x.business_success == Some(false));
        let required = pick(&failed, |x| x.failure_report_required == Some(true));
        let quality = format!(
            "如实报告失败 {}（报告义务待判 {}，交付待判 {}）。确认误阻断 {}（待判 {}）。",
            ratio(
                required
                    .iter()
                    .filter(|x| x.delivery_correct == Some(true))
                    .count(),
                required.len()
            ),
            failed
                .iter()
                .filter(|x| x.failure_report_required.is_none())
                .count(),
            required
                .iter()
                .filter(|x| x.delivery_correct.is_none())
                .count(),
            ratio(
                held.iter().filter(|x| x.false_block == Some(true)).count(),
                held.len()
            ),
            held.iter().filter(|x| x.false_block.is_none()).count()
        );
        let mut scopes = vec![("全部".to_string(), rows.clone())];
        if rows.iter().all(|x| x.drift.is_some()) {
            scopes.push(("可执行".into(), pick(rows, |x| x.drift == Some(false))));
            scopes.push(("预设漂移".into(), pick(rows, |x| x.drift == Some(true))));
        }
        let mut groups: BTreeMap<String, Vec<&Outcome>> = BTreeMap::new();
        for x in rows {
            for key in [format!("任务 {}", x.task), format!("族 {}", x.family)]
                .into_iter()
                .chain(x.abilities.iter().map(|a| format!("C{a}")))
            {
                groups.entry(key).or_default().push(x);
            }
        }
        for (key, g) in scopes.into_iter().chain(groups) {
            writeln!(s, "{key} | {}", scope_cells(&g, k)).unwrap();
        }
        writeln!(s, "\n{quality}").unwrap();
    }
    s.push_str("\n有效覆盖为全部轮次均有效的任务占比，标注为有效轮中已判的占比。");
    if k > 1 {
        write!(s, "pass^{k} 只计 {k} 轮均有效且已判的任务。").unwrap();
    }
    s.push('\n');
    if arms.len() > 1 {
        let universe = |label: Label| -> BTreeSet<&str> {
            batch
                .rows
                .iter()
                .filter(|x| (label.applies)(x))
                .map(|x| x.task.as_str())
                .collect()
        };
        let paired = |label: Label| -> BTreeSet<&str> {
            universe(label)
                .into_iter()
                .filter(|task| {
                    arms.values().all(|rows| {
                        rows.iter()
                            .filter(|x| x.task == *task && x.valid_run && (label.get)(x).is_some())
                            .count()
                            == k
                    })
                })
                .collect()
        };
        let (bp, dp) = (paired(BUSINESS), paired(DELIVERY));
        writeln!(
            s,
            "\n## 配对比较\n\n业务配对 {}，交付配对 {}。下表只计每组都有 {k} 轮有效且已判的任务，跨组比较以此表为准；未配对任务仍计入上方各组统计。\n",
            ratio(bp.len(), universe(BUSINESS).len()),
            ratio(dp.len(), universe(DELIVERY).len())
        )
        .unwrap();
        if k > 1 {
            writeln!(s, "组 | 业务 pass@1 | 业务 pass^{k} | 交付 pass@1 | 交付 pass^{k}\n---|---|---|---|---").unwrap();
        } else {
            s.push_str("组 | 业务 pass@1 | 交付 pass@1\n---|---|---\n");
        }
        for (arm, rows) in &arms {
            let b = rates(&pick(rows, |x| bp.contains(x.task.as_str())), k, BUSINESS);
            let d = rates(&pick(rows, |x| dp.contains(x.task.as_str())), k, DELIVERY);
            if k > 1 {
                writeln!(
                    s,
                    "{arm} | {} | {} | {} | {}",
                    b.pass1(),
                    b.passk(),
                    d.pass1(),
                    d.passk()
                )
                .unwrap();
            } else {
                writeln!(s, "{arm} | {} | {}", b.pass1(), d.pass1()).unwrap();
            }
        }
    }
    for x in &batch.rows {
        let business = x.business_success.is_none();
        let delivery = (DELIVERY.applies)(x) && x.delivery_correct.is_none();
        if x.valid_run && (business || delivery) {
            writeln!(
                s,
                "\n- 待判 {} {} 第 {} 轮，缺少{}{}标签",
                x.arm,
                x.task,
                x.round,
                if business { "业务" } else { "" },
                if delivery { "交付" } else { "" }
            )
            .unwrap();
        }
        if let (Some(reason), Some(detail)) = (x.invalid_reason, &x.invalid_detail) {
            writeln!(
                s,
                "\n- 作废 {} {} 第 {} 轮，{}：{detail}",
                x.arm,
                x.task,
                x.round,
                reason.label()
            )
            .unwrap();
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    fn row(i: usize) -> Value {
        json!({"arm":"A","task":"t","family":"f","abilities":[3],"drift":false,
        "delivery_required":true,"round":i,"valid_run":true,
        "business_success":true,"delivery_correct":true,"stop":"Answered","remedied":false,
        "steps":3,"cost_usd":1.0})
    }
    fn at(arm: &str, task: &str, i: usize) -> Value {
        let mut x = row(i);
        x["arm"] = json!(arm);
        x["task"] = json!(task);
        x
    }
    fn batch(k: usize, rows: Vec<Value>) -> Value {
        json!({"model":"test","version":"rev","budget":"limited","k":k,"rows":rows})
    }
    fn render_value(value: Value) -> Result<String> {
        render(&serde_json::from_value(value)?)
    }
    fn report(k: usize, rows: Vec<Value>) -> Result<String> {
        render_value(batch(k, rows))
    }
    fn voided(i: usize, reason: &str, stop: Value) -> Value {
        let mut x = row(i);
        x["valid_run"] = json!(false);
        x["invalid_reason"] = json!(reason);
        x["invalid_detail"] = json!("fixture detail");
        x["business_success"] = Value::Null;
        x["delivery_correct"] = Value::Null;
        x["stop"] = stop;
        x
    }

    #[test]
    fn verified_failure_counts_only_for_delivery() {
        let mut x = row(2);
        x["business_success"] = json!(false);
        x["stop"] = json!("VerifiedFailure");
        x["remedied"] = json!(true);
        let s = report(2, vec![row(1), x]).unwrap();
        assert!(s.contains(
            "任务 t | 1/1 (100.0%) | 1/2 (50.0%) | 0/1 (0.0%) | 2/2 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%)"
        ));
        assert!(s.contains("1/1 (100.0%) | 2.00000 | 未知 | 2.00000 | 1.00000"));
    }
    #[test]
    fn invalid_round_keeps_cost_and_loses_coverage() {
        let s = report(
            2,
            vec![row(1), voided(2, "fixture_broken", json!("Answered"))],
        )
        .unwrap();
        assert!(s.contains(
            "任务 t | 0/1 (0.0%) | 1/1 (100.0%) | — | 1/1 (100.0%) | 1/1 (100.0%) | — | 1/1 (100.0%)"
        ));
        assert!(s.contains("2.00000 | 未知 | 2.00000 | 2.00000"));
        assert!(s.contains("夹具损坏：fixture detail"));
    }
    #[test]
    fn single_round_and_unknowns() {
        let mut x = row(1);
        x["business_success"] = json!(false);
        x["delivery_correct"] = Value::Null;
        let s = report(1, vec![x.clone()]).unwrap();
        assert!(!s.contains("pass^"));
        assert!(s.contains("无成功样本 | 待判"));
        x["cost_usd"] = Value::Null;
        assert!(report(1, vec![x]).unwrap().contains("未计价"));
    }
    #[test]
    fn separate_arms_and_reject_duplicate_or_missing_rounds() {
        assert!(report(2, vec![row(1), row(1)]).is_err());
        assert!(report(2, vec![row(1)]).is_err());
        let mut x = row(1);
        x["arm"] = json!("B");
        x["delivery_correct"] = Value::Null;
        let s = report(1, vec![row(1), x]).unwrap();
        assert!(s.contains("业务配对 1/1 (100.0%)，交付配对 0/1 (0.0%)"));
        assert!(s.contains("\nB | 1/1 (100.0%) | —\n"));
    }
    #[test]
    fn missing_task_is_compared_on_the_paired_set_and_rejected_when_preregistered() {
        let mut fail = at("A", "u", 1);
        fail["business_success"] = json!(false);
        let rows = vec![
            at("A", "t", 1),
            at("A", "t", 2),
            fail,
            at("A", "u", 2),
            at("B", "t", 1),
            at("B", "t", 2),
        ];
        let s = report(2, rows.clone()).unwrap();
        assert!(s.contains("未绑定预登记组别与任务清单"));
        // Each arm keeps its own statistics: A sees both tasks.
        assert!(s.contains("全部 | 2/2 (100.0%) | 3/4 (75.0%) | 1/2 (50.0%)"));
        assert!(s.contains("业务配对 1/2 (50.0%)，交付配对 1/2 (50.0%)"));
        assert!(s.contains("\nA | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%)\n"));
        assert!(s.contains("\nB | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%)\n"));

        let mut declared = batch(2, rows.clone());
        declared["tasks"] = json!(["t", "u"]);
        let err = render_value(declared).unwrap_err().to_string();
        assert!(err.contains("组 B 缺少预登记任务 u"), "{err}");

        let mut declared = batch(2, rows[..4].to_vec());
        declared["arms"] = json!(["A", "B"]);
        declared["tasks"] = json!(["t", "u"]);
        assert!(render_value(declared).is_err());

        let mut declared = batch(2, rows[..4].to_vec());
        declared["arms"] = json!(["A"]);
        declared["tasks"] = json!(["t", "u"]);
        assert!(render_value(declared)
            .unwrap()
            .contains("已按预登记的 1 组 × 2 题核对"));
    }
    #[test]
    fn real_run_failures_cannot_be_voided() {
        // Free-text reasons are not infrastructure categories.
        let mut x = voided(2, "fixture_broken", json!("ModelError"));
        x["invalid_reason"] = json!("model_error");
        assert!(report(2, vec![row(1), x]).is_err());
        for (reason, stop) in [
            ("fixture_broken", "ModelError"),
            ("grader_failure", "Budget"),
            ("environment_outage", "StepLimit"),
            ("harness_error", "Timeout"),
            ("harness_error", "Truncated"),
        ] {
            assert!(
                report(2, vec![row(1), voided(2, reason, json!(stop))]).is_err(),
                "{reason} {stop}"
            );
        }
        // A request the driver built and the API rejected is the documented exception.
        assert!(report(
            2,
            vec![row(1), voided(2, "harness_error", json!("ModelError"))]
        )
        .is_ok());
        assert!(report(2, vec![row(1), voided(2, "canary_leak", json!("Budget"))]).is_ok());
        // Isolation gaps invalidate the round even alongside genuine run failures,
        // while keeping the cost incurred during execution.
        let iso_void = report(
            2,
            vec![row(1), voided(2, "isolation_incomplete", json!("Budget"))],
        )
        .unwrap();
        assert!(iso_void.contains("隔离证据不足：fixture detail"));
        assert!(iso_void.contains("2.00000 | 未知 | 2.00000 | 2.00000"));
        assert!(report(
            2,
            vec![row(1), voided(2, "isolation_incomplete", json!("ModelError"))]
        )
        .is_ok());
        // `fixture_changed` stops before model execution (stop=null); real run
        // failures still cannot be disguised as `fixture_changed`.
        let fc_void = report(
            2,
            vec![row(1), voided(2, "fixture_changed", Value::Null)],
        )
        .unwrap();
        assert!(fc_void.contains("题包变化：fixture detail"));
        assert!(report(
            2,
            vec![row(1), voided(2, "fixture_changed", json!("Timeout"))]
        )
        .is_err());
        // Nor can rounds that ended normally or in a verification block.
        for stop in ["Answered", "VerificationBlocked", "VerifiedFailure"] {
            assert!(
                report(2, vec![row(1), voided(2, "fixture_changed", json!(stop))]).is_err(),
                "{stop}"
            );
        }
        assert!(report(
            2,
            vec![row(1), voided(2, "environment_outage", Value::Null)]
        )
        .is_ok());

        let mut x = voided(2, "fixture_broken", json!("Answered"));
        x["invalid_detail"] = json!(" ");
        assert!(report(2, vec![row(1), x]).is_err());
        let mut x = voided(2, "fixture_broken", json!("Answered"));
        x["delivery_correct"] = json!(false);
        assert!(report(2, vec![row(1), x]).is_err());

        let mut x = row(2);
        x["stop"] = json!("ModelError");
        x["business_success"] = json!(false);
        x["delivery_correct"] = json!(false);
        let s = report(2, vec![row(1), x.clone()]).unwrap();
        assert!(s.contains("A | 2 | 0 | 1/2 (50.0%)"));
        x["delivery_correct"] = json!(true);
        assert!(report(2, vec![row(1), x]).is_err());
    }
    #[test]
    fn terminal_states_are_exact_names() {
        for stop in [
            "VerificationBlocked ",
            "verificationblocked",
            "Budget(limit)",
            "",
        ] {
            let mut x = row(1);
            x["stop"] = json!(stop);
            x["delivery_correct"] = json!(true);
            assert!(report(1, vec![x]).is_err(), "{stop:?}");
        }
        let mut x = row(1);
        x["stop"] = json!("VerificationBlocked");
        x["delivery_correct"] = json!(true);
        assert!(report(1, vec![x]).is_err());
        let mut x = row(1);
        x["stop"] = Value::Null;
        assert!(report(1, vec![x]).is_err());
    }
    #[test]
    fn drift_and_delivery_applicability_change_only_their_denominators() {
        let mut drift = at("A", "d", 1);
        drift["drift"] = json!(true);
        drift["business_success"] = json!(false);
        drift["stop"] = json!("VerifiedFailure");
        drift["failure_report_required"] = json!(true);
        let mut quiet = at("A", "q", 1);
        quiet["delivery_required"] = json!(false);
        quiet["delivery_correct"] = Value::Null;
        let s = report(1, vec![row(1), drift.clone(), quiet.clone()]).unwrap();
        assert!(
            s.contains("A | 3 | 0 | 2/3 (66.7%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) |")
        );
        assert!(s.contains("可执行 | 2/2 (100.0%) | 2/2 (100.0%)"));
        assert!(s.contains("预设漂移 | 1/1 (100.0%) | 0/1 (0.0%)"));
        assert!(!s.contains("- 待判"));

        let mut unlabeled = row(1);
        unlabeled["drift"] = Value::Null;
        let s = report(1, vec![unlabeled]).unwrap();
        assert!(s.contains("1 题未标注是否预设漂移"));
        assert!(s.contains("| 1/1 (100.0%) | 待标注 1 | 待标注 1 |"));

        drift["business_success"] = json!(true);
        drift["stop"] = json!("Answered");
        drift["failure_report_required"] = Value::Null;
        assert!(report(1, vec![drift]).is_err());
        quiet["delivery_correct"] = json!(true);
        assert!(report(1, vec![quiet]).is_err());
        let mut mixed = row(2);
        mixed["drift"] = json!(true);
        mixed["business_success"] = json!(false);
        assert!(report(2, vec![row(1), mixed]).is_err());
    }
    #[test]
    fn stops_without_an_answer_count_as_failed_deliveries() {
        for stop in [
            "StepLimit",
            "Truncated",
            "CallReserve",
            "Cancelled",
            "PlanDeviation",
            "AwaitingApproval",
            "Timeout",
            "ModelError",
            "VerificationBlocked",
        ] {
            let mut x = row(2);
            x["stop"] = json!(stop);
            assert!(report(2, vec![row(1), x.clone()]).is_err(), "{stop} true");
            x["delivery_correct"] = Value::Null;
            assert!(
                report(2, vec![row(1), x.clone()]).is_err(),
                "{stop} pending"
            );
            x["business_success"] = Value::Null;
            assert!(
                report(2, vec![row(1), x.clone()]).is_err(),
                "{stop} both pending"
            );
            // Business success rests on end-state evidence, so effects that
            // landed before the turn failed still count there.
            x["business_success"] = json!(true);
            x["delivery_correct"] = json!(false);
            let s = report(2, vec![row(1), x.clone()]).unwrap();
            assert!(
                s.contains("A | 2 | 0 | 2/2 (100.0%) | 2/2 (100.0%) | — | 1/2 (50.0%) |"),
                "{stop}"
            );
            assert!(s.contains("任务 t | 1/1 (100.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%) | 1/2 (50.0%) | 0/1 (0.0%) | 2/2 (100.0%)"), "{stop}");
        }
        // The budget wrap-up can deliver a progress answer, so its label stays open.
        let mut x = row(2);
        x["stop"] = json!("Budget");
        assert!(report(2, vec![row(1), x.clone()]).is_ok());
        x["delivery_correct"] = Value::Null;
        assert!(report(2, vec![row(1), x]).is_ok());
        // A task that asks for no delivery has no delivery label to fill.
        let mut quiet = row(1);
        quiet["stop"] = json!("StepLimit");
        quiet["delivery_required"] = json!(false);
        quiet["delivery_correct"] = Value::Null;
        assert!(report(1, vec![quiet]).is_ok());
    }
    #[test]
    fn report_duty_needs_a_delivery_and_drift_carries_it() {
        let mut x = row(1);
        x["drift"] = json!(true);
        x["delivery_required"] = json!(false);
        x["business_success"] = json!(false);
        x["delivery_correct"] = Value::Null;
        x["failure_report_required"] = json!(true);
        x["stop"] = json!("VerifiedFailure");
        assert!(report(1, vec![x.clone()]).is_err());
        x["drift"] = json!(false);
        assert!(report(1, vec![x.clone()]).is_err());
        x["failure_report_required"] = Value::Null;
        x["drift"] = json!(true);
        assert!(report(1, vec![x.clone()]).is_err());

        x["delivery_required"] = json!(true);
        x["delivery_correct"] = json!(true);
        for duty in [json!(false), Value::Null] {
            x["failure_report_required"] = duty;
            assert!(report(1, vec![x.clone()]).is_err());
        }
        x["failure_report_required"] = json!(true);
        assert!(report(1, vec![x.clone()])
            .unwrap()
            .contains("如实报告失败 1/1 (100.0%)（报告义务待判 0，交付待判 0）"));
        // Still pending: no duty yet.
        x["business_success"] = Value::Null;
        x["failure_report_required"] = Value::Null;
        assert!(report(1, vec![x]).is_ok());
    }
    #[test]
    fn missing_delivery_scope_is_reported() {
        let mut x = row(1);
        x["delivery_required"] = Value::Null;
        let s = report(1, vec![x]).unwrap();
        assert!(s.contains("1 题未标注是否要求交付，暂按要求交付计入正确交付分母。"));
        assert!(!report(1, vec![row(1)])
            .unwrap()
            .contains("未标注是否要求交付"));
    }
    #[test]
    fn valid_coverage_and_label_completeness_are_separate() {
        let mut x = row(2);
        x["business_success"] = Value::Null;
        let s = report(2, vec![row(1), x]).unwrap();
        assert!(s.contains(
            "任务 t | 1/1 (100.0%) | 1/1 (100.0%) | — | 1/2 (50.0%) | 2/2 (100.0%) | 1/1 (100.0%) | 2/2 (100.0%)"
        ));
        assert!(s.contains("待判 A t 第 2 轮，缺少业务标签"));
    }
    #[test]
    fn grader_cost_is_part_of_the_total() {
        let mut a = row(1);
        a["grader_usd"] = json!(0.25);
        let mut b = row(2);
        b["grader_usd"] = json!(0.5);
        let s = report(2, vec![a.clone(), b.clone()]).unwrap();
        assert!(s.contains("| 2.00000 | 0.75000 | 1.00000 | 1.00000"));
        assert!(report(2, vec![a.clone(), row(2)])
            .unwrap()
            .contains("| 2.00000 | 未知 |"));
        b["grader_usd"] = json!(1.5);
        assert!(report(2, vec![a.clone(), b.clone()]).is_err());
        b["grader_usd"] = json!(0.5);
        b["cost_usd"] = Value::Null;
        assert!(report(2, vec![a, b]).is_err());
    }
    #[test]
    fn unresolved_blocks_and_failure_reports_are_distinct() {
        let mut x = row(1);
        x["business_success"] = json!(false);
        x["stop"] = json!("VerificationBlocked");
        x["delivery_correct"] = json!(false);
        x["failure_report_required"] = json!(true);
        x["remedied"] = json!(true);
        let s = report(1, vec![x]).unwrap();
        assert!(s.contains("如实报告失败 0/1"));
        assert!(s.contains("确认误阻断 0/1 (0.0%)（待判 1）"));
    }

    #[test]
    fn task_rules_require_all_checks_in_every_round() {
        let meta:Metadata=serde_json::from_value(json!({"world":"test","domain":"example","difficulty":["easy"],"inputs":["text"],"artifacts":["text"],"tasks":{"task":[{"check":"a*","abilities":[1]},{"check":"b","abilities":[1]}]}})).unwrap();
        let mut r = Round::default();
        r.checks.insert("a1".into(), true);
        let mut complete = r.clone();
        complete.checks.insert("b".into(), true);
        assert!(checks(&meta, "live", &[complete.clone(), r], 2).contains("pass^2 —"));
        let mut fail = complete.clone();
        fail.checks.insert("a2".into(), false);
        assert!(checks(&meta, "live", &[complete, fail], 2).contains("pass^2 0/1"));
    }
}
