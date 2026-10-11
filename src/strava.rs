//! Strava OAuth2 + activity upload (FIT/GPX).
//!
//! Setup: create an API app at https://www.strava.com/settings/api
//! - Authorization Callback Domain: `localhost`
//! - Copy Client ID + Client Secret into GlueMyRide (Strava-Panel).

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

const AUTH_URL: &str = "https://www.strava.com/oauth/authorize";
/// Official token endpoint (not under /api/v3).
const TOKEN_URL: &str = "https://www.strava.com/oauth/token";
const UPLOAD_URL: &str = "https://www.strava.com/api/v3/uploads";
const API_BASE: &str = "https://www.strava.com/api/v3";
const OAUTH_PORT: u16 = 53682;
/// Must match Strava "Authorization Callback Domain" (localhost) + this path/port.
const REDIRECT_URI: &str = "http://localhost:53682/callback";
/// activity:read = list/import own tours; activity:write = upload merges.
const SCOPES: &str = "activity:read,activity:write,read";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StravaSettings {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix seconds when access_token expires.
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub athlete_name: String,
}

impl StravaSettings {
    pub fn is_connected(&self) -> bool {
        !self.access_token.is_empty() && !self.refresh_token.is_empty()
    }

    pub fn has_app_credentials(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }

    pub fn config_path() -> PathBuf {
        config_dir().join("strava.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let s = serde_json::to_string_pretty(self)?;
        fs::write(&path, s)?;
        Ok(())
    }

    pub fn clear_tokens(&mut self) {
        self.access_token.clear();
        self.refresh_token.clear();
        self.expires_at = 0;
        self.athlete_name.clear();
    }
}

fn config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("GlueMyRide");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("GlueMyRide");
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("GlueMyRide");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".config").join("GlueMyRide");
        }
    }
    PathBuf::from(".").join("GlueMyRide")
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    #[serde(default)]
    athlete: Option<AthleteBrief>,
}

#[derive(Debug, Deserialize)]
struct AthleteBrief {
    #[serde(default)]
    firstname: String,
    #[serde(default)]
    lastname: String,
}

/// Open browser for Strava OAuth; listen on localhost for the code.
pub fn connect_oauth(settings: &mut StravaSettings) -> Result<()> {
    if !settings.has_app_credentials() {
        bail!("Bitte Client ID und Client Secret aus der Strava-API-App eintragen.");
    }

    // Trim credentials (common source of 401)
    settings.client_id = settings.client_id.trim().to_string();
    settings.client_secret = settings.client_secret.trim().to_string();

    // Strava Callback Domain is "localhost" → use http://localhost:PORT/callback (not 127.0.0.1)
    let auth = format!(
        "{AUTH_URL}?client_id={}&response_type=code&redirect_uri={}&approval_prompt=force&scope={}",
        urlencoding_minimal(&settings.client_id),
        urlencoding_minimal(REDIRECT_URI),
        urlencoding_minimal(SCOPES),
    );

    let (tx, rx) = mpsc::channel::<Result<String>>();
    // Bind all interfaces on localhost port so both localhost and 127.0.0.1 work
    let server = tiny_http::Server::http(SocketAddr::from(([127, 0, 0, 1], OAUTH_PORT)))
        .map_err(|e| anyhow!("Lokaler OAuth-Server (Port {OAUTH_PORT}) fehlgeschlagen: {e}"))?;

    thread::spawn(move || {
        let result = (|| -> Result<String> {
            let deadline = std::time::Instant::now() + Duration::from_secs(180);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    bail!("Timeout: keine Strava-Antwort innerhalb von 3 Minuten.");
                }
                let request = match server.recv_timeout(remaining) {
                    Ok(Some(r)) => r,
                    Ok(None) => continue,
                    Err(_) => bail!("Timeout: keine Strava-Antwort innerhalb von 3 Minuten."),
                };

                let url = request.url().to_string();
                // Ignore favicon / other probes without ?code=
                if let Some(err) = extract_query_param(&url, "error") {
                    let desc = extract_query_param(&url, "error_description").unwrap_or_default();
                    let html = format!(
                        "<!DOCTYPE html><html><body style=\"font-family:sans-serif;padding:2rem\"><h2>Abgebrochen</h2><p>{err} {desc}</p></body></html>"
                    );
                    let _ = request.respond(tiny_http::Response::from_string(html));
                    bail!("Strava-Autorisierung abgebrochen: {err} {desc}");
                }
                if let Some(code) = extract_query_param(&url, "code") {
                    let html = r#"<!DOCTYPE html><html><body style="font-family:sans-serif;text-align:center;padding:3rem">
                        <h2>GlueMyRide</h2>
                        <p>Verbindung mit Strava erfolgreich. Dieses Fenster kannst du schliessen.</p>
                        </body></html>"#;
                    let response = tiny_http::Response::from_string(html).with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"text/html; charset=utf-8"[..],
                        )
                        .unwrap(),
                    );
                    let _ = request.respond(response);
                    return Ok(code);
                }
                // e.g. /favicon.ico
                let _ = request.respond(tiny_http::Response::empty(404));
            }
        })();
        let _ = tx.send(result);
    });

    // Small delay so the server is listening before the browser redirects
    thread::sleep(Duration::from_millis(150));
    open::that(&auth).context("Browser konnte nicht geöffnet werden")?;

    let code = rx
        .recv()
        .map_err(|_| anyhow!("OAuth-Thread beendet unerwartet."))??;

    exchange_token(settings, &code, "authorization_code")?;
    settings.save()?;
    Ok(())
}

