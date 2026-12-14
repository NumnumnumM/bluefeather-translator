//! SM-2 spaced repetition algorithm and review scheduling helpers.

/// Standard SM-2 initial ease factor.
pub const DEFAULT_EASE_FACTOR: f64 = 2.5;
/// Minimum SM-2 ease factor floor.
pub const MIN_EASE_FACTOR: f64 = 1.3;
/// Maximum SM-2 ease factor ceiling.
pub const MAX_EASE_FACTOR: f64 = 3.5;
/// Re-learning delay in seconds when grading a card as `Again` (10 minutes).
pub const AGAIN_DELAY_SECS: i64 = 600;
/// Number of seconds in one day.
pub const SECS_PER_DAY: i64 = 86_400;
/// Interval threshold (in days) at which a card is considered mastered.
pub const MASTERED_INTERVAL_DAYS: u32 = 21;
/// Upper bound for scheduled interval days (100 years) to prevent arithmetic overflow.
const MAX_INTERVAL_DAYS: u32 = 36_500;

/// User self-rating grade for an SM-2 flashcard review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewGrade {
    Again,
    Hard,
    Good,
    Easy,
}

impl ReviewGrade {
    /// Ordered list of all four SM-2 review grades.
    pub const ALL: [ReviewGrade; 4] = [
        ReviewGrade::Again,
        ReviewGrade::Hard,
        ReviewGrade::Good,
        ReviewGrade::Easy,
    ];

    /// Localized Chinese label for UI buttons and status messages.
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Again => "重来",
            Self::Hard => "困难",
            Self::Good => "良好",
            Self::Easy => "简单",
        }
    }

    /// Keyboard shortcut keycap (`1`..`4`).
    pub fn shortcut_key(self) -> char {
        match self {
            Self::Again => '1',
            Self::Hard => '2',
            Self::Good => '3',
            Self::Easy => '4',
        }
    }
}

/// Persistent SM-2 scheduling state for a vocabulary card.
#[derive(Debug, Clone, PartialEq)]
pub struct SrsState {
    pub ease_factor: f64,
    pub interval_days: u32,
    pub repetitions: u32,
    pub lapses: u32,
    pub due_at: i64,
    pub last_reviewed_at: i64,
}

impl Default for SrsState {
    fn default() -> Self {
        Self {
            ease_factor: DEFAULT_EASE_FACTOR,
            interval_days: 0,
            repetitions: 0,
            lapses: 0,
            due_at: 0,
            last_reviewed_at: 0,
        }
    }
}

fn sanitize_ease(ef: f64) -> f64 {
    if ef.is_finite() && ef > 0.0 {
        ef.clamp(MIN_EASE_FACTOR, MAX_EASE_FACTOR)
    } else {
        DEFAULT_EASE_FACTOR
    }
}

/// Apply one SM-2 review rating at `now_unix` (UTC Unix timestamp in seconds)
/// and return the updated scheduling state.
pub fn apply_sm2(state: &SrsState, grade: ReviewGrade, now_unix: i64) -> SrsState {
    let ef = sanitize_ease(state.ease_factor);
    match grade {
        ReviewGrade::Again => {
            let next_ef = (ef - 0.20).max(MIN_EASE_FACTOR);
            SrsState {
                ease_factor: next_ef,
                interval_days: 0,
                repetitions: 0,
                lapses: state.lapses.saturating_add(1),
                due_at: now_unix.saturating_add(AGAIN_DELAY_SECS),
                last_reviewed_at: now_unix,
            }
        }
        ReviewGrade::Hard => {
            let (interval_days, repetitions) = if state.repetitions == 0 {
                (1, 1)
            } else {
                let raw = ((state.interval_days as f64) * 1.2)
                    .round()
                    .max(state.interval_days as f64 + 1.0);
                let clamped = raw.clamp(1.0, MAX_INTERVAL_DAYS as f64) as u32;
                (clamped, state.repetitions.saturating_add(1))
            };
            let next_ef = (ef - 0.15).max(MIN_EASE_FACTOR);
            SrsState {
                ease_factor: next_ef,
                interval_days,
                repetitions,
                lapses: state.lapses,
                due_at: now_unix.saturating_add(i64::from(interval_days) * SECS_PER_DAY),
                last_reviewed_at: now_unix,
            }
        }
        ReviewGrade::Good => {
            let interval_days = match state.repetitions {
                0 => 1,
                1 => 6,
                _ => {
                    let raw = ((state.interval_days as f64) * ef)
                        .round()
                        .max(state.interval_days as f64 + 1.0);
                    raw.clamp(1.0, MAX_INTERVAL_DAYS as f64) as u32
                }
            };
            SrsState {
                ease_factor: ef,
                interval_days,
                repetitions: state.repetitions.saturating_add(1),
                lapses: state.lapses,
                due_at: now_unix.saturating_add(i64::from(interval_days) * SECS_PER_DAY),
                last_reviewed_at: now_unix,
            }
        }
        ReviewGrade::Easy => {
            let interval_days = match state.repetitions {
                0 => 4,
                1 => 10,
                _ => {
                    let raw = ((state.interval_days as f64) * ef * 1.3)
                        .round()
                        .max(state.interval_days as f64 + 2.0);
                    raw.clamp(2.0, MAX_INTERVAL_DAYS as f64) as u32
                }
            };
            let next_ef = (ef + 0.15).min(MAX_EASE_FACTOR);
            SrsState {
                ease_factor: next_ef,
                interval_days,
                repetitions: state.repetitions.saturating_add(1),
                lapses: state.lapses,
                due_at: now_unix.saturating_add(i64::from(interval_days) * SECS_PER_DAY),
                last_reviewed_at: now_unix,
            }
        }
    }
}

