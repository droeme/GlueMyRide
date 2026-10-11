use chrono::{DateTime, Duration, Utc};

use super::summary::ActivitySummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Fit,
    Gpx,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            SourceKind::Fit => "FIT",
            SourceKind::Gpx => "GPX",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NormPoint {
    pub time: Option<DateTime<Utc>>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub ele_m: Option<f64>,
    pub distance_m: Option<f64>,
    pub speed_mps: Option<f64>,
    pub hr: Option<u8>,
    pub cad: Option<u8>,
    pub power_w: Option<u16>,
}

#[derive(Debug, Clone, Default)]
pub struct NormLap {
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    #[allow(dead_code)]
    pub distance_m: Option<f64>,
    #[allow(dead_code)]
    pub elapsed_s: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct NormalizedActivity {
    pub points: Vec<NormPoint>,
    pub laps: Vec<NormLap>,
    pub sport: Option<String>,
    /// Session totals preferred when available (from FIT session message).
    pub session_elapsed_s: Option<f64>,
    pub session_moving_s: Option<f64>,
    pub session_distance_m: Option<f64>,
    pub session_ascent_m: Option<f64>,
    pub session_descent_m: Option<f64>,
    pub session_avg_power: Option<f64>,
    pub session_max_power: Option<f64>,
    pub session_avg_hr: Option<f64>,
    pub session_max_hr: Option<f64>,
    pub session_avg_speed: Option<f64>,
}

impl NormalizedActivity {
    pub fn apply_time_offset(&mut self, offset_secs: i64) {
        if offset_secs == 0 {
            return;
        }
        let d = Duration::seconds(offset_secs);
        for p in &mut self.points {
            if let Some(t) = p.time {
                p.time = Some(t + d);
            }
        }
        for lap in &mut self.laps {
            if let Some(t) = lap.start {
                lap.start = Some(t + d);
            }
            if let Some(t) = lap.end {
                lap.end = Some(t + d);
            }
        }
    }

    pub fn last_time(&self) -> Option<DateTime<Utc>> {
        self.points.iter().rev().find_map(|p| p.time)
    }

    pub fn first_time(&self) -> Option<DateTime<Utc>> {
        self.points.iter().find_map(|p| p.time)
    }

    pub fn trim_after(&mut self, cutoff: DateTime<Utc>) {
        // Keep points strictly after cutoff
        self.points.retain(|p| match p.time {
            Some(t) => t > cutoff,
            None => true,
        });
        self.laps.retain(|l| match l.end.or(l.start) {
            Some(t) => t > cutoff,
            None => true,
        });
    }

    pub fn recompute_cumulative_distance(&mut self) {
        let mut cum = 0.0;
        let mut prev: Option<(f64, f64)> = None;
        for p in &mut self.points {
            if let (Some(lat), Some(lon)) = (p.lat, p.lon) {
                if let Some((plat, plon)) = prev {
                    cum += haversine_m(plat, plon, lat, lon);
                }
                prev = Some((lat, lon));
                // Always keep a consistent cumulative when missing or out of order
                if p.distance_m.is_none() {
                    p.distance_m = Some(cum);
                }
            }
        }
    }

    /// True when no point has a timestamp (e.g. privacy-stripped Strava GPX).
    pub fn has_any_point_time(&self) -> bool {
        self.points.iter().any(|p| p.time.is_some())
    }

    /// Fill distance / times / avg speed from track + laps when session fields
    /// are missing. GPX without timestamps: estimate duration at 1 Hz (typical
    /// bike GPS / Strava stream rate) so km/h is still available.
    pub fn fill_missing_session_metrics(&mut self) {
        // Distance: session → last record distance → GPS track → lap sum
        if self.session_distance_m.is_none() || self.session_distance_m == Some(0.0) {
            if self.points.iter().all(|p| p.distance_m.is_none()) {
                self.recompute_cumulative_distance();
            } else if self.points.iter().any(|p| p.distance_m.is_none()) {
                self.recompute_cumulative_distance();
            }
            self.session_distance_m = self
                .points
                .iter()
                .rev()
                .find_map(|p| p.distance_m.filter(|d| d.is_finite() && *d > 0.0))
                .or_else(|| compute_track_distance_m(&self.points))
                .or_else(|| {
                    let s: f64 = self.laps.iter().filter_map(|l| l.distance_m).sum();
                    if s > 0.0 {
                        Some(s)
                    } else {
                        None
                    }
                });
        }

        // Elapsed: session → first…last point → lap sum → 1 Hz estimate (timeless GPX)
        if self.session_elapsed_s.is_none() || self.session_elapsed_s == Some(0.0) {
            self.session_elapsed_s = match (self.first_time(), self.last_time()) {
                (Some(a), Some(b)) => {
                    let s = (b - a).num_milliseconds() as f64 / 1000.0;
                    if s > 0.0 {
                        Some(s)
                    } else {
                        None
                    }
                }
                _ => None,
            }
            .or_else(|| {
                let s: f64 = self.laps.iter().filter_map(|l| l.elapsed_s).sum();
                if s > 0.0 {
                    Some(s)
                } else {
                    None
                }
            })
            .or_else(|| estimate_duration_1hz_s(self.points.len()));
        }

        // Moving: session → track moving → elapsed (or 1 Hz estimate)
        if self.session_moving_s.is_none() || self.session_moving_s == Some(0.0) {
            self.session_moving_s = if self.has_any_point_time() {
                compute_track_moving_s(&self.points).or(self.session_elapsed_s)
            } else {
                // No timestamps: cannot detect pauses; use same 1 Hz estimate as elapsed
                self.session_elapsed_s
                    .or_else(|| estimate_duration_1hz_s(self.points.len()))
            };
        }

        // Avg speed = distance / moving (true average). Never mean of sample speeds.
        if let (Some(d), Some(t)) = (
            self.session_distance_m,
            self.session_moving_s.or(self.session_elapsed_s),
        ) {
            if d > 0.0 && t > 0.0 {
                self.session_avg_speed = Some(d / t);
            }
        } else if self.session_avg_speed.is_none()
            || self.session_avg_speed.is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            self.session_avg_speed = compute_time_weighted_avg_speed_mps(&self.points);
        }
    }

