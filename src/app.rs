use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{self, Align, Color32, Id, Layout, RichText, Sense, Vec2};
use egui_plot::{Line, Plot, PlotMemory, PlotPoint, PlotPoints};

use glue_my_ride::fit::{load_fit, merge_and_write_fit, merge_parts_normalized};
use glue_my_ride::gpx_io::{load_gpx, merge_and_write_gpx};
use glue_my_ride::model::{
    ActivitySummary, InputRow, LoadedPart, MergeOptions, OutputFormat, SourceKind,
};
use glue_my_ride::strava::{self, StravaActivityBrief, StravaSettings};
use glue_my_ride::util::system::{open_folder, reveal_file};

/// Marketing version + monotonic build number (footer).
const APP_VERSION: &str = "1.0";
const APP_BUILD: &str = "7";
const APP_DATE: &str = "28.07.2026";

#[derive(Debug, Clone)]
enum WorkerMsg {
    Loaded {
        row: usize,
        result: Result<LoadedPart, String>,
    },
    Merged {
        result: Result<PathBuf, String>,
    },
    StravaDone {
        result: Result<String, String>,
    },
    StravaActivities {
        result: Result<Vec<StravaActivityBrief>, String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum AppStatus {
    Idle,
    Loading,
    Ready,
    Merging,
    Success(PathBuf),
    Error(String),
    Warning(String),
}

pub struct FitMergeApp {
    /// Applies to inputs, dialogs, and export.
    io_format: OutputFormat,
    rows: Vec<InputRow>,
    output_path: String,
    trim_overlap: bool,
    fill_gaps: bool,
    theme: ThemeMode,
    status: AppStatus,
    preview: Option<ActivitySummary>,
    preview_tracks: Vec<Vec<[f64; 2]>>,
    preview_merged_track: Vec<[f64; 2]>,
    /// Persistent channel — never replace while workers are in flight.
    worker_tx: mpsc::Sender<WorkerMsg>,
    worker_rx: Receiver<WorkerMsg>,
    loading_count: usize,
    strava: StravaSettings,
    strava_busy: bool,
    last_strava_message: Option<String>,
    /// Write merge result to the chosen output path.
    create_file: bool,
    /// After successful merge, upload the result to Strava.
    upload_to_strava: bool,
    /// After first plot interaction, keep user zoom (don't force include_x/y each frame).
    plot_user_view: bool,
    /// Cached list of recent Strava activities for import.
    strava_activities: Vec<StravaActivityBrief>,
    strava_activities_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemeMode {
    System,
    Dark,
    Light,
}

impl Default for FitMergeApp {
    fn default() -> Self {
        let (worker_tx, worker_rx) = mpsc::channel();
        Self {
            io_format: OutputFormat::Fit,
            rows: vec![InputRow::empty(), InputRow::empty()],
            output_path: OutputFormat::Fit.default_filename(),
            trim_overlap: true,
            fill_gaps: false,
            theme: ThemeMode::System,
            status: AppStatus::Idle,
            preview: None,
            preview_tracks: Vec::new(),
            preview_merged_track: Vec::new(),
            worker_tx,
            worker_rx,
            loading_count: 0,
            strava: StravaSettings::load(),
            strava_busy: false,
            last_strava_message: None,
            create_file: true,
            upload_to_strava: false,
            plot_user_view: false,
            strava_activities: Vec::new(),
            strava_activities_error: None,
        }
    }
}

impl FitMergeApp {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        Self::default()
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        match self.theme {
            ThemeMode::System => {
                ctx.set_theme(egui::ThemePreference::System);
            }
            ThemeMode::Dark => {
                ctx.set_theme(egui::ThemePreference::Dark);
            }
            ThemeMode::Light => {
                ctx.set_theme(egui::ThemePreference::Light);
            }
        }
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut messages = Vec::new();
        loop {
            match self.worker_rx.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let mut need_preview = false;
        for msg in messages {
            match msg {
                WorkerMsg::Loaded { row, result } => {
                    self.loading_count = self.loading_count.saturating_sub(1);
                    if let Some(r) = self.rows.get_mut(row) {
                        match result {
                            Ok(part) => {
                                r.path = part.path.display().to_string();
                                r.load_error = None;
                                r.loaded = Some(part);
                                need_preview = true;
                            }
                            Err(e) => {
                                r.loaded = None;
                                r.load_error = Some(e.clone());
                                self.status = AppStatus::Error(e);
                                need_preview = true;
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                WorkerMsg::Merged { result } => match result {
                    Ok(path) => {
                        let auto_upload = self.upload_to_strava && self.strava.is_connected();
                        self.status = AppStatus::Success(path.clone());
                        if auto_upload {
                            self.start_strava_upload(path);
                        }
                        ctx.request_repaint();
                    }
                    Err(e) => {
                        self.status = AppStatus::Error(e);
                        ctx.request_repaint();
                    }
                },
                WorkerMsg::StravaDone { result } => {
                    self.strava_busy = false;
                    self.strava = StravaSettings::load();
                    match result {
                        Ok(msg) => {
                            // Only real uploads may set status Success (avoids
                            // "Erfolgreich gespeichert: …/strava_upload.fit" after import).
                            let is_upload = msg.contains("hochgeladen")
                                || msg.contains("Upload gestartet")
                                || msg.contains("Upload fertig");
                            self.last_strava_message = Some(msg);
                            if is_upload {
                                if !matches!(self.status, AppStatus::Success(_)) {
                                    // Prefer last known real merge path, not temp upload name alone
                                    let p = PathBuf::from(&self.output_path);
                                    if !Self::is_temp_merge_path(&p)
                                        && !p
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .is_some_and(|n| n.starts_with("strava_upload"))
                                    {
                                        self.status = AppStatus::Success(p);
                                    } else if matches!(
                                        self.status,
                                        AppStatus::Loading | AppStatus::Merging
                                    ) {
                                        self.status = AppStatus::Ready;
                                    }
                                }
                            } else if matches!(self.status, AppStatus::Loading) {
                                self.status = if self.loaded_parts().len() >= 2 {
                                    AppStatus::Ready
                                } else {
                                    AppStatus::Idle
                                };
                            }
                        }
                        Err(e) => {
                            self.last_strava_message = None;
                            self.status = AppStatus::Error(e);
                        }
                    }
                    ctx.request_repaint();
                }
                WorkerMsg::StravaActivities { result } => {
                    self.strava_busy = false;
                    self.strava = StravaSettings::load();
                    match result {
                        Ok(list) => {
                            self.strava_activities = list;
                            self.strava_activities_error = None;
                            self.last_strava_message = Some(format!(
                                "{} Touren von Strava geladen.",
                                self.strava_activities.len()
                            ));
                        }
                        Err(e) => {
                            self.strava_activities.clear();
                            self.strava_activities_error = Some(e.clone());
                            self.status = AppStatus::Error(e);
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }
        if need_preview {
            self.recompute_preview();
            if !matches!(self.status, AppStatus::Error(_) | AppStatus::Warning(_)) {
                self.status = if self.loaded_parts().len() >= 2 {
                    AppStatus::Ready
                } else if self.loading_count > 0 {
                    AppStatus::Loading
                } else {
                    AppStatus::Idle
                };
            } else if self.loaded_parts().len() >= 2
                && matches!(self.status, AppStatus::Error(_))
            {
                // keep error visible
            } else if self.loaded_parts().len() >= 2 {
                self.status = AppStatus::Ready;
            }
        }
    }

    fn loaded_parts(&self) -> Vec<(&LoadedPart, i64)> {
        self.rows
            .iter()
            .filter_map(|r| r.loaded.as_ref().map(|p| (p, r.offset_secs)))
            .collect()
    }

    fn recompute_preview(&mut self) {
        let parts: Vec<(LoadedPart, i64)> = self
            .rows
            .iter()
            .filter_map(|r| r.loaded.as_ref().map(|p| (p.clone(), r.offset_secs)))
            .collect();

        self.preview_tracks = parts
            .iter()
            .map(|(p, off)| {
                let mut n = p.normalized.clone();
                n.apply_time_offset(*off);
                n.track_xy()
            })
            .collect();
        // New data → reset map view to auto-fit
        self.plot_user_view = false;

        if parts.len() < 2 {
            self.preview = None;
            self.preview_merged_track.clear();
            return;
        }

        match merge_parts_normalized(&parts, self.merge_options()) {
            Ok(merged) => {
                self.preview_merged_track = merged.track_xy();
                // Force avg = sum(dist) / sum(time_per_part). Times come from each
                // part's own duration only — never wall-clock across the inter-file gap.
                let mut summary = merged.to_summary("Zusammengefügt (Vorschau)");
                let mut td = 0.0_f64;
                let mut tt = 0.0_f64;
                let mut te = 0.0_f64;
                for (part, _) in &parts {
                    // Re-fill from track so cards with "–" still contribute correctly
                    // even if older summary was incomplete.
                    let mut n = part.normalized.clone();
                    n.fill_missing_session_metrics();
                    let s = n.to_summary("");
                    if let (Some(d), Some(v)) = (s.distance_m, s.avg_speed_mps) {
                        if d > 0.0 && v.is_finite() && v > 1e-9 {
                            td += d;
                            tt += d / v;
                            te += s.elapsed_s.unwrap_or(d / v);
                            continue;
                        }
                    }
                    if let (Some(d), Some(m)) = (s.distance_m, s.moving_s.or(s.elapsed_s)) {
                        if d > 0.0 && m > 0.0 {
                            td += d;
                            tt += m;
                            te += s.elapsed_s.unwrap_or(m);
                        }
                    }
                }
                if td > 0.0 && tt > 0.0 {
                    summary.distance_m = Some(td);
                    summary.moving_s = Some(tt);
                    summary.elapsed_s = Some(te.max(tt));
                    summary.avg_speed_mps = Some(td / tt);
                }
                self.preview = Some(summary);
                // overlap warning
                if !self.trim_overlap {
                    for win in parts.windows(2) {
                        let mut a = win[0].0.normalized.clone();
                        a.apply_time_offset(win[0].1);
                        let mut b = win[1].0.normalized.clone();
                        b.apply_time_offset(win[1].1);
                        if let (Some(end), Some(start)) = (a.last_time(), b.first_time()) {
                            if start < end {
                                self.status = AppStatus::Warning(
                                    "Zeitliche Überschneidung erkannt – „Überschneidungen entfernen“ empfohlen."
                                        .into(),
                                );
                                break;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                self.preview = None;
                self.status = AppStatus::Error(e.to_string());
            }
        }
    }

    fn merge_options(&self) -> MergeOptions {
        MergeOptions {
            trim_overlap: self.trim_overlap,
            fill_gaps: self.fill_gaps,
        }
    }

    fn expected_ext(&self) -> &'static str {
        self.io_format.extension()
    }

    fn detect_format(path: &Path) -> Option<OutputFormat> {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref()
        {
            Some("fit") => Some(OutputFormat::Fit),
            Some("gpx") => Some(OutputFormat::Gpx),
            _ => None,
        }
    }

    /// Switch format from detected file without clearing already-loaded matching data.
    fn apply_format_from_file(&mut self, fmt: OutputFormat) {
        if self.io_format == fmt {
            return;
        }
        self.io_format = fmt;
        let path = Path::new(&self.output_path);
        let parent = path.parent().map(|p| p.to_path_buf());
        let new_name = fmt.default_filename();
        self.output_path = match parent {
            Some(p) if !p.as_os_str().is_empty() => p.join(new_name).display().to_string(),
            _ => new_name,
        };
    }

    fn any_successfully_loaded(&self) -> bool {
        self.rows.iter().any(|r| r.loaded.is_some())
    }

    fn load_path_into_row(&mut self, row: usize, path: PathBuf) {
        let Some(detected) = Self::detect_format(&path) else {
            let e = format!(
                "Unbekanntes Dateiformat: „{}“ – nur .fit oder .gpx.",
                path.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            );
            if let Some(r) = self.rows.get_mut(row) {
                r.path = path.display().to_string();
                r.loaded = None;
                r.load_error = Some(e.clone());
            }
            self.status = AppStatus::Error(e);
            self.recompute_preview();
            return;
        };

        // Auto-select FIT/GPX from first successful session / first import
        if !self.any_successfully_loaded() {
            self.apply_format_from_file(detected);
        } else if detected != self.io_format {
            let e = format!(
                "Falsches Dateiformat: „{}“ ist {}, aktuell ist {} ausgewählt. \
                 Entweder passende Dateien laden oder die Auswahl oben umstellen.",
                path.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string()),
                detected.label(),
                self.io_format.label()
            );
            if let Some(r) = self.rows.get_mut(row) {
                r.path = path.display().to_string();
                r.loaded = None;
                r.load_error = Some(e.clone());
            }
            self.status = AppStatus::Error(e);
            self.recompute_preview();
            return;
        }

        let ext = detected.extension().to_string();
        if let Some(r) = self.rows.get_mut(row) {
            r.path = path.display().to_string();
            r.loaded = None;
            r.load_error = None;
        }
        // Default output dir from first file
        if row == 0
            || self.output_path == OutputFormat::Fit.default_filename()
            || self.output_path == OutputFormat::Gpx.default_filename()
            || Path::new(&self.output_path).file_name().is_some()
                && Path::new(&self.output_path)
                    .parent()
                    .is_none_or(|p| p.as_os_str().is_empty())
        {
            if let Some(parent) = path.parent() {
                let name = self.io_format.default_filename();
                self.output_path = parent.join(name).display().to_string();
            }
        }

        let tx = self.worker_tx.clone();
        self.loading_count += 1;
        self.status = AppStatus::Loading;
        thread::spawn(move || {
            let result = match ext.as_str() {
                "fit" => load_fit(&path).map_err(|e| e.to_string()),
                "gpx" => load_gpx(&path).map_err(|e| e.to_string()),
                _ => Err("Unbekanntes Format".into()),
            };
            let _ = tx.send(WorkerMsg::Loaded { row, result });
        });
    }

    fn pick_file_for_row(&mut self, row: usize) {
        // Both types selectable; first file auto-sets the mode
        let dialog = rfd::FileDialog::new()
            .add_filter("Tour-Dateien", &["fit", "gpx"])
            .add_filter("FIT", &["fit"])
            .add_filter("GPX", &["gpx"]);
        if let Some(path) = dialog.pick_file() {
            self.load_path_into_row(row, path);
        }
    }

    fn pick_output(&mut self) {
        let ext = self.expected_ext();
        let dialog = rfd::FileDialog::new()
            .add_filter(self.io_format.label(), &[ext])
            .set_file_name(self.io_format.default_filename());
        if let Some(path) = dialog.save_file() {
            self.output_path = path.display().to_string();
        }
    }

    fn handle_drops(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if dropped.is_empty() {
            return;
        }

        // First dropped file sets format if nothing loaded yet
        if !self.any_successfully_loaded() {
            if let Some(fmt) = dropped.iter().find_map(|p| Self::detect_format(p)) {
                self.apply_format_from_file(fmt);
            }
        }

        // Overwrite from the top instead of appending under error rows.
        // Priority targets: empty → error → wrong format → remaining indices in order.
        let mut targets: Vec<usize> = Vec::new();
        let want = self.expected_ext();
        let push_unique = |targets: &mut Vec<usize>, idx: usize| {
            if !targets.contains(&idx) {
                targets.push(idx);
            }
        };
        for (idx, r) in self.rows.iter().enumerate() {
            if r.path.is_empty() && r.loaded.is_none() && r.load_error.is_none() {
                push_unique(&mut targets, idx);
            }
        }
        for (idx, r) in self.rows.iter().enumerate() {
            if r.load_error.is_some() {
                push_unique(&mut targets, idx);
            }
        }
        for (idx, r) in self.rows.iter().enumerate() {
            let ext_ok = Path::new(&r.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(want))
                .unwrap_or(false);
            if !r.path.is_empty() && !ext_ok {
                push_unique(&mut targets, idx);
            }
        }
        for idx in 0..self.rows.len() {
            push_unique(&mut targets, idx);
        }

        let mut path_iter = dropped.into_iter();
        let mut filled: Vec<usize> = Vec::new();
        for idx in targets {
            let Some(p) = path_iter.next() else {
                break;
            };
            self.load_path_into_row(idx, p);
            filled.push(idx);
        }
        // Extra files beyond existing rows → append
        for p in path_iter {
            let idx = self.rows.len();
            self.rows.push(InputRow::empty());
            self.load_path_into_row(idx, p);
            filled.push(idx);
        }

        // Clear leftover pure-error slots that were not overwritten
        for (idx, r) in self.rows.iter_mut().enumerate() {
            if filled.contains(&idx) {
                continue;
            }
            if r.load_error.is_some() && r.loaded.is_none() {
                *r = InputRow::empty();
            }
        }
        while self.rows.len() < 2 {
            self.rows.push(InputRow::empty());
        }
    }

    fn has_merge_action(&self) -> bool {
        self.create_file || self.upload_to_strava
    }

    fn can_merge(&self) -> bool {
        if !self.has_merge_action() {
            return false;
        }
        if self.loaded_parts().len() < 2 {
            return false;
        }
        if matches!(self.status, AppStatus::Loading | AppStatus::Merging) {
            return false;
        }
        if self.create_file && self.output_path.trim().is_empty() {
            return false;
        }
        true
    }

    fn resolve_merge_output_path(&self) -> PathBuf {
        let ext = self.io_format.extension();
        if self.create_file {
            ensure_extension(PathBuf::from(self.output_path.trim()), ext)
        } else {
            // Upload only: temporary file, no permanent output path required.
            let dir = std::env::temp_dir().join("GlueMyRide");
            let _ = std::fs::create_dir_all(&dir);
            dir.join(format!("strava_upload.{ext}"))
        }
    }

    fn is_temp_merge_path(path: &Path) -> bool {
        path.parent().is_some_and(|p| {
            p.ends_with("GlueMyRide") && p.starts_with(std::env::temp_dir())
        })
    }

    fn start_merge(&mut self) {
        if !self.has_merge_action() {
            self.status = AppStatus::Error(
                "Mindestens „Datei erstellen“ oder „Zu Strava hochladen“ auswählen.".into(),
            );
            return;
        }
        if !self.can_merge() {
            self.status = AppStatus::Error(
                if self.create_file && self.output_path.trim().is_empty() {
                    "Ausgabe-Pfad für „Datei erstellen“ fehlt.".into()
                } else {
                    "Mindestens zwei geladene Dateien sind nötig.".into()
                },
            );
            return;
        }
        if self.upload_to_strava && !self.strava.is_connected() {
            self.status = AppStatus::Error(
                "„Zu Strava hochladen“: bitte zuerst mit Strava verbinden.".into(),
            );
            return;
        }
        let parts: Vec<(LoadedPart, i64)> = self
            .rows
            .iter()
            .filter_map(|r| r.loaded.as_ref().map(|p| (p.clone(), r.offset_secs)))
            .collect();
        let options = self.merge_options();
        let output = self.resolve_merge_output_path();
        if self.create_file {
            self.output_path = output.display().to_string();
        }
        let format = self.io_format;
        let tx = self.worker_tx.clone();
        self.status = AppStatus::Merging;
        self.last_strava_message = None;

        thread::spawn(move || {
            let result = match format {
                OutputFormat::Fit => merge_and_write_fit(&parts, options, &output)
                    .map(|_| output)
                    .map_err(|e| e.to_string()),
                OutputFormat::Gpx => merge_and_write_gpx(&parts, options, &output)
                    .map(|_| output)
                    .map_err(|e| e.to_string()),
            };
            let _ = tx.send(WorkerMsg::Merged { result });
        });
    }

    fn set_io_format(&mut self, fmt: OutputFormat) {
        if self.io_format == fmt {
            return;
        }
        self.io_format = fmt;
        let path = Path::new(&self.output_path);
        let parent = path.parent().map(|p| p.to_path_buf());
        let new_name = fmt.default_filename();
        self.output_path = match parent {
            Some(p) if !p.as_os_str().is_empty() => p.join(new_name).display().to_string(),
            _ => new_name,
        };

        let want = fmt.extension();
        let mut cleared = 0usize;
        for r in &mut self.rows {
            if r.path.is_empty() && r.loaded.is_none() {
                continue;
            }
            let ext_ok = Path::new(&r.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(want))
                .unwrap_or(false);
            let kind_ok = r.loaded.as_ref().map(|p| match fmt {
                OutputFormat::Fit => p.kind == SourceKind::Fit,
                OutputFormat::Gpx => p.kind == SourceKind::Gpx,
            });
            if !ext_ok || kind_ok == Some(false) {
                r.loaded = None;
                r.load_error = Some(format!(
                    "Nicht geladen: Formatwechsel auf {} – bitte .{want}-Datei wählen.",
                    fmt.label()
                ));
                cleared += 1;
            }
        }
        self.recompute_preview();
        if cleared > 0 {
            self.status = AppStatus::Warning(format!(
                "Format auf {} umgestellt – {cleared} Eintrag(e) passen nicht und wurden entladen.",
                fmt.label()
            ));
        } else {
            self.status = AppStatus::Idle;
        }
    }

    fn ui_header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("GlueMyRide");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // right-to-left: Theme first in layout = rightmost; then FIT/GPX before it
                egui::ComboBox::from_id_salt("theme")
                    .selected_text(match self.theme {
                        ThemeMode::System => "Theme: System",
                        ThemeMode::Dark => "Theme: Dunkel",
                        ThemeMode::Light => "Theme: Hell",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.theme, ThemeMode::System, "System");
                        ui.selectable_value(&mut self.theme, ThemeMode::Dark, "Dunkel");
                        ui.selectable_value(&mut self.theme, ThemeMode::Light, "Hell");
                    });

                // Order in RTL: GPX, FIT, "Auswahl:" → visual left-to-right: Auswahl: FIT GPX | Theme
                let gpx_sel = self.io_format == OutputFormat::Gpx;
                let fit_sel = self.io_format == OutputFormat::Fit;
                if ui.selectable_label(gpx_sel, "GPX").clicked() {
                    self.set_io_format(OutputFormat::Gpx);
                }
                if ui.selectable_label(fit_sel, "FIT").clicked() {
                    self.set_io_format(OutputFormat::Fit);
                }
                ui.label(RichText::new("Auswahl:").strong());
            });
        });
        ui.label(
            RichText::new(format!(
                "Eingabe und Export: .{} · offline · kein Format-Mix in einem Lauf",
                self.io_format.extension()
            ))
            .small()
            .weak(),
        );
    }

    fn ui_input_list(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.strong("Eingabe-Dateien");
                if ui.button("+ Datei hinzufügen").clicked() {
                    self.rows.push(InputRow::empty());
                }
                if ui.button("Alle entfernen").clicked() {
                    for r in &self.rows {
                        Self::delete_strava_import_file_if_any(r);
                    }
                    self.rows = vec![InputRow::empty(), InputRow::empty()];
                    self.preview = None;
                    self.preview_tracks.clear();
                    self.preview_merged_track.clear();
                    self.status = AppStatus::Idle;
                }
            });

            ui.add_space(4.0);
            let mut actions: Vec<RowAction> = Vec::new();
            let n = self.rows.len();

            // Full-width rows: path field uses almost the entire panel width.
            // Controls (choose / offset / reorder) sit on a compact line below each path.
            for i in 0..n {
                let badge = self.rows[i]
                    .loaded
                    .as_ref()
                    .map(|p| p.kind.label())
                    .unwrap_or("–");

                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("Teil {}", i + 1)).strong());
                        ui.label(RichText::new(format!("[{badge}]")).small().weak());
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            // Painted icons (no Unicode font dependency → no empty boxes)
                            let can_remove = n > 2
                                || !self.rows[i].path.is_empty()
                                || self.rows[i].loaded.is_some();
                            if icon_button(ui, can_remove, IconKind::Remove)
                                .on_hover_text(
                                    "Entfernen (Strava-Import: Temp-Datei wird gelöscht)",
                                )
                                .clicked()
                            {
                                actions.push(RowAction::Remove(i));
                            }
                            if icon_button(ui, i + 1 < n, IconKind::Down)
                                .on_hover_text("Runter")
                                .clicked()
                            {
                                actions.push(RowAction::MoveDown(i));
                            }
                            if icon_button(ui, i > 0, IconKind::Up)
                                .on_hover_text("Hoch")
                                .clicked()
                            {
                                actions.push(RowAction::MoveUp(i));
                            }
                        });
                    });

                    // Path: stretch across full available width
                    ui.horizontal(|ui| {
                        ui.label("Pfad:");
                        let path_w = (ui.available_width() - 8.0).max(480.0);
                        let mut path = self.rows[i].path.clone();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut path)
                                .desired_width(path_w)
                                .clip_text(false)
                                .hint_text("Vollständigen Dateipfad einfügen, wählen oder ablegen…"),
                        );
                        if resp.changed() {
                            self.rows[i].path = path;
                        }
                    });

                    ui.horizontal(|ui| {
                        if ui.button("Datei wählen…").clicked() {
                            actions.push(RowAction::Pick(i));
                        }
                        ui.label("Zeit-Offset:");
                        let mut off = self.rows[i].offset_secs;
                        if ui
                            .add(
                                egui::DragValue::new(&mut off)
                                    .speed(1)
                                    .suffix(" s")
                                    .range(i64::MIN..=i64::MAX),
                            )
                            .changed()
                        {
                            self.rows[i].offset_secs = off;
                            actions.push(RowAction::Recompute);
                        }
                        if !self.rows[i].path.is_empty() {
                            if let Some(name) = Path::new(&self.rows[i].path).file_name() {
                                ui.label(
                                    RichText::new(name.to_string_lossy()).small().weak(),
                                );
                            }
                        }
                    });

                    if let Some(err) = &self.rows[i].load_error {
                        ui.colored_label(Color32::from_rgb(220, 80, 80), err);
                    }
                });
                ui.add_space(4.0);
            }

            for action in actions {
                match action {
                    RowAction::Pick(i) => self.pick_file_for_row(i),
                    RowAction::Remove(i) => self.remove_input_row(i),
                    RowAction::MoveUp(i) => {
                        if i > 0 {
                            self.rows.swap(i, i - 1);
                            self.recompute_preview();
                        }
                    }
                    RowAction::MoveDown(i) => {
                        if i + 1 < self.rows.len() {
                            self.rows.swap(i, i + 1);
                            self.recompute_preview();
                        }
                    }
                    RowAction::Recompute => self.recompute_preview(),
                }
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Ausgabe-Datei:");
            });
            ui.horizontal(|ui| {
                let out_w = (ui.available_width() - 140.0).max(480.0);
                ui.add(
                    egui::TextEdit::singleline(&mut self.output_path)
                        .desired_width(out_w)
                        .clip_text(false)
                        .hint_text("merged.fit / merged.gpx"),
                );
                if ui.button("Speichern unter…").clicked() {
                    self.pick_output();
                }
            });
        });
    }

    fn ui_preview_cards(&self, ui: &mut egui::Ui) {
        ui.strong("Vorschau");
        ui.add_space(4.0);

        let parts: Vec<&LoadedPart> = self.rows.iter().filter_map(|r| r.loaded.as_ref()).collect();
        let n_loaded = parts.len();

        // Two equal-ish columns, height only as needed (no fixed empty boxes).
        ui.columns(2, |cols| {
            cols[0].vertical(|ui| {
                ui.label(RichText::new("Einzelne Touren").small().strong());
                if parts.is_empty() {
                    ui.label(RichText::new("Noch keine Dateien geladen.").weak());
                }
                for (idx, part) in parts.iter().enumerate() {
                    summary_card(
                        ui,
                        &format!("Teil {} · {}", idx + 1, part.kind.label()),
                        &part.summary,
                        Color32::from_rgb(40, 80, 120),
                    );
                    ui.add_space(4.0);
                }
            });

            cols[1].vertical(|ui| {
                ui.label(RichText::new("Zusammengefügt").small().strong());
                if let Some(prev) = &self.preview {
                    summary_card(
                        ui,
                        "Merge-Vorschau",
                        prev,
                        Color32::from_rgb(40, 110, 70),
                    );
                } else if n_loaded < 2 {
                    ui.label(
                        RichText::new(format!(
                            "Geladen: {n_loaded}/2 – bitte zweite Datei laden."
                        ))
                        .weak(),
                    );
                } else {
                    ui.colored_label(
                        Color32::from_rgb(220, 80, 80),
                        "Vorschau konnte nicht berechnet werden.",
                    );
                }
            });
        });
    }

    fn ui_plot(&mut self, ui: &mut egui::Ui) {
        ui.strong("GPS-Track");
        let colors = [
            Color32::from_rgb(66, 133, 244),
            Color32::from_rgb(244, 160, 0),
            Color32::from_rgb(156, 39, 176),
            Color32::from_rgb(0, 150, 136),
            Color32::from_rgb(233, 30, 99),
            Color32::from_rgb(63, 81, 181),
        ];

        let has_any = self.preview_tracks.iter().any(|t| !t.is_empty())
            || !self.preview_merged_track.is_empty();

        if !has_any {
            ui.label(RichText::new("Kein GPS-Track in den geladenen Dateien.").weak());
            return;
        }

        let plot_w = ui.available_width();
        let plot_h = plot_height_for_tracks(
            &self.preview_tracks,
            &self.preview_merged_track,
            plot_w,
        );
        let bounds = track_bounds_with_margin_px(
            &self.preview_tracks,
            &self.preview_merged_track,
            plot_w,
            plot_h,
            10.0,
        );

        let plot_id = Id::new("track_plot");

        // Wheel → centered zoom only (no pan/scroll). Built-in scroll is pan; disable it.
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        let pointer_over_plot = ui.rect_contains_pointer(ui.available_rect_before_wrap());

        let mut plot = Plot::new("track_plot")
            .id(plot_id)
            .height(plot_h)
            .width(plot_w)
            .data_aspect(1.0)
            .allow_zoom(false) // we handle wheel ourselves (center zoom)
            .allow_scroll(false) // no pan via wheel
            .allow_drag(true)
            .legend(egui_plot::Legend::default());
        if !self.plot_user_view {
            if let Some((min_x, max_x, min_y, max_y)) = bounds {
                plot = plot
                    .include_x(min_x)
                    .include_x(max_x)
                    .include_y(min_y)
                    .include_y(max_y);
            }
        }

        let response = plot.show(ui, |plot_ui| {
            for (i, track) in self.preview_tracks.iter().enumerate() {
                if track.is_empty() {
                    continue;
                }
                let color = colors[i % colors.len()];
                let pts: PlotPoints = track.iter().copied().collect();
                plot_ui.line(
                    Line::new(format!("Teil {}", i + 1), pts)
                        .color(color)
                        .width(2.0),
                );
                draw_direction_arrows(plot_ui, track, color);
            }
            if !self.preview_merged_track.is_empty() {
                let green = Color32::from_rgb(76, 175, 80);
                let pts: PlotPoints = self.preview_merged_track.iter().copied().collect();
                plot_ui.line(
                    Line::new("Zusammengefügt", pts)
                        .color(green)
                        .width(2.5),
                );
                draw_direction_arrows(plot_ui, &self.preview_merged_track, green);
            }
        });

        // Centered mouse-wheel zoom when pointer is over the plot
        if response.response.hovered() && scroll_y != 0.0 {
            if let Some(mut mem) = PlotMemory::load(ui.ctx(), plot_id) {
                let mut b = *mem.bounds();
                let min = b.min();
                let max = b.max();
                let center = PlotPoint::new((min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5);
                // scroll up (positive y in egui) → zoom in
                let factor = if scroll_y > 0.0 { 1.12 } else { 1.0 / 1.12 };
                b.zoom(Vec2::splat(factor), center);
                mem.set_bounds(b);
                mem.store(ui.ctx(), plot_id);
                self.plot_user_view = true;
                ui.ctx().request_repaint();
            }
        } else if response.response.dragged() {
            self.plot_user_view = true;
        }
        let _ = pointer_over_plot;
    }

    fn start_strava_connect(&mut self) {
        let mut settings = self.strava.clone();
        let tx = self.worker_tx.clone();
        self.strava_busy = true;
        self.status = AppStatus::Loading;
        thread::spawn(move || {
            let result = strava::connect_oauth(&mut settings)
                .map(|_| {
                    let _ = settings.save();
                    if settings.athlete_name.is_empty() {
                        "Mit Strava verbunden. Bitte „Touren laden“ für Import.".to_string()
                    } else {
                        format!(
                            "Mit Strava verbunden als {}. Bitte „Touren laden“ für Import.",
                            settings.athlete_name
                        )
                    }
                })
                .map_err(|e| e.to_string());
            // Persist from worker thread
            if result.is_ok() {
                let _ = settings.save();
            }
            let _ = tx.send(WorkerMsg::StravaDone { result });
        });
    }

    fn start_strava_upload(&mut self, path: PathBuf) {
        let mut settings = self.strava.clone();
        let tx = self.worker_tx.clone();
        self.strava_busy = true;
        self.last_strava_message = None;
        thread::spawn(move || {
            let result = strava::upload_activity(&mut settings, &path)
                .map_err(|e| e.to_string());
            let _ = settings.save();
            let _ = tx.send(WorkerMsg::StravaDone { result });
        });
    }

    fn start_strava_list_activities(&mut self) {
        let mut settings = self.strava.clone();
        let tx = self.worker_tx.clone();
        self.strava_busy = true;
        self.strava_activities_error = None;
        self.last_strava_message = Some("Lade letzte Touren von Strava…".into());
        thread::spawn(move || {
            let result = strava::list_recent_activities(&mut settings, 10).map_err(|e| e.to_string());
            let _ = settings.save();
            let _ = tx.send(WorkerMsg::StravaActivities { result });
        });
    }

    /// Next empty input row, or append a new one.
    fn next_import_row(&mut self) -> usize {
        if let Some(i) = self.rows.iter().position(|r| r.loaded.is_none() && r.path.is_empty()) {
            return i;
        }
        if let Some(i) = self.rows.iter().position(|r| r.loaded.is_none()) {
            return i;
        }
        self.rows.push(InputRow::empty());
        self.rows.len() - 1
    }

    /// True if path is under %TEMP%/GlueMyRide/strava_import (downloaded tour).
    fn is_strava_import_path(path: &Path) -> bool {
        let temp = std::env::temp_dir().join("GlueMyRide").join("strava_import");
        path.starts_with(&temp)
            || path.parent().is_some_and(|p| {
                p.ends_with("strava_import")
                    && p.starts_with(std::env::temp_dir().join("GlueMyRide"))
            })
    }

    fn delete_strava_import_file_if_any(row: &InputRow) {
        let candidates: Vec<PathBuf> = row
            .loaded
            .as_ref()
            .map(|p| p.path.clone())
            .into_iter()
            .chain(std::iter::once(PathBuf::from(&row.path)))
            .filter(|p| !p.as_os_str().is_empty() && p.is_file() && Self::is_strava_import_path(p))
            .collect();
        for p in candidates {
            let _ = std::fs::remove_file(&p);
        }
    }

    fn remove_input_row(&mut self, i: usize) {
        if i >= self.rows.len() {
            return;
        }
        Self::delete_strava_import_file_if_any(&self.rows[i]);
        if self.rows.len() > 2 {
            self.rows.remove(i);
        } else {
            // Keep at least two slots: clear content instead of shrinking
            self.rows[i] = InputRow::empty();
        }
        if self.loaded_parts().len() >= 2 {
            self.status = AppStatus::Ready;
        } else if self.loaded_parts().is_empty() {
            self.status = AppStatus::Idle;
        }
        self.recompute_preview();
    }

    /// Download activity as FIT (preferred) into a temp file and load into a row.
    fn start_strava_import(&mut self, activity: StravaActivityBrief) {
        let mut settings = self.strava.clone();
        let row = self.next_import_row();
        let tx = self.worker_tx.clone();
        self.strava_busy = true;
        self.loading_count += 1;
        self.status = AppStatus::Loading;
        let name = activity.name.clone();
        self.last_strava_message = Some(format!("Übernehme „{name}“…"));
        // Prefer FIT when nothing loaded yet; stay in current mode if already set
        if !self.any_successfully_loaded() {
            self.io_format = OutputFormat::Fit;
        }
        let prefer_fit = self.io_format == OutputFormat::Fit;
        thread::spawn(move || {
            let import_result = (|| -> Result<(LoadedPart, String), String> {
                let dir = std::env::temp_dir().join("GlueMyRide").join("strava_import");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let safe: String = name
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .take(40)
                    .collect();
                if prefer_fit {
                    let fit_path = dir.join(format!("{}_{safe}.fit", activity.id));
                    match strava::download_activity_as_fit(&mut settings, activity.id, &fit_path)
                    {
                        Ok(()) => {
                            let _ = settings.save();
                            let part = load_fit(&fit_path).map_err(|e| e.to_string())?;
                            return Ok((
                                part,
                                format!("„{name}“ als FIT übernommen (Streams mit Zeit)."),
                            ));
                        }
                        Err(fit_err) => {
                            let gpx_path = dir.join(format!("{}_{safe}.gpx", activity.id));
                            strava::download_activity_as_gpx(
                                &mut settings,
                                activity.id,
                                &gpx_path,
                            )
                            .map_err(|e| {
                                format!("FIT-Import fehlgeschlagen ({fit_err}); GPX: {e}")
                            })?;
                            let _ = settings.save();
                            let part = load_gpx(&gpx_path).map_err(|e| e.to_string())?;
                            return Ok((
                                part,
                                format!("„{name}“ als GPX übernommen (FIT nicht möglich)."),
                            ));
                        }
                    }
                }
                let gpx_path = dir.join(format!("{}_{safe}.gpx", activity.id));
                strava::download_activity_as_gpx(&mut settings, activity.id, &gpx_path)
                    .map_err(|e| e.to_string())?;
                let _ = settings.save();
                let part = load_gpx(&gpx_path).map_err(|e| e.to_string())?;
                Ok((
                    part,
                    format!("„{name}“ als GPX übernommen (aktueller Modus: GPX)."),
                ))
            })();
            match import_result {
                Ok((part, msg)) => {
                    let _ = tx.send(WorkerMsg::Loaded {
                        row,
                        result: Ok(part),
                    });
                    let _ = tx.send(WorkerMsg::StravaDone { result: Ok(msg) });
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::Loaded {
                        row,
                        result: Err(e.clone()),
                    });
                    let _ = tx.send(WorkerMsg::StravaDone { result: Err(e) });
                }
            }
        });
    }

    fn ui_strava_panel(&mut self, ui: &mut egui::Ui) {
        ui.collapsing(RichText::new("Strava").size(16.0).strong(), |ui| {
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "So verbindest du GlueMyRide mit Strava (einmalig einrichten):",
                )
                .size(14.0),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("1. Unter ").size(14.0));
                if ui
                    .hyperlink_to(
                        RichText::new("strava.com/settings/api").size(14.0),
                        "https://www.strava.com/settings/api",
                    )
                    .clicked()
                {
                    // egui opens via open crate / system; hyperlink_to handles it
                }
                ui.label(
                    RichText::new(" eine API-Anwendung anlegen (falls noch keine existiert).")
                        .size(14.0),
                );
            });
            ui.label(
                RichText::new(
                    "2. Bei „Authorization Callback Domain“ genau „localhost“ eintragen \
                     (ohne http:// und ohne Port).",
                )
                .size(14.0),
            );
            ui.label(
                RichText::new(
                    "3. Client ID und Client Secret hier einfügen und auf „Speichern“ klicken.",
                )
                .size(14.0),
            );
            ui.label(
                RichText::new(
                    "4. „Mit Strava verbinden…“ öffnet den Browser. Dort bei Strava anmelden \
                     und den Zugriff erlauben. Anschließend erscheint hier „Verbunden“.",
                )
                .size(14.0),
            );
            ui.label(
                RichText::new(
                    "5. Oben „Zu Strava hochladen“ (und optional „Datei erstellen“) setzen und \
                     zusammenfügen – Upload läuft nach dem Merge automatisch.",
                )
                .size(14.0),
            );
            ui.label(
                RichText::new(
                    "6. Verbunden: „Touren laden“ -> letzte 10 Touren -> „Übernehmen“ importiert \
                     als FIT (mit Zeit aus Streams; Original-FIT liefert die API nicht).",
                )
                .size(14.0),
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Client ID:").size(14.0));
                ui.add(
                    egui::TextEdit::singleline(&mut self.strava.client_id)
                        .desired_width(140.0)
                        .font(egui::TextStyle::Body),
                );
                ui.label(RichText::new("Client Secret:").size(14.0));
                ui.add(
                    egui::TextEdit::singleline(&mut self.strava.client_secret)
                        .desired_width(220.0)
                        .password(true)
                        .font(egui::TextStyle::Body),
                );
                if ui
                    .add(egui::Button::new(RichText::new("Speichern").size(14.0)))
                    .clicked()
                {
                    self.strava.client_id = self.strava.client_id.trim().to_string();
                    self.strava.client_secret = self.strava.client_secret.trim().to_string();
                    if let Err(e) = self.strava.save() {
                        self.status = AppStatus::Error(e.to_string());
                    } else {
                        self.last_strava_message =
                            Some("Client ID/Secret gespeichert.".into());
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if self.strava.is_connected() {
                    if ui
                        .add_enabled(
                            !self.strava_busy,
                            egui::Button::new(RichText::new("Trennen").size(14.0)),
                        )
                        .clicked()
                    {
                        self.strava.clear_tokens();
                        let _ = self.strava.save();
                        self.last_strava_message = None;
                        self.strava_activities.clear();
                        self.strava_activities_error = None;
                    }
                    if ui
                        .add_enabled(
                            !self.strava_busy,
                            egui::Button::new(RichText::new("Touren laden").size(14.0)),
                        )
                        .on_hover_text(
                            "Lädt die letzten 10 Touren. Bei 401/403: erneut verbinden \
                             (Scope activity:read).",
                        )
                        .clicked()
                    {
                        self.start_strava_list_activities();
                    }
                } else {
                    ui.label(RichText::new("Nicht verbunden").size(14.0).weak());
                    if ui
                        .add_enabled(
                            !self.strava_busy && self.strava.has_app_credentials(),
                            egui::Button::new(
                                RichText::new("Mit Strava verbinden…").size(14.0),
                            ),
                        )
                        .on_hover_text(
                            "Öffnet den Browser. Nach der Freigabe speichert GlueMyRide \
                             Zugangs-Tokens (keine Passwörter). Scope inkl. activity:read.",
                        )
                        .clicked()
                    {
                        self.start_strava_connect();
                    }
                }
                if self.strava_busy {
                    ui.spinner();
                    ui.label(RichText::new("Strava…").size(14.0));
                }
            });

            if self.strava.is_connected() {
                ui.add_space(8.0);
                ui.label(RichText::new("Letzte Touren (Import)").size(14.0).strong());
                if let Some(err) = &self.strava_activities_error {
                    ui.colored_label(Color32::from_rgb(220, 80, 80), err);
                }
                if self.strava_activities.is_empty() && self.strava_activities_error.is_none() {
                    ui.label(
                        RichText::new(
                            "Noch keine Liste – „Touren laden“ klicken \
                             (ggf. zuvor neu verbinden für activity:read).",
                        )
                        .size(13.0)
                        .weak(),
                    );
                }
                // Snapshot to allow import clicks without borrow issues
                let acts = self.strava_activities.clone();
                for act in acts {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(&act.name).size(13.0).strong());
                            ui.label(RichText::new(act.format_line()).size(12.0).weak());
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.add_space(10.0); // right margin for Übernehmen
                            if ui
                                .add_enabled(
                                    !self.strava_busy,
                                    egui::Button::new(RichText::new("Übernehmen").size(13.0)),
                                )
                                .on_hover_text(
                                    "Import als FIT (mit Zeit aus Strava-Streams). \
                                     Fallback: GPX. Füllt die nächste leere Dateizeile.",
                                )
                                .clicked()
                            {
                                self.start_strava_import(act.clone());
                            }
                        });
                    });
                    ui.add_space(2.0);
                }
                ui.add_space(12.0); // blank space after „Letzte Touren (Import)“
            }

            if let Some(msg) = &self.last_strava_message {
                ui.add_space(4.0);
                ui.label(RichText::new(msg).size(14.0).color(Color32::from_rgb(80, 180, 80)));
            }
        });
    }
}

