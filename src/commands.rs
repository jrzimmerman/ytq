use std::collections::HashMap;

use crate::db::{Db, RemovedVideo, SelectionOrder};
use crate::models::{Action, Event, Mode, Video, VideoMeta};
use crate::selection::{CountArgs, Selection, SelectionArgs};
use crate::stats::DateRange;
use crate::{outln, output, paths, stats, store, youtube, youtube_api};

use anyhow::{Context, Result, bail};
use colored::Colorize;
use jiff::{SignedDuration, Timestamp, ZonedDateTime, civil::Date, tz::TimeZone};
use unicode_width::UnicodeWidthStr;

const SEARCH_DEFAULT_CAP: usize = 20;
const PEEK_DEFAULT_CAP: usize = 1;

pub fn add(input: &str) -> Result<()> {
    // Normalize input before opening the queue, so bad input fails without
    // creating database state.
    let id = youtube::extract_video_id(input)?;
    let url = youtube::build_canonical_url(&id);

    let paths = paths::AppPaths::init()?;
    // Load config before the insert: a malformed config.json must fail the
    // command with nothing queued, never after the video is already saved.
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;

    let video = Video {
        id: id.clone(),
        url,
        added_at: Timestamp::now(),
    };

    let added = db.add_video(&video)?;

    if added {
        let event = Event {
            timestamp: Timestamp::now(),
            action: Action::Queued,
            video_id: id.clone(),
            time_in_queue_sec: None,
        };
        if let Err(error) = store::log_event(&paths.history_dir, &event) {
            db.remove_video(&id)
                .context("failed to roll back queue insert after history write failed")?;
            return Err(error);
        }

        outln!("{} {id}", "Added:".green());

        // Hint about fetching metadata when online features are enabled
        if !cfg.offline {
            outln!("  Run {} to get video metadata.", "`ytq fetch`".bold());
        }
    } else {
        outln!("{} {input}", "Video already in queue:".yellow());
    }

    Ok(())
}

pub fn next(target: Option<&str>, selection: &SelectionArgs) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;

    // If a specific target is provided, parse it first
    let target_id = target.map(youtube::extract_video_id).transpose()?;

    let has_constraints = selection.has_constraints();
    let selection = selection.resolve(None, || store::load_categories(&paths.categories_file))?;
    let video = db.take_matching(&selection, selection_order(cfg.mode), target_id.as_deref())?;

    let Some(removed) = video else {
        if let Some(id) = target_id {
            if has_constraints {
                bail!("video with ID '{id}' not found in queue or does not match filters");
            }
            bail!("video with ID '{id}' not found in queue");
        }
        print_no_matches(&db)?;
        return Ok(());
    };

    open_and_record_watch(&db, &paths, removed)?;

    Ok(())
}

fn open_and_record_watch(db: &Db, paths: &paths::AppPaths, removed: RemovedVideo) -> Result<()> {
    let video = &removed.video;
    let duration = Timestamp::now().duration_since(video.added_at);
    let sec_in_queue = duration.as_secs().max(0);

    let event = Event {
        timestamp: Timestamp::now(),
        action: Action::Watched,
        video_id: video.id.clone(),
        time_in_queue_sec: Some(sec_in_queue),
    };

    // The row is already out of the queue. `outln!` would exit on a closed
    // stdout and drop it without opening or logging, so put it back first.
    if let Err(error) = output::try_write_line(format_args!("{} {}", "Opening:".blue(), video.url))
    {
        db.restore_video(&removed)
            .context("failed to restore video after writing to stdout failed")?;
        output::exit_on_write_error(error);
    }
    if let Err(error) = open::that(&video.url) {
        db.restore_video(&removed)
            .context("failed to restore video after browser launch failed")?;
        return Err(error.into());
    }

    if let Err(error) = store::log_event(&paths.history_dir, &event) {
        db.restore_video(&removed)
            .context("failed to restore video after history write failed")?;
        return Err(error);
    }

    Ok(())
}

