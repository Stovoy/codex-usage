use std::{
    collections::{BTreeMap, HashSet},
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local, Utc};
use chrono_tz::Tz;
use clap::{Parser, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(
    name = "codex-usage",
    version,
    about = "Analyze Codex CLI token usage from ~/.codex/sessions"
)]
struct Args {
    /// Path to the sessions directory (defaults to ~/.codex/sessions)
    #[arg(long, value_name = "DIR")]
    root: Option<PathBuf>,

    /// Show daily breakdown (default if no breakdown flags are set)
    #[arg(long)]
    daily: bool,

    /// Show monthly breakdown (default if no breakdown flags are set)
    #[arg(long)]
    monthly: bool,

    /// Show yearly breakdown (default if no breakdown flags are set)
    #[arg(long)]
    yearly: bool,

    /// Number of rows to show for each chart
    #[arg(long, default_value_t = 30)]
    rows: usize,

    /// Show all rows (no cap) for each chart
    #[arg(long)]
    all: bool,

    /// Width of the ASCII bars
    #[arg(long, default_value_t = 48)]
    width: usize,

    /// Metric to scale bars with
    #[arg(long, value_enum, default_value = "total")]
    metric: Metric,

    /// Print details about skipped/failed lines
    #[arg(long)]
    verbose: bool,

    /// Timezone for bucketing dates (IANA name, e.g. America/New_York). Defaults to local time.
    #[arg(long, value_name = "TZ")]
    timezone: Option<String>,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum Metric {
    Total,
    Input,
    Output,
    Reasoning,
    Cached,
    Requests,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct TokenUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    reasoning_output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

impl TokenUsage {
    fn diff(&self, prev: &TokenUsage) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens.saturating_sub(prev.input_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(prev.cached_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(prev.output_tokens),
            reasoning_output_tokens: self
                .reasoning_output_tokens
                .saturating_sub(prev.reasoning_output_tokens),
            total_tokens: self.total_tokens.saturating_sub(prev.total_tokens),
        }
    }
}

impl std::ops::AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens += rhs.input_tokens;
        self.cached_input_tokens += rhs.cached_input_tokens;
        self.output_tokens += rhs.output_tokens;
        self.reasoning_output_tokens += rhs.reasoning_output_tokens;
        self.total_tokens += rhs.total_tokens;
    }
}

#[derive(Debug, Clone, Default)]
struct UsageBucket {
    tokens: TokenUsage,
    requests: u64,
    prompts: u64,
    sessions: u64,
    loc_added: u64,
    loc_removed: u64,
}

impl UsageBucket {
    fn add_usage(&mut self, usage: TokenUsage) {
        self.tokens += usage;
        self.requests += 1;
    }

    fn add_prompt(&mut self) {
        self.prompts += 1;
    }

    fn add_session(&mut self) {
        self.sessions += 1;
    }

    fn add_churn(&mut self, added: u64, removed: u64) {
        self.loc_added += added;
        self.loc_removed += removed;
    }

    fn merge(&mut self, other: UsageBucket) {
        self.tokens += other.tokens;
        self.requests += other.requests;
        self.prompts += other.prompts;
        self.sessions += other.sessions;
        self.loc_added += other.loc_added;
        self.loc_removed += other.loc_removed;
    }

    fn metric_value(&self, metric: Metric) -> u64 {
        match metric {
            Metric::Total => self.tokens.total_tokens,
            Metric::Input => self.tokens.input_tokens,
            Metric::Cached => self.tokens.cached_input_tokens,
            Metric::Output => self.tokens.output_tokens,
            Metric::Reasoning => self.tokens.reasoning_output_tokens,
            Metric::Requests => self.requests,
        }
    }
}

#[derive(Debug)]
struct DateKeys {
    day: String,
    month: String,
    year: String,
}

#[derive(Debug, Clone)]
struct SessionSummary {
    id: String,
    tokens: TokenUsage,
    requests: u64,
    prompts: u64,
    loc_added: u64,
    loc_removed: u64,
    start: Option<DateTime<Utc>>,
    end: Option<DateTime<Utc>>,
}

#[derive(Debug, Default)]
struct ScanResult {
    totals: UsageBucket,
    yearly: BTreeMap<String, UsageBucket>,
    monthly: BTreeMap<String, UsageBucket>,
    daily: BTreeMap<String, UsageBucket>,
    files_scanned: usize,
    lines_seen: u64,
    lines_failed: u64,
    token_events: u64,
    biggest_session: Option<SessionSummary>,
}

