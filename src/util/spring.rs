//! A retargetable spring, sampled at the timestamps the display hands out.
//!
//! The cards are moved on the UI thread rather than by crownui's render-thread
//! transitions, because the compositor's blur and the surface's input region are
//! taken from layout: a card animated anywhere else would leave its glass behind.
//! `motion`'s springs are closed-form, so sampling one at any instant is exact
//! and a retarget keeps both position and velocity — a card re-flowed while
//! still entering, or dismissed while still sliding, never jumps.
//!
//! The user's motion policy decides how long each move takes; under a policy
//! without motion every move lands at once.

use std::time::Duration;

use motion::{Animation, Curve, MotionPolicy};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring {
    animation: Animation<f32>,
    curve: Curve,
    policy: MotionPolicy,
}

impl Spring {
    /// At rest at `value`.
    pub fn new(value: f32, spring: motion::Spring) -> Self {
        let curve = Curve::from(spring);
        Self {
            animation: Animation::new(value, value, 0.0, Duration::ZERO, curve),
            curve,
            policy: MotionPolicy::default(),
        }
    }

    /// Plays every move from now on as `policy` says. A policy without motion
    /// also lands the move in flight.
    pub fn follow(&mut self, policy: MotionPolicy) {
        self.policy = policy;
        if !policy.allows_motion() {
            self.snap(self.target());
        }
    }

    pub fn value(&self, now: Duration) -> f32 {
        self.animation.sample(now).value
    }

    pub fn target(&self) -> f32 {
        self.animation.target()
    }

    pub fn at_rest(&self, now: Duration) -> bool {
        self.animation.sample(now).finished
    }

    /// Heads for `target` from wherever the spring is now, keeping its speed.
    pub fn set_target(&mut self, now: Duration, target: f32) {
        if self.target() == target {
            return;
        }
        match self.policy.resolve(self.curve) {
            Some(curve) => self.animation = self.animation.retarget(now, target, curve),
            None => self.snap(target),
        }
    }

    /// Heads for `target` from where the spring is now, moving at `velocity`
    /// per second — a flick handing its speed to the spring.
    pub fn launch(&mut self, now: Duration, target: f32, velocity: f32, spring: motion::Spring) {
        self.curve = Curve::from(spring);
        let from = self.value(now);
        match self.policy.resolve(self.curve) {
            Some(curve) => {
                self.animation = Animation::new(from, target, velocity, now, curve);
            }
            None => self.snap(target),
        }
    }

    /// Puts the spring at `value`, at rest.
    pub fn snap(&mut self, value: f32) {
        self.animation = Animation::new(value, value, 0.0, Duration::ZERO, self.curve);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_new_spring_is_at_rest_where_it_was_put() {
        let spring = Spring::new(4.0, motion::Spring::smooth());
        assert_eq!(spring.value(Duration::ZERO), 4.0);
        assert!(spring.at_rest(Duration::ZERO));
    }

    #[test]
    fn a_retargeted_spring_moves_continuously_and_settles_on_the_target() {
        let mut spring = Spring::new(0.0, motion::Spring::smooth());
        spring.set_target(Duration::ZERO, 100.0);
        let early = spring.value(Duration::from_millis(16));
        assert!(early > 0.0 && early < 100.0, "jumped to {early}");

        spring.set_target(Duration::from_millis(16), 50.0);
        assert!((spring.value(Duration::from_millis(16)) - early).abs() < 1e-3);
        assert_eq!(spring.value(5 * SECOND), 50.0);
        assert!(spring.at_rest(5 * SECOND));
    }

    #[test]
    fn a_policy_decides_how_far_a_move_has_come() {
        let after_40_ms = |policy| {
            let mut spring = Spring::new(0.0, motion::Spring::smooth());
            spring.follow(policy);
            spring.set_target(Duration::ZERO, 1.0);
            spring.value(Duration::from_millis(40))
        };
        let snappy = after_40_ms(MotionPolicy::Snappy);
        let standard = after_40_ms(MotionPolicy::Standard);
        let smooth = after_40_ms(MotionPolicy::Smooth);
        assert!(snappy > standard && standard > smooth);
        assert_eq!(after_40_ms(MotionPolicy::None), 1.0);
    }

    #[test]
    fn turning_motion_off_lands_a_move_in_flight_and_every_later_one() {
        let mut spring = Spring::new(0.0, motion::Spring::smooth());
        spring.set_target(Duration::ZERO, 1.0);
        let now = Duration::from_millis(16);
        assert!(!spring.at_rest(now));

        spring.follow(MotionPolicy::None);
        assert_eq!((spring.value(now), spring.at_rest(now)), (1.0, true));
        spring.launch(now, 0.0, -3.0, motion::Spring::snappy());
        assert_eq!((spring.value(now), spring.at_rest(now)), (0.0, true));

        spring.follow(MotionPolicy::Standard);
        spring.set_target(now, 1.0);
        assert!(!spring.at_rest(now), "motion did not come back");
    }

    #[test]
    fn setting_the_same_target_does_not_restart_the_motion() {
        let mut spring = Spring::new(0.0, motion::Spring::smooth());
        spring.set_target(Duration::ZERO, 1.0);
        let before = spring;
        spring.set_target(Duration::from_millis(100), 1.0);
        assert_eq!(spring, before);
    }
}