pub fn remove(target: &str) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let db = Db::open(&paths.db_file)?;

    // Preserve the legacy friendly-exit behavior when the queue is empty so
    // scripts that call `ytq remove` idempotently don't start failing.
    if db.queue_len()? == 0 {
        outln!("{}", "Queue is empty.".yellow());
        return Ok(());
    }

    let target_id = youtube::extract_video_id(target)?;
    let video = db.take_video(&target_id)?;

    let Some(removed) = video else {
        bail!("video with ID '{target_id}' not found in queue");
    };

    let video = &removed.video;

    let event = Event {
        timestamp: Timestamp::now(),
        action: Action::Skipped,
        video_id: video.id.clone(),
        time_in_queue_sec: None,
    };
    if let Err(error) = store::log_event(&paths.history_dir, &event) {
        db.restore_video(&removed)
            .context("failed to restore video after history write failed")?;
        return Err(error);
    }

    outln!("{} {}", "Removed:".red(), video.id);
    Ok(())
}

fn selection_order(mode: Mode) -> SelectionOrder {
    match mode {
        Mode::Queue => SelectionOrder::Queue,
        Mode::Stack => SelectionOrder::Stack,
    }
}

fn print_no_matches(db: &Db) -> Result<()> {
    if db.queue_len()? == 0 {
        outln!("{}", "Queue is empty.".yellow());
    } else {
        outln!(
            "{}",
            "No matching videos in queue (filters use cached metadata only).".yellow()
        );
    }
    Ok(())
}

/// Selects up to `cap` videos and reports whether more matched.
fn select_capped(
    db: &Db,
    selection: &Selection,
    order: SelectionOrder,
    cap: Option<usize>,
) -> Result<(Vec<Video>, bool)> {
    // Fetch one extra row to distinguish a complete result from a truncated one.
    let mut videos = db.select_videos(selection, order, cap.map(|n| n.saturating_add(1)))?;
    let truncated = cap.is_some_and(|cap| videos.len() > cap);
    if let Some(cap) = cap {
        videos.truncate(cap);
    }
    Ok((videos, truncated))
}

/// Stderr, so `ytq list --limit 5 > file` holds only the rows asked for.
fn note_more_matches() {
    eprintln!("More matches available; use --limit N or --all.");
}

pub fn search(query: Option<&str>, selection: &SelectionArgs, count: &CountArgs) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;
    let selection = selection.resolve(query, || store::load_categories(&paths.categories_file))?;
    let cap = count.cap(Some(SEARCH_DEFAULT_CAP));
    let (videos, truncated) = select_capped(&db, &selection, selection_order(cfg.mode), cap)?;
    if videos.is_empty() {
        print_no_matches(&db)?;
        return Ok(());
    }
    outln!(
        "{} matching video(s) shown ({:?} mode):",
        videos.len(),
        cfg.mode
    );
    let metadata = db.load_metadata_for(&videos)?;
    print_list_enriched(&videos, &metadata, !cfg.offline);
    if truncated {
        note_more_matches();
    }
    Ok(())
}

pub fn list(selection: &SelectionArgs, count: &CountArgs) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;

    let has_constraints = selection.has_constraints();
    let selection = selection.resolve(None, || store::load_categories(&paths.categories_file))?;
    // Always oldest first: `list` is the inventory, `peek` is what plays next.
    let mut queue = db.select_videos(&selection, SelectionOrder::Queue, None)?;
    if queue.is_empty() {
        print_no_matches(&db)?;
        return Ok(());
    }

    // The header counts the whole set, even when `--limit` shows only part of it.
    let matched = queue.len();
    if has_constraints {
        outln!("{matched} of {} videos in queue match:", db.queue_len()?);
    } else {
        outln!("{matched} videos in queue:");
    }
    if let Some(cap) = count.cap(None) {
        queue.truncate(cap);
    }
    let metadata = db.load_metadata_for(&queue)?;
    print_list_enriched(&queue, &metadata, !cfg.offline);
    if queue.len() < matched {
        note_more_matches();
    }
    Ok(())
}

