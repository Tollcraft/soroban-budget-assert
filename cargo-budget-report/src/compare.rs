//! Pure comparison logic for the `cargo budget-report` baseline/snapshot mode.
//!
//! This module is intentionally side-effect free (no I/O outside reading/writing
//! the baseline TOML file) and contains no CLI parsing. The same functions are
//! used by `--record-baseline`, `--check-baseline`, and the JSON report output.
//!
//! ## Baseline file format
//!
//! ```toml
//! [package.function]
//! cpu_instructions = 1234
//! read_bytes = 100
//! write_bytes = 200
//! ```
//!
//! Sections are sorted alphabetically by `BTreeMap` iteration; together with
//! the explicit metric ordering inside each section, this produces a stable
//! diff in PRs.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// One resource measurement for a single function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurement {
    pub cpu_instructions: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

impl Measurement {
    /// Placeholder used in tests; not part of the public API.
    #[allow(dead_code)]
    pub const fn zero() -> Self {
        Self {
            cpu_instructions: 0,
            read_bytes: 0,
            write_bytes: 0,
        }
    }
}

/// Default tolerance applied to a metric when no override is supplied.
///
/// 10 % matches the project's stated intuition: testnet simulations drift
/// with ledger state, so a small headroom absorbs that noise without masking
/// real regressions.
pub const DEFAULT_TOLERANCE: f64 = 0.10;

/// Keys in the baseline file use `<package>::<function>` because `::`
/// cannot appear in a Cargo package or export name.
pub const KEY_SEPARATOR: &str = "::";

pub fn function_key(package: &str, function: &str) -> String {
    format!("{package}{KEY_SEPARATOR}{function}")
}

/// Configurable tolerance, supplied via CLI (`--tolerance`) or `budget.toml`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tolerance {
    /// Fractional tolerance. `0.10` allows a 10 % increase before failing.
    pub value: f64,
}

impl Tolerance {
    pub const fn new(value: f64) -> Self {
        Self { value }
    }

    /// Returns `true` when `current` is allowed given `baseline` and tolerance.
    ///
    /// Boundary policy: `current == max_allowed` passes; `current > max_allowed`
    /// fails. The ceiling is `floor(baseline * (1 + tolerance))`, evaluated in
    /// integer space: the tolerance is converted once to a parts-per-billion
    /// fixed-point integer and the product is computed in `u128`, so a
    /// tolerance such as `15%` cannot lose its last unit to a binary rounding
    /// error (`100.0 * 1.15` is `114.99999999999999` in `f64`).
    pub fn allows(self, baseline: u64, current: u64) -> bool {
        max_allowed(baseline, self.value) >= current
    }
}

impl Default for Tolerance {
    fn default() -> Self {
        Self {
            value: DEFAULT_TOLERANCE,
        }
    }
}

/// Parse a tolerance value as either a fraction (`"0.05"`) or a percentage
/// (`"5%"` — equivalent to `"0.05"`). Rejects negative values; zero is
/// allowed.
pub fn parse_tolerance(s: &str) -> Result<Tolerance> {
    let trimmed = s.trim();
    let (raw, is_percent) = match trimmed.strip_suffix('%') {
        Some(stripped) => (stripped.trim(), true),
        None => (trimmed, false),
    };
    let parsed: f64 = raw
        .parse()
        .with_context(|| format!("tolerance must be a number (e.g. '5%' or '0.05'), got '{s}'"))?;
    let value = if is_percent { parsed / 100.0 } else { parsed };
    if !value.is_finite() {
        anyhow::bail!("tolerance must be a finite number, got '{s}'");
    }
    if value < 0.0 {
        anyhow::bail!("tolerance must be non-negative, got '{value}'");
    }
    Ok(Tolerance::new(value))
}

/// Fixed-point scale used by [`max_allowed`]: one whole unit in parts per
/// billion. Every tolerance form `parse_tolerance` accepts (`"N%"` and
/// `"0.NN"` decimals) is exactly representable at this resolution, so the
/// ceiling is computed without a lossy `f64` product.
const PPB: u128 = 1_000_000_000;

/// Compute the largest allowed value for a given baseline + tolerance.
///
/// The result is `floor(baseline * (1 + tolerance))`, computed in integer
/// space rather than as a `f64` product: `(1 + tolerance)` is scaled to a
/// fixed-point integer in parts per billion and the multiplication is done in
/// `u128`. Doing the arithmetic in `f64` and truncating loses a whole unit
/// whenever the binary rounding error is negative (`100.0 * 1.15` is
/// `114.99999999999999`, which truncates to `114` even though 15 % of 100 is
/// exactly 15). The scaling rounds to nearest because a decimal fraction such
/// as `0.15` stored as an `f64` sits a hair *below* its decimal value and
/// truncating the scaled tolerance would reintroduce the same off-by-one.
///
/// A zero tolerance allows only `current <= baseline`, and a tolerance large
/// enough to overflow saturates at `u64::MAX` (effectively an unlimited
/// ceiling) — this is also what `Tolerance::allows` checks against.
pub fn max_allowed(baseline: u64, tolerance: f64) -> u64 {
    let rhs = 1.0_f64 + tolerance;
    if rhs.is_nan() || rhs <= 0.0 {
        return 0;
    }
    // A cast from a float saturates, so an enormous tolerance becomes
    // `u128::MAX` here and falls out as `u64::MAX` below.
    let rhs_ppb = (rhs * PPB as f64).round() as u128;
    let total = (baseline as u128).saturating_mul(rhs_ppb) / PPB;
    if total >= u64::MAX as u128 {
        u64::MAX
    } else {
        total as u64
    }
}

/// On-disk baseline, keyed by `<package>::<function>`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    /// Section headers to write, sorted alphabetically (`BTreeMap`).
    pub entries: BTreeMap<String, BaselineEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineEntry {
    pub cpu_instructions: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
}

impl BaselineEntry {
    pub fn from_measurement(m: Measurement) -> Self {
        Self {
            cpu_instructions: m.cpu_instructions,
            read_bytes: m.read_bytes,
            write_bytes: m.write_bytes,
        }
    }
}

