use super::*;
use crate::claim::NewClaim;
use crate::store::MemoryStore;
use hatch_core::time::now;

fn seeded() -> (Db, Vec<String>) {
    let db = Db::open_in_memory().unwrap();
    let m = MemoryStore::new(&db);
    let t = now();
    let ids = [
        "回复邮件要简洁，不要客套",
        "周三下午不安排会议",
        "张总是重要客户",
    ]
    .iter()
    .map(|text| {
        m.add(&NewClaim::stated("user", text, "user:chat"), &t)
            .unwrap()
            .id()
            .to_string()
    })
    .collect();
    (db, ids)
}

#[test]
fn incremental_update_and_verify() {
    let (db, ids) = seeded();
    let idx = MemoryIndex::new(&db);
    let r = idx.verify().unwrap();
    assert!(!r.rebuilt && r.indexed_docs == 3, "{r:?}");
    // A corrected claim leaves the index: old id unfindable, new id found.
    let m = MemoryStore::new(&db);
    let t = now();
    let new = m
        .correct(
            &ids[0],
            &NewClaim::stated("user", "回复邮件可以用表情", "user:chat"),
            &t,
        )
        .unwrap();
    let hits = idx.query("简洁").unwrap();
    assert!(
        hits.iter().all(|(id, _)| id != &ids[0]),
        "replaced claim must not hit"
    );
    let hits = idx.query("表情").unwrap();
    assert_eq!(hits[0].0, new);
    let r = idx.verify().unwrap();
    assert!(!r.rebuilt && r.indexed_docs == 3, "{r:?}");
}

#[test]
fn remove_on_forget_and_merge() {
    let (db, ids) = seeded();
    let m = MemoryStore::new(&db);
    let idx = MemoryIndex::new(&db);
    let t = now();
    m.forget_claim(&ids[1]).unwrap();
    assert!(idx.query("会议").unwrap().is_empty());
    let a = m
        .add(&NewClaim::stated("user", "喜欢喝绿茶", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    let b = m
        .add(&NewClaim::stated("user", "喜欢喝绿茶。", "user:chat"), &t)
        .unwrap()
        .id()
        .to_string();
    m.merge_into(&a, &b, &t).unwrap();
    let hits = idx.query("绿茶").unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, b);
}

#[test]
fn rebuild_repairs_deleted_rows() {
    let (db, ids) = seeded();
    let idx = MemoryIndex::new(&db);
    // Simulate corruption: drop half the index behind the bank's back.
    db.conn()
        .execute(
            "DELETE FROM memory_index_terms WHERE claim_id = ?1",
            params![ids[0]],
        )
        .unwrap();
    db.conn()
        .execute(
            "DELETE FROM memory_index_docs WHERE claim_id = ?1",
            params![ids[0]],
        )
        .unwrap();
    let r = idx.verify().unwrap();
    assert!(r.rebuilt, "{r:?}");
    assert!(r.reason.contains("mismatch"));
    assert_eq!(r.indexed_docs, 3);
    assert_eq!(idx.query("简洁").unwrap()[0].0, ids[0]);
    // A stale dirty flag also triggers a rebuild.
    db.conn()
        .execute(
            "INSERT INTO memory_index_meta(key, value) VALUES('dirty', '1')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [],
        )
        .unwrap();
    assert!(idx.verify().unwrap().rebuilt);
}

#[test]
fn empty_index_queries_empty() {
    let db = Db::open_in_memory().unwrap();
    let idx = MemoryIndex::new(&db);
    assert!(idx.query("anything").unwrap().is_empty());
    assert!(!idx.verify().unwrap().rebuilt);
}
