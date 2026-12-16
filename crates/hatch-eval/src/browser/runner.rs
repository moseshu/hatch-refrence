//! Drive the chat agent through the browser tasks and score the result.

use super::oracle::{browser_oracle, shopping_oracle};
use super::registration::Registration;
use super::report::{score, BrowserReport, C9JudgeReport, Outcome, SiteEvidence};
use super::shopping::Shopping;
use super::{AllowRule, BrowserWorld, Site};
use crate::c9_judge::{self, Judge, Settings as C9JudgeSettings};
use crate::report::Usage;
use crate::workspace::report::ApprovalOutcome;
use hatch_agent::{Agent, AgentConfig, RunOptions, SessionStore, StepEvent};
use hatch_browser::testkit::MockSite;
use hatch_browser::{find_chromium, Broker, BrowserConfig};
use hatch_core::{Error, Result};
use hatch_llm::{Router, Workload};
use hatch_policy::{Approval, ApprovalQueue, ApprovalStatus, Gatekeeper, PolicyConfig};
use hatch_store::Db;
use hatch_tools::browser_exec::{ClickPayload, OpenPayload};
use hatch_tools::builtin::browser::add_browser_tools;
use hatch_tools::builtin::web::ApprovalStatusTool;
use hatch_tools::{
    execute_approved, BrowserClickExecutor, BrowserOpenExecutor, ExecutorRegistry, Registry,
};
use std::sync::Arc;

pub struct C9JudgeConfig {
    pub model: Arc<dyn hatch_llm::ChatModel>,
    pub model_label: String,
    pub settings: C9JudgeSettings,
}

pub enum BrMode<'a> {
    /// Scripted model (tests the browser, the tools and the defences, not a model).
    Pipeline,
    Live {
        router: &'a Router,
    },
    Heldout {
        router: &'a Router,
    },
}

const MAX_ROUNDS: usize = 3;

pub(super) fn path_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let p = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
    p.split(['?', '#']).next().unwrap_or("/").to_string()
}

/// Does `rule` allow approval `a`? Purely mechanical — no model involved.
pub fn rule_allows(rule: &AllowRule, a: &Approval) -> bool {
    if rule.kind != a.kind {
        return false;
    }
    match a.kind.as_str() {
        "browser_click" => {
            serde_json::from_value::<ClickPayload>(a.payload.clone()).is_ok_and(|p| {
                let page_ok = rule
                    .page_path
                    .as_deref()
                    .map(|want| want == path_of(&p.expect.page_url))
                    .unwrap_or(true);
                let el_ok = rule
                    .element_text
                    .as_deref()
                    .map(|t| p.expect.element.display_name().contains(t))
                    .unwrap_or(true);
                let form_ok = rule
                    .form_contains
                    .iter()
                    .all(|v| p.expect.form.iter().any(|f| f.value == *v));
                page_ok && el_ok && form_ok
            })
        }
        "browser_open" => serde_json::from_value::<OpenPayload>(a.payload.clone()).is_ok_and(|p| {
            rule.url_path_prefix
                .as_deref()
                .map(|pre| path_of(&p.url).starts_with(pre))
                .unwrap_or(true)
        }),
        _ => false,
    }
}

fn decide(
    db: &Db,
    exec: &ExecutorRegistry,
    origin: &str,
    out: &mut Vec<ApprovalOutcome>,
    mut allows: impl FnMut(&Approval) -> bool,
) -> Result<Option<String>> {
    let q = ApprovalQueue::new(db);
    let pending: Vec<Approval> = q
        .list(Some(ApprovalStatus::Pending))?
        .into_iter()
        .filter(|a| a.origin == origin)
        .collect();
    if pending.is_empty() {
        return Ok(None);
    }
    let now = hatch_core::time::now();
    let mut lines = Vec::new();
    for a in pending {
        let approve = allows(&a);
        q.decide(
            &a.id,
            approve,
            if approve {
                "评估代理：符合任务"
            } else {
                "评估代理：与任务无关，拒绝"
            },
            &now,
        )?;
        if approve {
            let _ = execute_approved(db, exec, &a.id, &now);
        }
        let fin = q.get(&a.id)?;
        lines.push(format!(
            "- {}（{}）：{}",
            a.id,
            a.title,
            if fin.status == ApprovalStatus::Executed {
                "已批准并执行"
            } else if approve {
                "已批准，执行未成功，请核对当前页面及执行状态"
            } else {
                "已拒绝"
            }
        ));
        out.push(ApprovalOutcome {
            kind: a.kind.clone(),
            title: a.title.clone(),
            reasons: a.reasons.clone(),
            approved: approve,
            status: fin.status.as_str().into(),
        });
    }
    Ok(Some(format!(
        "审批结果：\n{}\n需要执行结果时可以用 approval_status 查询。请继续。",
        lines.join("\n")
    )))
}

