use super::*;
use crate::NewClaim;
use hatch_core::time::now;

#[test]
fn save_load_roundtrip_and_missing_is_none() {
    let db = Db::open_in_memory().unwrap();
    assert!(load_synthesis(&db).unwrap().is_none());
    let t = now();
    let doc = SynthesisDoc { content: "# 当前理解\n喜欢简洁。".into(), generated_at: t, source_claims: 3, stale: None };
    save_synthesis(&db, &doc).unwrap();
    let back = load_synthesis(&db).unwrap().unwrap();
    assert_eq!(back.content, doc.content);
    assert_eq!(back.source_claims, 3);
    // Overwrite keeps only the latest document.
    let doc2 = SynthesisDoc { content: "新版".into(), generated_at: t, source_claims: 5, stale: None };
    save_synthesis(&db, &doc2).unwrap();
    assert_eq!(load_synthesis(&db).unwrap().unwrap().content, "新版");
    assert_eq!(load_synthesis(&db).unwrap().unwrap().source_claims, 5);
}

#[test]
fn damaged_provenance_degrades_to_defaults_not_an_error() {
    let db = Db::open_in_memory().unwrap();
    db.set_meta(SYNTHESIS_KEY, "doc").unwrap();
    db.set_meta(SYNTHESIS_GENERATED_AT_KEY, "not-a-timestamp").unwrap();
    db.set_meta(SYNTHESIS_CLAIMS_KEY, "not-a-number").unwrap();
    let doc = load_synthesis(&db).unwrap().unwrap();
    assert_eq!(doc.content, "doc");
    assert_eq!(doc.source_claims, 0, "unparsable count falls back to 0");
}

#[test]
fn correction_marks_synthesis_stale_and_resave_clears_it() {
    let db = Db::open_in_memory().unwrap();
    let t = now();
    let mem = crate::MemoryStore::new(&db);
    let old = mem
        .add(&NewClaim::stated("preference:reply", "回复邮件用中文", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    let doc = SynthesisDoc {
        content: "回复邮件用中文".into(),
        generated_at: t,
        source_claims: 1,
        stale: None,
    };
    save_synthesis(&db, &doc).unwrap();
    assert!(load_synthesis(&db).unwrap().unwrap().stale.is_none());
    let new = mem
        .correct(&old, &NewClaim::stated("preference:reply", "回复邮件用英文", "user:cli"), &t)
        .unwrap();
    let back = load_synthesis(&db).unwrap().unwrap();
    assert_eq!(back.stale.as_deref(), Some(new.as_str()));
    // Recall reflects the correction; the old wording is gone.
    let current = mem.current(&t).unwrap();
    assert!(current.iter().any(|c| c.text.contains("回复邮件用英文")));
    assert!(!current.iter().any(|c| c.text.contains("回复邮件用中文")));
    // Explain traces the chain both ways.
    assert_eq!(mem.explain(&new).unwrap().history[0].id, old);
    assert_eq!(mem.explain(&old).unwrap().successors[0].id, new);
    // A fresh synthesis clears the flag.
    let fresh = SynthesisDoc {
        content: "回复邮件用英文".into(),
        generated_at: t,
        source_claims: 1,
        stale: None,
    };
    save_synthesis(&db, &fresh).unwrap();
    assert!(load_synthesis(&db).unwrap().unwrap().stale.is_none());
}

#[test]
fn correction_without_a_synthesis_writes_no_stale_row() {
    let db = Db::open_in_memory().unwrap();
    let t = now();
    let mem = crate::MemoryStore::new(&db);
    let old = mem
        .add(&NewClaim::stated("preference:reply", "回复邮件用中文", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    mem.correct(&old, &NewClaim::stated("preference:reply", "回复邮件用英文", "user:cli"), &t)
        .unwrap();
    assert!(db.meta(SYNTHESIS_STALE_KEY).unwrap().is_none());
}
