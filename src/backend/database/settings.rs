//! Display timing settings, shared by the display and control applications.
//!
//! Both live in the generic SETTINGS key/value table so they survive restarts.
//! All range enforcement lives here so the control application's sliders and the
//! display application's playback can never disagree about what is valid.

use crate::backend::database::sql::SQL;
use crate::error::Res;

use rkyv::{Archive, Deserialize, Serialize};

/// Seconds a photo stays on screen before the next one is loaded.
///
/// The ceiling is a full day, so the frame can also be used to show one photo
/// a day; anything in between can be typed exactly in the control application.
pub const PERIOD_MIN: f32 = 0.1;
pub const PERIOD_MAX: f32 = 24.0 * 60.0 * 60.0;
pub const PERIOD_DEFAULT: f32 = 10.0;

/// Seconds spent crossfading from the outgoing photo to the incoming one.
pub const BLUR_MIN: f32 = 0.1;
pub const BLUR_MAX: f32 = 5.0;
pub const BLUR_DEFAULT: f32 = 1.0;

pub const PERIOD_KEY: &str = "period";
pub const BLUR_DURATION_KEY: &str = "blur_duration";
pub const SHOW_LOCATION_KEY: &str = "show_location";
pub const SHOW_DATE_KEY: &str = "show_date";
pub const FILL_MODE_KEY: &str = "fill_mode";
pub const TILES_KEY: &str = "tiles";

/// The largest crossfade permitted for a given period.
///
/// The crossfade has to finish before the next photo is due, so it is capped by
/// the period as well as by [`BLUR_MAX`]. At the very bottom of the period range
/// the two bounds meet (period 0.1 allows exactly 0.1), which degenerates into a
/// continuous crossfade rather than an invalid state.
pub fn max_blur_for(period: f32) -> f32 {
    BLUR_MAX.min(period).max(BLUR_MIN)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub period: f32,
    pub blur_duration: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            period: PERIOD_DEFAULT,
            blur_duration: BLUR_DEFAULT,
        }
    }
}

impl Settings {
    /// Build settings with both values forced into their valid ranges, including
    /// the crossfade's dependency on the period.
    pub fn clamped(period: f32, blur_duration: f32) -> Self {
        // A NaN from a corrupt row or a malformed packet would poison every
        // later comparison, so fall back to the defaults rather than propagate.
        let period = if period.is_finite() { period } else { PERIOD_DEFAULT };
        let blur_duration = if blur_duration.is_finite() { blur_duration } else { BLUR_DEFAULT };

        let period = period.clamp(PERIOD_MIN, PERIOD_MAX);
        let blur_duration = blur_duration.clamp(BLUR_MIN, max_blur_for(period));

        Self { period, blur_duration }
    }

    /// Read both settings, falling back to the default for any that is missing
    /// or unparseable — a fresh install has neither row.
    pub async fn load() -> Res<Self> {
        let period = SQL::select_setting_by_name(PERIOD_KEY)
            .await?
            .and_then(|value| value.parse::<f32>().ok())
            .unwrap_or(PERIOD_DEFAULT);

        let blur_duration = SQL::select_setting_by_name(BLUR_DURATION_KEY)
            .await?
            .and_then(|value| value.parse::<f32>().ok())
            .unwrap_or(BLUR_DEFAULT);

        Ok(Self::clamped(period, blur_duration))
    }

    /// Persist both settings, clamping first so an out-of-range value can never
    /// reach the database.
    pub async fn save(&self) -> Res<Self> {
        let clamped = Self::clamped(self.period, self.blur_duration);

        SQL::insert_or_update_setting(PERIOD_KEY, &clamped.period.to_string()).await?;
        SQL::insert_or_update_setting(
            BLUR_DURATION_KEY,
            &clamped.blur_duration.to_string(),
        ).await?;

        Ok(clamped)
    }

    pub fn period_duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f32(self.period)
    }

    pub fn blur_duration(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f32(self.blur_duration)
    }
}

/// How a photo is fitted to the screen
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub enum FillMode {
    /// The whole photo, centred, over a blurred copy of itself
    #[default]
    Fit,
    /// Scaled to cover the whole screen, the excess cropped
    Fill,
}

impl FillMode {
    pub const ALL: [FillMode; 2] = [FillMode::Fit, FillMode::Fill];

    fn key(self) -> &'static str {
        match self {
            FillMode::Fit => "fit",
            FillMode::Fill => "fill",
        }
    }
}

impl std::fmt::Display for FillMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FillMode::Fit => "Fit: whole photo, blurred surround",
            FillMode::Fill => "Fill: fill the screen, crop the excess",
        })
    }
}

/// How photos are presented: how each is fitted to the screen, and what is
/// drawn over them (a world map pinned where each photo was taken, and the
/// date it was taken). Fit, with both overlays off, unless changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Archive, Serialize, Deserialize)]
#[rkyv(derive(Debug))]
pub struct Appearance {
    pub show_location: bool,
    pub show_date: bool,
    pub fill: FillMode,
    // Four photos at once, in a 2x2 grid
    pub tiles: bool,
}

impl Appearance {
    /// Read the overlay switches, treating a missing or unreadable row as off
    pub async fn load() -> Res<Self> {
        let show_location = SQL::select_setting_by_name(SHOW_LOCATION_KEY).await?;
        let show_date = SQL::select_setting_by_name(SHOW_DATE_KEY).await?;
        let fill = SQL::select_setting_by_name(FILL_MODE_KEY).await?;
        let tiles = SQL::select_setting_by_name(TILES_KEY).await?;

        Ok(Self {
            show_location: show_location.as_deref() == Some("true"),
            show_date: show_date.as_deref() == Some("true"),
            fill: FillMode::ALL
                .into_iter()
                .find(|mode| fill.as_deref() == Some(mode.key()))
                .unwrap_or_default(),
            tiles: tiles.as_deref() == Some("true"),
        })
    }

