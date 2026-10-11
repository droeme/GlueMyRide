use chrono::{DateTime, Local};

/// Summary metrics shown in preview cards (format-agnostic).
#[derive(Debug, Clone, Default)]
pub struct ActivitySummary {
    #[allow(dead_code)]
    pub label: String,
    pub start: Option<DateTime<Local>>,
    pub elapsed_s: Option<f64>,
    pub moving_s: Option<f64>,
    pub distance_m: Option<f64>,
    pub ascent_m: Option<f64>,
    pub descent_m: Option<f64>,
    pub avg_power_w: Option<f64>,
    pub max_power_w: Option<f64>,
    pub avg_hr: Option<f64>,
    pub max_hr: Option<f64>,
    pub avg_speed_mps: Option<f64>,
    pub record_count: usize,
    /// True when speed/time was estimated (e.g. GPX without timestamps at 1 Hz).
    pub speed_estimated: bool,
}

impl ActivitySummary {
    pub fn format_start(&self) -> String {
        match self.start {
            Some(t) => t.format("%d.%m.%Y %H:%M:%S").to_string(),
            None => "–".into(),
        }
    }

    pub fn format_duration(secs: Option<f64>) -> String {
        match secs {
            Some(s) if s.is_finite() && s >= 0.0 => {
                let total = s.round() as i64;
                let h = total / 3600;
                let m = (total % 3600) / 60;
                let sec = total % 60;
                if h > 0 {
                    format!("{h}:{m:02}:{sec:02}")
                } else {
                    format!("{m}:{sec:02}")
                }
            }
            _ => "–".into(),
        }
    }

    pub fn format_elapsed_moving(&self) -> String {
        format!(
            "{} / {}",
            Self::format_duration(self.elapsed_s),
            Self::format_duration(self.moving_s)
        )
    }

    pub fn format_distance_km(&self) -> String {
        match self.distance_m {
            Some(m) if m.is_finite() => format!("{:.2} km", m / 1000.0),
            _ => "–".into(),
        }
    }

    pub fn format_elevation(&self) -> String {
        match (self.ascent_m, self.descent_m) {
            (Some(a), Some(d)) => format!("+{a:.0} / −{d:.0} m"),
            (Some(a), None) => format!("+{a:.0} m"),
            (None, Some(d)) => format!("−{d:.0} m"),
            _ => "–".into(),
        }
    }

    pub fn format_power(&self) -> String {
        match (self.avg_power_w, self.max_power_w) {
            (Some(a), Some(m)) => format!("{a:.0} / {m:.0} W"),
            (Some(a), None) => format!("{a:.0} W"),
            (None, Some(m)) => format!("– / {m:.0} W"),
            _ => "–".into(),
        }
    }

    pub fn format_hr(&self) -> String {
        match (self.avg_hr, self.max_hr) {
            (Some(a), Some(m)) => format!("{a:.0} / {m:.0} bpm"),
            (Some(a), None) => format!("{a:.0} bpm"),
            (None, Some(m)) => format!("– / {m:.0} bpm"),
            _ => "–".into(),
        }
    }

    pub fn format_speed_kmh(&self) -> String {
        match self.avg_speed_mps {
            Some(v) if v.is_finite() => {
                let base = format!("{:.1} km/h", v * 3.6);
                if self.speed_estimated {
                    format!("{base} (geschätzt*)")
                } else {
                    base
                }
            }
            _ => "–".into(),
        }
    }
}