fn exchange_token(
    settings: &mut StravaSettings,
    code_or_refresh: &str,
    grant_type: &str,
) -> Result<()> {
    // Strava expects application/x-www-form-urlencoded; redirect_uri required for auth code
    // and must match the authorize request exactly.
    let client_id = settings.client_id.trim().to_string();
    let client_secret = settings.client_secret.trim().to_string();
    let code = code_or_refresh.trim().to_string();

    let mut pairs: Vec<(&str, String)> = vec![
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("grant_type", grant_type.to_string()),
    ];
    if grant_type == "authorization_code" {
        pairs.push(("code", code));
        pairs.push(("redirect_uri", REDIRECT_URI.to_string()));
    } else {
        pairs.push(("refresh_token", code));
    }

    let body_str: String = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding_minimal(k), urlencoding_minimal(v)))
        .collect::<Vec<_>>()
        .join("&");

    let mut resp = ureq::post(TOKEN_URL)
        .config()
        .http_status_as_error(false)
        .build()
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .send(&body_str)
        .map_err(|e| anyhow!("Token-Anfrage fehlgeschlagen: {e}"))?;

    let status = resp.status();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow!("Token-Antwort nicht lesbar: {e}"))?;

    if status.as_u16() >= 400 {
        // Parse Strava error if present
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            let msg = v
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unbekannt");
            let errors = v
                .get("errors")
                .map(|e| e.to_string())
                .unwrap_or_default();
            bail!(
                "Token-Anfrage fehlgeschlagen (HTTP {}): {} {}. \
                 Prüfe Client ID/Secret, Callback Domain „localhost“ und dass der Code frisch ist.",
                status,
                msg,
                errors
            );
        }
        bail!(
            "Token-Anfrage fehlgeschlagen (HTTP {}): {}",
            status,
            text.chars().take(300).collect::<String>()
        );
    }

    let body: TokenResponse = serde_json::from_str(&text)
        .map_err(|e| anyhow!("Token-JSON ungültig: {e} — {text}"))?;

    if body.access_token.is_empty() {
        bail!("Keine access_token in der Antwort: {text}");
    }

    settings.access_token = body.access_token;
    settings.refresh_token = body.refresh_token;
    settings.expires_at = body.expires_at;
    if let Some(a) = body.athlete {
        settings.athlete_name = format!("{} {}", a.firstname, a.lastname).trim().to_string();
    }
    Ok(())
}

pub fn ensure_fresh_token(settings: &mut StravaSettings) -> Result<()> {
    if !settings.is_connected() {
        bail!("Nicht mit Strava verbunden.");
    }
    // Refresh 60s before expiry
    if now_unix() + 60 < settings.expires_at {
        return Ok(());
    }
    let refresh = settings.refresh_token.clone();
    exchange_token(settings, &refresh, "refresh_token")?;
    settings.save()?;
    Ok(())
}

#[derive(Debug, Deserialize)]
struct UploadResponse {
    id: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    status: Option<String>,
    activity_id: Option<u64>,
}

/// Summary of a recent Strava activity (for the import list).
#[derive(Debug, Clone)]
pub struct StravaActivityBrief {
    pub id: u64,
    pub name: String,
    pub distance_m: f64,
    pub moving_time_s: u64,
    pub sport: String,
    /// ISO-8601 UTC start, e.g. 2024-06-01T08:00:00Z
    pub start_date: String,
    pub average_speed_mps: Option<f64>,
}

