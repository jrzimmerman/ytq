use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use crate::models::{Action, Event, Video, VideoMeta};
use crate::selection::Selection;
use crate::{store, youtube_api};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusqlite::{
    Connection, OptionalExtension, ToSql, Transaction, TransactionBehavior,
    functions::FunctionFlags, params,
};

pub enum SelectionOrder {
    Queue,
    Stack,
    Random,
}

impl SelectionOrder {
    fn sql(&self) -> &'static str {
        match self {
            Self::Queue => "q.position ASC",
            Self::Stack => "q.position DESC",
            Self::Random => "RANDOM()",
        }
    }
}

// Literal substring matching: %, _ and quotes are data, not SQL patterns.
// `unknown` is reserved on add, so COALESCE(vs.source, 'unknown') matches
// unlabeled rows without colliding with any recorded source name.
const SELECTION_WHERE: &str = "
    (:target IS NULL OR q.id = :target)
    AND (:query IS NULL OR instr(ytq_lower(q.id), :query) > 0
         OR (m.unavailable = 0 AND (
             instr(ytq_lower(m.title), :query) > 0
             OR instr(ytq_lower(m.channel), :query) > 0)))
    AND (:category IS NULL OR (m.unavailable = 0 AND m.category_id = :category))
    AND (:channel IS NULL OR (m.unavailable = 0 AND instr(ytq_lower(m.channel), :channel) > 0))
    AND (:duration IS NULL OR (m.unavailable = 0 AND m.duration_seconds > 0
         AND m.duration_seconds <= :duration))
    AND (:min_duration IS NULL OR (m.unavailable = 0
         AND m.duration_seconds >= :min_duration))
    AND (:sources IS NULL
         OR COALESCE(vs.source, 'unknown') IN (SELECT value FROM json_each(:sources)))
";

const RECENT_OPENING: &str = "q.opening_at > unixepoch() - 60";

/// Binds `SELECTION_WHERE`. Every statement using it binds through here, so a
/// filter cannot be wired up on one command and missed on another.
fn selection_params<'a>(
    selection: &'a Selection,
    target: &'a Option<&'a str>,
) -> Vec<(&'static str, &'a dyn ToSql)> {
    vec![
        (":target", target),
        (":query", &selection.query),
        (":category", &selection.category_id),
        (":channel", &selection.channel),
        (":duration", &selection.max_duration),
        (":min_duration", &selection.min_duration),
        (":sources", &selection.sources),
    ]
}

// journal_mode = WAL cannot change inside a transaction, so connection pragmas
// run before the migration transaction begins.
const CONNECTION_PRAGMAS_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
"#;

