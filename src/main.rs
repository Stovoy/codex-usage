use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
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
}

impl UsageBucket {
    fn add_usage(&mut self, usage: TokenUsage) {
        self.tokens += usage;
        self.requests += 1;
    }

    fn merge(&mut self, other: UsageBucket) {
        self.tokens += other.tokens;
        self.requests += other.requests;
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
    }
}

fn merge_buckets(left: &mut BTreeMap<String, UsageBucket>, right: BTreeMap<String, UsageBucket>) {
    for (key, bucket) in right {
        left.entry(key).or_default().merge(bucket);
    }
}

#[derive(Debug)]
struct TokenEvent {
    timestamp: DateTime<Utc>,
    usage: TokenUsage,
}

#[derive(Debug, Clone, Copy)]
enum Timezone {
    Local,
    Named(Tz),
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

    print_summary(&scan);

    if show_yearly {
        render_chart(
            "Yearly usage",
            &scan.yearly,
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

    if show_daily {
        render_chart(
            "Daily usage",
            &scan.daily,
            chart_rows,
            args.width,
            args.metric,
        );
    }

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
                "{spinner:.blue} scanning {pos}/{len} files [{elapsed_precise}] {wide_bar}",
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

        let Some(event) = parse_token_event(&value, &mut prev_total, verbose) else {
            continue;
        };

        add_event(&mut result, event, timezone);
    }

    result.files_scanned = 1;
    Ok(result)
}

fn parse_token_event(
    value: &Value,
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

    let timestamp = value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let timestamp = match timestamp {
        Some(ts) => ts,
        None => return None,
    };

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

    Some(TokenEvent { timestamp, usage })
}

fn add_event(result: &mut ScanResult, event: TokenEvent, timezone: Timezone) {
    result.totals.add_usage(event.usage);
    result.token_events += 1;

    let date = date_in_timezone(event.timestamp, timezone);
    let day_key = date.format("%Y-%m-%d").to_string();
    let month_key = date.format("%Y-%m").to_string();
    let year_key = date.format("%Y").to_string();

    result
        .daily
        .entry(day_key)
        .or_default()
        .add_usage(event.usage);
    result
        .monthly
        .entry(month_key)
        .or_default()
        .add_usage(event.usage);
    result
        .yearly
        .entry(year_key)
        .or_default()
        .add_usage(event.usage);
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

        println!(
            "{:<12} {:>8} | {:<bar_width$}  total {:>8}  in {:>8}  cached {:>8}  out {:>8}  reason {:>7}  reqs {:>4}",
            label,
            fmt_compact(value),
            bar,
            fmt_compact(bucket.tokens.total_tokens),
            fmt_compact(bucket.tokens.input_tokens),
            fmt_compact(bucket.tokens.cached_input_tokens),
            fmt_compact(bucket.tokens.output_tokens),
            fmt_compact(bucket.tokens.reasoning_output_tokens),
            bucket.requests,
            bar_width = width
        );
    }
}

fn print_summary(scan: &ScanResult) {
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

    println!(
        "Scanned {} files, {} lines ({} errors). Found {} token_count events.",
        scan.files_scanned, scan.lines_seen, scan.lines_failed, scan.token_events
    );
    println!(
        "Totals: {} tokens (input {} + cached {} → output {} + reasoning {}).",
        fmt_compact(totals.tokens.total_tokens),
        fmt_compact(totals.tokens.input_tokens),
        fmt_compact(totals.tokens.cached_input_tokens),
        fmt_compact(totals.tokens.output_tokens),
        fmt_compact(totals.tokens.reasoning_output_tokens),
    );
    println!(
        "Requests: {} | Avg per request: total {} / output {} / reasoning {} | Cache hit: {:.1}%",
        totals.requests,
        fmt_compact(avg_total),
        fmt_compact(avg_output),
        fmt_compact(avg_reasoning),
        cache_hit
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
        let home = std::env::var("HOME").context("HOME is not set")?;
        return Ok(PathBuf::from(home).join(stripped));
    }

    if path_str == "~" {
        let home = std::env::var("HOME").context("HOME is not set")?;
        return Ok(PathBuf::from(home));
    }

    Ok(path)
}