    pub fn to_summary(&self, label: impl Into<String>) -> ActivitySummary {
        let mut s = ActivitySummary {
            label: label.into(),
            record_count: self.points.len(),
            ..Default::default()
        };

        if let Some(t) = self.first_time() {
            s.start = Some(t.with_timezone(&chrono::Local));
        }

        s.elapsed_s = self.session_elapsed_s.or_else(|| {
            match (self.first_time(), self.last_time()) {
                (Some(a), Some(b)) => Some((b - a).num_milliseconds() as f64 / 1000.0),
                _ => None,
            }
        });
        s.moving_s = self.session_moving_s.or(s.elapsed_s);

        s.distance_m = self.session_distance_m.or_else(|| {
            self.points
                .iter()
                .rev()
                .find_map(|p| p.distance_m)
                .or_else(|| compute_track_distance_m(&self.points))
        });

        let (ascent, descent) = self
            .session_ascent_m
            .zip(self.session_descent_m)
            .map(|(a, d)| (Some(a), Some(d)))
            .unwrap_or_else(|| {
                let (a, d) = compute_ascent_descent(&self.points);
                (a, d)
            });
        s.ascent_m = ascent.or(self.session_ascent_m);
        s.descent_m = descent.or(self.session_descent_m);

        s.avg_power_w = self.session_avg_power.or_else(|| mean_opt_u16(&self.points, |p| p.power_w));
        s.max_power_w = self
            .session_max_power
            .or_else(|| max_opt_u16(&self.points, |p| p.power_w));
        s.avg_hr = self.session_avg_hr.or_else(|| mean_opt_u8(&self.points, |p| p.hr));
        s.max_hr = self
            .session_max_hr
            .or_else(|| max_opt_u8(&self.points, |p| p.hr).map(|v| v as f64));
        // Average speed for display:
        // 1) distance / moving (or elapsed) when both known — true average
        // 2) else device session_avg_speed field
        // Never the arithmetic mean of sample speeds.
        s.avg_speed_mps = match (s.distance_m, s.moving_s.or(s.elapsed_s)) {
            (Some(d), Some(t)) if d >= 0.0 && t > 0.0 => Some(d / t),
            _ => self
                .session_avg_speed
                .filter(|v| v.is_finite() && *v > 0.0),
        };
        // Flag estimate when source had no real timestamps (Strava GPX privacy strip).
        s.speed_estimated = !self.has_any_point_time() && s.avg_speed_mps.is_some();

        s
    }

