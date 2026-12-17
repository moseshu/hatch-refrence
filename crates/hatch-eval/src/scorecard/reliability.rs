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
#[path = "../../tests/unit/scorecard/reliability.rs"]
mod tests;
