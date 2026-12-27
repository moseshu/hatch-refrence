//! What a tool call that went wrong is reported as: not run, failed, or
//! unknown. Only a call that certainly never left, or that the server
//! answered with an error, may be called something other than unknown.

use hatch_core::{Error, Result};
use hatch_mcp::{Client, HttpClient, McpServerConfig};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

fn verdict(result: &Result<Value>) -> &'static str {
    match result {
        Ok(_) => "ran",
        Err(Error::NotAttempted { .. }) => "not run",
        Err(Error::UnknownOutcome(_)) => "unknown",
        Err(_) => "failed",
    }
}

/// Answers `initialize`, then treats tool calls as its argument says.
const SERVER: &str = r#"
import json, sys, time
mode = sys.argv[1]
calls = 0
def say(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)
def done(request, text):
    say({"id": request["id"], "result": {"content": [{"type": "text", "text": text}]}})
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        if mode == "gone":
            sys.exit(0)
        continue
    if request["method"] == "initialize":
        say({"id": request["id"], "result": {"protocolVersion": "2024-11-05"}})
        continue
    calls += 1
    if mode == "exit":
        sys.exit(0)
    elif mode == "garbage":
        print("Traceback (most recent call last)", flush=True)
    elif mode == "other_id":
        say({"id": request["id"] + 7, "result": {}})
    elif mode == "no_result":
        say({"id": request["id"]})
    elif mode == "empty_result":
        say({"id": request["id"], "result": {}})
    elif mode == "refuse":
        say({"id": request["id"], "error": {"code": -32602, "message": "no"}})
    elif mode == "no_id":
        say({"id": None, "error": {"code": -32600, "message": "no"}})
    elif mode == "late":
        if calls == 1:
            time.sleep(3)
        say({"method": "notifications/progress", "params": {}})
        done(request, str(calls))
"#;

fn stdio(mode: &str) -> Client {
    let config = McpServerConfig {
        name: "lab".into(),
        command: "python3".into(),
        args: ["-I", "-S", "-c", SERVER, mode].map(str::to_string).to_vec(),
        timeout_secs: 2,
        ..Default::default()
    };
    Client::connect(&config, &HashMap::new(), None).unwrap()
}

#[test]
fn a_call_to_a_process_says_what_is_known_about_it() {
    for (mode, expected) in [
        ("exit", "unknown"),
        ("silent", "unknown"),
        ("garbage", "unknown"),
        ("other_id", "unknown"),
        ("no_result", "unknown"),
        ("empty_result", "unknown"),
        ("no_id", "unknown"),
        ("refuse", "failed"),
    ] {
        let result = stdio(mode).call_tool("write", json!({}));
        assert_eq!(verdict(&result), expected, "{mode}: {result:?}");
    }
    let mut gone = stdio("gone");
    std::thread::sleep(Duration::from_secs(1));
    let result = gone.call_tool("write", json!({}));
    assert_eq!(verdict(&result), "not run", "{result:?}");
}

/// A reply that comes after its call was given up is not the answer to the
/// next one.
#[test]
fn a_late_reply_is_not_taken_for_the_next_one() {
    let mut client = stdio("late");
    assert_eq!(verdict(&client.call_tool("write", json!({}))), "unknown");
    let second = client.call_tool("write", json!({})).unwrap();
    assert_eq!(second["content"][0]["text"], "2");
}

fn http_reply(status: &str, kind: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn answer(mut stream: TcpStream, reply: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(n) = line.strip_prefix("content-length:") {
            length = n.trim().parse().unwrap();
        }
    }
    reader.read_exact(&mut vec![0; length]).unwrap();
    stream.write_all(reply.as_bytes()).unwrap();
}

/// Connect to a server that answers the call with `reply`, or that is gone by
/// then, and call it.
fn over_http(reply: Option<String>) -> Result<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let hello = json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2024-11-05"}}).to_string();
    let replies: Vec<String> = [Some(http_reply("200 OK", "application/json", &hello)), reply].into_iter().flatten().collect();
    let gone = replies.len() == 1;
    let server = std::thread::spawn(move || {
        for reply in replies {
            answer(listener.accept().unwrap().0, &reply);
        }
    });
    let config =
        McpServerConfig { name: "lab".into(), transport: "http".into(), url, timeout_secs: 5, ..Default::default() };
    let mut client = HttpClient::connect(&config, &HashMap::new(), None).unwrap();
    if gone {
        server.join().unwrap();
        return client.call_tool("write", json!({}));
    }
    let result = client.call_tool("write", json!({}));
    server.join().unwrap();
    result
}

#[test]
fn a_call_over_http_says_what_is_known_about_it() {
    let rpc = |body: Value| http_reply("200 OK", "application/json", &body.to_string());
    let done = json!({"jsonrpc": "2.0", "id": 2, "result": {"content": []}});
    let cut = rpc(done.clone());
    let cases = [
        ("answered", Some(rpc(done)), "ran"),
        ("refused", Some(rpc(json!({"id": 2, "error": {"code": -32602, "message": "no"}}))), "failed"),
        ("turned away", Some(http_reply("403 Forbidden", "text/plain", "")), "failed"),
        ("server gone", None, "not run"),
        ("closed without a reply", Some(String::new()), "unknown"),
        ("cut off", Some(cut[..cut.len() - 5].to_string()), "unknown"),
        ("proxy gave up", Some(http_reply("504 Gateway Timeout", "text/plain", "")), "unknown"),
        ("not JSON", Some(http_reply("200 OK", "application/json", "<html>")), "unknown"),
        ("another id", Some(rpc(json!({"id": 9, "result": {}}))), "unknown"),
        ("stream without a reply", Some(http_reply("200 OK", "text/event-stream", ": ping\n\n")), "unknown"),
    ];
    for (name, reply, expected) in cases {
        let result = over_http(reply);
        assert_eq!(verdict(&result), expected, "{name}: {result:?}");
    }
}