    /// Moving/elapsed duration for recomputing avg speed (must not depend on avg itself).
    pub fn duration_for_avg_speed_s(&self) -> Option<f64> {
        if let Some(m) = self.session_moving_s {
            if m > 0.0 && m.is_finite() {
                return Some(m);
            }
        }
        if let Some(e) = self.session_elapsed_s {
            if e > 0.0 && e.is_finite() {
                return Some(e);
            }
        }
        match (self.first_time(), self.last_time()) {
            (Some(a), Some(b)) => {
                let s = (b - a).num_milliseconds() as f64 / 1000.0;
                if s > 0.0 {
                    Some(s)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Duration of one part for merge totals.
    /// Same basis as the preview cards: moving time, else elapsed, else distance÷avg_speed.
    /// (Must match `to_summary`, otherwise merged km/h disagrees with the parts.)
    pub fn merge_contribution_duration_s(&self) -> Option<f64> {
        self.duration_for_avg_speed_s().or_else(|| {
            if let (Some(d), Some(v)) = (self.session_distance_m, self.session_avg_speed) {
                if d > 0.0 && v > 0.0 && v.is_finite() {
                    return Some(d / v);
                }
            }
            None
        })
    }

    /// Set session_avg_speed = total distance / total duration (true average).
    pub fn recompute_session_avg_speed(&mut self) {
        let dist = self.session_distance_m.or_else(|| {
            self.points
                .iter()
                .rev()
                .find_map(|p| p.distance_m)
                .or_else(|| compute_track_distance_m(&self.points))
        });
        let dur = self.duration_for_avg_speed_s();
        self.session_avg_speed = match (dist, dur) {
            (Some(d), Some(t)) if d >= 0.0 && t > 0.0 => Some(d / t),
            _ => None,
        };
    }

    /// Force consistent session averages after merge/export:
    /// avg_speed = distance / moving_time (never mean of part speeds or sample speeds).
    /// Always refreshes distance from the full point track when available so a
    /// clone of part[0] cannot leave a too-small session_distance after merge.
    pub fn finalize_session_averages(&mut self) {
        // Prefer full-track distance (after multi-part merge this is essential).
        let track_dist = self
            .points
            .iter()
            .rev()
            .find_map(|p| p.distance_m.filter(|d| d.is_finite() && *d > 0.0))
            .or_else(|| {
                if self.points.iter().any(|p| p.lat.is_some()) {
                    if self.points.iter().any(|p| p.distance_m.is_none()) {
                        self.recompute_cumulative_distance();
                    }
                    self.points
                        .iter()
                        .rev()
                        .find_map(|p| p.distance_m.filter(|d| d.is_finite() && *d > 0.0))
                        .or_else(|| compute_track_distance_m(&self.points))
                } else {
                    None
                }
            });
        if let Some(d) = track_dist {
            // Use track distance if session is missing OR clearly too short vs track
            // (e.g. leftover part-0 distance after merge).
            let replace = match self.session_distance_m {
                None => true,
                Some(sd) if sd <= 0.0 => true,
                Some(sd) if d > sd * 1.05 => true,
                _ => false,
            };
            if replace {
                self.session_distance_m = Some(d);
            }
        }

        if self.session_moving_s.is_none() || self.session_moving_s == Some(0.0) {
            self.session_moving_s = self.session_elapsed_s.or_else(|| {
                match (self.first_time(), self.last_time()) {
                    (Some(a), Some(b)) => {
                        let s = (b - a).num_milliseconds() as f64 / 1000.0;
                        if s > 0.0 {
                            Some(s)
                        } else {
                            None
                        }
                    }
                    _ => estimate_duration_1hz_s(self.points.len()),
                }
            });
        }
        if self.session_elapsed_s.is_none() || self.session_elapsed_s == Some(0.0) {
            self.session_elapsed_s = self.session_moving_s;
        }
        self.recompute_session_avg_speed();
    }

    pub fn track_xy(&self) -> Vec<[f64; 2]> {
        self.points
            .iter()
            .filter_map(|p| match (p.lon, p.lat) {
                (Some(lon), Some(lat)) => Some([lon, lat]),
                _ => None,
            })
            .collect()
    }

    /// Ensure every point has a timestamp (required by Strava uploads).
    /// Fills gaps by linear interpolation between known times, or 1 Hz from an anchor.
    pub fn ensure_point_times(&mut self) {
        if self.points.is_empty() {
            return;
        }

        // Collect known time indices
        let known: Vec<(usize, DateTime<Utc>)> = self
            .points
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.time.map(|t| (i, t)))
            .collect();

        if known.is_empty() {
            // No times at all: invent a continuous series (1 Hz) from "now - n seconds"
            let n = self.points.len() as i64;
            let start = Utc::now() - Duration::seconds(n.max(1));
            for (i, p) in self.points.iter_mut().enumerate() {
                p.time = Some(start + Duration::seconds(i as i64));
            }
            return;
        }

        // Leading missing: step back 1s from first known
        let (first_i, first_t) = known[0];
        for i in (0..first_i).rev() {
            let delta = (first_i - i) as i64;
            self.points[i].time = Some(first_t - Duration::seconds(delta));
        }

        // Between known anchors: linear interpolate by index
        for w in known.windows(2) {
            let (i0, t0) = w[0];
            let (i1, t1) = w[1];
            if i1 <= i0 + 1 {
                continue;
            }
            let span = (i1 - i0) as i64;
            let total_ms = (t1 - t0).num_milliseconds();
            for i in (i0 + 1)..i1 {
                if self.points[i].time.is_some() {
                    continue;
                }
                let u = (i - i0) as f64 / span as f64;
                let ms = (total_ms as f64 * u).round() as i64;
                self.points[i].time = Some(t0 + Duration::milliseconds(ms));
            }
        }

        // Trailing missing: step forward 1s from last known
        let (last_i, last_t) = *known.last().unwrap();
        for i in (last_i + 1)..self.points.len() {
            if self.points[i].time.is_some() {
                continue;
            }
            let delta = (i - last_i) as i64;
            self.points[i].time = Some(last_t + Duration::seconds(delta));
        }

        // Enforce strictly increasing times (Strava is picky)
        for i in 1..self.points.len() {
            let prev = self.points[i - 1].time;
            let cur = self.points[i].time;
            if let (Some(p), Some(c)) = (prev, cur) {
                if c <= p {
                    self.points[i].time = Some(p + Duration::seconds(1));
                }
            }
        }
    }

    /// Recompute speeds from GPS + time; drop glitches that inflate Strava max-speed.
    /// Strava often derives max speed from consecutive points — a single GPS jump
    /// (or merge seam) can become a false "90 km/h all-time best".
    pub fn sanitize_speeds_for_export(&mut self) {
        self.ensure_point_times();
        // ~108 km/h — above this is almost always a GPS/merge artefact for road sports
        const GLITCH_MPS: f64 = 30.0;
        // Minimum dt to avoid division spikes
        const MIN_DT_S: f64 = 0.4;

        if self.points.is_empty() {
            return;
        }

        // First point: keep only if plausible
        if let Some(v) = self.points[0].speed_mps {
            if !v.is_finite() || v < 0.0 || v > GLITCH_MPS {
                self.points[0].speed_mps = None;
            }
        }

        let mut clean_speeds: Vec<f64> = Vec::new();
        for i in 1..self.points.len() {
            let (a, b) = (&self.points[i - 1], &self.points[i]);
            let mut computed: Option<f64> = None;
            if let (Some(la0), Some(lo0), Some(la1), Some(lo1), Some(t0), Some(t1)) =
                (a.lat, a.lon, b.lat, b.lon, a.time, b.time)
            {
                let dt = (t1 - t0).num_milliseconds() as f64 / 1000.0;
                if dt >= MIN_DT_S {
                    let d = haversine_m(la0, lo0, la1, lo1);
                    let v = d / dt;
                    if v.is_finite() && (0.0..GLITCH_MPS).contains(&v) {
                        computed = Some(v);
                    }
                }
            }

            let final_v = match (computed, b.speed_mps) {
                (Some(c), Some(orig)) if orig.is_finite() && orig <= GLITCH_MPS => {
                    // Prefer GPS-derived if original looks like a spike relative to GPS
                    if orig > GLITCH_MPS * 0.9 && c < orig * 0.5 {
                        Some(c)
                    } else if orig > GLITCH_MPS {
                        Some(c)
                    } else {
                        // average mild smoothing
                        Some((orig + c) * 0.5)
                    }
                }
                (Some(c), _) => Some(c),
                (None, Some(orig)) if orig.is_finite() && (0.0..=GLITCH_MPS).contains(&orig) => {
                    Some(orig)
                }
                _ => None,
            };
            self.points[i].speed_mps = final_v;
            if let Some(v) = final_v {
                clean_speeds.push(v);
            }
        }

        // Session average = total distance / total time (not mean of sample speeds).
        self.recompute_session_avg_speed();
        if let Some(v) = self.session_avg_speed {
            self.session_avg_speed = Some(v.min(GLITCH_MPS));
        }

        // Don't keep a bogus session max from pre-merge if we have cleaner data
        // (session_max_speed is not a field — max is derived by Strava from points)
        let _ = clean_speeds.iter().copied().fold(0.0_f64, f64::max);
    }
}

/// Options for multi-part merge.
#[derive(Debug, Clone, Copy)]
pub struct MergeOptions {
    /// Drop points from later parts with time ≤ last time of previous part.
    pub trim_overlap: bool,
    /// Insert interpolated points across time/space gaps between parts.
    pub fill_gaps: bool,
}

impl Default for MergeOptions {
    fn default() -> Self {
        Self {
            trim_overlap: true,
            fill_gaps: false,
        }
    }
}

/// Locked session totals from original parts: distance/time weighted (not mean of speeds).
/// `avg_mps = total_dist / total_moving`.
#[derive(Debug, Clone, Copy)]
pub struct LockedSessionTotals {
    pub distance_m: f64,
    pub moving_s: f64,
    pub elapsed_s: f64,
    pub avg_speed_mps: f64,
    pub avg_power_w: Option<f64>,
    pub avg_hr: Option<f64>,
}

/// Compute merge session totals from each part exactly as its summary card would show:
/// time contribution = distance / displayed_avg_speed (= moving time when card uses dist/time).
/// Overall avg = sum(distance) / sum(time) — never arithmetic mean of km/h values.
/// Never uses wall-clock from first point of file 1 to last of file N (that includes gaps).
pub fn locked_session_totals_from_parts(parts: &[NormalizedActivity]) -> Option<LockedSessionTotals> {
    let mut total_dist = 0.0;
    let mut total_moving = 0.0;
    let mut total_elapsed = 0.0;
    let mut power_acc = 0.0;
    let mut power_w = 0.0;
    let mut hr_acc = 0.0;
    let mut hr_w = 0.0;
    let mut n_dist = 0usize;

    for p in parts {
        // Clone + fill so we never depend on incomplete session messages.
        let mut part = p.clone();
        part.fill_missing_session_metrics();
        let s = part.to_summary("");
        let Some(d) = s.distance_m.filter(|d| d.is_finite() && *d > 0.0) else {
            continue;
        };
        // Time behind the displayed average: dist/speed, else moving, else elapsed
        // of THIS part only (not cross-file wall clock).
        let moving = if let Some(v) = s.avg_speed_mps.filter(|v| v.is_finite() && *v > 1e-9) {
            d / v
        } else if let Some(m) = s.moving_s.or(s.elapsed_s).filter(|m| *m > 0.0) {
            m
        } else {
            continue;
        };
        let elapsed = s.elapsed_s.filter(|e| *e > 0.0).unwrap_or(moving);

        total_dist += d;
        total_moving += moving;
        total_elapsed += elapsed;
        n_dist += 1;

        if let Some(pw) = s.avg_power_w {
            power_acc += pw * moving;
            power_w += moving;
        }
        if let Some(hr) = s.avg_hr {
            hr_acc += hr * moving;
            hr_w += moving;
        }
    }

    if n_dist == 0 || total_moving <= 0.0 {
        return None;
    }

    Some(LockedSessionTotals {
        distance_m: total_dist,
        moving_s: total_moving,
        elapsed_s: total_elapsed.max(total_moving),
        avg_speed_mps: total_dist / total_moving,
        avg_power_w: if power_w > 0.0 {
            Some(power_acc / power_w)
        } else {
            None
        },
        avg_hr: if hr_w > 0.0 {
            Some(hr_acc / hr_w)
        } else {
            None
        },
    })
}

impl NormalizedActivity {
    /// Apply locked totals (authoritative; not overwritten by point-derived estimates).
    pub fn apply_locked_session_totals(&mut self, t: LockedSessionTotals) {
        self.session_distance_m = Some(t.distance_m);
        self.session_moving_s = Some(t.moving_s);
        self.session_elapsed_s = Some(t.elapsed_s);
        self.session_avg_speed = Some(t.avg_speed_mps);
        if let Some(p) = t.avg_power_w {
            self.session_avg_power = Some(p);
        }
        if let Some(h) = t.avg_hr {
            self.session_avg_hr = Some(h);
        }
    }
}

/// Merge multiple normalized activities (already offset).
pub fn merge_normalized(
    parts: &[NormalizedActivity],
    options: MergeOptions,
) -> Result<NormalizedActivity, String> {
    if parts.is_empty() {
        return Err("Keine Teile zum Zusammenfügen.".into());
    }
    if parts.len() == 1 {
        return Ok(parts[0].clone());
    }

    // Totals from original parts — independent of trim / gap-fill / point mutation.
    let locked = locked_session_totals_from_parts(parts);

    let mut result = parts[0].clone();
    // Ensure first part has distance if only GPS
    if result.session_distance_m.is_none() {
        result.recompute_cumulative_distance();
        result.session_distance_m = result.points.iter().rev().find_map(|p| p.distance_m);
    }

    for part in parts.iter().skip(1) {
        let mut right = part.clone();
        if options.trim_overlap {
            if let Some(cutoff) = result.last_time() {
                right.trim_after(cutoff);
            }
        }

        // Distance offset for right part
        let dist_offset = result
            .points
            .iter()
            .rev()
            .find_map(|p| p.distance_m)
            .or(result.session_distance_m)
            .unwrap_or(0.0);

        let right_base = right
            .points
            .iter()
            .find_map(|p| p.distance_m)
            .unwrap_or(0.0);

        for p in &mut right.points {
            if let Some(d) = p.distance_m {
                p.distance_m = Some(d - right_base + dist_offset);
            }
        }

        // Gap fill: bridge last point of left → first of right
        if options.fill_gaps {
            if let (Some(left), Some(right_first)) =
                (result.points.last().cloned(), right.points.first().cloned())
            {
                let bridge = interpolate_gap(&left, &right_first);
                result.points.extend(bridge);
            }
        }

        result.session_ascent_m = sum_opt(result.session_ascent_m, right.session_ascent_m);
        result.session_descent_m = sum_opt(result.session_descent_m, right.session_descent_m);
        result.session_max_power = max_opt(result.session_max_power, right.session_max_power);
        result.session_max_hr = max_opt(result.session_max_hr, right.session_max_hr);

        result.points.append(&mut right.points);
        result.laps.append(&mut right.laps);
        if result.sport.is_none() {
            result.sport = right.sport;
        }
    }

    // Fill missing elevation from track if needed
    if result.session_ascent_m.is_none() || result.session_descent_m.is_none() {
        let (a, d) = compute_ascent_descent(&result.points);
        result.session_ascent_m = result.session_ascent_m.or(a);
        result.session_descent_m = result.session_descent_m.or(d);
    }

    // Authoritative totals: sum of part cards (distance / time), never mean of speeds.
    if let Some(t) = locked {
        result.apply_locked_session_totals(t);
    } else {
        // Fallback if parts lacked session metrics
        if result.session_distance_m.is_none()
            || result.points.iter().all(|p| p.distance_m.is_none())
        {
            result.recompute_cumulative_distance();
            result.session_distance_m = result.points.iter().rev().find_map(|p| p.distance_m);
        }
        result.finalize_session_averages();
    }

    Ok(result)
}

/// Linear interpolation between two points across a time gap (≥ 2 s).
/// Step ≈ median sample rate of typical FIT (~1 s), max 500 bridge points.
fn interpolate_gap(a: &NormPoint, b: &NormPoint) -> Vec<NormPoint> {
    let (Some(t0), Some(t1)) = (a.time, b.time) else {
        return Vec::new();
    };
    let gap_ms = (t1 - t0).num_milliseconds();
    if gap_ms <= 1500 {
        return Vec::new(); // no meaningful gap
    }
    let gap_s = gap_ms as f64 / 1000.0;
    // ~1 Hz, but cap count for huge gaps (e.g. overnight pause)
    let step_s = if gap_s > 500.0 {
        (gap_s / 500.0).ceil().max(1.0)
    } else {
        1.0
    };
    let n = ((gap_s / step_s).floor() as usize).saturating_sub(1).min(500);
    if n == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(n);
    for i in 1..=n {
        let u = i as f64 / (n as f64 + 1.0);
        let time = t0 + Duration::milliseconds((gap_ms as f64 * u).round() as i64);
        let lat = lerp_opt(a.lat, b.lat, u);
        let lon = lerp_opt(a.lon, b.lon, u);
        let ele = lerp_opt(a.ele_m, b.ele_m, u);
        let mut dist = lerp_opt(a.distance_m, b.distance_m, u);
        // If distances missing but GPS present, estimate along chord
        if dist.is_none() {
            if let (Some(la0), Some(lo0), Some(la1), Some(lo1)) = (a.lat, a.lon, b.lat, b.lon) {
                let total = haversine_m(la0, lo0, la1, lo1);
                let base = a.distance_m.unwrap_or(0.0);
                dist = Some(base + total * u);
            }
        }
        // Prefer lerped edge speeds; never invent absurd gap speeds (Strava max-speed spikes)
        const GLITCH_MPS: f64 = 30.0;
        let speed = {
            let lerped = lerp_opt(a.speed_mps, b.speed_mps, u);
            let chord = match (a.lat, a.lon, b.lat, b.lon) {
                (Some(la0), Some(lo0), Some(la1), Some(lo1)) if gap_s > 0.0 => {
                    Some(haversine_m(la0, lo0, la1, lo1) / gap_s)
                }
                _ => None,
            };
            match (lerped, chord) {
                (Some(l), _) if l.is_finite() && l <= GLITCH_MPS => Some(l.max(0.0)),
                (_, Some(c)) if c.is_finite() && c <= GLITCH_MPS => Some(c.max(0.0)),
                (Some(l), Some(c)) => Some(l.min(c).clamp(0.0, GLITCH_MPS)),
                _ => None,
            }
        };
        out.push(NormPoint {
            time: Some(time),
            lat,
            lon,
            ele_m: ele,
            distance_m: dist,
            speed_mps: speed,
            hr: lerp_u8(a.hr, b.hr, u),
            cad: lerp_u8(a.cad, b.cad, u),
            power_w: lerp_u16(a.power_w, b.power_w, u),
        });
    }
    out
}

fn lerp_opt(a: Option<f64>, b: Option<f64>, u: f64) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + (y - x) * u),
        (Some(x), None) | (None, Some(x)) => Some(x),
        _ => None,
    }
}