impl Baseline {
    /// Read a baseline file from disk. A missing file is treated as an error
    /// so that callers (notably `cargo budget-report --check-baseline`) can
    /// surface a clear "run --record-baseline first" message instead of
    /// silently comparing against an empty baseline.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::parse(&contents)
                .with_context(|| format!("failed to parse baseline {}", path.display())),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read baseline {}", path.display()))
            }
        }
    }

    /// Parse TOML content into a `Baseline`. Splitting it from `load` keeps
    /// the parser testable without filesystem setup.
    pub fn parse(content: &str) -> Result<Self> {
        if content.trim().is_empty() {
            anyhow::bail!("baseline TOML must not be empty");
        }
        let value: toml::Value =
            toml::from_str(content).context("baseline TOML could not be parsed")?;
        let root_table = value
            .as_table()
            .context("baseline top-level must be a TOML table")?;

        let mut entries: BTreeMap<String, BaselineEntry> = BTreeMap::new();
        for (key, val) in root_table {
            if key == "schema_version" {
                match val {
                    toml::Value::Integer(v) => {
                        if *v != 1 {
                            anyhow::bail!("unsupported schema_version {v}, expected 1");
                        }
                    }
                    other => {
                        anyhow::bail!(
                            "schema_version must be an integer, got {}",
                            value_kind(other)
                        );
                    }
                }
                continue;
            }
            let (_pkg, _fn_) = match split_key(key) {
                Some((p, f))
                    if !p.is_empty()
                        && !f.is_empty()
                        && !key.contains('.')
                        && !f.contains(KEY_SEPARATOR) =>
                {
                    (p, f)
                }
                _ => {
                    anyhow::bail!(
                        "invalid baseline header '{key}': expected '\"package::function\"' format (e.g. '[\"my-contract::my_function\"]')"
                    );
                }
            };
            if !val.is_table() {
                anyhow::bail!("expected a table for key '{key}', got {}", value_kind(val));
            }
            let inner = val.as_table().expect("checked above").clone();
            let entry = BaselineEntry::parse(&inner)
                .with_context(|| format!("failed to parse entry '{key}'"))?;
            entries.insert(key.clone(), entry);
        }
        Ok(Self { entries })
    }

    /// Serialize the baseline to a deterministic TOML string. Iterating over
    /// `BTreeMap` provides alphabetical key ordering; metric lines inside a
    /// block also have a fixed order so PR diffs stay minimal.
    pub fn to_toml(&self) -> Result<String> {
        let mut out = String::new();
        out.push_str(
            "# budget-baseline.toml\n\
             # Recorded by `cargo budget-report --record-baseline`. Each section\n\
             # `[package.function]` holds the measured CPU instructions, read\n\
             # bytes, and write bytes from `simulateTransaction`. Compare against\n\
             # this file with `cargo budget-report --check-baseline`. Tolerance\n\
             # for regressions is configured in `budget.toml` (top-level plus\n\
             # per-function overrides) and defaults to 10%.\n\n\
             schema_version = 1\n",
        );

        for (key, entry) in &self.entries {
            writeln!(out)?;
            // Keys contain `<package>::<function>`, and bare TOML table
            // headers only accept alphanumeric, `-`, and `_`. Quoting the
            // header eschews the bare-form restrictions and keeps the `::`
            // verbatim.
            writeln!(out, "[\"{key}\"]")?;
            writeln!(out, "cpu_instructions = {}", entry.cpu_instructions)?;
            writeln!(out, "read_bytes = {}", entry.read_bytes)?;
            writeln!(out, "write_bytes = {}", entry.write_bytes)?;
        }
        if self.entries.is_empty() {
            writeln!(out)?;
            writeln!(out, "# (no entries)")?;
        }
        Ok(out)
    }

    /// Atomically write the baseline to disk. Writes to `<path>.tmp` first and
    /// renames, so a partial write never replaces a valid baseline.
    pub fn save(&self, path: &Path) -> Result<()> {
        if path.as_os_str().is_empty() {
            anyhow::bail!("baseline path must not be empty");
        }
        let contents = self.to_toml()?;
        let tmp = sibling_tmp_path(path);
        std::fs::write(&tmp, contents).with_context(|| {
            format!("failed to write baseline temporary file {}", tmp.display())
        })?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to rename {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }
}

impl BaselineEntry {
    fn parse(table: &toml::value::Table) -> Result<Self> {
        for key in table.keys() {
            if !matches!(
                key.as_str(),
                "cpu_instructions" | "read_bytes" | "write_bytes"
            ) {
                anyhow::bail!("unknown metric key '{key}'");
            }
        }
        let get_unsigned = |key: &str| -> Result<u64> {
            let value = table
                .get(key)
                .with_context(|| format!("missing field '{key}'"))?;
            match value {
                toml::Value::Integer(n) if *n >= 0 => Ok(*n as u64),
                toml::Value::Integer(_) => {
                    anyhow::bail!("field '{key}' must be non-negative")
                }
                other => anyhow::bail!(
                    "field '{key}' must be a non-negative integer, got {}",
                    value_kind(other)
                ),
            }
        };
        Ok(Self {
            cpu_instructions: get_unsigned("cpu_instructions")?,
            read_bytes: get_unsigned("read_bytes")?,
            write_bytes: get_unsigned("write_bytes")?,
        })
    }
}

fn value_kind(v: &toml::Value) -> &'static str {
    match v {
        toml::Value::String(_) => "a string",
        toml::Value::Integer(_) => "an integer",
        toml::Value::Float(_) => "a float",
        toml::Value::Boolean(_) => "a boolean",
        toml::Value::Datetime(_) => "a datetime",
        toml::Value::Array(_) => "an array",
        toml::Value::Table(_) => "a table",
    }
}

/// Build a sibling path with `.tmp` appended to the file name. `with_extension`
/// would replace the existing extension (turning `budget-baseline.toml` into
/// `budget-baseline.tmp`), so we have to add the suffix by hand.
fn sibling_tmp_path(path: &Path) -> std::path::PathBuf {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("budget-baseline.toml");
    path.with_file_name(format!("{file_name}.tmp"))
}

// -----------------------------------------------------------------------------
// Comparison report
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    CpuInstructions,
    ReadBytes,
    WriteBytes,
}

impl MetricKind {
    const ALL: &'static [MetricKind] = &[
        MetricKind::CpuInstructions,
        MetricKind::ReadBytes,
        MetricKind::WriteBytes,
    ];

    pub fn label(self) -> &'static str {
        match self {
            MetricKind::CpuInstructions => "cpu_instructions",
            MetricKind::ReadBytes => "read_bytes",
            MetricKind::WriteBytes => "write_bytes",
        }
    }

    fn baseline_value(self, entry: BaselineEntry) -> u64 {
        match self {
            MetricKind::CpuInstructions => entry.cpu_instructions,
            MetricKind::ReadBytes => entry.read_bytes,
            MetricKind::WriteBytes => entry.write_bytes,
        }
    }

    fn current_value(self, m: Measurement) -> u64 {
        match self {
            MetricKind::CpuInstructions => m.cpu_instructions,
            MetricKind::ReadBytes => m.read_bytes,
            MetricKind::WriteBytes => m.write_bytes,
        }
    }
}

/// One measured metric's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Within tolerance.
    Pass,
    /// `current` strictly below baseline — informational improvement.
    Improvement,
    /// `current` strictly above `baseline * (1 + tolerance)`.
    Regression,
}

/// Result for a single `(metric, current)` comparison.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MetricComparison {
    pub metric: MetricKind,
    pub baseline: u64,
    pub current: u64,
    pub tolerance: Tolerance,
    pub verdict: Verdict,
}

impl MetricComparison {
    /// Signed absolute change, `current - baseline`.
    pub fn abs_change(&self) -> i64 {
        i128::from(self.current) as i64 - i128::from(self.baseline) as i64
    }

    /// Signed percentage change relative to the baseline. `None` when the
    /// baseline is zero (any non-zero current is an undefined percentage).
    pub fn pct_change(&self) -> Option<f64> {
        if self.baseline == 0 {
            return None;
        }
        Some((self.abs_change() as f64 / self.baseline as f64) * 100.0)
    }

    /// True when the value is byte-for-byte unchanged from the baseline.
    pub fn is_unchanged(&self) -> bool {
        self.current == self.baseline
    }

    /// Direction of travel, as a colour-independent marker.
    pub fn direction(&self) -> Direction {
        match self.abs_change() {
            0 => Direction::Flat,
            n if n > 0 => Direction::Up,
            _ => Direction::Down,
        }
    }

    /// The `max_allowed` ceiling this comparison was judged against.
    pub fn max_allowed(&self) -> u64 {
        max_allowed(self.baseline, self.tolerance.value)
    }
}

/// Direction of a metric's change, rendered without relying on colour so it
/// survives CI logs and GitHub step summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `current > baseline` — more resource used.
    Up,
    /// `current < baseline` — less resource used.
    Down,
    /// No change.
    Flat,
}

impl Direction {
    /// A short arrow marker: `^` up, `v` down, `=` flat. ASCII so it is
    /// unambiguous in any terminal or log.
    pub fn marker(self) -> &'static str {
        match self {
            Direction::Up => "^",
            Direction::Down => "v",
            Direction::Flat => "=",
        }
    }
}

/// Controls how a [`CheckReport`] is rendered by [`render_report_text`] and
/// [`render_report_markdown`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Drop rows whose value is unchanged from the baseline. In Markdown the
    /// default (unset) collapses them into a `<details>` block instead of
    /// dropping them; setting this omits them entirely from both formats.
    pub hide_unchanged: bool,
}

/// One function's full set of metric findings.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionComparison {
    pub package: String,
    pub function: String,
    pub metrics: Vec<MetricComparison>,
}

impl FunctionComparison {
    pub fn has_regressions(&self) -> bool {
        self.metrics
            .iter()
            .any(|m| matches!(m.verdict, Verdict::Regression))
    }
}

/// A function in the baseline that was not measured in the current run —
/// it may have been renamed or removed from the WASM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleEntry {
    pub package: String,
    pub function: String,
}

/// A function measured in the current run but not present in the baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEntry {
    pub package: String,
    pub function: String,
}

