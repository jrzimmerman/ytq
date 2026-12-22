use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use crate::models::VideoMeta;
use crate::youtube;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use regex::Regex;
use serde_json::Value;

const YOUTUBE_API_BASE: &str = "https://www.googleapis.com/youtube/v3/videos";
const YOUTUBE_CATEGORIES_API: &str = "https://www.googleapis.com/youtube/v3/videoCategories";

/// Maximum number of video IDs per API request (YouTube API limit).
const BATCH_SIZE: usize = 50;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

static HTTP_AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(HTTP_TIMEOUT))
        // Error statuses come back as responses so their JSON body can be read:
        // a 403 can mean an exhausted quota or a bad key, and only the body says which.
        .http_status_as_error(false)
        .user_agent(concat!("ytq/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
});

/// Regex for the ISO 8601 durations YouTube returns: an optional day part, then
/// an optional time part (e.g., PT3M33S, PT1H2M3S, P1DT7H7M30S, P0D).
static DURATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^P(?:(\d+)D)?(?:T(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?)?$").unwrap());

/// Parses an ISO 8601 duration string (e.g., "PT3M33S") into total seconds.
pub fn parse_iso8601_duration(duration: &str) -> Option<u64> {
    let caps = DURATION_RE.captures(duration)?;
    if (1..=4).all(|index| caps.get(index).is_none()) {
        return None;
    }
    // A bare "T" with no time components ("P1DT") is not a valid duration.
    if duration.ends_with('T') {
        return None;
    }

    let parse_component = |index| {
        caps.get(index)
            .map(|value| value.as_str().parse::<u64>().ok())
            .unwrap_or(Some(0))
    };
    let days = parse_component(1)?;
    let hours = parse_component(2)?;
    let minutes = parse_component(3)?;
    let seconds = parse_component(4)?;

    days.checked_mul(86_400)?
        .checked_add(hours.checked_mul(3600)?)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)
}

/// Formats a duration in seconds as "H:MM:SS" or "M:SS".
pub fn format_duration(seconds: u64) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;

    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Returns an error naming the cause when `response` is not a success.
fn check_status(response: &mut ureq::http::Response<ureq::Body>, api: &str) -> Result<()> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // An unreadable body still leaves the status code to report.
    let body = response.body_mut().read_to_string().unwrap_or_default();
    bail!("{}", api_error_message(api, status.as_u16(), &body))
}

/// Builds the message for a failed API call from its status and Google's JSON
/// error body (`error.errors[].reason`, `error.details[].reason`,
/// `error.status`, `error.message`).
fn api_error_message(api: &str, status: u16, body: &str) -> String {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = &parsed["error"];
    let reasons: Vec<&str> = ["errors", "details"]
        .iter()
        .filter_map(|field| error[*field].as_array())
        .flatten()
        .filter_map(|entry| entry["reason"].as_str())
        .chain(error["status"].as_str())
        .collect();
    let has = |names: &[&str]| reasons.iter().any(|reason| names.contains(reason));

    if has(&["quotaExceeded", "dailyLimitExceeded", "RESOURCE_EXHAUSTED"]) {
        format!(
            "{api} quota is exhausted. It resets at midnight Pacific Time; \
             try again after that."
        )
    } else if has(&[
        "rateLimitExceeded",
        "userRateLimitExceeded",
        "RATE_LIMIT_EXCEEDED",
    ]) {
        format!("{api} rate limit exceeded. Wait a minute and try again.")
    } else if has(&[
        "keyInvalid",
        "keyExpired",
        "API_KEY_INVALID",
        "accessNotConfigured",
        "SERVICE_DISABLED",
        "forbidden",
        "PERMISSION_DENIED",
    ]) || reasons.iter().any(|reason| reason.starts_with("API_KEY_"))
    {
        format!(
            "{api} returned HTTP {status}. Check your API key \
             and ensure the YouTube Data API v3 is enabled."
        )
    } else {
        match error["message"].as_str() {
            Some(message) => format!("{api} returned HTTP {status}: {message}"),
            None => format!("{api} returned HTTP {status}"),
        }
    }
}

