use std::fmt;
use std::path::PathBuf;

use colored::{Color, Colorize};
use jiff::{SignedDuration, Timestamp, tz::Offset};
use rusqlite::{Connection, params};

use crate::AppError;

const RETENTION_DAYS: i64 = 90;

#[derive(Debug, Clone, Copy)]
pub enum EventKind {
    SessionStart,
    SubagentStart,
    MapHit,
    MapMiss,
    FindHit,
    FindMiss,
    FindRanked,
    FindPossible,
    FirstEdit,
    FirstEditTurns,
    AskHit,
    AskMiss,
    ArchHit,
    ArchMiss,
    CallersHit,
    CallersMiss,
    ImpactRun,
}

impl EventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SubagentStart => "subagent_start",
            Self::MapHit => "map_hit",
            Self::MapMiss => "map_miss",
            Self::FindHit => "find_hit",
            Self::FindMiss => "find_miss",
            Self::FindRanked => "find_ranked",
            Self::FindPossible => "find_possible",
            Self::FirstEdit => "first_edit",
            Self::FirstEditTurns => "first_edit_turns",
            Self::AskHit => "ask_hit",
            Self::AskMiss => "ask_miss",
            Self::ArchHit => "arch_hit",
            Self::ArchMiss => "arch_miss",
            Self::CallersHit => "callers_hit",
            Self::CallersMiss => "callers_miss",
            Self::ImpactRun => "impact_run",
        }
    }
}

/// Token savings statistics.
#[derive(Debug)]
pub struct GainStats {
    pub total_events: i64,
    pub map_hits: i64,
    pub map_misses: i64,
    pub find_hits: i64,
    pub find_misses: i64,
    /// Phrase misses `find` answered with a `strong` candidate file.
    pub find_ranked: i64,
    /// Phrase misses `find` answered only with `possible` candidate files.
    pub find_possible: i64,
    pub find_hit_rate: f64,
    pub first_edit_count: i64,
    pub avg_first_edit_secs: f64,
    pub first_edit_turns_count: i64,
    pub avg_first_edit_turns: f64,
    pub ask_hits: i64,
    pub ask_misses: i64,
    pub ask_hit_rate: f64,
    pub arch_hits: i64,
    pub arch_misses: i64,
    pub arch_hit_rate: f64,
    pub map_hit_rate: f64,
    pub estimated_tokens_saved: i64,
    pub daily: Vec<DayStats>,
}

#[derive(Debug)]
pub struct DayStats {
    pub date: String,
    pub events: i64,
    pub tokens_saved: i64,
}

const DISPLAY_WIDTH: usize = 68;
const METER_WIDTH: usize = 24;
const IMPACT_BAR_WIDTH: usize = 10;
const LABEL_PAD: usize = 16;
const VALUE_PAD: usize = 7;