/// Full output of `check_against_baseline`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CheckReport {
    pub compared: Vec<FunctionComparison>,
    pub stale: Vec<StaleEntry>,
    pub new: Vec<NewEntry>,
}

impl CheckReport {
    /// True if any metric regressed beyond its tolerance.
    pub fn has_regressions(&self) -> bool {
        self.compared
            .iter()
            .any(FunctionComparison::has_regressions)
    }

    /// Number of metric-level regressions (can exceed `compared.len()` when a
    /// single function regresses on multiple metrics).
    pub fn regression_count(&self) -> usize {
        self.compared
            .iter()
            .flat_map(|f| f.metrics.iter())
            .filter(|m| matches!(m.verdict, Verdict::Regression))
            .count()
    }
}

/// Compare the current measurements against a baseline using the supplied
/// per-function tolerance overrides.
///
/// `tolerance_overrides` is keyed by `function` only (same tolerance applies
/// regardless of which package the function lives in). Entries in the
/// baseline with no current counterpart go into `CheckReport::stale`;
/// entries in `current` with no baseline counterpart go into `new`.
pub fn check_against_baseline(
    baseline: &Baseline,
    current: &BTreeMap<String, BTreeMap<String, Measurement>>,
    default_tolerance: Tolerance,
    tolerance_overrides: &BTreeMap<String, Tolerance>,
) -> CheckReport {
    let mut report = CheckReport::default();

    for (key, entry) in &baseline.entries {
        let (package, function) = match split_key(key) {
            Some(pair) => pair,
            None => continue, // malformed, ignored
        };
        let current_pkg = match current.get(&package) {
            Some(map) => map,
            None => {
                report.stale.push(StaleEntry {
                    package: package.clone(),
                    function: function.clone(),
                });
                continue;
            }
        };
        let measured = match current_pkg.get(&function) {
            Some(m) => *m,
            None => {
                report.stale.push(StaleEntry {
                    package: package.clone(),
                    function: function.clone(),
                });
                continue;
            }
        };

        let qualified = format!("{package}::{function}");
        let tolerance = tolerance_overrides
            .get(&qualified)
            .or_else(|| tolerance_overrides.get(&function))
            .copied()
            .unwrap_or(default_tolerance);

        let metrics = MetricKind::ALL
            .iter()
            .map(|kind| {
                let baseline_value = kind.baseline_value(*entry);
                let current_value = kind.current_value(measured);
                let verdict = classify(baseline_value, current_value, tolerance);
                MetricComparison {
                    metric: *kind,
                    baseline: baseline_value,
                    current: current_value,
                    tolerance,
                    verdict,
                }
            })
            .collect();

        report.compared.push(FunctionComparison {
            package,
            function,
            metrics,
        });
    }

    collect_new_entries(&mut report.new, baseline, current);

    report
}

/// Collect functions present in `current` but absent from the baseline.
fn collect_new_entries(
    new: &mut Vec<NewEntry>,
    baseline: &Baseline,
    current: &BTreeMap<String, BTreeMap<String, Measurement>>,
) {
    for (package, fns) in current {
        for function in fns.keys() {
            let key = function_key(package, function);
            if !baseline.entries.contains_key(&key) {
                new.push(NewEntry {
                    package: package.clone(),
                    function: function.clone(),
                });
            }
        }
    }
}

/// Classify a single `(baseline, current, tolerance)` triple.
///
/// Boundary policy: `current == max_allowed` passes; only strictly greater
/// triggers a regression. `current < baseline` is reported as Improvement.
fn classify(baseline: u64, current: u64, tolerance: Tolerance) -> Verdict {
    if current <= baseline {
        return if current == baseline {
            Verdict::Pass
        } else {
            Verdict::Improvement
        };
    }
    // current > baseline here; max_allowed == current => Pass, else Regression.
    if tolerance.allows(baseline, current) {
        Verdict::Pass
    } else {
        Verdict::Regression
    }
}

fn split_key(key: &str) -> Option<(String, String)> {
    let (pkg, fn_) = key.split_once(KEY_SEPARATOR)?;
    Some((pkg.to_string(), fn_.to_string()))
}

/// Format a `CheckReport` for human display (terminal table-style output).
pub fn render_report_text(report: &CheckReport, opts: RenderOptions) -> String {
    let mut out = String::new();
    out.push_str("\n=== BASELINE CHECK REPORT ===\n");

    if report.compared.is_empty() && report.new.is_empty() && report.stale.is_empty() {
        out.push_str("\nNo overlap between baseline and current measurements.\n");
        return out;
    }

    if !report.compared.is_empty() {
        out.push_str("\nComparisons:\n");
        out.push_str(&render_comparison_table(&report.compared, opts));
    }

    render_new_entries_text(&mut out, report);
    render_stale_entries_text(&mut out, report);

    let counts = ChangeCounts::of(report);
    out.push_str("\nSummary:\n");
    out.push_str(&format!("  regressions: {}\n", counts.regressions));
    out.push_str(&format!("  improvements: {}\n", counts.improvements));
    out.push_str(&format!("  within tolerance: {}\n", counts.moved_ok));
    out.push_str(&format!("  unchanged: {}\n", counts.unchanged));
    out.push_str(&format!("  new functions: {}\n", report.new.len()));
    out.push_str(&format!("  stale entries: {}\n", report.stale.len()));
    out
}

/// Per-verdict tallies used by both renderers' summary lines.
struct ChangeCounts {
    regressions: usize,
    improvements: usize,
    /// Increased but still inside tolerance.
    moved_ok: usize,
    unchanged: usize,
}

impl ChangeCounts {
    fn of(report: &CheckReport) -> Self {
        let all = || report.compared.iter().flat_map(|f| f.metrics.iter());
        Self {
            regressions: all()
                .filter(|m| matches!(m.verdict, Verdict::Regression))
                .count(),
            improvements: all()
                .filter(|m| matches!(m.verdict, Verdict::Improvement))
                .count(),
            moved_ok: all()
                .filter(|m| matches!(m.verdict, Verdict::Pass) && !m.is_unchanged())
                .count(),
            unchanged: all().filter(|m| m.is_unchanged()).count(),
        }
    }
}

/// Integer with `,` thousands separators, kept dependency-free so `compare`
/// stays free of the main crate's formatting helpers.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn signed_grouped(n: i64) -> String {
    if n < 0 {
        format!("-{}", grouped(n.unsigned_abs()))
    } else {
        format!("+{}", grouped(n as u64))
    }
}

fn status_label(m: &MetricComparison) -> String {
    match m.verdict {
        Verdict::Regression => format!("BREACH (max {})", grouped(m.max_allowed())),
        Verdict::Improvement => "improved".to_string(),
        Verdict::Pass if m.is_unchanged() => "unchanged".to_string(),
        Verdict::Pass => "within tolerance".to_string(),
    }
}

/// A `(function, metric)` row borrowed from a `CheckReport`.
/// One metric row paired with the function it was measured under.
///
/// Both rendering paths (text and Markdown) partition the same borrow-based
/// rows, so naming the pair keeps [`partition_rows`]'s signature readable.
type MetricRow<'a> = (&'a FunctionComparison, &'a MetricComparison);

/// Partition metric rows into (changed, unchanged) for rendering.
fn partition_rows(report: &CheckReport) -> (Vec<MetricRow<'_>>, Vec<MetricRow<'_>>) {
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();
    for row in &report.compared {
        for m in &row.metrics {
            if m.is_unchanged() {
                unchanged.push((row, m));
            } else {
                changed.push((row, m));
            }
        }
    }
    (changed, unchanged)
}

fn render_new_entries_text(out: &mut String, report: &CheckReport) {
    if report.new.is_empty() {
        return;
    }
    out.push_str("\nNew functions (no baseline entry):\n");
    for entry in &report.new {
        out.push_str(&format!("  + {}::{}\n", entry.package, entry.function));
    }
    out.push_str("  Suggestion: re-run with `--record-baseline` to capture them.\n");
}

