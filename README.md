# ytq

**The YouTube Queue for the Terminal.**

**ytq** ("YouTube Queue") is an offline-first CLI for saving YouTube videos to a personal queue, opening the next or a random pick in your browser, and tracking what you watched over time. It supports queue and stack modes, multiple YouTube URL formats, optional metadata fetching via the YouTube Data API, and built-in stats so your backlog stays searchable, lightweight, and out of your tabs.

## Installation

### Prerequisites

You need **Rust 1.95 or newer**. Development tracks the stable channel via `rust-toolchain.toml`, but 1.95 is the tested minimum and CI verifies it on every change. If you don't have Rust, get it from [rustup.rs](https://rustup.rs/); existing rustup users can update with `rustup update stable`.

### Install from Source

Clone the repo and install the binary to your global path:

```bash
# 1. Clone the repo
git clone https://github.com/jrzimerman/ytq

cd ytq

# 2. Install (Compiles release build & moves to ~/.cargo/bin)
cargo install --path .
```

_Note: Ensure `~/.cargo/bin` is in your system `$PATH`._

## Supported URL Formats

ytq accepts the following YouTube URL formats:

| Format | Example |
|--------|---------|
| Standard watch URL | `youtube.com/watch?v=VIDEO_ID` |
| Short link | `youtu.be/VIDEO_ID` |
| Shorts | `youtube.com/shorts/VIDEO_ID` |
| Live streams | `youtube.com/live/VIDEO_ID` |
| Embed | `youtube.com/embed/VIDEO_ID` |
| Legacy v/ | `youtube.com/v/VIDEO_ID` |
| Legacy e/ | `youtube.com/e/VIDEO_ID` |
| Mobile | `m.youtube.com/watch?v=VIDEO_ID` |
| YouTube Music | `music.youtube.com/watch?v=VIDEO_ID` |
| Direct ID | `VIDEO_ID` (11 characters) |

**Not supported:** Channel URLs, playlist URLs, and search result URLs. These will display a helpful error message suggesting you provide a direct video link instead.

## Quick Start

1. **Stash a video** - Works with full URLs, short links, shorts, live streams, or just the video ID.

```bash
ytq add https://www.youtube.com/watch?v=dQw4w9WgXcQ
ytq add https://www.youtube.com/shorts/dQw4w9WgXcQ
ytq add dQw4w9WgXcQ
```

2. **Watch the next video** - Opens your default browser with the next video in queue.

```bash
ytq next
```

3. **Feeling lucky?** - Pop and watch a random video from the queue.

```bash
ytq random
```

## Command Reference

