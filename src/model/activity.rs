use std::path::PathBuf;

use rustyfit::proto::Message;

use super::normalized::{NormalizedActivity, SourceKind};
use super::summary::ActivitySummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Fit,
    Gpx,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Fit => "fit",
            OutputFormat::Gpx => "gpx",
        }
    }

    pub fn default_filename(self) -> String {
        format!("merged.{}", self.extension())
    }

    pub fn label(self) -> &'static str {
        match self {
            OutputFormat::Fit => "FIT",
            OutputFormat::Gpx => "GPX",
        }
    }
}

/// A successfully loaded input file.
#[derive(Debug, Clone)]
pub struct LoadedPart {
    pub path: PathBuf,
    pub kind: SourceKind,
    pub summary: ActivitySummary,
    pub normalized: NormalizedActivity,
    /// Raw FIT messages for rich merge path (only for FIT sources).
    pub fit_messages: Option<Vec<Message>>,
}

#[derive(Debug, Clone, Default)]
pub struct InputRow {
    pub path: String,
    pub offset_secs: i64,
    pub loaded: Option<LoadedPart>,
    pub load_error: Option<String>,
}

impl InputRow {
    pub fn empty() -> Self {
        Self::default()
    }
}