fn print_list_enriched(
    queue: &[Video],
    metadata: &HashMap<String, VideoMeta>,
    show_fetch_hint: bool,
) {
    let hint_fetch = if show_fetch_hint {
        "(run `ytq fetch`)"
    } else {
        "(metadata not cached)"
    };
    let hint_unavailable = "(unavailable - consider `ytq rm`)";

    // Compute dynamic column widths based on content
    let title_width = queue
        .iter()
        .map(|v| match metadata.get(&v.id) {
            Some(m) if m.unavailable => hint_unavailable.len(),
            Some(m) => m.title.width(),
            None => hint_fetch.len(),
        })
        .max()
        .unwrap_or(5)
        .clamp(5, 50);

    let channel_width = queue
        .iter()
        .filter_map(|v| metadata.get(&v.id))
        .filter(|m| !m.unavailable)
        .map(|m| m.channel.width())
        .max()
        .unwrap_or(7)
        .clamp(7, 25);

    // Header
    outln!(
        "  {:<4} {:<13} {:<title_w$}  {:<chan_w$}  {:<8}  Added",
        "#",
        "ID",
        "Title",
        "Channel",
        "Duration",
        title_w = title_width,
        chan_w = channel_width,
    );

    let zone = TimeZone::system();
    for (i, v) in queue.iter().enumerate() {
        let added = zone
            .to_datetime(v.added_at)
            .strftime("%Y-%m-%d %H:%M")
            .to_string();

        match metadata.get(&v.id) {
            Some(meta) if meta.unavailable => {
                outln!(
                    "  {:<4} {:<13} {:<title_w$}  {:<chan_w$}  {:<8}  {}",
                    i + 1,
                    v.id,
                    hint_unavailable,
                    "",
                    "",
                    added,
                    title_w = title_width,
                    chan_w = channel_width,
                );
            }
            Some(meta) => {
                let title = table_cell(&meta.title, title_width);
                let channel = table_cell(&meta.channel, channel_width);
                let duration = youtube_api::format_duration(meta.duration_seconds);

                outln!(
                    "  {:<4} {:<13} {}  {}  {:<8}  {}",
                    i + 1,
                    v.id,
                    title,
                    channel,
                    duration,
                    added,
                );
            }
            None => {
                outln!(
                    "  {:<4} {:<13} {:<title_w$}  {:<chan_w$}  {:<8}  {}",
                    i + 1,
                    v.id,
                    hint_fetch,
                    "",
                    "",
                    added,
                    title_w = title_width,
                    chan_w = channel_width,
                );
            }
        }
    }
}

/// Truncate and pad in terminal columns, rather than Unicode character counts.
fn table_cell(s: &str, width: usize) -> String {
    let mut text = if s.width() <= width {
        s.to_string()
    } else {
        let budget = width.saturating_sub(3);
        let end = s
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|end| s[..*end].width() <= budget)
            .last()
            .unwrap_or(0);
        format!("{}...", &s[..end])
    };
    text.push_str(&" ".repeat(width.saturating_sub(text.width())));
    text
}

pub fn peek(n: Option<usize>, selection: &SelectionArgs, count: &CountArgs) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;

    let has_constraints = selection.has_constraints();
    let selection = selection.resolve(None, || store::load_categories(&paths.categories_file))?;
    let cap = count.cap(Some(n.unwrap_or(PEEK_DEFAULT_CAP)));
    let (slice, truncated) = select_capped(&db, &selection, selection_order(cfg.mode), cap)?;
    if slice.is_empty() {
        print_no_matches(&db)?;
        return Ok(());
    }
    let metadata = db.load_metadata_for(&slice)?;

    let actual = slice.len();
    if has_constraints {
        outln!("Next {actual} matching video(s) ({:?} mode):", cfg.mode);
    } else {
        outln!("Next {actual} video(s) ({:?} mode):", cfg.mode);
    }
    print_list_enriched(&slice, &metadata, !cfg.offline);
    // Bare `peek` and `peek N` ask for just the next few, so the rest is no surprise.
    if truncated && count.limit.is_some() {
        note_more_matches();
    }
    Ok(())
}

