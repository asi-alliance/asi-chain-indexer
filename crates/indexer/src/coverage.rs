use crate::node::MissingBlock;
use crate::storage::Store;
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

const LIMIT: usize = 1000;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Degraded {
    block_height: i64,
    missing_parents: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Coverage {
    prune_floor: Option<i64>,
    heights: BTreeMap<i64, Vec<String>>,
    classified_hashes: Vec<String>,
    degraded_blocks: BTreeMap<String, Degraded>,
    updated_at: Option<String>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    known: HashSet<String>,
}
impl Coverage {
    pub async fn load(store: &Store) -> Result<Self> {
        let mut state: Self = store
            .state("block_coverage")
            .await?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default();
        state.refresh();
        Ok(state)
    }
    fn refresh(&mut self) {
        self.known = self
            .heights
            .values()
            .flatten()
            .chain(&self.classified_hashes)
            .cloned()
            .collect();
    }
    pub fn known(&self) -> &HashSet<String> {
        &self.known
    }
    pub fn has_gaps(&self) -> bool {
        !self.heights.is_empty()
            || !self.classified_hashes.is_empty()
            || !self.degraded_blocks.is_empty()
            || self.prune_floor.is_some()
    }
    pub fn first_pruned_height(&self) -> Option<i64> {
        self.heights.keys().next().copied()
    }
    pub fn page(&mut self, entries: &[MissingBlock]) -> u64 {
        let mut new = 0;
        for entry in entries {
            let ids = self.heights.entry(entry.block_height).or_default();
            if !ids.contains(&entry.block_hash) {
                ids.push(entry.block_hash.clone());
                self.dirty = true;
                new += 1;
            }
            if self.prune_floor.is_none_or(|n| n < entry.prune_floor) {
                self.prune_floor = Some(entry.prune_floor);
                self.dirty = true;
            }
            self.known.insert(entry.block_hash.clone());
            self.classified_hashes.retain(|v| v != &entry.block_hash);
        }
        new
    }
    pub fn classify(&mut self, hash: &str) {
        if self.known.insert(hash.to_owned()) {
            self.classified_hashes.push(hash.to_owned());
            self.dirty = true;
        }
    }
    pub fn degraded(&mut self, hash: &str, height: i64, parents: Vec<String>) -> bool {
        if parents.is_empty() {
            return false;
        }
        let mut missing_parents = parents;
        missing_parents.sort();
        missing_parents.dedup();
        let data = Degraded {
            block_height: height,
            missing_parents,
        };
        if self.degraded_blocks.get(hash) == Some(&data) {
            return false;
        }
        self.dirty = true;
        self.degraded_blocks.insert(hash.to_owned(), data).is_none()
    }
    pub async fn save(&mut self, store: &Store) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        while self.heights.len() > LIMIT {
            self.heights.pop_first();
        }
        if self.classified_hashes.len() > LIMIT {
            self.classified_hashes
                .drain(..self.classified_hashes.len() - LIMIT);
        }
        if self.degraded_blocks.len() > LIMIT {
            let mut keys: Vec<_> = self
                .degraded_blocks
                .iter()
                .map(|(h, v)| (v.block_height, h.clone()))
                .collect();
            keys.sort_unstable();
            for (_, h) in &keys[..keys.len() - LIMIT] {
                self.degraded_blocks.remove(h);
            }
        }
        self.updated_at = Some(Utc::now().to_rfc3339());
        store
            .set_state("block_coverage", &serde_json::to_string(self)?)
            .await?;
        self.refresh();
        self.dirty = false;
        Ok(())
    }
}
