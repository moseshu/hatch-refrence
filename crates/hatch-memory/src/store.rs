//! `MemoryStore` — the facade over the bank and the index.
//!
//! Callers use this type only. The bank (`bank.rs`) owns claim writes and
//! reads; the index (`index.rs`) owns ranked retrieval. `search` reads the
//! persistent index, self-healing first; if the index is unreadable it
//! rebuilds once, and if that also fails it falls back to the legacy
//! in-memory BM25 build — retrieval never fails because of the index.

use crate::bank::Bank;
use crate::claim::{AddOutcome, Claim, Explanation, ForgetReport, NewClaim, FORGET_CAVEAT};
use crate::index::{doc_text, IndexReport, MemoryIndex};
use crate::people::People;
use crate::ranking::{rescore, RankingConfig};
use crate::search::Bm25Index;
use hatch_core::time::Timestamp;
use hatch_core::Result;
use hatch_store::Db;

/// Candidates rescored per search — same cap as the index returns (200).
const RESCORE_CANDIDATES: usize = 200;

pub struct MemoryStore<'a> {
    db: &'a Db,
    bank: Bank<'a>,
    index: MemoryIndex<'a>,
    ranking: RankingConfig,
}

impl<'a> MemoryStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self::with_ranking(db, RankingConfig::default())
    }

    pub fn with_ranking(db: &'a Db, ranking: RankingConfig) -> Self {
        MemoryStore {
            db,
            bank: Bank::new(db),
            index: MemoryIndex::new(db),
            ranking,
        }
    }

    pub fn people(&self) -> People<'a> {
        People::new(self.db)
    }

    /// Best-effort audit note for degraded-but-continuing paths: a
    /// failed recall must not fail the turn, but it must not be
    /// silent either.
    pub fn audit(&self, event: &str, detail: &str) {
        let _ = self.db.audit("memory", event, detail);
    }

    pub fn add(&self, c: &NewClaim, now: &Timestamp) -> Result<AddOutcome> {
        self.bank.add(c, now)
    }

    pub fn correct(&self, old_id: &str, new: &NewClaim, now: &Timestamp) -> Result<String> {
        self.bank.correct(old_id, new, now)
    }

    /// Apply a user-backed correction and retire its independently verified
    /// untrusted copy in the same transaction.
    pub fn correct_with_copy(
        &self,
        old_id: &str,
        new: &NewClaim,
        copy_id: Option<&str>,
        now: &Timestamp,
    ) -> Result<String> {
        self.bank.correct_with_copy(old_id, new, copy_id, now)
    }

    pub fn get(&self, id: &str) -> Result<Option<Claim>> {
        self.bank.get(id)
    }

    /// All current claims.
    pub fn current(&self, now: &Timestamp) -> Result<Vec<Claim>> {
        self.bank.current(now)
    }

    pub fn current_for_subject(&self, subject: &str, now: &Timestamp) -> Result<Vec<Claim>> {
        self.bank.current_for_subject(subject, now)
    }

    /// Current claims carrying any of `tags` (e.g. `preference`, `style`).
    pub fn with_tags(&self, tags: &[&str], now: &Timestamp) -> Result<Vec<Claim>> {
        self.bank.with_tags(tags, now)
    }

    /// Full provenance: older versions and newer versions. Cycle-safe.
    pub fn explain(&self, id: &str) -> Result<Explanation> {
        self.bank.explain(id)
    }

    /// Forget a claim and every version in its chain.
    pub fn forget_claim(&self, id: &str) -> Result<ForgetReport> {
        self.bank.forget_claim(id)
    }

    /// Forget everything about a subject (all versions), and the person page if it is `person:<email>`.
    pub fn forget_subject(&self, subject: &str) -> Result<ForgetReport> {
        let ids = self.bank.forget_subject_claims(subject)?;
        let person_removed = match subject.strip_prefix("person:") {
            Some(email) => self.people().remove(email)?,
            None => false,
        };
        self.db.audit(
            "memory",
            "forget",
            &format!("subject_claims={} person={person_removed}", ids.join(",")),
        )?;
        Ok(ForgetReport {
            claims_removed: ids.len(),
            person_removed,
            caveat: FORGET_CAVEAT.into(),
        })
    }

    /// Merge a near-duplicate: mark `old_id` as replaced by the existing
    /// current claim `keep_id`. Nothing is deleted — `explain` shows the link.
    pub fn merge_into(&self, old_id: &str, keep_id: &str, now: &Timestamp) -> Result<()> {
        self.bank.merge_into(old_id, keep_id, now)
    }

    /// Claims whose `valid_until` has passed and that were never replaced.
    pub fn expired(&self, now: &Timestamp) -> Result<Vec<Claim>> {
        self.bank.expired(now)
    }

    /// Self-healing index check, for `memory_flush` and `hatch memory reindex`.
    pub fn verify_index(&self) -> Result<IndexReport> {
        self.index.verify()
    }

    /// Force a full index rebuild.
    pub fn reindex(&self) -> Result<IndexReport> {
        self.index.rebuild()
    }

    /// Ranked search over current claims, via the persistent index.
    pub fn search(&self, query: &str, k: usize, now: &Timestamp) -> Result<Vec<(Claim, f64)>> {
        match self.search_indexed(query, k, now) {
            Ok(hits) => Ok(hits),
            Err(first) => {
                // One full rebuild, then retry; if the index is still
                // unusable, fall back to the legacy in-memory build.
                // Retrieval never fails because of the index.
                match self
                    .index
                    .rebuild()
                    .and_then(|_| self.search_indexed(query, k, now))
                {
                    Ok(hits) => {
                        let _ = self.db.audit(
                            "memory",
                            "index_rebuilt",
                            &format!("persistent index unreadable, rebuilt once: {first}"),
                        );
                        Ok(hits)
                    }
                    Err(_) => {
                        let _ = self.db.audit(
                            "memory",
                            "index_fallback",
                            &format!("persistent index unusable, searched in-memory: {first}"),
                        );
                        self.search_legacy(query, k, now)
                    }
                }
            }
        }
    }

    /// Record that claims were injected into a turn's context (P2).
    /// Best-effort: a failure here must never fail the caller's turn.
    pub fn mark_used(&self, ids: &[String], now: &Timestamp) -> Result<()> {
        self.bank.mark_used(ids, now)
    }

    /// Hand-tune a claim's ranking weight (P2).
    pub fn set_salience(&self, id: &str, salience: f64) -> Result<()> {
        self.bank.set_salience(id, salience)
    }

    fn search_indexed(&self, query: &str, k: usize, now: &Timestamp) -> Result<Vec<(Claim, f64)>> {
        let hits = self.index.query(query)?;
        let ids: Vec<String> = hits.iter().map(|(id, _)| id.clone()).collect();
        let claims = self.bank.get_many(&ids)?;
        let mut out = Vec::new();
        for (id, score) in hits {
            let Some(c) = claims.get(&id) else {
                continue;
            };
            if !c.is_current(now) {
                continue;
            }
            out.push((c.clone(), score));
        }
        Ok(rescore(out, k, now, self.ranking))
    }

    /// The pre-split path: build a BM25 index in memory from current
    /// claims. Kept as the fallback when the persistent index is unusable,
    /// and as the oracle for the comparison test below. It pulls the same
    /// candidate pool as the index path and rescores identically.
    fn search_legacy(&self, query: &str, k: usize, now: &Timestamp) -> Result<Vec<(Claim, f64)>> {
        let claims = self.bank.current(now)?;
        let idx = Bm25Index::build(
            claims
                .iter()
                .map(|c| (c.id.as_str(), doc_text(&c.subject, &c.text, &c.tags))),
        );
        let hits = idx.query(query, RESCORE_CANDIDATES);
        let hits: Vec<(Claim, f64)> = hits
            .into_iter()
            .filter_map(|(id, s)| claims.iter().find(|c| c.id == id).map(|c| (c.clone(), s)))
            .collect();
        Ok(rescore(hits, k, now, self.ranking))
    }
}

#[cfg(test)]
#[path = "../tests/unit/store.rs"]
mod tests;