pub fn stats(
    wrapped: bool,
    all_time: bool,
    week: bool,
    month: Option<Option<(i16, i8)>>,
    year: Option<Option<i16>>,
    from: Option<Date>,
    to: Option<Date>,
) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let db = Db::open(&paths.db_file)?;

    // Resolve date range from flags
    let range = resolve_date_range(all_time, week, month, year, from, to)?;

    // Load the complete history. Stats need events before the requested range
    // to distinguish first-time additions/opens from later repeats.
    let all_events = store::stream_history(&paths.history_dir)?;
    let event_refs: Vec<&Event> = all_events.iter().collect();

    // Load metadata + categories (categories.json still lives on disk)
    let metadata = db.load_all_metadata()?;
    let categories = store::load_categories(&paths.categories_file)?;

    // Get current queue video IDs for queue profile stats
    let queue_ids = db.queue_ids()?;

    // Check whether we have any useful metadata (for queue or watched videos)
    let has_metadata = queue_ids
        .iter()
        .any(|id| metadata.get(id).is_some_and(|m| !m.unavailable))
        || event_refs
            .iter()
            .filter(|event| range.contains(&event.timestamp))
            .filter(|event| matches!(event.action, Action::Watched))
            .any(|e| metadata.get(&e.video_id).is_some_and(|m| !m.unavailable));

    if wrapped {
        let report =
            stats::compute_wrapped(&event_refs, &queue_ids, &metadata, &categories, &range);
        stats::print_wrapped(&report, &range, has_metadata);
    } else {
        let report = stats::compute_basic_for_range(&event_refs, &queue_ids, &metadata, &range);
        stats::print_basic(&report, &range, has_metadata);
    }

    Ok(())
}

/// Resolves CLI flags into a DateRange. Flags are already mutually exclusive
/// via clap's `conflicts_with_all`, so at most one period flag is set.
///
/// When no date flags are given, defaults to the current year unless
/// `--all-time` is passed.
fn resolve_date_range(
    all_time: bool,
    week: bool,
    month: Option<Option<(i16, i8)>>,
    year: Option<Option<i16>>,
    from: Option<Date>,
    to: Option<Date>,
) -> Result<DateRange> {
    if week {
        return Ok(DateRange::last_days(7));
    }

    match month {
        // --month with no value => last 30 days
        Some(None) => return Ok(DateRange::last_days(30)),
        Some(Some((y, m))) => {
            return DateRange::specific_month(y, m)
                .ok_or_else(|| anyhow::anyhow!("failed to build date range for {y}-{m:02}"));
        }
        None => {}
    }

    match year {
        // --year with no value => last 365 days
        Some(None) => return Ok(DateRange::last_days(365)),
        Some(Some(y)) => {
            return DateRange::specific_year(y)
                .ok_or_else(|| anyhow::anyhow!("failed to build date range for {y}"));
        }
        None => {}
    }

    if from.is_some() || to.is_some() {
        if matches!((from, to), (Some(from), Some(to)) if from > to) {
            bail!("--from date must not be later than --to date");
        }
        return Ok(DateRange::custom(from, to));
    }

    if all_time {
        return Ok(DateRange::all_time());
    }

    // Default: current year (in local time)
    let current_year = ZonedDateTime::now().year();
    DateRange::specific_year(current_year)
        .ok_or_else(|| anyhow::anyhow!("failed to build date range for current year"))
}

pub fn config(key: &str, value: &str) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let mut cfg = store::load_config(&paths.config_file)?;

    // Trim incidental whitespace so users pasting values with leading/trailing
    // spaces (especially API keys) don't end up with stored garbage.
    let key = key.trim();
    let value = value.trim();

    match key {
        "mode" => match value.to_lowercase().as_str() {
            "stack" => cfg.mode = Mode::Stack,
            "queue" => cfg.mode = Mode::Queue,
            _ => bail!("invalid mode '{value}': use 'stack' or 'queue'"),
        },
        "offline" => match value.to_lowercase().as_str() {
            "true" => cfg.offline = true,
            "false" => cfg.offline = false,
            _ => bail!("invalid offline value '{value}': use 'true' or 'false'"),
        },
        "youtube_api_key" => {
            if value.is_empty() {
                bail!("youtube_api_key cannot be empty");
            }
            cfg.youtube_api_key = Some(value.to_string());
        }
        _ => bail!(
            "unknown config key '{key}': available keys are 'mode', 'offline', 'youtube_api_key'"
        ),
    }

    store::save_config(&paths.config_file, &cfg)?;
    outln!("{}", "Config updated.".green());
    Ok(())
}

