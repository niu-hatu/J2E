//! SQLite state store: `%LOCALAPPDATA%\J2E\state.db` (WAL).
//!
//! Tables: `sessions` (one listening session), `lines` (one committed sentence: source text +
//! translation, language, confidence), `settings` (key/value preferences).
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

pub struct Store {
    conn: Connection,
}

#[derive(Clone, Debug)]
pub struct HistRow {
    pub id: i64,
    pub ts_ms: i64,
    pub lang: String,
    pub speaker: usize,
    pub src: String,
    pub en: String,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, String> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        let s = Store { conn };
        s.conn
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE IF NOT EXISTS sessions(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_ms INTEGER NOT NULL,
                    ended_ms INTEGER,
                    start_lang TEXT NOT NULL DEFAULT 'ja'
                 );
                 CREATE TABLE IF NOT EXISTS lines(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id INTEGER NOT NULL,
                    ts_ms INTEGER NOT NULL,
                    lang TEXT NOT NULL,
                    speaker INTEGER NOT NULL DEFAULT 0,
                    p REAL NOT NULL DEFAULT 0,
                    src TEXT NOT NULL,
                    en TEXT NOT NULL DEFAULT ''
                 );
                 CREATE INDEX IF NOT EXISTS lines_session ON lines(session_id);
                 CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .map_err(|e| format!("schema: {e}"))?;
        // additive migration for older databases without `speaker`
        let has_speaker: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('lines') WHERE name = 'speaker'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("schema check: {e}"))?;
        if has_speaker == 0 {
            s.conn
                .execute("ALTER TABLE lines ADD COLUMN speaker INTEGER NOT NULL DEFAULT 0", [])
                .map_err(|e| format!("schema migration: {e}"))?;
        }
        Ok(s)
    }

    pub fn new_session(&self, start_lang: &str) -> Result<i64, String> {
        let now = now_ms();
        self.conn
            .execute(
                "INSERT INTO sessions(started_ms, start_lang) VALUES (?1, ?2)",
                params![now, start_lang],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn end_session(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE sessions SET ended_ms = ?1 WHERE id = ?2 AND ended_ms IS NULL",
                params![now_ms(), id],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn insert_line(&self, session_id: i64, lang: &str, p: f32, src: &str, en: &str, speaker: usize) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO lines(session_id, ts_ms, lang, speaker, p, src, en) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![session_id, now_ms(), lang, speaker as i64, p as f64, src, en],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_line_en(&self, id: i64, en: &str) -> Result<(), String> {
        self.conn
            .execute("UPDATE lines SET en = ?1 WHERE id = ?2", params![en, id])
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Bulk delete — no longer called by the `c` key (which only clears the screen); kept for
    /// tests/maintenance.
    #[allow(dead_code)]
    pub fn clear_session_lines(&self, session_id: i64) {
        let _ = self
            .conn
            .execute("DELETE FROM lines WHERE session_id = ?1", params![session_id]);
    }

    /// Newest-last history (optionally filtered by a case-insensitive substring of src/en).
    pub fn history(&self, filter: Option<&str>) -> Vec<HistRow> {
        let f = filter.map(|s| s.to_lowercase()).filter(|s| !s.is_empty());
        let mut out = Vec::new();
        let sql = match f {
            Some(_) => {
                "SELECT id, ts_ms, lang, src, en, speaker FROM lines
                 WHERE lower(src) LIKE '%' || ?1 || '%' OR lower(en) LIKE '%' || ?1 || '%'
                 ORDER BY id DESC LIMIT 500"
            }
            None => "SELECT id, ts_ms, lang, src, en, speaker FROM lines ORDER BY id DESC LIMIT 500",
        };
        let mut stmt = match self.conn.prepare(sql) {
            Ok(s) => s,
            Err(_) => return out,
        };
        let map = |r: &rusqlite::Row| -> rusqlite::Result<HistRow> {
            Ok(HistRow {
                id: r.get(0)?,
                ts_ms: r.get(1)?,
                lang: r.get(2)?,
                src: r.get(3)?,
                en: r.get(4)?,
                speaker: r.get::<_, i64>(5).unwrap_or(0) as usize,
            })
        };
        let rows = match &f {
            Some(s) => stmt.query_map(params![s], map),
            None => stmt.query_map([], map),
        };
        if let Ok(rows) = rows {
            for r in rows.flatten() {
                out.push(r);
            }
        }
        out.reverse(); // oldest → newest for display
        out
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_setting(&self, key: &str, value: &str) {
        let _ = self.conn.execute(
            "INSERT INTO settings(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        );
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Convert a unix ms timestamp to local wall-clock time (Windows local-time rules included).
pub fn local_time(ts_ms: i64) -> Option<windows::Win32::Foundation::SYSTEMTIME> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    use windows::Win32::System::Time::FileTimeToSystemTime;
    // FILETIME counts 100 ns ticks from 1601-01-01; unix time starts 1970-01-01.
    let ticks = ts_ms.checked_add(11_644_473_600_000)?.checked_mul(10_000)?;
    if ticks < 0 {
        return None;
    }
    let utc = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut local = FILETIME::default();
    let mut out = SYSTEMTIME::default();
    unsafe {
        FileTimeToLocalFileTime(&utc, &mut local).ok()?;
        FileTimeToSystemTime(&local, &mut out).ok()?;
    }
    Some(out)
}

/// Local time (HH:MM:SS) for a unix ms timestamp.
pub fn clock_hms(ts_ms: i64) -> String {
    if let Some(t) = local_time(ts_ms) {
        return format!("{:02}:{:02}:{:02}", t.wHour, t.wMinute, t.wSecond);
    }
    let secs = ts_ms.div_euclid(1000);
    let (h, m, s) = (secs.div_euclid(3600).rem_euclid(24), secs.div_euclid(60).rem_euclid(60), secs.rem_euclid(60));
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_roundtrip() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-test-scratch");
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join(format!("j2e-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let s = Store::open(&db).unwrap();
        let sid = s.new_session("ja").unwrap();
        let lid = s.insert_line(sid, "ja", 0.91, "今日はいい天気です。", "", 2).unwrap();
        s.set_line_en(lid, "It's nice today.").unwrap();
        let h = s.history(None);
        assert!(h.iter().any(|r| r.en == "It's nice today." && r.lang == "ja" && r.speaker == 2));
        s.clear_session_lines(sid);
        assert!(s.history(None).is_empty());
        s.set_setting("translate", "on");
        assert_eq!(s.get_setting("translate").as_deref(), Some("on"));
        drop(s);
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(dir.join(format!("j2e-test-{}.db-wal", std::process::id())));
        let _ = std::fs::remove_file(dir.join(format!("j2e-test-{}.db-shm", std::process::id())));
    }

    use std::path::PathBuf;
}
