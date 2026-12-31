//! End-to-end tests that drive the real `ytq` binary.
//!
//! The unit tests inside `src/` cover parsing, stats, and storage in isolation,
//! but every function in `commands.rs` resolves its own paths and prints its own
//! output, so it can only be exercised through the built binary. `YTQ_CONFIG_DIR`
//! and `YTQ_DATA_DIR` keep each test on a private directory so these never touch
//! the developer's real queue.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

/// A private config/data directory pair, removed on drop.
struct TestEnv {
    root: PathBuf,
}

impl TestEnv {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("ytq-cli-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        Self { root }
    }

    fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ytq"));
        cmd.env("YTQ_CONFIG_DIR", self.config_dir())
            .env("YTQ_DATA_DIR", self.data_dir())
            // Keep assertions free of ANSI escapes.
            .env("NO_COLOR", "1");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// Runs a command expected to succeed and returns its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "`ytq {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs a command expected to fail and returns its stderr.
    fn err(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            !output.status.success(),
            "`ytq {}` unexpectedly succeeded",
            args.join(" ")
        );
        String::from_utf8(output.stderr).unwrap()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn video_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn searchable_queue(env: &TestEnv) {
    for id in [
        "aaaaaaaaaa1",
        "bbbbbbbbbb2",
        "cccccccccc3",
        "dddddddddd4",
        "eeeeeeeeee5",
    ] {
        env.ok(&["add", id]);
    }
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    for (id, title, channel, category, seconds) in [
        (
            "aaaaaaaaaa1",
            "Rust in ten minutes",
            "École Tech",
            "28",
            600,
        ),
        ("bbbbbbbbbb2", "Rust deep dive", "Tech Talks", "28", 1801),
        ("cccccccccc3", "A music lesson", "Music School", "10", 300),
        (
            "dddddddddd4",
            "Rust in thirty minutes",
            "Tech Talks",
            "28",
            1800,
        ),
    ] {
        db.execute(
            "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
             published_at, category_id, tags, fetched_at, unavailable)
             VALUES (?1, ?2, ?3, 'UCtest', '', ?4, '2026-01-01T00:00:00Z', ?5, '[]', '2026-01-01T00:00:00Z', 0)",
            rusqlite::params![id, title, channel, seconds, category],
        ).unwrap();
    }
    fs::write(
        env.data_dir().join("categories.json"),
        r#"{"28":"Science & Technology","10":"Music","24":"Entertainment"}"#,
    )
    .unwrap();
}

#[test]
fn search_uses_cached_titles_channels_and_ids_even_offline() {
    let env = TestEnv::new("search");
    searchable_queue(&env);
    let output = env.ok(&["search", "RUST"]);
    assert!(output.contains("3 matching video(s)"), "{output}");
    assert!(output.contains("Rust in ten minutes"), "{output}");
    assert!(!output.contains("A music lesson"), "{output}");
    assert!(env.ok(&["search", "ÉCOLE"]).contains("aaaaaaaaaa1"));
    assert!(
        env.ok(&["search", "eeeeeeeeee5"])
            .contains("metadata not cached")
    );
    assert!(env.ok(&["list"]).contains("Rust in ten minutes"));
    assert!(env.ok(&["peek"]).contains("Rust in ten minutes"));
    assert!(
        env.ok(&["search", "not present"])
            .contains("No matching videos")
    );
    assert!(env.ok(&["list"]).contains("5 videos in queue"));
    assert!(!output.contains("run `ytq fetch`"));
}

#[test]
fn cached_titles_use_terminal_width_for_column_alignment() {
    use unicode_width::UnicodeWidthStr;
    let env = TestEnv::new("search-width");
    searchable_queue(&env);
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute(
        "UPDATE metadata SET title = ?1, channel = 'Marker Channel' WHERE id = 'aaaaaaaaaa1'",
        [format!("⚡️ Rust {}", "界".repeat(40))],
    )
    .unwrap();
    db.execute(
        "UPDATE metadata SET title = 'Rust', channel = 'Marker Channel' WHERE id = 'dddddddddd4'",
        [],
    )
    .unwrap();
    let output = env.ok(&["search", "rust", "--max-duration", "30m"]);
    let columns: Vec<_> = output
        .lines()
        .filter_map(|line| {
            line.find("Marker Channel")
                .map(|index| line[..index].width())
        })
        .collect();
    assert_eq!(columns.len(), 2, "{output}");
    assert_eq!(columns[0], columns[1], "{output}");
}

#[test]
fn search_combines_filters_and_respects_limits_and_stack_order() {
    let env = TestEnv::new("search-filters");
    searchable_queue(&env);
    let output = env.ok(&[
        "search",
        "rust",
        "--category",
        "tech",
        "--max-duration",
        "30m",
    ]);
    assert!(output.contains("2 matching video(s)"), "{output}");
    assert!(output.find("aaaaaaaaaa1").unwrap() < output.find("dddddddddd4").unwrap());
    assert!(!output.contains("bbbbbbbbbb2"));
    env.ok(&["config", "mode", "stack"]);
    let output = env.ok(&[
        "search",
        "--category",
        "28",
        "--max-duration",
        "30m",
        "--limit",
        "1",
    ]);
    assert!(output.contains("dddddddddd4"), "{output}");
    assert!(!output.contains("aaaaaaaaaa1"));
    let all = env.ok(&["search", "--all"]);
    assert!(all.contains("5 matching video(s)"), "{all}");
    let channel = env.ok(&["search", "--channel", "ÉCOLE", "--max-duration", "10m"]);
    assert!(channel.contains("1 matching video(s)"), "{channel}");
    assert!(channel.contains("aaaaaaaaaa1"));
}

#[test]
fn selection_rejects_invalid_filters_and_never_pops_nonmatches() {
    let env = TestEnv::new("selection-invalid");
    searchable_queue(&env);
    for command in ["search", "random", "play"] {
        assert!(
            env.err(&[command, "--max-duration", "0m"])
                .contains("positive")
        );
        assert!(
            env.err(&[command, "--category", "unknown"])
                .contains("unknown category")
        );
        assert!(
            env.err(&[command, "--category", "i"])
                .contains("ambiguous category")
        );
        assert!(
            env.ok(&[command, "--max-duration", "1s"])
                .contains("No matching videos")
        );
    }
    assert!(env.err(&["search", " "]).contains("must not be empty"));
    assert!(
        env.err(&["search", "--channel", " "])
            .contains("must not be empty")
    );
    assert!(env.err(&["search", "--limit", "0"]).contains("error:"));
    assert!(
        env.err(&["search", "--all", "--limit", "1"])
            .contains("cannot be used")
    );
    let missing = env.err(&["play", "fffffffffff"]);
    assert!(missing.contains("not found in queue"), "{missing}");
    assert!(!missing.contains("filters"), "{missing}");
    assert!(
        env.err(&["play", "bbbbbbbbbb2", "--max-duration", "30m"])
            .contains("does not match filters")
    );
    assert!(env.ok(&["list"]).contains("5 videos in queue"));
    assert!(
        env.ok(&["stats", "--all-time"])
            .contains("Viewing Sessions:      0")
    );
}

// Linux's open crate invokes launchers through PATH. Replace all launchers so
// the real CLI can exercise successful/failed launches without opening a browser.
// macOS uses an absolute /usr/bin/open path, so it cannot use this fixture.
#[cfg(target_os = "linux")]
fn browser_command(env: &TestEnv, success: bool) -> Command {
    command_with_launchers(
        env,
        if success {
            "#!/bin/sh\nexit 0\n"
        } else {
            "#!/bin/sh\nexit 1\n"
        },
    )
}