impl StravaActivityBrief {
    pub fn format_line(&self) -> String {
        let km = self.distance_m / 1000.0;
        let mins = self.moving_time_s / 60;
        let date = self.start_date.get(..10).unwrap_or(&self.start_date);
        let speed = self
            .average_speed_mps
            .map(|v| format!("{:.1} km/h", v * 3.6))
            .unwrap_or_else(|| "–".into());
        format!(
            "{date} · {km:.1} km · {mins} min · {speed} · {}",
            self.sport
        )
    }
}

#[derive(Debug, Deserialize)]
struct ActivityJson {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    distance: f64,
    #[serde(default)]
    moving_time: u64,
    #[serde(default)]
    #[serde(rename = "type")]
    type_: String,
    #[serde(default)]
    sport_type: String,
    #[serde(default)]
    start_date: String,
    #[serde(default)]
    average_speed: Option<f64>,
}

/// List the athlete's most recent activities (newest first).
pub fn list_recent_activities(
    settings: &mut StravaSettings,
    per_page: usize,
) -> Result<Vec<StravaActivityBrief>> {
    ensure_fresh_token(settings)?;
    let n = per_page.clamp(1, 50);
    let url = format!("{API_BASE}/athlete/activities?per_page={n}&page=1");
    let text = api_get_json(settings, &url)?;
    let list: Vec<ActivityJson> = serde_json::from_str(&text)
        .map_err(|e| anyhow!("Aktivitäten-JSON ungültig: {e}"))?;
    Ok(list
        .into_iter()
        .map(|a| {
            let sport = if !a.sport_type.is_empty() {
                a.sport_type
            } else {
                a.type_
            };
            StravaActivityBrief {
                id: a.id,
                name: if a.name.is_empty() {
                    format!("Aktivität {}", a.id)
                } else {
                    a.name
                },
                distance_m: a.distance,
                moving_time_s: a.moving_time,
                sport,
                start_date: a.start_date,
                average_speed_mps: a.average_speed.filter(|v| v.is_finite() && *v > 0.0),
            }
        })
        .collect())
}

/// Download an activity as FIT (preferred) via Streams API.
/// Original FIT is not available through the public API; we rebuild FIT with timestamps
/// from latlng/time/altitude/… streams so GlueMyRide gets proper Ø-Geschwindigkeit.
pub fn download_activity_as_fit(
    settings: &mut StravaSettings,
    activity_id: u64,
    dest: &Path,
) -> Result<()> {
    ensure_fresh_token(settings)?;
    let mut norm = activity_to_normalized(settings, activity_id)?;
    norm.fill_missing_session_metrics();
    let mut fit = crate::fit::normalized_to_fit(&norm)
        .map_err(|e| anyhow!("FIT aus Strava-Streams: {e}"))?;
    crate::fit::write_fit(dest, &mut fit).map_err(|e| anyhow!("FIT schreiben: {e}"))?;
    Ok(())
}

/// Same as FIT path but writes GPX (with timestamps from streams).
pub fn download_activity_as_gpx(
    settings: &mut StravaSettings,
    activity_id: u64,
    dest: &Path,
) -> Result<()> {
    ensure_fresh_token(settings)?;
    let mut norm = activity_to_normalized(settings, activity_id)?;
    norm.fill_missing_session_metrics();
    let gpx = crate::gpx_io::convert::normalized_to_gpx(&norm);
    crate::gpx_io::convert::write_gpx(dest, &gpx).map_err(|e| anyhow!("GPX schreiben: {e}"))?;
    Ok(())
}

