use std::path::Path;

/// Open containing folder in the system file manager.
pub fn open_folder(path: &Path) -> Result<(), String> {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| path.to_path_buf())
    };
    open::that(&dir).map_err(|e| format!("Ordner öffnen fehlgeschlagen: {e}"))
}

/// Reveal / open the file (or select in Explorer on Windows).
pub fn reveal_file(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        if path.exists() {
            let _ = Command::new("explorer")
                .arg(format!("/select,{}", path.display()))
                .spawn();
            return Ok(());
        }
    }
    open::that(path).map_err(|e| format!("Datei öffnen fehlgeschlagen: {e}"))
}
