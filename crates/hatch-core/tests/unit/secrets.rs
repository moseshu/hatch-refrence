use super::*;

#[test]
fn api_keys_and_private_keys() {
    assert_eq!(kinds("key sk-abcdefghijklmnopqrstuv"), vec![SecretKind::ApiKey]);
    assert_eq!(kinds("ghp_ABCDEFGHIJKLMNOPQRSTUVWX"), vec![SecretKind::ApiKey]);
    assert!(contains_secret("-----BEGIN RSA PRIVATE KEY-----\nMIIE"));
}

#[test]
fn otp_in_chinese_without_word_boundary() {
    let t = "【某银行】您的验证码是483920，5分钟内有效";
    assert_eq!(kinds(t), vec![SecretKind::OneTimeCode]);
    let r = redact(t);
    assert!(!r.contains("483920"));
    assert!(r.contains("[REDACTED:one_time_code]"));
    assert!(contains_secret("Your verification code: 1234"));
}

#[test]
fn passwords() {
    assert!(contains_secret("邮箱授权码：ABCD1234EFGH"));
    assert!(contains_secret("password = hunter22"));
    assert!(!contains_secret("请修改密码策略"));
}

#[test]
fn cards_need_luhn() {
    assert!(luhn_valid("4111111111111111"));
    assert!(contains_secret("卡号4111111111111111请核对"));
    // 16 digits failing Luhn: an order number, not a card.
    assert!(!contains_secret("订单号 4111111111111112"));
}

#[test]
fn national_id_checksum() {
    assert!(national_id_valid("11010519491231002X"));
    assert!(contains_secret("身份证11010519491231002X"));
    assert!(!contains_secret("编号110105194912310021"));
}

#[test]
fn plain_text_untouched() {
    let t = "明天下午三点在 3 号会议室开会，议程见附件。";
    assert_eq!(redact(t), t);
}