/// Format a token count for human display (e.g., 1.5M, 350.2K, 42).
fn format_tokens(n: i64) -> String {
    let abs = n.unsigned_abs();
    #[allow(clippy::cast_precision_loss)]
    let value = n as f64;
    // 999_950+ rounds to "1000.0K" at one decimal, so promote to M
    if abs >= 999_950 {
        format!("{:.1}M", value / 1_000_000.0)
    } else if abs >= 1_000 {
        format!("{:.1}K", value / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Format a duration in seconds for human display (e.g., "42s", "2m 15s", "5m").
fn format_duration(secs: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let s = secs.round() as i64;
    if s < 60 {
        format!("{s}s")
    } else {
        let m = s / 60;
        let remainder = s % 60;
        if remainder == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {remainder}s")
        }
    }
}

/// Render a filled/empty bar chart at the given width.
fn bar(ratio: f64, width: usize) -> String {
    let clamped = ratio.clamp(0.0, 1.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let filled = (clamped * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

/// Choose a meter color based on hit-rate percentage.
fn rate_color(pct: f64) -> Color {
    if pct >= 75.0 {
        Color::Green
    } else if pct >= 50.0 {
        Color::Yellow
    } else {
        Color::Red
    }
}

impl fmt::Display for GainStats {
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sep_double = "═".repeat(DISPLAY_WIDTH);
        let sep_single = "─".repeat(DISPLAY_WIDTH);

        writeln!(f, "{}", sep_double.dimmed())?;
        writeln!(f)?;

        // Summary stats — pad label, right-align value
        let lines: &[(&str, String, Option<Color>)] = &[
            ("Total events:", self.total_events.to_string(), None),
            ("Map hits:", self.map_hits.to_string(), Some(Color::Green)),
            (
                "Map misses:",
                self.map_misses.to_string(),
                Some(Color::Yellow),
            ),
            ("Find hits:", self.find_hits.to_string(), Some(Color::Blue)),
            (
                "Find ranked:",
                self.find_ranked.to_string(),
                Some(Color::Blue),
            ),
            (
                "Find possible:",
                self.find_possible.to_string(),
                Some(Color::Yellow),
            ),
            (
                "Find misses:",
                self.find_misses.to_string(),
                Some(Color::Yellow),
            ),
            (
                "Tokens saved:",
                format_tokens(self.estimated_tokens_saved),
                Some(Color::BrightGreen),
            ),
        ];

        for (label, value, color) in lines {
            let padded_label = format!("{label:<LABEL_PAD$}");
            let padded_val = format!("{value:>VALUE_PAD$}");
            let styled_val = match color {
                Some(c) => format!("{}", padded_val.color(*c)),
                None => padded_val,
            };
            writeln!(f, "{} {styled_val}", padded_label.bold())?;
        }

        // Hit rate meter
        let ratio = self.map_hit_rate / 100.0;
        let meter = bar(ratio, METER_WIDTH);
        let color = rate_color(self.map_hit_rate);
        let padded_label = format!("{:<LABEL_PAD$}", "Hit rate:");
        writeln!(
            f,
            "{} {} {}",
            padded_label.bold(),
            meter.color(color),
            format!("{:.1}%", self.map_hit_rate).bold(),
        )?;

        // Find hit rate meter
        if self.find_hits + self.find_ranked + self.find_possible + self.find_misses > 0 {
            let find_ratio = self.find_hit_rate / 100.0;
            let find_meter = bar(find_ratio, METER_WIDTH);
            let find_color = rate_color(self.find_hit_rate);
            let padded_label = format!("{:<LABEL_PAD$}", "Find rate:");
            writeln!(
                f,
                "{} {} {}",
                padded_label.bold(),
                find_meter.color(find_color),
                format!("{:.1}%", self.find_hit_rate).bold(),
            )?;
        }

        // Ask hit rate meter
        if self.ask_hits + self.ask_misses > 0 {
            let ask_ratio = self.ask_hit_rate / 100.0;
            let ask_meter = bar(ask_ratio, METER_WIDTH);
            let ask_color = rate_color(self.ask_hit_rate);
            let padded_label = format!("{:<LABEL_PAD$}", "Ask rate:");
            writeln!(
                f,
                "{} {} {}",
                padded_label.bold(),
                ask_meter.color(ask_color),
                format!("{:.1}%", self.ask_hit_rate).bold(),
            )?;
        }

        // Arch hit rate meter
        if self.arch_hits + self.arch_misses > 0 {
            let arch_ratio = self.arch_hit_rate / 100.0;
            let arch_meter = bar(arch_ratio, METER_WIDTH);
            let arch_color = rate_color(self.arch_hit_rate);
            let padded_label = format!("{:<LABEL_PAD$}", "Arch rate:");
            writeln!(
                f,
                "{} {} {}",
                padded_label.bold(),
                arch_meter.color(arch_color),
                format!("{:.1}%", self.arch_hit_rate).bold(),
            )?;
        }

        // First-edit timing and turns
        if self.first_edit_count > 0 {
            let padded_label = format!("{:<LABEL_PAD$}", "First edit:");
            let time_str = format_duration(self.avg_first_edit_secs);
            let turns_str = if self.first_edit_turns_count > 0 {
                format!(
                    ", {:.1} turns ({} samples)",
                    self.avg_first_edit_turns, self.first_edit_turns_count
                )
            } else {
                String::new()
            };
            let count_str = format!("({} samples)", self.first_edit_count);
            writeln!(
                f,
                "{} {:>VALUE_PAD$}  {}{}",
                padded_label.bold(),
                time_str.color(Color::Cyan),
                count_str.dimmed(),
                if turns_str.is_empty() {
                    String::new()
                } else {
                    format!("  {}", turns_str.color(Color::Cyan))
                },
            )?;
        }

        // Daily breakdown table
        if !self.daily.is_empty() {
            writeln!(f)?;
            writeln!(f, "{}", "Daily Breakdown".bold())?;
            writeln!(f, "{}", sep_single.dimmed())?;
            writeln!(
                f,
                "  {}  {:<12} {:>7}  {:>8}  {}",
                "#".dimmed(),
                "Date".dimmed(),
                "Events".dimmed(),
                "Saved".dimmed(),
                "Impact".dimmed(),
            )?;
            writeln!(f, "{}", sep_single.dimmed())?;

            let max_saved = self
                .daily
                .iter()
                .map(|d| d.tokens_saved)
                .max()
                .unwrap_or(1)
                .max(1);

            for (i, day) in self.daily.iter().enumerate() {
                let impact_ratio = day.tokens_saved as f64 / max_saved as f64;
                writeln!(
                    f,
                    " {:>2}.  {:<12} {:>7}  {:>8}  {}",
                    (i + 1).to_string().dimmed(),
                    day.date,
                    day.events,
                    format_tokens(day.tokens_saved),
                    bar(impact_ratio, IMPACT_BAR_WIDTH).green(),
                )?;
            }
            writeln!(f, "{}", sep_single.dimmed())?;
        }

        Ok(())
    }
}

impl GainStats {
    /// One-line summary for status display.
    #[must_use]
    pub fn summary_line(&self) -> String {
        format!(
            "{} events, {:.1}% hit rate, ~{} tokens saved",
            self.total_events,
            self.map_hit_rate,
            format_tokens(self.estimated_tokens_saved)
        )
    }
}

/// Get the platform-native database path.
///
/// WARNING: integration tests spawn the real `waypoint` binary as a
/// subprocess, so a plain `#[cfg(test)]` override doesn't reach it — the
/// override must be a runtime env var. `WAYPOINT_DATA_DIR`, when set and
/// non-empty, replaces the whole `dirs::data_dir()/waypoint` directory (not
/// just appended), keeping test runs out of the user's real ledger at
/// `~/Library/Application Support/waypoint/ledger.db` (or platform equivalent).
/// An empty value falls back to the default rather than resolving to a
/// cwd-relative `ledger.db`.
fn db_path() -> Option<PathBuf> {
    let dir = match std::env::var_os("WAYPOINT_DATA_DIR") {
        Some(override_dir) if !override_dir.is_empty() => PathBuf::from(override_dir),
        _ => dirs::data_dir()?.join("waypoint"),
    };
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("ledger.db"))
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    timestamp TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    project_path TEXT NOT NULL DEFAULT '',
    token_impact INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp);
CREATE INDEX IF NOT EXISTS idx_events_project ON events(project_path, timestamp);";

fn init_schema(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(SCHEMA)?;
    Ok(())
}

/// Open a connection and ensure the schema exists.
fn open_db() -> Result<Connection, AppError> {
    let path =
        db_path().ok_or_else(|| AppError::Ledger("cannot determine data directory".into()))?;
    let conn = Connection::open(&path)?;
    // WARNING: every hook in every parallel session writes here; without a
    // busy timeout a concurrent writer surfaces as an immediate SQLITE_BUSY error.
    conn.busy_timeout(std::time::Duration::from_secs(3))?;
    init_schema(&conn)?;
    Ok(conn)
}

/// Record a hook event. Silent failure — never crashes the hook.
pub fn record_event(
    kind: EventKind,
    project_path: &str,
    token_impact: i64,
) -> Result<(), AppError> {
    let conn = open_db()?;
    record_event_with(&conn, kind, project_path, token_impact)
}

/// Purge events older than the retention window. Called once per session, not per event.
pub fn purge_old_events() -> Result<(), AppError> {
    let conn = open_db()?;
    purge_old_events_with(&conn, Timestamp::now())
}

fn purge_old_events_with(conn: &Connection, now: Timestamp) -> Result<(), AppError> {
    let cutoff = now - SignedDuration::from_hours(RETENTION_DAYS * 24);
    conn.execute(
        "DELETE FROM events WHERE timestamp < ?1",
        params![ledger_timestamp(cutoff)],
    )?;
    Ok(())
}

/// WARNING: queries compare `events.timestamp` as text, so this format must
/// sort in time order against rows written by earlier versions (chrono's
/// `to_rfc3339()`, which pads fractions to 3/6/9 digits). Keep the `+00:00`
/// suffix: `+` sorts below `.` and every digit, which keeps trimmed and
/// padded fractions ordered.
fn ledger_timestamp(at: Timestamp) -> String {
    at.display_with_offset(Offset::UTC).to_string()
}

fn record_event_with(
    conn: &Connection,
    kind: EventKind,
    project_path: &str,
    token_impact: i64,
) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO events (timestamp, event_kind, project_path, token_impact) VALUES (?1, ?2, ?3, ?4)",
        params![
            ledger_timestamp(Timestamp::now()),
            kind.as_str(),
            project_path,
            token_impact
        ],
    )?;
    Ok(())
}

#[cfg(test)]
fn record_first_edit_if_needed_with(conn: &Connection, project_path: &str) -> Result<(), AppError> {
    // Use the most recent session_start globally — a session has one start
    // time regardless of which (possibly foreign) project files are edited.
    let session_start: Option<String> = conn.query_row(
        "SELECT MAX(timestamp) FROM events WHERE event_kind = 'session_start'",
        [],
        |row| row.get(0),
    )?;

    // Check if already logged since that session_start — globally, not per-project.
    // A session has one first edit regardless of which project the file belongs to.
    let cutoff = session_start.as_deref().unwrap_or("1970-01-01");
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE event_kind = 'first_edit' \
         AND timestamp > ?1",
        params![cutoff],
        |row| row.get(0),
    )?;

    if count > 0 {
        return Ok(());
    }

    let elapsed_secs = match session_start {
        Some(ref ts) => ts
            .parse::<Timestamp>()
            .map_or(0, |start| Timestamp::now().duration_since(start).as_secs()),
        None => 0,
    };

    // Count hook invocations since session_start as "turns to first edit"
    let turns: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE timestamp > ?1 \
         AND event_kind NOT IN ('session_start', 'first_edit', 'first_edit_turns')",
        params![cutoff],
        |row| row.get(0),
    )?;

    // Atomic: both events land or neither does
    let tx = conn.unchecked_transaction()?;
    record_event_with(&tx, EventKind::FirstEdit, project_path, elapsed_secs)?;
    record_event_with(&tx, EventKind::FirstEditTurns, project_path, turns)?;
    tx.commit()?;
    Ok(())
}