| Command | Shortcut | Aliases | Description |
|---------|----------|---------|-------------|
| `ytq add <input>` | `a` | | Add video. Accepts URLs, IDs, or `-` to read one per line from stdin. Supports `--json` and optional `--source NAME`. |
| `ytq source import` | | | Record sources for videos from JSON Lines on stdin. See [Importing Sources](#importing-sources). |
| `ytq next [target]` | `n`, `p`, `w`, `o` | `play`, `watch`, `open` | Open & pop the next matching video. Supports source, category, channel, and duration filters. |
| `ytq random` | `r` | `lucky` | Open & pop a random matching video. Supports the same filters as `next`. |
| `ytq search [query]` | | | Search cached titles, channels, and IDs. Supports the same filters, `--limit N` (default 20), `--all`, and `--json`. |
| `ytq peek [n]` | `k` | | Look ahead. Show the next n videos (default: 1). Supports the same filters, `--limit N`, `--all`, and `--json`. |
| `ytq list` | `l` | `ls` | List all. Shows the full queue, oldest first in either mode. Supports the same filters, `--limit N`, `--all`, and `--json`. |
| `ytq remove <target>` | `d` | `rm`, `delete` | Delete. Removes item by ID or URL matching. |
| `ytq fetch [target]` | `f` | | Fetch video metadata from YouTube Data API v3. Supports `--json`. |
| `ytq history` | | | Show queue event history, oldest first. Supports `--json`. |
| `ytq stats` | `s` | | Metrics. Shows current-year viewing statistics by default. Supports `--wrapped`, `--all-time`, `--week`, `--month`, `--year`, `--from`, `--to`, `--source`. |
| `ytq config <key> <value>` | `c` | | Settings. Keys: `mode`, `offline`, `youtube_api_key`. |
| `ytq info` | `i` | | Debug. Prints the exact paths where your data is stored. Supports `--json`. |

## Search and Choose a Video

Search is local and non-destructive. It matches a literal, case-insensitive
substring in video IDs, cached titles, or cached channel names. Cached metadata
is displayed even in offline mode; no search or selection command fetches data.

```bash
ytq search "rust"
ytq search "sqlite" --channel "Tech Talks"
ytq search --category tech --max-duration 10m
ytq search "rust" --limit 50
ytq search "rust" --all
```

Use the same constraints when opening a video:

```bash
# Random tech video no longer than 30 minutes
ytq random --category tech --max-duration 30m

# Next matching tech video in your configured queue/stack order
ytq play --category tech --max-duration 30m

# Only have ten minutes?
ytq random --category tech --max-duration 10m
ytq next --channel "Web Dev Simplified" --max-duration 10m
```

Preview or browse with the same filters. Neither command changes the queue:

```bash
# The next five videos of ten minutes or less. The first row is what `play` with
# the same filters would open.
ytq peek 5 --max-duration 10m

# Every queued tech video up to 30 minutes, oldest first
ytq list --category tech --max-duration 30m
```

Shared filters for `list`, `peek`, `search`, `next` (including `play`/`watch`/`open`), and `random`. Each flag behaves the same on all of them:

| Flag | Matching behavior |
|------|-------------------|
| `--category CATEGORY` | YouTube category ID, exact cached name, or unambiguous partial name. `tech` matches Science & Technology; `28` works without a category-name cache. Ambiguous names report the matching categories. |
| `--channel CHANNEL` | Case-insensitive literal substring of the cached channel name. |
| `--max-duration DURATION` | Inclusive duration ceiling. Accepts positive whole numbers with `s`, `m`, or `h`, such as `90s`, `10m`, `30m`, or `1h`. |
| `--min-duration DURATION` | Inclusive duration floor, in the same format. Combine it with `--max-duration` for a range; a minimum above the maximum is an error. |
| `--source NAME[,NAME...]` | Comma-separated source names recorded with `ytq add --source NAME` or `ytq source import`. Use `unknown` for videos with no recorded source. Names are 1–32 characters of `a-z`, `0-9`, `-`, and `_` (lowercased); `unknown` is reserved on `add`. Each video keeps its earliest recorded source, even after leaving the queue. An unrecorded name fails and lists the recorded sources. |

All supplied filters must match. Missing/unavailable metadata cannot satisfy a
metadata constraint, and zero/unknown durations cannot satisfy a time budget.
The budget describes the video's full duration, not measured playback time.
Duration flags decide which videos qualify. They are separate from result
counts, which apply after filtering.
Run `ytq fetch` explicitly to enrich missing metadata (requires online features).

Without a query, search browses matching videos. `next` skips nonmatches without
removing or reordering them. `random` samples uniformly among matching videos.
A specific `next <target>` must also satisfy any supplied filters. If no video
matches, nothing is opened or removed.

### Result Counts

`list`, `peek`, and `search` share the same count flags:

| Flag | Behavior |
|------|----------|
| `--limit N` | Show at most N videos. Cannot be combined with `--all`. |
| `--all` | Show every matching video, with no count cap. On `list`, which already shows everything, it deliberately does nothing, so scripts can pass it to any of the three. |

Each command keeps its own default and order: `list` shows all, oldest first;
`peek` shows 1 and `search` shows 20, both in your configured queue/stack order.
`peek N` is shorthand for choosing the count, and cannot be combined with either
flag.

When `--limit` or `search`'s default cap hides results, a notice goes to stderr,
so redirected output holds only the table. Bare `peek` and `peek N` stay silent,
since seeing just the next few is what they are for. `list --limit N` keeps the
full count in its header.

### Importing Sources

`ytq source import` labels videos that were added without `--source`. It reads
one JSON object per line from stdin:

```json
{"id":"dQw4w9WgXcQ","source":"tabs","at":"2026-01-15T12:00:00Z"}
```

`id` is an 11-character video ID, `source` follows the `ytq add --source` naming
rules, and `at` is an RFC 3339 timestamp saying when that source added the video.

- Each video keeps the source with the earliest `at`, whether that is already
  recorded or in the input. When times are equal, the recorded source stays, and
  otherwise the first line wins.
- Every line is checked before anything is written. A bad line stops the import
  with exit status 1 and an error naming its line number. Blank lines are skipped.
- It prints how many videos it labeled and how many it left unchanged because they
  already had a source from the same time or earlier. Repeating an import is safe.
- It only records sources. It never adds videos to the queue, and it also labels
  videos that already left it.

ytq does not read other tools' files itself. These commands turn
[youtube-tab-manager](https://github.com/jrzimmerman/youtube-tab-manager) records
into import lines with [jq](https://jqlang.org/), in any order. Run the log
commands from the youtube-tab-manager folder:

```bash
# Seeded videos, each with the seeder's own source name
jq -c 'select(.video_id and .outcome == "added")
  | {id: .video_id, source, at: .ts}' \
  ~/.local/share/youtube-tab-manager/seed-ledger.jsonl | ytq source import

# Tab manager and Takeout logs. Dry runs also log "added", so keep only adds from
# sessions that started with dry_run "false"; fromjson? skips malformed lines.
live_adds() {
  jq -cRn --arg source "$1" 'foreach (inputs | fromjson? | objects) as $row ({};
    if $row.event == "session_start" and $row.dry_run == "false"
    then .[$row.session_id] = true else . end;
    select(.[$row.session_id] and $row.event == "add"
      and $row.result == "added" and $row.status == "success")
    | {id: $row.video_id, source: $source, at: $row.timestamp})'
}
cat logs/session_*.jsonl | live_adds tabs | ytq source import
cat logs/import_*.jsonl | live_adds takeout | ytq source import
```

### Exit Codes

A flag, count, or query value that is wrong on its face, such as `--limit 0`,
`peek 0`, `--max-duration 30`, `--channel ""`, `search ""`, `add --source unknown`,
or `--year 26`, exits with status 2, as does any other usage error such as combining
`--limit` with `--all`. A failure that depends on saved state or on two flags
together, such as an unknown `--category`, an unrecorded `--source`, or `--from`
later than `--to`, exits with status 1, and so do malformed video IDs or URLs and
bad config values.

### Machine-Readable Output (`--json`) and Batch Add

`add`, `list`, `peek`, `search`, `fetch`, `info`, and `history` accept an opt-in
`--json` flag that writes **JSON Lines** (one JSON object per line) to stdout.
Human-readable text stays the default and never switches automatically when
stdout is piped.

```bash
# Add a single video or a batch from stdin
ytq add --json dQw4w9WgXcQ
printf 'dQw4w9WgXcQ\njNQXAC9IVRw\n' | ytq add - --json

# Query queued videos, info, metadata fetches, and history
ytq list --json | jq -r .id
ytq peek 5 --json
ytq search "rust" --json
ytq fetch --json
ytq info --json
ytq history --json
```

Output shapes:

- `ytq add --json <input>`: `{"input","id","url","added_at","status"}` with
  `status` set to `"added"` or `"already_queued"`. Text-only hints are omitted.
- `ytq add -` (with or without `--json`, and optionally `--source NAME`): reads
  one URL or video ID per line from stdin, skipping blank lines, and emits one
  result per line in input order after committing the queue row and event together. When
  `--source NAME` is given, it is recorded for every newly queued video in the
  batch that does not already have a source. Invalid lines get `"status":"invalid"`
  with an `"error"` message while later lines continue; the command exits with
  status 1 if any line was invalid. Database or history errors stop the batch
  with an error on stderr and exit status 1.
- `ytq list --json`, `ytq peek --json`, `ytq search --json`: share one row shape
  `{"id","url","added_at","metadata"}` where `metadata` is `null` until fetched
  and otherwise holds every cached field including `unavailable`. Empty results
  print zero lines; text headers and stderr "more matches" notices are omitted.
- `ytq fetch --json`: emits `{"id","result"}` (`"fetched"`, `"unavailable"`, or
  `"kept"`) per requested video as each API batch is saved, so a failure partway
  keeps the saved lines on stdout before exiting 1 with an error on stderr.
- `ytq info --json`: prints one JSON object with `paths` (`config`, `database`,
  `categories`, `history`), `counts` (`queue`, `metadata`, `history`), and `config`
  (`mode`, `offline`, `api_key_set`). Both `database` and `history` point to
  `ytq.db`. The API key itself is never printed.
- `ytq history --json`: streams every history event (`timestamp`, `action`,
  `video_id`, `time_in_queue_sec`) from SQLite, oldest first.

Errors that stop a command stay plain text on stderr with exit status 1.

**Stability contract:** JSON fields are only ever added, never renamed or
removed, so companion scripts can rely on existing keys across releases.

## Configuration

Your preferences live in `config.json`. You can modify them via the CLI.

### Queue Mode

**Switch to "Stack" Mode (LIFO)** - Watch the most recently added video first.

```bash
ytq config mode stack
```

**Switch back to "Queue" Mode (FIFO)**

```bash
ytq config mode queue
```

### Online Features (Optional)

ytq is **offline by default** - no network requests are made unless you explicitly enable online features.

**Enable online features:**

```bash
ytq config offline false
```

**Set your YouTube Data API v3 key:**

```bash
ytq config youtube_api_key YOUR_KEY_HERE
```

Or use an environment variable (takes precedence over config):

```bash
export YOUTUBE_DATA_API_KEY=YOUR_KEY_HERE
```

### Fetching Metadata

When online features are enabled, the `fetch` command retrieves video metadata (title, channel, duration, tags, etc.) from the YouTube Data API v3.

```bash
# Fetch metadata for all queue videos missing metadata
ytq fetch

# Fetch with a limit (useful for testing); a note on stderr says how many were skipped
ytq fetch --limit 5

# Fetch for a specific video (force-refresh)
ytq fetch dQw4w9WgXcQ

# Fetch for multiple videos (comma-separated, force-refresh)
ytq fetch dQw4w9WgXcQ,jNQXAC9IVRw

# Fetch for all videos (queue + history)
ytq fetch --queue --history

# Fetch for history videos only
ytq fetch --history

# Force refresh video categories
ytq fetch --refresh-categories
```

Plain `ytq fetch` also looks up a video again when its cached duration is 0 seconds and its last lookup is more than a day old. YouTube reports live and upcoming videos as 0 seconds until the stream ends. If a lookup returns nothing for a video, its cached metadata is kept.

Metadata is stored in the `metadata` table inside `ytq.db`, keeping reads indexed and writes fast. Video categories are cached in `categories.json` and only fetched on first run (or with `--refresh-categories`).

When cached metadata is available, `list`, `peek`, and `search` show enriched output with video titles, channels, and durations, even in offline mode:

```
4 videos in queue:
  #    ID            Title                                Channel         Duration  Added
  1    dQw4w9WgXcQ   Never Gonna Give You Up (Officia...  Rick Astley     3:34      2026-02-14 10:30
  2    jNQXAC9IVRw   Me at the zoo                        jawed           0:19      2026-02-13 09:15
  3    abc12345678   (run `ytq fetch`)                                              2026-02-12 08:00
  4    def12345678   (run `ytq fetch`)                                              2026-02-11 07:00
```

### Statistics

ytq tracks your queue behavior and viewing patterns. The `stats` command shows a summary of your activity:

```bash
# Current-year overview
ytq stats

# All-time overview
ytq stats --all-time

# Full "wrapped" deep dive with charts and leaderboards
ytq stats --wrapped
```

**Time filtering** lets you scope stats to any period:

```bash
ytq stats --week                          # Last 7 days
ytq stats --month                         # Last 30 days
ytq stats --month 2026-01                 # Specific month
ytq stats --year                          # Last 365 days
ytq stats --year 2025                     # Specific year
ytq stats --from 2025-06-01 --to 2025-12-31  # Custom range
ytq stats --wrapped --year 2025           # Combine with --wrapped
```

Years need all four digits. Months and days can be unpadded, so `2026-1` and
`2026-1-5` work.

**Source filtering** limits stats to videos from the sources you name. It works
with every period flag and with `--wrapped`, and the report header names the
filter:

```bash
ytq stats --source tabs                   # One source, current year
ytq stats --source tabs,takeout --all-time  # Several sources together
ytq stats --source unknown --wrapped      # Videos with no recorded source
```

The names follow the same rules as the shared `--source` filter: an unrecorded
name fails and lists the recorded sources. Each video counts under its one
recorded source, so videos labeled later by `ytq source import` move out of
`unknown`.

`ytq stats --all` and `ytq fetch --all` are deprecated spellings of
`ytq stats --all-time` and `ytq fetch --queue --history`. They still work, with a
warning on stderr.

**Basic stats** (always available from the event log):
- First-time additions and re-additions
- Unique videos opened and total viewing sessions
- Queue exits opened versus removed without opening, without claiming completion
- Average time in queue before the first open
- Most active day of week and queue depth

A pop records an open, not proof that a video was finished. Opening a re-added
video creates another viewing session but never infers a rewatch. Unique-video
statistics count each video ID only on its first lifetime open.

**Wrapped stats** (`--wrapped` flag adds):
- Monthly activity bar charts for first additions, re-additions, and viewing sessions
- Viewing-session time-of-day distribution (morning/afternoon/evening/night)
- Busiest day and longest viewing-session streak
- Top channels and category breakdown with bar charts
- Top tags, queue-exit behavior, queue throughput
- Longest/shortest videos, fastest/slowest time-to-first-open

When metadata is available (via `ytq fetch --history`), stats are enriched with total video duration, channel rankings, categories, tags, and video durations. Duration is not presented as time actually watched because ytq cannot observe completion. Without metadata, core event-log stats still work - no network requests are ever made by `stats`.

See [`STATS.md`](STATS.md) for precise event semantics, the real-usage review,
and candidate Wrapped insights.

## Data Storage

ytq uses platform-specific paths for data storage. Run `ytq info` to see where your data lives.

| File | Purpose |
|------|---------|
| `config.json` | User configuration (mode, offline, API key) |
| `ytq.db` | SQLite database holding the queue, metadata, video sources, and event history |
| `categories.json` | YouTube video category lookup table |
| `history/*.jsonl` | Legacy monthly logs; kept unchanged after import |

Queue changes and their events now commit together in `ytq.db`. `next` and
`random` keep the video in place while the browser launches. If the launch fails
or ytq is interrupted before the final commit, the video stays queued with no
`Watched` event. Automatic selection skips an interrupted opening for up to 60
seconds; `ytq next ID` can retry it immediately. `Watched` records a successful
browser handoff, not completed playback.

The first database open with schema version 3 imports legacy `history/*.jsonl`
in one transaction. A malformed line stops the command and identifies the file
and line; correct the line and retry. The migration changes no legacy files,
and new events are written only to SQLite. To back up both queue and history,
stop all ytq processes and copy `ytq.db` and its `ytq.db-wal` file, if present,
together. Alternatively, use SQLite's `.backup` command to create a consistent
backup. Older ytq versions cannot open the migrated database.

`config.json` can hold your API key, so it is created with owner-only permissions (`0600`) on Unix. Both `config.json` and `categories.json` are written atomically — a crash mid-write leaves the previous file intact rather than truncating it.

### Overriding the storage locations

Two environment variables override the platform defaults. They are useful for sandboxing, for keeping separate queues, and for testing against throwaway data:

| Variable | Overrides |
|----------|-----------|
| `YTQ_CONFIG_DIR` | Directory holding `config.json` |
| `YTQ_DATA_DIR` | Directory holding `ytq.db`, `categories.json`, and any legacy `history/` |

```bash
# Run against a scratch queue without touching your real one
YTQ_DATA_DIR=/tmp/ytq-scratch YTQ_CONFIG_DIR=/tmp/ytq-scratch ytq list
```

Unset or empty values fall back to the platform defaults. Run `ytq info` to confirm which paths are in effect.

## Development

Want to hack on `ytq`?

```bash
# Fast compile check
cargo check

# Build
cargo build
cargo build --release

# Format code
cargo fmt
cargo fmt --check

# Lint
cargo clippy -- -W clippy::all

# Match CI locally
cargo clippy -- -D warnings

# Run the test suite
cargo test

# List all tests
cargo test -- --list

# Run a single test by name fragment
cargo test valid_video_id_direct
cargo test basic_stats_counts

# Run tests in one module
cargo test youtube::tests
cargo test stats::tests

# Show test stdout
cargo test valid_video_id_direct -- --nocapture

# Run locally without installing
cargo run -- list
cargo run -- add https://www.youtube.com/watch?v=dQw4w9WgXcQ
```

CI runs the full test and Clippy suites on the latest stable Rust and checks formatting:

```bash
cargo test --locked --all-targets --all-features
cargo fmt --check
cargo clippy --locked --all-targets --all-features -- -D warnings
```

Before opening a PR, run:

```bash
cargo fmt
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
```

## Uninstallation

To remove `ytq` and all associated data, follow these steps. Windows users may need to adjust paths.

1. Remove the binary:

```bash
cargo uninstall ytq
```

2. Clear your data and history (run `ytq info` to confirm these paths first):

```bash
rm -rf ~/.local/share/ytq
rm -rf ~/.config/ytq
```
