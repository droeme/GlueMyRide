use anyhow::{anyhow, Result};
use chrono::{TimeZone, Utc};
use gpx::{write, Gpx, GpxVersion, Metadata, Track, TrackSegment, Waypoint};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use crate::model::NormalizedActivity;

pub fn normalized_to_gpx(norm: &NormalizedActivity) -> Gpx {
    let mut norm = norm.clone();
    // Strava rejects GPS files without per-point time
    norm.ensure_point_times();

    let mut segment = TrackSegment::new();
    for p in &norm.points {
        let (Some(lat), Some(lon)) = (p.lat, p.lon) else {
            continue;
        };
        let Some(t) = p.time else {
            continue;
        };
        let mut wpt = Waypoint::new(geo_types::Point::new(lon, lat));
        wpt.elevation = p.ele_m;
        wpt.speed = p.speed_mps;
        wpt.time = unix_to_gpx_time(t.timestamp());
        // Skip if time conversion failed
        if wpt.time.is_none() {
            continue;
        }
        segment.points.push(wpt);
    }

    let mut track = Track::new();
    track.name = Some("Merged".into());
    track.type_ = norm.sport.clone();
    track.segments.push(segment);

    let mut meta = Metadata::default();
    meta.name = Some("Merged tour".into());
    if let Some(t) = norm.first_time() {
        meta.time = unix_to_gpx_time(t.timestamp());
    }

    Gpx {
        version: GpxVersion::Gpx11,
        creator: Some("GlueMyRide with barometer".into()),
        metadata: Some(meta),
        waypoints: vec![],
        tracks: vec![track],
        routes: vec![],
    }
}

pub fn write_gpx(path: &Path, gpx: &Gpx) -> Result<()> {
    if gpx.tracks.iter().all(|t| t.segments.iter().all(|s| s.points.is_empty())) {
        return Err(anyhow!(
            "GPX enthält keine Trackpunkte mit Zeit – Strava würde die Datei ablehnen."
        ));
    }
    let file = File::create(path)
        .map_err(|e| anyhow!("Ausgabe konnte nicht erstellt werden: {e}"))?;
    let writer = BufWriter::new(file);
    write(gpx, writer).map_err(|e| anyhow!("GPX-Schreiben fehlgeschlagen: {e}"))?;
    Ok(())
}

pub fn merge_and_write_gpx(
    parts: &[(crate::model::LoadedPart, i64)],
    options: crate::model::MergeOptions,
    output: &Path,
) -> Result<()> {
    let merged = crate::fit::merge_parts_normalized(parts, options)?;
    let gpx = normalized_to_gpx(&merged);
    write_gpx(output, &gpx)
}

fn unix_to_gpx_time(secs: i64) -> Option<gpx::Time> {
    use time::OffsetDateTime;
    let odt = OffsetDateTime::from_unix_timestamp(secs).ok()?;
    Some(gpx::Time::from(odt))
}

#[allow(dead_code)]
fn _utc(secs: i64) -> Option<chrono::DateTime<Utc>> {
    Utc.timestamp_opt(secs, 0).single()
}