fn lerp_u8(a: Option<u8>, b: Option<u8>, u: f64) -> Option<u8> {
    match (a, b) {
        (Some(x), Some(y)) => Some((x as f64 + (y as f64 - x as f64) * u).round() as u8),
        (Some(x), None) | (None, Some(x)) => Some(x),
        _ => None,
    }
}

fn lerp_u16(a: Option<u16>, b: Option<u16>, u: f64) -> Option<u16> {
    match (a, b) {
        (Some(x), Some(y)) => Some((x as f64 + (y as f64 - x as f64) * u).round() as u16),
        (Some(x), None) | (None, Some(x)) => Some(x),
        _ => None,
    }
}

fn sum_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        _ => None,
    }
}

/// Duration estimate when GPX/FIT has points but no timestamps.
/// Bike computers and Strava streams are typically ~1 Hz → (n-1) seconds.
fn estimate_duration_1hz_s(n_points: usize) -> Option<f64> {
    if n_points >= 2 {
        Some((n_points - 1) as f64)
    } else {
        None
    }
}

/// Moving time from track: sum of short inter-point intervals with movement.
/// Gaps ≥ 30 s (auto-pause / stop) are excluded — critical so multi-file merges
/// don't treat lunch breaks as riding time when session timer is missing.
fn compute_track_moving_s(points: &[NormPoint]) -> Option<f64> {
    const MAX_GAP_S: f64 = 30.0;
    const MIN_MOVE_M: f64 = 0.5;
    const MIN_SPEED_MPS: f64 = 0.3;

    let mut total = 0.0;
    let mut any = false;
    let mut prev: Option<&NormPoint> = None;
    for p in points {
        if let Some(a) = prev {
            if let (Some(t0), Some(t1)) = (a.time, p.time) {
                let dt = (t1 - t0).num_milliseconds() as f64 / 1000.0;
                if dt > 0.0 && dt <= MAX_GAP_S {
                    let moved = match (a.lat, a.lon, p.lat, p.lon) {
                        (Some(la0), Some(lo0), Some(la1), Some(lo1)) => {
                            haversine_m(la0, lo0, la1, lo1) >= MIN_MOVE_M
                        }
                        _ => false,
                    };
                    let fast_enough = p
                        .speed_mps
                        .or(a.speed_mps)
                        .is_some_and(|v| v.is_finite() && v >= MIN_SPEED_MPS);
                    // Count interval if moving OR continuous sample with short gap
                    // (cadence devices without GPS still advance time while riding).
                    if moved || fast_enough || (dt <= 3.0 && (moved || p.distance_m.is_some())) {
                        total += dt;
                        any = true;
                    } else if dt <= 3.0 {
                        // 1 Hz stream without speed/GPS: still count short ticks
                        total += dt;
                        any = true;
                    }
                }
            }
        }
        prev = Some(p);
    }
    if any && total > 0.0 {
        Some(total)
    } else {
        None
    }
}

