# GlueMyRide

Desktop-App (Rust / egui) zum Zusammenfügen von **FIT**- oder **GPX**-Touren.

## Features

- **N Dateien** (≥ 2): hinzufügen, entfernen, Reihenfolge ändern
- **Auswahl FIT | GPX** (Eingabe und Export einheitlich)
- Zeit-Offset pro Datei, Überschneidungen entfernen, Lücken füllen
- Live-Vorschau (Metriken + GPS-Track mit Fahrtrichtung)
- Dark / Light / System-Theme
- Offline-Merge; optional **Datei erstellen** und/oder **Strava-Upload** per Häkchen (OAuth2)

## Oberfläche

![Zwei GPX-Touren mit Kennzahlen und Merge-Vorschau](docs/screenshots/vorschau.png)

![GPS-Track der geladenen Touren](docs/screenshots/gps-track.png)

## Strava (optional)

1. API-App anlegen: [strava.com/settings/api](https://www.strava.com/settings/api)
2. **Authorization Callback Domain:** genau `localhost` (ohne `http://`, ohne Port)
3. In GlueMyRide unter **Strava**: Client ID + Client Secret -> **Speichern**
4. **Mit Strava verbinden…** (Browser öffnet sich, Freigabe erteilen – Scope inkl. `activity:read`)
5. **Touren laden** -> letzte 10 Touren -> **Übernehmen** importiert als **FIT** (mit Zeit aus Streams;  
   Original-FIT stellt die Strava-API nicht bereit; Fallback GPX)
6. **Datei erstellen** und/oder **Zu Strava hochladen** setzen und **Zusammenfügen**

Callback in der App: `http://localhost:53682/callback`  
Tokens: `%APPDATA%\GlueMyRide\strava.json` (Windows)

## Bauen & Starten

```bash
cd GlueMyRide
cargo run --release
```

Executable: `target/release/glue-my-ride.exe` (Windows)

### Toolchain (Windows, ohne MSVC)

```bash
winget install BrechtSanders.WinLibs.POSIX.UCRT
rustup toolchain install stable-x86_64-pc-windows-gnu
rustup default stable-x86_64-pc-windows-gnu
cargo run --release
```

Auf macOS/Linux genügt `cargo run --release` mit der lokalen stable-Toolchain.

## Lizenz

MIT. Der vollständige Text steht in [LICENSE](LICENSE).
