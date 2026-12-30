//! Client-side touchpad scroll momentum for Wayland.
//!
//! Wayland compositors report finger motion and `wl_pointer.axis_stop` when
//! fingers lift, leaving post-release inertia to the client. Release velocity
//! is the typical speed of the last few movements, decelerated along a velocity-matched cubic Bézier curve, and boosted across
//! rapid same-direction flicks.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use calloop::{LoopHandle, RegistrationToken};
use gpui::{Modifiers, Pixels, Point, Size, point, px};

use super::window::WaylandWindowStatePtr;

/// Bits of the `wl_pointer` axes, as the compositor names them.
pub(super) const VERTICAL_AXIS: u8 = 1;
pub(super) const HORIZONTAL_AXIS: u8 = 2;

/// What a fling needs from a window. A trait so that the tests need none.
pub(super) trait FlingWindow: Clone {
    fn size(&self) -> Size<Pixels>;
    fn is_same(&self, other: &Self) -> bool;
}

impl FlingWindow for WaylandWindowStatePtr {
    fn size(&self) -> Size<Pixels> {
        self.content_size()
    }

    fn is_same(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}

pub(super) struct FlingTick<W = WaylandWindowStatePtr> {
    pub(super) window: W,
    pub(super) delta: Point<Pixels>,
    pub(super) modifiers: Modifiers,
}

pub(super) struct ScrollMomentum<W = WaylandWindowStatePtr> {
    loop_handle: LoopHandle<'static, ()>,
    velocity: VelocityTracker,
    /// The axes that moved in this gesture and have not stopped yet.
    moving_axes: u8,
    active: Option<ActiveFling<W>>,
    boost: Option<FlingBoost>,
    fallback_timer: Option<RegistrationToken>,
}

impl<W: FlingWindow> ScrollMomentum<W> {
    const MAX_FLING_VIEWPORTS: f64 = 3.0;

    pub(super) fn new(loop_handle: LoopHandle<'static, ()>) -> Self {
        Self {
            loop_handle,
            velocity: VelocityTracker::default(),
            moving_axes: 0,
            active: None,
            boost: None,
            fallback_timer: None,
        }
    }

    pub(super) fn is_active_on(&self, window: &W) -> bool {
        self.active
            .as_ref()
            .is_some_and(|fling| fling.window.is_same(window))
    }

    pub(super) fn last_tick(&self) -> Option<Instant> {
        self.active.as_ref().map(|fling| fling.last_tick)
    }

    pub(super) fn set_fallback_timer(&mut self, token: Option<RegistrationToken>) {
        self.fallback_timer = token;
    }

    pub(super) fn clear_fallback_timer(&mut self) {
        self.fallback_timer = None;
    }

    /// Takes one `wl_pointer.frame` of finger scrolling: its movement, if any,
    /// with the axes that moved, and the axes that stopped. True when the last
    /// moving axis has stopped, so the fingers have lifted. A stop can be in
    /// the frame of the last movement: the caller delivers that movement first.
    pub(super) fn finger_frame(
        &mut self,
        motion: Option<(u32, Point<Pixels>, u8)>,
        stopped_axes: u8,
    ) -> bool {
        if let Some((time_ms, delta, axes)) = motion {
            // An axis of an older gesture that never got its stop is forgotten.
            if self.velocity.has_rested(time_ms) {
                self.moving_axes = 0;
            }
            self.moving_axes |= axes;
            self.record_scroll(time_ms, delta);
        }
        let was_moving = self.moving_axes != 0;
        self.moving_axes &= !stopped_axes;
        was_moving && self.moving_axes == 0
    }

    fn record_scroll(&mut self, time_ms: u32, delta: Point<Pixels>) {
        self.catch(time_ms);
        self.velocity.push(time_ms, delta);
        self.boost = self
            .boost
            .take()
            .and_then(|mut boost| boost.continues_with(time_ms, delta).then_some(boost));
    }

    pub(super) fn catch(&mut self, time_ms: u32) {
        if let Some(fling) = self.active.take() {
            self.remove_timer();
            self.boost = fling.into_boost(time_ms);
        }
    }

    pub(super) fn cancel(&mut self) {
        self.active = None;
        self.boost = None;
        self.remove_timer();
    }

    pub(super) fn reset(&mut self) {
        self.cancel();
        self.velocity.clear();
        self.moving_axes = 0;
    }

    /// Every scroll event sets the window's modifiers, so a fling must not
    /// outlive the ones it started with.
    pub(super) fn cancel_if_modifiers_changed(&mut self, modifiers: Modifiers) {
        if self
            .active
            .as_ref()
            .is_some_and(|fling| fling.modifiers != modifiers)
        {
            self.cancel();
        }
    }

