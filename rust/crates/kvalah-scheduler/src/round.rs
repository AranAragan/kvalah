use kvalah_core::{
    DeviceId, ErrorCode, KvalahError, Result, RoundId, SafeIndex, Sha256Digest, TokenCount,
    TrainCursor,
};
use kvalah_protocol::{
    canonical::{Limits, canonical_json},
    hash::sha256,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuorumMode {
    All,
    FaultTolerant,
    Minimum,
    Deadline,
    Adaptive,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quorum {
    pub mode: QuorumMode,
    pub min: u16,
    pub target: u16,
    pub min_tokens: TokenCount,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub slot: u16,
    pub worker: Option<DeviceId>,
    pub shard: Sha256Digest,
    pub mask_checksum: Sha256Digest,
    pub row_ids: Vec<String>,
    pub train_indices: Vec<SafeIndex>,
    pub tokens: TokenCount,
    pub steps: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoundContract {
    pub id: RoundId,
    pub parent: Sha256Digest,
    pub dataset_id: String,
    pub dataset_sha256: Sha256Digest,
    pub context: u16,
    pub cursor: TrainCursor,
    pub next_cursor: TrainCursor,
    pub quorum: Quorum,
    pub slots: Vec<Slot>,
}

#[derive(Clone, Debug)]
pub struct ConfirmedRound {
    contract: RoundContract,
    digest: Sha256Digest,
}

impl RoundContract {
    /// Normalize a draft without touching the dataset position or a Worker.
    pub fn preview(mut self) -> Result<ConfirmedRound> {
        const MAX_SLOTS: usize = 32;
        const MAX_ROWS_PER_SLOT: usize = 3200;
        let fail = |message| KvalahError::new(ErrorCode::InvalidSchema, message);
        let q = self.quorum;
        let ord = |c: TrainCursor| (c.epoch, c.index);
        if self.slots.is_empty()
            || self.slots.len() > MAX_SLOTS
            || q.target as usize != self.slots.len()
            || !(1..=q.target).contains(&q.min)
            || q.mode == QuorumMode::All && q.min != q.target
            || matches!(
                q.mode,
                QuorumMode::Minimum | QuorumMode::Deadline | QuorumMode::Adaptive
            ) && (q.min < 2 || q.min_tokens.get() == 0)
            || self.context == 0
            || self.dataset_id.is_empty()
            || self.dataset_id.len() > 160
            || ord(self.next_cursor) <= ord(self.cursor)
        {
            return Err(fail("invalid round contract, dataset cursor or quorum"));
        }
        self.slots.sort_unstable_by_key(|s| s.slot);
        let explicit = self.slots[0].worker.is_some();
        let mut workers = HashSet::new();
        let mut tokens = TokenCount::default();
        for (index, slot) in self.slots.iter().enumerate() {
            if usize::from(slot.slot) != index
                || !(1..=200).contains(&slot.steps)
                || slot.row_ids.is_empty()
                || slot.row_ids.len() > MAX_ROWS_PER_SLOT
                || slot.train_indices.len() != slot.row_ids.len()
                || slot
                    .row_ids
                    .iter()
                    .any(|id| id.is_empty() || id.len() > 160)
                || slot.tokens.get() == 0
                || explicit != slot.worker.is_some()
            {
                return Err(fail("invalid slot binding or shard metadata"));
            }
            if let Some(id) = &slot.worker
                && !workers.insert(id)
            {
                return Err(fail("a Worker can own only one slot"));
            }
            tokens = tokens.checked_add(slot.tokens)?;
        }
        if tokens < q.min_tokens {
            return Err(fail("quorum exceeds the scheduled supervision"));
        }
        let serde_bytes = serde_json::to_vec(&self)
            .map_err(|_| KvalahError::new(ErrorCode::Internal, "cannot encode round contract"))?;
        const LIMIT: usize = 24 * 1024 * 1024;
        let canonical = canonical_json(
            &serde_bytes,
            Limits {
                input_bytes: LIMIT,
                output_bytes: LIMIT,
                ..Limits::default()
            },
        )?;
        Ok(ConfirmedRound {
            contract: self,
            digest: sha256(&canonical),
        })
    }

    pub fn confirm(self, approved: Sha256Digest) -> Result<ConfirmedRound> {
        let preview = self.preview()?;
        if preview.digest != approved {
            return Err(KvalahError::new(
                ErrorCode::Stale,
                "round contract has changed",
            ));
        }
        Ok(preview)
    }
}

impl ConfirmedRound {
    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }

    pub fn contract(&self) -> &RoundContract {
        &self.contract
    }

    pub fn select_slot(
        &self,
        open: impl IntoIterator<Item = u16>,
        device: &DeviceId,
        prefer_more_tokens: Option<bool>,
    ) -> Option<u16> {
        open.into_iter()
            .filter_map(|index| self.contract.slots.get(index as usize))
            .filter(|slot| slot.worker.as_ref().is_none_or(|owner| owner == device))
            .min_by_key(|s| {
                let cost = match prefer_more_tokens {
                    Some(true) => u64::MAX - s.tokens.get(),
                    Some(false) => s.tokens.get(),
                    None => 0,
                };
                (cost, s.slot)
            })
            .map(|s| s.slot)
    }

    pub fn sealable<'a>(
        &self,
        accepted: impl IntoIterator<Item = (u16, &'a DeviceId)>,
        at: u64,
        opened: u64,
        deadline: u64,
    ) -> bool {
        let mut slots = HashSet::new();
        let mut devices = HashSet::new();
        let mut tokens = 0_u64;
        for (index, id) in accepted {
            let Some(binding) = self.contract.slots.get(index as usize) else {
                return false;
            };
            if binding.worker.as_ref().is_some_and(|owner| owner != id)
                || !devices.insert(id)
                || !slots.insert(index)
            {
                return false;
            }
            tokens += binding.tokens.get();
        }
        let q = self.contract.quorum;
        if tokens < q.min_tokens.get() {
            return false;
        }
        let count = slots.len();
        if count >= q.target as usize {
            return true;
        }
        let early = q.mode == QuorumMode::Minimum
            || q.mode == QuorumMode::Adaptive
                && (at.saturating_sub(opened) as u128) * 5
                    >= (deadline.saturating_sub(opened) as u128) * 4;
        let at_deadline = at >= deadline
            && matches!(
                q.mode,
                QuorumMode::FaultTolerant | QuorumMode::Deadline | QuorumMode::Adaptive
            );
        count >= q.min as usize && (early || at_deadline)
    }
}
