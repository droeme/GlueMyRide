use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use chrono::{TimeZone, Utc};
use embedded_io_adapters::std::FromStd;
use rustyfit::profile::mesgdef::{self, Record, Session};
use rustyfit::profile::typedef::MesgNum;
use rustyfit::proto::FIT;
use rustyfit::Decoder;

use crate::model::{LoadedPart, NormLap, NormPoint, NormalizedActivity, SourceKind};

pub fn load_fit(path: &Path) -> Result<LoadedPart> {
    let file = File::open(path)
        .with_context(|| format!("Datei konnte nicht geöffnet werden: {}", path.display()))?;
    let br = BufReader::new(file);
    let mut reader = FromStd::new(br);
    let mut dec = Decoder::new();
    let fit: FIT = dec
        .decode(&mut reader)?
        .ok_or_else(|| anyhow!("Leere oder ungültige FIT-Datei: {}", path.display()))?;

    let mut normalized = NormalizedActivity::default();
    let mut session_found = false;

    for mesg in &fit.messages {
        match mesg.num {
            MesgNum::RECORD => {
                let rec = Record::from(mesg);
                normalized.points.push(record_to_point(&rec));
            }
            MesgNum::SESSION => {
                let ses = Session::from(mesg);
                apply_session(&mut normalized, &ses);
                session_found = true;
            }
            MesgNum::LAP => {
                let lap = mesgdef::Lap::from(mesg);
                normalized.laps.push(NormLap {
                    start: fit_time_to_utc(lap.start_time),
                    end: fit_time_to_utc(lap.timestamp),
                    distance_m: scaled_u32(lap.total_distance, 100.0),
                    elapsed_s: scaled_u32(lap.total_elapsed_time, 1000.0),
                });
            }
            _ => {}
        }
    }

    if normalized.points.is_empty() && !session_found {
        return Err(anyhow!(
            "Keine Aktivitätsdaten (Records/Session) in {}",
            path.display()
        ));
    }

    // Many FIT files omit usable session avg_speed / timer; derive from records.
    normalized.fill_missing_session_metrics();

    let label = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    let summary = normalized.to_summary(label);
    let messages = fit.messages;

    Ok(LoadedPart {
        path: path.to_path_buf(),
        kind: SourceKind::Fit,
        summary,
        normalized,
        fit_messages: Some(messages),
    })
}

fn record_to_point(rec: &Record) -> NormPoint {
    NormPoint {
        time: fit_time_to_utc(rec.timestamp),
        lat: rec.position_lat_degrees(),
        lon: rec.position_long_degrees(),
        ele_m: rec
            .enhanced_altitude_scaled()
            .or_else(|| rec.altitude_scaled()),
        distance_m: rec.distance_scaled(),
        speed_mps: rec.enhanced_speed_scaled().or_else(|| rec.speed_scaled()),
        hr: valid_u8(rec.heart_rate),
        cad: valid_u8(rec.cadence),
        power_w: valid_u16(rec.power),
    }
}

fn apply_session(norm: &mut NormalizedActivity, ses: &Session) {
    if norm.points.is_empty() {
        if let Some(t) = fit_time_to_utc(ses.start_time) {
            norm.points.push(NormPoint {
                time: Some(t),
                lat: ses.start_position_lat_degrees(),
                lon: ses.start_position_long_degrees(),
                ..Default::default()
            });
        }
    }
    norm.session_elapsed_s = ses.total_elapsed_time_scaled();
    norm.session_moving_s = ses
        .total_timer_time_scaled()
        .or_else(|| scaled_u32(ses.total_moving_time, 1000.0));
    norm.session_distance_m = ses.total_distance_scaled();
    if ses.total_ascent != u16::MAX {
        norm.session_ascent_m = Some(ses.total_ascent as f64);
    }
    if ses.total_descent != u16::MAX {
        norm.session_descent_m = Some(ses.total_descent as f64);
    }
    if ses.avg_power != u16::MAX {
        norm.session_avg_power = Some(ses.avg_power as f64);
    }
    if ses.max_power != u16::MAX {
        norm.session_max_power = Some(ses.max_power as f64);
    }
    if ses.avg_heart_rate != u8::MAX {
        norm.session_avg_hr = Some(ses.avg_heart_rate as f64);
    }
    if ses.max_heart_rate != u8::MAX {
        norm.session_max_hr = Some(ses.max_heart_rate as f64);
    }
    norm.session_avg_speed = ses
        .enhanced_avg_speed_scaled()
        .or_else(|| ses.avg_speed_scaled())
        .or_else(|| {
            // Derive from distance / timer when device omitted avg_speed fields.
            match (
                ses.total_distance_scaled(),
                ses.total_timer_time_scaled()
                    .or_else(|| ses.total_moving_time_scaled())
                    .or_else(|| ses.total_elapsed_time_scaled()),
            ) {
                (Some(d), Some(t)) if t > 0.0 => Some(d / t),
                _ => None,
            }
        });
    norm.sport = Some(format!("{:?}", ses.sport));
}

fn fit_time_to_utc(dt: rustyfit::profile::typedef::DateTime) -> Option<chrono::DateTime<Utc>> {
    dt.unix_timestamp()
        .and_then(|secs| Utc.timestamp_opt(secs, 0).single())
}

fn scaled_u32(raw: u32, scale: f64) -> Option<f64> {
    if raw == u32::MAX {
        None
    } else {
        Some(raw as f64 / scale)
    }
}

fn valid_u8(v: u8) -> Option<u8> {
    if v == u8::MAX {
        None
    } else {
        Some(v)
    }
}

fn valid_u16(v: u16) -> Option<u16> {
    if v == u16::MAX {
        None
    } else {
        Some(v)
    }
}