/// Format a human-readable Chinese interval string for an interval of `days` or short `delta_secs`.
pub fn format_duration_zh(interval_days: u32, delta_secs: i64) -> String {
    if interval_days == 0 {
        let secs = delta_secs.max(60);
        if secs < 3600 {
            let mins = (secs + 30) / 60;
            format!("{mins} 分钟")
        } else {
            let hours = (secs + 1800) / 3600;
            format!("{hours} 小时")
        }
    } else if interval_days < 30 {
        format!("{interval_days} 天")
    } else if interval_days < 365 {
        let months = ((interval_days as f64) / 30.0).round().max(1.0) as u32;
        format!("{months} 个月")
    } else {
        let years_tenths = ((interval_days as f64) / 365.0 * 10.0).round() as u32;
        if years_tenths.is_multiple_of(10) {
            format!("{} 年", years_tenths / 10)
        } else {
            format!("{:.1} 年", (years_tenths as f64) / 10.0)
        }
    }
}

/// Format the preview interval label shown on each SM-2 rating button
/// (e.g., `"10 分钟"`, `"1 天"`, `"6 天"`, `"15 天"`, `"2 个月"`).
pub fn format_interval_preview(state: &SrsState, grade: ReviewGrade, now_unix: i64) -> String {
    let next = apply_sm2(state, grade, now_unix);
    let delta_secs = next.due_at.saturating_sub(now_unix);
    format_duration_zh(next.interval_days, delta_secs)
}

/// Returns `true` when the card is currently due for review (`due_at <= now_unix`).
pub fn is_due(state: &SrsState, now_unix: i64) -> bool {
    state.due_at <= now_unix
}

/// Returns `true` when the card has reached the mastered interval threshold (`>= 21` days).
pub fn is_mastered(state: &SrsState) -> bool {
    state.interval_days >= MASTERED_INTERVAL_DAYS
}

/// Format a concise status badge for a card's current due/scheduling state.
pub fn format_due_status(state: &SrsState, now_unix: i64) -> String {
    if state.repetitions == 0 && state.lapses == 0 && state.last_reviewed_at == 0 {
        return "新词".into();
    }
    if is_due(state, now_unix) {
        return "待复习".into();
    }
    let remaining = state.due_at.saturating_sub(now_unix);
    if remaining < SECS_PER_DAY {
        format!("{}后", format_duration_zh(0, remaining))
    } else {
        let days = ((remaining + SECS_PER_DAY / 2) / SECS_PER_DAY).max(1) as u32;
        format!("{}后", format_duration_zh(days, remaining))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_and_due_check() {
        let st = SrsState::default();
        assert!((st.ease_factor - 2.5).abs() < 1e-9);
        assert_eq!(st.interval_days, 0);
        assert_eq!(st.repetitions, 0);
        assert_eq!(st.lapses, 0);
        assert_eq!(st.due_at, 0);
        assert_eq!(st.last_reviewed_at, 0);
        assert!(is_due(&st, 0));
        assert!(is_due(&st, 1_700_000_000));
        assert!(!is_mastered(&st));
    }

    #[test]
    fn good_progression_and_interval_previews() {
        let now = 1_700_000_000;
        let s0 = SrsState::default();
        assert_eq!(format_interval_preview(&s0, ReviewGrade::Again, now), "10 分钟");
        assert_eq!(format_interval_preview(&s0, ReviewGrade::Hard, now), "1 天");
        assert_eq!(format_interval_preview(&s0, ReviewGrade::Good, now), "1 天");
        assert_eq!(format_interval_preview(&s0, ReviewGrade::Easy, now), "4 天");

        let s1 = apply_sm2(&s0, ReviewGrade::Good, now);
        assert_eq!(s1.repetitions, 1);
        assert_eq!(s1.interval_days, 1);
        assert_eq!(s1.due_at, now + SECS_PER_DAY);
        assert!(!is_due(&s1, now + 100));
        assert!(is_due(&s1, now + SECS_PER_DAY));

        let s2 = apply_sm2(&s1, ReviewGrade::Good, now + SECS_PER_DAY);
        assert_eq!(s2.repetitions, 2);
        assert_eq!(s2.interval_days, 6);
        assert_eq!(format_interval_preview(&s2, ReviewGrade::Good, now + SECS_PER_DAY), "15 天");

        let s3 = apply_sm2(&s2, ReviewGrade::Good, now + 7 * SECS_PER_DAY);
        assert_eq!(s3.repetitions, 3);
        assert_eq!(s3.interval_days, 15);
        assert!(!is_mastered(&s3));

        let s4 = apply_sm2(&s3, ReviewGrade::Good, now + 22 * SECS_PER_DAY);
        assert_eq!(s4.repetitions, 4);
        assert_eq!(s4.interval_days, 38); // round(15 * 2.5) = 38
        assert!(is_mastered(&s4));
        assert_eq!(format_interval_preview(&s3, ReviewGrade::Good, now), "1 个月");
    }

    #[test]
    fn again_resets_and_clamps_ease_floor() {
        let now = 1_700_000_000;
        let mut st = SrsState {
            ease_factor: 1.4,
            interval_days: 30,
            repetitions: 4,
            lapses: 2,
            due_at: now,
            last_reviewed_at: now - SECS_PER_DAY,
        };
        st = apply_sm2(&st, ReviewGrade::Again, now);
        assert_eq!(st.repetitions, 0);
        assert_eq!(st.interval_days, 0);
        assert_eq!(st.lapses, 3);
        assert_eq!(st.due_at, now + 600);
        assert!((st.ease_factor - 1.3).abs() < 1e-9);
    }
}