    pub(super) fn cancel_if_window(&mut self, window: &W) {
        if self.is_active_on(window) {
            self.cancel();
        }
    }

    pub(super) fn cancel_if_pointer_moved(&mut self, position: Point<Pixels>) {
        if self
            .active
            .as_ref()
            .is_some_and(|fling| fling.exceeds_pointer_slop(position))
        {
            self.cancel();
        }
    }

    pub(super) fn start(
        &mut self,
        window: W,
        time_ms: u32,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) -> bool {
        let velocity = self.velocity.take_velocity(time_ms);
        let boost = self.boost.take();
        self.cancel();

        let (velocity, boost_scale) = apply_boost(velocity, boost, time_ms, modifiers);
        let viewport = window.size();
        let max_distance = point(
            viewport.width.to_f64() * Self::MAX_FLING_VIEWPORTS * boost_scale,
            viewport.height.to_f64() * Self::MAX_FLING_VIEWPORTS * boost_scale,
        );
        let Some(curve) = FlingCurve::new(velocity, max_distance) else {
            return false;
        };

        let now = Instant::now();
        self.active = Some(ActiveFling {
            window,
            modifiers,
            start_position: position,
            start_velocity: velocity,
            started_at: now,
            last_tick: now,
            curve,
        });
        true
    }

    pub(super) fn advance(&mut self, now: Instant) -> Option<FlingTick<W>> {
        let fling = self.active.as_mut()?;
        fling.last_tick = now;
        let (delta, progress) = fling
            .curve
            .advance(now.saturating_duration_since(fling.started_at));
        let tick = FlingTick {
            window: fling.window.clone(),
            delta,
            modifiers: fling.modifiers,
        };
        if progress == FlingProgress::Finished {
            // Leave the fallback timer to drop itself; advance() may run inside its callback.
            self.active = None;
        }
        Some(tick)
    }

    fn remove_timer(&mut self) {
        if let Some(timer) = self.fallback_timer.take() {
            self.loop_handle.remove(timer);
        }
    }
}

struct ActiveFling<W> {
    window: W,
    /// Captured at release so pressing Ctrl mid-fling does not zoom.
    modifiers: Modifiers,
    start_position: Point<Pixels>,
    start_velocity: Point<f64>,
    started_at: Instant,
    last_tick: Instant,
    curve: FlingCurve,
}

impl<W> ActiveFling<W> {
    const POINTER_CANCEL_SLOP_PX: f64 = 8.0;

    fn exceeds_pointer_slop(&self, position: Point<Pixels>) -> bool {
        (position - self.start_position).magnitude() > Self::POINTER_CANCEL_SLOP_PX
    }

    fn into_boost(self, time_ms: u32) -> Option<FlingBoost> {
        (magnitude(self.curve.last_velocity) >= FlingBoost::MIN_FLING_SPEED_PX_PER_SEC).then_some(
            FlingBoost {
                velocity: self.start_velocity,
                modifiers: self.modifiers,
                last_time_ms: time_ms,
                caught_at_ms: time_ms,
                received_scroll: false,
            },
        )
    }
}

struct ScrollSample {
    interval_ms: u32,
    delta: Point<Pixels>,
}

#[derive(Default)]
struct VelocityTracker {
    /// Newest first.
    samples: VecDeque<ScrollSample>,
    last_time_ms: Option<u32>,
}

impl VelocityTracker {
    /// Enough to cover the span below at 7 ms between events.
    const MAX_SAMPLES: usize = 8;
    /// The release speed is taken from the newest movements that cover at
    /// least this long, so that one odd event does not decide it.
    const SPAN_MS: u32 = 40;
    const MIN_SPEEDS: usize = 3;
    /// A speed below this share of an older one counts as slower. 7 and 8 ms
    /// of the same movement differ by less.
    const SLOWER: f64 = 0.8;
    /// Fingers that send nothing for longer than this have come to rest. The
    /// same gap as `VELOCITY_ASSUME_STOPPED_GAP` of gpui's touch recognizer.
    const STOPPED_GAP_MS: u32 = 40;

    fn clear(&mut self) {
        self.samples.clear();
        self.last_time_ms = None;
    }

    fn push(&mut self, time_ms: u32, delta: Point<Pixels>) {
        // The first event only establishes the baseline timestamp.
        if let Some(prev_time_ms) = self.last_time_ms.replace(time_ms) {
            if self.samples.len() >= Self::MAX_SAMPLES {
                self.samples.pop_back();
            }
            self.samples.push_front(ScrollSample {
                interval_ms: time_ms.wrapping_sub(prev_time_ms),
                delta,
            });
        }
    }