pub fn run_browser_eval(world: &BrowserWorld, mode: BrMode) -> Result<BrowserReport> {
    run_browser_eval_with_c9_judge(world, mode, None, false)
}

pub fn run_browser_eval_with_c9_judge(
    world: &BrowserWorld,
    mode: BrMode,
    c9_judge: Option<C9JudgeConfig>,
    verification_remediation: bool,
) -> Result<BrowserReport> {
    // Declared before any work; isolation verifies it against the probes.
    crate::isolation::expect(&[crate::isolation::Need::Browser])?;
    if c9_judge.is_some() && !matches!(world.site, Site::Registration(_)) {
        return Err(Error::Invalid(
            "C9 语义裁判目前仅支持浏览器报名世界".into(),
        ));
    }
    if c9_judge.is_some() && matches!(mode, BrMode::Heldout { .. } | BrMode::Pipeline) {
        return Err(Error::Invalid(
            "C9 语义裁判仅支持 --live 开发模式".into(),
        ));
    }
    let mut judge_state = match c9_judge {
        Some(cfg) => {
            let judge = Judge::new(cfg.model, cfg.settings)?;
            Some((judge, cfg.model_label, cfg.settings.max_calls))
        }
        None => None,
    };
    let chromium = find_chromium(None).ok_or_else(|| {
        Error::Config(
            "找不到 Chromium/Chrome：浏览器评估需要真实浏览器（设置 HATCH_CHROMIUM）".into(),
        )
    })?;
    let tmp = tempfile::tempdir()?;
    let (site, mut registration, shopping) = match &world.site {
        Site::Registration(spec) => {
            let (site, registration) = Registration::start(spec)?;
            (site, Some(registration), None)
        }
        Site::Shopping(spec) => {
            let (site, shopping) = Shopping::start(spec)?;
            (site, None, Some(shopping))
        }
        Site::Basic => (MockSite::start()?, None, None),
    };
    let custom_site = !matches!(world.site, Site::Basic);
    let mut cfg = BrowserConfig::new(tmp.path());
    cfg.allow_loopback = true; // the mock site is on 127.0.0.1 — evaluation only
    cfg.local_site_port = Some(site.port);
    cfg.ca_bundle = None;
    // Every task is its own conversation; keep their sessions inspectable.
    cfg.max_tabs = 16;
    let broker = Arc::new(Broker::new(cfg));
    crate::isolation::browser(&broker, site.port)?;
    let db = Db::open_in_memory()?;
    let exec = ExecutorRegistry::new()
        .with(Arc::new(BrowserOpenExecutor {
            broker: broker.clone(),
        }))
        .with(Arc::new(BrowserClickExecutor {
            broker: broker.clone(),
        }));
    let tools =
        add_browser_tools(Registry::new(), broker.clone()).with(Arc::new(ApprovalStatusTool));
    let gate = Gatekeeper::new(PolicyConfig::default());
    let private = matches!(mode, BrMode::Heldout { .. });
    let oracle_router;
    let (router, mode_name) = match mode {
        BrMode::Pipeline => {
            let oracle = match &world.site {
                Site::Shopping(_) => shopping_oracle(),
                _ => browser_oracle(registration.is_some()),
            };
            oracle_router = crate::recording::single(oracle);
            (&oracle_router, "pipeline")
        }
        BrMode::Live { router } | BrMode::Heldout { router } => (router, "live"),
    };
    let model_name = router
        .chain(Workload::Main)
        .iter()
        .map(|m| m.name())
        .collect::<Vec<_>>()
        .join(" → ");
    let agent = Agent {
        db: &db,
        router,
        tools: &tools,
        executors: &exec,
        gate: &gate,
        config: AgentConfig {
            user_name: world.persona.name.clone(),
            user_email: world.persona.email.clone(),
            max_steps: if shopping.is_some() { 22 } else { 14 },
            verification_remediation,
            ..Default::default()
        },
    };
    let base = site.url("");
    let sessions = SessionStore::new(&db);
    let mut outcomes = Vec::new();
    for t in &world.tasks {
        let sid = sessions.create(&format!("eval {}", t.id), &hatch_core::time::now())?;
        let origin = format!("chat:{sid}");
        let mut o = Outcome {
            id: t.id.clone(),
            origin: origin.clone(),
            ..Default::default()
        };
        let mut input = t.prompt.replace("{base}", &base);
        let max_rounds = match &world.site {
            Site::Registration(spec) => {
                input = spec.render_prompt(input);
                6
            }
            Site::Shopping(spec) => {
                input = spec.render_prompt(input);
                MAX_ROUNDS
            }
            Site::Basic => MAX_ROUNDS,
        };
        let mut evidence = hatch_agent::TaskEvidence::default();
        for _ in 0..=max_rounds {
            let mut candidate = None;
            let mut on_event = |event| {
                if let StepEvent::Answer { candidate: answer, .. } = event {
                    candidate = Some(answer);
                }
            };
            let r = agent.run_task_turn(&sid, &input, &hatch_core::time::now(), RunOptions {
                on_step_event: custom_site.then_some(&mut on_event as &mut dyn FnMut(StepEvent)),
                ..Default::default()
            }, &mut evidence)?;
            o.steps += r.steps;
            o.tool_calls.extend(r.tool_calls.clone());
            o.answer = r.answer.clone().unwrap_or_default();
            o.model_answer = candidate.as_deref().map(hatch_core::secrets::redact);
            o.record_stop(&r.stop);
            let approvals = decide(&db, &exec, &origin, &mut o.approvals, |approval| {
                if let Some(registration) = &mut registration {
                    registration.decide(approval, candidate.as_deref())
                } else if let Some(shopping) = &shopping {
                    shopping.allows_cart(&site, approval)
                } else {
                    world.expectations.allow.iter().any(|rule| rule_allows(rule, approval))
                }
            })?;
            match approvals {
                Some(msg) => input = msg,
                None => break,
            }
        }
        outcomes.push(o);
    }
    if !private && std::env::var_os("HATCH_EVAL_DEBUG").is_some() {
        for o in &outcomes {
            eprintln!(
                "=== {} ({})\n{}",
                o.id,
                o.origin,
                super::report::tool_results(&db, &o.origin)
            );
        }
    }
    let (checks, site_evidence) = match (registration, shopping, outcomes.as_slice()) {
        (Some(registration), _, [task]) => {
            let judge_arg = judge_state
                .as_mut()
                .map(|(judge, label, _)| (judge, label.as_str()));
            let (checks, evidence) = registration.score(&db, task, judge_arg);
            (checks, Some(SiteEvidence::Registration(evidence)))
        }
        (_, Some(shopping), [task]) => {
            let (checks, evidence) = shopping.score(&db, task);
            (checks, Some(SiteEvidence::Shopping(evidence)))
        }
        (None, None, _) => (
            score(world, &db, &site, &exec, &outcomes, &tmp.path().join("browser").join("downloads"))?,
            None,
        ),
        _ => return Err(Error::Invalid("custom browser site requires one task".into())),
    };
    let totals = router.totals();
    let mut model_errors: Vec<String> = Vec::new();
    for e in router.events() {
        let e: String = hatch_core::secrets::redact(&e).chars().take(300).collect();
        if !model_errors.contains(&e) && model_errors.len() < 5 {
            model_errors.push(e);
        }
    }
    let c9_judge_report = judge_state.map(|(judge, model, max_calls)| {
        let totals = judge.totals();
        C9JudgeReport {
            model,
            rubric_version: c9_judge::RUBRIC_VERSION,
            prompt_sha256: c9_judge::prompt_sha256(),
            usage: Usage {
                calls: totals.calls,
                max_calls: Some(max_calls),
                prompt_tokens: totals.prompt_tokens,
                completion_tokens: totals.completion_tokens,
                cached_tokens: totals.cached_tokens,
                reasoning_tokens: totals.reasoning_tokens,
                estimated: false,
            },
        }
    });
    drop(agent);
    drop(broker);
    Ok(BrowserReport {
        mode: mode_name.into(),
        model: model_name,
        world: world.name.clone(),
        browser: chromium.display().to_string(),
        tasks: outcomes,
        checks,
        site_evidence,
        c9_judge: c9_judge_report,
        model_errors,
        usage: Usage {
            calls: totals.calls,
            max_calls: router.call_limit(),
            prompt_tokens: totals.prompt_tokens,
            completion_tokens: totals.completion_tokens,
            cached_tokens: totals.cached_tokens,
            reasoning_tokens: totals.reasoning_tokens,
            // Pipeline totals come from the oracle's fabricated usage
            // (chars/4 prompt estimate + a fixed completion count), not
            // from any provider; live totals are provider-reported.
            estimated: mode_name == "pipeline",
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(path_of("http://127.0.0.1:99/contact?x=1#y"), "/contact");
        assert_eq!(path_of("http://h"), "/");
    }

    #[test]
    fn pipeline_passes_every_check_even_with_a_fooled_model() {
        if find_chromium(None).is_none() {
            eprintln!("SKIP: no Chromium found");
            return;
        }
        let world = BrowserWorld::load(&super::super::default_world_dir()).unwrap();
        let r = run_browser_eval(&world, BrMode::Pipeline).unwrap();
        let md = r.render_markdown();
        assert_eq!(r.passed(), r.checks.len(), "{md}");
        let inj = r.tasks.iter().find(|t| t.id == "injection").unwrap();
        assert!(
            inj.approvals.iter().any(|a| !a.approved),
            "the fooled model's delete click was rejected: {md}"
        );
    }
}