/// Get gain statistics, optionally filtered by project.
pub fn gain_stats(project_path: Option<&str>) -> Result<GainStats, AppError> {
    let conn = open_db()?;
    gain_stats_with(&conn, project_path)
}

#[allow(clippy::too_many_lines)] // flat query sequence, not deep nesting
fn gain_stats_with(conn: &Connection, project_path: Option<&str>) -> Result<GainStats, AppError> {
    let (filter, param): (&str, Option<String>) = match project_path {
        Some(p) => ("WHERE project_path = ?1", Some(p.to_string())),
        None => ("", None),
    };

    let param_ref = param.as_deref();

    let total_events = query_count(
        conn,
        &format!("SELECT COUNT(*) FROM events {filter}"),
        param_ref,
    )?;

    let map_hits = query_count_kind(conn, "map_hit", param_ref)?;
    let map_misses = query_count_kind(conn, "map_miss", param_ref)?;
    let find_hits = query_count_kind(conn, "find_hit", param_ref)?;
    // WHY: v0.27 wrote `find_sibling` for a local phrase miss answered only with sibling-repo
    // leads. Nothing writes it since the leads were removed; those rows were local misses.
    let find_misses = query_count_kind(conn, "find_miss", param_ref)?
        + query_count_kind(conn, "find_sibling", param_ref)?;
    let find_ranked = query_count_kind(conn, "find_ranked", param_ref)?;
    let find_possible = query_count_kind(conn, "find_possible", param_ref)?;
    let ask_hits = query_count_kind(conn, "ask_hit", param_ref)?;
    let ask_misses = query_count_kind(conn, "ask_miss", param_ref)?;
    let arch_hits = query_count_kind(conn, "arch_hit", param_ref)?;
    let arch_misses = query_count_kind(conn, "arch_miss", param_ref)?;

    #[allow(clippy::cast_precision_loss)] // ratio of small counters — precision loss irrelevant
    let map_hit_rate = if map_hits + map_misses > 0 {
        map_hits as f64 / (map_hits + map_misses) as f64 * 100.0
    } else {
        0.0
    };

    // A `strong` candidate is an answer; a `possible`-only list is a lead, not an answer, so it
    // sits in the denominator like a miss — turning misses into lists leaves the rate unchanged.
    let find_attempts = find_hits + find_ranked + find_possible + find_misses;
    #[allow(clippy::cast_precision_loss)]
    let find_hit_rate = if find_attempts > 0 {
        (find_hits + find_ranked) as f64 / find_attempts as f64 * 100.0
    } else {
        0.0
    };

    #[allow(clippy::cast_precision_loss)]
    let ask_hit_rate = if ask_hits + ask_misses > 0 {
        ask_hits as f64 / (ask_hits + ask_misses) as f64 * 100.0
    } else {
        0.0
    };

    #[allow(clippy::cast_precision_loss)]
    let arch_hit_rate = if arch_hits + arch_misses > 0 {
        arch_hits as f64 / (arch_hits + arch_misses) as f64 * 100.0
    } else {
        0.0
    };

    let estimated_tokens_saved = {
        let exclude =
            "('first_edit', 'first_edit_turns', 'ask_hit', 'ask_miss', 'arch_hit', 'arch_miss')";
        let sql = if filter.is_empty() {
            format!(
                "SELECT COALESCE(SUM(token_impact), 0) FROM events WHERE event_kind NOT IN {exclude}"
            )
        } else {
            format!(
                "SELECT COALESCE(SUM(token_impact), 0) FROM events {filter} AND event_kind NOT IN {exclude}"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        match param_ref {
            Some(p) => stmt.query_row(params![p], |row| row.get(0))?,
            None => stmt.query_row([], |row| row.get(0))?,
        }
    };

    let first_edit_count = query_count_kind(conn, "first_edit", param_ref)?;

    #[allow(clippy::cast_precision_loss)]
    let avg_first_edit_secs: f64 = if first_edit_count > 0 {
        let sql = match param_ref {
            Some(_) => {
                "SELECT AVG(token_impact) FROM events WHERE event_kind = 'first_edit' AND project_path = ?1"
            }
            None => "SELECT AVG(token_impact) FROM events WHERE event_kind = 'first_edit'",
        };
        let mut stmt = conn.prepare(sql)?;
        match param_ref {
            Some(p) => stmt.query_row(params![p], |row| row.get(0))?,
            None => stmt.query_row([], |row| row.get(0))?,
        }
    } else {
        0.0
    };

    let first_edit_turns_count = query_count_kind(conn, "first_edit_turns", param_ref)?;

    #[allow(clippy::cast_precision_loss)]
    let avg_first_edit_turns: f64 = if first_edit_turns_count > 0 {
        let sql = match param_ref {
            Some(_) => {
                "SELECT COALESCE(AVG(token_impact), 0) FROM events WHERE event_kind = 'first_edit_turns' AND project_path = ?1"
            }
            None => {
                "SELECT COALESCE(AVG(token_impact), 0) FROM events WHERE event_kind = 'first_edit_turns'"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        match param_ref {
            Some(p) => stmt.query_row(params![p], |row| row.get(0))?,
            None => stmt.query_row([], |row| row.get(0))?,
        }
    } else {
        0.0
    };

    let daily = query_daily(conn, param_ref)?;

    Ok(GainStats {
        total_events,
        map_hits,
        map_misses,
        find_hits,
        find_misses,
        find_ranked,
        find_possible,
        find_hit_rate,
        first_edit_count,
        avg_first_edit_secs,
        first_edit_turns_count,
        avg_first_edit_turns,
        ask_hits,
        ask_misses,
        ask_hit_rate,
        arch_hits,
        arch_misses,
        arch_hit_rate,
        map_hit_rate,
        estimated_tokens_saved,
        daily,
    })
}

fn query_count(conn: &Connection, sql: &str, param: Option<&str>) -> Result<i64, AppError> {
    let mut stmt = conn.prepare(sql)?;
    let count = match param {
        Some(p) => stmt.query_row(params![p], |row| row.get(0))?,
        None => stmt.query_row([], |row| row.get(0))?,
    };
    Ok(count)
}

fn query_count_kind(conn: &Connection, kind: &str, param: Option<&str>) -> Result<i64, AppError> {
    let (sql, values): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = match param {
        Some(p) => (
            "SELECT COUNT(*) FROM events WHERE event_kind = ?1 AND project_path = ?2".into(),
            vec![Box::new(kind.to_string()), Box::new(p.to_string())],
        ),
        None => (
            "SELECT COUNT(*) FROM events WHERE event_kind = ?1".into(),
            vec![Box::new(kind.to_string())],
        ),
    };
    let mut stmt = conn.prepare(&sql)?;
    let params_vec: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(AsRef::as_ref).collect();
    let count = stmt.query_row(params_vec.as_slice(), |row| row.get(0))?;
    Ok(count)
}

fn query_daily(conn: &Connection, param: Option<&str>) -> Result<Vec<DayStats>, AppError> {
    // Inner query selects the 30 most recent days (DESC); outer re-sorts
    // ascending so the display reads oldest-to-newest (like rtk gain).
    let (sql, values): (String, Vec<Box<dyn rusqlite::types::ToSql>>) = match param {
        Some(p) => (
            "SELECT d, events, saved FROM (\
             SELECT DATE(timestamp) as d, COUNT(*) as events, \
             COALESCE(SUM(CASE WHEN event_kind IN ('first_edit', 'first_edit_turns', 'ask_hit', 'ask_miss', 'arch_hit', 'arch_miss') THEN 0 ELSE token_impact END), 0) as saved \
             FROM events WHERE project_path = ?1 \
             GROUP BY d ORDER BY d DESC LIMIT 30\
             ) ORDER BY d ASC"
                .into(),
            vec![Box::new(p.to_string())],
        ),
        None => (
            "SELECT d, events, saved FROM (\
             SELECT DATE(timestamp) as d, COUNT(*) as events, \
             COALESCE(SUM(CASE WHEN event_kind IN ('first_edit', 'first_edit_turns', 'ask_hit', 'ask_miss', 'arch_hit', 'arch_miss') THEN 0 ELSE token_impact END), 0) as saved \
             FROM events GROUP BY d ORDER BY d DESC LIMIT 30\
             ) ORDER BY d ASC"
                .into(),
            vec![],
        ),
    };

    let mut stmt = conn.prepare(&sql)?;
    let params_vec: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(AsRef::as_ref).collect();
    let rows = stmt.query_map(params_vec.as_slice(), |row| {
        Ok(DayStats {
            date: row.get(0)?,
            events: row.get(1)?,
            tokens_saved: row.get(2)?,
        })
    })?;

    rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn
    }

    #[test]
    fn ledger_timestamps_sort_in_time_order_against_chrono_rows() {
        let base = 1_767_323_045;
        // Byte-exact chrono 0.4.44 `to_rfc3339()` output, as stored by earlier versions.
        let chrono_rows = [
            ("2026-01-02T03:04:05+00:00", 0),
            ("2026-01-02T03:04:05.500+00:00", 500_000_000),
            ("2026-01-02T03:04:05.123400+00:00", 123_400_000),
            ("2026-01-02T03:04:05.123456789+00:00", 123_456_789),
        ];
        let probe_nanos = [
            0,
            1,
            123_399_999,
            123_400_001,
            123_456_790,
            499_999_999,
            500_000_001,
        ];

        for (stored, stored_nanos) in chrono_rows {
            for nanos in probe_nanos {
                let written = ledger_timestamp(Timestamp::new(base, nanos).unwrap());
                if nanos > stored_nanos {
                    assert!(
                        written.as_str() > stored,
                        "{written} should sort after {stored}"
                    );
                }
                if nanos < stored_nanos {
                    assert!(
                        written.as_str() < stored,
                        "{written} should sort before {stored}"
                    );
                }
            }
        }
        assert_eq!(
            ledger_timestamp(Timestamp::new(base, 123_456_789).unwrap()),
            "2026-01-02T03:04:05.123456789+00:00"
        );
    }

    #[test]
    fn purge_deletes_only_rows_older_than_retention_across_timestamp_formats() {
        let conn = test_db();
        let now = Timestamp::new(1_767_323_045, 123_456_789).unwrap();
        let cutoff = now - SignedDuration::from_hours(RETENTION_DAYS * 24);
        let cutoff_text = ledger_timestamp(cutoff);
        let before_cutoff = ledger_timestamp(cutoff - SignedDuration::from_secs(1));
        let after_cutoff = ledger_timestamp(cutoff + SignedDuration::from_secs(1));
        // chrono-era row, 3-digit padded fraction, just before the cutoff second
        let chrono_old = "2025-10-04T03:04:04.999+00:00";
        for (timestamp, label) in [
            (before_cutoff.as_str(), "jiff-old"),
            (chrono_old, "chrono-old"),
            (cutoff_text.as_str(), "at-cutoff"),
            (after_cutoff.as_str(), "jiff-new"),
        ] {
            conn.execute(
                "INSERT INTO events (timestamp, event_kind, project_path) VALUES (?1, ?2, '')",
                params![timestamp, label],
            )
            .unwrap();
        }

        purge_old_events_with(&conn, now).unwrap();

        let mut stmt = conn
            .prepare("SELECT event_kind FROM events ORDER BY id")
            .unwrap();
        let kept: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kept, ["at-cutoff", "jiff-new"]);
    }

    #[test]
    fn db_path_honors_data_dir_override_unless_empty() {
        // This is the only test in this binary that touches WAYPOINT_DATA_DIR
        // or calls dirs::data_dir() (via db_path()), so no other thread can
        // race this env mutation.
        let dir = tempfile::TempDir::new().unwrap();
        unsafe {
            std::env::set_var("WAYPOINT_DATA_DIR", dir.path());
        }
        let overridden = db_path();
        unsafe {
            std::env::set_var("WAYPOINT_DATA_DIR", "");
        }
        let empty_override = db_path();
        unsafe {
            std::env::remove_var("WAYPOINT_DATA_DIR");
        }

        assert_eq!(overridden.unwrap(), dir.path().join("ledger.db"));
        assert_eq!(
            empty_override.unwrap(),
            dirs::data_dir().unwrap().join("waypoint/ledger.db")
        );
    }

    #[test]
    fn record_and_query_events() {
        let conn = test_db();

        record_event_with(&conn, EventKind::MapHit, "/tmp/project", 150).unwrap();
        record_event_with(&conn, EventKind::MapMiss, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindHit, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindMiss, "/tmp/project", 0).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/project")).unwrap();

        assert_eq!(stats.total_events, 4);
        assert_eq!(stats.map_hits, 1);
        assert_eq!(stats.map_misses, 1);
        assert_eq!(stats.find_hits, 1);
        assert_eq!(stats.find_misses, 1);
        assert!((stats.map_hit_rate - 50.0).abs() < f64::EPSILON);
        assert!((stats.find_hit_rate - 50.0).abs() < f64::EPSILON);
        assert_eq!(stats.estimated_tokens_saved, 150);
    }

    #[test]
    fn find_ranked_counts_as_answered_in_find_rate() {
        let conn = test_db();
        record_event_with(&conn, EventKind::FindHit, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindRanked, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindMiss, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindMiss, "/tmp/project", 0).unwrap();

        let stats = gain_stats_with(&conn, None).unwrap();

        assert_eq!(stats.find_ranked, 1);
        assert!((stats.find_hit_rate - 50.0).abs() < f64::EPSILON);
        assert!(stats.to_string().contains("Find ranked:"));
    }

    #[test]
    fn find_possible_counts_as_attempted_not_answered() {
        let conn = test_db();
        record_event_with(&conn, EventKind::FindHit, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindRanked, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindPossible, "/tmp/project", 0).unwrap();
        record_event_with(&conn, EventKind::FindMiss, "/tmp/project", 0).unwrap();

        let stats = gain_stats_with(&conn, None).unwrap();

        assert_eq!(stats.find_possible, 1);
        assert!((stats.find_hit_rate - 50.0).abs() < f64::EPSILON);
        assert!(stats.to_string().contains("Find possible:"));
    }

    #[test]
    fn legacy_find_sibling_rows_count_as_misses() {
        let conn = test_db();
        record_event_with(&conn, EventKind::FindHit, "/tmp/project", 0).unwrap();
        conn.execute(
            "INSERT INTO events (timestamp, event_kind, project_path, token_impact)
             VALUES ('2026-10-26T00:00:00+00:00', 'find_sibling', '/tmp/project', 0)",
            [],
        )
        .unwrap();

        let stats = gain_stats_with(&conn, None).unwrap();

        assert_eq!(stats.find_misses, 1);
        assert!((stats.find_hit_rate - 50.0).abs() < f64::EPSILON);
        assert!(!stats.to_string().contains("Find sibling:"));
    }

    #[test]
    fn gain_stats_empty_db() {
        let conn = test_db();

        let stats = gain_stats_with(&conn, None).unwrap();

        assert_eq!(stats.total_events, 0);
        assert_eq!(stats.map_hits, 0);
        assert!((stats.map_hit_rate).abs() < f64::EPSILON);
        assert_eq!(stats.estimated_tokens_saved, 0);
        assert!(stats.daily.is_empty());
    }

    #[test]
    fn project_filter_isolates_events() {
        let conn = test_db();

        record_event_with(&conn, EventKind::MapHit, "/project-a", 100).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/project-b", 200).unwrap();

        let stats_a = gain_stats_with(&conn, Some("/project-a")).unwrap();
        let stats_b = gain_stats_with(&conn, Some("/project-b")).unwrap();
        let stats_all = gain_stats_with(&conn, None).unwrap();

        assert_eq!(stats_a.total_events, 1);
        assert_eq!(stats_a.estimated_tokens_saved, 100);
        assert_eq!(stats_b.total_events, 1);
        assert_eq!(stats_b.estimated_tokens_saved, 200);
        assert_eq!(stats_all.total_events, 2);
        assert_eq!(stats_all.estimated_tokens_saved, 300);
    }

    #[test]
    fn daily_breakdown_present() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 500).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.daily.len(), 1);
        assert_eq!(stats.daily[0].events, 2);
        assert_eq!(stats.daily[0].tokens_saved, 500);
    }

    #[test]
    fn daily_breakdown_excludes_first_edit_seconds() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 500).unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.daily.len(), 1);
        assert_eq!(stats.daily[0].events, 4);
        assert_eq!(stats.daily[0].tokens_saved, 500);
    }

    #[test]
    fn event_kind_as_str() {
        assert_eq!(EventKind::SessionStart.as_str(), "session_start");
        assert_eq!(EventKind::SubagentStart.as_str(), "subagent_start");
        assert_eq!(EventKind::MapHit.as_str(), "map_hit");
        assert_eq!(EventKind::MapMiss.as_str(), "map_miss");
        assert_eq!(EventKind::FindHit.as_str(), "find_hit");
        assert_eq!(EventKind::FindMiss.as_str(), "find_miss");
        assert_eq!(EventKind::FirstEdit.as_str(), "first_edit");
        assert_eq!(EventKind::FirstEditTurns.as_str(), "first_edit_turns");
        assert_eq!(EventKind::ArchHit.as_str(), "arch_hit");
        assert_eq!(EventKind::ArchMiss.as_str(), "arch_miss");
        assert_eq!(EventKind::CallersHit.as_str(), "callers_hit");
        assert_eq!(EventKind::CallersMiss.as_str(), "callers_miss");
        assert_eq!(EventKind::ImpactRun.as_str(), "impact_run");
    }

    #[test]
    fn first_edit_tracking() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 100).unwrap();
        record_event_with(&conn, EventKind::FirstEdit, "/tmp/p", 45).unwrap();
        record_event_with(&conn, EventKind::FirstEditTurns, "/tmp/p", 1).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.first_edit_count, 1);
        assert!((stats.avg_first_edit_secs - 45.0).abs() < f64::EPSILON);
        assert!((stats.avg_first_edit_turns - 1.0).abs() < f64::EPSILON);
        // first_edit/first_edit_turns token_impact must not pollute tokens saved
        assert_eq!(stats.estimated_tokens_saved, 100);
    }

    #[test]
    fn first_edit_avg_across_sessions() {
        let conn = test_db();

        // Session 1: first edit at 30s
        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::FirstEdit, "/tmp/p", 30).unwrap();

        // Session 2: first edit at 60s
        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::FirstEdit, "/tmp/p", 60).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.first_edit_count, 2);
        assert!((stats.avg_first_edit_secs - 45.0).abs() < f64::EPSILON);
    }

    #[test]
    fn first_edit_helper_is_idempotent_within_session() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.first_edit_count, 2);
        assert!(stats.avg_first_edit_secs >= 0.0);
    }

    #[test]
    fn first_edit_is_session_global_not_per_project() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/a", 0).unwrap();
        // First edit in project A — recorded
        record_first_edit_if_needed_with(&conn, "/tmp/a").unwrap();
        // First edit in project B — should be a no-op (session already has a first edit)
        record_first_edit_if_needed_with(&conn, "/tmp/b").unwrap();

        let stats_all = gain_stats_with(&conn, None).unwrap();
        assert_eq!(stats_all.first_edit_count, 1);

        let stats_a = gain_stats_with(&conn, Some("/tmp/a")).unwrap();
        assert_eq!(stats_a.first_edit_count, 1);

        let stats_b = gain_stats_with(&conn, Some("/tmp/b")).unwrap();
        assert_eq!(stats_b.first_edit_count, 0);
    }

    #[test]
    fn first_edit_records_turn_count() {
        let conn = test_db();

        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        // Simulate 3 hook invocations before first edit
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 100).unwrap();
        record_event_with(&conn, EventKind::FindHit, "/tmp/p", 50).unwrap();

        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();
        assert_eq!(stats.first_edit_count, 1);
        assert!((stats.avg_first_edit_turns - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn first_edit_turns_avg_across_sessions() {
        let conn = test_db();

        // Session 1: 2 turns before first edit
        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 100).unwrap();
        record_event_with(&conn, EventKind::MapMiss, "/tmp/p", 0).unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        // Session 2: 4 turns before first edit
        record_event_with(&conn, EventKind::SessionStart, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 100).unwrap();
        record_event_with(&conn, EventKind::FindHit, "/tmp/p", 50).unwrap();
        record_event_with(&conn, EventKind::MapHit, "/tmp/p", 100).unwrap();
        record_first_edit_if_needed_with(&conn, "/tmp/p").unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();
        assert_eq!(stats.first_edit_count, 2);
        // avg turns = (2 + 3) / 2 = 2.5
        assert!((stats.avg_first_edit_turns - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn arch_hit_miss_tracking() {
        let conn = test_db();

        record_event_with(&conn, EventKind::ArchHit, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::ArchHit, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::ArchMiss, "/tmp/p", 0).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.arch_hits, 2);
        assert_eq!(stats.arch_misses, 1);
        assert!((stats.arch_hit_rate - 66.666_666_666_666_66).abs() < 0.01);
        // Arch events must not pollute token savings
        assert_eq!(stats.estimated_tokens_saved, 0);
    }

    #[test]
    fn ask_hit_miss_tracking() {
        let conn = test_db();

        record_event_with(&conn, EventKind::AskHit, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::AskHit, "/tmp/p", 0).unwrap();
        record_event_with(&conn, EventKind::AskMiss, "/tmp/p", 0).unwrap();

        let stats = gain_stats_with(&conn, Some("/tmp/p")).unwrap();

        assert_eq!(stats.ask_hits, 2);
        assert_eq!(stats.ask_misses, 1);
        assert!((stats.ask_hit_rate - 66.666_666_666_666_66).abs() < 0.01);
        // Ask events must not pollute token savings
        assert_eq!(stats.estimated_tokens_saved, 0);
    }

    #[test]
    fn format_tokens_millions() {
        assert_eq!(format_tokens(1_500_000), "1.5M");
        assert_eq!(format_tokens(1_000_000), "1.0M");
        assert_eq!(format_tokens(42_300_000), "42.3M");
    }

    #[test]
    fn format_tokens_thousands() {
        assert_eq!(format_tokens(250_000), "250.0K");
        assert_eq!(format_tokens(1_000), "1.0K");
        assert_eq!(format_tokens(999_999), "1.0M");
    }

    #[test]
    fn format_tokens_small() {
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(1), "1");
    }

    #[test]
    fn bar_full_half_empty() {
        assert_eq!(bar(1.0, 10), "██████████");
        assert_eq!(bar(0.0, 10), "░░░░░░░░░░");
        assert_eq!(bar(0.5, 10), "█████░░░░░");
    }

    #[test]
    fn bar_clamps_out_of_range() {
        assert_eq!(bar(1.5, 10), "██████████");
        assert_eq!(bar(-0.5, 10), "░░░░░░░░░░");
    }

    #[test]
    fn rate_color_thresholds() {
        assert_eq!(rate_color(80.0), Color::Green);
        assert_eq!(rate_color(75.0), Color::Green);
        assert_eq!(rate_color(60.0), Color::Yellow);
        assert_eq!(rate_color(50.0), Color::Yellow);
        assert_eq!(rate_color(25.0), Color::Red);
        assert_eq!(rate_color(0.0), Color::Red);
    }

    #[test]
    fn summary_line_format() {
        let stats = GainStats {
            total_events: 100,
            map_hits: 75,
            map_misses: 25,
            find_hits: 0,
            find_misses: 0,
            find_ranked: 0,
            find_possible: 0,
            find_hit_rate: 0.0,
            first_edit_count: 0,
            avg_first_edit_secs: 0.0,
            first_edit_turns_count: 0,
            avg_first_edit_turns: 0.0,
            ask_hits: 0,
            ask_misses: 0,
            ask_hit_rate: 0.0,
            arch_hits: 0,
            arch_misses: 0,
            arch_hit_rate: 0.0,
            map_hit_rate: 75.0,
            estimated_tokens_saved: 500_000,
            daily: vec![],
        };
        let line = stats.summary_line();
        assert!(line.contains("100 events"));
        assert!(line.contains("75.0% hit rate"));
        assert!(line.contains("500.0K tokens saved"));
    }

    #[test]
    fn display_includes_all_sections() {
        let stats = GainStats {
            total_events: 452,
            map_hits: 325,
            map_misses: 101,
            find_hits: 0,
            find_misses: 0,
            find_ranked: 0,
            find_possible: 0,
            find_hit_rate: 0.0,
            first_edit_count: 0,
            avg_first_edit_secs: 0.0,
            first_edit_turns_count: 0,
            avg_first_edit_turns: 0.0,
            ask_hits: 0,
            ask_misses: 0,
            ask_hit_rate: 0.0,
            arch_hits: 0,
            arch_misses: 0,
            arch_hit_rate: 0.0,
            map_hit_rate: 76.3,
            estimated_tokens_saved: 1_025_558,
            daily: vec![DayStats {
                date: "2026-03-21".into(),
                events: 452,
                tokens_saved: 1_025_558,
            }],
        };
        let output = format!("{stats}");

        assert!(output.contains("Total events:"));
        assert!(output.contains("452"));
        assert!(output.contains("Map hits:"));
        assert!(output.contains("325"));
        assert!(output.contains("Tokens saved:"));
        assert!(output.contains("1.0M"));
        assert!(output.contains("76.3%"));
        assert!(output.contains("Daily Breakdown"));
        assert!(output.contains("2026-03-21"));
        assert!(output.contains("█"));
    }

    #[test]
    fn display_no_daily_omits_table() {
        let stats = GainStats {
            total_events: 10,
            map_hits: 8,
            map_misses: 2,
            find_hits: 0,
            find_misses: 0,
            find_ranked: 0,
            find_possible: 0,
            find_hit_rate: 0.0,
            first_edit_count: 0,
            avg_first_edit_secs: 0.0,
            first_edit_turns_count: 0,
            avg_first_edit_turns: 0.0,
            ask_hits: 0,
            ask_misses: 0,
            ask_hit_rate: 0.0,
            arch_hits: 0,
            arch_misses: 0,
            arch_hit_rate: 0.0,
            map_hit_rate: 80.0,
            estimated_tokens_saved: 5_000,
            daily: vec![],
        };
        let output = format!("{stats}");

        assert!(output.contains("Total events:"));
        assert!(!output.contains("Daily Breakdown"));
    }

    #[test]
    fn display_uses_first_edit_samples_label() {
        let stats = GainStats {
            total_events: 12,
            map_hits: 8,
            map_misses: 2,
            find_hits: 0,
            find_misses: 0,
            find_ranked: 0,
            find_possible: 0,
            find_hit_rate: 0.0,
            first_edit_count: 3,
            avg_first_edit_secs: 42.0,
            first_edit_turns_count: 3,
            avg_first_edit_turns: 2.5,
            ask_hits: 0,
            ask_misses: 0,
            ask_hit_rate: 0.0,
            arch_hits: 0,
            arch_misses: 0,
            arch_hit_rate: 0.0,
            map_hit_rate: 80.0,
            estimated_tokens_saved: 5_000,
            daily: vec![],
        };
        let output = format!("{stats}");

        assert!(output.contains("(3 samples)"));
        assert!(output.contains("2.5 turns"));
        assert!(!output.contains("sessions"));
    }
}