/// Time-weighted mean of point speeds (fallback only).
fn compute_time_weighted_avg_speed_mps(points: &[NormPoint]) -> Option<f64> {
    const MAX_GAP_S: f64 = 30.0;
    let mut acc = 0.0;
    let mut w = 0.0;
    let mut prev: Option<&NormPoint> = None;
    for p in points {
        if let Some(a) = prev {
            if let (Some(t0), Some(t1), Some(v)) = (a.time, p.time, p.speed_mps.or(a.speed_mps)) {
                let dt = (t1 - t0).num_milliseconds() as f64 / 1000.0;
                if dt > 0.0 && dt <= MAX_GAP_S && v.is_finite() && v >= 0.0 && v < 30.0 {
                    acc += v * dt;
                    w += dt;
                }
            }
        }
        prev = Some(p);
    }
    if w > 0.0 {
        Some(acc / w)
    } else {
        None
    }
}

fn max_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        _ => None,
    }
}

pub fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R: f64 = 6_371_000.0;
    let to_rad = std::f64::consts::PI / 180.0;
    let dlat = (lat2 - lat1) * to_rad;
    let dlon = (lon2 - lon1) * to_rad;
    let a = (dlat / 2.0).sin().powi(2)
        + (lat1 * to_rad).cos() * (lat2 * to_rad).cos() * (dlon / 2.0).sin().powi(2);
    2.0 * R * a.sqrt().asin()
}

