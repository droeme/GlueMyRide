use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use chrono::{TimeZone, Utc};
use gpx::read;

use crate::model::{
    LoadedPart, NormPoint, NormalizedActivity, SourceKind,
};

pub fn load_gpx(path: &Path) -> Result<LoadedPart> {
    let file = File::open(path)
        .with_context(|| format!("Datei konnte nicht geöffnet werden: {}", path.display()))?;
    let reader = BufReader::new(file);
    let gpx = read(reader).map_err(|e| anyhow!("GPX-Parsefehler: {e}"))?;

    let mut normalized = NormalizedActivity::default();

    for track in &gpx.tracks {
        if normalized.sport.is_none() {
            normalized.sport = track.type_.clone().or_else(|| track.name.clone());
        }
        for seg in &track.segments {
            for wpt in &seg.points {
                let point = wpt.point();
                let time = wpt.time.as_ref().and_then(|t| {
                    // gpx::Time implements conversion via chrono in recent gpx
                    time_to_utc(t)
                });
                normalized.points.push(NormPoint {
                    time,
                    lat: Some(point.y()),
                    lon: Some(point.x()),
                    ele_m: wpt.elevation,
                    distance_m: None,
                    speed_mps: wpt.speed,
                    hr: extract_hr(wpt),
                    cad: extract_cad(wpt),
                    power_w: None,
                });
            }
        }
    }

    // Routes as fallback
    if normalized.points.is_empty() {
        for route in &gpx.routes {
            for wpt in &route.points {
                let point = wpt.point();
                normalized.points.push(NormPoint {
                    time: wpt.time.as_ref().and_then(time_to_utc),
                    lat: Some(point.y()),
                    lon: Some(point.x()),
                    ele_m: wpt.elevation,
                    ..Default::default()
                });
            }
        }
    }

    if normalized.points.is_empty() {
        return Err(anyhow!(
            "Keine Track- oder Routenpunkte in {}",
            path.display()
        ));
    }

    normalized.recompute_cumulative_distance();
    if let Some(d) = normalized.points.iter().rev().find_map(|p| p.distance_m) {
        normalized.session_distance_m = Some(d);
    }
    normalized.fill_missing_session_metrics();

    let label = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    let summary = normalized.to_summary(label);

    Ok(LoadedPart {
        path: path.to_path_buf(),
        kind: SourceKind::Gpx,
        summary,
        normalized,
        fit_messages: None,
    })
}

fn time_to_utc(t: &gpx::Time) -> Option<chrono::DateTime<Utc>> {
    let odt: time::OffsetDateTime = (*t).into();
    Utc.timestamp_opt(odt.unix_timestamp(), 0).single()
}

fn extract_hr(_wpt: &gpx::Waypoint) -> Option<u8> {
    // Extensions vary; leave empty unless standard fields appear later
    None
}

fn extract_cad(_wpt: &gpx::Waypoint) -> Option<u8> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fit::merge_parts_normalized;
    use crate::model::MergeOptions;
    use std::path::Path;

    #[test]
    fn load_strava_timeless_gpx_desktop_samples_if_present() {
        let p1 = Path::new(r"D:\_Windows_User_\Thomas\Desktop\Fahrt_am_Morgen.gpx");
        let p2 = Path::new(
            r"D:\_Windows_User_\Thomas\Desktop\Arber_leider_nicht_ganz_aufgenommen_.gpx",
        );
        if !p1.is_file() || !p2.is_file() {
            return;
        }
        let a = load_gpx(p1).expect("morgen");
        let b = load_gpx(p2).expect("arber");
        assert!(a.summary.distance_m.unwrap() > 50_000.0, "morgen dist");
        assert!(b.summary.distance_m.unwrap() > 30_000.0, "arber dist");
        assert!(a.summary.avg_speed_mps.is_some(), "morgen speed");
        assert!(b.summary.avg_speed_mps.is_some(), "arber speed");
        assert!(a.summary.speed_estimated);
        let ka = a.summary.avg_speed_mps.unwrap() * 3.6;
        let kb = b.summary.avg_speed_mps.unwrap() * 3.6;
        // 1 Hz estimate on these files: ~26 and ~31 km/h
        assert!((20.0..40.0).contains(&ka), "morgen km/h {ka}");
        assert!((20.0..40.0).contains(&kb), "arber km/h {kb}");

        let merged = merge_parts_normalized(
            &[(a, 0), (b, 0)],
            MergeOptions {
                trim_overlap: true,
                fill_gaps: false,
            },
        )
        .unwrap();
        let s = merged.to_summary("m");
        let kmh = s.avg_speed_mps.unwrap() * 3.6;
        let dist = s.distance_m.unwrap() / 1000.0;
        assert!(dist > 90.0 && dist < 110.0, "merge dist {dist}");
        // Must NOT be ~10 km/h (part0 dist / full 1Hz time bug)
        assert!(kmh > 20.0, "merge km/h too low: {kmh}");
        assert!(kmh < 40.0, "merge km/h too high: {kmh}");
        eprintln!("desktop GPX merge: {dist:.2} km @ {kmh:.1} km/h");
    }
}