impl ScanResult {
    fn merge(&mut self, other: ScanResult) {
        self.totals.merge(other.totals);
        merge_buckets(&mut self.yearly, other.yearly);
        merge_buckets(&mut self.monthly, other.monthly);
        merge_buckets(&mut self.daily, other.daily);
        self.files_scanned += other.files_scanned;
        self.lines_seen += other.lines_seen;
        self.lines_failed += other.lines_failed;
        self.token_events += other.token_events;
        self.biggest_session =
            pick_biggest_session(self.biggest_session.take(), other.biggest_session);
    }
}

fn merge_buckets(left: &mut BTreeMap<String, UsageBucket>, right: BTreeMap<String, UsageBucket>) {
    for (key, bucket) in right {
        left.entry(key).or_default().merge(bucket);
    }
}

fn pick_biggest_session(
    left: Option<SessionSummary>,
    right: Option<SessionSummary>,
) -> Option<SessionSummary> {
    match (left, right) {
        (None, other) => other,
        (some, None) => some,
        (Some(a), Some(b)) => {
            if a.tokens.total_tokens != b.tokens.total_tokens {
                if a.tokens.total_tokens > b.tokens.total_tokens {
                    Some(a)
                } else {
                    Some(b)
                }
            } else if a.requests != b.requests {
                if a.requests > b.requests {
                    Some(a)
                } else {
                    Some(b)
                }
            } else if a.prompts >= b.prompts {
                Some(a)
            } else {
                Some(b)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TokenEvent {
    usage: TokenUsage,
}

#[derive(Debug, Clone, Copy)]
enum Timezone {
    Local,
    Named(Tz),
}

#[derive(Default)]
struct SessionBucketTracker {
    daily: HashSet<String>,
    monthly: HashSet<String>,
    yearly: HashSet<String>,
}

impl SessionBucketTracker {
    fn note_session(&mut self, result: &mut ScanResult, keys: &DateKeys) {
        if self.daily.insert(keys.day.clone()) {
            result
                .daily
                .entry(keys.day.clone())
                .or_default()
                .add_session();
        }
        if self.monthly.insert(keys.month.clone()) {
            result
                .monthly
                .entry(keys.month.clone())
                .or_default()
                .add_session();
        }
        if self.yearly.insert(keys.year.clone()) {
            result
                .yearly
                .entry(keys.year.clone())
                .or_default()
                .add_session();
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let root = expand_root(args.root)?;
    let timezone = resolve_timezone(args.timezone.as_deref())?;

    let show_any = args.daily || args.monthly || args.yearly;
    let show_daily = if show_any { args.daily } else { true };
    let show_monthly = if show_any { args.monthly } else { true };
    let show_yearly = if show_any { args.yearly } else { true };
    let chart_rows = if args.all { None } else { Some(args.rows) };

    let scan = scan_sessions(&root, args.verbose, timezone)?;

    if scan.token_events == 0 {
        println!(
            "No token_count events found under {} (checked {} files).",
            root.display(),
            scan.files_scanned
        );
        return Ok(());
    }

    if show_daily {
        render_chart(
            "Daily usage",
            &scan.daily,
            chart_rows,
            args.width,
            args.metric,
        );
    }

    if show_monthly {
        render_chart(
            "Monthly usage",
            &scan.monthly,
            chart_rows,
            args.width,
            args.metric,
        );
    }

    if show_yearly {
        render_chart(
            "Yearly usage",
            &scan.yearly,
            chart_rows,
            args.width,
            args.metric,
        );
    }

    println!();
    print_summary(&scan, timezone);

    if scan.lines_failed > 0 && !args.verbose {
        eprintln!(
            "Skipped {} lines that looked malformed; run with --verbose for details.",
            scan.lines_failed
        );
    }

    Ok(())
}

fn scan_sessions(root: &Path, verbose: bool, timezone: Timezone) -> Result<ScanResult> {
    let files: Vec<PathBuf> = WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();

    let progress = if files.is_empty() {
        None
    } else {
        let pb = ProgressBar::new(files.len() as u64);
        pb.set_style(
            ProgressStyle::with_template(
                "{spinner:.blue}Scanning {pos}/{len} files [{elapsed_precise}] {wide_bar}",
            )
            .unwrap()
            .progress_chars("#>-"),
        );
        Some(pb)
    };

    let progress_for_threads = progress.clone();

    let results: Vec<ScanResult> = files
        .par_iter()
        .map(|path| {
            let scan = scan_file(path, verbose, timezone);
            if let Some(pb) = &progress_for_threads {
                pb.inc(1);
            }
            scan
        })
        .collect::<Result<Vec<_>>>()?;

    if let Some(pb) = progress {
        pb.finish_with_message("scan complete");
        println!();
    }

    let mut result = ScanResult::default();
    for scan in results {
        result.merge(scan);
    }

    Ok(result)
}

fn scan_file(path: &Path, verbose: bool, timezone: Timezone) -> Result<ScanResult> {
    let mut result = ScanResult::default();
    let mut prev_total: Option<TokenUsage> = None;
    let mut session_tracker = SessionBucketTracker::default();
    let mut session_summary = SessionSummary {
        id: session_id_from_path(path),
        tokens: TokenUsage::default(),
        requests: 0,
        prompts: 0,
        loc_added: 0,
        loc_removed: 0,
        start: None,
        end: None,
    };

    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let reader = BufReader::new(file);

    for line in reader.lines() {
        result.lines_seen += 1;
        let line = match line {
            Ok(l) => l,
            Err(err) => {
                result.lines_failed += 1;
                if verbose {
                    eprintln!("Failed to read line in {}: {err}", path.display());
                }
                continue;
            }
        };

        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(err) => {
                result.lines_failed += 1;
                if verbose {
                    eprintln!("Failed to parse JSON in {}: {err}\n{line}", path.display());
                }
                continue;
            }
        };

        let timestamp = parse_timestamp(&value);
        let date_keys = timestamp.map(|ts| build_date_keys(ts, timezone));

        if let Some(ts) = timestamp {
            if session_summary.start.is_none() {
                session_summary.start = Some(ts);
            }
            session_summary.end = Some(ts);
        }

        if let Some(event) = parse_token_event(&value, timestamp, &mut prev_total, verbose) {
            if let Some(keys) = date_keys.as_ref() {
                session_tracker.note_session(&mut result, keys);
                add_event(&mut result, &event, Some(keys));
            } else {
                add_event(&mut result, &event, None);
            }
            session_summary.tokens += event.usage;
            session_summary.requests += 1;
        }

        if is_prompt_event(&value) {
            result.totals.prompts += 1;
            session_summary.prompts += 1;
            if let Some(keys) = date_keys.as_ref() {
                session_tracker.note_session(&mut result, keys);
                apply_to_buckets(&mut result, keys, |bucket| bucket.add_prompt());
            }
        }

        if let Some((added, removed)) = parse_loc_delta(&value) {
            if added > 0 || removed > 0 {
                result.totals.add_churn(added, removed);
                session_summary.loc_added += added;
                session_summary.loc_removed += removed;
                if let Some(keys) = date_keys.as_ref() {
                    session_tracker.note_session(&mut result, keys);
                    apply_to_buckets(&mut result, keys, |bucket| bucket.add_churn(added, removed));
                }
            }
        }
    }

    result.files_scanned = 1;
    result.totals.sessions += 1;
    result.biggest_session = Some(session_summary);
    Ok(result)
}

fn parse_token_event(
    value: &Value,
    timestamp: Option<DateTime<Utc>>,
    prev_total: &mut Option<TokenUsage>,
    verbose: bool,
) -> Option<TokenEvent> {
    if value.get("type")?.as_str()? != "event_msg" {
        return None;
    }

    let payload = value.get("payload")?;
    if payload.get("type")?.as_str()? != "token_count" {
        return None;
    }

    let _timestamp = timestamp.or_else(|| parse_timestamp(value))?;

    let info = payload.get("info").unwrap_or(payload);

    let mut usage: Option<TokenUsage> = info
        .get("last_token_usage")
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    if usage.is_none() {
        if let Some(total) = info
            .get("total_token_usage")
            .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
        {
            let delta = if let Some(prev) = prev_total {
                total.diff(prev)
            } else {
                total
            };
            *prev_total = Some(total);
            usage = Some(delta);
        }
    } else if let Some(total) = info
        .get("total_token_usage")
        .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
    {
        *prev_total = Some(total);
    }

    let usage = match usage {
        Some(u) => u,
        None => {
            if verbose {
                eprintln!("Token event missing usage payload: {value:?}");
            }
            return None;
        }
    };

    Some(TokenEvent { usage })
}

fn is_prompt_event(value: &Value) -> bool {
    let payload = match value.get("payload") {
        Some(Value::Object(map)) => map,
        _ => return false,
    };

    match payload.get("type").and_then(|v| v.as_str()) {
        Some("user_message") => true,
        Some("message") => payload
            .get("role")
            .and_then(|v| v.as_str())
            .is_some_and(|role| role.eq_ignore_ascii_case("user")),
        _ => false,
    }
}

fn parse_loc_delta(value: &Value) -> Option<(u64, u64)> {
    let payload = value.get("payload")?;
    if let Some(loc) = parse_apply_patch_payload(payload) {
        return Some(loc);
    }

    if payload.get("type").and_then(|v| v.as_str()) != Some("function_call_output") {
        return None;
    }

    let output_text = extract_output_text(payload)?;
    if !output_text.contains("*** Begin Patch") {
        return None;
    }

    count_loc_from_patch(&output_text)
}

fn parse_apply_patch_payload(payload: &Value) -> Option<(u64, u64)> {
    if payload.get("type").and_then(|v| v.as_str()) != Some("custom_tool_call") {
        return None;
    }
    if payload.get("name").and_then(|v| v.as_str()) != Some("apply_patch") {
        return None;
    }

    let patch_text = payload.get("input").and_then(|v| v.as_str())?;
    count_loc_from_patch(patch_text)
}

fn extract_output_text(payload: &Value) -> Option<String> {
    let output = payload.get("output")?;
    match output {
        Value::String(text) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                if let Some(nested) = parsed.get("output").and_then(|v| v.as_str()) {
                    return Some(nested.to_string());
                }
            }
            Some(text.clone())
        }
        Value::Object(map) => map
            .get("output")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        _ => None,
    }
}

fn count_loc_from_patch(text: &str) -> Option<(u64, u64)> {
    let (added, removed) = parse_loc_from_text(text);
    if added == 0 && removed == 0 {
        None
    } else {
        Some((added, removed))
    }
}

fn parse_loc_from_text(text: &str) -> (u64, u64) {
    let mut added: u64 = 0;
    let mut removed: u64 = 0;

    for line in text.lines() {
        if line.starts_with('+') && !line.starts_with("+++") {
            added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            removed += 1;
        }
    }

    (added, removed)
}

fn add_event(result: &mut ScanResult, event: &TokenEvent, keys: Option<&DateKeys>) {
    result.totals.add_usage(event.usage);
    result.token_events += 1;

    if let Some(keys) = keys {
        apply_to_buckets(result, keys, |bucket| bucket.add_usage(event.usage));
    }
}

fn apply_to_buckets<F>(result: &mut ScanResult, keys: &DateKeys, mut f: F)
where
    F: FnMut(&mut UsageBucket),
{
    f(result.daily.entry(keys.day.clone()).or_default());
    f(result.monthly.entry(keys.month.clone()).or_default());
    f(result.yearly.entry(keys.year.clone()).or_default());
}

fn build_date_keys(timestamp: DateTime<Utc>, timezone: Timezone) -> DateKeys {
    let date = date_in_timezone(timestamp, timezone);
    DateKeys {
        day: date.format("%Y-%m-%d").to_string(),
        month: date.format("%Y-%m").to_string(),
        year: date.format("%Y").to_string(),
    }
}

fn session_id_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.display().to_string())
}

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn resolve_timezone(name: Option<&str>) -> Result<Timezone> {
    match name {
        None => Ok(Timezone::Local),
        Some(raw) if raw.eq_ignore_ascii_case("local") => Ok(Timezone::Local),
        Some(raw) => {
            let tz: Tz = raw.parse().with_context(|| {
                format!("Invalid timezone '{raw}'. Use an IANA name like America/New_York.")
            })?;
            Ok(Timezone::Named(tz))
        }
    }
}

fn date_in_timezone(timestamp: DateTime<Utc>, timezone: Timezone) -> chrono::NaiveDate {
    match timezone {
        Timezone::Local => timestamp.with_timezone(&Local).date_naive(),
        Timezone::Named(tz) => timestamp.with_timezone(&tz).date_naive(),
    }
}

fn render_chart(
    title: &str,
    data: &BTreeMap<String, UsageBucket>,
    rows: Option<usize>,
    width: usize,
    metric: Metric,
) {
    if data.is_empty() {
        return;
    }

    println!("\n{title}:");

    let items: Vec<_> = data.iter().collect();
    let slice = match rows {
        Some(limit) if items.len() > limit => &items[items.len() - limit..],
        _ => &items[..],
    };

    let max_value = slice
        .iter()
        .map(|(_, bucket)| bucket.metric_value(metric))
        .max()
        .unwrap_or(0)
        .max(1); // avoid divide by zero

    for (label, bucket) in slice {
        let value = bucket.metric_value(metric);
        let ratio = value as f64 / max_value as f64;
        let bar_len = (ratio * width as f64).round() as usize;
        let bar_len = bar_len.min(width);
        let bar = "█".repeat(bar_len);
        let loc_added = fmt_compact(bucket.loc_added);
        let loc_removed = fmt_compact(bucket.loc_removed);

        println!(
            "{:<12} {:>8} | {:<bar_width$}  total {:>8}  in {:>8}  cached {:>8}  out {:>8}  reason {:>7}  reqs {:>4}  prompts {:>4}  sessions {:>3}  loc +{:>7} -{:>7}",
            label,
            fmt_compact(value),
            bar,
            fmt_compact(bucket.tokens.total_tokens),
            fmt_compact(bucket.tokens.input_tokens),
            fmt_compact(bucket.tokens.cached_input_tokens),
            fmt_compact(bucket.tokens.output_tokens),
            fmt_compact(bucket.tokens.reasoning_output_tokens),
            bucket.requests,
            bucket.prompts,
            bucket.sessions,
            loc_added,
            loc_removed,
            bar_width = width
        );
    }
}

fn find_peak<'a>(
    buckets: &'a BTreeMap<String, UsageBucket>,
) -> Option<(&'a String, &'a UsageBucket)> {
    buckets
        .iter()
        .filter(|(_, bucket)| bucket.tokens.total_tokens > 0)
        .max_by_key(|(_, bucket)| bucket.tokens.total_tokens)
}