fn render_stale_entries_text(out: &mut String, report: &CheckReport) {
    if report.stale.is_empty() {
        return;
    }
    out.push_str("\nStale baseline entries (function not in current WASM):\n");
    for entry in &report.stale {
        out.push_str(&format!("  - {}::{}\n", entry.package, entry.function));
    }
    out.push_str("  Suggestion: re-run with `--record-baseline` to clean them up.\n");
}

fn render_new_entries_markdown(out: &mut String, report: &CheckReport) {
    if report.new.is_empty() {
        return;
    }
    let names: Vec<String> = report
        .new
        .iter()
        .map(|e| format!("`{}::{}`", e.package, e.function))
        .collect();
    out.push_str(&format!(
        "\n**New functions** (no baseline entry — re-run `--record-baseline` to capture): {}\n",
        names.join(", ")
    ));
}

fn render_stale_entries_markdown(out: &mut String, report: &CheckReport) {
    if report.stale.is_empty() {
        return;
    }
    let names: Vec<String> = report
        .stale
        .iter()
        .map(|e| format!("`{}::{}`", e.package, e.function))
        .collect();
    out.push_str(&format!(
        "\n**Stale entries** (in baseline, not in current WASM — re-run `--record-baseline` to clean up): {}\n",
        names.join(", ")
    ));
}

fn render_comparison_table(rows: &[FunctionComparison], opts: RenderOptions) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "  {:<26} {:<16} {:>14} {:>14} {:>13} {:>9} {:>4}  status\n",
        "function", "metric", "baseline", "current", "change", "change%", "dir"
    ));
    let mut hidden = 0usize;
    for row in rows {
        for m in &row.metrics {
            if opts.hide_unchanged && m.is_unchanged() {
                hidden += 1;
                continue;
            }
            let pct = match m.pct_change() {
                Some(p) => format!("{p:+.2}%"),
                None => "n/a".to_string(),
            };
            out.push_str(&format!(
                "  {:<26} {:<16} {:>14} {:>14} {:>13} {:>9} {:>4}  {}\n",
                format!("{}::{}", row.package, row.function),
                m.metric.label(),
                grouped(m.baseline),
                grouped(m.current),
                signed_grouped(m.abs_change()),
                pct,
                m.direction().marker(),
                status_label(m),
            ));
        }
    }
    if hidden > 0 {
        out.push_str(&format!("  ({hidden} unchanged metric(s) hidden)\n"));
    }
    out
}

/// Render a [`CheckReport`] as a GitHub-flavored Markdown diff table.
///
/// This is the form written into `$GITHUB_STEP_SUMMARY` by CI, so it has to
/// be valid there: a plain pipe table, `<details>` for the collapsed rows,
/// and no colour (direction is carried by an ASCII marker and the signed
/// change columns). Rows are baseline / current / absolute change /
/// percentage change per metric, with a status that tells a tolerance
/// breach apart from a value that merely moved.
///
/// Default: changed rows in the main table, unchanged rows collapsed into a
/// `<details>` block. With [`RenderOptions::hide_unchanged`], unchanged rows
/// are omitted entirely.
pub fn render_report_markdown(report: &CheckReport, opts: RenderOptions) -> String {
    let mut out = String::new();
    out.push_str("### Baseline comparison\n\n");

    if report.compared.is_empty() && report.new.is_empty() && report.stale.is_empty() {
        out.push_str("_No overlap between baseline and current measurements._\n");
        return out;
    }

    let counts = ChangeCounts::of(report);
    out.push_str(&format!(
        "**{} regressed · {} improved · {} within tolerance · {} unchanged**",
        counts.regressions, counts.improvements, counts.moved_ok, counts.unchanged
    ));
    if !report.new.is_empty() || !report.stale.is_empty() {
        out.push_str(&format!(
            " · {} new · {} stale",
            report.new.len(),
            report.stale.len()
        ));
    }
    out.push_str("\n\n");

    let (changed, unchanged) = partition_rows(report);

    if changed.is_empty() {
        out.push_str("_No metric changed._\n");
    } else {
        out.push_str(&markdown_table(&changed));
    }

    if !opts.hide_unchanged && !unchanged.is_empty() {
        out.push_str(&format!(
            "\n<details>\n<summary>{} unchanged metric(s)</summary>\n\n",
            unchanged.len()
        ));
        out.push_str(&markdown_table(&unchanged));
        out.push_str("\n</details>\n");
    }

    render_new_entries_markdown(&mut out, report);
    render_stale_entries_markdown(&mut out, report);

    out
}

fn markdown_table(rows: &[(&FunctionComparison, &MetricComparison)]) -> String {
    let mut out = String::new();
    out.push_str("| Function | Metric | Baseline | Current | Change | Change % | Dir | Status |\n");
    out.push_str("|---|---|--:|--:|--:|--:|:-:|:--|\n");
    for (row, m) in rows {
        let pct = match m.pct_change() {
            Some(p) => format!("{p:+.2}%"),
            None => "n/a".to_string(),
        };
        out.push_str(&format!(
            "| `{}::{}` | {} | {} | {} | {} | {} | {} | {} |\n",
            row.package,
            row.function,
            m.metric.label(),
            grouped(m.baseline),
            grouped(m.current),
            signed_grouped(m.abs_change()),
            pct,
            m.direction().marker(),
            status_label(m),
        ));
    }
    out
}