fn compute_track_distance_m(points: &[NormPoint]) -> Option<f64> {
    let mut total = 0.0;
    let mut prev = None;
    let mut any = false;
    for p in points {
        if let (Some(lat), Some(lon)) = (p.lat, p.lon) {
            if let Some((plat, plon)) = prev {
                total += haversine_m(plat, plon, lat, lon);
                any = true;
            }
            prev = Some((lat, lon));
        }
    }
    any.then_some(total)
}

fn compute_ascent_descent(points: &[NormPoint]) -> (Option<f64>, Option<f64>) {
    let mut ascent = 0.0;
    let mut descent = 0.0;
    let mut prev: Option<f64> = None;
    let mut any = false;
    for p in points {
        if let Some(e) = p.ele_m {
            if let Some(pe) = prev {
                let d = e - pe;
                if d > 0.5 {
                    ascent += d;
                    any = true;
                } else if d < -0.5 {
                    descent += -d;
                    any = true;
                }
            }
            prev = Some(e);
        }
    }
    if any {
        (Some(ascent), Some(descent))
    } else {
        (None, None)
    }
}

fn mean_opt_u16(points: &[NormPoint], f: impl Fn(&NormPoint) -> Option<u16>) -> Option<f64> {
    let vals: Vec<f64> = points.iter().filter_map(|p| f(p).map(|v| v as f64)).collect();
    if vals.is_empty() {
        None
    } else {
        Some(vals.iter().sum::<f64>() / vals.len() as f64)
    }
}

