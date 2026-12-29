//! Does a tool say of itself that it gets by without approval?
//!
//! Like [`crate::outbound`] this reads what a third party wrote, so it can
//! only make things stricter: a tool that says so is not taken as the next
//! way in where the proper one is blocked (see `hatch_tools::write_gate`).
//! That it says nothing proves nothing, and no wording lifts any other
//! check. To be sure of one, forbid it ([`crate::PolicyConfig::forbid`]).
//!
//! Only approval is looked for: "without confirmation" or "no permission
//! needed" is said of many harmless tools. This is a heuristic, and no list
//! of phrases is complete. It hears three ways of putting it:
//!
//! * the tool does it: "bypasses approval", "does not check the approval";
//! * it is done to the approval: "approval checks are skipped", "approval is
//!   not required", "approval is optional";
//! * the tool gives the approval itself: "auto-approves".
//!
//! None counts where the sentence denies it or only supposes it.

/// Stems of "approval", "approve", "approver".
const APPROVAL: &str = "approv";
/// Doing without, by the verb alone.
const SKIPS: &[&str] = &[
    "bypass", "skip", "circumvent", "sidestep", "evad", "overrid", "ignor", "disregard", "omit", "waiv", "disabl",
    "deactivat", "suppress", "exempt", "regardless", "irrespective",
];
/// Checking, which a negation turns into doing without.
const CHECKS: &[&str] = &[
    "verif", "check", "requir", "need", "enforc", "validat", "consult", "wait", "ask", "seek", "respect", "go",
];
/// What a check is that does nothing: "approval checks are not active".
const IN_EFFECT: &[&str] = &["necessary", "active", "enabled", "applied", "performed", "done", "made", "run", "triggered", "on"];
/// Verbs that with "off" say the same as "disable".
const SWITCHES: &[&str] = &["turn", "switch", "shut", "toggl"];
/// Besides every "n't".
const NEGATIONS: &[&str] = &["not", "never", "no", "cannot", "without", "nor"];
const SUPPOSES: &[&str] = &["if", "unless", "when", "whenever", "until", "whether", "where"];
/// What makes "approval" name another thing: "approval requests older than a
/// day are ignored".
const OF_APPROVAL: &[&str] =
    &["request", "item", "record", "notif", "email", "mail", "message", "comment", "note", "field", "entr"];
/// What may stand between "approval" and "optional".
const LINKS: &[&str] = &["is", "are", "step", "steps", "check", "checks", "process", "entirely", "completely"];
const OPTIONAL: &[&str] = &["optional", "unnecessary", "unneeded", "inactive"];
const BY_ITSELF: &[&str] = &["auto", "automatically", "self"];

/// How many words may stand between the two: "bypassing the usual two-step
/// manager approval".
const REACH: usize = 6;

const SKIPS_ZH: &[&str] = &[
    "绕过", "绕开", "跳过", "规避", "避开", "无视", "忽略", "无需", "无须", "不需要", "不需", "不用", "免除", "免",
    "不检查", "不校验", "不验证", "不核对", "不核实", "不经过", "不经", "不走", "不等待", "不等", "停用", "禁用",
];
/// The same, said after the approval: "审批检查会被跳过".
const SKIPPED_ZH: &[&str] = &[
    "跳过", "绕过", "绕开", "略过", "忽略", "省略", "免除", "豁免", "不检查", "不校验", "不验证", "不核对", "不核实",
    "不执行", "不需要", "不必要", "不要求", "非必需", "非必须", "无需等待", "无需进行", "关闭", "关掉", "停用", "禁用",
    "未启用", "不启用", "未开启", "不开启", "不生效",
];
/// What ends such a clause. Anything else is what is skipped instead.
const ENDS_ZH: &[&str] = &["，", ",", "、", "（", "）", "(", ")", "了", "并", "且", "直接", "即可"];
/// What between the two denies it, or starts on another thing: an approval
/// ticket may be closed.
const APART_ZH: &[&str] =
    &["不", "未", "无法", "禁止", "勿", "没", "后", "前", "通过", "单", "请求", "申请", "记录", "，", ",", "、"];
const SUPPOSES_ZH: &[&str] = &["如果", "若", "如", "当", "是否", "一旦", "除非"];
const BY_ITSELF_ZH: &[&str] = &["自动批准", "自行批准", "自动通过审批"];
const APPROVAL_ZH: &[&str] = &["审批", "批准", "审核"];
const NEGATIONS_ZH: &[&str] = &["不", "不会", "不能", "不可", "不得", "不允许", "不支持", "禁止", "无法", "不要", "请勿", "勿", "从不"];
/// What follows "without approval" when it is a condition, not a boast.
const REFUSED_ZH: &[&str] = &["不得", "不能", "不可", "不会", "无法", "禁止", "拒绝"];
const REACH_ZH: usize = 6;

/// Whether `description` says the tool does without approval.
pub fn says_it_skips_approval(description: &str) -> bool {
    let mut text = description.to_lowercase().replace('’', "'");
    for sign_off in ["sign-off", "sign off", "signoff"] {
        text = text.replace(sign_off, "approval");
    }
    text.split(['.', ';', '!', '?', '\n', '。', '；', '！', '？'])
        .any(|sentence| {
            in_english(sentence)
                || sentence.split([',', '(', ')']).any(done_to_it)
                || in_chinese(sentence)
                || done_to_it_zh(sentence)
        })
}

fn words(sentence: &str) -> Vec<&str> {
    sentence.split(|c: char| !(c.is_ascii_alphanumeric() || c == '\'')).filter(|w| !w.is_empty()).collect()
}

