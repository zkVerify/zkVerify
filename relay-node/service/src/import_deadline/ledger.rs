// Copyright 2026, Horizen Labs, Inc.

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! The blocks whose import exceeded its deadline: they are not bad, since another node could have
//! executed them in time, but this node doesn't build on them unless the rest of the network does.

use std::collections::HashMap;

/// How many deferred blocks are kept: each one holds a whole block.
const MAX_DEFERRED: usize = 64;

/// What to do with a block that the import queue is about to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Check<B> {
    /// Nothing known about it: go on.
    Proceed,
    /// It's a deferred block, or it looks like the descendant of one: leave it out. The given
    /// deferred blocks have to be retried, because a fork that could be theirs is ahead of our
    /// chain.
    Hold(Vec<B>),
}

#[derive(Debug)]
struct Deferred<B> {
    number: u32,
    /// The block, to import it again. Taken while it's retried, with the retry deadline: the
    /// import queue holds it.
    block: Option<B>,
    /// How many blocks the fork should be ahead of our best block to retry.
    required_lead: u32,
}

impl<B> Deferred<B> {
    fn is_retry(&self) -> bool {
        self.block.is_none()
    }
}

/// The deferred blocks.
///
/// The import queue doesn't show us all the descendants of a deferred block (it drops the rest
/// of a batch after the first block that fails), so the ancestry is not tracked: any block
/// above a deferred one whose parent is unknown to the client is taken as its descendant.
#[derive(Debug)]
pub(super) struct Ledger<H, B> {
    lead: u32,
    deferred: HashMap<H, Deferred<B>>,
}