    pub async fn save(&self) -> Res<Self> {
        SQL::insert_or_update_setting(SHOW_LOCATION_KEY, &self.show_location.to_string()).await?;
        SQL::insert_or_update_setting(SHOW_DATE_KEY, &self.show_date.to_string()).await?;
        SQL::insert_or_update_setting(FILL_MODE_KEY, self.fill.key()).await?;
        SQL::insert_or_update_setting(TILES_KEY, &self.tiles.to_string()).await?;
        Ok(*self)
    }
}

/// Parse a duration typed by a person into seconds.
///
/// Accepts a bare number of seconds (`45`, `2.5`), or one or more
/// number-and-unit parts (`90s`, `5m`, `1h30m`, `1h 30m 15s`, `2.5 min`).
/// Units are `h`/`hr`/`hour(s)`, `m`/`min`/`minute(s)` and `s`/`sec`/`second(s)`.
/// Returns `None` for anything else, rather than guessing.
pub fn parse_duration(input: &str) -> Option<f32> {
    let input = input.trim().to_ascii_lowercase();
    if input.is_empty() {
        return None;
    }

    if let Ok(seconds) = input.parse::<f32>() {
        return seconds.is_finite().then_some(seconds);
    }

    let mut total = 0.0_f32;
    let mut rest = input.as_str();
    let mut parts = 0;

    while !rest.trim_start().is_empty() {
        rest = rest.trim_start();

        let number_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number: f32 = rest[..number_len].parse().ok()?;
        rest = rest[number_len..].trim_start();

        let unit_len = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let multiplier = match &rest[..unit_len] {
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            _ => return None,
        };
        rest = &rest[unit_len..];

        total += number * multiplier;
        parts += 1;
    }

    (parts > 0 && total.is_finite()).then_some(total)
}

/// Show a duration in seconds the way a person would write it:
/// `4.9 s`, `2 min 30 s`, `1 h 5 min`.
pub fn format_duration(seconds: f32) -> String {
    if seconds < 60.0 {
        // Whole seconds print without a trailing ".0"
        return if (seconds - seconds.round()).abs() < 0.05 {
            format!("{} s", seconds.round() as u32)
        } else {
            format!("{seconds:.1} s")
        };
    }

    let total = seconds.round() as u32;
    let (hours, minutes, secs) = (total / 3600, (total % 3600) / 60, total % 60);

    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours} h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes} min"));
    }
    if secs > 0 {
        parts.push(format!("{secs} s"));
    }
    parts.join(" ")
}

/// Position (0.0 – 1.0) of a period on a logarithmic slider.
///
/// The period spans a tenth of a second to a day. On a linear slider every
/// value a person would actually use would be squeezed into the first pixel,
/// so each step along the slider multiplies the period instead.
pub fn period_to_slider(period: f32) -> f32 {
    let period = period.clamp(PERIOD_MIN, PERIOD_MAX);
    ((period / PERIOD_MIN).ln() / (PERIOD_MAX / PERIOD_MIN).ln()).clamp(0.0, 1.0)
}

/// The period at a logarithmic slider position, rounded to a value worth
/// showing: tenths of a second under ten seconds, whole seconds under two
/// minutes, then steps of five seconds, a minute, and five minutes.
pub fn slider_to_period(position: f32) -> f32 {
    let raw = PERIOD_MIN * (PERIOD_MAX / PERIOD_MIN).powf(position.clamp(0.0, 1.0));

    let step = match raw {
        r if r < 10.0 => 0.1,
        r if r < 120.0 => 1.0,
        r if r < 600.0 => 5.0,
        r if r < 3600.0 => 60.0,
        _ => 300.0,
    };

    ((raw / step).round() * step).clamp(PERIOD_MIN, PERIOD_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("45"), Some(45.0));
        assert_eq!(parse_duration(" 2.5 "), Some(2.5));
        assert_eq!(parse_duration("90s"), Some(90.0));
        assert_eq!(parse_duration("5m"), Some(300.0));
        assert_eq!(parse_duration("1h30m"), Some(5400.0));
        assert_eq!(parse_duration("1h 30m 15s"), Some(5415.0));
        assert_eq!(parse_duration("2.5 min"), Some(150.0));
        assert_eq!(parse_duration("1 Hour"), Some(3600.0));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("soon"), None);
        assert_eq!(parse_duration("5 parsecs"), None);
        assert_eq!(parse_duration("m"), None);
    }

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(4.9), "4.9 s");
        assert_eq!(format_duration(10.0), "10 s");
        assert_eq!(format_duration(150.0), "2 min 30 s");
        assert_eq!(format_duration(3900.0), "1 h 5 min");
        assert_eq!(format_duration(86400.0), "24 h");
    }

    #[test]
    fn slider_round_trips_through_the_range() {
        assert_eq!(slider_to_period(0.0), PERIOD_MIN);
        assert_eq!(slider_to_period(1.0), PERIOD_MAX);
        for period in [0.5_f32, 5.0, 60.0, 900.0, 7200.0] {
            let back = slider_to_period(period_to_slider(period));
            assert!((back - period).abs() / period < 0.1, "{period} -> {back}");
        }
    }
}
