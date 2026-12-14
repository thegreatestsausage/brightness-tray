//! Pure schedule evaluation helpers. No Windows or IO dependencies.

use crate::config::{PauseBehavior, ScheduleConfig};

const MINUTES_PER_DAY: u16 = 1440;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulePoint {
    pub minutes: u16,
    pub brightness: u8,
}

fn bad_time(s: &str) -> String {
    format!("invalid time '{s}': expected H:MM or HH:MM with hour 0..=23 and minute 0..=59")
}

pub fn parse_hhmm(s: &str) -> Result<u16, String> {
    let (hours, minutes) = s.split_once(':').ok_or_else(|| bad_time(s))?;
    if minutes.contains(':')
        || hours.is_empty()
        || hours.len() > 2
        || minutes.len() != 2
        || !hours.bytes().all(|b| b.is_ascii_digit())
        || !minutes.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad_time(s));
    }
    let h: u16 = hours.parse().map_err(|_| bad_time(s))?;
    let m: u16 = minutes.parse().map_err(|_| bad_time(s))?;
    if h > 23 || m > 59 {
        return Err(bad_time(s));
    }
    Ok(h * 60 + m)
}

pub fn format_hhmm(minutes: u16) -> String {
    let m = minutes.min(MINUTES_PER_DAY);
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// Index of the latest point at or before `now_minutes`, wrapping to the last point.
/// `points` is expected to be sorted by `minutes`.
fn prev_index(points: &[SchedulePoint], now_minutes: u16) -> Option<usize> {
    if points.is_empty() {
        return None;
    }
    let now = now_minutes % MINUTES_PER_DAY;
    if now < points[0].minutes {
        return Some(points.len() - 1);
    }
    let mut found = 0;
    for (i, point) in points.iter().enumerate() {
        if point.minutes <= now {
            found = i;
        } else {
            break;
        }
    }
    Some(found)
}

pub fn evaluate_brightness(
    points: &[SchedulePoint],
    now_minutes: u16,
    transition_minutes: u16,
) -> Option<u8> {
    let prev_idx = prev_index(points, now_minutes)?;
    let prev = points[prev_idx];
    if points.len() == 1 {
        return Some(prev.brightness);
    }

    let now = now_minutes % MINUTES_PER_DAY;
    let next = points[(prev_idx + 1) % points.len()];
    let gap = if next.minutes == prev.minutes {
        MINUTES_PER_DAY
    } else {
        (next.minutes + MINUTES_PER_DAY - prev.minutes) % MINUTES_PER_DAY
    };
    let elapsed = (now + MINUTES_PER_DAY - prev.minutes) % MINUTES_PER_DAY;
    let remaining = gap.saturating_sub(elapsed);

    if transition_minutes == 0 {
        return Some(prev.brightness);
    }
    let effective_transition = transition_minutes.min(gap);
    if effective_transition == 0 || remaining > effective_transition {
        return Some(prev.brightness);
    }

    let progress = f64::from(effective_transition - remaining) / f64::from(effective_transition);
    let value = f64::from(prev.brightness)
        + (f64::from(next.brightness) - f64::from(prev.brightness)) * progress;
    Some(value.round().clamp(0.0, 100.0) as u8)
}

pub fn active_point_minutes(points: &[SchedulePoint], now_minutes: u16) -> Option<u16> {
    prev_index(points, now_minutes).map(|i| points[i].minutes)
}

pub fn points_for_monitor<'a>(
    config: &'a ScheduleConfig,
    monitor_index: usize,
    monitor_name: &str,
) -> &'a [SchedulePoint] {
    config
        .monitors
        .get(monitor_name)
        .or_else(|| config.monitors.get(&monitor_index.to_string()))
        .unwrap_or(&config.points)
}

pub fn evaluate_for_monitor(
    config: &ScheduleConfig,
    monitor_index: usize,
    monitor_name: &str,
    now_minutes: u16,
) -> Option<u8> {
    evaluate_brightness(
        points_for_monitor(config, monitor_index, monitor_name),
        now_minutes,
        config.transition_minutes,
    )
}