fn activity_to_normalized(
    settings: &mut StravaSettings,
    activity_id: u64,
) -> Result<crate::model::NormalizedActivity> {
    use chrono::Utc;
    use crate::model::{NormPoint, NormalizedActivity};

    // Detail for start time + totals
    let detail_url = format!("{API_BASE}/activities/{activity_id}");
    let detail_text = api_get_json(settings, &detail_url)?;
    let detail: ActivityJson = serde_json::from_str(&detail_text)
        .map_err(|e| anyhow!("Aktivitäts-Detail ungültig: {e}"))?;

    let start = parse_strava_time(&detail.start_date)
        .ok_or_else(|| anyhow!("start_date fehlt/ungültig: {}", detail.start_date))?;

    // High-res streams
    let keys = "time,latlng,altitude,distance,heartrate,cadence,watts,velocity_smooth";
    let streams_url = format!(
        "{API_BASE}/activities/{activity_id}/streams?keys={keys}&key_by_type=true"
    );
    let streams_text = api_get_json(settings, &streams_url)?;
    let streams: serde_json::Value = serde_json::from_str(&streams_text)
        .map_err(|e| anyhow!("Streams-JSON ungültig: {e}"))?;

    let times = stream_f64_array(&streams, "time").unwrap_or_default();
    let latlng = stream_latlng(&streams).unwrap_or_default();
    let alts = stream_f64_array(&streams, "altitude").unwrap_or_default();
    let dists = stream_f64_array(&streams, "distance").unwrap_or_default();
    let hrs = stream_f64_array(&streams, "heartrate").unwrap_or_default();
    let cads = stream_f64_array(&streams, "cadence").unwrap_or_default();
    let watts = stream_f64_array(&streams, "watts").unwrap_or_default();
    let vels = stream_f64_array(&streams, "velocity_smooth").unwrap_or_default();

    let n = latlng
        .len()
        .max(times.len())
        .max(dists.len())
        .max(1);
    if latlng.is_empty() && dists.is_empty() {
        bail!(
            "Strava liefert keine GPS/Distanz-Streams für Aktivität {activity_id} \
             (manuelle Aktivität oder private Streams? Scope activity:read prüfen)."
        );
    }

    let mut points = Vec::with_capacity(n);
    for i in 0..n {
        let t_off = times.get(i).copied().unwrap_or(i as f64);
        let time = start + chrono::Duration::milliseconds((t_off * 1000.0).round() as i64);
        let (lat, lon) = latlng.get(i).copied().unwrap_or((f64::NAN, f64::NAN));
        let lat = if lat.is_finite() { Some(lat) } else { None };
        let lon = if lon.is_finite() { Some(lon) } else { None };
        let ele_m = alts.get(i).copied().filter(|v| v.is_finite());
        let distance_m = dists.get(i).copied().filter(|v| v.is_finite());
        let speed_mps = vels.get(i).copied().filter(|v| v.is_finite() && *v >= 0.0);
        let hr = hrs
            .get(i)
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0 && *v < 255.0)
            .map(|v| v.round() as u8);
        let cad = cads
            .get(i)
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 255.0)
            .map(|v| v.round() as u8);
        let power_w = watts
            .get(i)
            .copied()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 65535.0)
            .map(|v| v.round() as u16);

        points.push(NormPoint {
            time: Some(time.with_timezone(&Utc)),
            lat,
            lon,
            ele_m,
            distance_m,
            speed_mps,
            hr,
            cad,
            power_w,
        });
    }

    let mut norm = NormalizedActivity {
        points,
        sport: Some(if !detail.sport_type.is_empty() {
            detail.sport_type.clone()
        } else {
            detail.type_.clone()
        }),
        session_distance_m: if detail.distance > 0.0 {
            Some(detail.distance)
        } else {
            None
        },
        session_moving_s: if detail.moving_time > 0 {
            Some(detail.moving_time as f64)
        } else {
            None
        },
        session_elapsed_s: None,
        session_avg_speed: detail.average_speed.filter(|v| v.is_finite() && *v > 0.0),
        ..Default::default()
    };
    if norm.session_elapsed_s.is_none() {
        if let (Some(a), Some(b)) = (norm.first_time(), norm.last_time()) {
            norm.session_elapsed_s =
                Some((b - a).num_milliseconds().max(0) as f64 / 1000.0);
        }
    }
    let _ = Utc;
    Ok(norm)
}

fn parse_strava_time(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, Utc};
    // 2024-06-01T08:00:00Z or with fractional seconds
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    let cleaned = s.trim().trim_end_matches('Z');
    if let Ok(n) = chrono::NaiveDateTime::parse_from_str(cleaned, "%Y-%m-%dT%H:%M:%S") {
        return Some(n.and_utc());
    }
    if let Ok(n) = chrono::NaiveDateTime::parse_from_str(cleaned, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(n.and_utc());
    }
    None
}

fn stream_f64_array(streams: &serde_json::Value, key: &str) -> Option<Vec<f64>> {
    let data = streams.get(key)?.get("data")?.as_array()?;
    Some(
        data.iter()
            .filter_map(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)))
            .collect(),
    )
}

fn stream_latlng(streams: &serde_json::Value) -> Option<Vec<(f64, f64)>> {
    let data = streams.get("latlng")?.get("data")?.as_array()?;
    let mut out = Vec::with_capacity(data.len());
    for v in data {
        let pair = v.as_array()?;
        if pair.len() < 2 {
            continue;
        }
        let lat = pair[0].as_f64()?;
        let lon = pair[1].as_f64()?;
        out.push((lat, lon));
    }
    Some(out)
}

