//! N-way FIT merge and file writing.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use embedded_io_adapters::std::FromStd;
use rustyfit::proto::FIT;
use rustyfit::Encoder;

use super::convert::normalized_to_fit;
use crate::model::normalized::{
    locked_session_totals_from_parts, merge_normalized, LockedSessionTotals,
};
use crate::model::{LoadedPart, MergeOptions, NormalizedActivity};

pub fn write_fit(path: &Path, fit: &mut FIT) -> Result<()> {
    let fout = File::create(path)
        .with_context(|| format!("Ausgabe konnte nicht erstellt werden: {}", path.display()))?;
    let mut bw = BufWriter::new(fout);
    let mut writer = FromStd::new(&mut bw);
    let mut enc = Encoder::new();
    enc.encode(&mut writer, fit)
        .map_err(|e| anyhow!("FIT-Encode fehlgeschlagen: {e:?}"))?;
    bw.flush()?;
    Ok(())
}

pub fn merge_and_write_fit(
    parts: &[(LoadedPart, i64)],
    options: MergeOptions,
    output: &Path,
) -> Result<()> {
    // Always encode from normalized merge with locked session totals
    // (distance/time weighted avg). Previous rich message merge kept old LAP/SESSION
    // fragments that made Strava show wrong average speeds.
    let merged = merge_parts_normalized(parts, options)?;
    let mut fit = normalized_to_fit(&merged)?;
    write_fit(output, &mut fit)
}

pub fn merge_parts_normalized(
    parts: &[(LoadedPart, i64)],
    options: MergeOptions,
) -> Result<NormalizedActivity> {
    // Lock totals from original parts (pre-offset) so session avg matches the UI cards.
    let originals: Vec<NormalizedActivity> =
        parts.iter().map(|(p, _)| p.normalized.clone()).collect();
    let locked: Option<LockedSessionTotals> = locked_session_totals_from_parts(&originals);

    let mut norms = Vec::with_capacity(parts.len());
    for (part, offset) in parts {
        let mut n = part.normalized.clone();
        n.apply_time_offset(*offset);
        norms.push(n);
    }
    let mut merged = merge_normalized(&norms, options).map_err(|e| anyhow!(e))?;
    // Strava rejects files without per-point timestamps
    merged.ensure_point_times();
    // Avoid false max-speed PRs from GPS jumps / merge seams
    merged.sanitize_speeds_for_export();
    // Re-apply locked totals AFTER sanitize (must not change distance/time/avg).
    if let Some(t) = locked {
        merged.apply_locked_session_totals(t);
    } else {
        merged.finalize_session_averages();
    }
    Ok(merged)
}