/// Build a `Baseline` from the current run's measurements, ready to write to
/// disk with `Baseline::save`. Stale entries in the existing baseline are
/// dropped; new ones replace older values for the same `(package, function)`.
///
/// Splitting this from `save` keeps the merge logic unit-testable.
pub fn build_baseline(current: &BTreeMap<String, BTreeMap<String, Measurement>>) -> Baseline {
    let mut entries = BTreeMap::new();
    for (package, fns) in current {
        for (function, m) in fns {
            let key = function_key(package, function);
            entries.insert(key, BaselineEntry::from_measurement(*m));
        }
    }
    Baseline { entries }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// `derive.rs` builds limit keys with the literal `"{}::{}"` format and
    /// splits them back with `split_once("::")`. Pin the shared separator so
    /// a change here cannot silently break that round trip.
    #[test]
    fn function_key_format_and_split_roundtrip() {
        assert_eq!(KEY_SEPARATOR, "::");
        assert_eq!(
            function_key("amm-pool-contract", "swap"),
            "amm-pool-contract::swap"
        );

        for (pkg, func) in [
            ("amm-pool-contract", "swap"),
            ("pkg", "do_work"),
            ("pkg-with-dash", "fn_with_underscore"),
        ] {
            let key = function_key(pkg, func);
            let (recovered_pkg, recovered_func) = key
                .split_once(KEY_SEPARATOR)
                .expect("key contains the separator");
            assert_eq!(recovered_pkg, pkg, "{key}");
            assert_eq!(recovered_func, func, "{key}");

            // No ambiguity: a package name never absorbs the first colon.
            assert_eq!(key.matches(KEY_SEPARATOR).count(), 1, "{key}");
            assert_eq!(split_key(&key), Some((pkg.to_string(), func.to_string())));
        }
    }

    fn m(cpu: u64, read: u64, write: u64) -> Measurement {
        Measurement {
            cpu_instructions: cpu,
            read_bytes: read,
            write_bytes: write,
        }
    }

    fn current_map() -> BTreeMap<String, BTreeMap<String, Measurement>> {
        let mut pkg = BTreeMap::new();
        pkg.insert("do_expensive_work".to_string(), m(1100, 200, 300));
        pkg.insert("transfer".to_string(), m(900, 100, 200));
        let mut root = BTreeMap::new();
        root.insert("amm-pool-contract".to_string(), pkg);

        let mut other = BTreeMap::new();
        other.insert("ping".to_string(), m(50, 0, 0));
        root.insert("other-crate".to_string(), other);
        root
    }

    fn committed_baseline() -> Baseline {
        let mut entries = BTreeMap::new();
        entries.insert(
            function_key("amm-pool-contract", "do_expensive_work"),
            BaselineEntry::from_measurement(m(1000, 200, 300)),
        );
        entries.insert(
            function_key("amm-pool-contract", "removed_fn"),
            BaselineEntry::from_measurement(m(80, 0, 0)),
        );
        Baseline { entries }
    }

    // -- parse_tolerance / Tolerance ------------------------------------------

    #[test]
    fn tolerance_parses_fraction() {
        assert_eq!(parse_tolerance("0.05").unwrap().value, 0.05);
        assert_eq!(parse_tolerance("0.0").unwrap().value, 0.0);
        assert_eq!(parse_tolerance("0.10").unwrap().value, 0.10);
    }

    #[test]
    fn tolerance_parses_percentage() {
        assert_eq!(parse_tolerance("5%").unwrap().value, 0.05);
        assert_eq!(parse_tolerance("10 %").unwrap().value, 0.10);
    }

    #[test]
    fn tolerance_rejects_negative() {
        let err = parse_tolerance("-0.05").unwrap_err().to_string();
        assert!(err.contains("non-negative"), "got: {err}");
    }

    #[test]
    fn tolerance_rejects_garbage() {
        let err = parse_tolerance("hello").unwrap_err().to_string();
        assert!(err.contains("tolerance must be a number"), "got: {err}");
    }

    #[test]
    fn tolerance_rejects_nan() {
        let err = parse_tolerance("NaN").unwrap_err().to_string();
        assert!(err.contains("finite"), "got: {err}");
    }

    #[test]
    fn tolerance_default_is_ten_percent() {
        let t = Tolerance::default();
        assert!((t.value - 0.10).abs() < f64::EPSILON);
    }

    #[test]
    fn parse_tolerance_edge_cases_and_rejections() {
        // The inclusive ends of the percentage range: "0%" disables headroom
        // while "100%" allows the measurement to double.
        assert!((parse_tolerance("0%").unwrap().value - 0.0).abs() < 1e-9);
        assert!((parse_tolerance("100%").unwrap().value - 1.0).abs() < 1e-9);

        // Decimal and scientific notation describe the same fraction.
        assert!((parse_tolerance("0.001").unwrap().value - 0.001).abs() < 1e-9);
        assert!((parse_tolerance("1e-3").unwrap().value - 0.001).abs() < 1e-9);
        assert!((parse_tolerance("1e-2").unwrap().value - 0.01).abs() < 1e-9);

        // Surrounding whitespace is trimmed, including between the number and
        // the `%` suffix.
        assert!((parse_tolerance(" 15% ").unwrap().value - 0.15).abs() < 1e-9);
        assert!((parse_tolerance(" 10 % ").unwrap().value - 0.10).abs() < 1e-9);
        assert!((parse_tolerance("\t5%\n").unwrap().value - 0.05).abs() < 1e-9);

        // Every malformed input is rejected rather than silently defaulting.
        for input in [
            "",
            "%",
            "abc",
            "-5%",
            "-0.5",
            "NaN",
            "inf",
            "5%%",
            "5 percent",
        ] {
            assert!(
                parse_tolerance(input).is_err(),
                "expected rejection for {input:?}"
            );
        }

        // Error classes stay distinguishable for callers that surface them.
        let negative = parse_tolerance("-5%").unwrap_err().to_string();
        assert!(negative.contains("non-negative"), "got: {negative}");
        let non_finite = parse_tolerance("inf").unwrap_err().to_string();
        assert!(non_finite.contains("finite"), "got: {non_finite}");
    }

    // -- Tolerance::allows / classify boundary math --------------------------

    #[test]
    fn tolerance_allows_value_at_exact_boundary() {
        // baseline = 1000, tol = 0.10 -> max_allowed = 1100
        let t = Tolerance::new(0.10);
        assert!(t.allows(1000, 1099));
        assert!(t.allows(1000, 1100), "== max_allowed must pass");
        assert!(!t.allows(1000, 1101), "one above must fail");
    }

    #[test]
    fn zero_tolerance_allows_only_exact_match() {
        let t = Tolerance::new(0.0);
        assert!(t.allows(1000, 1000));
        assert!(!t.allows(1000, 1001));
        // `current < baseline` is an improvement, not a regression; `allows`
        // (and the `classify` flow) report it as accepted. The math boundary
        // is `current > max_allowed`, not `current != baseline`.
        assert!(t.allows(1000, 999));
    }

    #[test]
    fn zero_baseline_max_allowed_is_always_zero() {
        // `max_allowed` scales the baseline itself, so a zero baseline has
        // nothing to scale: 0 * (1 + tol) == 0 for every tolerance.
        for tol in [0.0, 0.10, 1.0, 10.0] {
            assert_eq!(max_allowed(0, tol), 0, "tolerance {tol} must not help");
        }
    }

    #[test]
    fn zero_baseline_allows_only_zero() {
        // Mathematical consequence: when a baseline metric is zero, any
        // non-zero measurement is a regression no matter how high the
        // tolerance is — even 1000 %. Contract test authors whose baseline
        // records zero for a metric (e.g. `extend_instance_ttl` writes) must
        // keep the metric at zero or override it explicitly; a percentage
        // tolerance cannot create headroom from a zero baseline.
        for tol in [0.0, 0.10, 1.0, 10.0] {
            let t = Tolerance::new(tol);
            assert!(t.allows(0, 0), "tolerance {tol} must allow no change");
            assert!(!t.allows(0, 1), "tolerance {tol} cannot allow +1");
        }
    }

    #[test]
    fn classify_improvement_when_below_baseline() {
        let v = classify(1000, 900, Tolerance::new(0.10));
        assert!(matches!(v, Verdict::Improvement));
    }

    #[test]
    fn classify_pass_when_within_tolerance() {
        let v = classify(1000, 1100, Tolerance::new(0.10));
        assert!(matches!(v, Verdict::Pass));
    }

    #[test]
    fn classify_regression_when_above_tolerance() {
        let v = classify(1000, 1101, Tolerance::new(0.10));
        assert!(matches!(v, Verdict::Regression));
    }

    #[test]
    fn classify_pass_when_exactly_equal() {
        let v = classify(1000, 1000, Tolerance::new(0.10));
        assert!(matches!(v, Verdict::Pass));
    }

    // -- max_allowed exact-ceiling table --------------------------------------

    #[test]
    fn max_allowed_is_exact_for_fifteen_percent() {
        // `100.0 * 1.15` is `114.99999999999999` in f64; truncating it yields
        // 114, so 115 used to be reported as a regression at `--tolerance 15%`.
        assert_eq!(max_allowed(100, 0.15), 115);
        assert_eq!(max_allowed(1000, 0.15), 1150);
        assert_eq!(max_allowed(1_000_000, 0.15), 1_150_000);
    }

    #[test]
    fn max_allowed_truncates_fractional_ceilings() {
        // Not rounded up to hide the error: 1104.9 stays 1104.
        assert_eq!(max_allowed(1000, 0.1049), 1104);
        // `0.07` is stored just below its decimal value; still exact.
        assert_eq!(max_allowed(1000, 0.07), 1070);
        assert_eq!(max_allowed(100, 0.0), 100);
    }

    #[test]
    fn max_allowed_saturates_on_overflow() {
        assert_eq!(max_allowed(u64::MAX, 0.10), u64::MAX);
        assert_eq!(max_allowed(u64::MAX, 100.0), u64::MAX);
        assert_eq!(max_allowed(u64::MAX, f64::INFINITY), u64::MAX);
    }

    #[test]
    fn max_allowed_ceiling_is_exact_for_every_whole_percent() {
        for baseline in [100_u64, 1_000, 1_000_000, 100_000_000] {
            for pct in 1_u64..=100 {
                let tolerance = parse_tolerance(&format!("{pct}%")).unwrap();
                // floor(baseline * (1 + pct/100)) == baseline + floor(baseline * pct / 100)
                let expected = baseline + (baseline as u128 * pct as u128 / 100) as u64;
                assert_eq!(
                    max_allowed(baseline, tolerance.value),
                    expected,
                    "baseline {baseline} at {pct}% must have ceiling {expected}"
                );
                assert!(
                    tolerance.allows(baseline, expected),
                    "baseline {baseline} at {pct}%: {expected} == ceiling must pass"
                );
                assert!(
                    !tolerance.allows(baseline, expected + 1),
                    "baseline {baseline} at {pct}%: {} (ceiling + 1) must fail",
                    expected + 1
                );
            }
        }
    }

    #[test]
    fn check_treats_exact_percentage_ceiling_as_pass() {
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(100, 0, 0)),
            )]),
        };
        let tolerance = parse_tolerance("15%").unwrap();

        let at_ceiling = BTreeMap::from([(
            "amm-pool-contract".to_string(),
            BTreeMap::from([("do_expensive_work".to_string(), m(115, 0, 0))]),
        )]);
        let report = check_against_baseline(&baseline, &at_ceiling, tolerance, &BTreeMap::new());
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        assert_eq!(cpu.max_allowed(), 115, "printed ceiling must match maths");
        assert!(matches!(cpu.verdict, Verdict::Pass));
        assert_eq!(report.regression_count(), 0);

        let one_above = BTreeMap::from([(
            "amm-pool-contract".to_string(),
            BTreeMap::from([("do_expensive_work".to_string(), m(116, 0, 0))]),
        )]);
        let report = check_against_baseline(&baseline, &one_above, tolerance, &BTreeMap::new());
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        assert!(matches!(cpu.verdict, Verdict::Regression));
        assert_eq!(report.regression_count(), 1);
    }

    // -- check_against_baseline ----------------------------------------------

    #[test]
    fn check_no_regressions_no_stale_no_new() {
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(1000, 200, 300)),
            )]),
        };
        let mut pkg = BTreeMap::new();
        pkg.insert("do_expensive_work".to_string(), m(1100, 200, 300));
        let mut current = BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);

        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert_eq!(report.regression_count(), 0);
        assert!(report.stale.is_empty());
        assert!(report.new.is_empty());
    }

    #[test]
    fn check_clear_dropkick_regression() {
        // Anchors the boundary contract the opposite way: a value so far above
        // `max_allowed` that there is no room for floating-point argument.
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(1000, 200, 300)),
            )]),
        };
        let mut pkg = BTreeMap::new();
        pkg.insert("do_expensive_work".to_string(), m(2000, 1000, 1000));
        let mut current = BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert!(report.has_regressions());
        assert_eq!(report.regression_count(), 3);
    }

    #[test]
    fn baseline_load_missing_file_returns_error() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "cargo_budget_report_compare_missing_{}.toml",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let err = Baseline::load(&path).unwrap_err().to_string();
        assert!(err.contains("failed to read baseline"), "got: {err}");
    }

    #[test]
    fn baseline_load_rejects_empty_path_and_loads_valid_file() {
        let err = Baseline::load(Path::new(""))
            .expect_err("an empty path must not silently produce an empty baseline")
            .to_string();
        assert!(err.contains("failed to read baseline"), "got: {err}");

        let expected = Baseline {
            entries: BTreeMap::from([(
                function_key("pkg", "run"),
                BaselineEntry::from_measurement(m(10, 20, 30)),
            )]),
        };
        let dir = tempfile::tempdir().expect("temporary directory should be created");
        let path = dir.path().join("baseline.toml");
        std::fs::write(
            &path,
            expected.to_toml().expect("baseline should serialize"),
        )
        .expect("baseline fixture should be written");
        assert_eq!(
            Baseline::load(&path).expect("a valid baseline should load"),
            expected
        );
    }

    #[test]
    fn check_passes_at_exact_tolerance_boundary() {
        let baseline = committed_baseline();
        let current = current_map();
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());

        // do_expensive_work cpu jumped 1000 -> 1100; baseline * 1.10 == 1100,
        // so 1100 must be Pass, not Regression.
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        assert_eq!(
            cpu.baseline, 1000,
            "test setup: baseline value must be 1000"
        );
        assert_eq!(cpu.current, 1100, "test setup: current value must be 1100");
        assert!(matches!(cpu.verdict, Verdict::Pass));
    }

    #[test]
    fn check_reports_regression_just_above_tolerance() {
        let baseline = committed_baseline();
        // Override the cpu value to 1101 (1 above max_allowed) without touching
        // read_bytes/write_bytes, so we only assert the cpu metric regresses.
        let mut pkg = BTreeMap::new();
        pkg.insert("do_expensive_work".to_string(), m(1101, 200, 300));
        let mut current = BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);

        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        assert!(matches!(cpu.verdict, Verdict::Regression));
    }

    #[test]
    fn check_reports_stale_entries() {
        let baseline = committed_baseline();
        let current = current_map();
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert!(
            report
                .stale
                .iter()
                .any(|s| s.package == "amm-pool-contract" && s.function == "removed_fn"),
            "expected stale entry for removed_fn"
        );
    }

    #[test]
    fn check_reports_new_entries() {
        let baseline = committed_baseline();
        let current = current_map();
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert!(
            report
                .new
                .iter()
                .any(|n| n.package == "other-crate" && n.function == "ping"),
            "expected new entry for ping"
        );
    }

    #[test]
    fn check_applies_per_function_tolerance_override() {
        let baseline = committed_baseline();
        let current = current_map();
        // Tight override on do_expensive_work at 0.05 makes 1100 regress.
        let mut overrides = BTreeMap::new();
        overrides.insert("do_expensive_work".to_string(), Tolerance::new(0.05));
        let report = check_against_baseline(&baseline, &current, Tolerance::new(0.10), &overrides);
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        assert!(matches!(cpu.verdict, Verdict::Regression));
    }

    #[test]
    fn check_per_function_override_can_relax_global_tolerance() {
        let baseline = committed_baseline();
        let current = current_map();
        let mut overrides = BTreeMap::new();
        overrides.insert("do_expensive_work".to_string(), Tolerance::new(0.50));
        let report = check_against_baseline(&baseline, &current, Tolerance::new(0.0), &overrides);
        let cpu = find_metric(
            &report,
            "amm-pool-contract",
            "do_expensive_work",
            MetricKind::CpuInstructions,
        );
        // Global is 0% which would regress on 1100 vs 1000; override 50% saves it.
        assert!(matches!(cpu.verdict, Verdict::Pass));
    }

    #[test]
    fn check_improvement_does_not_count_as_regression() {
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(1000, 200, 300)),
            )]),
        };
        let mut pkg = BTreeMap::new();
        pkg.insert("do_expensive_work".to_string(), m(700, 100, 50));
        let mut current = BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert!(!report.has_regressions());
        assert_eq!(report.regression_count(), 0);
        let improvements: Vec<_> = report
            .compared
            .iter()
            .flat_map(|f| f.metrics.iter())
            .filter(|m| matches!(m.verdict, Verdict::Improvement))
            .collect();
        assert_eq!(improvements.len(), 3);
    }

    #[test]
    fn check_stale_and_new_entries_never_fail_run() {
        let baseline = committed_baseline();
        let current = current_map();
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        // Stale and new entries are informational; they must not flip
        // has_regressions() on their own.
        assert!(
            !report.has_regressions(),
            "stale/new entries caused false regression"
        );
    }

    #[test]
    fn check_regression_count_sums_metric_level_findings() {
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(1000, 200, 300)),
            )]),
        };
        let mut pkg = BTreeMap::new();
        // All three metrics regress (current > max_allowed for each).
        pkg.insert("do_expensive_work".to_string(), m(2000, 1000, 1000));
        let mut current = BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);
        let report =
            check_against_baseline(&baseline, &current, Tolerance::new(0.10), &BTreeMap::new());
        assert!(report.has_regressions());
        assert_eq!(report.regression_count(), 3);
    }

    // -- build_baseline / save / parse / to_toml round-trip -----------------

    #[test]
    fn build_baseline_replaces_entries_for_known_functions() {
        let current = current_map();
        // Simplest merge: build_baseline is "current wins, no merging with old".
        let new = build_baseline(&current);
        assert_eq!(
            new.entries
                .get(&function_key("amm-pool-contract", "do_expensive_work"))
                .map(|e| e.cpu_instructions),
            Some(1100)
        );
        // removed_fn is dropped (not in current).
        assert!(!new
            .entries
            .contains_key(&function_key("amm-pool-contract", "removed_fn")));
    }

    #[test]
    fn baseline_round_trip_preserves_all_values() {
        let entries = BTreeMap::from([
            (
                function_key("amm-pool-contract", "do_expensive_work"),
                BaselineEntry::from_measurement(m(123456, 789, 1023)),
            ),
            (
                function_key("amm-pool-contract", "transfer"),
                BaselineEntry::from_measurement(m(1000, 200, 300)),
            ),
            (
                function_key("other-crate", "ping"),
                BaselineEntry::from_measurement(m(7, 0, 0)),
            ),
        ]);
        let baseline = Baseline { entries };
        let serialized = baseline.to_toml().unwrap();
        let parsed = Baseline::parse(&serialized).unwrap();
        assert_eq!(parsed, baseline);

        // Writing -> --record-baseline should be a no-op for unchanged data:
        let again = parsed.to_toml().unwrap();
        assert_eq!(serialized, again, "round-trip must be deterministic");
    }

    #[test]
    fn baseline_to_toml_serializes_empty_and_populated_baselines() {
        let empty = Baseline::default();
        let empty_toml = empty.to_toml().expect("empty baseline should serialize");
        assert!(
            empty_toml.contains("# (no entries)"),
            "empty baseline should be represented explicitly"
        );
        assert_eq!(
            Baseline::parse(&empty_toml).expect("empty baseline TOML should parse"),
            empty
        );

        let populated = Baseline {
            entries: BTreeMap::from([(
                function_key("pkg", "run"),
                BaselineEntry::from_measurement(m(10, 20, 30)),
            )]),
        };
        let populated_toml = populated
            .to_toml()
            .expect("populated baseline should serialize");
        assert!(
            populated_toml.contains("[\"pkg::run\"]"),
            "populated baseline entry should be serialized"
        );
        assert_eq!(
            Baseline::parse(&populated_toml).expect("populated baseline TOML should parse"),
            populated
        );
    }

    #[test]
    fn baseline_toml_emits_sorted_sections() {
        let entries = BTreeMap::from([
            (
                function_key("zeta", "fn"),
                BaselineEntry::from_measurement(m(1, 1, 1)),
            ),
            (
                function_key("alpha", "gn"),
                BaselineEntry::from_measurement(m(2, 2, 2)),
            ),
            (
                function_key("alpha", "fn"),
                BaselineEntry::from_measurement(m(3, 3, 3)),
            ),
        ]);
        let baseline = Baseline { entries };
        let toml = baseline.to_toml().unwrap();
        // BTreeMap iterates alphabetically; lowercase `f` precedes `g` after
        // the shared `alpha::` prefix, so `alpha::fn` comes before
        // `alpha::gn`. Headers are emitted as `["<key>"]` to keep `::` valid
        // in TOML 1.0.
        let alpha_fn = toml.find("[\"alpha::fn\"]").expect("alpha::fn present");
        let alpha_gn = toml.find("[\"alpha::gn\"]").expect("alpha::gn present");
        let zeta = toml.find("[\"zeta::fn\"]").expect("zeta::fn present");
        assert!(alpha_fn < alpha_gn, "alpha::fn must come before alpha::gn");
        assert!(alpha_gn < zeta, "alpha::gn must come before zeta::fn");
    }

    #[test]
    fn baseline_parse_rejects_missing_field() {
        let toml = "[\"a::b\"]\ncpu_instructions = 1\nread_bytes = 1\n";
        let err = format!("{:#}", Baseline::parse(toml).unwrap_err());
        assert!(
            err.contains("write_bytes"),
            "expected missing-field error, got: {err}"
        );
    }

    #[test]
    fn baseline_parse_rejects_empty_content_and_accepts_valid_content() {
        for content in ["", " \n\t "] {
            let err = Baseline::parse(content).expect_err("empty content must be rejected");
            assert!(
                err.to_string().contains("baseline TOML must not be empty"),
                "unexpected error: {err}"
            );
        }

        let content = "[\"pkg::run\"]\ncpu_instructions = 10\nread_bytes = 20\nwrite_bytes = 30\n";
        let parsed = Baseline::parse(content).expect("a representative baseline should parse");
        let entry = parsed.entries.get("pkg::run").expect("entry should exist");
        assert_eq!(entry.cpu_instructions, 10);
        assert_eq!(entry.read_bytes, 20);
        assert_eq!(entry.write_bytes, 30);
    }

    #[test]
    fn baseline_parse_rejects_non_table_top_level_key() {
        let toml = "\"a::b\" = 42\n";
        let err = Baseline::parse(toml).unwrap_err().to_string();
        assert!(
            err.contains("expected a table"),
            "expected table-required error, got: {err}"
        );
    }

    #[test]
    fn baseline_parse_rejects_negative_metric() {
        let toml = "[\"a::b\"]\ncpu_instructions = -1\nread_bytes = 1\nwrite_bytes = 1\n";
        let err = format!("{:#}", Baseline::parse(toml).unwrap_err());
        assert!(err.contains("non-negative"), "got: {err}");
    }

    #[test]
    fn baseline_save_writes_atomically() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "cargo_budget_report_compare_{}.toml",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("p", "f"),
                BaselineEntry::from_measurement(m(100, 200, 300)),
            )]),
        };
        baseline.save(&path).expect("save should succeed");
        let on_disk = std::fs::read_to_string(&path).expect("file exists");
        assert!(on_disk.contains("cpu_instructions = 100"));
        // The `.tmp` sibling is renamed away; it must not exist after save.
        let tmp = sibling_tmp_path(&path);
        assert!(
            !tmp.exists(),
            "tmp sibling {} should not survive",
            tmp.display()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn baseline_save_rejects_empty_path_and_saves_to_valid_path() {
        let baseline = Baseline {
            entries: BTreeMap::from([(
                function_key("p", "f"),
                BaselineEntry::from_measurement(m(100, 200, 300)),
            )]),
        };
        let err = baseline
            .save(Path::new(""))
            .expect_err("an empty path must be rejected");
        assert!(
            err.to_string().contains("baseline path must not be empty"),
            "unexpected error: {err}"
        );

        let dir = tempfile::tempdir().expect("temporary directory should be created");
        let path = dir.path().join("baseline.toml");
        baseline.save(&path).expect("a valid path should be saved");
        assert_eq!(
            Baseline::load(&path).expect("saved baseline should load"),
            baseline
        );
    }

    // -- helpers -------------------------------------------------------------

    fn find_metric<'r>(
        report: &'r CheckReport,
        pkg: &str,
        function: &str,
        metric: MetricKind,
    ) -> &'r MetricComparison {
        report
            .compared
            .iter()
            .find(|f| f.package == pkg && f.function == function)
            .expect("function present in report")
            .metrics
            .iter()
            .find(|m| m.metric == metric)
            .expect("metric present in function")
    }

    // -- diff table rendering ----------------------------------------------

    /// Build a `CheckReport` by comparing `current` against `baseline` at the
    /// default 10% tolerance — the same path `--check-baseline` takes.
    fn report_from(
        baseline: &[(&str, &str, u64, u64, u64)],
        current: &[(&str, &str, u64, u64, u64)],
    ) -> CheckReport {
        let mut base = Baseline::default();
        for (pkg, f, c, r, w) in baseline {
            base.entries.insert(
                function_key(pkg, f),
                BaselineEntry::from_measurement(m(*c, *r, *w)),
            );
        }
        let mut cur: BTreeMap<String, BTreeMap<String, Measurement>> = BTreeMap::new();
        for (pkg, f, c, r, w) in current {
            cur.entry(pkg.to_string())
                .or_default()
                .insert(f.to_string(), m(*c, *r, *w));
        }
        check_against_baseline(&base, &cur, Tolerance::new(0.10), &BTreeMap::new())
    }

    /// Compare `actual` against the golden file at
    /// `tests/golden/<name>`, rewriting it when `UPDATE_GOLDEN=1`.
    fn assert_golden(name: &str, actual: &str) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(name);
        if std::env::var("UPDATE_GOLDEN").as_deref() == Ok("1") {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, actual).unwrap();
            return;
        }
        let expected = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "missing golden {}: {e} (run with UPDATE_GOLDEN=1)",
                path.display()
            )
        });
        assert_eq!(actual, expected, "golden mismatch for {name}");
    }

    #[test]
    fn metric_comparison_change_arithmetic() {
        let mc = MetricComparison {
            metric: MetricKind::CpuInstructions,
            baseline: 1000,
            current: 1250,
            tolerance: Tolerance::new(0.10),
            verdict: Verdict::Regression,
        };
        assert_eq!(mc.abs_change(), 250);
        assert_eq!(mc.pct_change(), Some(25.0));
        assert_eq!(mc.direction(), Direction::Up);
        assert!(!mc.is_unchanged());

        let zero_base = MetricComparison {
            baseline: 0,
            current: 5,
            ..mc
        };
        assert_eq!(
            zero_base.pct_change(),
            None,
            "pct is undefined over a zero baseline"
        );
    }

    #[test]
    fn golden_regression_case() {
        // cpu blows past 10%, read improves, write moves but stays within
        // tolerance, wasm is unchanged; plus one new fn and one stale entry.
        let report = report_from(
            &[
                ("amm", "swap", 1_000_000, 4_096, 512),
                ("amm", "removed", 10, 0, 0),
            ],
            &[
                ("amm", "swap", 1_500_000, 2_048, 540),
                ("amm", "brand_new", 200, 0, 0),
            ],
        );
        assert_golden(
            "baseline_diff_regression.md",
            &render_report_markdown(&report, RenderOptions::default()),
        );
        assert_golden(
            "baseline_diff_regression.txt",
            &render_report_text(&report, RenderOptions::default()),
        );
    }

    #[test]
    fn golden_improvement_case() {
        let report = report_from(
            &[("amm", "swap", 1_000_000, 4_096, 512)],
            &[("amm", "swap", 700_000, 3_000, 400)],
        );
        assert_golden(
            "baseline_diff_improvement.md",
            &render_report_markdown(&report, RenderOptions::default()),
        );
    }

    #[test]
    fn golden_no_change_case() {
        let report = report_from(
            &[("amm", "swap", 1_000_000, 4_096, 512)],
            &[("amm", "swap", 1_000_000, 4_096, 512)],
        );
        // Default collapses the unchanged rows into <details>.
        assert_golden(
            "baseline_diff_no_change.md",
            &render_report_markdown(&report, RenderOptions::default()),
        );
        // hide_unchanged drops them entirely.
        assert_golden(
            "baseline_diff_no_change_hidden.md",
            &render_report_markdown(
                &report,
                RenderOptions {
                    hide_unchanged: true,
                },
            ),
        );
    }

    #[test]
    fn markdown_is_step_summary_safe() {
        let report = report_from(
            &[("amm", "swap", 1_000, 100, 50)],
            &[("amm", "swap", 1_400, 90, 50)],
        );
        let md = render_report_markdown(&report, RenderOptions::default());
        // A GitHub pipe table needs a header row and a delimiter row.
        assert!(md.contains("| Function | Metric |"));
        assert!(md.contains("|---|---|--:|--:|--:|--:|:-:|:--|"));
        // No ANSI escape sequences.
        assert!(!md.contains('\u{1b}'), "must not carry colour codes");
        // Direction is text, not colour.
        assert!(md.contains(" ^ ") || md.contains("| ^ |"));
    }

    #[test]
    fn hide_unchanged_removes_rows_from_text_output() {
        let report = report_from(
            &[("amm", "swap", 1_000, 100, 50), ("amm", "ping", 5, 5, 5)],
            &[("amm", "swap", 1_400, 100, 50), ("amm", "ping", 5, 5, 5)],
        );
        let shown = render_report_text(&report, RenderOptions::default());
        let hidden = render_report_text(
            &report,
            RenderOptions {
                hide_unchanged: true,
            },
        );
        assert!(
            shown.contains("read_bytes"),
            "unchanged read_bytes shown by default"
        );
        assert!(hidden.contains("unchanged metric(s) hidden"));
        assert!(
            hidden.matches("swap").count() < shown.matches("swap").count(),
            "hiding unchanged rows shrinks the table"
        );
    }

    // -- boundary behaviour pins (#1231, #1232, #1233, #1234) ----------------

    fn report_with_regressions() -> CheckReport {
        let tolerance = Tolerance::new(0.10);
        CheckReport {
            compared: vec![
                FunctionComparison {
                    package: "amm-pool-contract".to_string(),
                    function: "swap".to_string(),
                    metrics: vec![
                        MetricComparison {
                            metric: MetricKind::CpuInstructions,
                            baseline: 1_000,
                            current: 1_500,
                            tolerance,
                            verdict: Verdict::Regression,
                        },
                        MetricComparison {
                            metric: MetricKind::ReadBytes,
                            baseline: 100,
                            current: 100,
                            tolerance,
                            verdict: Verdict::Pass,
                        },
                    ],
                },
                FunctionComparison {
                    package: "amm-pool-contract".to_string(),
                    function: "deposit".to_string(),
                    metrics: vec![MetricComparison {
                        metric: MetricKind::CpuInstructions,
                        baseline: 50,
                        current: 75,
                        tolerance,
                        verdict: Verdict::Regression,
                    }],
                },
            ],
            stale: Vec::new(),
            new: Vec::new(),
        }
    }

    #[test]
    fn has_regressions_empty_report_boundary_returns_false() {
        assert!(!CheckReport::default().has_regressions());
    }

    #[test]
    fn has_regressions_report_with_regressed_metric_returns_true() {
        assert!(report_with_regressions().has_regressions());
    }

    #[test]
    fn regression_count_empty_report_boundary_returns_zero() {
        assert_eq!(CheckReport::default().regression_count(), 0);
    }

    #[test]
    fn regression_count_counts_every_regressed_metric() {
        assert_eq!(report_with_regressions().regression_count(), 2);
    }

    #[test]
    fn render_report_text_empty_report_boundary_is_pinned() {
        let rendered = render_report_text(&CheckReport::default(), RenderOptions::default());
        assert!(!rendered.is_empty());
        assert_eq!(
            rendered,
            "\n=== BASELINE CHECK REPORT ===\n\nNo overlap between baseline and current measurements.\n"
        );
    }

    #[test]
    fn render_report_text_with_regressions_includes_table_and_summary() {
        let rendered = render_report_text(&report_with_regressions(), RenderOptions::default());
        assert!(!rendered.contains("No overlap between baseline and current measurements."));
        assert!(rendered.contains("=== BASELINE CHECK REPORT ==="));
        assert!(rendered.contains("Comparisons:"));
        assert!(rendered.contains("amm-pool-contract::swap"));
        assert!(rendered.contains("amm-pool-contract::deposit"));
        assert!(rendered.contains("BREACH (max 1,100)"));
        assert!(rendered.contains("  regressions: 2\n"));
    }

    #[test]
    fn render_report_markdown_empty_report_boundary_is_pinned() {
        let rendered = render_report_markdown(&CheckReport::default(), RenderOptions::default());
        assert!(!rendered.is_empty());
        assert_eq!(
            rendered,
            "### Baseline comparison\n\n_No overlap between baseline and current measurements._\n"
        );
    }

    #[test]
    fn render_report_markdown_with_regressions_includes_table_and_counts() {
        let rendered = render_report_markdown(&report_with_regressions(), RenderOptions::default());
        assert!(!rendered.contains("No overlap between baseline and current measurements."));
        assert!(rendered.contains("### Baseline comparison"));
        assert!(
            rendered.contains("**2 regressed · 0 improved · 0 within tolerance · 1 unchanged**")
        );
        assert!(rendered.contains(
            "| Function | Metric | Baseline | Current | Change | Change % | Dir | Status |"
        ));
        assert!(rendered.contains("| `amm-pool-contract::swap` | cpu_instructions |"));
        assert!(rendered.contains("| `amm-pool-contract::deposit` | cpu_instructions |"));
        assert!(rendered.contains("<summary>1 unchanged metric(s)</summary>"));
    }

    // -- MetricKind::label boundary behaviour pin (#1223) -------------------

    #[test]
    fn label_cpu_instructions_boundary_returns_cpu_instructions() {
        assert_eq!(MetricKind::CpuInstructions.label(), "cpu_instructions");
    }

    #[test]
    fn label_non_boundary_variants_return_expected_names() {
        assert_eq!(MetricKind::ReadBytes.label(), "read_bytes");
        assert_eq!(MetricKind::WriteBytes.label(), "write_bytes");
    }
}
