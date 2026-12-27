//! What is known about one output while several threads switch it.

/// The knowledge about an output, from the calls that switch it.
///
/// Only a successful call that lowers it is evidence that it is off, and only if no
/// call that raises it could have had its effect afterwards. A call has its effect at
/// any moment between its begin and its end, also if it fails.
///
/// | Event | Afterwards |
/// | --- | --- |
/// | Raising begins, only while it is known to be off | not known to be off |
/// | Raising ends, with or without success | the same |
/// | Lowering begins, or fails | the same |
/// | Lowering succeeds, no raising ran or began since its begin | off |
/// | Lowering succeeds in any other case | the same |
///
/// So an output that one thread has raised is off again only after a call that began
/// when this thread was done. A call that never returns keeps it unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Switch {
    is_off: bool,
    /// A call that raises it has begun and not ended.
    raising: bool,
    /// How many of these calls have begun.
    raised: u64,
}

/// A call that lowers the output has begun.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct Lowering {
    /// `None` if the output was being raised, so that the call proves nothing.
    raised: Option<u64>,
}

impl Switch {
    /// It was read back as off before any of these calls.
    pub fn set_off(&mut self) {
        self.is_off = true;
    }

    pub fn is_off(&self) -> bool {
        self.is_off
    }

    /// Returns `false` if the output is not known to be off and must not be raised.
    pub fn begin_raising(&mut self) -> bool {
        let allowed = self.is_off;
        if allowed {
            *self = Self {
                is_off: false,
                raising: true,
                raised: self.raised + 1,
            };
        }
        allowed
    }

    pub fn end_raising(&mut self) {
        self.raising = false;
    }

    pub fn begin_lowering(&self) -> Lowering {
        Lowering {
            raised: (!self.raising).then_some(self.raised),
        }
    }

    /// Call this if the output was read back as off. Returns whether that counts.
    pub fn lowered(&mut self, lowering: Lowering) -> bool {
        let counts = lowering.raised == Some(self.raised);
        self.is_off |= counts;
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum Call {
        /// Raises the output, if that is allowed when it begins.
        Raise,
        Lower,
    }

    #[derive(Clone, Copy, Debug)]
    enum Progress {
        Waiting,
        /// It was not allowed.
        Refused,
        /// Contains the ticket of a call that lowers, and whether it had its effect.
        Runs(Option<Lowering>, bool),
        Ended,
    }

    /// The board and what this process knows, with calls on threads of their own.
    #[derive(Clone, Debug)]
    struct World {
        is_high: bool,
        switch: Switch,
        calls: Vec<(Call, Progress)>,
        history: Vec<String>,
    }

    impl World {
        /// Every world that one more event can lead to.
        fn next(&self) -> Vec<Self> {
            let mut worlds = Vec::new();
            for index in 0..self.calls.len() {
                let (call, progress) = self.calls[index];
                let mut add = |text: &str, change: &dyn Fn(&mut Self) -> Progress| {
                    let mut world = self.clone();
                    world.calls[index].1 = change(&mut world);
                    world.history.push(format!("{text} {call:?} {index}"));
                    worlds.push(world);
                };
                match progress {
                    Progress::Waiting => add("begin", &|world| match call {
                        Call::Raise if world.switch.begin_raising() => Progress::Runs(None, false),
                        Call::Raise => Progress::Refused,
                        Call::Lower => Progress::Runs(Some(world.switch.begin_lowering()), false),
                    }),
                    Progress::Runs(lowering, had_effect) => {
                        if !had_effect {
                            add("effect of", &|world| {
                                world.is_high = matches!(call, Call::Raise);
                                Progress::Runs(lowering, true)
                            });
                        }
                        add("failure of", &|world| {
                            if matches!(call, Call::Raise) {
                                world.switch.end_raising();
                            }
                            Progress::Ended
                        });
                        if had_effect {
                            add("success of", &|world| {
                                match lowering {
                                    Some(lowering) => _ = world.switch.lowered(lowering),
                                    None => world.switch.end_raising(),
                                }
                                Progress::Ended
                            });
                        }
                    }
                    Progress::Refused | Progress::Ended => {}
                }
            }
            worlds
        }

        /// Whether the output is high or can still become high by itself.
        fn is_dangerous(&self) -> bool {
            let can_raise = |&(call, progress): &(Call, Progress)| {
                matches!((call, progress), (Call::Raise, Progress::Runs(_, false)))
            };
            self.is_high || self.calls.iter().any(can_raise)
        }
    }

    /// Goes through all orders in which the calls can begin, have their effect and
    /// end.
    #[test]
    fn an_output_that_is_known_to_be_off_is_off_in_every_order_of_calls() {
        use Call::{Lower, Raise};
        let mut proven = 0;
        for calls in [vec![Raise, Lower, Lower], vec![Raise, Raise, Lower, Lower]] {
            let mut switch = Switch::default();
            switch.set_off();
            let mut worlds = vec![World {
                is_high: false,
                switch,
                calls: calls
                    .into_iter()
                    .map(|call| (call, Progress::Waiting))
                    .collect(),
                history: Vec::new(),
            }];
            while let Some(world) = worlds.pop() {
                assert!(
                    !(world.switch.is_off() && world.is_dangerous()),
                    "{:#?}",
                    world.history
                );
                proven += u64::from(world.switch.is_off() && world.switch.raised > 0);
                worlds.extend(world.next());
            }
        }
        // Lowering is of use in many of them.
        assert!(proven > 1000, "{proven}");
    }

    /// Without it, every end of a capture would need a cleanup.
    #[test]
    fn lowering_after_raising_has_ended_counts() {
        let mut switch = Switch::default();
        assert!(!switch.begin_raising(), "nothing is known yet");
        switch.set_off();
        assert!(switch.begin_raising());
        let early = switch.begin_lowering();
        switch.end_raising();
        assert!(!switch.lowered(early) && !switch.is_off());
        let late = switch.begin_lowering();
        assert!(switch.lowered(late) && switch.is_off());
    }
}