/// Fetches metadata for a batch of video IDs from the YouTube Data API v3.
/// IDs are automatically chunked into batches of 50 (API limit).
/// Videos that are deleted/private/unavailable are silently skipped.
///
/// `on_chunk` is invoked with the metadata resolved from each request as soon
/// as that request completes, so callers can persist incrementally. A large
/// backlog takes hundreds of requests, and a failure partway through should not
/// throw away everything already downloaded.
pub fn fetch_video_metadata<F>(ids: &[String], api_key: &str, mut on_chunk: F) -> Result<()>
where
    F: FnMut(&[String], Vec<VideoMeta>) -> Result<()>,
{
    let total = ids.len();

    for (chunk_idx, chunk) in ids.chunks(BATCH_SIZE).enumerate() {
        let start = chunk_idx * BATCH_SIZE + 1;
        let end = (start + chunk.len() - 1).min(total);
        eprintln!("Fetching {start}-{end} of {total}...");

        let id_param = chunk.join(",");

        // Query values are encoded by ureq, rather than interpolated into a
        // URL. This keeps unusual key characters from changing the request.
        let request = HTTP_AGENT
            .get(YOUTUBE_API_BASE)
            .query("part", "snippet,contentDetails")
            .query("id", &id_param)
            .query("key", api_key);

        let mut response = request.call().context("failed to reach YouTube Data API")?;
        check_status(&mut response, "YouTube API")?;

        let body: Value = response
            .body_mut()
            .read_json()
            .context("failed to parse YouTube API response")?;

        let items = body["items"]
            .as_array()
            .context("unexpected API response: missing 'items' array")?;

        let now = Timestamp::now();
        let mut chunk_metadata = Vec::with_capacity(items.len());

        for item in items {
            let id = item["id"].as_str().unwrap_or_default().to_string();

            // Defense in depth: skip any response item whose id doesn't match
            // the canonical 11-character video ID format. The YouTube API
            // should never return malformed IDs, but persisting only validated
            // values keeps the database invariants identical to direct adds.
            if !youtube::is_valid_id_format(&id) {
                eprintln!("Warning: Skipping API response item with invalid id '{id}'");
                continue;
            }

            let snippet = &item["snippet"];
            let content_details = &item["contentDetails"];

            let title = snippet["title"]
                .as_str()
                .unwrap_or("Unknown Title")
                .to_string();

            let channel = snippet["channelTitle"]
                .as_str()
                .unwrap_or("Unknown Channel")
                .to_string();

            let channel_id = snippet["channelId"]
                .as_str()
                .unwrap_or_default()
                .to_string();

            let published_at = snippet["publishedAt"]
                .as_str()
                .and_then(|s| s.parse::<Timestamp>().ok())
                .unwrap_or(now);

            let category_id = snippet["categoryId"]
                .as_str()
                .unwrap_or_default()
                .to_string();

            let tags = snippet["tags"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let duration = content_details["duration"]
                .as_str()
                .unwrap_or("PT0S")
                .to_string();
            let duration_seconds = parse_iso8601_duration(&duration).unwrap_or(0);

            chunk_metadata.push(VideoMeta {
                id,
                title,
                channel,
                channel_id,
                duration,
                duration_seconds,
                published_at,
                category_id,
                tags,
                fetched_at: now,
                unavailable: false,
            });
        }

        on_chunk(chunk, chunk_metadata)?;
    }

    Ok(())
}

/// Fetches YouTube video categories for the US region.
/// Returns a HashMap mapping category ID (e.g., "10") to name (e.g., "Music").
pub fn fetch_categories(api_key: &str) -> Result<HashMap<String, String>> {
    let request = HTTP_AGENT
        .get(YOUTUBE_CATEGORIES_API)
        .query("part", "snippet")
        .query("regionCode", "US")
        .query("key", api_key);

    let mut response = request
        .call()
        .context("failed to reach YouTube Categories API")?;
    check_status(&mut response, "YouTube Categories API")?;

    let body: Value = response
        .body_mut()
        .read_json()
        .context("failed to parse YouTube Categories API response")?;

    let items = body["items"]
        .as_array()
        .context("unexpected Categories API response: missing 'items' array")?;

    let mut categories = HashMap::new();
    for item in items {
        let id = item["id"].as_str().unwrap_or_default().to_string();
        let title = item["snippet"]["title"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !id.is_empty() && !title.is_empty() {
            categories.insert(id, title);
        }
    }

    Ok(categories)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_hours_minutes_seconds() {
        assert_eq!(parse_iso8601_duration("PT1H2M3S"), Some(3723));
    }

    #[test]
    fn parse_duration_minutes_seconds() {
        assert_eq!(parse_iso8601_duration("PT3M33S"), Some(213));
    }

    #[test]
    fn parse_duration_seconds_only() {
        assert_eq!(parse_iso8601_duration("PT45S"), Some(45));
    }

    #[test]
    fn parse_duration_minutes_only() {
        assert_eq!(parse_iso8601_duration("PT10M"), Some(600));
    }

    #[test]
    fn parse_duration_hours_only() {
        assert_eq!(parse_iso8601_duration("PT2H"), Some(7200));
    }

    #[test]
    fn parse_duration_hours_seconds() {
        assert_eq!(parse_iso8601_duration("PT1H30S"), Some(3630));
    }

    #[test]
    fn parse_duration_zero() {
        assert_eq!(parse_iso8601_duration("PT0S"), Some(0));
    }

    #[test]
    fn parse_duration_invalid() {
        assert_eq!(parse_iso8601_duration("invalid"), None);
        assert_eq!(parse_iso8601_duration(""), None);
        assert_eq!(parse_iso8601_duration("PT"), None);
        assert_eq!(parse_iso8601_duration("PT18446744073709551615H"), None);
        assert_eq!(parse_iso8601_duration("P"), None);
        assert_eq!(parse_iso8601_duration("P1DT"), None);
        assert_eq!(parse_iso8601_duration("P1H"), None);
        assert_eq!(parse_iso8601_duration("PT1D"), None);
        assert_eq!(parse_iso8601_duration("P213503982334602D"), None);
    }

    // Long live-stream recordings come back with a day part; these were stored
    // as 0 seconds before the parser accepted days.
    #[test]
    fn parse_duration_with_days() {
        assert_eq!(parse_iso8601_duration("P1DT7H7M30S"), Some(112_050));
        assert_eq!(parse_iso8601_duration("P1D"), Some(86_400));
        assert_eq!(parse_iso8601_duration("P2DT45S"), Some(172_845));
    }

    // YouTube reports live and upcoming videos as P0D.
    #[test]
    fn parse_duration_zero_days() {
        assert_eq!(parse_iso8601_duration("P0D"), Some(0));
    }

    // A quota 403 must not be reported as a key problem; only key errors say to
    // check the key. Bodies below are real answers from the videos endpoint, or
    // the shape YouTube documents where an account is needed to provoke one.
    const KEY_HINT: &str = "Check your API key";

    #[test]
    fn api_error_quota_exhausted_is_not_a_key_error() {
        // Documented quotaExceeded answer (developers.google.com/youtube/v3/docs/errors).
        let body = r#"{"error":{"code":403,"message":"The request cannot be completed because you have exceeded your <a href=\"/youtube/v3/getting-started#quota\">quota</a>.","errors":[{"message":"The request cannot be completed because you have exceeded your <a href=\"/youtube/v3/getting-started#quota\">quota</a>.","domain":"youtube.quota","reason":"quotaExceeded"}]}}"#;
        assert_eq!(
            api_error_message("YouTube API", 403, body),
            "YouTube API quota is exhausted. It resets at midnight Pacific Time; try again after that."
        );
    }

    #[test]
    fn api_error_rate_limit_is_not_a_key_error() {
        let body = r#"{"error":{"code":403,"message":"The request rate limit has been exceeded.","errors":[{"message":"The request rate limit has been exceeded.","domain":"usageLimits","reason":"rateLimitExceeded"}]}}"#;
        assert_eq!(
            api_error_message("YouTube API", 403, body),
            "YouTube API rate limit exceeded. Wait a minute and try again."
        );
    }

    #[test]
    fn api_error_invalid_key_says_to_check_the_key() {
        // Recorded from the videos endpoint with a made-up key.
        let body = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","errors":[{"message":"API key not valid. Please pass a valid API key.","domain":"global","reason":"badRequest"}],"status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com","metadata":{"service":"youtube.googleapis.com"}},{"@type":"type.googleapis.com/google.rpc.LocalizedMessage","locale":"en-US","message":"API key not valid. Please pass a valid API key."}]}}"#;
        assert_eq!(
            api_error_message("YouTube API", 400, body),
            "YouTube API returned HTTP 400. Check your API key and ensure the YouTube Data API v3 is enabled."
        );
    }

    #[test]
    fn api_error_permission_denied_says_to_check_the_key() {
        // Recorded from the videos endpoint with no key.
        let body = r#"{"error":{"code":403,"message":"Permission denied on the service.","errors":[{"message":"Permission denied on the service.","domain":"global","reason":"forbidden"}],"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_DENIED","domain":"googleapis.com","metadata":{"service":"youtube.googleapis.com"}}]}}"#;
        assert_eq!(
            api_error_message("YouTube API", 403, body),
            "YouTube API returned HTTP 403. Check your API key and ensure the YouTube Data API v3 is enabled."
        );
    }

    #[test]
    fn api_error_other_failures_show_googles_message_without_the_key_hint() {
        let body = r#"{"error":{"code":500,"message":"Backend Error","errors":[{"message":"Backend Error","domain":"global","reason":"backendError"}]}}"#;
        let message = api_error_message("YouTube API", 500, body);
        assert_eq!(message, "YouTube API returned HTTP 500: Backend Error");
        assert!(!message.contains(KEY_HINT));

        let message = api_error_message("YouTube API", 403, "<html>Forbidden</html>");
        assert_eq!(message, "YouTube API returned HTTP 403");
    }

    #[test]
    fn format_duration_with_hours() {
        assert_eq!(format_duration(3723), "1:02:03");
    }

    #[test]
    fn format_duration_minutes_seconds() {
        assert_eq!(format_duration(213), "3:33");
    }

    #[test]
    fn format_duration_seconds_only() {
        assert_eq!(format_duration(45), "0:45");
    }

    #[test]
    fn format_duration_zero() {
        assert_eq!(format_duration(0), "0:00");
    }

    #[test]
    fn format_duration_exact_hour() {
        assert_eq!(format_duration(3600), "1:00:00");
    }
}
