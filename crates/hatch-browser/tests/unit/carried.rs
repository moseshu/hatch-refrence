use super::*;
use serde_json::json;

fn post(body: &str) -> Value {
    json!({"method": "POST", "url": "https://shop.example/api", "postData": body})
}

#[test]
fn a_submission_is_told_by_what_was_filled_in() {
    let filled = ["Alex 李".to_string(), "+86 138-0013".to_string(), "2".to_string()];
    let part = |name: &str, value: &str| {
        format!("--b\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    };
    let multipart = [part("n", "Alex 李"), part("p", "+86 138-0013"), part("q", "2"), "--b--\r\n".into()].concat();
    let inner = json!({"n": "alex 李", "p": "861380013"}).to_string();
    for body in [
        "n=Alex+%E6%9D%8E&p=%2B86+138-0013&q=2".to_string(),
        json!({"variables": {"who": {"name": "Alex 李"}, "phone": "861380013", "items": [{"count": 2}]}}).to_string(),
        json!({"payload": inner, "count": "2"}).to_string(),
        multipart,
    ] {
        assert!(carries(&post(&body), &filled), "{body}");
    }
    let mut by_address = post("");
    by_address["url"] = json!("https://shop.example/api?n=Alex%20%E6%9D%8E&p=861380013&q=2");
    assert!(carries(&by_address, &filled));

    for body in ["", "event=click", "n=Alex+%E6%9D%8E", "n=Alex+%E6%9D%8E&p=861380013&q=12", "{\"q\": 2}"] {
        assert!(!carries(&post(body), &filled), "{body}");
    }
    // Its body is too large to be told of.
    assert!(!carries(&json!({"method": "POST", "url": "https://shop.example/", "hasPostData": true}), &filled));
}

#[test]
fn with_nothing_filled_in_any_request_carries_it() {
    for filled in [vec![], vec![String::new(), " - ".to_string()]] {
        assert!(carries(&post(""), &filled));
    }
}