enum RowAction {
    Pick(usize),
    Remove(usize),
    MoveUp(usize),
    MoveDown(usize),
    Recompute,
}

fn summary_card(ui: &mut egui::Ui, title: &str, s: &ActivitySummary, accent: Color32) {
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(1.0, accent))
        .inner_margin(8.0)
        .show(ui, |ui| {
            // Fill column width only — no fixed min that forces horizontal scroll.
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).strong().color(accent));
            ui.separator();
            metric(ui, "Start", &s.format_start());
            metric(ui, "Dauer (elapsed / moving)", &s.format_elapsed_moving());
            metric(ui, "Distanz", &s.format_distance_km());
            metric(ui, "Höhenmeter", &s.format_elevation());
            metric(ui, "Leistung Ø / Max", &s.format_power());
            metric(ui, "HF Ø / Max", &s.format_hr());
            metric(ui, "Ø-Geschwindigkeit", &s.format_speed_kmh());
            metric(ui, "Record-Punkte", &s.record_count.to_string());
            if s.speed_estimated {
                ui.label(
                    RichText::new(
                        "* GPX ohne Zeitstempel: Dauer ≈ Punkte×1s (typ. GPS). \
                         Für exakte km/h FIT oder GPX mit <time> exportieren.",
                    )
                    .size(11.0)
                    .weak(),
                );
            }
        });
}