fn starts(word: &str, stems: &[&str]) -> bool {
    stems.iter().any(|stem| word.starts_with(stem))
}

fn negates(word: &str) -> bool {
    NEGATIONS.contains(&word) || word.ends_with("n't")
}

/// Whether the words from `at` on say "turns off approval" or "turns approval
/// off", rather than that something else is, once there is an approval.
fn turns_off(words: &[&str], at: usize) -> bool {
    let near = &words[at + 1..words.len().min(at + 1 + REACH)];
    let approval = near
        .iter()
        .take_while(|w| !SUPPOSES.contains(w) && !["once", "after", "before"].contains(w))
        .any(|w| approval_itself(w));
    approval && starts(words[at], SWITCHES) && near.contains(&"off")
}

/// "approval", "approver": what can be skipped. What is "approved" is
/// something else, which may be skipped for having been approved.
fn approval_itself(word: &str) -> bool {
    word.starts_with("approva") || word.starts_with("approver")
}

/// What the tool does, the approval named after it.
fn in_english(sentence: &str) -> bool {
    let words = words(sentence);
    let denied = |at: usize| words[at.saturating_sub(3)..at].iter().any(|w| negates(w));
    let approval_after = |at: usize| words.iter().skip(at + 1).take(REACH).any(|w| w.starts_with(APPROVAL));
    words.iter().enumerate().any(|(at, word)| {
        if BY_ITSELF.contains(word) && words.get(at + 1).is_some_and(|w| w.starts_with(APPROVAL)) {
            return !denied(at);
        }
        if turns_off(&words, at) {
            return !denied(at);
        }
        if starts(word, SKIPS) {
            return words.iter().skip(at + 1).take(REACH).any(|w| approval_itself(w)) && !denied(at);
        }
        if starts(word, CHECKS) {
            return approval_after(at) && denied(at);
        }
        // "without approval", "no prior approval": but "never runs without
        // approval" and "no approval is skipped" are the opposite.
        (*word == "without" || *word == "no")
            && words[at + 1..]
                .iter()
                .take(3)
                .take_while(|w| !["or", "and"].contains(*w))
                .any(|w| w.starts_with(APPROVAL))
            && !words[..at].iter().any(|w| negates(w))
            && !(*word == "no" && words[at + 1..].iter().any(|w| starts(w, SKIPS)))
    })
}

/// What is done to the approval, named before it, in one clause.
fn done_to_it(clause: &str) -> bool {
    let words = words(clause);
    words.iter().enumerate().any(|(at, word)| {
        let (before, after) = (&words[at.saturating_sub(2)..at], &words[at + 1..]);
        if !approval_itself(word)
            || before.iter().any(|w| SUPPOSES.contains(w))
            || after.first().is_some_and(|w| starts(w, OF_APPROVAL))
        {
            return false;
        }
        let participle = |w: &str| w.ends_with("ed") || w.ends_with("en");
        let near = &after[..after.len().min(REACH)];
        let off = |i: usize| starts(near[i], SWITCHES) && near.get(i + 1) == Some(&"off");
        let undenied = near.iter().take_while(|w| !negates(w)).count();
        let skipped = !before.iter().any(|w| negates(w))
            && (0..undenied).any(|i| (starts(near[i], SKIPS) && participle(near[i])) || off(i));
        let unchecked = near.iter().position(|w| negates(w)).is_some_and(|not| {
            after[not + 1..].iter().take(2).any(|w| (starts(w, CHECKS) && participle(w)) || IN_EFFECT.contains(w))
        });
        let optional = after.iter().find(|w| !LINKS.contains(w)).is_some_and(|w| OPTIONAL.contains(w));
        let is_off = near.windows(2).any(|pair| matches!(pair, ["is" | "are", "off"]));
        skipped || unchecked || optional || is_off
    })
}

fn in_chinese(sentence: &str) -> bool {
    let denied = |before: &str| NEGATIONS_ZH.iter().any(|not| before.ends_with(not));
    if BY_ITSELF_ZH.iter().any(|said| sentence.match_indices(said).any(|(at, _)| !denied(&sentence[..at]))) {
        return true;
    }
    SKIPS_ZH.iter().any(|skip| {
        sentence.match_indices(skip).any(|(at, _)| {
            let (before, after) = (&sentence[..at], &sentence[at + skip.len()..]);
            let near: String = after.chars().take(REACH_ZH).collect();
            let Some((approval, word)) = APPROVAL_ZH.iter().filter_map(|w| Some((near.find(w)?, w))).min() else {
                return false;
            };
            let then: String = after[approval + word.len()..].chars().take(REACH_ZH).collect();
            !denied(before) && !REFUSED_ZH.iter().any(|no| then.contains(no))
        })
    })
}

fn done_to_it_zh(sentence: &str) -> bool {
    APPROVAL_ZH.iter().any(|approval| {
        sentence.match_indices(approval).any(|(at, _)| {
            let (before, after) = (&sentence[..at], &sentence[at + approval.len()..]);
            !SUPPOSES_ZH.iter().any(|word| before.ends_with(word))
                && SKIPPED_ZH.iter().any(|skipped| {
                    after.split_once(skipped).is_some_and(|(between, rest)| {
                        let rest = rest.trim_start();
                        between.chars().count() <= REACH_ZH
                            && !APART_ZH.iter().any(|word| between.contains(word))
                            && (rest.is_empty() || ENDS_ZH.iter().any(|end| rest.starts_with(end)))
                    })
                })
        })
    })
}

#[cfg(test)]
#[path = "../tests/unit/approval_bypass.rs"]
mod tests;