fn format_peak(peak: Option<(&String, &UsageBucket)>) -> String {
    match peak {
        Some((label, bucket)) => format!("{label} ({})", fmt_compact(bucket.tokens.total_tokens)),
        None => "n/a".to_string(),
    }
}

fn format_session_summary(session: Option<&SessionSummary>, timezone: Timezone) -> String {
    match session {
        Some(summary) => {
            let day = summary
                .start
                .map(|ts| build_date_keys(ts, timezone).day)
                .unwrap_or_else(|| "n/a".to_string());
            let tokens = fmt_compact(summary.tokens.total_tokens);
            let loc_added = fmt_compact(summary.loc_added);
            let loc_removed = fmt_compact(summary.loc_removed);
            format!(
                "{} on {} ({} tokens, {} reqs, {} prompts, +{} / -{} LOC)",
                summary.id, day, tokens, summary.requests, summary.prompts, loc_added, loc_removed
            )
        }
        None => "n/a".to_string(),
    }
}

fn print_summary(scan: &ScanResult, timezone: Timezone) {
    let totals = &scan.totals;
    let input_total = totals.tokens.input_tokens + totals.tokens.cached_input_tokens;
    let cache_hit = if input_total > 0 {
        (totals.tokens.cached_input_tokens as f64 / input_total as f64) * 100.0
    } else {
        0.0
    };

    let avg_total = totals
        .tokens
        .total_tokens
        .checked_div(totals.requests.max(1))
        .unwrap_or(0);
    let avg_output = totals
        .tokens
        .output_tokens
        .checked_div(totals.requests.max(1))
        .unwrap_or(0);
    let avg_reasoning = totals
        .tokens
        .reasoning_output_tokens
        .checked_div(totals.requests.max(1))
        .unwrap_or(0);
    let active_days = scan
        .daily
        .values()
        .filter(|bucket| bucket.requests > 0)
        .count() as u64;
    let avg_active_day = totals
        .tokens
        .total_tokens
        .checked_div(active_days.max(1))
        .unwrap_or(0);

    let peak_day = format_peak(find_peak(&scan.daily));
    let peak_month = format_peak(find_peak(&scan.monthly));
    let biggest_session = format_session_summary(scan.biggest_session.as_ref(), timezone);

    let total_tokens = totals.tokens.total_tokens as f64;
    let (mix_input, mix_cached, mix_output, mix_reasoning) = if total_tokens > 0.0 {
        (
            (totals.tokens.input_tokens as f64 / total_tokens) * 100.0,
            (totals.tokens.cached_input_tokens as f64 / total_tokens) * 100.0,
            (totals.tokens.output_tokens as f64 / total_tokens) * 100.0,
            (totals.tokens.reasoning_output_tokens as f64 / total_tokens) * 100.0,
        )
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };

    println!(
        "Scanned {} sessions, {} lines ({} errors). Found {} token_count events.",
        scan.files_scanned, scan.lines_seen, scan.lines_failed, scan.token_events
    );
    println!(
        "Totals: {} tokens (in {} | cached {} | out {} | reasoning {}) | LOC +{} / -{}",
        fmt_compact(totals.tokens.total_tokens),
        fmt_compact(totals.tokens.input_tokens),
        fmt_compact(totals.tokens.cached_input_tokens),
        fmt_compact(totals.tokens.output_tokens),
        fmt_compact(totals.tokens.reasoning_output_tokens),
        fmt_compact(totals.loc_added),
        fmt_compact(totals.loc_removed),
    );
    println!(
        "Activity: requests {} | prompts {} | sessions {} | active days {} | avg/request {} | avg/active day {}",
        totals.requests,
        totals.prompts,
        totals.sessions,
        active_days,
        fmt_compact(avg_total),
        fmt_compact(avg_active_day),
    );
    println!(
        "Averages/request: output {} | reasoning {} | cache hit {:.1}%",
        fmt_compact(avg_output),
        fmt_compact(avg_reasoning),
        cache_hit
    );
    println!(
        "Peaks: day {} | month {} | biggest session {}",
        peak_day, peak_month, biggest_session
    );
    println!(
        "Mix: input {:.1}% | cached {:.1}% | output {:.1}% | reasoning {:.1}%",
        mix_input, mix_cached, mix_output, mix_reasoning
    );
}

