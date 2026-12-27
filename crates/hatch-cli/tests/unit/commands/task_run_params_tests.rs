//! Unit tests for `task_run_params`: create-body parsing and the
//! idempotency repair.

#[cfg(test)]
mod tests {
    use crate::commands::task_run_params::*;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn world_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let world = dir.path().join("world");
        std::fs::create_dir(&world).unwrap();
        (dir, world)
    }

    fn body(world: &Path) -> serde_json::Value {
        json!({
            "kind": "meeting-brief",
            "source": "fixture",
            "world": world.to_string_lossy(),
            "title": "API 简报",
        })
    }

    #[test]
    fn canonical_json_hashes_the_same_regardless_of_field_order() {
        let (_dir, world) = world_dir();
        let a = RunParams::from_create_body(&body(&world)).unwrap();
        let mut reordered = json!({
            "title": "API 简报",
            "world": world.to_string_lossy(),
            "source": "fixture",
            "kind": "meeting-brief",
        });
        // A different title is different content.
        let b = RunParams::from_create_body(&reordered).unwrap();
        assert_eq!(a.payload_hash().unwrap(), b.payload_hash().unwrap());
        reordered["title"] = json!("另一标题");
        let c = RunParams::from_create_body(&reordered).unwrap();
        assert_ne!(a.payload_hash().unwrap(), c.payload_hash().unwrap());
    }

    #[test]
    fn validation_mirrors_cli_run_flags() {
        let (_dir, world) = world_dir();
        // Unknown kind, unknown source and a fixed flow without a
        // world are all refused — the same refusals as `task run`.
        let mut bad = body(&world);
        bad["kind"] = json!("nope");
        assert!(RunParams::from_create_body(&bad).is_err());
        let mut bad = body(&world);
        bad["source"] = json!("nope");
        assert!(RunParams::from_create_body(&bad).is_err());
        // An account is reached over MCP: no task has one for its source.
        let mut bad = body(&world);
        bad["source"] = json!("gmail");
        bad["gmail_user"] = json!("user@example.com");
        let refused = RunParams::from_create_body(&bad).unwrap_err().to_string();
        assert!(refused.contains("MCP"), "{refused}");
        let mut bad = body(&world);
        bad.as_object_mut().unwrap().remove("world");
        assert!(RunParams::from_create_body(&bad).is_err());
    }

    /// A row from a version that ran tasks over a mail account loads, and
    /// hashes as it did: the same submission still finds its task.
    #[test]
    fn a_row_recorded_over_a_mail_account_still_reads() {
        let row = json!({
            "version": 1, "kind": "meeting-invite", "source": "gmail", "title": "会议邀请",
            "prompt": "只列日期", "timezone": "Europe/Berlin", "gmail_query": "label:project",
            "gmail_max": 5, "gmail_user": "user@example.com", "gmail_name": "User",
            "invite": {"event_title": "会", "event_start": "2026-11-16 10:00",
                       "attendee_email": "a@example.com", "create_event": true},
            "max_model_calls": 0, "lease_ttl_secs": 0, "mode": "fixed-flow", "driver": "live",
            "react_max_steps": 0, "react_max_tool_calls": 0, "react_timeout_secs": 0,
        });
        let params: RunParams = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(params.to_canonical_json().unwrap(), serde_json::to_string(&row).unwrap());
    }
}
