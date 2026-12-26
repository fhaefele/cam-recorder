use crate::{
    grant::{GrantId, InvalidMessage},
    pool_id::PoolId,
};

/// Who may use each slot, as the recorder sees it.
///
/// ```text
/// free --grant--> granted --retain--> retained --release--> free
///                    `-----reclaim_granted-----------------^
/// ```
///
/// Only messages of the camera process lead to `retain`, and it accepts each
/// grant once.
#[derive(Debug)]
pub struct Ledger {
    pool: PoolId,
    slots: Vec<Slot>,
    /// The free slots. Room for all of them is there from the start.
    free: Vec<u32>,
    granted: u32,
    next_number: u64,
    /// How often the pool was handed over to a camera process.
    handover: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Free,
    Granted { number: u64 },
    Retained,
}

/// How many slots are in which hands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub free: u32,
    /// Held by the camera process, empty or being filled.
    pub granted: u32,
    /// Held by leases of the recorder.
    pub retained: u32,
}

impl Ledger {
    pub fn new(pool: PoolId, slots: u32) -> Self {
        Self {
            pool,
            slots: (0..slots).map(|_| Slot::Free).collect(),
            free: (0..slots).rev().collect(),
            granted: 0,
            next_number: 1,
            handover: 0,
        }
    }

    /// Starts the next handover and returns its number. All later grants belong
    /// to it.
    ///
    /// Fails with the number of granted slots if there are any. The new process
    /// will not know them, so nobody would ever return them.
    pub fn start_handover(&mut self) -> Result<u64, u32> {
        if self.granted > 0 {
            return Err(self.granted);
        }
        self.handover += 1;
        Ok(self.handover)
    }

    pub fn grant(&mut self) -> Option<GrantId> {
        let slot = self.free.pop()?;
        let number = self.next_number;
        self.next_number += 1;
        self.slots[slot as usize] = Slot::Granted { number };
        self.granted += 1;
        Some(GrantId {
            pool: self.pool,
            handover: self.handover,
            slot,
            number,
        })
    }

    pub fn retain(&mut self, grant: GrantId) -> Result<(), InvalidMessage> {
        if grant.pool != self.pool {
            return Err(InvalidMessage::OtherPool {
                current: self.pool,
                grant,
            });
        }
        let slots = self.slots.len() as u32;
        let slot = self
            .slots
            .get_mut(grant.slot as usize)
            .ok_or(InvalidMessage::NoSuchSlot { slots, grant })?;
        let expected = Slot::Granted {
            number: grant.number,
        };
        // Granted slots always belong to the latest handover.
        if *slot != expected || grant.handover != self.handover {
            return Err(InvalidMessage::NotGranted(grant));
        }
        *slot = Slot::Retained;
        self.granted -= 1;
        Ok(())
    }

    /// Takes back a slot whose last lease has ended.
    pub fn release(&mut self, slot: u32) {
        debug_assert_eq!(self.slots[slot as usize], Slot::Retained);
        self.slots[slot as usize] = Slot::Free;
        self.free.push(slot);
    }

    pub fn reclaim_granted(&mut self) {
        for (index, slot) in (0..).zip(&mut self.slots) {
            if matches!(slot, Slot::Granted { .. }) {
                *slot = Slot::Free;
                self.free.push(index);
            }
        }
        self.granted = 0;
    }

    pub fn usage(&self) -> Usage {
        let free = self.free.len() as u32;
        Usage {
            free,
            granted: self.granted,
            retained: self.slots.len() as u32 - free - self.granted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug)]
    enum Step {
        Grant,
        /// Returns one of the grants issued so far, possibly again.
        Retain(usize),
        Invent(GrantId),
        Release(usize),
        PeerDied,
        HandOver,
    }

    fn step() -> impl Strategy<Value = Step> {
        let invented = (6_u128..9, 0_u64..4, 0_u32..7, 0_u64..40);
        let invented = invented.prop_map(|(pool, handover, slot, number)| {
            Step::Invent(GrantId {
                pool: PoolId::from_bits(pool),
                handover,
                slot,
                number,
            })
        });
        prop_oneof![
            6 => Just(Step::Grant),
            6 => any::<usize>().prop_map(Step::Retain),
            2 => invented,
            5 => any::<usize>().prop_map(Step::Release),
            1 => Just(Step::PeerDied),
            2 => Just(Step::HandOver),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: if cfg!(miri) { 16 } else { 1000 },
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_slot_has_one_owner_whatever_the_peer_sends(
            steps in proptest::collection::vec(step(), 1..120)
        ) {
            const SLOTS: u32 = 5;
            let id = PoolId::from_bits(7);
            let mut ledger = Ledger::new(id, SLOTS);
            let mut issued = Vec::new();
            let mut handovers = 0;
            let mut held = BTreeMap::new();
            let mut retained = Vec::new();
            for step in steps {
                match step {
                    Step::Grant => match ledger.grant() {
                        Some(grant) => {
                            prop_assert!(!retained.contains(&grant.slot));
                            prop_assert_eq!(grant.handover, handovers);
                            prop_assert_eq!(held.insert(grant.slot, grant), None);
                            issued.push(grant);
                        }
                        None => prop_assert_eq!(held.len() + retained.len(), 5),
                    },
                    Step::Retain(_) if issued.is_empty() => {}
                    Step::Retain(pick) => {
                        let grant = issued[pick % issued.len()];
                        if held.get(&grant.slot) == Some(&grant) {
                            held.remove(&grant.slot);
                            retained.push(grant.slot);
                            prop_assert_eq!(ledger.retain(grant), Ok(()));
                        } else {
                            prop_assert_eq!(
                                ledger.retain(grant),
                                Err(InvalidMessage::NotGranted(grant))
                            );
                        }
                    }
                    Step::Invent(grant) => {
                        let expected = if grant.pool != id {
                            Err(InvalidMessage::OtherPool { current: id, grant })
                        } else if grant.slot >= SLOTS {
                            Err(InvalidMessage::NoSuchSlot { slots: SLOTS, grant })
                        } else if held.get(&grant.slot) == Some(&grant) {
                            held.remove(&grant.slot);
                            retained.push(grant.slot);
                            Ok(())
                        } else {
                            Err(InvalidMessage::NotGranted(grant))
                        };
                        prop_assert_eq!(ledger.retain(grant), expected);
                    }
                    Step::Release(_) if retained.is_empty() => {}
                    Step::Release(pick) => {
                        let slot = retained.swap_remove(pick % retained.len());
                        ledger.release(slot);
                    }
                    Step::HandOver if held.is_empty() => {
                        handovers += 1;
                        prop_assert_eq!(ledger.start_handover(), Ok(handovers));
                    }
                    Step::HandOver => {
                        prop_assert_eq!(ledger.start_handover(), Err(held.len() as u32));
                    }
                    Step::PeerDied => {
                        ledger.reclaim_granted();
                        held.clear();
                    }
                }
                let (granted, retained) = (held.len() as u32, retained.len() as u32);
                prop_assert_eq!(
                    ledger.usage(),
                    Usage { free: SLOTS - granted - retained, granted, retained }
                );
            }
        }
    }
}