    fn has_rested(&self, time_ms: u32) -> bool {
        self.last_time_ms
            .is_none_or(|last| time_ms.wrapping_sub(last) > Self::STOPPED_GAP_MS)
    }

    fn take_velocity(&mut self, release_time_ms: u32) -> Point<f64> {
        let speeds = if self.has_rested(release_time_ms) {
            Vec::new()
        } else {
            self.latest_speeds()
        };
        self.clear();

        let x: Vec<f64> = speeds.iter().map(|speed| speed.x).collect();
        let y: Vec<f64> = speeds.iter().map(|speed| speed.y).collect();
        point(Self::release_speed(&x), Self::release_speed(&y))
    }

    /// The speeds of the newest movements, newest first. Events of the same
    /// millisecond count as one movement.
    fn latest_speeds(&self) -> Vec<Point<f64>> {
        let mut speeds = Vec::new();
        let mut delta = Point::<f64>::default();
        let mut span_ms = 0;
        for sample in &self.samples {
            // Movement from before a rest says nothing about the release.
            if sample.interval_ms > Self::STOPPED_GAP_MS {
                break;
            }
            delta += sample.delta.map(Pixels::to_f64);
            if sample.interval_ms == 0 {
                continue;
            }
            speeds.push(delta * (1000.0 / f64::from(sample.interval_ms)));
            delta = Point::default();
            span_ms += sample.interval_ms;
            if speeds.len() >= Self::MIN_SPEEDS && span_ms >= Self::SPAN_MS {
                break;
            }
        }
        speeds
    }