fn metric(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{label}:")).weak());
        ui.add(egui::Label::new(value).wrap());
    });
}

#[derive(Clone, Copy)]
enum IconKind {
    Up,
    Down,
    Remove,
}

/// Icon buttons painted with geometry — no Unicode glyphs (avoids □ on missing fonts).
fn icon_button(ui: &mut egui::Ui, enabled: bool, kind: IconKind) -> egui::Response {
    let size = Vec2::splat(26.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let visuals = ui.style().interact(&response);
    // Strong foreground so icons stay visible in dark & light themes
    let color = if enabled {
        if ui.visuals().dark_mode {
            Color32::from_gray(230)
        } else {
            Color32::from_gray(30)
        }
    } else {
        Color32::from_gray(130)
    };
    let border = egui::Stroke::new(1.0, color.gamma_multiply(0.55));
    let fill = if response.hovered() && enabled {
        visuals.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect(rect.shrink(0.5), 4.0, fill, border, egui::StrokeKind::Inside);

    let c = rect.center();
    // Use thick stroked paths (reliable); filled polygons often vanish with wrong winding.
    let st = egui::Stroke::new(2.2, color);
    match kind {
        IconKind::Up => {
            // Chevron ^
            let top = egui::pos2(c.x, c.y - 6.0);
            let bl = egui::pos2(c.x - 7.0, c.y + 4.0);
            let br = egui::pos2(c.x + 7.0, c.y + 4.0);
            ui.painter().line_segment([bl, top], st);
            ui.painter().line_segment([top, br], st);
        }
        IconKind::Down => {
            // Chevron v
            let bot = egui::pos2(c.x, c.y + 6.0);
            let tl = egui::pos2(c.x - 7.0, c.y - 4.0);
            let tr = egui::pos2(c.x + 7.0, c.y - 4.0);
            ui.painter().line_segment([tl, bot], st);
            ui.painter().line_segment([bot, tr], st);
        }
        IconKind::Remove => {
            let r = 6.5;
            ui.painter().line_segment(
                [egui::pos2(c.x - r, c.y - r), egui::pos2(c.x + r, c.y + r)],
                st,
            );
            ui.painter().line_segment(
                [egui::pos2(c.x + r, c.y - r), egui::pos2(c.x - r, c.y + r)],
                st,
            );
        }
    }
    response
}

fn ensure_extension(path: PathBuf, ext: &str) -> PathBuf {
    match path.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case(ext) => path,
        _ => path.with_extension(ext),
    }
}

fn raw_track_bounds(
    parts: &[Vec<[f64; 2]>],
    merged: &[[f64; 2]],
) -> Option<(f64, f64, f64, f64)> {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;
    let mut visit = |p: &[f64; 2]| {
        any = true;
        min_x = min_x.min(p[0]);
        max_x = max_x.max(p[0]);
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    };
    for t in parts {
        for p in t {
            visit(p);
        }
    }
    for p in merged {
        visit(p);
    }
    any.then_some((min_x, max_x, min_y, max_y))
}

/// Expand data bounds so ~`margin_px` padding remains around the track.
fn track_bounds_with_margin_px(
    parts: &[Vec<[f64; 2]>],
    merged: &[[f64; 2]],
    plot_w: f32,
    plot_h: f32,
    margin_px: f32,
) -> Option<(f64, f64, f64, f64)> {
    let (min_x, max_x, min_y, max_y) = raw_track_bounds(parts, merged)?;
    let dx = (max_x - min_x).max(1e-9);
    let dy = (max_y - min_y).max(1e-9);
    // data units per pixel (approx., with data_aspect 1)
    let scale = (dx / plot_w.max(1.0) as f64).max(dy / plot_h.max(1.0) as f64);
    let m = margin_px as f64 * scale;
    Some((min_x - m, max_x + m, min_y - m, max_y + m))
}

fn plot_height_for_tracks(
    parts: &[Vec<[f64; 2]>],
    merged: &[[f64; 2]],
    available_width: f32,
) -> f32 {
    let Some((min_x, max_x, min_y, max_y)) = raw_track_bounds(parts, merged) else {
        return 160.0;
    };
    let dx = (max_x - min_x).max(1e-9);
    let dy = (max_y - min_y).max(1e-9);
    let aspect = (dy / dx) as f32;
    let w = available_width.clamp(200.0, 900.0);
    (w * aspect).clamp(140.0, 360.0)
}

/// Short direction ticks along the track (~every N points).
fn draw_direction_arrows(
    plot_ui: &mut egui_plot::PlotUi<'_>,
    track: &[[f64; 2]],
    color: Color32,
) {
    if track.len() < 3 {
        return;
    }
    let step = (track.len() / 12).max(8);
    let mut i = step;
    while i + 1 < track.len() {
        let a = track[i];
        let b = track[(i + step / 2).min(track.len() - 1)];
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len > 1e-12 {
            // Arrow shaft in data coords (small fraction of local segment)
            let scale = (len * 0.35).min(0.0008).max(1e-6);
            let ux = dx / len * scale;
            let uy = dy / len * scale;
            // Perpendicular for head
            let px = -uy * 0.4;
            let py = ux * 0.4;
            let tip = [a[0] + ux * 2.0, a[1] + uy * 2.0];
            let left = [tip[0] - ux + px, tip[1] - uy + py];
            let right = [tip[0] - ux - px, tip[1] - uy - py];
            let head: PlotPoints = vec![left, tip, right].into_iter().collect();
            plot_ui.line(Line::new("", head).color(color).width(1.5));
        }
        i += step;
    }
}

impl eframe::App for FitMergeApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_theme(ctx);
        self.poll_worker(ctx);
        self.handle_drops(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let hovering_files = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());

        egui::CentralPanel::default().show(ui, |ui| {
            // Only scroll if content really exceeds the window — no fixed empty regions.
            egui::ScrollArea::vertical()
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    self.ui_header(ui);
                    ui.add_space(6.0);

                    if hovering_files {
                        ui.colored_label(
                            Color32::from_rgb(100, 160, 255),
                            "Dateien hier ablegen (.fit / .gpx)…",
                        );
                    }

                    self.ui_input_list(ui);
                    ui.add_space(8.0);
                    self.ui_preview_cards(ui);
                    ui.add_space(6.0);
                    self.ui_plot(ui);
                    ui.add_space(8.0);

                    // Full-width action frame
                    let full_w = ui.available_width();
                    egui::Frame::group(ui.style())
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                        ui.set_min_width(full_w - 4.0);
                        ui.set_width(full_w - 4.0);
                        ui.horizontal_wrapped(|ui| {
                            let merge = ui.add_enabled(
                                self.can_merge(),
                                egui::Button::new(
                                    RichText::new("  Zusammenfügen  ").size(18.0).strong(),
                                )
                                .min_size(Vec2::new(180.0, 40.0)),
                            )
                            .on_disabled_hover_text(
                                if !self.has_merge_action() {
                                    "Mindestens „Datei erstellen“ oder „Zu Strava hochladen“ auswählen."
                                } else if self.create_file && self.output_path.trim().is_empty() {
                                    "Ausgabe-Pfad für „Datei erstellen“ fehlt."
                                } else if self.loaded_parts().len() < 2 {
                                    "Mindestens zwei geladene Dateien nötig."
                                } else {
                                    "Zusammenfügen gerade nicht möglich."
                                },
                            );
                            if merge.clicked() {
                                self.start_merge();
                            }
                            if ui
                                .checkbox(
                                    &mut self.trim_overlap,
                                    "Überschneidungen entfernen",
                                )
                                .on_hover_text(
                                    "Aus späteren Dateien werden alle Punkte entfernt, deren Zeit \
                                     ≤ Ende der vorherigen Datei ist. Es bleibt nur der neue \
                                     Abschnitt nach dem sich überschneidenden Bereich.",
                                )
                                .changed()
                            {
                                self.recompute_preview();
                            }
                            if ui
                                .checkbox(&mut self.fill_gaps, "Lücken füllen")
                                .on_hover_text(
                                    "Füllt zeitliche/räumliche Lücken zwischen den Teilen mit \
                                     interpolierten Punkten (Position, Höhe, Distanz, HF/Leistung \
                                     linear; Geschwindigkeit aus Sehne/Lückendauer). Sinnvoll bei \
                                     kurzen Unterbrechungen – bei langen Pausen eher deaktivieren.",
                                )
                                .changed()
                            {
                                self.recompute_preview();
                            }
                            ui.checkbox(&mut self.create_file, "Datei erstellen")
                                .on_hover_text(
                                    "Schreibt das Ergebnis unter dem gewählten Ausgabe-Pfad. \
                                     Ohne dieses Häkchen wird keine dauerhafte Datei erzeugt \
                                     (bei Upload nur temporär).",
                                );
                            ui.checkbox(
                                &mut self.upload_to_strava,
                                "Zu Strava hochladen",
                            )
                            .on_hover_text(
                                "Nach dem Zusammenfügen zu Strava hochladen. \
                                 Allein: nur Upload (temporäre Datei). \
                                 Zusammen mit „Datei erstellen“: speichern und hochladen. \
                                 Zuerst mit Strava verbinden.",
                            );
                            if self.upload_to_strava && !self.strava.is_connected() {
                                ui.colored_label(
                                    Color32::from_rgb(220, 160, 40),
                                    "-> zuerst mit Strava verbinden",
                                );
                            }
                            if self.strava_busy {
                                ui.spinner();
                                ui.label("Strava-Upload…");
                            }
                        });

                        if self.strava.is_connected() {
                            let conn = if self.strava.athlete_name.is_empty() {
                                "Mit Strava verbunden.".to_string()
                            } else {
                                format!(
                                    "Mit Strava verbunden als {}.",
                                    self.strava.athlete_name
                                )
                            };
                            ui.colored_label(
                                Color32::from_rgb(80, 180, 80),
                                RichText::new(conn).size(14.0),
                            );
                        }

                        ui.horizontal(|ui| {
                            match &self.status {
                                AppStatus::Idle => {
                                    if !self.has_merge_action() {
                                        ui.label(
                                            "„Datei erstellen“ und/oder „Zu Strava hochladen“ \
                                             auswählen.",
                                        );
                                    } else {
                                        ui.label("Bereit – Dateien laden und zusammenfügen.");
                                    }
                                }
                                AppStatus::Loading => {
                                    ui.spinner();
                                    ui.label(format!(
                                        "Lade Datei… ({} noch offen)",
                                        self.loading_count
                                    ));
                                }
                                AppStatus::Ready => {
                                    ui.colored_label(
                                        Color32::from_rgb(80, 180, 80),
                                        format!(
                                            "Vorschau aktuell ({} Dateien).",
                                            self.loaded_parts().len()
                                        ),
                                    );
                                }
                                AppStatus::Merging => {
                                    ui.spinner();
                                    ui.label("Füge zusammen…");
                                }
                                AppStatus::Success(path) => {
                                    let msg = if Self::is_temp_merge_path(path) {
                                        "Zusammengefügt (nur Upload, keine dauerhafte Datei)."
                                            .to_string()
                                    } else {
                                        format!("Erfolgreich gespeichert: {}", path.display())
                                    };
                                    ui.colored_label(Color32::from_rgb(80, 180, 80), msg);
                                }
                                AppStatus::Error(e) => {
                                    ui.colored_label(Color32::from_rgb(220, 80, 80), e);
                                }
                                AppStatus::Warning(w) => {
                                    ui.colored_label(Color32::from_rgb(220, 160, 40), w);
                                }
                            }
                        });

                        if let AppStatus::Success(path) = self.status.clone() {
                            if !Self::is_temp_merge_path(&path) {
                                ui.horizontal(|ui| {
                                    if ui.button("Ordner öffnen").clicked() {
                                        if let Err(e) = open_folder(&path) {
                                            self.status = AppStatus::Error(e);
                                        }
                                    }
                                    if ui.button("Datei zeigen").clicked() {
                                        if let Err(e) = reveal_file(&path) {
                                            self.status = AppStatus::Error(e);
                                        }
                                    }
                                });
                            }
                        }

                        if let Some(msg) = &self.last_strava_message {
                            ui.colored_label(Color32::from_rgb(80, 180, 80), msg);
                        }

                        ui.add_space(14.0);
                        self.ui_strava_panel(ui);
                    });

                    let _ = Sense::click();
                });

            // Version + copyright — bottom right, very small, one line
            egui::Area::new(Id::new("copyright_footer"))
                .anchor(egui::Align2::RIGHT_BOTTOM, [-10.0, -8.0])
                .interactable(false)
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "GlueMyRide Version {APP_VERSION}.{APP_BUILD} ({APP_DATE}) - © Thomas Wimmer"
                        ))
                        .size(10.0)
                        .weak()
                        .color(Color32::from_gray(140)),
                    );
                });
        });
    }
}
