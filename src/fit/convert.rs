//! Convert between NormalizedActivity and FIT messages.

use chrono::{TimeZone, Utc};
use rustyfit::profile::mesgdef::{Activity, Event, FileId, Record, Session};
use rustyfit::profile::typedef::{self, MesgNum};
use rustyfit::proto::{Message, Value, FIT};
use rustyfit::semconv;

use crate::model::{NormPoint, NormalizedActivity};

/// Build a Strava-compatible Activity FIT from normalized points.
pub fn normalized_to_fit(norm: &NormalizedActivity) -> anyhow::Result<FIT> {
    let mut norm = norm.clone();
    norm.ensure_point_times();

    // Drop points that still lack time (should not happen after ensure)
    let points: Vec<&NormPoint> = norm.points.iter().filter(|p| p.time.is_some()).collect();
    if points.is_empty() {
        anyhow::bail!("Keine Trackpunkte mit Zeitstempel – Strava lehnt die Datei ab.");
    }

    let mut messages: Vec<Message> = Vec::new();

    let mut file_id = FileId::new();
    file_id.r#type = typedef::File::ACTIVITY;
    file_id.manufacturer = typedef::Manufacturer::DEVELOPMENT;
    file_id.product = 0;
    file_id.time_created = first_fit_time(&norm).unwrap_or_else(|| {
        typedef::DateTime::from_unix_timestamp(
            points[0].time.map(|t| t.timestamp()).unwrap_or(0),
        )
    });
    messages.push(Message::from(file_id));

    // Timer start event (helps some platforms parse activities)
    if let Some(t0) = first_fit_time(&norm) {
        let mut ev = Event::new();
        ev.timestamp = t0;
        ev.event = typedef::Event::TIMER;
        ev.event_type = typedef::EventType::START;
        messages.push(Message::from(ev));
    }

    for p in &points {
        let rec = point_to_record(p);
        // Double-check timestamp is valid FIT epoch
        if rec.timestamp.0 == u32::MAX || rec.timestamp.0 < typedef::DateTime::MIN.0 {
            continue;
        }
        messages.push(Message::from(rec));
    }

    if !messages.iter().any(|m| m.num == MesgNum::RECORD) {
        anyhow::bail!("Keine gültigen FIT-Records mit Timestamp erzeugt.");
    }

    if let Some(t1) = last_fit_time(&norm) {
        let mut ev = Event::new();
        ev.timestamp = t1;
        ev.event = typedef::Event::TIMER;
        ev.event_type = typedef::EventType::STOP_ALL;
        messages.push(Message::from(ev));
    }

    let session = build_session(&norm);
    messages.push(Message::from(session));

    let mut activity = Activity::new();
    if let Some(t) = last_fit_time(&norm) {
        activity.timestamp = t;
    }
    if let Some(mov) = norm.session_moving_s.or(norm.session_elapsed_s) {
        activity.set_total_timer_time_scaled(mov);
    } else if let (Some(a), Some(b)) = (norm.first_time(), norm.last_time()) {
        let secs = (b - a).num_seconds().max(0) as f64;
        activity.set_total_timer_time_scaled(secs);
    }
    activity.num_sessions = 1;
    activity.r#type = typedef::Activity::MANUAL;
    activity.event = typedef::Event::ACTIVITY;
    activity.event_type = typedef::EventType::STOP;
    messages.push(Message::from(activity));

    Ok(FIT {
        messages,
        ..Default::default()
    })
}

fn point_to_record(p: &NormPoint) -> Record {
    let mut rec = Record::new();
    if let Some(t) = p.time {
        rec.timestamp = typedef::DateTime::from_unix_timestamp(t.timestamp());
    }
    if let Some(lat) = p.lat {
        rec.set_position_lat_degrees(lat);
    }
    if let Some(lon) = p.lon {
        rec.set_position_long_degrees(lon);
    }
    if let Some(ele) = p.ele_m {
        rec.set_altitude_scaled(ele);
    }
    if let Some(d) = p.distance_m {
        rec.set_distance_scaled(d);
    }
    // Only write plausible speeds; omit spikes so Strava won't treat them as max speed
    if let Some(s) = p.speed_mps {
        if s.is_finite() && (0.0..=30.0).contains(&s) {
            rec.set_speed_scaled(s);
        }
    }
    if let Some(hr) = p.hr {
        rec.heart_rate = hr;
    }
    if let Some(c) = p.cad {
        rec.cadence = c;
    }
    if let Some(pw) = p.power_w {
        rec.power = pw;
    }
    rec
}

