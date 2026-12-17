use super::*;
use serde_json::json;

#[test]
fn variants() {
    assert_eq!(extract_json("{\"a\":1}"), Some(json!({"a":1})));
    assert_eq!(extract_json("结果如下：\n```json\n{\"a\":2}\n```\n完毕"), Some(json!({"a":2})));
    assert_eq!(extract_json("sure! {\"a\":3} hope it helps"), Some(json!({"a":3})));
    assert_eq!(extract_json("[1,2]"), Some(json!([1, 2])));
    assert_eq!(extract_json("no json here"), None);
}
