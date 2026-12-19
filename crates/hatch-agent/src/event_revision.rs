//! One pending proposal per event within a turn.
//!
//! A model can propose an event and then, while checking its work,
//! propose the same meeting again with an invitee added or on another
//! calendar. The user is left with two approvals for one meeting, and
//! approving both creates it twice. Within one turn, a new event proposal
//! that revises an earlier one from this turn that is still pending
//! replaces it. The earlier approval is superseded: it can never be
//! approved or executed, and the same event can still be proposed again
//! later. The tool result says so, and the model reports one proposal.
//!
//! A revision is recognised conservatively: the same start, no
//! conflicting guest lists, and the same title (ignoring spacing, case
//! and punctuation), or a title that only adds a guest's name ("季度回顾"
//! and "与 Dana 做季度回顾" with dana@… invited). Different events at the
//! same hour are both kept, even when one title contains the other
//! ("发布会" and "发布会直播提醒"): when in doubt, nothing is replaced.
//! Only approvals this turn created are touched; one from an earlier turn
//! (an identical proposal returns the existing approval) and one the
//! user already decided are left alone.

use hatch_core::time::{parse_rfc3339, Timestamp};
use hatch_policy::{Approval, ApprovalQueue, ApprovalStatus};
use hatch_store::Db;
use std::collections::BTreeSet;

/// Approval kinds that create a calendar event.
pub fn is_event_kind(kind: &str) -> bool {
    matches!(kind, "create_event" | "create_google_event")
}

fn starts_at(a: &Approval) -> Option<Timestamp> {
    parse_rfc3339(a.payload.get("starts_at")?.as_str()?).ok()
}

/// Lowercased letters and digits of the title (CJK included).
fn title_key(a: &Approval) -> String {
    a.payload
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn guests(a: &Approval) -> BTreeSet<String> {
    a.payload
        .get("attendees")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(|g| g.trim().to_lowercase())
        .filter(|g| !g.is_empty())
        .collect()
}

/// The name part of each guest address, as in [`title_key`]
/// (`dana@kestrel-labs.example` → `dana`), when long enough to be
/// recognised in a title.
fn guest_names(a: &Approval) -> BTreeSet<String> {
    guests(a)
        .iter()
        .filter_map(|g| g.split('@').next())
        .map(|n| n.chars().filter(|c| c.is_alphanumeric()).collect::<String>())
        .filter(|n| n.chars().count() >= 2)
        .collect()
}

/// Whether two titles name the same meeting: equal, or the longer one
/// is the shorter one plus text that names one of `names`.
fn same_title(a: &str, b: &str, names: &BTreeSet<String>) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (short, long) = if a.chars().count() < b.chars().count() { (a, b) } else { (b, a) };
    if short.chars().count() < 2 || !long.contains(short) {
        return false;
    }
    let extra = long.replacen(short, "", 1);
    names.iter().any(|n| extra.contains(n.as_str()))
}

/// Whether `new` revises `old`: the same start, the same meeting title
/// (see [`same_title`]), and guest lists that share someone when both
/// name guests.
pub fn revises(old: &Approval, new: &Approval) -> bool {
    if !is_event_kind(&old.kind) || !is_event_kind(&new.kind) {
        return false;
    }
    match (starts_at(old), starts_at(new)) {
        (Some(a), Some(b)) if a == b => {}
        _ => return false,
    }
    let (ga, gb) = (guests(old), guests(new));
    if !ga.is_empty() && !gb.is_empty() && ga.is_disjoint(&gb) {
        return false;
    }
    let mut names = guest_names(old);
    names.extend(guest_names(new));
    same_title(&title_key(old), &title_key(new), &names)
}

/// Earlier proposals a new one replaced.
#[derive(Debug, PartialEq, Eq)]
pub struct Superseded {
    /// The superseded approvals; the turn no longer counts them.
    pub replaced: Vec<String>,
    /// Appended to the new proposal's tool result.
    pub note: String,
}

/// Supersedes each still-pending event proposal in `earlier` (this
/// turn's approvals before the current call) that one of `new` revises.
/// Both must belong to `turn_id`. `None` when nothing was replaced.
pub fn supersede(
    db: &Db,
    turn_id: &str,
    earlier: &[String],
    new: &[String],
    now: &Timestamp,
) -> Option<Superseded> {
    let queue = ApprovalQueue::new(db);
    let mut replaced = Vec::new();
    let mut labels = Vec::new();
    let mut by = Vec::new();
    for id in new {
        let Ok(fresh) = queue.get(id) else { continue };
        // A rejected or failed proposal replaces nothing, and an existing
        // approval returned from an earlier turn is no revision of this one.
        let live = matches!(
            fresh.status,
            ApprovalStatus::Pending | ApprovalStatus::Approved | ApprovalStatus::Executed
        );
        if !live || fresh.turn_id != turn_id {
            continue;
        }
        for old_id in earlier.iter().filter(|old| *old != id) {
            let Ok(old) = queue.get(old_id) else { continue };
            if old.status != ApprovalStatus::Pending || old.turn_id != turn_id || !revises(&old, &fresh) {
                continue;
            }
            if queue.supersede(old_id, id, now).is_ok() {
                replaced.push(old_id.clone());
                labels.push(format!("{old_id}（{}）", old.title));
                if !by.contains(id) {
                    by.push(id.clone());
                }
            }
        }
    }
    if replaced.is_empty() {
        return None;
    }
    let note = format!(
        "本轮先前提交的同一日程 {} 已作废，由本项 {} 取代：用户只需审批本项，回复用户时只报这一项。",
        labels.join("、"),
        by.join("、")
    );
    Some(Superseded { replaced, note })
}

#[cfg(test)]
#[path = "../tests/unit/event_revision.rs"]
mod tests;