fn api_get_json(settings: &StravaSettings, url: &str) -> Result<String> {
    let mut resp = ureq::get(url)
        .config()
        .http_status_as_error(false)
        .build()
        .header("Authorization", &format!("Bearer {}", settings.access_token))
        .header("Accept", "application/json")
        .call()
        .map_err(|e| anyhow!("Strava-API-Anfrage fehlgeschlagen: {e}"))?;
    let status = resp.status();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow!("Strava-API-Antwort nicht lesbar: {e}"))?;
    if status.as_u16() == 401 || status.as_u16() == 403 {
        bail!(
            "Strava-Zugriff verweigert (HTTP {status}). Bitte erneut „Mit Strava verbinden…“ \
             (Scope activity:read für Touren-Import). Antwort: {}",
            text.chars().take(200).collect::<String>()
        );
    }
    if status.as_u16() >= 400 {
        bail!(
            "Strava-API-Fehler (HTTP {status}): {}",
            text.chars().take(400).collect::<String>()
        );
    }
    Ok(text)
}

/// Upload a local FIT/GPX file to Strava.
pub fn upload_activity(settings: &mut StravaSettings, path: &Path) -> Result<String> {
    ensure_fresh_token(settings)?;

    let data_type = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| e == "fit" || e == "gpx")
        .ok_or_else(|| anyhow!("Nur .fit oder .gpx können zu Strava hochgeladen werden."))?;

    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("activity.{data_type}"));

    let data_type_s = data_type.clone();
    let external_id = file_name.clone();
    let name = "GlueMyRide Merge".to_string();
    let description = "Zusammengefügt mit GlueMyRide".to_string();

    use ureq::unversioned::multipart::Form;

    let form = Form::new()
        .text("data_type", data_type_s.as_str())
        .text("external_id", external_id.as_str())
        .text("name", name.as_str())
        .text("description", description.as_str())
        .file("file", path)
        .map_err(|e| anyhow!("Datei für Upload: {e}"))?;

    let mut resp = ureq::post(UPLOAD_URL)
        .config()
        .http_status_as_error(false)
        .build()
        .header("Authorization", &format!("Bearer {}", settings.access_token))
        .send(form)
        .map_err(|e| anyhow!("Upload-Request fehlgeschlagen: {e}"))?;

    let status = resp.status();
    let text = resp
        .body_mut()
        .read_to_string()
        .unwrap_or_default();
    if status.as_u16() >= 400 {
        bail!("Upload fehlgeschlagen (HTTP {status}): {text}");
    }

    let upload: UploadResponse = serde_json::from_str(&text)
        .map_err(|e| anyhow!("Upload-Antwort ungültig (HTTP {status}): {e} — {text}"))?;

    if let Some(err) = upload.error.filter(|s| !s.is_empty()) {
        bail!("Strava-Fehler: {err}");
    }

    let upload_id = upload
        .id
        .ok_or_else(|| anyhow!("Keine Upload-ID von Strava erhalten."))?;

    // Poll processing
    for _ in 0..30 {
        thread::sleep(Duration::from_secs(1));
        let mut poll = ureq::get(&format!("{UPLOAD_URL}/{upload_id}"))
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &format!("Bearer {}", settings.access_token))
            .call()
            .map_err(|e| anyhow!("Status-Abfrage fehlgeschlagen: {e}"))?;
        let poll_text = poll.body_mut().read_to_string().unwrap_or_default();
        let u: UploadResponse = serde_json::from_str(&poll_text)
            .map_err(|e| anyhow!("Status-JSON ungültig: {e}"))?;
        if let Some(err) = u.error.filter(|s| !s.is_empty()) {
            bail!("Strava-Verarbeitung: {err}");
        }
        if let Some(aid) = u.activity_id {
            return Ok(format!(
                "Auf Strava hochgeladen: https://www.strava.com/activities/{aid}"
            ));
        }
        let st = u.status.unwrap_or_default();
        if st.contains("ready") || st.contains("Ready") {
            return Ok(format!("Upload fertig (ID {upload_id}). Status: {st}"));
        }
    }

    Ok(format!(
        "Upload gestartet (ID {upload_id}), Verarbeitung dauert noch – bitte in Strava prüfen."
    ))
}

fn extract_query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for pair in q.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = it.next()?;
        let v = it.next().unwrap_or("");
        if k == key {
            return Some(url_decode(v));
        }
    }
    None
}

fn urlencoding_minimal(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let h = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(h) = h {
                    if let Ok(v) = u8::from_str_radix(h, 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