/// Only a complete tool result says that the call ran.
#[test]
fn a_damaged_result_says_nothing_about_the_call() {
    let text = json!({"type": "text", "text": "done"});
    for (result, expected) in [
        (json!({}), "unknown"),
        (json!([]), "unknown"),
        (json!("done"), "unknown"),
        (json!({"isError": false}), "unknown"),
        (json!({"structuredContent": {"id": 1}}), "unknown"),
        (json!({"content": null}), "unknown"),
        (json!({"content": "done"}), "unknown"),
        (json!({"content": ["done"]}), "unknown"),
        (json!({"content": [text, {}]}), "unknown"),
        (json!({"content": [{"type": "text"}]}), "unknown"),
        (json!({"content": [{"type": "text", "text": 123}]}), "unknown"),
        (json!({"content": [text, {"type": "text", "text": null}]}), "unknown"),
        (json!({"content": [{"type": "image"}]}), "unknown"),
        (json!({"content": [{"type": "image", "data": "aGk="}]}), "unknown"),
        (json!({"content": [{"type": "audio", "mimeType": "audio/wav"}]}), "unknown"),
        (json!({"content": [{"type": "resource_link", "uri": "lab://1"}]}), "unknown"),
        (json!({"content": [{"type": "resource"}]}), "unknown"),
        (json!({"content": [{"type": "resource", "resource": {"uri": "lab://1"}}]}), "unknown"),
        (json!({"content": [{"type": "resource", "resource": {"text": "hi"}}]}), "unknown"),
        (json!({"content": [{"type": "txet", "text": "done"}]}), "unknown"),
        (json!({"content": [{"type": "text"}], "isError": true}), "unknown"),
        (json!({"content": [text], "isError": "false"}), "unknown"),
        (json!({"content": [text], "structuredContent": "done"}), "unknown"),
        (json!({"content": [text]}), "ran"),
        (json!({"content": [text], "isError": true}), "ran"),
        (json!({"content": [{"type": "image", "data": "aGk=", "mimeType": "image/png"}]}), "ran"),
        (json!({"content": [{"type": "audio", "data": "aGk=", "mimeType": "audio/wav"}]}), "ran"),
        (json!({"content": [{"type": "resource_link", "uri": "lab://1", "name": "one"}]}), "ran"),
        (json!({"content": [{"type": "resource", "resource": {"uri": "lab://1", "text": "hi"}}]}), "ran"),
        (json!({"content": [{"type": "resource", "resource": {"uri": "lab://1", "blob": "aGk="}}]}), "ran"),
        (json!({"content": [], "isError": false, "structuredContent": {"id": 1}}), "ran"),
        (json!({"content": [], "structuredContent": {"id": 1}}), "ran"),
        // Left out is fine; there but null is not.
        (json!({"content": [], "isError": null}), "unknown"),
        (json!({"content": [], "isError": null, "structuredContent": {"outcome": "unknown"}}), "unknown"),
        (json!({"content": [text], "structuredContent": null}), "unknown"),
    ] {
        let body = json!({"jsonrpc": "2.0", "id": 2, "result": result});
        let reply = over_http(Some(http_reply("200 OK", "application/json", &body.to_string())));
        assert_eq!(verdict(&reply), expected, "{result}: {reply:?}");
    }
}

/// Only a whole error object is a refusal. A damaged one, or one that comes
/// with a result, leaves open what became of the call.
#[test]
fn a_damaged_error_is_not_a_refusal() {
    let whole = json!({"code": -32602, "message": "no"});
    let done = json!({"content": [{"type": "text", "text": "done"}]});
    for (body, expected) in [
        (json!({"error": whole}), "failed"),
        (json!({"error": whole, "result": null}), "unknown"),
        (json!({"error": whole, "result": done}), "unknown"),
        (json!({"error": null}), "unknown"),
        (json!({"error": {}}), "unknown"),
        (json!({"error": "no"}), "unknown"),
        (json!({"error": false}), "unknown"),
        (json!({"error": {"message": "no"}}), "unknown"),
        (json!({"error": {"code": -32602}}), "unknown"),
        (json!({"error": {"code": "-32602", "message": "no"}}), "unknown"),
        (json!({"error": {}, "result": done}), "unknown"),
        (json!({"error": null, "result": done}), "unknown"),
        (json!({"result": done}), "ran"),
    ] {
        let mut reply = body.clone();
        reply["jsonrpc"] = json!("2.0");
        reply["id"] = json!(2);
        let result = over_http(Some(http_reply("200 OK", "application/json", &reply.to_string())));
        assert_eq!(verdict(&result), expected, "{body}: {result:?}");
    }
}
