# codex-usage

Small Rust CLI that scans Codex CLI session logs (default `~/.codex/sessions`) and prints token-usage summaries with ASCII bar charts.

## Install

```sh
cargo install --path .
```

Or run in-place during development:

```sh
cargo run -- --help
```

## Usage

The tool shows a live progress bar while scanning session files, then prints summaries and charts.

```
codex-usage [FLAGS]
```

- `--root DIR` scan a custom sessions directory (defaults to `~/.codex/sessions`)
- `--daily` / `--monthly` / `--yearly` choose which breakdowns to show (all shown by default)
- `--rows N` number of rows to display per chart (default 30)
- `--all` show every row (no per-chart cap)
- `--width N` bar width in characters (default 48)
- `--metric total|input|cached|output|reasoning|requests` value that scales the bars (default `total`)
- `--timezone TZ` bucket timestamps in a specific timezone (IANA name); defaults to your local time
- `--verbose` log parse errors for malformed lines

### Common examples

Show recent daily output-token emphasis:

```sh
codex-usage --metric output --daily --rows 10
```

Compare monthly cache usage with narrower bars:

```sh
codex-usage --metric cached --monthly --width 32
```

Point at a custom sessions folder:

```sh
codex-usage --root /path/to/sessions
```

## Output

The tool prints a summary (token totals and mix, requests/prompts/sessions, active-day averages, cache hit, code churn, peaks) followed by bar charts for each requested granularity. Each row shows totals plus prompts, sessions, and LOC +/- alongside per-bucket token stats so you can quickly spot heavy days or months.