fn build_session(norm: &NormalizedActivity) -> Session {
    // Lock averages to distance/time at write time (authoritative for FIT/Strava).
    let mut norm = norm.clone();
    norm.finalize_session_averages();

    let mut ses = Session::new();
    if let Some(t) = first_fit_time(&norm) {
        ses.start_time = t;
    }
    if let Some(t) = last_fit_time(&norm) {
        ses.timestamp = t;
    }
    if let Some(e) = norm.session_elapsed_s {
        ses.set_total_elapsed_time_scaled(e);
    } else if let (Some(a), Some(b)) = (norm.first_time(), norm.last_time()) {
        let secs = (b - a).num_milliseconds().max(0) as f64 / 1000.0;
        ses.set_total_elapsed_time_scaled(secs);
    }
    let timer = norm
        .session_moving_s
        .or(norm.session_elapsed_s)
        .unwrap_or_else(|| {
            match (norm.first_time(), norm.last_time()) {
                (Some(a), Some(b)) => (b - a).num_milliseconds().max(0) as f64 / 1000.0,
                _ => 0.0,
            }
        });
    if timer > 0.0 {
        ses.set_total_timer_time_scaled(timer);
        ses.set_total_moving_time_scaled(timer);
    } else {
        ses.total_timer_time = ses.total_elapsed_time;
    }
    if let Some(d) = norm.session_distance_m {
        ses.set_total_distance_scaled(d);
    }
    if let Some(a) = norm.session_ascent_m {
        ses.total_ascent = a.round().clamp(0.0, u16::MAX as f64 - 1.0) as u16;
    }
    if let Some(d) = norm.session_descent_m {
        ses.total_descent = d.round().clamp(0.0, u16::MAX as f64 - 1.0) as u16;
    }
    if let Some(p) = norm.session_avg_power {
        ses.avg_power = p.round().clamp(0.0, u16::MAX as f64 - 1.0) as u16;
    }
    if let Some(p) = norm.session_max_power {
        ses.max_power = p.round().clamp(0.0, u16::MAX as f64 - 1.0) as u16;
    }
    if let Some(h) = norm.session_avg_hr {
        ses.avg_heart_rate = h.round().clamp(0.0, 254.0) as u8;
    }
    if let Some(h) = norm.session_max_hr {
        ses.max_heart_rate = h.round().clamp(0.0, 254.0) as u8;
    }
    // Always write avg = distance / timer when both known (true overall average).
    let avg_speed = match (norm.session_distance_m, timer > 0.0) {
        (Some(d), true) if d >= 0.0 => Some(d / timer),
        _ => norm.session_avg_speed,
    };
    if let Some(sp) = avg_speed {
        if sp.is_finite() && (0.0..=30.0).contains(&sp) {
            ses.set_avg_speed_scaled(sp);
            ses.set_enhanced_avg_speed_scaled(sp);
        }
    }
    // max_speed from clean point speeds only
    if let Some(mx) = norm
        .points
        .iter()
        .filter_map(|p| p.speed_mps)
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 30.0)
        .fold(None, |acc: Option<f64>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        })
    {
        ses.set_max_speed_scaled(mx);
        ses.set_enhanced_max_speed_scaled(mx);
    }
    if let Some(lat) = norm.points.iter().find_map(|p| p.lat) {
        if let Some(sc) = semconv::to_semicircles(lat) {
            ses.start_position_lat = sc;
        }
    }
    if let Some(lon) = norm.points.iter().find_map(|p| p.lon) {
        if let Some(sc) = semconv::to_semicircles(lon) {
            ses.start_position_long = sc;
        }
    }
    ses.num_laps = 1;
    ses.first_lap_index = 0;
    ses.event = typedef::Event::SESSION;
    ses.event_type = typedef::EventType::STOP;
    ses.sport = typedef::Sport::GENERIC;
    ses
}

fn first_fit_time(norm: &NormalizedActivity) -> Option<typedef::DateTime> {
    norm.first_time()
        .map(|t| typedef::DateTime::from_unix_timestamp(t.timestamp()))
}

fn last_fit_time(norm: &NormalizedActivity) -> Option<typedef::DateTime> {
    norm.last_time()
        .map(|t| typedef::DateTime::from_unix_timestamp(t.timestamp()))
}

/// Shift timestamp-like fields on a raw message by offset seconds (FIT epoch domain).
pub fn shift_message_times(msg: &mut Message, offset_secs: i64) {
    if offset_secs == 0 {
        return;
    }
    const TIME_FIELDS: &[u8] = &[253, 2, 4, 5];
    for field in &mut msg.fields {
        if !TIME_FIELDS.contains(&field.num) {
            continue;
        }
        if let Value::Uint32(v) = &mut field.value {
            if *v != u32::MAX && *v >= typedef::DateTime::MIN.0 {
                let new_v = *v as i64 + offset_secs;
                if new_v >= 0 && new_v < u32::MAX as i64 {
                    *v = new_v as u32;
                }
            }
        }
    }
}

/// Offset cumulative distance on record messages.
pub fn offset_record_distance(msg: &mut Message, distance_offset_m: f64) {
    if msg.num != MesgNum::RECORD || distance_offset_m == 0.0 {
        return;
    }
    for field in &mut msg.fields {
        if field.num == Record::DISTANCE {
            if let Value::Uint32(v) = &mut field.value {
                if *v != u32::MAX {
                    let meters = *v as f64 / 100.0 + distance_offset_m;
                    let raw = (meters * 100.0).round();
                    if raw >= 0.0 && raw < u32::MAX as f64 {
                        *v = raw as u32;
                    }
                }
            }
        }
    }
}

pub fn message_timestamp_unix(msg: &Message) -> Option<i64> {
    msg.fields
        .iter()
        .find(|f| f.num == 253)
        .and_then(|f| match f.value {
            Value::Uint32(v) if v != u32::MAX => typedef::DateTime(v).unix_timestamp(),
            _ => None,
        })
}

pub fn message_distance_m(msg: &Message) -> Option<f64> {
    if msg.num != MesgNum::RECORD {
        return None;
    }
    msg.fields
        .iter()
        .find(|f| f.num == Record::DISTANCE)
        .and_then(|f| match f.value {
            Value::Uint32(v) if v != u32::MAX => Some(v as f64 / 100.0),
            _ => None,
        })
}

#[allow(dead_code)]
pub fn utc_from_fit(dt: typedef::DateTime) -> Option<chrono::DateTime<Utc>> {
    dt.unix_timestamp()
        .and_then(|s| Utc.timestamp_opt(s, 0).single())
}
