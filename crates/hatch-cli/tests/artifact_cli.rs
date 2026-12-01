//! CLI end-to-end for artifact quota and shares: build, quota,
//! share (approval) → approve (token minted once) → shares →
//! revoke → delete, plus a quota refusal. The HTTP serving of the
//! share link itself is covered by the in-process API tests.

use std::path::PathBuf;
use std::process::{Command, Output};

/// Locate the `hatch` binary (same pattern as api_server_e2e.rs).
fn hatch_bin() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_hatch") {
        return p.into();
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let plain = manifest.join("../target/debug/hatch");
    if plain.is_file() {
        return plain;
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let ok = Command::new(&cargo)
        .args(["build", "-p", "hatch-cli", "--bin", "hatch"])
        .current_dir(manifest.parent().unwrap())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok && plain.is_file(), "could not build hatch binary");
    plain
}

fn run(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(hatch_bin())
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "command failed: {s}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    s
}

/// Extract an id (`art_` / `apr_` / `shr_` + 16 hex = 20 chars) from
/// command output, ignoring trailing punctuation.
fn take_id(out: &str, prefix: &str) -> String {
    let start = out
        .find(prefix)
        .unwrap_or_else(|| panic!("{prefix} not found in output: {out}"));
    out[start..start + prefix.len() + 16].to_string()
}

#[test]
fn artifact_quota_shares_revoke_delete() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    // Build one artifact, check quota shows it.
    let out = stdout(&run(
        home,
        &["artifact", "build", "周报", "--content", "# 第一周"],
    ));
    let id = take_id(&out, "art_");
    let out = stdout(&run(home, &["artifact", "quota"]));
    assert!(out.contains("总数：1 / 200"), "{out}");
    assert!(out.contains("总字节："), "{out}");
    // Share submits an approval; approving it mints the token once.
    let out = stdout(&run(home, &["artifact", "share", &id]));
    let approval = take_id(&out, "apr_");
    let out = stdout(&run(home, &["approvals", "approve", &approval]));
    let token = out
        .split("/v1/shared/")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .expect("share link with token in approve output: {out}")
        .to_string();
    assert!(token.starts_with("hatch_art_"), "{token}");
    // Shares lists the share (id + status, never the token).
    let out = stdout(&run(home, &["artifact", "shares"]));
    assert!(out.contains(&id), "{out}");
    assert!(out.contains("有效"), "{out}");
    assert!(
        !out.contains(&token),
        "token must never appear in the shares list"
    );
    let share_id = take_id(&out, "shr_");
    // Revoke by share id; a second revoke of the same id fails.
    let out = stdout(&run(home, &["artifact", "revoke", &share_id]));
    assert!(out.contains("已撤销分享"), "{out}");
    let out = run(home, &["artifact", "revoke", &share_id]);
    assert!(!out.status.success(), "revoking twice must fail");
    // The artifact is unshared again, so it cannot deliver.
    let out = run(home, &["artifact", "deliver", &id]);
    assert!(!out.status.success(), "revoked artifact must not deliver");
    // Delete removes the artifact.
    let out = stdout(&run(home, &["artifact", "delete", &id]));
    assert!(out.contains("已删除 artifact"), "{out}");
    let out = run(home, &["artifact", "show", &id]);
    assert!(!out.status.success(), "deleted artifact is gone");
}

#[test]
fn artifact_quota_refusal_over_cli() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    std::fs::write(home.join("config.toml"), "[artifacts]\nmax_artifacts = 1\n").unwrap();
    let out = stdout(&run(home, &["artifact", "build", "一", "--content", "x"]));
    assert!(out.contains("已创建 artifact"), "{out}");
    let out = run(home, &["artifact", "build", "二", "--content", "y"]);
    assert!(
        !out.status.success(),
        "second artifact must break the count limit"
    );
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("1/1"), "refusal names usage and cap: {err}");
    // Only the first artifact exists: the refusal wrote nothing.
    let out = stdout(&run(home, &["artifact", "list"]));
    assert_eq!(out.lines().count(), 1, "{out}");
}

#[test]
fn artifact_build_keeps_full_page_body_after_sanitizing_head() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let body = r##"<h1>调研简报</h1><p><a href="#summary">摘要</a></p><h2>结论</h2>"##;
    let page = format!(
        r#"<!doctype html><html lang="zh"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><link rel="stylesheet" href="theme.css"><title>调研简报</title><style>body {{ color: black; }}</style></head><body>{body}</body></html>"#
    );
    std::fs::write(workspace.path().join("survey.html"), page).unwrap();

    let output = stdout(&run(
        home.path(),
        &[
            "artifact", "build", "调研简报", "--kind", "html", "--workspace",
            workspace.path().to_str().unwrap(), "--from", "survey.html",
        ],
    ));
    let id = take_id(&output, "art_");
    let version = home.path().join("artifacts").join(id).join("v1/content.html");
    assert_eq!(std::fs::read_to_string(version).unwrap(), body);
}

#[test]
fn ask_truncation_exits_nonzero_without_dispatching_partial_batch() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let gateway = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", gateway.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = gateway.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut header = String::new();
        let mut length = 0;
        loop {
            header.clear();
            if reader.read_line(&mut header).unwrap() == 0 || header.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = header.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let response = serde_json::json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [
                {"type": "function_call", "call_id": "partial", "name": "fs_write", "arguments": "{\"path\":\"survey.html\",\"content\":\"<html>"},
                {"type": "function_call", "call_id": "complete", "name": "fs_write", "arguments": "{\"path\":\"other.html\",\"content\":\"other\"}"}
            ],
            "usage": {"output_tokens": 4000}
        }).to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        request
    });

    let result = Command::new(hatch_bin())
        .arg("--home").arg(home.path())
        .args(["ask", "--max-calls", "1", "--max-tokens", "4000", "--workspace"])
        .arg(workspace.path())
        .arg("Generate survey.html.")
        .env("NO_PROXY", "127.0.0.1")
        .env("HATCH_LLM_BASE_URL", endpoint)
        .env("HATCH_LLM_MODEL", "artifact-probe")
        .env("HATCH_LLM_API_KEY", "fixture-key")
        .env("HATCH_LLM_PROVIDER", "openai_responses")
        .output().unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("模型输出被截断"));
    assert_eq!(server.join().unwrap()["max_output_tokens"], 4000);
    assert!(!workspace.path().join("survey.html").exists());
    assert!(!workspace.path().join("other.html").exists());
    let approvals = stdout(&run(home.path(), &["approvals", "list"]));
    assert!(!approvals.contains("apr_"), "{approvals}");
}