pub fn info() -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let db = Db::open(&paths.db_file)?;

    outln!("{}", "Data Paths".bold());
    outln!("---------------");
    outln!("Config:     {}", paths.config_file.display());
    outln!("Database:   {}", paths.db_file.display());
    outln!("Categories: {}", paths.categories_file.display());
    outln!("History:    {}", paths.history_dir.display());
    outln!("Queue Rows:    {}", db.queue_len()?);
    outln!("Metadata Rows: {}", db.metadata_len()?);
    outln!("Schema Version: {}", db.schema_version()?);

    Ok(())
}

/// How long plain `ytq fetch` waits before looking up a 0-second video again.
/// YouTube reports live and upcoming videos as P0D or PT0S and gives the real
/// duration once the stream ends. A lookup that returns 0 again updates
/// `fetched_at`, so a permanent zero (a 24/7 stream) costs one lookup a day,
/// not one per run.
const RETRY_ZERO_DURATION_AFTER: SignedDuration = SignedDuration::from_hours(24);

pub fn fetch(
    target: Option<&str>,
    queue_flag: bool,
    history_flag: bool,
    limit: Option<usize>,
    force: bool,
    refresh_categories: bool,
) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let cfg = store::load_config(&paths.config_file)?;
    let db = Db::open(&paths.db_file)?;

    // Check offline mode
    if cfg.offline {
        bail!("online features are disabled. Run `ytq config offline false` to enable.");
    }

    // Resolve API key
    let api_key = cfg.effective_api_key().ok_or_else(|| {
        anyhow::anyhow!(
            "no YouTube Data API key configured.\n\
             Set it via: ytq config youtube_api_key <key>\n\
             Or set the YOUTUBE_DATA_API_KEY environment variable."
        )
    })?;

    // Fetch and save video categories if missing or explicitly requested
    if refresh_categories || !paths.categories_file.exists() {
        match youtube_api::fetch_categories(&api_key) {
            Ok(categories) => {
                store::save_categories(&paths.categories_file, &categories)?;
                eprintln!("Updated {} video categories.", categories.len());
            }
            Err(error) if refresh_categories => return Err(error),
            Err(error) => {
                eprintln!(
                    "{} Failed to fetch categories: {error:#}",
                    "Warning:".yellow()
                );
            }
        }
    }

    // Determine whether this is a targeted or scope-based fetch.
    // Targeted fetches (explicit IDs) always force-refresh.
    let (mut ids_to_fetch, is_targeted) = if let Some(input) = target {
        // Parse comma-separated IDs/URLs
        let ids: Vec<String> = input
            .split(',')
            .map(|s| youtube::extract_video_id(s.trim()))
            .collect::<Result<Vec<_>>>()?;
        (ids, true)
    } else {
        let ids = collect_ids_for_scope(&db, &paths, queue_flag, history_flag)?;
        (ids, false)
    };

    // Deduplicate collected IDs
    ids_to_fetch.sort();
    ids_to_fetch.dedup();

    // Load existing metadata
    let metadata = db.load_all_metadata()?;

    // For scope-based fetches, filter out IDs that already have metadata.
    // Also skip unavailable (tombstone) entries unless --force is passed.
    // Targeted fetches (explicit IDs) always bypass the diff.
    if !is_targeted {
        let retry_zero_before = Timestamp::now() - RETRY_ZERO_DURATION_AFTER;
        ids_to_fetch.retain(|id| {
            match metadata.get(id) {
                None => true,                              // not in metadata, fetch it
                Some(m) if m.unavailable && force => true, // tombstone + --force, retry
                Some(m) if m.unavailable => false,         // tombstone, skip
                Some(_) if force => true,                  // has metadata + --force, re-fetch
                Some(m) => m.duration_seconds == 0 && m.fetched_at < retry_zero_before,
            }
        });
    }

    // Apply limit
    if let Some(max) = limit
        && ids_to_fetch.len() > max
    {
        let skipped = ids_to_fetch.len() - max;
        ids_to_fetch.truncate(max);
        eprintln!(
            "{} {skipped} more video(s) not fetched because of --limit.",
            "Note:".yellow()
        );
    }

    if ids_to_fetch.is_empty() {
        outln!("{}", "All metadata is up to date.".green());
        return Ok(());
    }

    outln!("Fetching metadata for {} video(s)...", ids_to_fetch.len());

    // Persist each API batch as it arrives. A large backlog takes hundreds of
    // requests, so a failure partway through must keep the work already done.
    let mut fetched: Vec<VideoMeta> = Vec::new();
    let fetch_result =
        youtube_api::fetch_video_metadata(&ids_to_fetch, &api_key, |chunk: Vec<VideoMeta>| {
            db.upsert_metadata_batch(&chunk)?;
            fetched.extend(chunk);
            Ok(())
        });

    let count = fetched.len();

    if let Err(error) = fetch_result {
        // Don't tombstone: IDs we never reached are not known-missing.
        if count > 0 {
            outln!(
                "{} Saved metadata for {count} video(s) before the failure.",
                "Note:".yellow()
            );
        }
        return Err(error);
    }

    // Identify which IDs were not returned by the API
    let fetched_ids: std::collections::HashSet<&str> =
        fetched.iter().map(|m| m.id.as_str()).collect();
    let missing_ids: Vec<&str> = ids_to_fetch
        .iter()
        .filter(|id| !fetched_ids.contains(id.as_str()))
        .map(|id| id.as_str())
        .collect();

    // For IDs the API didn't return, decide whether to tombstone or preserve
    // existing data:
    //   - If we already have GOOD metadata (unavailable=false), keep it. This
    //     is critical for --force refetches: a transient API failure should
    //     never destroy known-good metadata.
    //   - Otherwise (no existing row, or existing row is itself a tombstone),
    //     write/refresh a tombstone so we don't keep retrying on every run.
    // Fetched rows are already persisted above; only tombstones remain.
    let mut upsert_batch: Vec<VideoMeta> = Vec::new();
    let now = Timestamp::now();
    let mut preserved_ids: Vec<&str> = Vec::new();
    let mut newly_tombstoned_ids: Vec<&str> = Vec::new();
    for id in &missing_ids {
        match metadata.get(*id) {
            Some(existing) if !existing.unavailable => {
                preserved_ids.push(id);
            }
            _ => {
                newly_tombstoned_ids.push(id);
                upsert_batch.push(VideoMeta {
                    id: id.to_string(),
                    title: String::new(),
                    channel: String::new(),
                    channel_id: String::new(),
                    duration: String::new(),
                    duration_seconds: 0,
                    published_at: now,
                    category_id: String::new(),
                    tags: vec![],
                    fetched_at: now,
                    unavailable: true,
                });
            }
        }
    }

    if !upsert_batch.is_empty() {
        db.upsert_metadata_batch(&upsert_batch)?;
    }

    outln!("{} Fetched metadata for {count} video(s).", "Done.".green());

    if !newly_tombstoned_ids.is_empty() {
        outln!(
            "{} {} video(s) returned no metadata (may be private, age-restricted, or deleted):",
            "Note:".yellow(),
            newly_tombstoned_ids.len()
        );
        for id in &newly_tombstoned_ids {
            outln!("  - {id}");
        }
    }

    if !preserved_ids.is_empty() {
        outln!(
            "{} {} video(s) returned no metadata this time; keeping existing metadata:",
            "Note:".yellow(),
            preserved_ids.len()
        );
        for id in &preserved_ids {
            outln!("  - {id}");
        }
    }

    Ok(())
}

/// Collects video IDs based on the scope flags.
/// Default (no flags) behaves as --queue.
fn collect_ids_for_scope(
    db: &Db,
    paths: &paths::AppPaths,
    queue_flag: bool,
    history_flag: bool,
) -> Result<Vec<String>> {
    let mut ids = Vec::new();

    // Default to queue-only when no flags are given
    let use_queue = queue_flag || !history_flag;

    if use_queue {
        ids.extend(db.queue_ids()?);
    }

    if history_flag {
        let events = store::stream_history(&paths.history_dir)?;
        for event in &events {
            ids.push(event.video_id.clone());
        }
    }

    Ok(ids)
}

pub fn random(selection: &SelectionArgs) -> Result<()> {
    let paths = paths::AppPaths::init()?;
    let db = Db::open(&paths.db_file)?;
    let selection = selection.resolve(None, || store::load_categories(&paths.categories_file))?;
    let video = db.take_matching(&selection, SelectionOrder::Random, None)?;

    let Some(removed) = video else {
        print_no_matches(&db)?;
        return Ok(());
    };

    open_and_record_watch(&db, &paths, removed)?;

    Ok(())
}
