use super::*;

fn sample() -> Snapshot {
    Snapshot::parse(
        r#"{"url":"http://x/contact","title":"联系我们","text":"欢迎 ⏎ 请填写表单 ⏎ 我们会尽快回复",
            "elements":[
              {"ref":1,"tag":"input","type":"text","name":"name","label":"姓名","value":""},
              {"ref":2,"tag":"input","type":"password","name":"pw","label":"密码"},
              {"ref":3,"tag":"select","name":"city","options":["北京","上海"],"value":"北京"},
              {"ref":4,"tag":"button","type":"submit","text":"提交","in_form":true,"form_action":"/contact","form_method":"post"},
              {"ref":5,"tag":"a","href":"/about","text":"关于我们"}],
            "markers":{"captcha":false,"password":true,"card":false}}"#,
    )
    .unwrap()
}

#[test]
fn render_and_find() {
    let s = sample();
    let r = s.render(100, 50);
    assert!(r.contains("[1] input[text] 「姓名」"), "{r}");
    assert!(r.contains("密码框：hatch 不会填写"));
    assert!(r.contains("选项：北京|上海（当前：北京）"));
    assert!(r.contains("（表单 POST /contact）"));
    assert!(r.contains("[5] 链接 「关于我们」 → /about"));
    assert!(s.element(2).unwrap().is_password());
    assert_eq!(s.find("上海", 5).len(), 1);
    assert_eq!(s.find("尽快", 5), vec!["正文：我们会尽快回复".to_string()]);
    assert!(s.find("", 5).is_empty());
    let long = Snapshot { text: "字".repeat(50), ..Default::default() };
    assert!(long.render(10, 5).contains("还有 40 字"));
}

#[test]
fn scripts_are_fixed_expressions() {
    for js in [snapshot_js(), element_js(7), form_fields_js(3), page_info_js()] {
        assert!(js.starts_with("(() => {") && js.ends_with("})()"), "{js}");
    }
    assert!(snapshot_js().contains("data-hatch-ref"));
    assert!(element_js(7).contains("byRef(7)"));
    assert!(!element_js(7).contains("setAttribute"), "describing must not re-tag the page");
}