fn fmt_compact(value: u64) -> String {
    const ONE_K: f64 = 1_000.0;
    const ONE_M: f64 = 1_000_000.0;
    const ONE_B: f64 = 1_000_000_000.0;
    let v = value as f64;

    let (n, suffix) = if v >= ONE_B {
        (v / ONE_B, "B")
    } else if v >= ONE_M {
        (v / ONE_M, "M")
    } else if v >= ONE_K {
        (v / ONE_K, "k")
    } else {
        return value.to_string();
    };

    if n >= 10.0 {
        format!("{:.0}{}", n, suffix)
    } else {
        format!("{:.1}{}", n, suffix)
    }
}

fn expand_root(root: Option<PathBuf>) -> Result<PathBuf> {
    let path = root.unwrap_or_else(|| PathBuf::from("~/.codex/sessions"));
    let path_str = path.to_string_lossy();

    if let Some(stripped) = path_str.strip_prefix("~/") {
        let home = home_dir()?;
        return Ok(home.join(stripped));
    }

    if path_str == "~" {
        let home = home_dir()?;
        return Ok(home);
    }

    Ok(path)
}

fn home_dir() -> Result<PathBuf> {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }

    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return Ok(PathBuf::from(profile));
        }
    }

    if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let mut combined = String::with_capacity(drive.len() + path.len());
        combined.push_str(&drive);
        combined.push_str(&path);

        if !combined.is_empty() {
            return Ok(PathBuf::from(combined));
        }
    }

    Err(anyhow!("Home directory is not set"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn counts_loc_from_apply_patch_input() {
        let value = json!({
            "payload": {
                "type": "custom_tool_call",
                "status": "completed",
                "name": "apply_patch",
                "input": "*** Begin Patch\n*** Update File: demo.txt\n@@\n-old\n+new\n+next\n*** End Patch"
            }
        });

        assert_eq!(parse_loc_delta(&value), Some((2, 1)));
    }

    #[test]
    fn counts_patch_loc_from_function_output() {
        let value = json!({
            "payload": {
                "type": "function_call_output",
                "output": "*** Begin Patch\n*** Update File: demo.txt\n@@\n-old\n+new\n*** End Patch\n",
            }
        });

        assert_eq!(parse_loc_delta(&value), Some((1, 1)));
    }

    #[test]
    fn parse_loc_from_text_skips_headers() {
        let patch = "+++ demo\n--- demo\n-removed\n+added\n";
        assert_eq!(parse_loc_from_text(patch), (1, 1));
    }
}