impl<H, B> Ledger<H, B>
where
    H: Copy + Eq + std::hash::Hash,
{
    /// `lead` is how many blocks a fork should be ahead of our best block to retry its deferred
    /// block.
    pub(super) fn new(lead: u32) -> Self {
        Self {
            lead: lead.max(1),
            deferred: HashMap::new(),
        }
    }

    /// Nothing is deferred.
    pub(super) fn is_empty(&self) -> bool {
        self.deferred.is_empty()
    }

    /// The import queue checks a block: `parent_known` tells if the client has its parent and
    /// `best` is the number of our best block.
    ///
    /// A deferred block is retried only when a descendant shows up, never when the block itself
    /// is offered again, and that's enough even if the import queue drops its descendants when
    /// they come in the same batch. The sync moves its cursor (`best_queued_number`) to the end
    /// of a batch when it queues it, and doesn't move it back when the import answers
    /// `MissingState`: its next request starts above the batch, so the descendants reach this
    /// check as the first block of the following batches. Once the retry is imported, the next
    /// block has an unknown parent for the client and the sync restarts from our best block,
    /// downloading again what was dropped.
    ///
    /// A retry always reaches `import_block`, which defers the block again or forgets it: the
    /// client's check and the BABE verification passed once and give the same result, unless
    /// the database fails or finality abandoned the fork (losing the parent state or the epoch
    /// data). In that case the retry stays without its block, holding nothing alive, until
    /// [`Self::prune`] forgets it.
    pub(super) fn check(
        &mut self,
        hash: H,
        number: u32,
        parent_known: bool,
        best: u32,
    ) -> Check<B> {
        if let Some(deferred) = self.deferred.get(&hash) {
            return if deferred.is_retry() {
                Check::Proceed
            } else {
                Check::Hold(Vec::new())
            };
        }
        if parent_known || self.deferred.values().all(|d| d.number >= number) {
            return Check::Proceed;
        }
        let retries = self
            .deferred
            .values_mut()
            .filter(|d| d.number < number && number >= best.saturating_add(d.required_lead))
            .filter_map(|d| d.block.take())
            .collect();
        Check::Hold(retries)
    }

    /// The block is retried with the retry deadline.
    pub(super) fn is_retry(&self, hash: &H) -> bool {
        self.deferred.get(hash).is_some_and(Deferred::is_retry)
    }

    /// The import of the block exceeded its deadline. A failed retry doubles the lead needed
    /// by the next one.
    pub(super) fn defer(&mut self, hash: H, number: u32, block: B) {
        if let Some(deferred) = self.deferred.get_mut(&hash) {
            deferred.required_lead = deferred.required_lead.saturating_mul(2);
            deferred.block = Some(block);
            return;
        }
        if self.deferred.len() >= MAX_DEFERRED {
            // Make room: forget the lowest one, the most likely to be abandoned.
            let lowest = self.deferred.iter().min_by_key(|(_, d)| d.number);
            if let Some(lowest) = lowest.map(|(h, _)| *h) {
                let _ = self.deferred.remove(&lowest);
            }
        }
        let _ = self.deferred.insert(
            hash,
            Deferred {
                number,
                block: Some(block),
                required_lead: self.lead,
            },
        );
    }

    /// The block was executed in time: forget it.
    pub(super) fn executed(&mut self, hash: &H) {
        let _ = self.deferred.remove(hash);
    }

    /// Forget the blocks that cannot be imported anymore, because another block is finalized
    /// at their height.
    pub(super) fn prune(&mut self, finalized: u32) {
        self.deferred.retain(|_, d| d.number > finalized);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Check<&str> = Check::Hold(Vec::new());

    fn ledger() -> Ledger<u8, &'static str> {
        Ledger::new(3)
    }

    #[test]
    fn ignore_the_blocks_when_nothing_is_deferred() {
        let mut ledger = ledger();
        assert_eq!(ledger.check(1, 10, true, 9), Check::Proceed);
        // An unknown parent is up to the client.
        assert_eq!(ledger.check(1, 10, false, 9), Check::Proceed);
        assert!(!ledger.is_retry(&1));
    }

    #[test]
    fn hold_a_deferred_block_and_its_descendants() {
        let mut ledger = ledger();
        ledger.defer(1, 10, "one");
        assert_eq!(ledger.check(1, 10, true, 9), HOLD);
        // The client doesn't know the parent of the blocks built on it.
        assert_eq!(ledger.check(2, 11, false, 9), HOLD);
        assert_eq!(ledger.check(3, 12, false, 10), HOLD);
        // The blocks on the forks that the client knows go on.
        assert_eq!(ledger.check(20, 10, true, 9), Check::Proceed);
        assert_eq!(ledger.check(21, 11, true, 10), Check::Proceed);
        // A block with an unknown parent that cannot descend from it is up to the client.
        assert_eq!(ledger.check(22, 10, false, 9), Check::Proceed);
    }

    #[test]
    fn retry_when_the_fork_is_ahead() {
        let mut ledger = ledger();
        ledger.defer(1, 10, "one");
        assert_eq!(ledger.check(2, 11, false, 9), HOLD);
        // Our chain grows too: the fork is not ahead enough.
        assert_eq!(ledger.check(3, 12, false, 10), HOLD);
        assert_eq!(ledger.check(4, 13, false, 10), Check::Hold(vec!["one"]));
        assert!(ledger.is_retry(&1));
        // Asked once.
        assert_eq!(ledger.check(5, 14, false, 10), HOLD);
        // The deferred block is imported again and goes on: its descendants wait for it.
        assert_eq!(ledger.check(1, 10, true, 10), Check::Proceed);
        assert_eq!(ledger.check(2, 11, false, 10), HOLD);
        ledger.executed(&1);
        assert_eq!(ledger.check(2, 11, true, 10), Check::Proceed);
    }

    #[test]
    fn retry_all_the_deferred_blocks_below_the_fork() {
        let mut ledger = ledger();
        ledger.defer(1, 10, "one");
        ledger.defer(2, 10, "two");
        ledger.defer(3, 14, "three");
        let Check::Hold(mut retries) = ledger.check(4, 13, false, 10) else {
            panic!("not held");
        };
        retries.sort();
        assert_eq!(retries, vec!["one", "two"]);
        assert!(!ledger.is_retry(&3));
    }

    #[test]
    fn double_the_lead_after_a_failed_retry() {
        let mut ledger = ledger();
        ledger.defer(1, 10, "one");
        assert_eq!(ledger.check(2, 13, false, 10), Check::Hold(vec!["one"]));
        ledger.defer(1, 10, "one");
        assert!(!ledger.is_retry(&1));
        assert_eq!(ledger.check(1, 10, true, 10), HOLD);
        assert_eq!(ledger.check(3, 15, false, 10), HOLD);
        assert_eq!(ledger.check(4, 16, false, 10), Check::Hold(vec!["one"]));
    }

    #[test]
    fn bound_the_deferred_blocks() {
        let mut ledger = Ledger::<u32, ()>::new(3);
        for i in 0..=MAX_DEFERRED as u32 {
            ledger.defer(i, 100 + i, ());
        }
        // The lowest one is gone.
        assert_eq!(ledger.check(0, 100, true, 99), Check::Proceed);
        assert_eq!(ledger.check(1, 101, true, 99), Check::Hold(Vec::new()));
    }

    #[test]
    fn forget_the_blocks_below_the_finalized_one() {
        let mut ledger = ledger();
        ledger.defer(1, 10, "one");
        ledger.defer(5, 20, "five");
        ledger.prune(9);
        assert_eq!(ledger.check(1, 10, true, 9), HOLD);
        ledger.prune(10);
        assert_eq!(ledger.check(1, 10, true, 10), Check::Proceed);
        assert_eq!(ledger.check(2, 11, false, 10), Check::Proceed);
        assert_eq!(ledger.check(5, 20, true, 10), HOLD);
        assert_eq!(ledger.check(6, 21, false, 19), HOLD);
    }
}
