use cam_recorder_images::{CameraPool, FilledSlot, Grant, ImageLease, ImagePool};
use cam_recorder_model::{
    CameraName::{self, Camera1, Camera2, Camera4},
    PixelFormat::{Mono8, Mono10, Mono12},
};
use proptest::prelude::*;

use crate::synthetic::{
    Sent, allocate, assert_holds, connect, fill, layout, send_filled, send_grant,
};

#[derive(Clone, Debug)]
enum Step {
    Grant,
    /// Sends one of all grants so far to the camera process again.
    RepeatGrant(usize),
    /// Fills a slot for some cameras and keeps the message.
    Fill(Vec<CameraName>),
    AbandonSlot,
    /// Delivers one of all messages so far, possibly an old one.
    Deliver(usize),
    ShareLease(usize),
    Release(usize),
    ChangeLayout(usize),
    CameraProcessEnds,
}

fn step() -> impl Strategy<Value = Step> {
    let cameras = proptest::sample::subsequence(vec![Camera1, Camera2, Camera4], 0..=3);
    prop_oneof![
        8 => Just(Step::Grant),
        3 => any::<usize>().prop_map(Step::RepeatGrant),
        8 => cameras.prop_map(Step::Fill),
        1 => Just(Step::AbandonSlot),
        9 => any::<usize>().prop_map(Step::Deliver),
        3 => any::<usize>().prop_map(Step::ShareLease),
        6 => any::<usize>().prop_map(Step::Release),
        1 => any::<usize>().prop_map(Step::ChangeLayout),
        1 => Just(Step::CameraProcessEnds),
    ]
}

const SLOTS: u32 = 4;

fn new_pool(choice: usize) -> ImagePool {
    let layouts = [
        layout(&[
            (Camera1, 13, 9, Mono8),
            (Camera2, 40, 3, Mono10),
            (Camera4, 7, 70, Mono12),
        ]),
        layout(&[(Camera1, 65, 65, Mono12), (Camera4, 8, 1, Mono8)]),
        layout(&[(Camera2, 100, 50, Mono8)]),
    ];
    allocate(layouts[choice % layouts.len()].clone(), SLOTS).unwrap()
}

struct World {
    pool: ImagePool,
    camera_side: CameraPool,
    /// Every grant ever issued. Each was sent once to its camera process.
    grants: Vec<Sent<{ Grant::BYTES }>>,
    /// Every message ever made, and whether it may still be accepted.
    messages: Vec<(u64, Sent<{ FilledSlot::BYTES }>, bool)>,
    /// The pool of every group.
    generations: Vec<u64>,
    /// Leases of all generations with the group they belong to.
    leases: Vec<(u64, ImageLease)>,
    waiting: u32,
}

impl World {
    /// Groups of the current pool that some lease keeps.
    fn retained(&self) -> usize {
        let mut groups: Vec<u64> = self
            .leases
            .iter()
            .map(|(group, _)| *group)
            .filter(|&group| self.generations[group as usize] == self.pool.generation())
            .collect();
        groups.sort_unstable();
        groups.dedup();
        groups.len()
    }

    fn apply(&mut self, step: Step) -> Result<(), TestCaseError> {
        match step {
            Step::Grant => match self.pool.grant() {
                Some(grant) => {
                    let grant = send_grant(grant);
                    self.camera_side.add_grant(grant.receive()).unwrap();
                    self.grants.push(grant);
                    self.waiting += 1;
                }
                None => prop_assert_eq!(self.pool.usage().free, 0),
            },
            Step::RepeatGrant(_) if self.grants.is_empty() => {}
            Step::RepeatGrant(pick) => {
                let grant = self.grants[pick % self.grants.len()].receive();
                let id = grant.id();
                prop_assert!(self.camera_side.add_grant(grant).is_err(), "{}", id);
            }
            Step::Fill(_) | Step::AbandonSlot if self.waiting == 0 => {
                prop_assert!(self.camera_side.begin().is_err());
            }
            Step::AbandonSlot => drop(self.camera_side.begin().unwrap()),
            Step::Fill(cameras) => {
                let group = self.messages.len() as u64;
                let filled = fill(&self.camera_side, group, &cameras);
                self.messages.push((group, send_filled(filled), true));
                self.generations.push(self.pool.generation());
                self.waiting -= 1;
            }
            Step::Deliver(_) if self.messages.is_empty() => {}
            Step::Deliver(pick) => {
                let pick = pick % self.messages.len();
                let (group, message, open) = &mut self.messages[pick];
                let lease = self.pool.accept(message.receive());
                prop_assert_eq!(lease.is_ok(), *open);
                *open = false;
                self.leases.extend(lease.ok().map(|lease| (*group, lease)));
            }
            Step::ShareLease(_) | Step::Release(_) if self.leases.is_empty() => {}
            Step::ShareLease(pick) => {
                let shared = self.leases[pick % self.leases.len()].clone();
                self.leases.push(shared);
            }
            Step::Release(pick) => {
                self.leases.swap_remove(pick % self.leases.len());
            }
            Step::ChangeLayout(choice) => {
                self.pool = new_pool(choice);
                self.restart_camera_side();
            }
            Step::CameraProcessEnds => {
                self.pool.reclaim_granted();
                self.restart_camera_side();
            }
        }
        Ok(())
    }

    fn restart_camera_side(&mut self) {
        self.camera_side = connect(&self.pool);
        self.waiting = 0;
        for (_, _, open) in &mut self.messages {
            *open = false;
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn retained_images_never_change(steps in proptest::collection::vec(step(), 1..80)) {
        let pool = new_pool(0);
        let mut world = World {
            camera_side: connect(&pool),
            pool,
            grants: Vec::new(),
            messages: Vec::new(),
            generations: Vec::new(),
            leases: Vec::new(),
            waiting: 0,
        };
        for step in steps {
            world.apply(step)?;
            for (group, lease) in &world.leases {
                assert_holds(lease, *group);
            }
            let usage = world.pool.usage();
            prop_assert_eq!(usage.retained as usize, world.retained());
            prop_assert_eq!(usage.free + usage.granted + usage.retained, SLOTS);
        }
        world.leases.clear();
        world.pool.reclaim_granted();
        prop_assert_eq!(world.pool.usage().free, SLOTS);
    }
}