#[cfg(target_os = "linux")]
fn command_with_launchers(env: &TestEnv, script: &str) -> Command {
    use std::os::unix::fs::PermissionsExt;
    let bin = env.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for launcher in ["xdg-open", "gio", "gnome-open", "kde-open"] {
        let path = bin.join(launcher);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = env.command();
    command.env("PATH", bin);
    command
}

// The launcher reports the URL it received, then waits for an explicit reply.
#[cfg(target_os = "linux")]
struct PausedLauncher(std::net::TcpListener);

#[cfg(target_os = "linux")]
impl PausedLauncher {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn command(&self, env: &TestEnv) -> Command {
        command_with_launchers(
            env,
            &format!(
                "#!/bin/bash\n[ \"${{0##*/}}\" = xdg-open ] || exit 1\nexec 3<>/dev/tcp/127.0.0.1/{} || exit 1\nprintf '%s\\n' \"$1\" >&3\nread -r release <&3\n",
                self.0.local_addr().unwrap().port(),
            ),
        )
    }

    fn accept(&self) -> (String, std::net::TcpStream) {
        use std::io::{BufRead, BufReader, ErrorKind};
        use std::time::{Duration, Instant};
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            match self.0.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut url = String::new();
                    BufReader::new(&stream).read_line(&mut url).unwrap();
                    return (url.trim_end().into(), stream);
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock && Instant::now() < limit => {
                    std::thread::yield_now();
                }
                Err(err) => panic!("launcher did not connect: {err}"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_next_preserves_position_and_only_temporarily_holds_the_row() {
    use std::os::unix::process::ExitStatusExt;
    for signal in ["INT", "KILL"] {
        let env = TestEnv::new("interrupted-next");
        let first = "dQw4w9WgXcQ";
        let second = "jNQXAC9IVRw";
        env.ok(&["add", "--source", "tabs", first]);
        env.ok(&["add", second]);
        let queue = env.ok(&["list", "--json"]);
        let history = env.ok(&["history", "--json"]);
        let launcher = PausedLauncher::new();
        let mut child = launcher
            .command(&env)
            .arg("next")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let (url, launch) = launcher.accept();
        assert_eq!(url, video_url(first));
        let status = Command::new("/bin/kill")
            .args(["-s", signal, &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            child.wait().unwrap().signal(),
            Some(if signal == "INT" { 2 } else { 9 })
        );
        drop(launch);
        assert_eq!(env.ok(&["list", "--json"]), queue);
        assert_eq!(env.ok(&["history", "--json"]), history);

        for command in ["next", "random"] {
            let held = browser_command(&env, true)
                .args([command, "--source", "tabs"])
                .output()
                .unwrap();
            assert!(held.status.success(), "{held:?}");
            let text = String::from_utf8(held.stdout).unwrap();
            assert!(
                text.contains(&format!("Video {first} is being opened")),
                "{text}"
            );
            assert!(text.contains("within 60 seconds"), "{text}");
            assert!(text.contains(&format!("ytq next {first}")), "{text}");
        }
        if signal == "KILL" {
            let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
            assert_eq!(
                db.execute(
                    "UPDATE queue SET opening_at = unixepoch() - 60 WHERE opening_at IS NOT NULL",
                    []
                )
                .unwrap(),
                1
            );
        }
        let mut retry = browser_command(&env, true);
        retry.arg("next");
        if signal == "INT" {
            retry.arg(first);
        }
        let output = retry.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(first),
            "{output:?}"
        );
        assert!(!env.ok(&["list", "--json"]).contains(first));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn simultaneous_next_commands_open_different_videos() {
    use std::io::Write;
    let env = TestEnv::new("simultaneous-next");
    env.ok(&["add", "dQw4w9WgXcQ"]);
    env.ok(&["add", "jNQXAC9IVRw"]);
    let before = env.ok(&["list", "--json"]);
    let launcher = PausedLauncher::new();
    let mut cmd = launcher.command(&env);
    cmd.arg("next").stdout(Stdio::null()).stderr(Stdio::piped());
    let first = cmd.spawn().unwrap();
    let (url1, mut launch1) = launcher.accept();
    let second = cmd.spawn().unwrap();
    let (url2, mut launch2) = launcher.accept();
    assert_eq!(url1, video_url("dQw4w9WgXcQ"));
    assert_eq!(url2, video_url("jNQXAC9IVRw"));
    assert_eq!(env.ok(&["list", "--json"]), before);
    for (child, launch) in [(first, &mut launch1), (second, &mut launch2)] {
        launch.write_all(b"released\n").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    assert!(env.ok(&["list", "--json"]).is_empty());
    let history = env.ok(&["history", "--json"]);
    assert_eq!(history.matches("\"Watched\"").count(), 2, "{history}");
}

#[cfg(target_os = "linux")]
#[test]
fn successful_open_survives_a_failed_explicit_retry() {
    use std::io::Write;
    let env = TestEnv::new("remarked-open");
    let id = "dQw4w9WgXcQ";
    env.ok(&["add", id]);
    let launcher = PausedLauncher::new();
    let mut command = launcher.command(&env);
    command
        .arg("next")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let first = command.spawn().unwrap();
    let (url, mut launch) = launcher.accept();
    assert_eq!(url, video_url(id));
    let launcher_received_at = jiff::Timestamp::now();

    let retry = command.arg(id).spawn().unwrap();
    let (url, failing_launch) = launcher.accept();
    assert_eq!(url, video_url(id));
    drop(failing_launch);
    let retry = retry.wait_with_output().unwrap();
    assert_eq!(retry.status.code(), Some(1), "{retry:?}");
    assert!(String::from_utf8_lossy(&retry.stderr).contains("failed to launch browser"));

    launch.write_all(b"released\n").unwrap();
    let first = first.wait_with_output().unwrap();
    assert!(first.status.success(), "{first:?}");
    assert!(env.ok(&["list", "--json"]).is_empty());
    let history = env.ok(&["history", "--json"]);
    assert_eq!(history.matches("\"Watched\"").count(), 1, "{history}");
    let watched: serde_json::Value = serde_json::from_str(history.lines().last().unwrap()).unwrap();
    assert_eq!(watched["action"], "Watched");
    let timestamp: jiff::Timestamp = watched["timestamp"].as_str().unwrap().parse().unwrap();
    assert!(timestamp <= launcher_received_at, "{history}");
}

#[cfg(target_os = "linux")]
#[test]
fn rejected_watch_keeps_queue_and_history_unchanged() {
    use std::io::Write;
    let env = TestEnv::new("watch-rollback");
    env.ok(&["add", "dQw4w9WgXcQ"]);
    env.ok(&["add", "jNQXAC9IVRw"]);
    let queue = env.ok(&["list", "--json"]);
    let history = env.ok(&["history", "--json"]);
    reject_history_inserts(&env);
    let launcher = PausedLauncher::new();
    let child = launcher
        .command(&env)
        .arg("next")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (url, mut launch) = launcher.accept();
    assert_eq!(url, video_url("dQw4w9WgXcQ"));
    launch.write_all(b"released\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("rejected history event"));
    assert_eq!(env.ok(&["list", "--json"]), queue);
    assert_eq!(env.ok(&["history", "--json"]), history);
}

#[cfg(target_os = "linux")]
#[test]
fn filtered_play_and_random_open_only_matches_and_record_history() {
    let env = TestEnv::new("filtered-open");
    searchable_queue(&env);
    for (command, expected) in [("play", "aaaaaaaaaa1"), ("random", "dddddddddd4")] {
        let output = browser_command(&env, true)
            .args([command, "--category", "tech", "--max-duration", "30m"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
    assert!(env.ok(&["list"]).contains("3 videos in queue"));
    assert!(
        env.ok(&["stats", "--all-time"])
            .contains("Viewing Sessions:      2")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn filtered_stack_play_restores_original_position_after_failed_launch() {
    let env = TestEnv::new("filtered-restore");
    searchable_queue(&env);
    env.ok(&["config", "mode", "stack"]);
    let before = env.ok(&["list"]);
    let output = browser_command(&env, false)
        .args(["next", "--category", "tech", "--max-duration", "30m"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("dddddddddd4"));
    assert_eq!(env.ok(&["list"]), before);
    assert!(
        env.ok(&["stats", "--all-time"])
            .contains("Viewing Sessions:      0")
    );
    let output = browser_command(&env, true)
        .args(["watch", "--category", "tech", "--max-duration", "30m"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("dddddddddd4"));
}

// A reader that has gone away, as in `ytq next | true`, used to lose the video:
// the row was removed, then printing "Opening:" exited before the browser
// opened or history was written. The video must stay queued instead.
#[test]
fn next_and_random_keep_the_video_when_stdout_is_closed() {
    for command in ["next", "random"] {
        let env = TestEnv::new("closed-stdout");
        env.ok(&["add", "dQw4w9WgXcQ"]);
        env.ok(&["add", "aaaaaaaaaa1"]);
        let before = env.ok(&["list"]);

        // Closing the read end before spawning makes the first write fail with
        // EPIPE every time, with no race against the child.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        // On Linux, stand-in launchers record a launch as success, so a
        // regression that opens anyway shows up as a missing queue row rather
        // than a real browser window.
        #[cfg(target_os = "linux")]
        let mut cmd = browser_command(&env, true);
        #[cfg(not(target_os = "linux"))]
        let mut cmd = env.command();
        let output = cmd
            .arg(command)
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "`ytq {command}`: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(env.ok(&["list"]), before, "`ytq {command}`");
        let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
        let held: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM queue WHERE opening_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(held, 0, "{command} left a video temporarily unavailable");
        let history = env.ok(&["history", "--json"]);
        assert_eq!(history.matches("\"Queued\"").count(), 2, "{history}");
        assert!(
            !history.contains("\"Watched\""),
            "`ytq {command}` recorded a watch it did not open: {history}"
        );
    }
}

/// `searchable_queue` plus a tombstoned row, with timestamps fixed so that the
/// rendered tables can be compared byte for byte (run with `TZ=UTC`).
fn golden_queue(env: &TestEnv) {
    searchable_queue(env);
    env.ok(&["add", "ffffffffff6"]);
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute(
        "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
         published_at, category_id, tags, fetched_at, unavailable)
         VALUES ('ffffffffff6', '', '', '', '', 0, '2026-01-01T00:00:00Z', '', '[]', '2026-01-01T00:00:00Z', 1)",
        [],
    )
    .unwrap();
    db.execute("UPDATE queue SET added_at = '2026-01-02T03:04:05Z'", [])
        .unwrap();
}

fn utc_stdout(env: &TestEnv, args: &[&str]) -> String {
    let output = env.command().env("TZ", "UTC").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// youtube-tab-manager parses these commands' human-readable output. Changing
// any of these bytes requires coordinating a change in that repository.
#[test]
fn bare_list_and_peek_output_is_unchanged() {
    let env = TestEnv::new("golden");
    golden_queue(&env);

    assert_eq!(
        utc_stdout(&env, &["list"]),
        concat!(
            "6 videos in queue:\n",
            "  #    ID            Title                              Channel       Duration  Added\n",
            "  1    aaaaaaaaaa1   Rust in ten minutes                École Tech    10:00     2026-01-02 03:04\n",
            "  2    bbbbbbbbbb2   Rust deep dive                     Tech Talks    30:01     2026-01-02 03:04\n",
            "  3    cccccccccc3   A music lesson                     Music School  5:00      2026-01-02 03:04\n",
            "  4    dddddddddd4   Rust in thirty minutes             Tech Talks    30:00     2026-01-02 03:04\n",
            "  5    eeeeeeeeee5   (metadata not cached)                                      2026-01-02 03:04\n",
            "  6    ffffffffff6   (unavailable - consider `ytq rm`)                          2026-01-02 03:04\n",
        )
    );
    assert_eq!(
        utc_stdout(&env, &["peek"]),
        concat!(
            "Next 1 video(s) (Queue mode):\n",
            "  #    ID            Title                Channel     Duration  Added\n",
            "  1    aaaaaaaaaa1   Rust in ten minutes  École Tech  10:00     2026-01-02 03:04\n",
        )
    );
    assert_eq!(
        utc_stdout(&env, &["peek", "2"]),
        concat!(
            "Next 2 video(s) (Queue mode):\n",
            "  #    ID            Title                Channel     Duration  Added\n",
            "  1    aaaaaaaaaa1   Rust in ten minutes  École Tech  10:00     2026-01-02 03:04\n",
            "  2    bbbbbbbbbb2   Rust deep dive       Tech Talks  30:01     2026-01-02 03:04\n",
        )
    );

    env.ok(&["config", "mode", "stack"]);
    assert_eq!(
        utc_stdout(&env, &["list"]),
        concat!(
            "6 videos in queue:\n",
            "  #    ID            Title                              Channel       Duration  Added\n",
            "  1    aaaaaaaaaa1   Rust in ten minutes                École Tech    10:00     2026-01-02 03:04\n",
            "  2    bbbbbbbbbb2   Rust deep dive                     Tech Talks    30:01     2026-01-02 03:04\n",
            "  3    cccccccccc3   A music lesson                     Music School  5:00      2026-01-02 03:04\n",
            "  4    dddddddddd4   Rust in thirty minutes             Tech Talks    30:00     2026-01-02 03:04\n",
            "  5    eeeeeeeeee5   (metadata not cached)                                      2026-01-02 03:04\n",
            "  6    ffffffffff6   (unavailable - consider `ytq rm`)                          2026-01-02 03:04\n",
        )
    );
    assert_eq!(
        utc_stdout(&env, &["peek", "20"]),
        concat!(
            "Next 6 video(s) (Stack mode):\n",
            "  #    ID            Title                              Channel       Duration  Added\n",
            "  1    ffffffffff6   (unavailable - consider `ytq rm`)                          2026-01-02 03:04\n",
            "  2    eeeeeeeeee5   (metadata not cached)                                      2026-01-02 03:04\n",
            "  3    dddddddddd4   Rust in thirty minutes             Tech Talks    30:00     2026-01-02 03:04\n",
            "  4    cccccccccc3   A music lesson                     Music School  5:00      2026-01-02 03:04\n",
            "  5    bbbbbbbbbb2   Rust deep dive                     Tech Talks    30:01     2026-01-02 03:04\n",
            "  6    aaaaaaaaaa1   Rust in ten minutes                École Tech    10:00     2026-01-02 03:04\n",
        )
    );

    let empty = TestEnv::new("golden-empty");
    assert_eq!(empty.ok(&["list"]), "Queue is empty.\n");
    assert_eq!(empty.ok(&["peek", "20"]), "Queue is empty.\n");
}

#[test]
fn companion_parses_list_and_finds_new_videos_in_peek_20() {
    let env = TestEnv::new("companion");
    golden_queue(&env);
    env.ok(&["config", "mode", "stack"]);
    env.ok(&["add", "gggggggggg7"]);

    // lib/ytq_helpers.sh: `ytq list | awk 'NR > 2 { print $2 }'`
    let list = env.ok(&["list"]);
    let ids: Vec<_> = list
        .lines()
        .skip(2)
        .map(|line| line.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "aaaaaaaaaa1",
            "bbbbbbbbbb2",
            "cccccccccc3",
            "dddddddddd4",
            "eeeeeeeeee5",
            "ffffffffff6",
            "gggggggggg7",
        ]
    );

    // youtube-tab-manager.sh verifies each new add with `ytq peek 20 | grep`.
    assert!(env.ok(&["peek", "20"]).contains("gggggggggg7"));
}

fn table_ids(output: &str) -> Vec<&str> {
    output
        .lines()
        .skip(2)
        .map(|line| line.split_whitespace().nth(1).unwrap())
        .collect()
}

#[test]
fn list_max_duration_is_an_inclusive_ceiling_and_stays_fifo_in_stack_mode() {
    let env = TestEnv::new("list-max-duration");
    searchable_queue(&env);

    for mode in ["queue", "stack"] {
        env.ok(&["config", "mode", mode]);
        let output = env.ok(&["list", "--max-duration", "30m"]);
        assert_eq!(
            output.lines().next().unwrap(),
            "3 of 5 videos in queue match:"
        );
        assert_eq!(
            table_ids(&output),
            ["aaaaaaaaaa1", "cccccccccc3", "dddddddddd4"]
        );
    }
}

#[test]
fn peek_max_duration_applies_before_the_count_in_mode_order() {
    let env = TestEnv::new("peek-max-duration");
    searchable_queue(&env);

    let output = env.ok(&["peek", "2", "--max-duration", "30m"]);
    assert_eq!(
        output.lines().next().unwrap(),
        "Next 2 matching video(s) (Queue mode):"
    );
    assert_eq!(table_ids(&output), ["aaaaaaaaaa1", "cccccccccc3"]);

    env.ok(&["config", "mode", "stack"]);
    let output = env.ok(&["peek", "2", "--max-duration", "30m"]);
    assert_eq!(
        output.lines().next().unwrap(),
        "Next 2 matching video(s) (Stack mode):"
    );
    assert_eq!(table_ids(&output), ["dddddddddd4", "cccccccccc3"]);

    // Fewer matches than requested shows what exists.
    let output = env.ok(&["peek", "20", "--max-duration", "5m"]);
    assert_eq!(table_ids(&output), ["cccccccccc3"]);
}

#[test]
fn filtered_list_and_peek_change_nothing_and_separate_no_match_from_empty() {
    let env = TestEnv::new("filtered-read-only");
    searchable_queue(&env);
    let before = env.ok(&["list"]);
    let stats_before = env.ok(&["stats", "--all-time"]);

    for args in [
        vec!["list", "--max-duration", "1s"],
        vec!["peek", "3", "--max-duration", "1s"],
    ] {
        assert_eq!(
            env.ok(&args),
            "No matching videos in queue (filters use cached metadata only).\n"
        );
    }
    env.ok(&["list", "--max-duration", "30m"]);
    env.ok(&["peek", "3", "--max-duration", "30m"]);
    assert_eq!(env.ok(&["list"]), before);
    assert_eq!(env.ok(&["stats", "--all-time"]), stats_before);

    let empty = TestEnv::new("filtered-empty");
    for args in [
        vec!["list", "--max-duration", "1s"],
        vec!["peek", "--max-duration", "1s"],
    ] {
        assert_eq!(empty.ok(&args), "Queue is empty.\n");
    }
}

#[test]
fn list_and_peek_filter_by_category_and_combine_with_duration() {
    let env = TestEnv::new("list-peek-category");
    searchable_queue(&env);

    for category in ["tech", "28", "Science & Technology"] {
        let output = env.ok(&["list", "--category", category]);
        assert_eq!(
            table_ids(&output),
            ["aaaaaaaaaa1", "bbbbbbbbbb2", "dddddddddd4"],
            "{category}"
        );
        let output = env.ok(&["peek", "2", "--category", category]);
        assert_eq!(
            table_ids(&output),
            ["aaaaaaaaaa1", "bbbbbbbbbb2"],
            "{category}"
        );
    }

    let filters = ["--category", "tech", "--max-duration", "30m"];
    let list = [&["list"], &filters[..]].concat();
    assert_eq!(table_ids(&env.ok(&list)), ["aaaaaaaaaa1", "dddddddddd4"]);
    env.ok(&["config", "mode", "stack"]);
    let peek = [&["peek"], &filters[..]].concat();
    assert_eq!(table_ids(&env.ok(&peek)), ["dddddddddd4"]);
}

#[test]
fn list_and_peek_filter_by_channel_substring() {
    let env = TestEnv::new("list-peek-channel");
    searchable_queue(&env);

    assert_eq!(
        table_ids(&env.ok(&["list", "--channel", "tech talks"])),
        ["bbbbbbbbbb2", "dddddddddd4"]
    );
    assert_eq!(
        table_ids(&env.ok(&["list", "--channel", "ÉCOLE"])),
        ["aaaaaaaaaa1"]
    );
    assert_eq!(
        table_ids(&env.ok(&["peek", "5", "--channel", "tech"])),
        ["aaaaaaaaaa1", "bbbbbbbbbb2", "dddddddddd4"]
    );

    // Every filter together on the same path.
    let all = [
        "--category",
        "tech",
        "--channel",
        "talks",
        "--max-duration",
        "30m",
    ];
    for command in ["list", "peek"] {
        let args = [&[command], &all[..]].concat();
        assert_eq!(table_ids(&env.ok(&args)), ["dddddddddd4"], "{command}");
    }
}

#[test]
fn min_duration_is_an_inclusive_floor_and_combines_into_a_range() {
    let env = TestEnv::new("min-duration");
    searchable_queue(&env);

    assert_eq!(
        table_ids(&env.ok(&["list", "--min-duration", "30m"])),
        ["bbbbbbbbbb2", "dddddddddd4"]
    );
    let range = ["--min-duration", "10m", "--max-duration", "30m"];
    assert_eq!(
        table_ids(&env.ok(&[&["list"], &range[..]].concat())),
        ["aaaaaaaaaa1", "dddddddddd4"]
    );
    assert_eq!(
        table_ids(&env.ok(&[&["peek", "1"], &range[..]].concat())),
        ["aaaaaaaaaa1"]
    );
    let search = env.ok(&[&["search"], &range[..]].concat());
    assert_eq!(table_ids(&search), ["aaaaaaaaaa1", "dddddddddd4"]);

    // A single exact duration is a valid range.
    assert_eq!(
        table_ids(&env.ok(&["list", "--min-duration", "5m", "--max-duration", "5m"])),
        ["cccccccccc3"]
    );
}

#[test]
fn a_corrupt_categories_cache_only_affects_category_names() {
    let env = TestEnv::new("corrupt-categories");
    searchable_queue(&env);
    fs::write(env.data_dir().join("categories.json"), "{broken").unwrap();

    env.ok(&["list"]);
    env.ok(&["peek"]);
    env.ok(&["search"]);
    env.ok(&["list", "--category", "28"]);
    env.ok(&["peek", "--category", "28"]);
    env.ok(&["search", "--category", "28"]);

    for command in ["list", "peek", "search", "next", "random"] {
        let error = env.err(&[command, "--category", "tech"]);
        assert!(error.contains("failed to parse"), "{command}: {error}");
    }
    assert_eq!(table_ids(&env.ok(&["list"])).len(), 5);
}

const SELECTORS: [&str; 5] = ["list", "peek", "search", "next", "random"];

// A shared flag must parse, match, and fail the same way on every command that
// accepts it. None of these cases reach a browser, so this runs on every OS.
#[test]
fn shared_filters_fail_identically_on_every_selector() {
    let populated = TestEnv::new("matrix-errors");
    searchable_queue(&populated);
    let empty = TestEnv::new("matrix-errors-empty");
    fs::write(
        empty.data_dir().join("categories.json"),
        r#"{"28":"Science & Technology","10":"Music","20":"Music Discussion"}"#,
    )
    .unwrap();
    fs::write(
        populated.data_dir().join("categories.json"),
        r#"{"28":"Science & Technology","10":"Music","20":"Music Discussion"}"#,
    )
    .unwrap();
    let before = populated.ok(&["list"]);

    for (filters, code, message) in [
        (
            vec!["--max-duration", "30"],
            2,
            "error: invalid value '30' for '--max-duration <DURATION>': expected a positive duration with unit s, m, or h (e.g. 30m)",
        ),
        (
            vec!["--min-duration", "0m"],
            2,
            "error: invalid value '0m' for '--min-duration <DURATION>': duration must be positive and fit in a 64-bit seconds count",
        ),
        (
            vec!["--category", "nosuch"],
            1,
            "error: unknown category 'nosuch'; use a YouTube category ID or run `ytq fetch` to cache category names",
        ),
        (
            vec!["--category", "mus"],
            1,
            "error: ambiguous category 'mus': Music (10), Music Discussion (20)",
        ),
        (
            vec!["--channel", " "],
            2,
            "error: invalid value ' ' for '--channel <CHANNEL>': must not be empty",
        ),
        (
            vec!["--category", " "],
            2,
            "error: invalid value ' ' for '--category <CATEGORY>': must not be empty",
        ),
        (
            vec!["--min-duration", "31m", "--max-duration", "30m"],
            1,
            "error: minimum duration must not exceed maximum duration",
        ),
    ] {
        for env in [&populated, &empty] {
            for command in SELECTORS {
                let args = [&[command], &filters[..]].concat();
                let output = env.run(&args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
                assert_eq!(stderr.lines().next(), Some(message), "{args:?}");
                assert!(output.stdout.is_empty(), "{args:?}");
            }
        }
    }
    assert_eq!(populated.ok(&["list"]), before);
}

const COUNT_ERROR: &str = "expected a whole number from 1 to 9223372036854775807";

// `--limit` and `peek [n]` share one parser, so a bad count fails the same way
// everywhere, including on `fetch`, and before any saved state is read.
#[test]
fn bad_counts_fail_identically_on_every_command_with_a_count() {
    let env = TestEnv::new("matrix-counts");
    searchable_queue(&env);
    let before = env.ok(&["list"]);

    for value in [
        "0",
        "abc",
        "1.5",
        "",
        "9223372036854775808",
        "18446744073709551615",
        "18446744073709551616",
    ] {
        for (args, name) in [
            (vec!["list", "--limit", value], "--limit <N>"),
            (vec!["peek", "--limit", value], "--limit <N>"),
            (vec!["search", "--limit", value], "--limit <N>"),
            (vec!["fetch", "--limit", value], "--limit <N>"),
            (vec!["peek", value], "[N]"),
        ] {
            let output = env.run(&args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
            assert_eq!(
                stderr.lines().next().unwrap(),
                format!("error: invalid value '{value}' for '{name}': {COUNT_ERROR}"),
                "{args:?}"
            );
            assert!(output.stdout.is_empty(), "{args:?}");
        }
    }
    assert_eq!(env.ok(&["list"]), before);
}

#[test]
fn the_largest_valid_count_works_on_every_command_with_a_count() {
    let env = TestEnv::new("matrix-count-max");
    searchable_queue(&env);
    let max = "9223372036854775807";

    for args in [
        vec!["list", "--limit", max],
        vec!["peek", "--limit", max],
        vec!["search", "--limit", max],
        vec!["peek", max],
    ] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}");
        assert_eq!(
            table_ids(&String::from_utf8_lossy(&output.stdout)).len(),
            5,
            "{args:?}"
        );
        assert!(output.stderr.is_empty(), "{args:?}");
    }
    // It parses on `fetch` too, which then stops at the offline check.
    assert!(
        env.err(&["fetch", "--limit", max])
            .contains("online features are disabled")
    );
}

#[test]
fn limit_all_and_the_peek_shorthand_are_mutually_exclusive() {
    let env = TestEnv::new("matrix-count-conflicts");
    searchable_queue(&env);

    for args in [
        vec!["list", "--all", "--limit", "1"],
        vec!["peek", "--all", "--limit", "1"],
        vec!["search", "--all", "--limit", "1"],
        vec!["peek", "1", "--limit", "1"],
        vec!["peek", "1", "--all"],
    ] {
        let output = env.run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains("cannot be used with"), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn limit_and_all_select_the_same_rows_with_each_commands_own_default_and_order() {
    let env = TestEnv::new("matrix-count-rows");
    searchable_queue(&env);
    env.ok(&["config", "mode", "stack"]);
    let newest = ["eeeeeeeeee5", "dddddddddd4"];
    let oldest = ["aaaaaaaaaa1", "bbbbbbbbbb2"];

    // `list` is always oldest first; the others follow the configured mode.
    assert_eq!(table_ids(&env.ok(&["list", "--limit", "2"])), oldest);
    assert_eq!(table_ids(&env.ok(&["peek", "--limit", "2"])), newest);
    assert_eq!(table_ids(&env.ok(&["search", "--limit", "2"])), newest);

    for args in [["list", "--all"], ["peek", "--all"], ["search", "--all"]] {
        assert_eq!(table_ids(&env.ok(&args)).len(), 5, "{args:?}");
    }

    // Filters apply before the count on every command.
    for base in ["list", "peek", "search"] {
        let args = [base, "--channel", "talks", "--limit", "1"];
        assert_eq!(table_ids(&env.ok(&args)).len(), 1, "{args:?}");
    }

    // Defaults stay per command: all, 1, and 20.
    assert_eq!(table_ids(&env.ok(&["list"])).len(), 5);
    assert_eq!(table_ids(&env.ok(&["peek"])).len(), 1);
    for i in 0..20 {
        env.ok(&["add", &format!("zzzzzzz{i:04}")]);
    }
    assert_eq!(table_ids(&env.ok(&["search"])).len(), 20);
    assert_eq!(table_ids(&env.ok(&["list"])).len(), 25);
}

#[test]
fn list_all_changes_nothing_and_list_limit_keeps_the_full_count_in_its_header() {
    let env = TestEnv::new("list-count");
    golden_queue(&env);
    assert_eq!(
        utc_stdout(&env, &["list", "--all"]),
        utc_stdout(&env, &["list"])
    );

    let limited = env.ok(&["list", "--limit", "2"]);
    assert_eq!(limited.lines().next().unwrap(), "6 videos in queue:");
    assert_eq!(table_ids(&limited).len(), 2);

    let limited = env.ok(&["list", "--limit", "1", "--channel", "talks"]);
    assert_eq!(
        limited.lines().next().unwrap(),
        "2 of 6 videos in queue match:"
    );
    assert_eq!(table_ids(&limited).len(), 1);
}

const MORE_MATCHES: &str = "More matches available; use --limit N or --all.\n";

// The notice goes to stderr whenever `--limit` or `search`'s default cap hides
// rows, and never pollutes stdout, so `ytq search > file` holds only data.
#[test]
fn truncation_notices_go_to_stderr_only_when_a_cap_hides_rows() {
    let env = TestEnv::new("matrix-notices");
    searchable_queue(&env);

    for (args, notice) in [
        (vec!["list", "--limit", "2"], true),
        (vec!["peek", "--limit", "2"], true),
        (vec!["search", "--limit", "2"], true),
        // Exactly enough rows hides nothing.
        (vec!["list", "--limit", "5"], false),
        (vec!["peek", "--limit", "5"], false),
        (vec!["search", "--limit", "5"], false),
        (vec!["list", "--all"], false),
        (vec!["peek", "--all"], false),
        (vec!["search", "--all"], false),
        (vec!["list"], false),
        // The queue is under `search`'s default cap.
        (vec!["search"], false),
        // Bare `peek` and `peek N` are for seeing just the next few.
        (vec!["peek"], false),
        (vec!["peek", "2"], false),
    ] {
        let output = env.run(&args);
        assert!(output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr, if notice { MORE_MATCHES } else { "" }, "{args:?}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("More matches"),
            "{args:?}"
        );
    }

    for i in 0..20 {
        env.ok(&["add", &format!("zzzzzzz{i:04}")]);
    }
    let output = env.run(&["search"]);
    assert_eq!(String::from_utf8_lossy(&output.stderr), MORE_MATCHES);
    assert_eq!(
        table_ids(&String::from_utf8_lossy(&output.stdout)).len(),
        20
    );
    assert!(env.run(&["list"]).stderr.is_empty());
    assert!(env.run(&["peek", "20"]).stderr.is_empty());
}

// The notice is printed before the first request. A dead proxy stops the run
// there, which keeps this test off the network.
#[test]
fn fetch_limit_notes_how_many_videos_it_skipped() {
    let env = TestEnv::new("fetch-notice");
    searchable_queue(&env);
    env.ok(&["config", "offline", "false"]);
    let fetch = |args: &[&str]| {
        env.command()
            .arg("fetch")
            .args(args)
            .env("YOUTUBE_DATA_API_KEY", "test-key")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap()
    };

    // `searchable_queue` leaves one video uncached. This makes two.
    env.ok(&["add", "ffffffffff6"]);
    let output = fetch(&["--limit", "1"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Note: 1 more video(s) not fetched because of --limit."),
        "{stderr}"
    );
    assert!(
        stderr.contains("failed to reach YouTube Data API"),
        "{stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("more video(s)"),
        "notice must stay off stdout"
    );

    let output = fetch(&["--limit", "2"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("not fetched because of"), "{stderr}");
    assert!(
        stderr.contains("failed to reach YouTube Data API"),
        "{stderr}"
    );
}

// One rule for bad values: exit 2 when the value is wrong on its face, exit 1
// when judging it takes saved state or two flags together.
#[test]
fn bad_values_follow_one_exit_code_rule() {
    let env = TestEnv::new("matrix-exit-codes");
    searchable_queue(&env);
    let before = env.ok(&["list"]);
    let month = "expected YYYY-MM with a four-digit year and a month from 1 to 12";
    let year = "expected a four-digit year (YYYY)";
    let date = "expected a real date as YYYY-MM-DD with a four-digit year";

    let mut face_values: Vec<(Vec<&str>, String)> = vec![
        (
            vec!["search", " "],
            "error: invalid value ' ' for '[QUERY]': must not be empty".to_string(),
        ),
        (
            vec!["search", ""],
            "error: invalid value '' for '[QUERY]': must not be empty".to_string(),
        ),
    ];
    for value in ["abc", "26-01", "2026", "2026-13", "2026-0", "2026-001"] {
        face_values.push((
            vec!["stats", "--month", value],
            format!("error: invalid value '{value}' for '--month [<YYYY-MM>]': {month}"),
        ));
    }
    for value in ["abc", "26", "0", "20266"] {
        face_values.push((
            vec!["stats", "--year", value],
            format!("error: invalid value '{value}' for '--year [<YYYY>]': {year}"),
        ));
    }
    for flag in ["--from", "--to"] {
        for value in ["nope", "26-01-01", "2026-01", "2026-02-30", ""] {
            face_values.push((
                vec!["stats", flag, value],
                format!("error: invalid value '{value}' for '{flag} <DATE>': {date}"),
            ));
        }
    }
    face_values.push((
        vec!["stats", "--month="],
        format!("error: invalid value '' for '--month [<YYYY-MM>]': {month}"),
    ));
    face_values.push((
        vec!["stats", "--year="],
        format!("error: invalid value '' for '--year [<YYYY>]': {year}"),
    ));

    for (args, message) in &face_values {
        let output = env.run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert_eq!(stderr.lines().next().unwrap(), message, "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }

    for (args, message) in [
        (
            vec!["stats", "--from", "2026-06-01", "--to", "2026-01-01"],
            "error: --from date must not be later than --to date",
        ),
        (
            vec!["list", "--min-duration", "31m", "--max-duration", "30m"],
            "error: minimum duration must not exceed maximum duration",
        ),
        (
            vec!["list", "--category", "nosuch"],
            "error: unknown category 'nosuch'; use a YouTube category ID or run `ytq fetch` to cache category names",
        ),
    ] {
        let output = env.run(&args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert_eq!(stderr.lines().next().unwrap(), message, "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }

    assert_eq!(env.ok(&["list"]), before);
}

#[test]
fn stats_dates_accept_unpadded_parts_and_bare_rolling_periods() {
    let env = TestEnv::new("stats-dates");

    for (args, period) in [
        (
            vec!["stats", "--month", "2026-1"],
            "2026-01-01 to 2026-01-31",
        ),
        (
            vec!["stats", "--month", "2026-01"],
            "2026-01-01 to 2026-01-31",
        ),
        (vec!["stats", "--year", "2025"], "2025-01-01 to 2025-12-31"),
        (vec!["stats", "--from", "2026-1-5"], "Since 2026-01-05"),
        (
            vec!["stats", "--from", "2026-1-5", "--to", "2026-2-1"],
            "2026-01-05 to 2026-02-01",
        ),
        (vec!["stats", "--month"], "Since"),
        (vec!["stats", "--year"], "Since"),
        (vec!["stats", "--month", "--wrapped"], "Since"),
    ] {
        let output = env.ok(&args);
        assert!(output.contains(period), "{args:?}: {output}");
    }
}

// `Date` and `Timestamp` do not end on the same day, so the last dates the flags
// accept must not turn into an error.
#[test]
fn stats_accepts_the_last_four_digit_dates() {
    let env = TestEnv::new("stats-last-dates");
    env.ok(&["add", "aaaaaaaaaa1"]);
    for args in [
        &["stats", "--year", "9999"][..],
        &["stats", "--month", "9999-12"],
        &["stats", "--from", "9999-12-31"],
    ] {
        let stats = env.ok(args);
        assert!(stats.contains("Videos Added:          0"), "{stats}");
    }
    let stats = env.ok(&["stats", "--to", "9999-12-31"]);
    assert!(stats.contains("Videos Added:          1"), "{stats}");
}

#[test]
fn deprecated_all_flags_still_work_are_hidden_and_warn_on_stderr() {
    let env = TestEnv::new("deprecated-all");
    env.ok(&["add", "dQw4w9WgXcQ"]);

    let old = env.run(&["stats", "--all"]);
    let new = env.run(&["stats", "--all-time"]);
    assert!(old.status.success());
    assert_eq!(old.stdout, new.stdout);
    assert!(String::from_utf8_lossy(&new.stdout).contains("All Time"));
    assert!(new.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&old.stderr),
        "Warning: `ytq stats --all` is deprecated; use `ytq stats --all-time`.\n"
    );
    let conflict = env.run(&["stats", "--all", "--week"]);
    assert_eq!(conflict.status.code(), Some(2));
    let conflict = env.run(&["stats", "--all-time", "--week"]);
    assert_eq!(conflict.status.code(), Some(2));

    let stats_help = env.ok(&["stats", "--help"]);
    assert!(stats_help.contains("--all-time"), "{stats_help}");
    assert!(!stats_help.contains("--all "), "{stats_help}");
    assert!(!stats_help.contains("Deprecated"), "{stats_help}");

    // `fetch --all` still parses, warns, and reaches the same offline check.
    let stderr = env.err(&["fetch", "--all"]);
    assert_eq!(
        stderr.lines().next().unwrap(),
        "Warning: `ytq fetch --all` is deprecated; use `ytq fetch --queue --history`."
    );
    assert!(stderr.contains("online features are disabled"), "{stderr}");
    assert!(
        env.err(&["fetch", "--queue", "--history"])
            .starts_with("error: online features are disabled")
    );
    assert_eq!(
        env.run(&["fetch", "dQw4w9WgXcQ", "--all"]).status.code(),
        Some(2)
    );
    let fetch_help = env.ok(&["fetch", "--help"]);
    assert!(!fetch_help.contains("--all"), "{fetch_help}");
    assert!(!fetch_help.contains("Deprecated"), "{fetch_help}");
}

// `fetch --all` must keep fetching queue plus history, not just the queue.
#[test]
fn deprecated_fetch_all_covers_the_same_videos_as_queue_and_history() {
    let env = TestEnv::new("fetch-all-scope");
    env.ok(&["add", "aaaaaaaaaa1"]);
    env.ok(&["add", "bbbbbbbbbb2"]);
    env.ok(&["remove", "bbbbbbbbbb2"]);
    env.ok(&["config", "offline", "false"]);
    fs::write(env.data_dir().join("categories.json"), "{}").unwrap();

    let fetch_count = |args: &[&str]| {
        let output = env
            .command()
            .arg("fetch")
            .args(args)
            .env("YOUTUBE_DATA_API_KEY", "test-key")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "the dead proxy must stop {args:?}"
        );
        String::from_utf8(output.stdout).unwrap()
    };

    let both = "Fetching metadata for 2 video(s)...\n";
    let queue_only = "Fetching metadata for 1 video(s)...\n";
    assert_eq!(fetch_count(&["--all"]), both);
    assert_eq!(fetch_count(&["--queue", "--history"]), both);
    assert_eq!(fetch_count(&[]), queue_only);
    assert_eq!(fetch_count(&["--queue"]), queue_only);
    assert_eq!(fetch_count(&["--history"]), both);
}

#[test]
fn shared_filters_report_no_match_identically_on_every_selector() {
    let populated = TestEnv::new("matrix-no-match");
    searchable_queue(&populated);
    let empty = TestEnv::new("matrix-no-match-empty");
    let before = populated.ok(&["list"]);

    for filters in [
        ["--category", "99"],
        ["--channel", "nobody"],
        ["--max-duration", "1s"],
        ["--min-duration", "99h"],
    ] {
        for command in SELECTORS {
            let args = [&[command], &filters[..]].concat();
            assert_eq!(
                populated.ok(&args),
                "No matching videos in queue (filters use cached metadata only).\n",
                "{args:?}"
            );
            assert_eq!(empty.ok(&args), "Queue is empty.\n", "{args:?}");
        }
    }
    assert_eq!(populated.ok(&["list"]), before);
}

#[test]
fn shared_filters_select_the_same_videos_on_every_read_only_command() {
    let env = TestEnv::new("matrix-selection");
    searchable_queue(&env);

    for (filters, expected) in [
        (
            vec!["--category", "tech"],
            vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "dddddddddd4"],
        ),
        (vec!["--channel", "music"], vec!["cccccccccc3"]),
        (
            vec!["--max-duration", "30m"],
            vec!["aaaaaaaaaa1", "cccccccccc3", "dddddddddd4"],
        ),
        (
            vec!["--min-duration", "30m"],
            vec!["bbbbbbbbbb2", "dddddddddd4"],
        ),
        (
            vec![
                "--category",
                "28",
                "--channel",
                "talks",
                "--min-duration",
                "10m",
                "--max-duration",
                "30m",
            ],
            vec!["dddddddddd4"],
        ),
    ] {
        for base in [vec!["list"], vec!["peek", "99"], vec!["search", "--all"]] {
            let args = [&base[..], &filters[..]].concat();
            assert_eq!(table_ids(&env.ok(&args)), expected, "{args:?}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn filtered_peek_previews_what_play_opens() {
    let env = TestEnv::new("peek-previews-play");
    searchable_queue(&env);
    env.ok(&["config", "mode", "stack"]);
    let filters = [
        "--category",
        "tech",
        "--min-duration",
        "5m",
        "--max-duration",
        "30m",
    ];
    let preview = env.ok(&[&["peek"], &filters[..]].concat());
    let expected = table_ids(&preview)[0].to_string();
    assert_eq!(expected, "dddddddddd4");

    let output = browser_command(&env, true)
        .arg("play")
        .args(filters)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains(&expected));
    assert!(!env.ok(&["list"]).contains(&expected));
}

#[test]
fn list_peek_and_search_use_the_same_table_without_cached_metadata() {
    let env = TestEnv::new("uncached-table");
    env.ok(&["add", "dQw4w9WgXcQ"]);

    for output in [
        env.ok(&["list"]),
        env.ok(&["peek"]),
        env.ok(&["search", "dQw4w9WgXcQ"]),
    ] {
        assert!(output.contains("Title"), "{output}");
        assert!(output.contains("Channel"), "{output}");
        assert!(output.contains("metadata not cached"), "{output}");
    }
}

#[test]
fn add_then_list_shows_the_video() {
    let env = TestEnv::new("add-list");

    let added = env.ok(&["add", "dQw4w9WgXcQ"]);
    assert!(added.contains("Added:"), "unexpected output: {added}");

    let listed = env.ok(&["list"]);
    assert!(listed.contains("1 videos in queue"), "got: {listed}");
    assert!(listed.contains("dQw4w9WgXcQ"), "got: {listed}");
}

#[test]
fn add_accepts_every_supported_url_shape_as_the_same_video() {
    let env = TestEnv::new("add-shapes");

    env.ok(&["add", "dQw4w9WgXcQ"]);
    for input in [
        video_url("dQw4w9WgXcQ"),
        "https://youtu.be/dQw4w9WgXcQ".to_string(),
        "https://www.youtube.com/shorts/dQw4w9WgXcQ".to_string(),
        "https://m.youtube.com/watch?v=dQw4w9WgXcQ".to_string(),
    ] {
        let output = env.ok(&["add", &input]);
        assert!(
            output.contains("already in queue"),
            "`{input}` should have deduplicated, got: {output}"
        );
    }

    assert!(env.ok(&["list"]).contains("1 videos in queue"));
}

#[test]
fn add_rejects_invalid_input_without_creating_a_queue() {
    let env = TestEnv::new("add-invalid");

    let stderr = env.err(&["add", "https://vimeo.com/12345"]);
    assert!(stderr.contains("error:"), "got: {stderr}");

    assert!(env.ok(&["list"]).contains("Queue is empty"));
}

// Review bug: with a malformed config.json, `ytq add` printed "Added:", exited 1
// and still queued the video. A failing add must leave nothing behind.
#[test]
fn add_with_a_malformed_config_fails_without_queueing() {
    let env = TestEnv::new("add-bad-config");
    let config_path = env.config_dir().join("config.json");
    fs::write(&config_path, "{bad").unwrap();

    let output = env.run(&["add", "dQw4w9WgXcQ"]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "add succeeded, stdout: {stdout}");
    assert!(
        stderr.contains("failed to parse") && stderr.contains("config.json"),
        "got: {stderr}"
    );
    assert!(!stdout.contains("Added:"), "got: {stdout}");

    let history_dir = env.data_dir().join("history");
    let history_files = fs::read_dir(&history_dir).map_or(0, |entries| entries.count());
    assert_eq!(history_files, 0, "a Queued event was written");

    fs::remove_file(&config_path).unwrap();
    assert!(env.ok(&["list"]).contains("Queue is empty"));
}

#[test]
fn remove_deletes_the_video_and_is_friendly_when_empty() {
    let env = TestEnv::new("remove");

    env.ok(&["add", "dQw4w9WgXcQ"]);
    let removed = env.ok(&["remove", "dQw4w9WgXcQ"]);
    assert!(removed.contains("Removed:"), "got: {removed}");
    assert!(env.ok(&["list"]).contains("Queue is empty"));

    // Removing from an empty queue stays a success, so idempotent scripts work.
    assert!(
        env.ok(&["remove", "dQw4w9WgXcQ"])
            .contains("Queue is empty")
    );
}

#[test]
fn remove_reports_a_video_that_is_not_queued() {
    let env = TestEnv::new("remove-missing");

    env.ok(&["add", "dQw4w9WgXcQ"]);
    let stderr = env.err(&["remove", "aaaaaaaaaaa"]);
    assert!(stderr.contains("not found in queue"), "got: {stderr}");
}

#[test]
fn peek_respects_queue_and_stack_mode() {
    let env = TestEnv::new("peek-mode");

    env.ok(&["add", "aaaaaaaaaa1"]);
    env.ok(&["add", "bbbbbbbbbb2"]);
    env.ok(&["add", "cccccccccc3"]);

    // Default queue mode is FIFO.
    let queue_peek = env.ok(&["peek", "2"]);
    let first_line = queue_peek
        .lines()
        .find(|line| line.contains("aaaaaaaaaa1") || line.contains("cccccccccc3"))
        .unwrap();
    assert!(first_line.contains("aaaaaaaaaa1"), "got: {queue_peek}");

    env.ok(&["config", "mode", "stack"]);

    // Stack mode is LIFO.
    let stack_peek = env.ok(&["peek", "2"]);
    let first_line = stack_peek
        .lines()
        .find(|line| line.contains("aaaaaaaaaa1") || line.contains("cccccccccc3"))
        .unwrap();
    assert!(first_line.contains("cccccccccc3"), "got: {stack_peek}");
}

#[test]
fn config_rejects_unknown_keys_and_values() {
    let env = TestEnv::new("config-invalid");

    assert!(
        env.err(&["config", "nope", "1"])
            .contains("unknown config key")
    );
    assert!(
        env.err(&["config", "mode", "sideways"])
            .contains("invalid mode")
    );
    assert!(
        env.err(&["config", "offline", "maybe"])
            .contains("invalid offline value")
    );
    assert!(
        env.err(&["config", "youtube_api_key", "   "])
            .contains("cannot be empty")
    );
}

#[test]
fn config_writes_the_api_key_to_an_owner_only_file() {
    let env = TestEnv::new("config-perms");

    env.ok(&["config", "youtube_api_key", "  secret-key  "]);

    let config_path = env.config_dir().join("config.json");
    let contents = fs::read_to_string(&config_path).unwrap();
    // Surrounding whitespace is trimmed before the key is stored.
    assert!(contents.contains("\"secret-key\""), "got: {contents}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&config_path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "config.json holds an API key and must not be readable by others"
        );
    }
}

#[test]
fn fetch_refuses_to_run_while_offline() {
    let env = TestEnv::new("fetch-offline");

    let stderr = env.err(&["fetch"]);
    assert!(
        stderr.contains("online features are disabled"),
        "got: {stderr}"
    );
}

#[test]
fn fetch_requires_an_api_key_when_online() {
    let env = TestEnv::new("fetch-no-key");

    env.ok(&["config", "offline", "false"]);
    let output = env
        .command()
        .args(["fetch"])
        .env_remove("YOUTUBE_DATA_API_KEY")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("no YouTube Data API key"), "got: {stderr}");
}

#[test]
fn info_reports_the_overridden_paths_and_row_counts() {
    let env = TestEnv::new("info");

    env.ok(&["add", "dQw4w9WgXcQ"]);
    let info = env.ok(&["info"]);

    assert!(
        info.contains(&env.data_dir().join("ytq.db").display().to_string()),
        "info should honor YTQ_DATA_DIR, got: {info}"
    );
    assert!(info.contains("Queue Rows:    1"), "got: {info}");
    assert!(info.contains("Schema Version: 3"), "got: {info}");
}

// Shipped schema used before history moved to SQLite.
fn legacy_database(env: &TestEnv, version: i32) -> rusqlite::Connection {
    let raw = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    raw.execute_batch(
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
            "#,
    )
    .unwrap();
    if version == 2 {
        raw.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE video_source (id TEXT PRIMARY KEY, source TEXT NOT NULL, recorded_at TEXT NOT NULL);
             CREATE INDEX idx_video_source_source ON video_source(source);
             PRAGMA user_version = 2;",
        ).unwrap();
    }
    raw
}

fn seed_legacy_queue(db: &rusqlite::Connection, ids: &[&str]) {
    for (position, id) in ids.iter().enumerate() {
        db.execute(
            "INSERT INTO queue (id, url, added_at, position) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                id,
                video_url(id),
                "2025-12-20 02:50:01.358692+00:00",
                i64::try_from(position).unwrap() + 1
            ],
        )
        .unwrap();
    }
}

#[test]
fn v0_database_upgrades_to_v3_preserving_rows() {
    let env = TestEnv::new("v0-upgrade");
    let db_path = env.data_dir().join("ytq.db");

    {
        let raw = legacy_database(&env, 0);
        raw.execute(
            "INSERT INTO queue (id, url, added_at, position) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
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
            rusqlite::params![
                "dQw4w9WgXcQ",
                "Never Gonna Give You Up",
                "Rick Astley",
                "UCuAXFkgsw1L7xaCfnd5JJOw",
                "PT3M33S",
                213,
                "2009-10-25T06:57:33Z",
                "10",
                r#"["music"]"#,
                "2026-01-15T12:05:00Z",
                0
            ],
        )
        .unwrap();
    }

    let info = env.ok(&["info"]);
    assert!(info.contains("Queue Rows:    1"), "got: {info}");
    assert!(info.contains("Metadata Rows: 1"), "got: {info}");
    assert!(info.contains("Schema Version: 3"), "got: {info}");

    let list = env.ok(&["list"]);
    assert!(list.contains("Never Gonna Give You Up"), "got: {list}");

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    let version: i32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 3);
}

#[test]
fn newer_schema_version_fails_with_upgrade_message() {
    let env = TestEnv::new("newer-schema");
    let db_path = env.data_dir().join("ytq.db");

    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.pragma_update(None, "user_version", 99).unwrap();
    }

    let stderr = env.err(&["info"]);
    assert!(
        stderr.contains(
            "database schema version 99 is newer than this ytq supports (3); install a newer ytq"
        ),
        "got: {stderr}"
    );

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    let version: i32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99);
}

#[test]
fn stats_defaults_to_the_current_year_and_counts_added_videos() {
    let env = TestEnv::new("stats");

    env.ok(&["add", "dQw4w9WgXcQ"]);

    let stats = env.ok(&["stats"]);
    assert!(stats.contains("YTQ Stats"), "got: {stats}");
    assert!(stats.contains("Videos Added:          1"), "got: {stats}");

    let all = env.ok(&["stats", "--all-time"]);
    assert!(all.contains("All Time"), "got: {all}");
}

#[test]
fn stats_separates_readds_and_viewing_sessions_without_inferring_rewatches() {
    let env = TestEnv::new("stats-readded");
    let history_dir = env.data_dir().join("history");
    fs::create_dir_all(&history_dir).unwrap();
    fs::write(
        history_dir.join("2026-01.jsonl"),
        concat!(
            "{\"timestamp\":\"2026-01-01T00:00:00Z\",\"action\":\"Queued\",\"video_id\":\"dQw4w9WgXcQ\",\"time_in_queue_sec\":null}\n",
            "{\"timestamp\":\"2026-01-02T00:00:00Z\",\"action\":\"Watched\",\"video_id\":\"dQw4w9WgXcQ\",\"time_in_queue_sec\":86400}\n",
            "{\"timestamp\":\"2026-01-03T00:00:00Z\",\"action\":\"Queued\",\"video_id\":\"dQw4w9WgXcQ\",\"time_in_queue_sec\":null}\n",
            "{\"timestamp\":\"2026-01-04T00:00:00Z\",\"action\":\"Watched\",\"video_id\":\"dQw4w9WgXcQ\",\"time_in_queue_sec\":86400}\n"
        ),
    )
    .unwrap();

    let stats = env.ok(&["stats", "--all-time"]);
    assert!(stats.contains("Videos Added:          1"), "got: {stats}");
    assert!(stats.contains("Videos Re-added:       1"), "got: {stats}");
    assert!(stats.contains("Unique Videos Opened:  1"), "got: {stats}");
    assert!(stats.contains("Viewing Sessions:      2"), "got: {stats}");

    let wrapped = env.ok(&["stats", "--wrapped", "--all-time"]);
    assert!(!wrapped.contains("Comfort Video"), "got: {wrapped}");
}

/// Fourteen days in which every day, weekday, channel count and category ties.
/// The first event falls on a Wednesday, so "first seen" is not "Monday".
fn tied_history(env: &TestEnv) {
    env.ok(&["list"]);
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    let add_event = |timestamp: &str, action: &str, id: &str| {
        db.execute(
            "INSERT INTO history (timestamp, action, video_id, time_in_queue_sec)
             VALUES (?1, ?2, ?3, CASE ?2 WHEN 'Watched' THEN 60 END)",
            [timestamp, action, id],
        )
        .unwrap();
    };
    let add_metadata = |id: &str, channel: &str, category: &str| {
        db.execute(
            "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
             published_at, category_id, tags, fetched_at, unavailable)
             VALUES (?1, ?1, ?2, 'UCtest', '', 60, '2024-01-01T00:00:00Z', ?3, '[]',
                 '2025-01-01T00:00:00Z', 0)",
            [id, channel, category],
        )
        .unwrap();
    };

    for offset in 0..14 {
        let date = format!("2025-01-{:02}", 8 + offset);
        add_event(
            &format!("{date}T08:00:00Z"),
            "Queued",
            &format!("queued{offset:05}"),
        );
        for slot in 0..2 {
            let id = format!("watch{offset:05}{slot}");
            add_metadata(&id, &format!("Channel {slot}"), &format!("{}", offset % 7));
            add_event(&format!("{date}T1{slot}:00:00Z"), "Watched", &id);
        }
    }
    // A lone later category, because phases print only when they differ.
    add_metadata("laterwatch1", "Channel 0", "7");
    add_event("2025-06-01T10:00:00Z", "Watched", "laterwatch1");

    fs::write(
        env.data_dir().join("categories.json"),
        r#"{"0":"Sports","1":"Music","2":"Gaming","3":"Comedy","4":"Travel","5":"News","6":"Film","7":"Education"}"#,
    )
    .unwrap();
}

#[test]
fn stats_break_ties_the_same_way_on_every_run() {
    let env = TestEnv::new("stats-ties");
    tied_history(&env);

    // A closed year, so nothing in the report moves with the clock.
    let basic_args = ["stats", "--year", "2025"];
    let wrapped_args = ["stats", "--wrapped", "--year", "2025"];
    let basic = utc_stdout(&env, &basic_args);
    let wrapped = utc_stdout(&env, &wrapped_args);

    assert!(
        basic.contains("Most Active Day:   Mon (2 videos added)"),
        "{basic}"
    );
    for line in [
        "Busiest Day:           2025-01-08 (2 viewing sessions)",
        "Most Active Weekday:   Mon (2 videos added)",
        "Discovery Day:         2025-01-08 — you explored 2 different channels",
        "Q1: Comedy",
        "Q2: Education",
    ] {
        assert!(wrapped.contains(line), "missing {line:?} in: {wrapped}");
    }

    for _ in 0..5 {
        assert_eq!(utc_stdout(&env, &basic_args), basic);
        assert_eq!(utc_stdout(&env, &wrapped_args), wrapped);
    }
}

/// Two sources and two unlabeled videos, with different counts for each group.
/// `tabs` has a video first added and opened in January, then again in March.
fn sourced_history(env: &TestEnv) {
    env.ok(&["add", "--source", "tabs", "tabqueued01"]);
    env.ok(&["add", "--source", "takeout", "takequeued1"]);
    env.ok(&["add", "--source", "takeout", "takequeued2"]);
    env.ok(&["add", "plainqueue1"]);
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute_batch(
        "DELETE FROM history;
         INSERT INTO video_source (id, source, recorded_at) VALUES
             ('tabrepeat01', 'tabs', '2025-01-05T09:00:00Z'),
             ('tabopened01', 'tabs', '2025-03-01T09:00:00Z'),
             ('takeopened1', 'takeout', '2025-03-02T09:00:00Z');
         INSERT INTO history (timestamp, action, video_id, time_in_queue_sec) VALUES
             ('2025-01-05T09:00:00Z', 'Queued', 'tabrepeat01', NULL),
             ('2025-01-06T09:00:00Z', 'Watched', 'tabrepeat01', 86400),
             ('2025-03-01T09:00:00Z', 'Queued', 'tabopened01', NULL),
             ('2025-03-02T09:00:00Z', 'Queued', 'takeopened1', NULL),
             ('2025-03-03T09:00:00Z', 'Queued', 'takequeued1', NULL),
             ('2025-03-03T09:01:00Z', 'Queued', 'takequeued2', NULL),
             ('2025-03-04T09:00:00Z', 'Queued', 'tabqueued01', NULL),
             ('2025-03-04T09:01:00Z', 'Queued', 'plainqueue1', NULL),
             ('2025-03-05T09:00:00Z', 'Watched', 'tabopened01', 345600),
             ('2025-03-06T09:00:00Z', 'Queued', 'tabrepeat01', NULL),
             ('2025-03-07T09:00:00Z', 'Watched', 'tabrepeat01', 86400),
             ('2025-03-08T09:00:00Z', 'Watched', 'takeopened1', 518400),
             ('2025-03-09T09:00:00Z', 'Queued', 'plainskip01', NULL),
             ('2025-03-09T10:00:00Z', 'Skipped', 'plainskip01', 3600);",
    )
    .unwrap();
}

// STATS.md, Source Filter: only matching videos count, and their repeats are
// recognized from their whole history.
#[test]
fn stats_source_filter_counts_only_matching_videos_from_their_whole_history() {
    let env = TestEnv::new("stats-source");
    sourced_history(&env);

    // added, re-added, unique opens, sessions, queue depth
    for (filter, period, header, counts) in [
        ("tabs", "--all-time", "tabs", [3, 1, 2, 3, 1]),
        ("takeout", "--all-time", "takeout", [3, 0, 1, 1, 2]),
        ("unknown", "--all-time", "unknown", [2, 0, 0, 0, 1]),
        (
            "Tabs,takeout,tabs",
            "--all-time",
            "tabs, takeout",
            [6, 1, 3, 4, 3],
        ),
        (
            "takeout,unknown",
            "--all-time",
            "takeout, unknown",
            [5, 0, 1, 1, 3],
        ),
        // The January video repeats in March, so it is neither new nor a first open.
        ("tabs", "--month=2025-03", "tabs", [2, 1, 1, 2, 1]),
    ] {
        for wrapped in [&[][..], &["--wrapped"]] {
            let mut args = vec!["stats", "--source", filter, period];
            args.extend(wrapped);
            let report = utc_stdout(&env, &args);
            let [added, readded, opened, sessions, depth] = counts;
            for line in [
                format!("Source: {header}"),
                format!("Videos Added:          {added}"),
                format!("Videos Re-added:       {readded}"),
                format!("Unique Videos Opened:  {opened}"),
                format!("Viewing Sessions:      {sessions}"),
                format!("Queue Depth:           {depth}"),
            ] {
                assert!(
                    report.lines().any(|found| found == line),
                    "{args:?} is missing {line:?} in: {report}"
                );
            }
        }
    }

    let unfiltered = env.ok(&["stats", "--all-time"]);
    assert!(!unfiltered.contains("Source:"), "{unfiltered}");
    assert!(
        unfiltered.contains("Videos Added:          8"),
        "{unfiltered}"
    );
}

#[test]
fn stats_source_filter_combines_with_every_period_flag() {
    let env = TestEnv::new("stats-source-periods");
    env.ok(&["add", "--source", "tabs", "aaaaaaaaaa1"]);

    for period in [
        &[][..],
        &["--all-time"],
        &["--week"],
        &["--month"],
        &["--month", "2025-03"],
        &["--year"],
        &["--year", "2025"],
        &["--from", "2025-03-01", "--to", "2025-03-31"],
    ] {
        for wrapped in [&[][..], &["--wrapped"]] {
            let args = [&["stats", "--source", "tabs"], period, wrapped].concat();
            let report = env.ok(&args);
            let header: Vec<&str> = report.lines().skip(2).take(2).collect();
            assert!(header[0].starts_with("Period: "), "{args:?}: {report}");
            assert_eq!(header[1], "Source: tabs", "{args:?}: {report}");
        }
    }
}

#[test]
fn stats_rejects_an_inverted_custom_range() {
    let env = TestEnv::new("stats-range");

    let stderr = env.err(&["stats", "--from", "2026-06-01", "--to", "2026-01-01"]);
    assert!(stderr.contains("must not be later than"), "got: {stderr}");
}

#[test]
fn skipped_video_stays_in_history_and_feeds_stats() {
    let env = TestEnv::new("history");

    env.ok(&["add", "dQw4w9WgXcQ"]);
    env.ok(&["remove", "dQw4w9WgXcQ"]);

    let contents = env.ok(&["history", "--json"]);
    assert!(contents.contains("\"Queued\""), "{contents}");
    assert!(contents.contains("\"Skipped\""), "{contents}");

    let stats = env.ok(&["stats"]);
    assert!(stats.contains("Videos Added:          1"), "got: {stats}");
    assert!(stats.contains("Removed Without Open:  1"), "got: {stats}");
}

#[test]
fn list_does_not_panic_when_the_reader_closes_the_pipe() {
    let env = TestEnv::new("broken-pipe");

    // Enough rows that the writer is still going when the reader exits.
    for i in 0..300 {
        env.ok(&["add", &format!("aaaaaaa{i:04}")]);
    }

    let mut producer = env
        .command()
        .arg("list")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Drop the read end immediately, which is what `ytq list | head -1` does.
    drop(producer.stdout.take());

    let output = producer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked"),
        "`ytq list` panicked on a closed pipe: {stderr}"
    );
}

#[test]
fn data_directories_are_created_on_first_use() {
    let env = TestEnv::new("bootstrap");

    // Remove the pre-created directories; ytq should recreate them.
    fs::remove_dir_all(env.data_dir()).unwrap();
    fs::remove_dir_all(env.config_dir()).unwrap();

    env.ok(&["add", "dQw4w9WgXcQ"]);

    assert!(Path::new(&env.data_dir().join("ytq.db")).exists());
    assert!(!env.data_dir().join("history").exists());
}

/// Writes raw history lines into the monthly file.
fn write_history(env: &TestEnv, month: &str, lines: &[&str]) {
    let history_dir = env.data_dir().join("history");
    fs::create_dir_all(&history_dir).unwrap();
    fs::write(
        history_dir.join(format!("{month}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

fn tz_stdout(env: &TestEnv, zone: &str, args: &[&str]) -> String {
    let output = env.command().env("TZ", zone).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// Existing queues must stay readable. The timestamp shapes here are the ones the
// chrono-based releases wrote: a space and `+00:00` in SQLite, `T` and `Z` in JSON.
#[test]
fn data_written_by_chrono_releases_is_still_read_and_updated() {
    let env = TestEnv::new("chrono-data");
    let db = legacy_database(&env, 2);
    seed_legacy_queue(&db, &["aaaaaaaaaa1", "bbbbbbbbbb2"]);
    write_history(
        &env,
        "2025-12",
        &[
            r#"{"timestamp":"2025-12-20T02:50:01.358913Z","action":"Queued","video_id":"aaaaaaaaaa1","time_in_queue_sec":null}"#,
            r#"{"timestamp":"2025-12-20T02:50:01.368493Z","action":"Queued","video_id":"bbbbbbbbbb2","time_in_queue_sec":null}"#,
        ],
    );
    db.execute_batch(
        "UPDATE queue SET added_at = '2025-12-20 02:50:01.358692+00:00';
         INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
             published_at, category_id, tags, fetched_at, unavailable)
         VALUES ('aaaaaaaaaa1', 'Old favorite', 'Archive', 'UCtest', 'PT3M33S', 213,
             '2009-10-25 06:57:33+00:00', '10', '[]', '2025-12-20 02:50:01.358692+00:00', 0);",
    )
    .unwrap();

    let list = utc_stdout(&env, &["list"]);
    assert!(list.contains("Old favorite"), "{list}");
    assert!(list.contains("2025-12-20 02:50"), "{list}");

    // New events must coexist with events imported from the old format.
    env.ok(&["remove", "bbbbbbbbbb2"]);
    env.ok(&["add", "cccccccccc3"]);
    let stats = utc_stdout(&env, &["stats", "--all-time"]);
    assert!(stats.contains("Videos Added:          3"), "{stats}");
    assert!(stats.contains("Removed Without Open:  1"), "{stats}");
    let list = utc_stdout(&env, &["list"]);
    assert!(list.contains("2025-12-20 02:50"), "{list}");
    assert!(list.contains("cccccccccc3"), "{list}");
}

// STATS.md: stats run on UTC and group by local date, weekday and time of day.
#[test]
fn stats_and_list_group_by_the_local_time_zone() {
    let env = TestEnv::new("local-zone");
    let db = legacy_database(&env, 2);
    seed_legacy_queue(&db, &["aaaaaaaaaa1"]);
    write_history(
        &env,
        "2026-03",
        &[
            r#"{"timestamp":"2026-03-01T02:30:00Z","action":"Watched","video_id":"aaaaaaaaaa1","time_in_queue_sec":60}"#,
            r#"{"timestamp":"2026-07-01T03:00:00Z","action":"Watched","video_id":"bbbbbbbbbb2","time_in_queue_sec":60}"#,
        ],
    );
    db.execute("UPDATE queue SET added_at = '2026-03-01T02:30:00Z'", [])
        .unwrap();
    let zone = "America/New_York";

    let list = tz_stdout(&env, zone, &["list"]);
    assert!(list.contains("2026-02-28 21:30"), "{list}");

    let february = tz_stdout(&env, zone, &["stats", "--wrapped", "--month", "2026-02"]);
    assert!(february.contains("2026-02-01 to 2026-02-28"), "{february}");
    assert!(february.contains("Viewing Sessions:      1"), "{february}");
    assert!(february.contains("(100% on weekends)"), "{february}");

    let june = tz_stdout(&env, zone, &["stats", "--wrapped", "--month", "2026-06"]);
    assert!(june.contains("Viewing Sessions:      1"), "{june}");
    assert!(june.contains("Busiest Day:           2026-06-30"), "{june}");
}

// Cuba moves its clocks forward at midnight, so 2026-03-08 begins at 01:00 there.
#[test]
fn a_day_without_a_local_midnight_still_bounds_a_stats_range() {
    let env = TestEnv::new("skipped-midnight");
    write_history(
        &env,
        "2026-03",
        &[
            r#"{"timestamp":"2026-03-08T04:59:59Z","action":"Watched","video_id":"aaaaaaaaaa1","time_in_queue_sec":60}"#,
            r#"{"timestamp":"2026-03-08T05:00:00Z","action":"Watched","video_id":"bbbbbbbbbb2","time_in_queue_sec":60}"#,
        ],
    );
    let stats = tz_stdout(&env, "America/Havana", &["stats", "--from", "2026-03-08"]);
    assert!(stats.contains("Since 2026-03-08"), "{stats}");
    assert!(stats.contains("Viewing Sessions:      1"), "{stats}");
}

/// Inserts a metadata row the way an older ytq stored it, with the raw duration
/// text and the seconds it computed at the time.
fn insert_stored_duration(env: &TestEnv, id: &str, duration: &str, seconds: i64, fetched_at: &str) {
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute(
        "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
         published_at, category_id, tags, fetched_at, unavailable)
         VALUES (?1, ?2, 'Stream Channel', 'UCtest', ?3, ?4, '2026-01-01T00:00:00Z', '20', '[]', ?5, 0)",
        rusqlite::params![id, format!("title-{id}"), duration, seconds, fetched_at],
    )
    .unwrap();
}

// Before day durations parsed, a 31-hour stream such as P1DT7H7M30S was stored
// as 0 seconds. The raw text is kept, so the next command corrects it offline.
#[test]
fn stored_day_durations_are_corrected_without_network() {
    let env = TestEnv::new("day-duration-repair");
    for id in ["daylong0001", "livezero001"] {
        env.ok(&["add", id]);
    }
    insert_stored_duration(
        &env,
        "daylong0001",
        "P1DT7H7M30S",
        0,
        "2026-01-01T00:00:00Z",
    );
    insert_stored_duration(&env, "livezero001", "P0D", 0, "2026-01-01T00:00:00Z");
    env.ok(&["config", "offline", "true"]);

    let list = env.ok(&["list"]);
    assert!(list.contains("31:07:30"), "{list}");

    let long = env.ok(&["peek", "5", "--min-duration", "24h"]);
    assert!(long.contains("daylong0001"), "{long}");
    assert!(!long.contains("livezero001"), "{long}");

    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    let stored: Vec<(String, i64)> = db
        .prepare("SELECT id, duration_seconds FROM metadata ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        stored,
        vec![
            ("daylong0001".to_string(), 112_050),
            ("livezero001".to_string(), 0)
        ]
    );
}

// Plain fetch retries a 0-second video (live or upcoming when fetched) once its
// last lookup is a day old, and leaves a fresh zero and a real duration alone.
// A dead proxy stops the run at the first request, so the stored row must
// survive the failed lookup untouched.
#[test]
fn fetch_retries_zero_durations_after_a_day_and_keeps_them_on_failure() {
    let env = TestEnv::new("fetch-zero-retry");
    for id in ["stalezero01", "freshzero01", "realdurat01"] {
        env.ok(&["add", id]);
    }
    let day_and_a_bit_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(25);
    let hour_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(1);
    insert_stored_duration(
        &env,
        "stalezero01",
        "P0D",
        0,
        &day_and_a_bit_ago.to_string(),
    );
    insert_stored_duration(&env, "freshzero01", "PT0S", 0, &hour_ago.to_string());
    insert_stored_duration(
        &env,
        "realdurat01",
        "PT3M33S",
        213,
        &day_and_a_bit_ago.to_string(),
    );
    fs::write(env.data_dir().join("categories.json"), r#"{"20":"Gaming"}"#).unwrap();
    env.ok(&["config", "offline", "false"]);

    let output = env
        .command()
        .arg("fetch")
        .env("YOUTUBE_DATA_API_KEY", "test-key")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Fetching metadata for 1 video(s)"),
        "{stdout}"
    );
    assert!(stderr.contains("Fetching 1-1 of 1"), "{stderr}");
    assert!(
        stderr.contains("failed to reach YouTube Data API"),
        "{stderr}"
    );

    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    let (title, duration, fetched_at, unavailable): (String, String, String, i64) = db
        .query_row(
            "SELECT title, duration, fetched_at, unavailable FROM metadata WHERE id = 'stalezero01'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(title, "title-stalezero01");
    assert_eq!(duration, "P0D");
    assert_eq!(fetched_at, day_and_a_bit_ago.to_string());
    assert_eq!(unavailable, 0);
}

#[test]
fn add_json_reports_added_and_already_queued_without_text_hint() {
    let env = TestEnv::new("add-json");
    env.ok(&["config", "offline", "false"]);

    let first_out = env.ok(&["add", "--json", "dQw4w9WgXcQ"]);
    let first_lines: Vec<&str> = first_out.lines().collect();
    assert_eq!(first_lines.len(), 1, "{first_out}");
    let first: serde_json::Value = serde_json::from_str(first_lines[0]).unwrap();
    assert_eq!(first["input"], "dQw4w9WgXcQ");
    assert_eq!(first["id"], "dQw4w9WgXcQ");
    assert_eq!(first["url"], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(first["status"], "added");
    assert!(first["added_at"].is_string(), "{first}");
    assert!(first.get("error").is_none(), "{first}");
    assert!(!first_out.contains("ytq fetch"), "{first_out}");

    let dup_input = "https://youtu.be/dQw4w9WgXcQ";
    let dup_out = env.ok(&["add", "--json", dup_input]);
    let dup: serde_json::Value = serde_json::from_str(dup_out.trim()).unwrap();
    assert_eq!(dup["input"], dup_input);
    assert_eq!(dup["id"], "dQw4w9WgXcQ");
    assert_eq!(dup["added_at"], first["added_at"]);
    assert_eq!(dup["status"], "already_queued");
    assert!(dup.get("error").is_none(), "{dup}");

    let bad = env.run(&["add", "--json", "not-a-valid-id"]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(bad.stdout.is_empty());
    assert!(!bad.stderr.is_empty());
}

#[test]
fn batch_add_from_stdin_processes_every_line_and_exits_one_on_invalid() {
    use std::io::Write;

    let env = TestEnv::new("batch-add");
    let mut child = env
        .command()
        .args(["add", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "https://youtu.be/aaaaaaaaaa1").unwrap();
        writeln!(stdin).unwrap();
        writeln!(stdin, "   ").unwrap();
        writeln!(stdin, "aaaaaaaaaa1").unwrap();
        writeln!(stdin, "https://www.youtube.com/playlist?list=PL123").unwrap();
        stdin.write_all(b"\xff\xfe\n").unwrap();
        writeln!(stdin, "bbbbbbbbbb2").unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));

    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 5, "{stdout}");
    assert_eq!(rows[0]["status"], "added");
    assert_eq!(rows[0]["id"], "aaaaaaaaaa1");
    assert_eq!(rows[1]["status"], "already_queued");
    assert_eq!(rows[1]["id"], "aaaaaaaaaa1");
    assert_eq!(rows[1]["added_at"], rows[0]["added_at"]);
    assert_eq!(rows[2]["status"], "invalid");
    assert_eq!(
        rows[2]["input"],
        "https://www.youtube.com/playlist?list=PL123"
    );
    assert!(rows[2]["id"].is_null());
    assert!(rows[2]["error"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(rows[3]["status"], "invalid");
    assert!(rows[3]["id"].is_null());
    assert!(
        rows[3]["error"]
            .as_str()
            .is_some_and(|s| s.contains("invalid UTF-8"))
    );
    assert_eq!(rows[4]["status"], "added");
    assert_eq!(rows[4]["id"], "bbbbbbbbbb2");

    // Both valid videos were persisted to SQLite and logged to history.
    let list_out = env.ok(&["list", "--json"]);
    let queued_ids: Vec<String> = list_out
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(queued_ids, vec!["aaaaaaaaaa1", "bbbbbbbbbb2"]);

    let hist_out = env.ok(&["history", "--json"]);
    assert_eq!(hist_out.lines().count(), 2, "{hist_out}");

    // All-valid batch exits 0.
    let mut ok_child = env
        .command()
        .args(["add", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(ok_child.stdin.as_mut().unwrap(), "cccccccccc3").unwrap();
    let ok_out = ok_child.wait_with_output().unwrap();
    assert!(ok_out.status.success());
    let ok_row: serde_json::Value =
        serde_json::from_str(std::str::from_utf8(&ok_out.stdout).unwrap().trim()).unwrap();
    assert_eq!(ok_row["status"], "added");
    assert_eq!(ok_row["id"], "cccccccccc3");
}

#[test]
fn batch_add_text_reports_each_line_and_prints_one_fetch_hint() {
    use std::io::Write;

    let env = TestEnv::new("batch-add-text");
    env.ok(&["config", "offline", "false"]);

    let mut child = env
        .command()
        .args(["add", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "aaaaaaaaaa1").unwrap();
        writeln!(stdin, "aaaaaaaaaa1").unwrap();
        writeln!(stdin, "https://www.youtube.com/playlist?list=PL123").unwrap();
        writeln!(stdin, "bbbbbbbbbb2").unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Added: aaaaaaaaaa1"), "{stdout}");
    assert!(
        stdout.contains("Video already in queue: aaaaaaaaaa1"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Invalid: https://www.youtube.com/playlist?list=PL123"),
        "{stdout}"
    );
    assert!(stdout.contains("Added: bbbbbbbbbb2"), "{stdout}");
    assert_eq!(stdout.matches("ytq fetch").count(), 1, "{stdout}");
}

#[test]
fn batch_add_does_not_panic_when_stdout_closes() {
    use std::io::{BufRead, BufReader, Write};

    let env = TestEnv::new("batch-add-broken-pipe");
    let mut child = env
        .command()
        .args(["add", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    // Send the first video and read its printed JSON line, then close stdout so
    // the next write hits BrokenPipe after the first video is saved.
    writeln!(stdin, "aaaaaaa0000").unwrap();
    stdin.flush().unwrap();
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    let first: serde_json::Value = serde_json::from_str(first_line.trim()).unwrap();
    assert_eq!(first["id"], "aaaaaaa0000");
    assert_eq!(first["status"], "added");
    drop(reader);

    for i in 1..200 {
        if writeln!(stdin, "aaaaaaa{i:04}").is_err() {
            break;
        }
    }
    drop(stdin);

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("panicked"),
        "`ytq add - --json` panicked on a closed pipe: {stderr}"
    );

    // Every video persisted before BrokenPipe is present in both queue and history.
    let queued_ids: Vec<String> = env
        .ok(&["list", "--json"])
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let history_ids: Vec<String> = env
        .ok(&["history", "--json"])
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["video_id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert!(queued_ids.contains(&"aaaaaaa0000".to_string()));
    assert_eq!(queued_ids, history_ids);
}

#[test]
fn list_peek_and_search_json_share_row_shape_and_keep_text_default() {
    let env = TestEnv::new("list-peek-search-json");

    // Empty queue emits 0 lines in --json mode.
    let empty_list = env.run(&["list", "--json"]);
    assert!(empty_list.status.success());
    assert!(empty_list.stdout.is_empty());
    assert!(empty_list.stderr.is_empty());

    searchable_queue(&env);
    env.ok(&["add", "ffffffffff6"]);
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute(
        "INSERT INTO metadata (id, title, channel, channel_id, duration, duration_seconds,
         published_at, category_id, tags, fetched_at, unavailable)
         VALUES ('ffffffffff6', '', '', '', '', 0, '2026-01-01T00:00:00Z', '', '[]', '2026-01-01T00:00:00Z', 1)",
        [],
    )
    .unwrap();

    // Piped text output remains the default when --json is omitted.
    let text_list = env.ok(&["list"]);
    assert!(text_list.contains("6 videos in queue:"), "{text_list}");

    let list_out = env.ok(&["list", "--json"]);
    let rows: Vec<serde_json::Value> = list_out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 6, "{list_out}");
    assert_eq!(rows[0]["id"], "aaaaaaaaaa1");
    assert_eq!(
        rows[0]["url"],
        "https://www.youtube.com/watch?v=aaaaaaaaaa1"
    );
    assert!(rows[0]["added_at"].is_string());
    assert_eq!(rows[0]["metadata"]["title"], "Rust in ten minutes");
    assert_eq!(rows[0]["metadata"]["unavailable"], false);
    assert_eq!(rows[4]["id"], "eeeeeeeeee5");
    assert!(rows[4]["metadata"].is_null());
    assert_eq!(rows[5]["id"], "ffffffffff6");
    assert_eq!(rows[5]["metadata"]["unavailable"], true);

    // Truncated --json queries omit the stderr "More matches" notice.
    let limited_list = env.run(&["list", "--json", "--limit", "2"]);
    assert!(limited_list.status.success());
    assert!(limited_list.stderr.is_empty());
    assert_eq!(
        String::from_utf8(limited_list.stdout)
            .unwrap()
            .lines()
            .count(),
        2
    );

    let peek_out = env.ok(&["peek", "2", "--json"]);
    let peek_rows: Vec<serde_json::Value> = peek_out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(peek_rows.len(), 2);
    assert_eq!(peek_rows[0]["id"], "aaaaaaaaaa1");
    assert_eq!(peek_rows[1]["id"], "bbbbbbbbbb2");

    let search_out = env.run(&["search", "rust", "--json", "--limit", "1"]);
    assert!(search_out.status.success());
    assert!(search_out.stderr.is_empty());
    let search_row: serde_json::Value =
        serde_json::from_str(std::str::from_utf8(&search_out.stdout).unwrap().trim()).unwrap();
    assert_eq!(search_row["id"], "aaaaaaaaaa1");
    assert_eq!(search_row["metadata"]["title"], "Rust in ten minutes");

    let no_match = env.run(&["search", "does-not-exist", "--json"]);
    assert!(no_match.status.success());
    assert!(no_match.stdout.is_empty());
    assert!(no_match.stderr.is_empty());
}

#[test]
fn info_json_reports_paths_counts_and_config_without_api_key() {
    let env = TestEnv::new("info-json");
    let default_out = env.ok(&["info", "--json"]);
    let default_info: serde_json::Value = serde_json::from_str(default_out.trim()).unwrap();
    assert_eq!(
        default_info["paths"]["config"],
        env.config_dir()
            .join("config.json")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        default_info["paths"]["database"],
        env.data_dir().join("ytq.db").to_string_lossy().as_ref()
    );
    assert_eq!(
        default_info["paths"]["categories"],
        env.data_dir()
            .join("categories.json")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        default_info["paths"]["history"],
        default_info["paths"]["database"]
    );
    assert_eq!(default_info["counts"]["queue"], 0);
    assert_eq!(default_info["counts"]["metadata"], 0);
    assert_eq!(default_info["counts"]["history"], 0);
    assert_eq!(default_info["config"]["mode"], "queue");
    assert_eq!(default_info["config"]["offline"], true);
    assert_eq!(default_info["config"]["api_key_set"], false);

    let secret = "super-secret-api-key-999";
    env.ok(&["config", "mode", "stack"]);
    env.ok(&["config", "offline", "false"]);
    env.ok(&["config", "youtube_api_key", secret]);
    env.ok(&["add", "aaaaaaaaaa1"]);

    env.ok(&["add", "aaaaaaaaaa1"]);
    let configured_out = env.ok(&["info", "--json"]);
    assert!(!configured_out.contains(secret), "{configured_out}");
    let configured: serde_json::Value = serde_json::from_str(configured_out.trim()).unwrap();
    assert_eq!(configured["counts"]["queue"], 1);
    assert_eq!(configured["counts"]["history"], 1);
    assert_eq!(configured["config"]["mode"], "stack");
    assert_eq!(configured["config"]["offline"], false);
    assert_eq!(configured["config"]["api_key_set"], true);
}

const LEGACY_QUEUED: &str = r#"{"timestamp":"2025-01-10T00:00:00Z","action":"Queued","video_id":"dQw4w9WgXcQ","time_in_queue_sec":null}"#;
const LEGACY_FRACTIONAL: &str = r#"{"timestamp":"2025-01-10T00:00:00.5Z","action":"Queued","video_id":"jNQXAC9IVRw","time_in_queue_sec":null}"#;
const LEGACY_WATCHED: &str = r#"{"timestamp":"2025-02-02T00:00:00Z","action":"Watched","video_id":"jNQXAC9IVRw","time_in_queue_sec":1987199}"#;

#[test]
fn v2_history_migrates_with_identical_json_and_no_text_writes() {
    let env = TestEnv::new("v2-history");
    {
        let raw = legacy_database(&env, 2);
        seed_legacy_queue(&raw, &["dQw4w9WgXcQ"]);
    }
    write_history(&env, "2025-01", &[LEGACY_FRACTIONAL, " ", LEGACY_QUEUED]);
    write_history(&env, "2025-02", &[LEGACY_WATCHED]);
    let expected = format!("{LEGACY_QUEUED}\n{LEGACY_FRACTIONAL}\n{LEGACY_WATCHED}\n");
    assert_eq!(env.ok(&["history", "--json"]), expected);
    let info = env.ok(&["info"]);
    assert!(info.contains("Schema Version: 3"), "{info}");
    assert!(info.contains("History Rows:  3"), "{info}");

    env.ok(&["rm", "dQw4w9WgXcQ"]);
    let out = env.ok(&["history", "--json"]);
    assert!(out.starts_with(&expected), "{out}");
    assert_eq!(out.lines().count(), 4, "{out}");
    let dir = env.data_dir().join("history");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    assert_eq!(
        fs::read_to_string(dir.join("2025-01.jsonl")).unwrap(),
        format!("{LEGACY_FRACTIONAL}\n \n{LEGACY_QUEUED}\n")
    );
    assert_eq!(
        fs::read_to_string(dir.join("2025-02.jsonl")).unwrap(),
        format!("{LEGACY_WATCHED}\n")
    );
}

fn assert_unmigrated(raw: &rusqlite::Connection) {
    let version: i32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let history_exists: bool = raw
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'history')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!history_exists);
    let opening_exists: bool = raw
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('queue') WHERE name = 'opening_at')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!opening_exists);
    let id: String = raw
        .query_row("SELECT id FROM queue ORDER BY position", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(id, "dQw4w9WgXcQ");
}

#[test]
fn malformed_legacy_history_names_file_and_line_and_changes_nothing() {
    let env = TestEnv::new("malformed-history");
    let raw = legacy_database(&env, 2);
    seed_legacy_queue(&raw, &["dQw4w9WgXcQ"]);
    write_history(&env, "2025-01", &[LEGACY_QUEUED]);
    for bad in [
        "not valid json",
        r#"{"timestamp":"2025-02-02T00:00:00Z","action":"Opened","video_id":"jNQXAC9IVRw"}"#,
    ] {
        write_history(&env, "2025-02", &[LEGACY_WATCHED, bad]);
        let output = env.run(&["history", "--json"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("2025-02.jsonl line 2"), "{stderr}");
        assert_unmigrated(&raw);
        assert_eq!(
            fs::read_to_string(env.data_dir().join("history/2025-02.jsonl")).unwrap(),
            format!("{LEGACY_WATCHED}\n{bad}\n")
        );
    }
}

#[test]
fn concurrent_first_opens_import_history_once() {
    let env = TestEnv::new("concurrent-migration");
    let raw = legacy_database(&env, 2);
    seed_legacy_queue(&raw, &["dQw4w9WgXcQ"]);
    write_history(&env, "2025-01", &[LEGACY_QUEUED]);
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let processes: Vec<_> = (0..8)
        .map(|i| {
            env.command()
                .args(["add", &format!("queuedvid{i:02}")])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    raw.execute_batch("COMMIT").unwrap();
    for child in processes {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let out = env.ok(&["history", "--json"]);
    assert_eq!(out.lines().count(), 9, "{out}");
    assert_eq!(
        out.lines().filter(|&line| line == LEGACY_QUEUED).count(),
        1,
        "{out}"
    );
    let queue = env.ok(&["list", "--json"]);
    assert_eq!(queue.lines().count(), 9, "{queue}");
}

#[test]
fn killing_the_migration_rolls_it_back_and_the_next_open_retries() {
    use std::time::{Duration, Instant};
    let env = TestEnv::new("interrupted-migration");
    let raw = legacy_database(&env, 2);
    seed_legacy_queue(&raw, &["dQw4w9WgXcQ"]);
    let dir = env.data_dir().join("history");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("2025-01.jsonl");
    let mut lines = String::new();
    use std::fmt::Write;
    for seq in 0..100_000 {
        writeln!(lines, r#"{{"timestamp":"2025-01-10T00:00:00.{seq:06}Z","action":"Queued","video_id":"{seq:011}","time_in_queue_sec":null}}"#).unwrap();
    }
    fs::write(&file, &lines).unwrap();
    raw.busy_timeout(Duration::ZERO).unwrap();
    let mut child = env
        .command()
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The existing WAL library is already configured. A competing writer holds the lock
    // only during the migration; once seen, kill the CLI before it releases that lock.
    let start = Instant::now();
    let locked = loop {
        match raw.execute_batch("BEGIN IMMEDIATE; ROLLBACK;") {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy =>
            {
                break true;
            }
            Err(error) => panic!("could not check the migration lock: {error}"),
            Ok(()) => {}
        }
        if start.elapsed() > Duration::from_secs(2) || child.try_wait().unwrap().is_some() {
            break false;
        }
        std::thread::yield_now();
    };
    let killed = child.kill();
    let output = child.wait_with_output().unwrap();
    assert!(
        locked && killed.is_ok() && !output.status.success(),
        "{output:?}"
    );
    assert_unmigrated(&raw);
    assert_eq!(fs::read_to_string(&file).unwrap(), lines);
    let info = env.ok(&["info"]);
    assert!(info.contains("History Rows:  100000"), "{info}");
}

#[test]
fn history_text_prints_empty_message_and_events_oldest_first() {
    let env = TestEnv::new("history-text");

    let empty = TestEnv::new("empty-history").ok(&["history"]);
    assert!(empty.contains("No history events."), "{empty}");

    write_history(
        &env,
        "2025-01",
        &[
            r#"{"timestamp":"2025-01-20T12:00:00Z","action":"Watched","video_id":"bbbbbbbbbb2","time_in_queue_sec":60}"#,
            r#"{"timestamp":"2025-01-10T08:00:00Z","action":"Queued","video_id":"aaaaaaaaaa1","time_in_queue_sec":null}"#,
        ],
    );

    let out = utc_stdout(&env, &["history"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(
        lines[0].contains("2025-01-10 08:00")
            && lines[0].contains("Queued")
            && lines[0].contains("aaaaaaaaaa1"),
        "{out}"
    );
    assert!(
        lines[1].contains("2025-01-20 12:00")
            && lines[1].contains("Watched")
            && lines[1].contains("bbbbbbbbbb2"),
        "{out}"
    );
}

#[test]
fn fetch_json_errors_on_stderr_and_prints_nothing_when_up_to_date() {
    let env = TestEnv::new("fetch-json");

    let offline = env.run(&["fetch", "--json"]);
    assert_eq!(offline.status.code(), Some(1));
    assert!(offline.stdout.is_empty());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("online features are disabled"));

    env.ok(&["config", "offline", "false"]);
    let no_key = env.run(&["fetch", "--json"]);
    assert_eq!(no_key.status.code(), Some(1));
    assert!(no_key.stdout.is_empty());
    assert!(String::from_utf8_lossy(&no_key.stderr).contains("no YouTube Data API key configured"));

    // With categories cached and an empty queue, fetch --json succeeds with 0 stdout lines.
    env.ok(&["config", "youtube_api_key", "fake-key-no-network"]);
    fs::write(env.data_dir().join("categories.json"), r#"{"28":"Tech"}"#).unwrap();
    let up_to_date = env.run(&["fetch", "--json"]);
    assert!(up_to_date.status.success());
    assert!(up_to_date.stdout.is_empty());
}

fn query_video_source(env: &TestEnv, id: &str) -> Option<String> {
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.query_row(
        "SELECT source FROM video_source WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn add_with_source_records_lowercase_and_plain_add_records_nothing() {
    let env = TestEnv::new("add-source");

    assert!(
        env.ok(&["add", "--source", "Tabs", "aaaaaaaaaa1"])
            .contains("Added:")
    );
    assert!(env.ok(&["add", "bbbbbbbbbb2"]).contains("Added:"));

    assert_eq!(
        query_video_source(&env, "aaaaaaaaaa1").as_deref(),
        Some("tabs")
    );
    assert_eq!(query_video_source(&env, "bbbbbbbbbb2"), None);
}

#[test]
fn add_with_source_keeps_earliest_and_ignores_already_queued() {
    let env = TestEnv::new("add-source-earliest");

    env.ok(&["add", "--source", "tabs", "aaaaaaaaaa1"]);
    let dup = env.ok(&["add", "--source", "channel", "aaaaaaaaaa1"]);
    assert!(dup.contains("already in queue"), "{dup}");
    assert_eq!(
        query_video_source(&env, "aaaaaaaaaa1").as_deref(),
        Some("tabs")
    );

    // Plain add followed by an already-queued add with --source changes nothing.
    env.ok(&["add", "bbbbbbbbbb2"]);
    let dup_plain = env.ok(&["add", "--source", "tabs", "bbbbbbbbbb2"]);
    assert!(dup_plain.contains("already in queue"), "{dup_plain}");
    assert_eq!(query_video_source(&env, "bbbbbbbbbb2"), None);

    // Removing leaves video_source intact; re-adding with a new source keeps the earliest.
    env.ok(&["remove", "aaaaaaaaaa1"]);
    assert_eq!(
        query_video_source(&env, "aaaaaaaaaa1").as_deref(),
        Some("tabs")
    );
    assert!(
        env.ok(&["add", "--source", "channel", "aaaaaaaaaa1"])
            .contains("Added:")
    );
    assert_eq!(
        query_video_source(&env, "aaaaaaaaaa1").as_deref(),
        Some("tabs")
    );
}

#[test]
fn add_rejects_bad_and_reserved_source_names() {
    let env = TestEnv::new("add-source-invalid");
    let too_long = "a".repeat(33);

    for bad in [
        "",
        "   ",
        "bad space",
        "tabs!",
        "unknown",
        "UNKNOWN",
        &too_long,
    ] {
        let output = env.run(&["add", "--source", bad, "dQw4w9WgXcQ"]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit 2 for --source {bad:?}, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(env.ok(&["list"]).contains("Queue is empty"));
}

#[test]
fn list_peek_and_search_filter_by_source_and_unknown() {
    let env = TestEnv::new("source-filter-read");
    env.ok(&["add", "--source", "tabs", "aaaaaaaaaa1"]);
    env.ok(&["add", "--source", "channel", "bbbbbbbbbb2"]);
    env.ok(&["add", "cccccccccc3"]);
    env.ok(&["add", "--source", "tabs", "dddddddddd4"]);

    let list_tabs = env.ok(&["list", "--source", "tabs"]);
    assert!(
        list_tabs.contains("2 of 4 videos in queue match:"),
        "{list_tabs}"
    );

    for (filter, expected) in [
        ("tabs", vec!["aaaaaaaaaa1", "dddddddddd4"]),
        ("TABS", vec!["aaaaaaaaaa1", "dddddddddd4"]),
        (
            "channel,tabs",
            vec!["aaaaaaaaaa1", "bbbbbbbbbb2", "dddddddddd4"],
        ),
        ("unknown", vec!["cccccccccc3"]),
        ("channel,unknown", vec!["bbbbbbbbbb2", "cccccccccc3"]),
    ] {
        for base in [vec!["list"], vec!["peek", "99"], vec!["search", "--all"]] {
            let mut args = base;
            args.extend(["--source", filter]);
            assert_eq!(table_ids(&env.ok(&args)), expected, "{args:?}");
        }
    }

    // Target mismatch on next with --source leaves the queue untouched.
    let mismatch = env.err(&["next", "bbbbbbbbbb2", "--source", "tabs"]);
    assert!(mismatch.contains("does not match filters"), "{mismatch}");
    assert!(env.ok(&["list"]).contains("4 videos in queue"));
}

#[test]
fn source_filter_reports_unrecorded_names_with_recorded_list() {
    let env = TestEnv::new("source-typo");

    // Empty database with no recorded sources.
    let empty_err = env.err(&["list", "--source", "tabs"]);
    assert!(
        empty_err.contains("no sources have been recorded yet"),
        "{empty_err}"
    );
    assert!(
        env.ok(&["list", "--source", "unknown"])
            .contains("Queue is empty")
    );

    env.ok(&["add", "--source", "tabs", "aaaaaaaaaa1"]);
    env.ok(&["add", "--source", "channel", "bbbbbbbbbb2"]);

    for command in SELECTORS.iter().chain(&["stats"]) {
        let stderr = env.err(&[command, "--source", "tab"]);
        assert!(
            stderr.contains("unknown source 'tab'; recorded sources: channel, tabs"),
            "{command}: {stderr}"
        );
    }

    // `unknown` is always valid even when every queued video has a source.
    assert!(
        env.ok(&["list", "--source", "unknown"])
            .contains("No matching videos")
    );
}

fn reject_history_inserts(env: &TestEnv) {
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_history BEFORE INSERT ON history
         BEGIN SELECT RAISE(ABORT, 'rejected history event'); END;",
    )
    .unwrap();
}

#[test]
fn rejected_skip_keeps_queue_and_history_unchanged() {
    let env = TestEnv::new("skip-rollback");
    env.ok(&["add", "dQw4w9WgXcQ"]);
    env.ok(&["add", "jNQXAC9IVRw"]);
    let queue = env.ok(&["list", "--json"]);
    let history = env.ok(&["history", "--json"]);
    reject_history_inserts(&env);
    let error = env.err(&["rm", "dQw4w9WgXcQ"]);
    assert!(error.contains("rejected history event"), "{error}");
    assert_eq!(env.ok(&["list", "--json"]), queue);
    assert_eq!(env.ok(&["history", "--json"]), history);
}

#[test]
fn add_rolls_back_new_source_on_history_failure_but_keeps_earlier_source() {
    let env = TestEnv::new("add-source-rollback");

    // Record an earlier source for `earlier0001`, then remove it from the queue.
    env.ok(&["add", "--source", "tabs", "earlier0001"]);
    env.ok(&["remove", "earlier0001"]);

    let history = env.ok(&["history", "--json"]);
    reject_history_inserts(&env);

    // A brand-new video whose history write fails must roll back both queue and video_source.
    let err_new = env.err(&["add", "--source", "channel", "brandnew001"]);
    assert!(err_new.contains("rejected history event"), "{err_new}");
    assert_eq!(query_video_source(&env, "brandnew001"), None);

    // Re-adding `earlier0001` also fails on history write, rolls back the queue
    // insert, and preserves its earlier `tabs` source.
    let err_readd = env.err(&["add", "--source", "channel", "earlier0001"]);
    assert!(err_readd.contains("rejected history event"), "{err_readd}");
    assert_eq!(
        query_video_source(&env, "earlier0001").as_deref(),
        Some("tabs")
    );
    assert!(env.ok(&["list"]).contains("Queue is empty"));
    assert_eq!(env.ok(&["history", "--json"]), history);
}

#[cfg(target_os = "linux")]
#[test]
fn filtered_next_and_random_use_source_and_readd_keeps_earliest() {
    let env = TestEnv::new("source-filter-pop");
    // Place `channel` and unlabeled rows strictly in the middle so an unfiltered
    // `next` (front) or stack pop (back) would never select them.
    env.ok(&["add", "--source", "tabs", "aaaaaaaaaa1"]);
    env.ok(&["add", "--source", "channel", "bbbbbbbbbb2"]);
    env.ok(&["add", "cccccccccc3"]);
    env.ok(&["add", "--source", "tabs", "dddddddddd4"]);

    // `next --source channel` opens the middle `channel` video, not front `aaaaaaaaaa1`.
    let next_out = browser_command(&env, true)
        .args(["next", "--source", "channel"])
        .output()
        .unwrap();
    assert!(
        next_out.status.success(),
        "{}",
        String::from_utf8_lossy(&next_out.stderr)
    );
    assert!(String::from_utf8_lossy(&next_out.stdout).contains("bbbbbbbbbb2"));
    assert_eq!(
        query_video_source(&env, "bbbbbbbbbb2").as_deref(),
        Some("channel")
    );

    // Re-adding the opened video with another source preserves the earliest source.
    env.ok(&["add", "--source", "tabs", "bbbbbbbbbb2"]);
    assert_eq!(
        query_video_source(&env, "bbbbbbbbbb2").as_deref(),
        Some("channel")
    );

    // `random --source unknown` opens only the unlabeled middle video.
    let rand_out = browser_command(&env, true)
        .args(["random", "--source", "unknown"])
        .output()
        .unwrap();
    assert!(
        rand_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rand_out.stderr)
    );
    assert!(String::from_utf8_lossy(&rand_out.stdout).contains("cccccccccc3"));
    assert_eq!(
        table_ids(&env.ok(&["list"])),
        vec!["aaaaaaaaaa1", "dddddddddd4", "bbbbbbbbbb2"]
    );
}

#[test]
fn add_from_stdin_applies_source_keeps_earliest_and_composes_with_json() {
    let env = TestEnv::new("add-stdin-source");

    // Pre-seed one already-queued video with a different source and one removed
    // video that already has an earlier source.
    env.ok(&["add", "--source", "channel", "aaaaaaaaaa1"]);
    env.ok(&["add", "--source", "channel", "bbbbbbbbbb2"]);
    env.ok(&["remove", "bbbbbbbbbb2"]);

    // Batch add from stdin with --source Tabs --json:
    // - cccccccccc3: brand new -> added with source "tabs"
    // - aaaaaaaaaa1: already queued -> already_queued, keeps "channel"
    // - bbbbbbbbbb2: re-added after remove -> added, keeps earliest "channel"
    // - https://vimeo.com/123: invalid -> status "invalid", batch continues
    // - dddddddddd4: brand new -> added with source "tabs"
    let stdin_payload =
        "\ncccccccccc3\naaaaaaaaaa1\nbbbbbbbbbb2\nhttps://vimeo.com/123\ndddddddddd4\n";
    let mut child = env
        .command()
        .args(["add", "-", "--json", "--source", "Tabs"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), stdin_payload.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        !output.status.success(),
        "expected exit 1 due to invalid line in batch"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 5, "{stdout}");
    assert_eq!(rows[0]["id"], "cccccccccc3");
    assert_eq!(rows[0]["status"], "added");
    assert_eq!(rows[1]["id"], "aaaaaaaaaa1");
    assert_eq!(rows[1]["status"], "already_queued");
    assert_eq!(rows[2]["id"], "bbbbbbbbbb2");
    assert_eq!(rows[2]["status"], "added");
    assert_eq!(rows[3]["status"], "invalid");
    assert_eq!(rows[4]["id"], "dddddddddd4");
    assert_eq!(rows[4]["status"], "added");

    assert_eq!(
        query_video_source(&env, "cccccccccc3").as_deref(),
        Some("tabs")
    );
    assert_eq!(
        query_video_source(&env, "dddddddddd4").as_deref(),
        Some("tabs")
    );
    assert_eq!(
        query_video_source(&env, "aaaaaaaaaa1").as_deref(),
        Some("channel")
    );
    assert_eq!(
        query_video_source(&env, "bbbbbbbbbb2").as_deref(),
        Some("channel")
    );

    // Filter via --json --source returns only the matching videos.
    let list_json = env.ok(&["list", "--json", "--source", "tabs"]);
    let ids: Vec<String> = list_json
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(ids, vec!["cccccccccc3", "dddddddddd4"]);

    // Plain text stdin batch add with --source also works and exits 0 on valid lines.
    let mut text_child = env
        .command()
        .args(["add", "-", "--source", "takeout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(text_child.stdin.as_mut().unwrap(), b"eeeeeeeeee5\n").unwrap();
    let text_out = text_child.wait_with_output().unwrap();
    assert!(text_out.status.success());
    assert_eq!(
        query_video_source(&env, "eeeeeeeeee5").as_deref(),
        Some("takeout")
    );
}

/// Runs `ytq source import` with `input` on stdin.
fn import_sources(env: &TestEnv, input: &[u8]) -> Output {
    use std::io::Write;

    let mut child = env
        .command()
        .args(["source", "import"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// Every recorded source as `(id, source)`, ordered by id.
fn all_video_sources(env: &TestEnv) -> Vec<(String, String)> {
    let db = rusqlite::Connection::open(env.data_dir().join("ytq.db")).unwrap();
    let mut stmt = db
        .prepare("SELECT id, source FROM video_source ORDER BY id")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn source_import_keeps_the_earliest_time_per_video() {
    let env = TestEnv::new("source-import-earliest");
    // Recorded now, so later than every imported 2026-11-01 time.
    env.ok(&["add", "--source", "channel", "fNk_zzaMoSs"]);

    let first = import_sources(
        &env,
        br#"{"id":"fNk_zzaMoSs","source":"HackerTube","at":"2026-11-01T20:35:05Z"}
{"id":"dQw4w9WgXcQ","source":"takeout","at":"2026-11-01T20:35:05Z"}
{"id":"dQw4w9WgXcQ","source":"tabs","at":"2026-11-01T14:30:24-05:00"}
{"id":"dQw4w9WgXcQ","source":"channel","at":"2026-11-01T20:35:06Z"}
{"id":"jNQXAC9IVRw","source":"tabs","at":"2026-11-01T20:35:05.5Z"}
"#,
    );
    assert!(first.status.success(), "{first:?}");
    // An earlier import replaces the source `add` recorded, and 14:30-05:00 is
    // 19:30Z, the earliest of the three times for dQw4w9WgXcQ.
    assert_eq!(
        all_video_sources(&env),
        [
            ("dQw4w9WgXcQ".into(), "tabs".into()),
            ("fNk_zzaMoSs".into(), "hackertube".into()),
            ("jNQXAC9IVRw".into(), "tabs".into()),
        ]
    );

    // A later time never replaces a source, an equal one keeps the recorded
    // source, and :05Z is earlier than the recorded :05.5Z.
    let second = import_sources(
        &env,
        br#"{"id":"dQw4w9WgXcQ","source":"notifications","at":"2026-11-02T00:00:00Z"}
{"id":"fNk_zzaMoSs","source":"notifications","at":"2026-11-01T20:35:05Z"}
{"id":"jNQXAC9IVRw","source":"notifications","at":"2026-11-01T20:35:05Z"}
"#,
    );
    assert!(second.status.success(), "{second:?}");
    assert_eq!(
        all_video_sources(&env),
        [
            ("dQw4w9WgXcQ".into(), "tabs".into()),
            ("fNk_zzaMoSs".into(), "hackertube".into()),
            ("jNQXAC9IVRw".into(), "notifications".into()),
        ]
    );

    // Labels alone never queue a video.
    let list = env.ok(&["list", "--json"]);
    assert_eq!(list.lines().count(), 1, "{list}");
}

#[test]
fn source_import_with_a_bad_line_names_it_and_writes_nothing() {
    let env = TestEnv::new("source-import-bad-line");
    env.ok(&["add", "--source", "channel", "fNk_zzaMoSs"]);

    let bad_lines: [(&[u8], &str); 8] = [
        (br#"{"id":"jNQXAC9IVRw","source":"tabs","at":"#, "EOF"),
        (
            br#"{"id":"jNQXAC9IVRw","source":"tabs"}"#,
            "missing field `at`",
        ),
        (
            br#"{"id":null,"source":"tabs","at":"2026-11-01T20:35:05Z"}"#,
            "invalid type: null",
        ),
        (
            br#"{"id":"short","source":"tabs","at":"2026-11-01T20:35:05Z"}"#,
            "invalid video ID 'short'",
        ),
        (
            br#"{"id":"jNQXAC9IVRw","source":"unknown","at":"2026-11-01T20:35:05Z"}"#,
            "'unknown' is reserved",
        ),
        (
            br#"{"id":"jNQXAC9IVRw","source":"my tabs","at":"2026-11-01T20:35:05Z"}"#,
            "source name must be 1 to 32 characters",
        ),
        (
            br#"{"id":"jNQXAC9IVRw","source":"tabs","at":"yesterday"}"#,
            "invalid timestamp 'yesterday'",
        ),
        (
            b"{\"id\":\"jNQXAC9IVRw\",\"source\":\"\xff\",\"at\":\"2026-11-01T20:35:05Z\"}",
            "invalid unicode",
        ),
    ];
    for (bad, reason) in bad_lines {
        // The blank second line is skipped but still counted.
        let mut input = br#"{"id":"fNk_zzaMoSs","source":"hackertube","at":"2026-11-01T20:35:05Z"}

{"id":"dQw4w9WgXcQ","source":"tabs","at":"2026-11-01T20:35:05Z"}
"#
        .to_vec();
        input.extend_from_slice(bad);

        let output = import_sources(&env, &input);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(output.stdout.is_empty());
        assert!(stderr.contains("invalid input on line 4"), "{stderr}");
        assert!(stderr.contains(reason), "expected {reason:?} in: {stderr}");
        assert!(!stderr.contains("line 1 column"), "{stderr}");
        assert_eq!(
            all_video_sources(&env),
            [("fNk_zzaMoSs".into(), "channel".into())]
        );
    }
}

#[test]
fn source_import_counts_videos_labeled_and_unchanged() {
    let env = TestEnv::new("source-import-counts");
    let seed = br#"{"id":"fNk_zzaMoSs","source":"hackertube","at":"2026-11-01T20:35:05Z"}
"#;
    let seeded = String::from_utf8(import_sources(&env, seed).stdout).unwrap();
    assert!(seeded.contains("Labeled: 1 video(s)"), "{seeded}");
    assert!(seeded.contains("Unchanged: 0 video(s)"), "{seeded}");

    // Five lines, three videos: two new, one already recorded earlier.
    let mixed = br#"{"id":"fNk_zzaMoSs","source":"tabs","at":"2026-11-03T08:00:00Z"}
{"id":"dQw4w9WgXcQ","source":"tabs","at":"2026-11-02T08:00:00Z"}
{"id":"dQw4w9WgXcQ","source":"tabs","at":"2026-11-03T08:00:00Z"}
{"id":"dQw4w9WgXcQ","source":"takeout","at":"2026-11-01T08:00:00Z"}
{"id":"jNQXAC9IVRw","source":"takeout","at":"2026-11-01T08:00:00Z"}
"#;
    let first = String::from_utf8(import_sources(&env, mixed).stdout).unwrap();
    assert!(first.contains("Labeled: 2 video(s)"), "{first}");
    assert!(first.contains("Unchanged: 1 video(s)"), "{first}");

    let repeated = String::from_utf8(import_sources(&env, mixed).stdout).unwrap();
    assert!(repeated.contains("Labeled: 0 video(s)"), "{repeated}");
    assert!(repeated.contains("Unchanged: 3 video(s)"), "{repeated}");
}