fn max_opt_u16(points: &[NormPoint], f: impl Fn(&NormPoint) -> Option<u16>) -> Option<f64> {
    points.iter().filter_map(|p| f(p).map(|v| v as f64)).reduce(f64::max)
}

fn mean_opt_u8(points: &[NormPoint], f: impl Fn(&NormPoint) -> Option<u8>) -> Option<f64> {
    let vals: Vec<f64> = points.iter().filter_map(|p| f(p).map(|v| v as f64)).collect();
    if vals.is_empty() {
        None
    } else {
        Some(vals.iter().sum::<f64>() / vals.len() as f64)
    }
}

fn max_opt_u8(points: &[NormPoint], f: impl Fn(&NormPoint) -> Option<u8>) -> Option<u8> {
    points.iter().filter_map(f).max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn trim_overlap_keeps_later_points() {
        let t0 = Utc.with_ymd_and_hms(2024, 1, 1, 10, 0, 0).unwrap();
        let mut a = NormalizedActivity {
            points: vec![
                NormPoint {
                    time: Some(t0),
                    lat: Some(48.0),
                    lon: Some(11.0),
                    distance_m: Some(0.0),
                    ..Default::default()
                },
                NormPoint {
                    time: Some(t0 + Duration::seconds(100)),
                    lat: Some(48.001),
                    lon: Some(11.001),
                    distance_m: Some(100.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let b = NormalizedActivity {
            points: vec![
                NormPoint {
                    time: Some(t0 + Duration::seconds(50)),
                    lat: Some(48.0005),
                    lon: Some(11.0005),
                    distance_m: Some(0.0),
                    ..Default::default()
                },
                NormPoint {
                    time: Some(t0 + Duration::seconds(200)),
                    lat: Some(48.002),
                    lon: Some(11.002),
                    distance_m: Some(150.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        a.apply_time_offset(0);
        let merged = merge_normalized(
            &[a, b],
            MergeOptions {
                trim_overlap: true,
                fill_gaps: false,
            },
        )
        .unwrap();
        assert_eq!(merged.points.len(), 3);
        assert_eq!(
            merged.points.last().unwrap().time,
            Some(t0 + Duration::seconds(200))
        );
    }

    #[test]
    fn per_part_offset_shifts_times() {
        let t0 = Utc.with_ymd_and_hms(2024, 1, 1, 10, 0, 0).unwrap();
        let mut act = NormalizedActivity {
            points: vec![NormPoint {
                time: Some(t0),
                ..Default::default()
            }],
            ..Default::default()
        };
        act.apply_time_offset(3600);
        assert_eq!(act.points[0].time, Some(t0 + Duration::seconds(3600)));
    }

    #[test]
    fn fill_missing_metrics_enables_avg_speed() {
        let t0 = Utc.with_ymd_and_hms(2024, 6, 1, 10, 0, 0).unwrap();
        // 10 km in 1200 s = 30 km/h — no session fields
        let mut act = NormalizedActivity {
            points: vec![
                NormPoint {
                    time: Some(t0),
                    lat: Some(48.0),
                    lon: Some(11.0),
                    distance_m: Some(0.0),
                    ..Default::default()
                },
                NormPoint {
                    time: Some(t0 + Duration::seconds(1200)),
                    lat: Some(48.09),
                    lon: Some(11.0),
                    distance_m: Some(10_000.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        act.fill_missing_session_metrics();
        let s = act.to_summary("t");
        assert!(s.distance_m.unwrap() > 9000.0);
        assert!(s.moving_s.or(s.elapsed_s).unwrap() > 1000.0);
        let kmh = s.avg_speed_mps.unwrap() * 3.6;
        assert!(
            (kmh - 30.0).abs() < 1.0,
            "expected ~30 km/h from track, got {kmh}"
        );
        assert!(!s.speed_estimated);
    }

    #[test]
    fn timeless_gpx_estimates_1hz_and_merge_is_dist_over_time() {
        // Two segments without timestamps (Strava privacy GPX style).
        // n=3601 points → 3600 s; 30 km → 30 km/h each.
        fn make_part(n: usize, dist_m: f64) -> NormalizedActivity {
            let mut points = Vec::with_capacity(n);
            for i in 0..n {
                let u = i as f64 / (n - 1) as f64;
                points.push(NormPoint {
                    time: None,
                    lat: Some(48.0 + u * 0.01),
                    lon: Some(11.0),
                    distance_m: Some(dist_m * u),
                    ..Default::default()
                });
            }
            let mut a = NormalizedActivity {
                points,
                ..Default::default()
            };
            a.fill_missing_session_metrics();
            a
        }
        let a = make_part(3601, 30_000.0);
        let b = make_part(3601, 60_000.0);
        let sa = a.to_summary("a");
        let sb = b.to_summary("b");
        assert!(sa.speed_estimated && sb.speed_estimated);
        let ka = sa.avg_speed_mps.unwrap() * 3.6;
        let kb = sb.avg_speed_mps.unwrap() * 3.6;
        assert!((ka - 30.0).abs() < 0.5, "part a {ka}");
        assert!((kb - 60.0).abs() < 0.5, "part b {kb}");

        let locked = locked_session_totals_from_parts(&[a, b]).unwrap();
        // 90 km / (3600+3600)s = 45 km/h — not mean of 30 and 60 (=45 actually same)
        // Use unequal: already 30 and 60 → overall 45
        let kmh = locked.avg_speed_mps * 3.6;
        assert!((kmh - 45.0).abs() < 0.5, "merge {kmh}");
        // Must not be part0 distance only with full time (~15 km/h)
        assert!(kmh > 40.0);
    }

    #[test]
    fn merge_avg_speed_is_distance_over_time_not_mean() {
        // 36.50 km @ 29.1 km/h + 63.71 km @ 25.8 km/h → ~26.91 km/h (not ~27.45 mean)
        let v1 = 29.1 / 3.6;
        let v2 = 25.8 / 3.6;
        let d1 = 36_500.0;
        let d2 = 63_710.0;
        let t1 = d1 / v1;
        let t2 = d2 / v2;
        // Case A: consistent timer + avg
        let a = NormalizedActivity {
            session_distance_m: Some(d1),
            session_moving_s: Some(t1),
            session_elapsed_s: Some(t1),
            session_avg_speed: Some(v1),
            points: vec![NormPoint {
                time: Some(Utc.with_ymd_and_hms(2024, 6, 1, 10, 0, 0).unwrap()),
                distance_m: Some(0.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let b = NormalizedActivity {
            session_distance_m: Some(d2),
            session_moving_s: Some(t2),
            session_elapsed_s: Some(t2),
            session_avg_speed: Some(v2),
            points: vec![NormPoint {
                time: Some(Utc.with_ymd_and_hms(2024, 6, 1, 14, 0, 0).unwrap()),
                distance_m: Some(0.0),
                ..Default::default()
            }],
            ..Default::default()
        };
        let merged = merge_normalized(
            &[a.clone(), b.clone()],
            MergeOptions {
                trim_overlap: false,
                fill_gaps: false,
            },
        )
        .unwrap();
        let summary = merged.to_summary("test");
        let kmh = summary.avg_speed_mps.unwrap() * 3.6;
        assert!(
            (kmh - 26.91).abs() < 0.05,
            "expected ~26.91 km/h, got {kmh:.2}"
        );
        assert!((kmh - 27.45).abs() > 0.2);
        assert!((kmh - 27.8).abs() > 0.2);

        let locked = locked_session_totals_from_parts(&[a, b]).unwrap();
        let locked_kmh = locked.avg_speed_mps * 3.6;
        assert!(
            (locked_kmh - 26.91).abs() < 0.05,
            "locked totals expected ~26.91, got {locked_kmh:.2}"
        );
        assert!((locked.moving_s - (t1 + t2)).abs() < 1.0);
        assert!((locked.distance_m - (d1 + d2)).abs() < 1.0);
    }
}
