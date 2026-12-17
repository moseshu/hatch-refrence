use super::*;
use std::io::Read;

fn entry(ts: &str, model: &str, prompt: u64, completion: u64) -> UsageEntry {
    UsageEntry {
        ts: ts.into(),
        model: model.into(),
        prompt_tokens: prompt,
        completion_tokens: completion,
        cached_tokens: 0,
        reasoning_tokens: 0,
        duration_ms: 10,
        retries: 0,
        status: 200,
        ok: true,
    }
}

#[test]
fn ledger_round_trips_and_summarizes_by_day_and_model() {
    let dir = std::env::temp_dir().join(format!("hatch-infer-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("usage.jsonl");
    let ledger = UsageLedger::open(&path).unwrap();
    ledger
        .record(&entry("2026-11-05T10:00:00Z", "gpt-6-luna", 100, 20))
        .unwrap();
    ledger
        .record(&entry("2026-11-05T11:00:00Z", "gpt-6-luna", 200, 30))
        .unwrap();
    ledger
        .record(&entry("2026-11-04T09:00:00Z", "other", 50, 5))
        .unwrap();
    let (entries, skipped) = read_all(&path);
    assert_eq!((entries.len(), skipped), (3, 0));
    // File is 0600 on Unix.
    #[cfg(unix)]
    {
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let pricing = Pricing {
        input_per_million: Some(10.0),
        output_per_million: Some(40.0),
        currency: "CNY".into(),
    };
    let all = summarize(&entries, None, None, &pricing);
    assert_eq!(
        (all.calls, all.prompt_tokens, all.completion_tokens),
        (3, 350, 55)
    );
    assert!((all.cost.unwrap() - (350.0 / 1e6 * 10.0 + 55.0 / 1e6 * 40.0)).abs() < 1e-12);
    assert_eq!(all.per_model["gpt-6-luna"].calls, 2);
    let day = summarize(&entries, Some("2026-11-05"), None, &pricing);
    assert_eq!((day.calls, day.prompt_tokens), (2, 300));
    let one = summarize(&entries, None, Some("other"), &pricing);
    assert_eq!((one.calls, one.prompt_tokens), (1, 50));
    // No prices configured: no estimate, never an invented number.
    let noprice = summarize(&entries, None, None, &Pricing::default());
    assert_eq!(noprice.cost, None);
    // A corrupt line is skipped, not fatal.
    let mut raw = String::new();
    File::open(&path).unwrap().read_to_string(&mut raw).unwrap();
    fs::write(&path, format!("{raw}not json\n")).unwrap();
    let (entries, skipped) = read_all(&path);
    assert_eq!((entries.len(), skipped), (3, 1));
    let _ = fs::remove_dir_all(&dir);
}
