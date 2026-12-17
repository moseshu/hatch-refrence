use super::*;
use hatch_core::time::now;
use hatch_memory::{save_synthesis, SynthesisDoc};

#[test]
fn set_salience_command_updates_weight() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let m = MemoryStore::new(&app.db);
    let t = now();
    let id = m
        .add(&NewClaim::stated("user", "回复邮件要简洁", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    assert!(run(
        Some(dir.path()),
        MemoryCmd::SetSalience { id: id.clone(), salience: 0.9 }
    )
    .is_ok());
    assert_eq!(m.get(&id).unwrap().unwrap().salience, 0.9);
    assert!(run(
        Some(dir.path()),
        MemoryCmd::SetSalience { id: id.clone(), salience: 1.5 }
    )
    .is_err());
    assert_eq!(m.get(&id).unwrap().unwrap().salience, 0.9, "rejected write changes nothing");
}

#[test]
fn synthesis_show_reports_missing_then_prints_stored_doc() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    assert!(run(Some(dir.path()), MemoryCmd::Synthesis { cmd: SynthesisCmd::Show }).is_ok());
    assert!(load_synthesis(&app.db).unwrap().is_none());
    let t = now();
    save_synthesis(
        &app.db,
        &SynthesisDoc { content: "## 用户画像\n喜欢简洁。".into(), generated_at: t, source_claims: 2, stale: None },
    )
    .unwrap();
    assert!(run(Some(dir.path()), MemoryCmd::Synthesis { cmd: SynthesisCmd::Show }).is_ok());
    assert_eq!(load_synthesis(&app.db).unwrap().unwrap().source_claims, 2);
}

#[test]
fn correct_via_cli_marks_the_synthesis_stale() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let m = MemoryStore::new(&app.db);
    let t = now();
    let id = m
        .add(&NewClaim::stated("preference:reply", "回复邮件用中文", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    save_synthesis(
        &app.db,
        &SynthesisDoc { content: "回复邮件用中文".into(), generated_at: t, source_claims: 1, stale: None },
    )
    .unwrap();
    assert!(run(
        Some(dir.path()),
        MemoryCmd::Correct { id: id.clone(), text: "回复邮件用英文".into() }
    )
    .is_ok());
    let doc = load_synthesis(&app.db).unwrap().unwrap();
    let new_id = m.explain(&id).unwrap().successors[0].id.clone();
    assert_eq!(doc.stale.as_deref(), Some(new_id.as_str()));
    assert!(run(Some(dir.path()), MemoryCmd::Synthesis { cmd: SynthesisCmd::Show }).is_ok());
}

#[test]
fn synthesize_without_model_skips_gracefully() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let m = MemoryStore::new(&app.db);
    m.add(&NewClaim::stated("user", "回复邮件要简洁", "user:chat"), &now()).unwrap();
    assert!(run(Some(dir.path()), MemoryCmd::Synthesize { force: false }).is_ok());
    assert!(load_synthesis(&app.db).unwrap().is_none(), "skipped run writes nothing");
}

#[test]
fn reindex_command_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::open(Some(dir.path())).unwrap();
    let m = MemoryStore::new(&app.db);
    let t = now();
    m.add(&NewClaim::stated("user", "回复邮件要简洁", "user:chat"), &t)
        .unwrap();
    app.db
        .conn()
        .execute("DELETE FROM memory_index_docs", [])
        .unwrap();
    assert!(run(Some(dir.path()), MemoryCmd::Reindex).is_ok());
    assert_eq!(m.verify_index().unwrap().indexed_docs, 1);
}