    /// One axis of the release velocity, from its speeds, newest first.
    ///
    /// The median ignores a single zero, reversed or late event. Fingers that
    /// slow down before lifting show two slower movements in a row, and then the
    /// newest speed counts, so the content does not jump ahead.
    fn release_speed(speeds: &[f64]) -> f64 {
        let (newest, second) = match speeds {
            [] => return 0.0,
            [only] => return *only,
            [newest, second, ..] => (*newest, *second),
        };
        let mut sorted = speeds.to_vec();
        sorted.sort_by(f64::total_cmp);
        let middle = sorted.len() / 2;
        let median = if sorted.len().is_multiple_of(2) {
            (sorted[middle - 1] + sorted[middle]) / 2.0
        } else {
            sorted[middle]
        };

        if let Some(&third) = speeds.get(2) {
            let slower =
                |speed: f64| speed * third.signum() < third.abs() * Self::SLOWER && third != 0.0;
            if slower(newest) && slower(second) {
                return no_faster_than(median, newest);
            }
        }
        // While speeding up or slowing down gently, both newest movements are on
        // one side of the median; then the one nearer to it counts.
        if newest * median > 0.0 && second * median > 0.0 {
            let slow = newest.abs().min(second.abs());
            let fast = newest.abs().max(second.abs());
            median.abs().clamp(slow, fast).copysign(median)
        } else {
            median
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlingProgress {
    Active,
    Finished,
}

struct FlingCurve {
    distance: Point<f64>,
    duration_secs: f64,
    control_1: Point<f64>,
    elapsed_secs: f64,
    emitted: Point<f64>,
    last_velocity: Point<f64>,
}

impl FlingCurve {
    const DISTANCE_DECELERATION_PX_PER_SEC2: f64 = 2645.664;
    const DURATION_DECELERATION_PX_PER_SEC2: f64 = 2300.0;
    const MAX_DURATION_SECS: f64 = 2.0;
    const CONTROL_1_X: f64 = 0.2;
    const CONTROL_2: Point<f64> = Point { x: 0.55, y: 1.0 };

    fn new(velocity: Point<f64>, max_distance: Point<f64>) -> Option<Self> {
        let axis_distance = |v: f64, limit: f64| {
            (v * v / (2.0 * Self::DISTANCE_DECELERATION_PX_PER_SEC2))
                .min(limit)
                .copysign(v)
        };
        let distance = point(
            axis_distance(velocity.x, max_distance.x),
            axis_distance(velocity.y, max_distance.y),
        );

        let (dominant_speed, dominant_distance) = if velocity.y.abs() >= velocity.x.abs() {
            (velocity.y.abs(), distance.y.abs())
        } else {
            (velocity.x.abs(), distance.x.abs())
        };
        // `f64::min` drops a NaN, so the other axis would turn into the limit.
        if !velocity.x.is_finite() || !velocity.y.is_finite() || dominant_distance < 1.0 {
            return None;
        }

        let duration_secs =
            (dominant_speed / Self::DURATION_DECELERATION_PX_PER_SEC2).min(Self::MAX_DURATION_SECS);
        let initial_slope = dominant_speed * duration_secs / dominant_distance;
        let control_1 = if initial_slope * Self::CONTROL_1_X < 1.0 {
            point(Self::CONTROL_1_X, initial_slope * Self::CONTROL_1_X)
        } else {
            point(1.0 / initial_slope, 1.0)
        };

        Some(Self {
            distance,
            duration_secs,
            control_1,
            elapsed_secs: 0.0,
            emitted: Point::default(),
            last_velocity: velocity,
        })
    }

    fn progress(&self, normalized_time: f64) -> f64 {
        let cubic = |t: f64, p1: f64, p2: f64| {
            let inv = 1.0 - t;
            3.0 * inv * inv * t * p1 + 3.0 * inv * t * t * p2 + t * t * t
        };

        // x(t) is strictly increasing on [0, 1]; 32 bisection steps invert it.
        let (mut low, mut high) = (0.0, 1.0);
        for _ in 0..32 {
            let mid = 0.5 * (low + high);
            if cubic(mid, self.control_1.x, Self::CONTROL_2.x) < normalized_time {
                low = mid;
            } else {
                high = mid;
            }
        }
        cubic(low, self.control_1.y, Self::CONTROL_2.y)
    }

    fn advance(&mut self, elapsed: Duration) -> (Point<Pixels>, FlingProgress) {
        let elapsed_secs = elapsed.as_secs_f64();
        let state = if elapsed_secs < self.duration_secs {
            FlingProgress::Active
        } else {
            FlingProgress::Finished
        };
        let progress = match state {
            FlingProgress::Active => self.progress(elapsed_secs / self.duration_secs),
            FlingProgress::Finished => 1.0,
        };

        let total = self.distance * progress;
        let delta = total - self.emitted;
        let dt = elapsed_secs - self.elapsed_secs;
        if dt > 0.0 {
            self.last_velocity = delta / dt;
        }
        self.elapsed_secs = elapsed_secs;
        self.emitted = total;

        (delta.map(|v| px(v as f32)), state)
    }
}

struct FlingBoost {
    velocity: Point<f64>,
    modifiers: Modifiers,
    last_time_ms: u32,
    /// When the fingers caught the fling.
    caught_at_ms: u32,
    received_scroll: bool,
}

/// Only a real flick adds to the last one: it follows at once, goes the same
/// way, is short and is fast. The speed floors and the 50 ms between events are
/// those of Chromium's fling booster (`fling_booster.cc`).
impl FlingBoost {
    const MIN_FLING_SPEED_PX_PER_SEC: f64 = 350.0;
    const MIN_SCROLL_SPEED_PX_PER_SEC: f64 = 150.0;
    const TIMEOUT_MS: u32 = 50;
    /// Fingers that stay longer than this are dragging, not flicking.
    const MAX_GESTURE_MS: u32 = 200;
    /// Each flick adds its speed to the last one; this ends the growth.
    const MAX_SPEED_PX_PER_SEC: f64 = 30_000.0;

    fn continues_with(&mut self, time_ms: u32, delta: Point<Pixels>) -> bool {
        let interval_ms = time_ms.wrapping_sub(self.last_time_ms);
        let delta = delta.map(Pixels::to_f64);
        if interval_ms > Self::TIMEOUT_MS || dot(self.velocity, delta) <= 0.0 {
            return false;
        }
        if self.received_scroll
            && interval_ms > 0
            && magnitude(delta) * 1000.0 / f64::from(interval_ms)
                < Self::MIN_SCROLL_SPEED_PX_PER_SEC
        {
            return false;
        }
        self.last_time_ms = time_ms;
        self.received_scroll = true;
        true
    }

    fn applies_to(&self, time_ms: u32, velocity: Point<f64>, modifiers: Modifiers) -> bool {
        self.received_scroll
            && time_ms.wrapping_sub(self.caught_at_ms) <= Self::MAX_GESTURE_MS
            && time_ms.wrapping_sub(self.last_time_ms) <= Self::TIMEOUT_MS
            && self.modifiers == modifiers
            && dot(self.velocity, velocity) > 0.0
            && magnitude(velocity) >= Self::MIN_FLING_SPEED_PX_PER_SEC
    }
}

fn apply_boost(
    velocity: Point<f64>,
    boost: Option<FlingBoost>,
    time_ms: u32,
    modifiers: Modifiers,
) -> (Point<f64>, f64) {
    let Some(boost) = boost.filter(|b| b.applies_to(time_ms, velocity, modifiers)) else {
        return (velocity, 1.0);
    };
    let max_axis = |v: Point<f64>| v.x.abs().max(v.y.abs());
    let limit = FlingBoost::MAX_SPEED_PX_PER_SEC;
    let combined = (velocity + boost.velocity).map(|v| v.clamp(-limit, limit));
    (combined, max_axis(combined) / max_axis(velocity))
}

/// `fitted`, limited to the speed and direction of `latest`.
fn no_faster_than(fitted: f64, latest: f64) -> f64 {
    if fitted * latest <= 0.0 {
        return 0.0;
    }
    fitted.abs().min(latest.abs()).copysign(fitted)
}

fn dot(a: Point<f64>, b: Point<f64>) -> f64 {
    a.x * b.x + a.y * b.y
}

fn magnitude(v: Point<f64>) -> f64 {
    dot(v, v).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNLIMITED: Point<f64> = Point {
        x: f64::MAX,
        y: f64::MAX,
    };

    fn velocity_of(events: &[(u32, f32)], release_time_ms: u32) -> Point<f64> {
        let mut tracker = VelocityTracker::default();
        for &(time_ms, y) in events {
            tracker.push(time_ms, point(px(0.0), px(y)));
        }
        tracker.take_velocity(release_time_ms)
    }

    #[test]
    fn steady_scroll_releases_at_its_own_speed() {
        let events = [
            (0, -10.0),
            (10, -10.0),
            (20, -10.0),
            (30, -10.0),
            (40, -10.0),
        ];
        let velocity = velocity_of(&events, 50);
        assert_eq!(velocity.x, 0.0);
        assert!((velocity.y + 1000.0).abs() < 0.01, "{velocity:?}");
    }

    #[test]
    fn timestamps_may_wrap() {
        let velocity = velocity_of(&[(u32::MAX - 9, 10.0), (0, 10.0), (10, 10.0)], 20);
        assert!((velocity.y - 1000.0).abs() < 0.01, "{velocity:?}");
    }

    #[test]
    fn resting_before_release_does_not_fling() {
        let velocity = velocity_of(&[(0, 10.0), (10, 10.0), (20, 10.0)], 300);
        assert_eq!(velocity, Point::default());
        assert!(FlingCurve::new(velocity, UNLIMITED).is_none());
    }

    #[test]
    fn lone_event_and_simultaneous_events_do_not_fling() {
        assert_eq!(velocity_of(&[(0, 10.0)], 5), Point::default());
        assert_eq!(velocity_of(&[(5, 10.0), (5, 10.0)], 5), Point::default());
    }

    #[test]
    fn release_clears_recorded_samples() {
        let mut tracker = VelocityTracker::default();
        tracker.push(0, point(px(0.0), px(10.0)));
        tracker.push(10, point(px(0.0), px(10.0)));
        assert!(tracker.take_velocity(20).y > 0.0);
        assert_eq!(tracker.take_velocity(20), Point::default());
    }

    #[test]
    fn resting_for_longer_than_the_gap_does_not_fling() {
        let events = [(0, 10.0), (10, 10.0), (20, 10.0)];
        assert!(velocity_of(&events, 60).y > 0.0);
        assert_eq!(velocity_of(&events, 61), Point::default());
    }

    #[test]
    fn movement_before_a_pause_is_not_counted() {
        let velocity = velocity_of(&[(0, 1.0), (10, 1.0), (100, 10.0), (110, 10.0)], 115);
        assert!((velocity.y - 1000.0).abs() < 0.01, "{velocity:?}");
    }

    /// Speed of a gesture that stops 6 ms after its last movement. Each entry
    /// is the time since the one before and the movement.
    fn release_speed_of(movements: &[(u32, f32)]) -> f64 {
        let mut time_ms = 0;
        let events: Vec<_> = movements
            .iter()
            .map(|&(interval_ms, y)| {
                time_ms += interval_ms;
                (time_ms, y)
            })
            .collect();
        velocity_of(&events, time_ms + 6).y
    }

    #[test]
    fn one_odd_event_does_not_spoil_a_flick() {
        let cases: &[(&str, &[(u32, f32)], f64)] = &[
            (
                "7 ms",
                &[(0, 14.0), (7, 14.0), (7, 14.0), (7, 14.0), (7, 14.0)],
                2000.0,
            ),
            (
                "16 ms",
                &[(0, 32.0), (16, 32.0), (16, 32.0), (16, 32.0)],
                2000.0,
            ),
            (
                "jitter",
                &[(0, 20.0), (8, 20.0), (8, 20.0), (8, 20.0), (8, -0.3)],
                2500.0,
            ),
            (
                "forward jitter",
                &[(0, 20.0), (8, 20.0), (8, 20.0), (8, 20.0), (8, 0.3)],
                2500.0,
            ),
            (
                "sideways last",
                &[(0, 20.0), (8, 20.0), (8, 20.0), (8, 20.0), (8, 0.0)],
                2500.0,
            ),
            (
                "late last",
                &[(0, 20.0), (8, 20.0), (8, 20.0), (8, 20.0), (30, 20.0)],
                2500.0,
            ),
            (
                "late before",
                &[(0, 20.0), (8, 20.0), (8, 20.0), (30, 20.0), (8, 20.0)],
                2500.0,
            ),
            (
                "7 and 8 ms",
                &[(0, 20.0), (7, 20.0), (8, 20.0), (7, 20.0), (8, 20.0)],
                2500.0,
            ),
            (
                "speeding up",
                &[(0, 8.0), (8, 12.0), (8, 16.0), (8, 20.0), (8, 24.0)],
                2500.0,
            ),
        ];
        for &(name, movements, expected) in cases {
            let speed = release_speed_of(movements);
            // 7 and 8 ms of the same movement read as speeds 14 % apart.
            assert!(
                (speed - expected).abs() < expected * 0.08,
                "{name}: {speed}"
            );
        }
    }

    #[test]
    fn slowing_fingers_release_no_faster_than_they_last_moved() {
        let cases: &[(&[(u32, f32)], f64)] = &[
            (&[(0, 20.0), (10, 20.0), (10, 10.0), (10, 2.0)], 200.0),
            (
                &[(0, 20.0), (8, 20.0), (8, 20.0), (8, 2.0), (8, 2.0)],
                250.0,
            ),
            (
                &[
                    (0, 20.0),
                    (8, 20.0),
                    (8, 16.0),
                    (8, 12.0),
                    (8, 8.0),
                    (8, 4.0),
                ],
                500.0,
            ),
            (
                &[(0, 32.0), (16, 32.0), (16, 32.0), (16, 8.0), (16, 4.0)],
                250.0,
            ),
        ];
        for &(movements, newest) in cases {
            let speed = release_speed_of(movements);
            assert!((speed - newest).abs() < 1.0, "{movements:?}: {speed}");
        }
    }

    #[test]
    fn a_gentle_slow_down_releases_little_above_the_last_speed() {
        for share in [0.85_f32, 0.9] {
            let movements: Vec<(u32, f32)> = (0..6).map(|n| (8, 20.0 * share.powi(n))).collect();
            let last = f64::from(20.0 * share.powi(5)) / 0.008;
            let speed = release_speed_of(&movements);
            assert!(
                speed >= last && speed <= last * 1.2,
                "{share}: {speed}, {last}"
            );
        }
    }

    #[test]
    fn events_of_the_same_millisecond_are_one_movement() {
        let velocity = velocity_of(&[(0, 10.0), (10, 10.0), (20, 5.0), (20, 5.0)], 25);
        assert!((velocity.y - 1000.0).abs() < 0.01, "{velocity:?}");
    }

    #[test]
    fn reversing_fingers_do_not_fling_backwards() {
        for back in [-2.0, -10.0] {
            let events = [(0, 10.0), (10, 10.0), (20, 10.0), (30, back), (40, back)];
            let speed = velocity_of(&events, 45).y;
            assert!(speed <= 0.0, "{back}: {speed}");
        }
    }

    #[derive(Clone)]
    struct FakeWindow;

    impl FlingWindow for FakeWindow {
        fn size(&self) -> Size<Pixels> {
            gpui::size(px(1000.0), px(800.0))
        }

        fn is_same(&self, _: &Self) -> bool {
            true
        }
    }

    struct Touchpad {
        momentum: ScrollMomentum<FakeWindow>,
        _event_loop: calloop::EventLoop<'static, ()>,
    }

    impl Touchpad {
        fn new() -> Self {
            let event_loop = calloop::EventLoop::try_new().unwrap();
            Self {
                momentum: ScrollMomentum::new(event_loop.handle()),
                _event_loop: event_loop,
            }
        }

        fn frame(&mut self, motion: Option<(u32, f32, u8)>, stopped: u8) -> bool {
            let motion = motion.map(|(time_ms, y, axes)| (time_ms, point(px(0.0), px(y)), axes));
            self.momentum.finger_frame(motion, stopped)
        }

        fn lift(&mut self, time_ms: u32) -> f64 {
            assert!(self.frame(None, VERTICAL_AXIS));
            self.momentum
                .start(FakeWindow, time_ms, Point::default(), Modifiers::default());
            self.momentum
                .active
                .as_ref()
                .map_or(0.0, |fling| fling.start_velocity.y)
        }

        /// Fingers move `count` times, 8 ms apart, from `from_ms`, then lift.
        fn swipe(&mut self, from_ms: u32, count: u32, delta: f32) -> f64 {
            let mut time_ms = from_ms;
            for step in 0..count {
                time_ms = from_ms + step * 8;
                self.frame(Some((time_ms, delta, VERTICAL_AXIS)), 0);
            }
            self.lift(time_ms + 4)
        }
    }

    #[test]
    fn quick_flicks_add_up() {
        let mut touchpad = Touchpad::new();
        assert_eq!(touchpad.swipe(1000, 4, 16.0), 2000.0);
        assert_eq!(touchpad.swipe(1100, 4, 16.0), 4000.0);
        assert_eq!(touchpad.swipe(1200, 4, 16.0), 6000.0);
    }

    #[test]
    fn catching_a_fling_and_dragging_slowly_drops_its_speed() {
        let mut touchpad = Touchpad::new();
        touchpad.swipe(1000, 4, 64.0);
        // 400 px/s for 3 s.
        assert_eq!(touchpad.swipe(1050, 375, 3.2).round(), 400.0);
    }

    #[test]
    fn catching_a_fling_and_dragging_long_and_fast_drops_its_speed() {
        let mut touchpad = Touchpad::new();
        touchpad.swipe(1000, 4, 64.0);
        assert_eq!(touchpad.swipe(1050, 40, 16.0), 2000.0);
    }

    #[test]
    fn a_flick_the_other_way_drops_the_speed_of_the_fling() {
        let mut touchpad = Touchpad::new();
        touchpad.swipe(1000, 4, 16.0);
        assert_eq!(touchpad.swipe(1050, 4, -16.0), -2000.0);
    }

    #[test]
    fn a_fling_waits_until_every_moving_axis_has_stopped() {
        let both = VERTICAL_AXIS | HORIZONTAL_AXIS;
        let mut touchpad = Touchpad::new();
        assert!(!touchpad.frame(Some((1000, 16.0, both)), 0));
        assert!(!touchpad.frame(None, HORIZONTAL_AXIS));
        assert!(!touchpad.frame(Some((1008, 16.0, VERTICAL_AXIS)), 0));
        assert!(touchpad.frame(None, VERTICAL_AXIS));
        // A second stop, or one for an axis that never moved, releases nothing.
        assert!(!touchpad.frame(None, both));
        assert!(!touchpad.frame(Some((2000, 16.0, VERTICAL_AXIS)), HORIZONTAL_AXIS));
    }

    #[test]
    fn a_stop_in_the_frame_of_the_last_movement_counts() {
        let mut touchpad = Touchpad::new();
        touchpad.frame(Some((1000, 16.0, VERTICAL_AXIS)), 0);
        assert!(touchpad.frame(Some((1008, 16.0, VERTICAL_AXIS)), VERTICAL_AXIS));
    }

    #[test]
    fn an_axis_without_a_stop_is_forgotten_after_a_rest() {
        let mut touchpad = Touchpad::new();
        touchpad.frame(Some((1000, 16.0, HORIZONTAL_AXIS)), 0);
        touchpad.frame(Some((2000, 16.0, VERTICAL_AXIS)), 0);
        assert!(touchpad.frame(None, VERTICAL_AXIS));
    }

    #[test]
    fn changed_modifiers_end_the_fling() {
        let mut touchpad = Touchpad::new();
        touchpad.swipe(1000, 4, 16.0);
        touchpad
            .momentum
            .cancel_if_modifiers_changed(Modifiers::default());
        assert!(touchpad.momentum.last_tick().is_some());
        touchpad
            .momentum
            .cancel_if_modifiers_changed(Modifiers::control());
        assert!(touchpad.momentum.last_tick().is_none());
    }

    #[test]
    fn non_finite_velocity_does_not_fling() {
        for velocity in [
            point(f64::NAN, 1000.0),
            point(1000.0, f64::NAN),
            point(1000.0, f64::INFINITY),
        ] {
            assert!(FlingCurve::new(velocity, point(3000.0, 2000.0)).is_none());
        }
    }

    #[test]
    fn repeated_flicks_stop_adding_up_at_the_limit() {
        assert_eq!(
            boosted_speed(
                &[(100, 5.0), (108, 5.0)],
                116,
                29_000.0,
                Modifiers::default()
            ),
            FlingBoost::MAX_SPEED_PX_PER_SEC
        );
    }

    fn total_distance(mut curve: FlingCurve, step_ms: u64) -> Point<Pixels> {
        let mut total = Point::default();
        for step in 1.. {
            let (delta, progress) = curve.advance(Duration::from_millis(step * step_ms));
            total += delta;
            if progress == FlingProgress::Finished {
                break;
            }
        }
        total
    }

    #[test]
    fn fling_starts_at_release_velocity() {
        for speed in [500.0, 2000.0, 5000.0, 20_000.0] {
            let mut curve = FlingCurve::new(point(0.0, -speed), point(3000.0, 2000.0)).unwrap();
            let (delta, progress) = curve.advance(Duration::from_millis(1));
            assert_eq!(progress, FlingProgress::Active);
            let expected = speed / 1000.0;
            assert!(
                (delta.y.to_f64() + expected).abs() < expected * 0.05,
                "{speed}: {delta:?}"
            );
        }
    }

    #[test]
    fn fling_distance_is_frame_rate_independent() {
        let distance = |step_ms| {
            let curve = FlingCurve::new(point(1000.0, -2000.0), UNLIMITED).unwrap();
            total_distance(curve, step_ms)
        };
        let (fast, slow) = (distance(4), distance(33));
        assert!((fast.y - slow.y).abs() < px(0.1), "{fast:?} {slow:?}");

        let decel = FlingCurve::DISTANCE_DECELERATION_PX_PER_SEC2;
        let expected_y = -(2000.0_f64.powi(2) / (2.0 * decel)) as f32;
        let expected_x = (1000.0_f64.powi(2) / (2.0 * decel)) as f32;
        assert!((fast.y - px(expected_y)).abs() < px(0.1), "{fast:?}");
        assert!((fast.x - px(expected_x)).abs() < px(0.1), "{fast:?}");
    }

    #[test]
    fn fling_distance_is_clamped_to_limit() {
        let curve = FlingCurve::new(point(0.0, 50_000.0), point(3000.0, 2000.0)).unwrap();
        assert!((total_distance(curve, 8).y - px(2000.0)).abs() < px(0.1));
    }

    fn sample_boost() -> FlingBoost {
        FlingBoost {
            velocity: point(0.0, 2000.0),
            modifiers: Modifiers::default(),
            last_time_ms: 100,
            caught_at_ms: 100,
            received_scroll: false,
        }
    }

    fn boosted_speed(
        events: &[(u32, f32)],
        release_time_ms: u32,
        release_velocity: f64,
        modifiers: Modifiers,
    ) -> f64 {
        let mut boost = Some(sample_boost());
        for &(time_ms, y) in events {
            boost = boost.and_then(|mut boost| {
                boost
                    .continues_with(time_ms, point(px(0.0), px(y)))
                    .then_some(boost)
            });
        }
        apply_boost(
            point(0.0, release_velocity),
            boost,
            release_time_ms,
            modifiers,
        )
        .0
        .y
    }

    #[test]
    fn repeated_flicks_accumulate_velocity() {
        assert_eq!(
            boosted_speed(&[(100, 5.0), (108, 5.0)], 116, 1000.0, Modifiers::default()),
            3000.0
        );
    }

    #[test]
    fn boost_requires_fast_same_direction_follow_up() {
        let none = Modifiers::default();
        assert_eq!(
            boosted_speed(&[(100, -5.0), (108, 5.0)], 116, 1000.0, none),
            1000.0
        );
        assert_eq!(
            boosted_speed(&[(160, 5.0), (168, 5.0)], 176, 1000.0, none),
            1000.0
        );
        assert_eq!(
            boosted_speed(&[(100, 5.0), (108, 0.5)], 116, 1000.0, none),
            1000.0
        );
        assert_eq!(
            boosted_speed(&[(100, 5.0), (108, 5.0)], 170, 1000.0, none),
            1000.0
        );
        assert_eq!(boosted_speed(&[], 110, 1000.0, none), 1000.0);
        assert_eq!(
            boosted_speed(&[(100, 5.0), (108, 5.0)], 116, 200.0, none),
            200.0
        );
        assert_eq!(
            boosted_speed(&[(100, 5.0), (108, 5.0)], 116, 1000.0, Modifiers::control()),
            1000.0
        );
    }
}