#[derive(Debug, Default, Clone)]
pub struct ScheduleState {
    paused: bool,
    paused_at: Option<u16>,
}

impl ScheduleState {
    pub fn on_manual_change(&mut self, config: &ScheduleConfig, now_minutes: u16) {
        match config.pause_on_manual {
            PauseBehavior::None => self.clear_pause(),
            PauseBehavior::Indefinite => {
                self.paused = true;
                self.paused_at = None;
            }
            PauseBehavior::UntilNextPoint => {
                match active_point_minutes(&config.points, now_minutes) {
                    Some(point) => {
                        self.paused = true;
                        self.paused_at = Some(point);
                    }
                    None => self.clear_pause(),
                }
            }
        }
    }

    pub fn is_paused(&mut self, config: &ScheduleConfig, now_minutes: u16) -> bool {
        if !self.paused {
            return false;
        }
        match config.pause_on_manual {
            PauseBehavior::None => {
                self.clear_pause();
                false
            }
            PauseBehavior::Indefinite => true,
            PauseBehavior::UntilNextPoint => {
                if active_point_minutes(&config.points, now_minutes) == self.paused_at {
                    true
                } else {
                    self.clear_pause();
                    false
                }
            }
        }
    }

    pub fn clear_pause(&mut self) {
        self.paused = false;
        self.paused_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn pt(hour: u16, minute: u16, brightness: u8) -> SchedulePoint {
        SchedulePoint {
            minutes: hour * 60 + minute,
            brightness,
        }
    }

    fn config(points: Vec<SchedulePoint>, behavior: PauseBehavior) -> ScheduleConfig {
        ScheduleConfig {
            enabled: true,
            transition_minutes: 0,
            pause_on_manual: behavior,
            points,
            monitors: BTreeMap::new(),
        }
    }

    #[test]
    fn parse_hhmm_valid_and_invalid() {
        assert_eq!(parse_hhmm("00:00"), Ok(0));
        assert_eq!(parse_hhmm("7:00"), Ok(420));
        assert_eq!(parse_hhmm("07:00"), Ok(420));
        assert_eq!(parse_hhmm("23:59"), Ok(1439));
        for bad in ["24:00", "12:60", "abc", "", "7:0", "1:2:3", "25:99"] {
            assert!(parse_hhmm(bad).is_err(), "{bad} should be rejected");
        }
        assert_eq!(format_hhmm(0), "00:00");
        assert_eq!(format_hhmm(420), "07:00");
        assert_eq!(format_hhmm(1439), "23:59");
        assert_eq!(format_hhmm(1440), "24:00");
        assert_eq!(format_hhmm(9999), "24:00");
    }

    #[test]
    fn step_mode_across_day_and_midnight() {
        let points = vec![pt(0, 0, 10), pt(12, 0, 50), pt(23, 0, 90)];
        assert_eq!(evaluate_brightness(&points, 0, 0), Some(10));
        assert_eq!(evaluate_brightness(&points, 6 * 60, 0), Some(10));
        assert_eq!(evaluate_brightness(&points, 12 * 60, 0), Some(50));
        assert_eq!(evaluate_brightness(&points, 23 * 60 + 30, 0), Some(90));
        assert_eq!(evaluate_brightness(&points, 23 * 60 + 59, 0), Some(90));
        assert_eq!(evaluate_brightness(&points, 1440, 0), Some(10));
        assert_eq!(evaluate_brightness(&[], 100, 30), None);
        assert_eq!(evaluate_brightness(&[pt(9, 0, 33)], 1000, 30), Some(33));
    }

    #[test]
    fn smooth_ramp_before_point() {
        let points = vec![pt(7, 0, 70), pt(20, 0, 40)];
        assert_eq!(evaluate_brightness(&points, 6 * 60 + 30, 30), Some(40));
        assert_eq!(evaluate_brightness(&points, 6 * 60 + 45, 30), Some(55));
        assert_eq!(evaluate_brightness(&points, 7 * 60, 30), Some(70));
        assert_eq!(evaluate_brightness(&points, 19 * 60 + 30, 30), Some(70));
        assert_eq!(evaluate_brightness(&points, 19 * 60 + 45, 30), Some(55));
        assert_eq!(evaluate_brightness(&points, 20 * 60, 30), Some(40));
    }

    #[test]
    fn midnight_wrap_interpolation() {
        let points = vec![pt(0, 30, 10), pt(23, 0, 40)];
        assert_eq!(evaluate_brightness(&points, 23 * 60 + 30, 60), Some(40));
        assert_eq!(evaluate_brightness(&points, 23 * 60 + 45, 60), Some(33));
        assert_eq!(evaluate_brightness(&points, 24 * 60, 60), Some(25));
        assert_eq!(evaluate_brightness(&points, 15, 60), Some(18));
        assert_eq!(evaluate_brightness(&points, 30, 60), Some(10));
    }

    #[test]
    fn full_overnight_ramp() {
        let points = vec![pt(7, 0, 70), pt(23, 0, 20)];
        assert_eq!(evaluate_brightness(&points, 23 * 60, 480), Some(20));
        assert_eq!(evaluate_brightness(&points, 24 * 60, 480), Some(26));
        assert_eq!(evaluate_brightness(&points, 3 * 60, 480), Some(45));
        assert_eq!(evaluate_brightness(&points, 7 * 60, 480), Some(70));
    }

    #[test]
    fn transition_larger_than_gap() {
        let points = vec![pt(10, 0, 20), pt(10, 10, 80)];
        assert_eq!(evaluate_brightness(&points, 10 * 60, 720), Some(20));
        assert_eq!(evaluate_brightness(&points, 10 * 60 + 5, 720), Some(50));
        assert_eq!(evaluate_brightness(&points, 10 * 60 + 10, 720), Some(80));
    }

    #[test]
    fn per_monitor_override_lookup() {
        let mut cfg = config(vec![pt(7, 0, 70)], PauseBehavior::UntilNextPoint);
        cfg.monitors.insert("0".into(), vec![pt(7, 0, 90)]);
        cfg.monitors.insert("Dell".into(), vec![pt(7, 0, 60)]);
        assert_eq!(points_for_monitor(&cfg, 0, "Dell")[0].brightness, 60);
        assert_eq!(points_for_monitor(&cfg, 0, "other")[0].brightness, 90);
        assert_eq!(points_for_monitor(&cfg, 4, "other")[0].brightness, 70);
        assert_eq!(evaluate_for_monitor(&cfg, 0, "Dell", 420), Some(60));

        cfg.monitors.clear();
        cfg.transition_minutes = 5;
        assert_eq!(evaluate_for_monitor(&cfg, 0, "Dell", 420), Some(70));
    }

    #[test]
    fn manual_pause_state_machine() {
        let points = vec![pt(7, 0, 70), pt(20, 0, 40)];
        let until = config(points.clone(), PauseBehavior::UntilNextPoint);
        let mut state = ScheduleState::default();
        assert!(!state.is_paused(&until, 8 * 60));
        state.on_manual_change(&until, 8 * 60);
        assert!(state.is_paused(&until, 8 * 60));
        assert!(state.is_paused(&until, 19 * 60));
        assert!(!state.is_paused(&until, 20 * 60));
        assert!(!state.is_paused(&until, 21 * 60));

        let indefinite = config(points.clone(), PauseBehavior::Indefinite);
        state.on_manual_change(&indefinite, 8 * 60);
        assert!(state.is_paused(&indefinite, 8 * 60));
        assert!(state.is_paused(&indefinite, 20 * 60));
        state.clear_pause();
        assert!(!state.is_paused(&indefinite, 20 * 60));

        let never = config(points, PauseBehavior::None);
        state.on_manual_change(&never, 8 * 60);
        assert!(!state.is_paused(&never, 8 * 60));
        assert!(!state.is_paused(&never, 20 * 60));
    }
}