// Shipped steps are append-only: never edit an existing step; add a new
// numbered step so existing databases migrate cleanly.
const MIGRATIONS: &[(i32, &str)] = &[
    (
        1,
        r#"
CREATE TABLE IF NOT EXISTS queue (
    id          TEXT PRIMARY KEY,
    url         TEXT NOT NULL,
    added_at    TEXT NOT NULL,
    position    INTEGER NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS idx_queue_position ON queue(position);

CREATE TABLE IF NOT EXISTS metadata (
    id                TEXT PRIMARY KEY,
    title             TEXT NOT NULL,
    channel           TEXT NOT NULL,
    channel_id        TEXT NOT NULL,
    duration          TEXT NOT NULL,
    duration_seconds  INTEGER NOT NULL CHECK (duration_seconds >= 0),
    published_at      TEXT NOT NULL,
    category_id       TEXT NOT NULL,
    tags              TEXT NOT NULL DEFAULT '[]',
    fetched_at        TEXT NOT NULL,
    unavailable       INTEGER NOT NULL DEFAULT 0 CHECK (unavailable IN (0, 1)),
    CHECK (json_valid(tags))
);
CREATE INDEX IF NOT EXISTS idx_metadata_channel ON metadata(channel);
CREATE INDEX IF NOT EXISTS idx_metadata_category ON metadata(category_id);
-- Zero-duration rows are few among tens of thousands; this keeps the repair
-- on every open from scanning the whole table.
CREATE INDEX IF NOT EXISTS idx_metadata_zero_duration ON metadata(fetched_at)
    WHERE duration_seconds = 0 AND unavailable = 0;
"#,
    ),
    (
        2,
        r#"
CREATE TABLE IF NOT EXISTS video_source (
    id          TEXT PRIMARY KEY,
    source      TEXT NOT NULL,
    recorded_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_video_source_source ON video_source(source);
"#,
    ),
    (
        3,
        r#"
CREATE TABLE history (
    seq INTEGER PRIMARY KEY,
    timestamp TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('Queued','Watched','Skipped')),
    video_id TEXT NOT NULL,
    time_in_queue_sec INTEGER
);
ALTER TABLE queue ADD COLUMN opening_at INTEGER;
"#,
    ),
];

const CURRENT_SCHEMA_VERSION: i32 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// One video's source as read from an import line.
pub struct SourceLabel {
    pub source: String,
    pub recorded_at: Timestamp,
}

/// Per-video counts from [`Db::import_sources`].
pub struct SourceImportOutcome {
    pub labeled: usize,
    pub kept: usize,
}

/// Wrapper around a SQLite connection holding the ytq library.
pub struct Db {
    conn: Connection,
}

pub struct OpeningVideo {
    pub video: Video,
    opening_at: i64,
    // Legacy timestamps can parse successfully without round-tripping to the same SQL text.
    stored_added_at: String,
}

impl Db {
    /// Opens the database at `path` and initializes its schema if needed.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database: {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .context("failed to configure database busy timeout")?;
        let mut db = Self { conn };
        db.init_schema(Some(&path.with_file_name("history")))?;
        Ok(db)
    }

    /// Opens an in-memory database with schema initialized. Used in tests.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Self { conn };
        db.init_schema(None)?;
        Ok(db)
    }

    fn init_schema(&mut self, legacy_history: Option<&Path>) -> Result<()> {
        self.conn.create_scalar_function(
            "ytq_lower",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|s| s.to_lowercase())),
        )?;
        self.conn
            .execute_batch(CONNECTION_PRAGMAS_SQL)
            .context("failed to configure database pragmas")?;

        let current = self.schema_version()?;
        if current > CURRENT_SCHEMA_VERSION {
            bail!(
                "database schema version {current} is newer than this ytq supports ({CURRENT_SCHEMA_VERSION}); install a newer ytq"
            );
        }
        if current < CURRENT_SCHEMA_VERSION {
            // BEGIN IMMEDIATE serializes concurrent first opens (for example,
            // parallel ytq add calls) so each migration step runs once.
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .context("failed to begin schema migration transaction")?;
            let locked_version: i32 = tx
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .context("failed to read database schema version")?;

            if locked_version > CURRENT_SCHEMA_VERSION {
                bail!(
                    "database schema version {locked_version} is newer than this ytq supports ({CURRENT_SCHEMA_VERSION}); install a newer ytq"
                );
            }
            if locked_version < CURRENT_SCHEMA_VERSION {
                for &(version, sql) in MIGRATIONS {
                    if version > locked_version {
                        tx.execute_batch(sql).with_context(|| {
                            format!("failed to apply database schema step {version}")
                        })?;
                        if version == 3
                            && let Some(dir) = legacy_history
                        {
                            import_history(&tx, dir)?;
                        }
                    }
                }
                tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
                    .context("failed to update database schema version")?;
            }

            tx.commit()
                .context("failed to commit database schema migration")?;
        }

        self.repair_zero_durations()
            .context("failed to repair stored video durations")?;
        Ok(())
    }

    /// Recomputes `duration_seconds` for rows stored as 0 whose raw duration
    /// text now parses to more than 0. Versions before day support stored
    /// day-long durations such as P1DT7H7M30S as 0; the raw text was kept, so
    /// this needs no network and is a no-op once every row is corrected.
    fn repair_zero_durations(&self) -> Result<()> {
        let repairs: Vec<(String, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, duration FROM metadata \
                 WHERE duration_seconds = 0 AND unavailable = 0",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut repairs = Vec::new();
            for row in rows {
                let (id, duration) = row?;
                if let Some(seconds) = youtube_api::parse_iso8601_duration(&duration)
                    && seconds > 0
                {
                    repairs.push((id, duration_to_sql(seconds)?));
                }
            }
            repairs
        };
        if repairs.is_empty() {
            return Ok(());
        }

        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE metadata SET duration_seconds = ?2 \
                 WHERE id = ?1 AND duration_seconds = 0",
            )?;
            for (id, seconds) in &repairs {
                stmt.execute(params![id, seconds])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i32> {
        self.conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("failed to read database schema version")
    }

    // ---------------------------------------------------------------
    // Queue operations
    // ---------------------------------------------------------------

    /// Returns true if the video was inserted (false if a row with the same id
    /// already existed).
    #[cfg(test)]
    pub fn add_video(&self, video: &Video) -> Result<bool> {
        self.add_video_with_source(video, None)
    }

    pub fn add_video_with_source(&self, video: &Video, source: Option<&str>) -> Result<bool> {
        let tx = self.queue_transaction()?;
        let queued = tx.execute(
            "INSERT INTO queue (id, url, added_at, position)
             VALUES (?1, ?2, ?3, COALESCE((SELECT MAX(position) FROM queue), 0) + 1)
             ON CONFLICT(id) DO NOTHING",
            params![video.id, video.url, video.added_at],
        )? > 0;
        if queued {
            if let Some(source) = source {
                tx.execute(
                    "INSERT INTO video_source (id, source, recorded_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(id) DO NOTHING",
                    params![video.id, source, video.added_at],
                )?;
            }
            insert_event(&tx, video.added_at, Action::Queued, &video.id, None)?;
        }
        tx.commit().context("failed to commit queue addition")?;
        Ok(queued)
    }

    fn queue_transaction(&self) -> Result<Transaction<'_>> {
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("failed to begin queue transaction")
    }

    /// Records each video's source in one transaction, replacing a recorded
    /// source only when the imported time is strictly earlier.
    pub fn import_sources(
        &self,
        labels: &HashMap<String, SourceLabel>,
    ) -> Result<SourceImportOutcome> {
        // The import reads before it writes. A deferred transaction would fail
        // at once, ignoring the busy timeout, if another ytq committed between.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("failed to begin source import transaction")?;
        let mut outcome = SourceImportOutcome {
            labeled: 0,
            kept: 0,
        };
        {
            let mut select = tx.prepare("SELECT recorded_at FROM video_source WHERE id = ?1")?;
            let mut upsert = tx.prepare(
                "INSERT INTO video_source (id, source, recorded_at) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(id) DO UPDATE SET \
                    source = excluded.source, \
                    recorded_at = excluded.recorded_at",
            )?;
            for (id, label) in labels {
                // Compared as timestamps, not in SQL: stored text has a variable
                // number of fractional digits, so "05.5Z" sorts before "05Z".
                let recorded_at: Option<Timestamp> =
                    select.query_row(params![id], |row| row.get(0)).optional()?;
                if recorded_at.is_some_and(|recorded_at| recorded_at <= label.recorded_at) {
                    outcome.kept += 1;
                    continue;
                }
                upsert.execute(params![id, label.source, label.recorded_at])?;
                outcome.labeled += 1;
            }
        }
        tx.commit().context("failed to commit source import")?;
        Ok(outcome)
    }

    /// Returns all distinct recorded source names, sorted alphabetically.
    pub fn recorded_sources(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT source FROM video_source ORDER BY source ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Returns the recorded source of every labeled video, keyed by video ID.
    pub fn video_sources(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self.conn.prepare("SELECT id, source FROM video_source")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(Into::into)
    }

    #[cfg(test)]
    pub fn video_source(&self, id: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT source FROM video_source WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Returns the queued video with the given id, if present.
    pub fn get_video(&self, id: &str) -> Result<Option<Video>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, url, added_at FROM queue WHERE id = ?1")?;
        let video = stmt
            .query_row(params![id], |row| {
                Ok(Video {
                    id: row.get(0)?,
                    url: row.get(1)?,
                    added_at: row.get(2)?,
                })
            })
            .optional()?;
        Ok(video)
    }

    /// Removing a queue entry does not remove its earliest recorded source.
    pub fn remove_video(&self, id: &str) -> Result<bool> {
        let tx = self.queue_transaction()?;
        let removed = tx.execute("DELETE FROM queue WHERE id = ?1", [id])? == 1;
        if removed {
            insert_event(&tx, Timestamp::now(), Action::Skipped, id, None)?;
        }
        tx.commit().context("failed to commit queue removal")?;
        Ok(removed)
    }

    pub fn clear_opening(&self, opened: &OpeningVideo) -> Result<()> {
        self.conn.execute(
            "UPDATE queue SET opening_at = NULL WHERE id = ?1 AND added_at = ?2 AND opening_at = ?3",
            params![opened.video.id, opened.stored_added_at, opened.opening_at],
        )?;
        Ok(())
    }

    pub fn record_open(&self, opened: &OpeningVideo, timestamp: Timestamp) -> Result<()> {
        let tx = self.queue_transaction()?;
        let video = &opened.video;
        // The original row may have been removed and re-added while the launcher ran.
        let removed = tx.execute(
            "DELETE FROM queue WHERE id = ?1 AND added_at = ?2",
            params![video.id, opened.stored_added_at],
        )?;
        if removed != 1 {
            bail!(
                "opened video '{}' no longer matches the queue entry",
                video.id
            );
        }
        let seconds = timestamp.duration_since(video.added_at).as_secs().max(0);
        insert_event(&tx, timestamp, Action::Watched, &video.id, Some(seconds))?;
        tx.commit().context("failed to commit opened video")?;
        Ok(())
    }

    /// Read-only selection of matching videos in the given order. Every command
    /// that displays videos goes through here, so filters behave the same on each.
    pub fn select_videos(
        &self,
        selection: &Selection,
        order: SelectionOrder,
        limit: Option<usize>,
    ) -> Result<Vec<Video>> {
        // A count beyond SQLite's integer range cannot cap anything, so it is
        // the same as no limit (-1).
        let limit = limit.map_or(-1, |n| i64::try_from(n).unwrap_or(-1));
        let sql = format!(
            "SELECT q.id, q.url, q.added_at FROM queue q
             LEFT JOIN metadata m ON m.id = q.id
             LEFT JOIN video_source vs ON vs.id = q.id
             WHERE {SELECTION_WHERE} ORDER BY {} LIMIT :limit",
            order.sql()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut params = selection_params(selection, &None);
        params.push((":limit", &limit));
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok(Video {
                id: row.get(0)?,
                url: row.get(1)?,
                added_at: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// A single write prevents two automatic selections from claiming the same row.
    pub fn claim_matching(
        &self,
        selection: &Selection,
        order: SelectionOrder,
        target: Option<&str>,
    ) -> Result<Option<OpeningVideo>> {
        let sql = format!(
            "UPDATE queue SET opening_at = unixepoch() WHERE id = (
                SELECT q.id FROM queue q
                LEFT JOIN metadata m ON m.id = q.id
                LEFT JOIN video_source vs ON vs.id = q.id
                WHERE (:target IS NOT NULL OR q.opening_at IS NULL OR NOT ({RECENT_OPENING}))
                    AND {SELECTION_WHERE} ORDER BY {} LIMIT 1
             ) RETURNING id, url, added_at, opening_at",
            order.sql()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(selection_params(selection, &target).as_slice())?;
        let opened = rows
            .next()?
            .map(|row| -> rusqlite::Result<_> {
                Ok(OpeningVideo {
                    video: Video {
                        id: row.get(0)?,
                        url: row.get(1)?,
                        added_at: row.get(2)?,
                    },
                    opening_at: row.get(3)?,
                    stored_added_at: row.get(2)?,
                })
            })
            .transpose()?;
        // Step through SQLITE_DONE to surface a commit failure before opening the URL.
        rows.next()?;
        Ok(opened)
    }

    pub fn matching_opening_id(&self, selection: &Selection) -> Result<Option<String>> {
        let sql = format!(
            "SELECT q.id FROM queue q
             LEFT JOIN metadata m ON m.id = q.id
             LEFT JOIN video_source vs ON vs.id = q.id
             WHERE {RECENT_OPENING} AND {SELECTION_WHERE}
             ORDER BY q.position LIMIT 1"
        );
        self.conn
            .query_row(&sql, selection_params(selection, &None).as_slice(), |row| {
                row.get(0)
            })
            .optional()
            .context("failed to look up videos being opened")
    }

    pub fn load_history(&self) -> Result<Vec<Event>> {
        let mut stmt = self.conn.prepare(
            "SELECT timestamp, action, video_id, time_in_queue_sec FROM history ORDER BY seq",
        )?;
        let mut rows = stmt.query([])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            let action: String = row.get(1)?;
            events.push(Event {
                timestamp: row.get(0).context("invalid stored history timestamp")?,
                action: match action.as_str() {
                    "Queued" => Action::Queued,
                    "Watched" => Action::Watched,
                    "Skipped" => Action::Skipped,
                    _ => bail!("invalid stored history action '{action}'"),
                },
                video_id: row.get(2)?,
                time_in_queue_sec: row.get(3)?,
            });
        }
        // Fractional seconds are variable-width text; preserve insertion order on ties.
        events.sort_by_key(|event| event.timestamp);
        Ok(events)
    }

    pub fn history_len(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .context("failed to count history events")?;
        usize::try_from(n).context("history count is outside the supported range")
    }

    /// Returns just the IDs of all videos in the queue (FIFO order).
    pub fn queue_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM queue ORDER BY position ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Total queue length.
    pub fn queue_len(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0))?;
        usize::try_from(n).context("queue count is outside the supported range")
    }

    // ---------------------------------------------------------------
    // Metadata operations
    // ---------------------------------------------------------------

    /// Upserts a batch of metadata entries inside a single transaction.
    pub fn upsert_metadata_batch(&self, items: &[VideoMeta]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds, \
                 published_at, category_id, tags, fetched_at, unavailable) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                 ON CONFLICT(id) DO UPDATE SET \
                    title = excluded.title, \
                    channel = excluded.channel, \
                    channel_id = excluded.channel_id, \
                    duration = excluded.duration, \
                    duration_seconds = excluded.duration_seconds, \
                    published_at = excluded.published_at, \
                    category_id = excluded.category_id, \
                    tags = excluded.tags, \
                    fetched_at = excluded.fetched_at, \
                    unavailable = excluded.unavailable",
            )?;
            for m in items {
                let tags_json = serde_json::to_string(&m.tags)?;
                let duration_seconds = duration_to_sql(m.duration_seconds)?;
                stmt.execute(params![
                    m.id,
                    m.title,
                    m.channel,
                    m.channel_id,
                    m.duration,
                    duration_seconds,
                    m.published_at,
                    m.category_id,
                    tags_json,
                    m.fetched_at,
                    m.unavailable as i64,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads all metadata entries into a HashMap keyed by video id.
    pub fn load_all_metadata(&self) -> Result<HashMap<String, VideoMeta>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, channel, channel_id, duration, duration_seconds, \
             published_at, category_id, tags, fetched_at, unavailable FROM metadata",
        )?;
        let rows = stmt.query_map([], row_to_meta)?;
        let mut out = HashMap::new();
        for r in rows {
            let m = r?;
            out.insert(m.id.clone(), m);
        }
        Ok(out)
    }

    /// Load only the metadata needed for a displayed page, not the full library.
    pub fn load_metadata_for(&self, videos: &[Video]) -> Result<HashMap<String, VideoMeta>> {
        let ids = serde_json::to_string(&videos.iter().map(|v| &v.id).collect::<Vec<_>>())?;
        let mut stmt = self.conn.prepare(
            "SELECT id, title, channel, channel_id, duration, duration_seconds,
             published_at, category_id, tags, fetched_at, unavailable FROM metadata
             WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map([ids], row_to_meta)?;
        rows.map(|row| row.map(|meta| (meta.id.clone(), meta)))
            .collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(Into::into)
    }

    /// Total metadata row count.
    pub fn metadata_len(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM metadata", [], |r| r.get(0))?;
        usize::try_from(n).context("metadata count is outside the supported range")
    }
}

// ---------------------------------------------------------------
// Row mappers
// ---------------------------------------------------------------

fn duration_to_sql(duration_seconds: u64) -> Result<i64> {
    i64::try_from(duration_seconds).context("video duration is too large to store")
}

fn row_to_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<VideoMeta> {
    let tags_json: String = row.get(8)?;
    let tags: Vec<String> = serde_json::from_str(&tags_json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let duration_seconds: i64 = row.get(5)?;
    let duration_seconds = u64::try_from(duration_seconds).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;
    let unavailable: i64 = row.get(10)?;
    Ok(VideoMeta {
        id: row.get(0)?,
        title: row.get(1)?,
        channel: row.get(2)?,
        channel_id: row.get(3)?,
        duration: row.get(4)?,
        duration_seconds,
        published_at: row.get::<_, Timestamp>(6)?,
        category_id: row.get(7)?,
        tags,
        fetched_at: row.get::<_, Timestamp>(9)?,
        unavailable: unavailable != 0,
    })
}

fn insert_event(
    conn: &Connection,
    timestamp: Timestamp,
    action: Action,
    video_id: &str,
    time_in_queue_sec: Option<i64>,
) -> Result<()> {
    let action = match action {
        Action::Queued => "Queued",
        Action::Watched => "Watched",
        Action::Skipped => "Skipped",
    };
    let inserted = conn.prepare_cached(
        "INSERT INTO history (timestamp, action, video_id, time_in_queue_sec) VALUES (?1, ?2, ?3, ?4)",
    )?.execute(params![timestamp, action, video_id, time_in_queue_sec])
        .context("failed to insert history event")?;
    if inserted != 1 {
        bail!("history event was not inserted");
    }
    Ok(())
}

fn import_history(tx: &Transaction<'_>, dir: &Path) -> Result<()> {
    let events = store::read_legacy_history(dir)?;
    for event in &events {
        insert_event(
            tx,
            event.timestamp,
            event.action,
            &event.video_id,
            event.time_in_queue_sec,
        )?;
    }
    let stored: i64 = tx.query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))?;
    if usize::try_from(stored)? != events.len() {
        bail!("imported {stored} of {} history events", events.len());
    }
    Ok(())
}

// ---------------------------------------------------------------
// Tests
// ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn claim_and_record(
        db: &Db,
        selection: &Selection,
        order: SelectionOrder,
        target: Option<&str>,
    ) -> Result<Option<OpeningVideo>> {
        let opened = db.claim_matching(selection, order, target)?;
        if let Some(opened) = &opened {
            db.record_open(opened, Timestamp::now())?;
        }
        Ok(opened)
    }

    static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

    fn temp_db_dir() -> std::path::PathBuf {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ytq-db-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn sample_video(id: &str) -> Video {
        Video {
            id: id.to_string(),
            url: format!("https://www.youtube.com/watch?v={id}"),
            added_at: Timestamp::now(),
        }
    }

    fn sample_meta(id: &str, channel: &str) -> VideoMeta {
        VideoMeta {
            id: id.to_string(),
            title: format!("title-{id}"),
            channel: channel.to_string(),
            channel_id: "UCxxx".to_string(),
            duration: "PT1M".to_string(),
            duration_seconds: 60,
            published_at: Timestamp::now(),
            category_id: "10".to_string(),
            tags: vec!["a".to_string(), "b".to_string()],
            fetched_at: Timestamp::now(),
            unavailable: false,
        }
    }

    #[test]
    fn constrained_selection_preserves_nonmatches_and_queue_order() {
        for order in [
            SelectionOrder::Queue,
            SelectionOrder::Stack,
            SelectionOrder::Random,
        ] {
            let db = Db::open_in_memory().unwrap();
            for id in [
                "missing0001",
                "long0000001",
                "match000001",
                "other000001",
                "match000002",
                "zero0000001",
                "gone0000001",
            ] {
                db.add_video(&sample_video(id)).unwrap();
                if id != "missing0001" {
                    let mut meta = sample_meta(id, "Tech Channel");
                    meta.category_id = if id == "other000001" { "10" } else { "28" }.into();
                    meta.duration_seconds = match id {
                        "long0000001" => 1801,
                        "zero0000001" => 0,
                        _ => 1800,
                    };
                    meta.unavailable = id == "gone0000001";
                    db.upsert_metadata_batch(&[meta]).unwrap();
                }
            }
            let selection = Selection {
                category_id: Some("28".into()),
                channel: Some("tech".into()),
                max_duration: Some(1800),
                ..Selection::default()
            };
            assert!(
                claim_and_record(&db, &selection, SelectionOrder::Queue, Some("long0000001"))
                    .unwrap()
                    .is_none()
            );
            let expected = match order {
                SelectionOrder::Queue => Some("match000001"),
                SelectionOrder::Stack => Some("match000002"),
                SelectionOrder::Random => None,
            };
            let removed = claim_and_record(&db, &selection, order, None)
                .unwrap()
                .unwrap();
            if let Some(expected) = expected {
                assert_eq!(removed.video.id, expected);
            }
            assert!(["match000001", "match000002"].contains(&removed.video.id.as_str()));
            let remaining = claim_and_record(&db, &selection, SelectionOrder::Random, None)
                .unwrap()
                .unwrap();
            assert_ne!(remaining.video.id, removed.video.id);
            assert!(
                claim_and_record(&db, &selection, SelectionOrder::Queue, None)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                db.select_videos(&Selection::default(), SelectionOrder::Queue, None)
                    .unwrap()
                    .iter()
                    .map(|v| v.id.as_str())
                    .collect::<Vec<_>>(),
                [
                    "missing0001",
                    "long0000001",
                    "other000001",
                    "zero0000001",
                    "gone0000001"
                ]
            );
        }
    }

    #[test]
    fn duration_floor_is_inclusive_and_excludes_unknown_durations() {
        let db = Db::open_in_memory().unwrap();
        for (id, seconds) in [
            ("missing0001", None),
            ("zero0000001", Some(0)),
            ("short000001", Some(599)),
            ("exact000001", Some(600)),
            ("gone0000001", Some(900)),
        ] {
            db.add_video(&sample_video(id)).unwrap();
            if let Some(seconds) = seconds {
                let mut meta = sample_meta(id, "Chan");
                meta.duration_seconds = seconds;
                meta.unavailable = id == "gone0000001";
                db.upsert_metadata_batch(&[meta]).unwrap();
            }
        }
        let selection = Selection {
            min_duration: Some(600),
            ..Selection::default()
        };
        let ids: Vec<String> = db
            .select_videos(&selection, SelectionOrder::Queue, None)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, ["exact000001"]);

        let removed = claim_and_record(&db, &selection, SelectionOrder::Random, None)
            .unwrap()
            .unwrap();
        assert_eq!(removed.video.id, "exact000001");
        assert_eq!(db.queue_len().unwrap(), 4);
    }

    #[test]
    fn search_matches_literal_unicode_text_and_ids_without_metadata() {
        let db = Db::open_in_memory().unwrap();
        db.add_video(&sample_video("abcdefghij1")).unwrap();
        db.add_video(&sample_video("abcdefghij2")).unwrap();
        let mut meta = sample_meta("abcdefghij1", "ÉCOLE Tech");
        meta.title = "Rust: 100%_safe's guide".into();
        db.upsert_metadata_batch(&[meta]).unwrap();
        for query in ["école", "rust", "%_safe's", "abcdefghij2"] {
            let selection = Selection {
                query: Some(query.into()),
                ..Selection::default()
            };
            let matches = db
                .select_videos(&selection, SelectionOrder::Queue, None)
                .unwrap();
            assert_eq!(matches.len(), 1, "{query}");
        }
        assert_eq!(
            db.select_videos(&Selection::default(), SelectionOrder::Stack, Some(1))
                .unwrap()[0]
                .id,
            "abcdefghij2"
        );
        assert_eq!(db.queue_len().unwrap(), 2);
    }

    #[test]
    fn open_file_initializes_schema() {
        let dir = temp_db_dir();
        let path = dir.join("ytq.db");
        let db = Db::open(&path).unwrap();

        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(db.queue_len().unwrap(), 0);
        assert_eq!(db.metadata_len().unwrap(), 0);

        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_in_memory_stamps_current_schema_version() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    }

    #[test]
    fn open_upgrades_v0_database_and_reopen_skips_completed_steps() {
        let dir = temp_db_dir();
        let path = dir.join("ytq.db");

        {
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                r#"
                CREATE TABLE queue (
                    id          TEXT PRIMARY KEY,
                    url         TEXT NOT NULL,
                    added_at    TEXT NOT NULL,
                    position    INTEGER NOT NULL UNIQUE
                );
                CREATE INDEX idx_queue_position ON queue(position);

                CREATE TABLE metadata (
                    id                TEXT PRIMARY KEY,
                    title             TEXT NOT NULL,
                    channel           TEXT NOT NULL,
                    channel_id        TEXT NOT NULL,
                    duration          TEXT NOT NULL,
                    duration_seconds  INTEGER NOT NULL CHECK (duration_seconds >= 0),
                    published_at      TEXT NOT NULL,
                    category_id       TEXT NOT NULL,
                    tags              TEXT NOT NULL DEFAULT '[]',
                    fetched_at        TEXT NOT NULL,
                    unavailable       INTEGER NOT NULL DEFAULT 0 CHECK (unavailable IN (0, 1)),
                    CHECK (json_valid(tags))
                );
                CREATE INDEX idx_metadata_channel ON metadata(channel);
                CREATE INDEX idx_metadata_category ON metadata(category_id);
                "#,
            )
            .unwrap();
            raw.execute(
                "INSERT INTO queue (id, url, added_at, position) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "dQw4w9WgXcQ",
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "2026-01-15T12:00:00Z",
                    1
                ],
            )
            .unwrap();
            raw.execute(
                "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds, \
                 published_at, category_id, tags, fetched_at, unavailable) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    "dQw4w9WgXcQ",
                    "Never Gonna Give You Up",
                    "Rick Astley",
                    "UCuAXFkgsw1L7xaCfnd5JJOw",
                    "PT3M33S",
                    213,
                    "2009-10-25T06:57:33Z",
                    "10",
                    r#"["music","80s"]"#,
                    "2026-01-15T12:05:00Z",
                    0
                ],
            )
            .unwrap();
            let v: i32 = raw
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(v, 0);
        }

        let db = Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(db.queue_ids().unwrap(), vec!["dQw4w9WgXcQ"]);
        let meta = db.load_all_metadata().unwrap();
        assert_eq!(meta["dQw4w9WgXcQ"].title, "Never Gonna Give You Up");
        assert_eq!(meta["dQw4w9WgXcQ"].duration_seconds, 213);
        assert_eq!(meta["dQw4w9WgXcQ"].tags, vec!["music", "80s"]);
        drop(db);

        // Drop a step-1 index so reopening proves step 1 does not rerun.
        {
            let raw = Connection::open(&path).unwrap();
            raw.execute("DROP INDEX idx_metadata_category", []).unwrap();
        }

        let reopened = Db::open(&path).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let recreated: i64 = reopened
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_metadata_category'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recreated, 0);
        drop(reopened);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_up_to_date_database_does_not_take_write_lock() {
        let dir = temp_db_dir();
        let path = dir.join("ytq.db");

        let initial = Db::open(&path).unwrap();
        initial.add_video(&sample_video("dQw4w9WgXcQ")).unwrap();
        drop(initial);

        let mut writer = Connection::open(&path).unwrap();
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();

        let reader = Db::open(&path).unwrap();
        assert_eq!(reader.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(reader.queue_len().unwrap(), 1);

        drop(reader);
        tx.commit().unwrap();
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_rejects_database_with_newer_schema_version() {
        let dir = temp_db_dir();
        let path = dir.join("ytq.db");

        {
            let raw = Connection::open(&path).unwrap();
            raw.pragma_update(None, "user_version", 99).unwrap();
        }

        let err = match Db::open(&path) {
            Ok(_) => panic!("expected Db::open to fail on newer schema version"),
            Err(err) => err,
        };
        assert_eq!(
            err.to_string(),
            format!(
                "database schema version 99 is newer than this ytq supports ({CURRENT_SCHEMA_VERSION}); install a newer ytq"
            )
        );

        let raw = Connection::open(&path).unwrap();
        let stored: i32 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(stored, 99);
        drop(raw);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn add_video_returns_true_for_new_id() {
        let db = Db::open_in_memory().unwrap();
        let inserted = db.add_video(&sample_video("abc12345678")).unwrap();
        assert!(inserted);
        assert_eq!(db.queue_len().unwrap(), 1);
    }

    #[test]
    fn add_video_returns_false_for_duplicate() {
        let db = Db::open_in_memory().unwrap();
        let v = sample_video("abc12345678");
        assert!(db.add_video(&v).unwrap());
        assert!(!db.add_video(&v).unwrap());
        assert_eq!(db.queue_len().unwrap(), 1);
    }

    #[test]
    fn pop_front_returns_oldest_position() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let opened = claim_and_record(&db, &Selection::default(), SelectionOrder::Queue, None)
            .unwrap()
            .unwrap();
        assert_eq!(opened.video.id, "aaaaaaaaaa1");
        assert_eq!(db.queue_len().unwrap(), 2);
    }

    #[test]
    fn open_removes_a_queue_row_with_a_legacy_timestamp() {
        let db = Db::open_in_memory().unwrap();
        db.conn
            .execute(
                "INSERT INTO queue (id, url, added_at, position) VALUES (?1, ?2, ?3, 1)",
                params![
                    "dQw4w9WgXcQ",
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "2025-12-20 02:50:01.358692+00:00"
                ],
            )
            .unwrap();
        let opened = claim_and_record(&db, &Selection::default(), SelectionOrder::Queue, None)
            .unwrap()
            .unwrap();
        assert_eq!(opened.video.id, "dQw4w9WgXcQ");
        assert!(db.queue_ids().unwrap().is_empty());
        assert_eq!(db.load_history().unwrap()[0].action, Action::Watched);
    }

    #[test]
    fn pop_back_returns_newest_position() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let opened = claim_and_record(&db, &Selection::default(), SelectionOrder::Stack, None)
            .unwrap()
            .unwrap();
        assert_eq!(opened.video.id, "cccccccccc3");
    }

    #[test]
    fn pop_random_removes_one() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let opened = claim_and_record(&db, &Selection::default(), SelectionOrder::Random, None)
            .unwrap()
            .unwrap();
        assert!(["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"].contains(&opened.video.id.as_str()));
        assert_eq!(db.queue_len().unwrap(), 2);
    }

    #[test]
    fn pop_front_on_empty_returns_none() {
        let db = Db::open_in_memory().unwrap();
        assert!(
            claim_and_record(&db, &Selection::default(), SelectionOrder::Queue, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn remove_video_by_id() {
        let db = Db::open_in_memory().unwrap();
        db.add_video(&sample_video("aaaaaaaaaa1")).unwrap();
        db.add_video(&sample_video("bbbbbbbbbb2")).unwrap();
        let removed = db.remove_video("aaaaaaaaaa1").unwrap();
        assert!(removed);
        assert_eq!(db.queue_len().unwrap(), 1);
        let missing = db.remove_video("zzzzzzzzzz9").unwrap();
        assert!(!missing);
    }

    #[test]
    fn select_videos_in_queue_order_returns_oldest_first_without_a_limit() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let ids: Vec<String> = db
            .select_videos(&Selection::default(), SelectionOrder::Queue, None)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"]);
    }

    #[test]
    fn select_videos_in_stack_order_returns_newest_first() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let peeked: Vec<String> = db
            .select_videos(&Selection::default(), SelectionOrder::Stack, Some(2))
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(peeked, vec!["cccccccccc3", "bbbbbbbbbb2"]);
    }

    #[test]
    fn select_videos_in_queue_order_returns_oldest_first() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2", "cccccccccc3"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let peeked: Vec<String> = db
            .select_videos(&Selection::default(), SelectionOrder::Queue, Some(2))
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(peeked, vec!["aaaaaaaaaa1", "bbbbbbbbbb2"]);
    }

    #[test]
    fn upsert_metadata_inserts_and_updates() {
        let db = Db::open_in_memory().unwrap();
        let mut m = sample_meta("aaaaaaaaaa1", "Chan A");
        db.upsert_metadata_batch(&[m.clone()]).unwrap();
        assert_eq!(db.metadata_len().unwrap(), 1);

        // Update channel and re-upsert
        m.channel = "Chan B".to_string();
        db.upsert_metadata_batch(&[m.clone()]).unwrap();
        assert_eq!(db.metadata_len().unwrap(), 1);

        let all = db.load_all_metadata().unwrap();
        assert_eq!(all["aaaaaaaaaa1"].channel, "Chan B");
        assert_eq!(all["aaaaaaaaaa1"].tags, vec!["a", "b"]);
    }

    #[test]
    fn upsert_metadata_preserves_unavailable_tombstone() {
        let db = Db::open_in_memory().unwrap();
        let mut m = sample_meta("aaaaaaaaaa1", "X");
        m.unavailable = true;
        db.upsert_metadata_batch(&[m]).unwrap();
        let all = db.load_all_metadata().unwrap();
        assert!(all["aaaaaaaaaa1"].unavailable);
    }

    #[test]
    fn upsert_metadata_rejects_duration_outside_sqlite_range() {
        let db = Db::open_in_memory().unwrap();
        let mut metadata = sample_meta("aaaaaaaaaa1", "X");
        metadata.duration_seconds = u64::MAX;

        let error = db.upsert_metadata_batch(&[metadata]).unwrap_err();
        assert!(error.to_string().contains("duration is too large"));
        assert_eq!(db.metadata_len().unwrap(), 0);
    }

    #[test]
    fn upsert_metadata_only_touches_ids_in_batch() {
        // Locks in the invariant that fetch relies on: upserting a batch that
        // does NOT contain id X must leave X's existing row untouched. The
        // fetch command depends on this to preserve good metadata when the
        // YouTube API fails to return a video on a --force refresh.
        let db = Db::open_in_memory().unwrap();

        let good = sample_meta("aaaaaaaaaa1", "Good Channel");
        let tombstone = {
            let mut m = sample_meta("bbbbbbbbbb2", "");
            m.title.clear();
            m.channel.clear();
            m.unavailable = true;
            m
        };
        db.upsert_metadata_batch(&[good.clone(), tombstone])
            .unwrap();

        // Now upsert a batch that only touches a third id. Neither of the
        // existing rows should change.
        let third = sample_meta("cccccccccc3", "Third Channel");
        db.upsert_metadata_batch(&[third]).unwrap();

        let all = db.load_all_metadata().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all["aaaaaaaaaa1"].channel, "Good Channel");
        assert!(!all["aaaaaaaaaa1"].unavailable);
        assert!(all["bbbbbbbbbb2"].unavailable);
        assert_eq!(all["cccccccccc3"].channel, "Third Channel");
    }

    #[test]
    fn load_all_metadata_roundtrips_tags_array() {
        let db = Db::open_in_memory().unwrap();
        let mut m = sample_meta("aaaaaaaaaa1", "X");
        m.tags = vec!["rust".to_string(), "sqlite".to_string(), "cli".to_string()];
        db.upsert_metadata_batch(&[m]).unwrap();
        let all = db.load_all_metadata().unwrap();
        assert_eq!(all["aaaaaaaaaa1"].tags, vec!["rust", "sqlite", "cli"]);
    }

    #[test]
    fn queue_ids_in_order() {
        let db = Db::open_in_memory().unwrap();
        for id in ["aaaaaaaaaa1", "bbbbbbbbbb2"] {
            db.add_video(&sample_video(id)).unwrap();
        }
        let ids = db.queue_ids().unwrap();
        assert_eq!(ids, vec!["aaaaaaaaaa1", "bbbbbbbbbb2"]);
    }

    #[test]
    fn open_upgrades_v1_database_with_video_source_table() {
        let dir = temp_db_dir();
        let path = dir.join("ytq.db");

        {
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(MIGRATIONS[0].1).unwrap();
            raw.pragma_update(None, "user_version", 1).unwrap();
            raw.execute(
                "INSERT INTO queue (id, url, added_at, position) VALUES (?1, ?2, ?3, ?4)",
                params![
                    "dQw4w9WgXcQ",
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "2026-01-15T12:00:00Z",
                    1
                ],
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(db.queue_ids().unwrap(), vec!["dQw4w9WgXcQ"]);
        assert_eq!(db.recorded_sources().unwrap(), Vec::<String>::new());

        let has_index: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_video_source_source'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(has_index, 1);

        drop(db);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn add_video_with_source_keeps_earliest_and_ignores_already_queued() {
        let db = Db::open_in_memory().unwrap();

        // Plain add records no source.
        let plain = db
            .add_video_with_source(&sample_video("plain000001"), None)
            .unwrap();
        assert!(plain);
        assert_eq!(db.video_source("plain000001").unwrap(), None);

        // Already in queue: adding again with a source changes nothing.
        let dup_plain = db
            .add_video_with_source(&sample_video("plain000001"), Some("tabs"))
            .unwrap();
        assert!(!dup_plain);
        assert_eq!(db.video_source("plain000001").unwrap(), None);

        // New video with a source records it.
        let first = db
            .add_video_with_source(&sample_video("sourced0001"), Some("tabs"))
            .unwrap();
        assert!(first);
        assert_eq!(
            db.video_source("sourced0001").unwrap().as_deref(),
            Some("tabs")
        );

        // Re-adding while queued keeps the existing source.
        let dup_sourced = db
            .add_video_with_source(&sample_video("sourced0001"), Some("channel"))
            .unwrap();
        assert!(!dup_sourced);
        assert_eq!(
            db.video_source("sourced0001").unwrap().as_deref(),
            Some("tabs")
        );

        // Removing the queue row keeps video_source, and re-adding keeps the earliest.
        assert!(db.remove_video("sourced0001").unwrap());
        assert_eq!(
            db.video_source("sourced0001").unwrap().as_deref(),
            Some("tabs")
        );

        let readded = db
            .add_video_with_source(&sample_video("sourced0001"), Some("channel"))
            .unwrap();
        assert!(readded);
        assert_eq!(
            db.video_source("sourced0001").unwrap().as_deref(),
            Some("tabs")
        );
    }

    #[test]
    fn source_filter_selects_and_takes_matching_rows_while_keeping_video_source() {
        let db = Db::open_in_memory().unwrap();
        // Place `channel` and unlabeled rows strictly in the middle so an
        // unfiltered Queue (front) or Stack (back) take would never pick them.
        db.add_video_with_source(&sample_video("tabs0000001"), Some("tabs"))
            .unwrap();
        db.add_video_with_source(&sample_video("chan0000001"), Some("channel"))
            .unwrap();
        db.add_video_with_source(&sample_video("plain000001"), None)
            .unwrap();
        db.add_video_with_source(&sample_video("chan0000002"), Some("channel"))
            .unwrap();
        db.add_video_with_source(&sample_video("tabs0000002"), Some("tabs"))
            .unwrap();

        assert_eq!(db.recorded_sources().unwrap(), vec!["channel", "tabs"]);

        let channel_only = Selection {
            sources: Some(r#"["channel"]"#.into()),
            ..Selection::default()
        };
        let ids: Vec<String> = db
            .select_videos(&channel_only, SelectionOrder::Queue, None)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, vec!["chan0000001", "chan0000002"]);

        let unknown_only = Selection {
            sources: Some(r#"["unknown"]"#.into()),
            ..Selection::default()
        };
        let ids: Vec<String> = db
            .select_videos(&unknown_only, SelectionOrder::Queue, None)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, vec!["plain000001"]);

        let chan_and_unknown = Selection {
            sources: Some(r#"["channel","unknown"]"#.into()),
            ..Selection::default()
        };
        let ids: Vec<String> = db
            .select_videos(&chan_and_unknown, SelectionOrder::Queue, None)
            .unwrap()
            .into_iter()
            .map(|v| v.id)
            .collect();
        assert_eq!(ids, vec!["chan0000001", "plain000001", "chan0000002"]);

        // Queue order takes the first matching middle row, not front `tabs0000001`.
        let popped_queue = claim_and_record(&db, &channel_only, SelectionOrder::Queue, None)
            .unwrap()
            .unwrap();
        assert_eq!(popped_queue.video.id, "chan0000001");
        assert_eq!(
            db.video_source("chan0000001").unwrap().as_deref(),
            Some("channel")
        );

        // Stack order takes the last matching middle row, not back `tabs0000002`.
        let popped_stack = claim_and_record(&db, &channel_only, SelectionOrder::Stack, None)
            .unwrap()
            .unwrap();
        assert_eq!(popped_stack.video.id, "chan0000002");
        assert_eq!(
            db.video_source("chan0000002").unwrap().as_deref(),
            Some("channel")
        );

        // Random order with `unknown` takes the single unlabeled middle row.
        let popped_unknown = claim_and_record(&db, &unknown_only, SelectionOrder::Random, None)
            .unwrap()
            .unwrap();
        assert_eq!(popped_unknown.video.id, "plain000001");
        assert_eq!(db.video_source("plain000001").unwrap(), None);

        // Multi-source selection matches across both named and unknown rows
        // while leaving non-matching front/back rows intact.
        db.add_video_with_source(&sample_video("chan0000003"), Some("channel"))
            .unwrap();
        db.add_video_with_source(&sample_video("plain000002"), None)
            .unwrap();
        db.add_video_with_source(&sample_video("tabs0000003"), Some("tabs"))
            .unwrap();
        let mut taken = Vec::new();
        while let Some(removed) =
            claim_and_record(&db, &chan_and_unknown, SelectionOrder::Random, None).unwrap()
        {
            taken.push(removed.video.id);
        }
        taken.sort();
        assert_eq!(taken, vec!["chan0000003", "plain000002"]);
        assert_eq!(
            db.video_source("chan0000003").unwrap().as_deref(),
            Some("channel")
        );
        assert_eq!(
            db.queue_ids().unwrap(),
            vec!["tabs0000001", "tabs0000002", "tabs0000003"]
        );
    }
}
