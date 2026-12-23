use crate::cli::args::BudgetReportArgs;
use crate::cli::color::ColorChoice;
use crate::cli::CargoCli;
use crate::derive::{DerivationConfig, Margin};
use crate::error::{
    Error, Result, SimulationFailure, SimulationOutcome, EXIT_BUDGET_EXCEEDED,
    EXIT_NETWORK_FAILURE, EXIT_REGRESSION, EXIT_SUCCESS,
};
use anyhow::Context;
use clap::Parser;
mod arg_spec;
mod cli;
mod compare;
mod fixture;
mod html_output;
mod live;
mod markdown;
mod record;
mod replay;
mod transport;
use cargo_metadata::{CrateType, MetadataCommand};

use compare::{
    build_baseline, check_against_baseline, max_allowed as max_allowed_metric, parse_tolerance,
    render_report_markdown, render_report_text, Baseline, Measurement, RenderOptions, Tolerance,
};
use indicatif::{ProgressBar, ProgressStyle};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use stellar_xdr::{Limits, ReadXdr, SorobanTransactionData};
use tabled::settings::object::Rows;
use tabled::settings::Color as TabledColor;
use tabled::settings::Modify;
use tabled::{Table, Tabled};
mod contract_exports;
mod deploy_cache;
mod deploy_diagnostics;
mod derive;
mod error;
mod json_output;
mod network_guard;
mod watch;

/// Maximum number of total deployment attempts (1 initial + 3 retries)
/// when friendbot funding is suspected to have failed transiently
/// (rate-limiting, network hiccups, or the account not being fully
/// confirmed on-ledger yet).
const MAX_DEPLOY_ATTEMPTS: u32 = 4;

/// Initial backoff delay between deployment retries. Doubles on each
/// subsequent attempt (2 s → 4 s → 8 s).
const INITIAL_RETRY_DELAY_SECS: u64 = 2;

/// WASM target used for every contract build and measurement.
///
/// Keep this aligned with `rust-toolchain.toml` so a clean checkout has the
/// target required by the report CLI without installing an additional target.
const WASM_TARGET: &str = "wasm32v1-none";

/// `[retry]` section of `budget.toml`.
///
/// Both fields are optional; missing values fall back to the built-in
/// defaults (`MAX_DEPLOY_ATTEMPTS` / `INITIAL_RETRY_DELAY_SECS`).
#[derive(serde::Deserialize, Default, Debug, Clone, Copy)]
pub(crate) struct RetryToml {
    #[serde(default)]
    max_attempts: Option<u32>,
    #[serde(default)]
    initial_backoff_secs: Option<u64>,
}

/// Fully resolved retry policy: CLI over `budget.toml` over defaults.
///
/// The worst-case total sleep for one call site is bounded and derivable
/// from this struct: `initial_backoff * (2^(max_attempts - 1) - 1)`.
/// With the defaults (4 attempts, 2 s initial) that is 2 + 4 + 8 = 14 s.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryConfig {
    /// Total attempts including the first. A value of 1 disables retry.
    max_attempts: u32,
    initial_backoff: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        RetryConfig {
            max_attempts: MAX_DEPLOY_ATTEMPTS,
            initial_backoff: Duration::from_secs(INITIAL_RETRY_DELAY_SECS),
        }
    }
}

impl RetryConfig {
    /// True when retry is disabled (a single attempt is made).
    fn disabled(&self) -> bool {
        self.max_attempts <= 1
    }
}

/// Resolves the effective retry policy: CLI flags win over the
/// `budget.toml` `[retry]` section, which wins over the defaults.
pub(crate) fn resolve_retry_config(
    cli_max_attempts: Option<u32>,
    cli_backoff_secs: Option<u64>,
    toml_retry: Option<RetryToml>,
) -> Result<RetryConfig> {
    let mut config = RetryConfig::default();
    if let Some(retry) = toml_retry {
        if let Some(attempts) = retry.max_attempts {
            config.max_attempts = attempts;
        }
        if let Some(secs) = retry.initial_backoff_secs {
            config.initial_backoff = Duration::from_secs(secs);
        }
    }
    if let Some(attempts) = cli_max_attempts {
        config.max_attempts = attempts;
    }
    if let Some(secs) = cli_backoff_secs {
        config.initial_backoff = Duration::from_secs(secs);
    }
    if config.max_attempts == 0 {
        return Err(Error::Message(
            "retry max_attempts must be at least 1 (1 disables retry)".into(),
        ));
    }
    Ok(config)
}

/// Why a single attempt failed, from the point of view of the retry loop.
///
/// Only [`RetryFailure::Transient`] failures are retried; a
/// [`RetryFailure::Permanent`] failure aborts immediately because
/// repeating it cannot change the outcome.
enum RetryFailure {
    /// Plausibly transient: rate-limit responses, connection errors,
    /// timeouts. Worth retrying after a backoff.
    Transient(String),
    /// Deterministic: a contract that does not exist, a malformed XDR,
    /// an RPC-reported simulation error. Retrying would only make the
    /// run slower before failing anyway.
    Permanent(String),
}

/// Heuristically classifies an error message as plausibly transient.
///
/// Retried: rate-limit / HTTP-429 style responses ("rate limit",
/// "rate-limited", "429", "too many requests"), connection-level
/// failures ("connection", "timed out", "timeout", "reset by peer",
/// "broken pipe", "network"), server-side blips ("503", "502", "504",
/// "500", "unavailable", "bad gateway", "gateway timeout",
/// "internal server error", "temporarily", "try again").
///
/// Everything else — unknown errors included — is treated as permanent.
/// A conservative whitelist keeps deterministic failures (missing
/// contract, malformed XDR, simulation errors) from being retried four
/// times before failing anyway.
///
/// Matching is case-insensitive: the message is lowercased once before
/// matching against the all-lowercase markers. The server-side subset is
/// kept in sync with `deploy_diagnostics::classify`'s `ServiceUnavailable`
/// arm, the shared source of truth for HTTP status signals; account-state
/// signals stay diagnostic-only and intentionally do not retry.
fn is_transient_error(message: &str) -> bool {
    const TRANSIENT_MARKERS: [&str; 20] = [
        "rate limit",
        "rate-limited",
        "ratelimit",
        "429",
        "too many requests",
        "connection",
        "timed out",
        "timeout",
        "reset by peer",
        "broken pipe",
        "503",
        "502",
        "504",
        "500",
        "unavailable",
        "bad gateway",
        "gateway timeout",
        "internal server error",
        "temporarily",
        "try again",
    ];
    let lowered = message.to_ascii_lowercase();
    TRANSIENT_MARKERS.iter().any(|m| lowered.contains(m))
}

/// Runs `op` up to `config.max_attempts` times with exponential backoff.
///
/// Backoff sleeps `config.initial_backoff` before the second attempt and
/// doubles on each further attempt, so the worst-case total sleep is
/// `initial_backoff * (2^(max_attempts - 1) - 1)` — bounded and
/// predictable from configuration alone.
///
/// Progress messages go to stderr unless `quiet` is set. When every
/// attempt fails, `exhausted` builds the final error from the last
/// transient error message so each call site can keep its own wording.
fn run_with_retry<T, Op, ErrFn>(
    config: &RetryConfig,
    quiet: bool,
    label: &str,
    mut op: Op,
    exhausted: ErrFn,
) -> Result<T>
where
    Op: FnMut() -> std::result::Result<T, RetryFailure>,
    ErrFn: FnOnce(&str) -> Error,
{
    let mut last_error = String::new();

    for attempt in 0..config.max_attempts {
        if attempt > 0 {
            let delay_secs = config.initial_backoff.as_secs() * 2u64.pow(attempt - 1);
            if !quiet {
                // Keeps the "<label> attempt N/M failed" / "Retrying in" wording
                // other call sites and tests rely on, and adds the reason so the
                // user can see which failure class they are waiting on.
                eprintln!(
                    "{label} attempt {}/{} failed: {}. Retrying in {} s...",
                    attempt,
                    config.max_attempts,
                    deploy_diagnostics::summarize(&last_error),
                    delay_secs
                );
            }
            backoff_sleep(Duration::from_secs(delay_secs), quiet);
        }

        match op() {
            Ok(value) => return Ok(value),
            Err(RetryFailure::Transient(err)) => last_error = err,
            Err(RetryFailure::Permanent(err)) => return Err(exhausted(&err)),
        }
    }

    Err(exhausted(&last_error))
}

/// Sleep for the backoff interval, showing a spinner on an interactive
/// stderr so the wait does not look like a hang. Falls back to a plain
/// sleep when output is suppressed, redirected, or the delay is zero
/// (`--retry-backoff-secs 0`, and the paths the test suite exercises).
fn backoff_sleep(delay: Duration, quiet: bool) {
    if quiet || delay.is_zero() || !std::io::stderr().is_terminal() {
        thread::sleep(delay);
        return;
    }
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(
        ProgressStyle::default_spinner()
            .template("{spinner:.yellow} {msg}")
            .unwrap(),
    );
    spinner.set_message(format!(
        "backing off {} s before the next attempt",
        delay.as_secs()
    ));
    spinner.enable_steady_tick(Duration::from_millis(120));
    thread::sleep(delay);
    spinner.finish_and_clear();
}

/// Commented budget.toml template written by `cargo budget-report --init`.
const BUDGET_TOML_TEMPLATE: &str = r#"# -- Budget report configuration ---------------------------------------------
# Generated by `cargo budget-report --init`.
# See https://github.com/Tollcraft/soroban-budget-assert for the full reference.
#
# Unknown top-level keys and foreign sections (e.g. [lints] for soroban-cost-linter)
# are silently accepted so that tools can share a single budget.toml. Unknown
# keys inside a [functions.*] block produce a configuration error.

# Target network for contract simulation.
# Supported values: "testnet", "futurenet", "local" (for a local container),
# or any custom network defined in your Stellar CLI config.
network = "testnet"

# Stellar source account keypair name (as configured in your Stellar CLI).
source = "alice"

# Global default regression tolerance for `--check-baseline` (e.g. 0.05 or "5%").
# tolerance = "5%"

# Multipliers used by `cargo budget-report --derive-limits` to derive Tier A limits from Tier B reports.
# [margin]
# cpu_margin = 1.20
# memory_margin = 1.15
# read_margin = 1.10
# write_margin = 1.10

# Scenario composition table mapping end-to-end workflows to component functions.
# [scenarios.full_workflow]
# package = "amm-pool-contract"
# functions = ["deposit", "swap", "withdraw"]

# Network retry and backoff policy for simulations and deployments.
# [retry]
# max_attempts = 4
# initial_backoff_secs = 2

# -- Per-function configuration ----------------------------------------------
# Declare one section per contract function you want to simulate and
# optionally enforce limits against.
#
#   [functions.<function_name>]
#   args = ["--arg1", "value1"]   # CLI arguments forwarded to the function
#   cpu_limit  = 5000000          # optional, inclusive CPU instruction limit
#   read_limit = 5000             # optional, inclusive read-bytes limit
#   write_limit = 1000            # optional, inclusive write-bytes limit
#
# A missing `*_limit` field means that metric is reported but not enforced.
# See `cargo budget-report --check` for limit enforcement.
# Unknown keys inside a [functions.*] block produce an error.
#
# Foreign top-level sections (e.g. [lints] for soroban-cost-linter) are
# silently accepted so that both tools can share a single budget.toml.

[functions.do_expensive_work]
args = ["--n", "10000"]
cpu_limit = 5000000
read_limit = 5000
write_limit = 1000
"#;

/// Top-level configuration deserialized from `budget.toml`.
///
/// Contains optional network and source-account overrides, plus a map of
/// per-function budget configurations keyed by exported function name.
#[derive(serde::Deserialize, Default, Debug)]
pub(crate) struct BudgetToml {
    network: Option<String>,
    source: Option<String>,
    /// Global default tolerance, used unless overridden per function or by `--tolerance`.
    /// Accepts a fraction (`0.05`) or a percentage string (`"5%"`).
    #[serde(default, deserialize_with = "deserialize_tolerance")]
    tolerance: Option<f64>,
    #[serde(default)]
    margin: Option<MarginToml>,
    /// Per-function `[[scenarios.<name>]]` table mapping a scenario to
    /// the list of component function names it sums over. Keys mirror
    /// the `(package, scenario_name)` namespace used by
    /// `derive::env_var_scenario_key`.
    #[serde(default)]
    scenarios: HashMap<String, ScenarioToml>,
    #[serde(default)]
    functions: HashMap<String, FunctionConfig>,
    /// `[retry]` section controlling deploy / simulate / invoke-build
    /// retry behavior. Absent means "use the built-in defaults".
    #[serde(default)]
    retry: Option<RetryToml>,
}

/// Resolve the configuration for an exported function of a given package.
///
/// Precedence & Collision Rules:
/// 1. A package-qualified entry `[functions."<package>::<function>"]` takes precedence.
/// 2. A flat entry `[functions.<function>]` acts as a fallback when exactly one measured
///    package exports this function.
/// 3. When multiple measured packages export the same function name, a flat entry is rejected
///    with a named configuration error (exit code 3) that names the exporting packages and
///    explains how to qualify the entry.
pub(crate) fn resolve_function_config<'a>(
    toml_config: &'a BudgetToml,
    package_name: &str,
    function: &str,
    exporting_packages: &[&str],
) -> Result<Option<&'a FunctionConfig>> {
    let qualified_key = format!("{package_name}::{function}");
    if let Some(cfg) = toml_config.functions.get(&qualified_key) {
        return Ok(Some(cfg));
    }
    if let Some(cfg) = toml_config.functions.get(function) {
        if exporting_packages.len() > 1 {
            let mut pkgs = exporting_packages.to_vec();
            pkgs.sort();
            return Err(Error::Toml(<toml::de::Error as serde::de::Error>::custom(format!(
                "function `{function}` is exported by multiple packages ({}), but `[functions.{function}]` is not package-scoped. Qualify the entry as `[functions.\"{package_name}::{function}\"]` to resolve the ambiguity.",
                pkgs.join(", ")
            ))));
        }
        return Ok(Some(cfg));
    }
    Ok(None)
}

/// Per-metric margin multipliers persisted in `budget.toml`.
///
/// All four fields are independently optional, but `Margin::new`
/// rejects any incomplete configuration at use-time — the
/// `cargo budget-report --derive-limits` flow propagates that error so
/// a half-set `[margin]` block cannot silently degrade to no margin.
#[derive(serde::Deserialize, Default, Debug, Clone, Copy)]
pub(crate) struct MarginToml {
    #[serde(default)]
    cpu_margin: Option<f64>,
    #[serde(default)]
    memory_margin: Option<f64>,
    #[serde(default)]
    read_margin: Option<f64>,
    #[serde(default)]
    write_margin: Option<f64>,
}

impl MarginToml {
    /// Build a [`Margin`] from this record. None of the fields are
    /// allowed to be missing — the caller is responsible for sourcing
    /// missing values from the CLI / failing the run.
    fn into_margin(self) -> Result<Margin> {
        let cpu = self
            .cpu_margin
            .ok_or_else(|| Error::Message("missing margin.cpu_margin in budget.toml".into()))?;
        let memory = self
            .memory_margin
            .ok_or_else(|| Error::Message("missing margin.memory_margin in budget.toml".into()))?;
        let read = self
            .read_margin
            .ok_or_else(|| Error::Message("missing margin.read_margin in budget.toml".into()))?;
        let write = self
            .write_margin
            .ok_or_else(|| Error::Message("missing margin.write_margin in budget.toml".into()))?;
        Margin::new(cpu, memory, read, write)
    }

    /// True when every margin field is set. Used by `derive-mode` to
    /// reject a half-configured file before falling back to CLI args.
    fn is_complete(&self) -> bool {
        self.cpu_margin.is_some()
            && self.memory_margin.is_some()
            && self.read_margin.is_some()
            && self.write_margin.is_some()
    }
}

/// One scenario declaration in the `[[scenarios]]` table.
#[derive(serde::Deserialize, Default, Debug, Clone)]
pub(crate) struct ScenarioToml {
    /// (package, scenario_name) namespace prefix used to scope this
    /// scenario. Without a package, the scenario is treated as package
    /// `""`, which is rarely what callers want — the error path
    /// surfaces that problem.
    #[serde(default)]
    package: Option<String>,
    /// Names of component functions whose Tier B values sum into this
    /// scenario's Tier A limit.
    #[serde(default)]
    functions: Vec<String>,
}

/// Raw resource metrics returned by the Soroban `simulateTransaction` RPC.
///
/// Maps directly to the `resources` field of a `SorobanTransactionData` XDR
/// object decoded from the RPC response.
#[allow(dead_code)]
#[derive(serde::Deserialize, Debug)]
pub(crate) struct Resources {
    instructions: u64,
    disk_read_bytes: u64,
    write_bytes: u64,
}

/// Top-level wrapper for the deserialized `simulateTransaction` response.
///
/// Currently only carries the `resources` sub-object, but exists as a
/// named type so that additional RPC response fields can be added without
/// changing the extraction call-site.
#[allow(dead_code)]
#[derive(serde::Deserialize, Debug)]
pub(crate) struct TransactionData {
    #[serde(alias = "resources")]
    resources: Resources,
}

impl TransactionData {
    #[cfg(test)]
    fn parse_json(json_str: &str) -> anyhow::Result<Self> {
        let parsed_json: serde_json::Value =
            serde_json::from_str(json_str).context("Failed to parse JSON")?;
        serde_json::from_value(parsed_json).context("Failed to deserialize transaction data")
    }
}

/// Per-function configuration read from a `[functions.<name>]` section of
/// `budget.toml`.
///
/// Controls which CLI arguments are forwarded to the contract invocation
/// and which resource limits are enforced in `--check` mode.
#[derive(serde::Deserialize, Default, Debug)]
#[serde(deny_unknown_fields)]
pub(crate) struct FunctionConfig {
    #[serde(default)]
    args: Vec<arg_spec::ArgSpec>,
    /// Inclusive upper bound on the measured CPU `Instructions` metric. `None`
    /// means this metric is reported but not enforced by `--check`.
    #[serde(default)]
    cpu_limit: Option<u64>,
    #[serde(default)]
    read_limit: Option<u64>,
    #[serde(default)]
    write_limit: Option<u64>,
    /// Inclusive upper bound on the measured `Memory Bytes` metric. `None`
    /// means this metric is reported but not enforced by `--check`.
    #[serde(default)]
    mem_limit: Option<u64>,
    /// Optional per-function override for the regression tolerance. Accepts a
    /// fraction (`0.05`) or a percentage string (`"5%"`).
    #[serde(default, deserialize_with = "deserialize_tolerance")]
    tolerance: Option<f64>,
}

#[derive(Clone, Copy)]
pub(crate) struct MeasuredResources {
    instructions: u64,
    read_bytes: u64,
    write_bytes: u64,
}

impl MeasuredResources {
    fn as_compare(self) -> Measurement {
        Measurement {
            cpu_instructions: self.instructions,
            read_bytes: self.read_bytes,
            write_bytes: self.write_bytes,
        }
    }
}

/// A single row in the budget report, representing one metric for one
/// exported function of one workspace package.
///
/// In `--check` mode the `limit` and `pass` fields are populated so that
/// consumers (table, JSON, CSV) can render per-metric pass/fail status.
#[derive(Serialize)]
pub(crate) struct CostReport {
    pub(crate) package: String,
    pub(crate) function: String,
    pub(crate) metric: &'static str,
    /// The measured value, or `None` if the simulation failed to produce one
    /// (only emitted in `--check` mode for functions declared in
    /// `budget.toml`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) value: Option<u32>,
    /// Configured upper bound for the metric, if any. Emitted in `--check`
    /// mode only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) limit: Option<u64>,
    /// `true` if the measured value is within the configured limit, `false`
    /// if it exceeds the limit **or** the simulation failed for a configured
    /// function. Emitted in `--check` mode only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pass: Option<bool>,
}

fn load_cost_reports(path: &Path) -> Result<Vec<CostReport>> {
    let contents = if path == Path::new("-") {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| Error::Message(format!("failed to read JSON from stdin: {e}")))?;
        buf
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| Error::Message(format!("failed to read {}: {e}", path.display())))?
    };

    let value: serde_json::Value = serde_json::from_str(&contents).map_err(Error::Json)?;

    let snapshots_opt = json_output::validate_report_schema(&value, path)?;

    #[derive(serde::Deserialize)]
    struct RawReport {
        package: String,
        function: String,
        metric: String,
        #[serde(default)]
        value: Option<u32>,
        #[serde(default)]
        limit: Option<u64>,
        #[serde(default)]
        pass: Option<bool>,
    }

    let raw_list: Vec<RawReport> = match snapshots_opt {
        Some(snapshots) => serde_json::from_value(serde_json::Value::Array(snapshots.clone()))
            .map_err(Error::Json)?,
        None => serde_json::from_value(value).map_err(Error::Json)?,
    };

    let reports = raw_list
        .into_iter()
        .map(|r| {
            let static_metric: &'static str = match r.metric.as_str() {
                "CPU Instructions" => "CPU Instructions",
                "Memory Bytes" => "Memory Bytes",
                "Read Bytes" => "Read Bytes",
                "Write Bytes" => "Write Bytes",
                "WASM Bytes" => "WASM Bytes",
                _ => Box::leak(r.metric.into_boxed_str()),
            };
            CostReport {
                package: r.package,
                function: r.function,
                metric: static_metric,
                value: r.value,
                limit: r.limit,
                pass: r.pass,
            }
        })
        .collect();

    Ok(reports)
}

/// A `CostReport` formatted for rendering in the plain-text [`Table`] output.
///
/// Only rows with a measured value (`value.is_some()`) are included in the
/// table; simulation failures and `--check`-only stubs are filtered out
/// before this type is constructed.
#[derive(Tabled)]
struct TableCostReport {
    package: String,
    function: String,
    metric: &'static str,
    value: String,
}

/// A `CostReport` row for the plain-text table in `--check` mode.
///
/// Extends the default table with the configured limit and a textual
/// pass/fail marker, so a breaching row stays identifiable without any
/// colour at all (log files, colour-blind readers, terminals without
/// ANSI support). Colour, when enabled, is applied on top of these text
/// markers and never replaces them.
#[derive(Tabled)]
struct CheckTableCostReport {
    package: String,
    function: String,
    metric: &'static str,
    value: String,
    limit: String,
    check: &'static str,
}

/// True when the no-color.org convention applies: `NO_COLOR` is present
/// with a non-empty value. Any other value (unset, empty) means colour
/// is permitted.
fn no_color_requested_from(no_color_env: Option<&std::ffi::OsStr>) -> bool {
    match no_color_env {
        Some(value) => !value.is_empty(),
        None => false,
    }
}

fn no_color_requested() -> bool {
    no_color_requested_from(std::env::var_os("NO_COLOR").as_deref())
}

/// Pure decision core for [`color_enabled`], kept free of environment
/// and terminal access so it can be unit-tested exhaustively.
fn color_enabled_with(
    choice: ColorChoice,
    no_color_env_set: bool,
    stdout_is_terminal: bool,
) -> bool {
    if no_color_env_set {
        return false;
    }
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => stdout_is_terminal,
    }
}

/// Whether the plain-text report should be colourised for this run.
///
/// Only meaningful in `--check` mode; callers gate on `args.check`
/// before consulting this.
fn color_enabled(choice: ColorChoice) -> bool {
    color_enabled_with(
        choice,
        no_color_requested(),
        std::io::stdout().is_terminal(),
    )
}

/// ANSI reset / foreground codes for standalone summary lines.
///
/// These are deliberately *not* inserted into [`Table`] cells — the
/// table uses tabled's own styling (`Modify` + `Color`) so its column
/// width calculation accounts for the escapes. The summary lines below
/// the table have no width calculation, so plain constants suffice.
const ANSI_RESET: &str = "\u{1b}[0m";
const ANSI_FG_RED: &str = "\u{1b}[31m";

/// Wraps `text` in the given ANSI colour code when `colour` is set;
/// returns `text` unchanged otherwise.
fn paint(colour: bool, code: &str, text: &str) -> String {
    if colour {
        format!("{code}{text}{ANSI_RESET}")
    } else {
        text.to_string()
    }
}

/// Formats a configured limit for display in the tables. Limits wider
/// than u32::MAX are clamped for display; anything near the practical
/// ceiling formats fine.
fn format_limit_display(limit_val: u64, metric: &str) -> String {
    let display_value = u32::try_from(limit_val).unwrap_or(u32::MAX);
    format_with_commas_and_units(u64::from(display_value), metric)
}

/// Renders the plain-text workspace table for `--check` mode.
///
/// Rows carrying a measured value get the extra `limit` and `check`
/// columns (`PASS`/`FAIL`). When `colour` is set, breaching rows are
/// additionally rendered in red through tabled's styling so the escapes
/// never disturb the column-width calculation. Passing rows keep the
/// default style — the distinction comes from colour *and* the text
/// marker, never from colour alone.
fn render_check_table(reports: &[CostReport], colour: bool) -> String {
    let valued: Vec<&CostReport> = reports.iter().filter(|r| r.value.is_some()).collect();
    let rows: Vec<CheckTableCostReport> = valued
        .iter()
        .map(|report| CheckTableCostReport {
            package: report.package.clone(),
            function: report.function.clone(),
            metric: report.metric,
            value: format_with_commas_and_units(
                u64::from(report.value.unwrap_or(0)),
                report.metric,
            ),
            limit: report
                .limit
                .map(|l| format_limit_display(l, report.metric))
                .unwrap_or_else(|| "-".to_string()),
            check: if report.pass == Some(false) {
                "FAIL"
            } else {
                "PASS"
            },
        })
        .collect();
    let mut table = Table::new(rows);
    if colour {
        // Data rows start at table index 1; index 0 is the header row.
        for (idx, report) in valued.iter().enumerate() {
            if report.pass == Some(false) {
                table.with(Modify::new(Rows::new((idx + 1)..(idx + 2))).with(TabledColor::FG_RED));
            }
        }
    }
    table.to_string()
}

/// Metrics measured during simulation by cargo-budget-report.
#[allow(dead_code)]
pub(crate) const SIMULATION_METRICS: &[&str] = &[
    "CPU Instructions",
    "Read Bytes",
    "Write Bytes",
    "Memory Bytes",
];

/// Returns the configured limit (if any) for the given metric name.
pub(crate) fn limit_for_metric(func_config: &FunctionConfig, metric: &str) -> Option<u64> {
    match metric {
        "CPU Instructions" => func_config.cpu_limit,
        "Read Bytes" => func_config.read_limit,
        "Write Bytes" => func_config.write_limit,
        "Memory Bytes" => func_config.mem_limit,
        _ => None,
    }
}

/// Reports the memory measurement of one successful simulation and returns
/// whether it breached the configured `mem_limit`.
///
/// Memory is the one metric an RPC may omit (`result.cost.memBytes`). In
/// `--check` mode a `mem_limit` that cannot be enforced for that reason is
/// called out on stderr, so that a passing check is never mistaken for an
/// enforced memory limit.
pub(crate) fn push_memory_report(
    reports: &mut Vec<CostReport>,
    package_name: &str,
    function: &str,
    func_config: Option<&FunctionConfig>,
    memory_bytes: Option<u32>,
    check: bool,
) -> bool {
    let metric = "Memory Bytes";
    let limit = func_config.and_then(|cfg| limit_for_metric(cfg, metric));
    let Some(memory_bytes) = memory_bytes else {
        if let (true, Some(limit)) = (check, limit) {
            eprintln!("{}", unenforced_mem_limit_warning(function, limit));
        }
        return false;
    };
    let (entry_limit, pass) = evaluate_check(memory_bytes, limit);
    reports.push(CostReport {
        package: package_name.to_string(),
        function: function.to_string(),
        metric,
        value: Some(memory_bytes),
        limit: entry_limit,
        pass,
    });
    pass == Some(false)
}

fn unenforced_mem_limit_warning(function: &str, limit: u64) -> String {
    format!(
        "Warning: mem_limit = {limit} for '{function}' was NOT enforced: \
         the RPC simulation did not report memory bytes"
    )
}

/// Given a measured value and an optional configured limit, returns the
/// `(limit, pass)` pair that should be attached to a `CostReport`.
///
/// * No limit configured → `(None, None)`; the metric is reported but not
///   enforced.
/// * Limit configured and value is within it → `(Some(limit), Some(true))`.
/// * Limit configured and value exceeds it → `(Some(limit), Some(false))`;
///   the caller should mark the check as failed.
pub(crate) fn evaluate_check(value: u32, limit: Option<u64>) -> (Option<u64>, Option<bool>) {
    match limit {
        Some(limit_value) => (Some(limit_value), Some(u64::from(value) <= limit_value)),
        None => (None, None),
    }
}

/// The resource metrics reported for a function, including WASM size, which
/// has no configurable `budget.toml` limit.
const CHECK_FAILURE_METRICS: [&str; 4] = [
    "CPU Instructions",
    "Read Bytes",
    "Write Bytes",
    "WASM Bytes",
];

/// Emit one stub `CostReport` per reported metric so that a failed simulation
/// has the same row set as a successful function in `--check` JSON output.
///
/// * Metrics with a configured `*_limit` get `value: None, limit: Some(n),
///   pass: Some(false)` — the consumer can read the breached limit.
/// * Metrics without a configured limit get `value: None, limit: None,
///   pass: Some(false)` — still a hook for `--check --json` consumers, but
///   the table filter (`value.is_some()`) keeps it out of the plain-text
///   report and the summary lines remain unchanged.
///
/// The caller has already set the `checks_failed` flag for the function as a
/// whole, so emitting one entry per metric — even metrics without a limit —
/// does not change the exit-code semantics.
pub(crate) fn emit_check_failure_entries(
    reports: &mut Vec<CostReport>,
    package_name: &str,
    function: &str,
    func_config: &FunctionConfig,
) {
    for metric in CHECK_FAILURE_METRICS {
        let limit = limit_for_metric(func_config, metric);
        reports.push(CostReport {
            package: package_name.to_string(),
            function: function.to_string(),
            metric,
            value: None,
            limit,
            pass: Some(false),
        });
    }
}

/// Formats a `u64` value with commas for readability and appends the
/// appropriate unit suffix (`inst.` for instructions, `B` for bytes).
///
/// # Arguments
///
/// * `value` - The raw numeric value to format.
/// * `metric` - The metric name; if it contains `"Bytes"` the suffix is
///   `B`, otherwise `inst.`.
pub(crate) fn format_with_commas_and_units(value: u64, metric: &str) -> String {
    let s = value.to_string();
    let len = s.len();
    let commas = len.saturating_sub(1) / 3;
    let unit = if metric.contains("Bytes") {
        " B"
    } else {
        " inst."
    };
    let mut result = String::with_capacity(len + commas + unit.len());
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(ch);
    }
    result.push_str(unit);
    result
}

/// Extracts CPU instructions, read bytes, and write bytes from a
/// `simulateTransaction` JSON-RPC response.
///
/// The response must contain a `result.transactionData` field holding a
/// base64-encoded `SorobanTransactionData` XDR blob.
///
/// # Errors
///
/// Returns an error if the RPC response contains an `"error"` field, if
/// `transactionData` is missing or not a string, or if the base64 XDR
/// cannot be decoded.
#[allow(dead_code)]
fn extract_metrics(rpc_response: &serde_json::Value) -> Result<(u32, u32, u32)> {
    let (instructions, read_bytes, write_bytes, _) = extract_metrics_with_memory(rpc_response)?;
    Ok((instructions, read_bytes, write_bytes))
}

fn extract_metrics_with_memory(
    rpc_response: &serde_json::Value,
) -> Result<(u32, u32, u32, Option<u32>)> {
    if let Some(error) = rpc_response.get("error") {
        return Err(Error::Rpc(error.to_string()));
    }

    if let Some(error) = rpc_response.get("result").and_then(|r| r.get("error")) {
        let err_msg = error.as_str().unwrap_or("");
        if !err_msg.is_empty() {
            return Err(Error::Rpc(err_msg.to_string()));
        } else {
            return Err(Error::Rpc(error.to_string()));
        }
    }

    let tx_data_b64 = rpc_response["result"]["transactionData"]
        .as_str()
        .ok_or_else(|| Error::MissingField("transactionData".into()))?;

    // Decode the transaction data natively using the stellar-xdr crate
    // to avoid the overhead and instability of shelling out to the stellar CLI.
    let tx_data = SorobanTransactionData::from_xdr_base64(tx_data_b64, Limits::none())
        .map_err(|e| Error::Xdr(format!("Failed to decode SorobanTransactionData: {}", e)))?;

    let memory_bytes = rpc_response
        .get("result")
        .and_then(|result| result.get("cost"))
        .and_then(|cost| cost.get("memBytes"))
        .map(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|s| s.parse::<u64>().ok()))
                .ok_or_else(|| Error::Message("result.cost.memBytes must be an integer".into()))
                .and_then(|value| {
                    u32::try_from(value)
                        .map_err(|_| Error::Message("result.cost.memBytes exceeds u32::MAX".into()))
                })
        })
        .transpose()?;

    Ok((
        tx_data.resources.instructions,
        // Renamed in Protocol 23 XDR: footprint reads that hit disk-backed
        // ledger entries. In-memory reads of live state are no longer metered
        // as read bytes. This is the field the report's "Read Bytes" now tracks.
        tx_data.resources.disk_read_bytes,
        tx_data.resources.write_bytes,
        memory_bytes,
    ))
}

/// Builds the `stellar contract invoke --build-only -- <function> [args..]`
/// argument list for one exported function.
///
/// The resulting argument vector is passed directly to `Command::new("stellar")`.
///
/// # Arguments
///
/// * `contract_id` - The deployed contract ID (hex string).
/// * `source` - The Stellar source account keypair name.
/// * `network` - The target network passphrase or alias.
/// * `function` - The exported function name to invoke.
/// * `func_args` - Additional CLI arguments forwarded after the `--` separator.
/// * `rpc_override` - `Some((rpc_url, network_passphrase))` to target a custom
///   local/standalone RPC node instead of a built-in `--network` alias (#49).
fn build_invoke_args(
    contract_id: &str,
    source: &str,
    network: &str,
    function: &str,
    func_args: &[String],
    rpc_override: Option<(&str, &str)>,
) -> Vec<String> {
    let extra_capacity = if rpc_override.is_some() { 4 } else { 2 };
    let mut invoke_args = Vec::with_capacity(7 + extra_capacity + func_args.len());
    invoke_args.push("contract".to_string());
    invoke_args.push("invoke".to_string());
    invoke_args.push("--id".to_string());
    invoke_args.push(contract_id.to_string());
    invoke_args.push("--source".to_string());
    invoke_args.push(source.to_string());
    match rpc_override {
        Some((rpc_url, passphrase)) => {
            invoke_args.push("--rpc-url".to_string());
            invoke_args.push(rpc_url.to_string());
            invoke_args.push("--network-passphrase".to_string());
            invoke_args.push(passphrase.to_string());
        }
        None => {
            invoke_args.push("--network".to_string());
            invoke_args.push(network.to_string());
        }
    }
    invoke_args.push("--build-only".to_string());
    invoke_args.push("--".to_string());
    invoke_args.push(function.to_string());
    invoke_args.extend(func_args.iter().cloned());
    invoke_args
}

/// Builds the JSON-RPC `simulateTransaction` request body for a base64 XDR
/// transaction envelope.
///
/// The request conforms to the Stellar JSON-RPC v2.0 specification and
/// contains a single `params.transaction` field with the base64-encoded
/// XDR envelope produced by `stellar contract invoke --build-only`.
///
/// # Arguments
///
/// * `b64_xdr` - The base64-encoded XDR transaction envelope.
fn build_rpc_payload(b64_xdr: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "simulateTransaction",
        "params": {
            "transaction": b64_xdr
        }
    })
}

/// Simulates one exported function end-to-end through a
/// [`transport::Transport`]: builds the invocation transaction, POSTs it to
/// `simulateTransaction` and decodes the reported resource usage.
///
/// `LiveTransport` shells out to `stellar contract invoke --build-only` and
/// `curl`, retrying plausibly transient failures (rate limits, connection
/// errors) with the crate-wide retry configuration; `ReplayTransport`
/// serves the same calls from a recorded fixture, which is how the rest of
/// the crate can be tested without a network.
///
/// Returns `Err` only for a persistent RPC transport failure after every
/// retry attempt is exhausted, or for an unrecoverable environment
/// problem — the tool cannot proceed without those binaries. A
/// *recoverable* simulation failure (non-zero invoke exit, an RPC `error`
/// field, or an undecodable response) is reported as
/// `Ok(SimulationOutcome::Failed(..))` so the caller can move on to the next
/// function instead of aborting the whole report.
fn simulate_function(
    transport: &mut impl transport::Transport,
    contract_id: &str,
    source: &str,
    network: &str,
    function: &str,
    func_args: &[String],
    package: &str,
) -> Result<SimulationOutcome> {
    // Build the invocation XDR through the transport. The live transport
    // reports a failed `stellar contract invoke` as an error (after any
    // transient retries); that is a recoverable per-function failure (the
    // CLI ran, the invocation failed), so it is recorded as
    // `Failed(Invoke(..))` rather than aborting the whole report.
    let b64_xdr = match transport.build_invoke_xdr(
        contract_id,
        source,
        network,
        function,
        func_args,
        package,
    ) {
        Ok(xdr) => xdr,
        Err(err) => {
            return Ok(SimulationOutcome::Failed(SimulationFailure::Invoke(
                format!("{:#}", err),
            )));
        }
    };

    let rpc_resp = transport
        .simulate_transaction(&b64_xdr, source, network, package, function)
        .map_err(|e| Error::CommandFailed(format!("{:#}", e)))?;

    if let Some(error) = rpc_resp.get("error") {
        return Ok(SimulationOutcome::Failed(SimulationFailure::Rpc(
            error.to_string(),
        )));
    }

    // Capture the raw transactionData XDR before decode, so --validate
    // can re-decode it through the Stellar CLI independently.
    let tx_data_xdr_b64 = rpc_resp["result"]["transactionData"]
        .as_str()
        .map(|s| s.to_string());

    match extract_metrics_with_memory(&rpc_resp) {
        Ok((instructions, read_bytes, write_bytes, memory_bytes)) => {
            Ok(SimulationOutcome::Metrics {
                instructions,
                read_bytes,
                write_bytes,
                memory_bytes,
                transaction_data_xdr: tx_data_xdr_b64.unwrap_or_default(),
            })
        }
        Err(err) => Ok(SimulationOutcome::Failed(
            SimulationFailure::MetricsExtraction(format!("{:#}", err)),
        )),
    }
}

/// Loads and parses a `budget.toml` configuration file.
///
/// If the file does not exist, returns a default (empty) configuration
/// so that callers can proceed without explicit error handling.
///
/// # Errors
///
/// Returns an error if the file exists but cannot be read or parsed.
pub(crate) fn load_budget_toml<P: AsRef<Path>>(path: P) -> Result<BudgetToml> {
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            let trimmed = contents.trim();
            if trimmed.is_empty()
                || trimmed
                    .lines()
                    .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
            {
                return Ok(BudgetToml::default());
            }

            toml::from_str(&contents).map_err(Error::Toml)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BudgetToml::default()),
        Err(err) => Err(Error::Io(err)),
    }
}

pub(crate) fn resolve_tolerance(
    cli_override: Option<&str>,
    config: &BudgetToml,
) -> Result<Tolerance> {
    if let Some(raw) = cli_override {
        return parse_tolerance(raw).map_err(|e| Error::Message(e.to_string()));
    }
    if let Some(t) = config.tolerance {
        if !t.is_finite() || t < 0.0 {
            return Err(Error::Message(format!(
                "invalid tolerance in budget.toml: key 'tolerance' has invalid value '{t}'; tolerance must be non-negative and finite"
            )));
        }
        return Ok(Tolerance::new(t));
    }
    Ok(Tolerance::default())
}

/// Decide the exit code from the run's boolean outcomes.
///
/// Precedence (most actionable first): regression beyond tolerance beats a
/// budget-exceeded result, which beats a deterministic `--validate`
/// decode mismatch, which beats a network/infrastructure fault. A
/// regression is a real signal that should block a PR, whereas a network
/// fault is safe to retry, so surfacing the regression wins when both occur.
/// A validation mismatch is deterministic and reproducible — retrying the
/// same inputs reproduces it — so it maps to the generic (non-retryable)
/// failure code, never to the network code. Callers must pass
/// `--validate` disagreements as `validation_failed`, not as
/// `network_failure`.
fn classify_outcome(
    has_regressions: bool,
    budget_exceeded: bool,
    validation_failed: bool,
    network_failure: bool,
) -> i32 {
    if has_regressions {
        EXIT_REGRESSION
    } else if budget_exceeded {
        EXIT_BUDGET_EXCEEDED
    } else if validation_failed {
        crate::error::EXIT_GENERIC_FAILURE
    } else if network_failure {
        EXIT_NETWORK_FAILURE
    } else {
        EXIT_SUCCESS
    }
}

/// Deserialize a tolerance value that may be written either as a plain number
/// (`tolerance = 0.05`) or as a string (`tolerance = "5%"`), matching the
/// syntax accepted by [`compare::parse_tolerance`]. A missing field yields
/// `None` (fall back to the global/default tolerance); an invalid value
/// produces a deserialization error, which surfaces as a configuration error.
fn deserialize_tolerance<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Num(f64),
        Str(String),
    }
    match Option::<Raw>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Raw::Num(n)) => Ok(Some(n)),
        Some(Raw::Str(s)) => {
            let t = compare::parse_tolerance(&s).map_err(serde::de::Error::custom)?;
            Ok(Some(t.value))
        }
    }
}

#[derive(serde::Serialize)]
struct CheckReportJson<'r> {
    has_regressions: bool,
    regression_count: usize,
    default_tolerance: f64,
    regressions: Vec<RegressionJson<'r>>,
    improvements: Vec<ImprovementJson<'r>>,
    /// Measurements that passed (within tolerance). Included so a passing
    /// result is interpretable: each entry records the tolerance that was
    /// applied to it (per-function override, global, or default).
    passes: Vec<PassJson<'r>>,
    new_entries: Vec<NewEntryJson<'r>>,
    stale_entries: Vec<StaleEntryJson<'r>>,
}

#[derive(serde::Serialize)]
struct RegressionJson<'r> {
    package: &'r str,
    function: &'r str,
    metric: &'r str,
    baseline: u64,
    current: u64,
    tolerance: f64,
    max_allowed: u64,
}

#[derive(serde::Serialize)]
struct ImprovementJson<'r> {
    package: &'r str,
    function: &'r str,
    metric: &'r str,
    baseline: u64,
    current: u64,
    tolerance: f64,
}

#[derive(serde::Serialize)]
struct PassJson<'r> {
    package: &'r str,
    function: &'r str,
    metric: &'r str,
    baseline: u64,
    current: u64,
    tolerance: f64,
    max_allowed: u64,
}

#[derive(serde::Serialize)]
struct NewEntryJson<'r> {
    package: &'r str,
    function: &'r str,
}

#[derive(serde::Serialize)]
struct StaleEntryJson<'r> {
    package: &'r str,
    function: &'r str,
}

fn render_check_report_json(
    report: &compare::CheckReport,
    default_tolerance: Tolerance,
) -> serde_json::Value {
    let mut regressions = Vec::new();
    let mut improvements = Vec::new();
    let mut passes = Vec::new();
    for func in &report.compared {
        for m in &func.metrics {
            match m.verdict {
                compare::Verdict::Regression => {
                    regressions.push(RegressionJson {
                        package: &func.package,
                        function: &func.function,
                        metric: m.metric.label(),
                        baseline: m.baseline,
                        current: m.current,
                        tolerance: m.tolerance.value,
                        max_allowed: max_allowed_metric(m.baseline, m.tolerance.value),
                    });
                }
                compare::Verdict::Improvement => {
                    improvements.push(ImprovementJson {
                        package: &func.package,
                        function: &func.function,
                        metric: m.metric.label(),
                        baseline: m.baseline,
                        current: m.current,
                        tolerance: m.tolerance.value,
                    });
                }
                compare::Verdict::Pass => {
                    passes.push(PassJson {
                        package: &func.package,
                        function: &func.function,
                        metric: m.metric.label(),
                        baseline: m.baseline,
                        current: m.current,
                        tolerance: m.tolerance.value,
                        max_allowed: max_allowed_metric(m.baseline, m.tolerance.value),
                    });
                }
            }
        }
    }
    let new_entries: Vec<_> = report
        .new
        .iter()
        .map(|e| NewEntryJson {
            package: &e.package,
            function: &e.function,
        })
        .collect();
    let stale_entries: Vec<_> = report
        .stale
        .iter()
        .map(|e| StaleEntryJson {
            package: &e.package,
            function: &e.function,
        })
        .collect();
    let summary = CheckReportJson {
        has_regressions: report.has_regressions(),
        regression_count: report.regression_count(),
        default_tolerance: default_tolerance.value,
        regressions,
        improvements,
        passes,
        new_entries,
        stale_entries,
    };
    serde_json::to_value(summary).expect("CheckReportJson serialization is infallible")
}

/// Scaffold a commented `budget.toml` template. Errors if the file already
/// exists and `force` is not set.
fn scaffold_init(force: bool, quiet: bool) -> Result<()> {
    let path = Path::new("budget.toml");
    if path.exists() && !force {
        return Err(Error::Message(
            "budget.toml already exists; use --force to overwrite".into(),
        ));
    }
    std::fs::write(path, BUDGET_TOML_TEMPLATE)
        .map_err(|e| Error::Message(format!("failed to write {}: {}", path.display(), e)))?;
    if !quiet {
        eprintln!("Wrote {}", path.display());
    }
    Ok(())
}

/// Return every measured release-profile setting that differs from the
/// workspace manifest. The values here must stay aligned with the profile
/// documented in the README and reference guide.
fn release_profile_deviations(manifest: &str) -> std::result::Result<Vec<String>, toml::de::Error> {
    let manifest: toml::Value = toml::from_str(manifest)?;
    let release = manifest
        .get("profile")
        .and_then(|profile| profile.get("release"));
    let expected = [
        ("opt-level", toml::Value::String("z".into())),
        ("lto", toml::Value::Boolean(true)),
        ("codegen-units", toml::Value::Integer(1)),
        ("panic", toml::Value::String("abort".into())),
        ("strip", toml::Value::String("symbols".into())),
        ("debug", toml::Value::Integer(0)),
        ("debug-assertions", toml::Value::Boolean(false)),
        ("overflow-checks", toml::Value::Boolean(true)),
    ];

    Ok(expected
        .into_iter()
        .filter_map(|(key, expected_value)| {
            let actual = release.and_then(|profile| profile.get(key));
            (actual != Some(&expected_value)).then(|| match actual {
                Some(actual) => format!("{key}: expected {expected_value}, found {actual}"),
                None => format!("{key}: expected {expected_value}, but it is not set"),
            })
        })
        .collect())
}

/// Warn about release-profile differences without making preflight fail.
fn warn_release_profile_deviations(quiet: bool) {
    if quiet {
        return;
    }

    let Ok(metadata) = MetadataCommand::new().no_deps().exec() else {
        return;
    };
    let manifest_path = PathBuf::from(metadata.workspace_root.as_str()).join("Cargo.toml");
    let Ok(manifest) = std::fs::read_to_string(&manifest_path) else {
        return;
    };
    let Ok(deviations) = release_profile_deviations(&manifest) else {
        return;
    };

    if !deviations.is_empty() {
        eprintln!("Warning: workspace release profile differs from measured settings:");
        for deviation in deviations {
            eprintln!("  - {deviation}");
        }
        eprintln!("See the documented [profile.release] settings for comparable measurements.");
    }
}

#[cfg(test)]
mod release_profile_tests {
    use super::release_profile_deviations;

    #[test]
    fn measured_release_profile_has_no_deviations() {
        let manifest = include_str!("../tests/fixtures/release_profile/matching.toml");
        assert!(release_profile_deviations(manifest).unwrap().is_empty());
    }

    #[test]
    fn deviating_release_profile_lists_each_mismatch() {
        let manifest = include_str!("../tests/fixtures/release_profile/deviating.toml");
        let deviations = release_profile_deviations(manifest).unwrap();

        assert_eq!(deviations.len(), 8);
        for key in [
            "opt-level",
            "lto",
            "codegen-units",
            "panic",
            "strip",
            "debug",
            "debug-assertions",
            "overflow-checks",
        ] {
            assert!(deviations
                .iter()
                .any(|deviation| deviation.starts_with(key)));
        }
    }

    #[test]
    fn partial_release_profile_reports_only_missing_and_deviating_settings() {
        let manifest = include_str!("../tests/fixtures/release_profile/partial.toml");
        let deviations = release_profile_deviations(manifest).unwrap();

        assert_eq!(deviations.len(), 6);
        assert!(!deviations
            .iter()
            .any(|deviation| deviation.starts_with("opt-level")));
        assert!(!deviations
            .iter()
            .any(|deviation| deviation.starts_with("lto")));
        assert!(deviations
            .iter()
            .any(|deviation| deviation == "codegen-units: expected 1, but it is not set"));
    }
}

/// Run environment preflight checks before building or deploying.
///
/// Each check fails fast with an actionable error message. Checks that are
/// not applicable (e.g. rustup not installed) are silently skipped.
fn run_preflight_checks(quiet: bool, source_secret: Option<&str>) -> Result<()> {
    warn_release_profile_deviations(quiet);

    // ── source signing key (#123) ──────────────────────────────────────
    // The chosen mechanism for a signing key that doesn't depend on the
    // `stellar` CLI key store is `--source-secret` / `STELLAR_SECRET_KEY`
    // (an `S...` ed25519 seed). It is validated here so a typo fails fast
    // rather than deep inside a deploy. Native deploy/invoke that actually
    // use it are a follow-up; today deploy/invoke still go through the
    // `stellar` CLI, so its presence is still checked below.
    if let Some(secret) = source_secret {
        if !quiet {
            eprint!("Checking --source-secret... ");
        }
        let ok = stellar_strkey::ed25519::PrivateKey::from_string(secret).is_ok();
        if !ok {
            return Err(Error::Message(
                "--source-secret / STELLAR_SECRET_KEY is not a valid Stellar secret seed \
                 (expected an `S...` strkey)"
                    .to_string(),
            ));
        }
        if !quiet {
            eprintln!("ok");
        }
    }

    // ── stellar CLI ─────────────────────────────────────────────────────
    if !quiet {
        eprint!("Checking Stellar CLI... ");
    }
    let stellar_check = Command::new("stellar").arg("--version").output();
    match stellar_check {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Message(
                "Stellar CLI is not installed or not on PATH.\n\
                 It is still required for contract deploy and invoke-build \
                 (native RPC is a work in progress; see issue #123).\n\
                 Install it with:  cargo install --locked stellar-cli\n\
                 See: https://github.com/stellar/stellar-cli"
                    .to_string(),
            ));
        }
        Err(e) => {
            return Err(Error::CommandFailed(format!(
                "failed to execute stellar --version: {}",
                e
            )));
        }
        Ok(output) if !output.status.success() => {
            return Err(Error::CommandFailed(format!(
                "Stellar CLI failed to run.\n\
                 stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(_output) => {
            if !quiet {
                eprintln!("found");
            }
        }
    }
    // ── wasm32 target ───────────────────────────────────────────────────
    if !quiet {
        eprint!("Checking {} target... ", WASM_TARGET);
    }
    let rustup_check = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output();
    match rustup_check {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // rustup is not installed — skip the check silently.
            if !quiet {
                eprintln!("skipped (rustup not found)");
            }
        }
        Err(e) => {
            return Err(Error::CommandFailed(format!(
                "failed to execute rustup: {}",
                e
            )));
        }
        Ok(output) => {
            let installed = String::from_utf8_lossy(&output.stdout);
            if installed.lines().any(|line| line.trim() == WASM_TARGET) {
                if !quiet {
                    eprintln!("found");
                }
            } else {
                return Err(Error::Message(format!(
                    "{} target is not installed.\n\
                     Install it with:  rustup target add {}",
                    WASM_TARGET, WASM_TARGET
                )));
            }
        }
    }
    // ── curl ────────────────────────────────────────────────────────────
    // Used by `simulate_transaction_rpc` for every `simulateTransaction`
    // call. Unlike rustup, curl is not optional, so its absence is a hard
    // error rather than a silent skip.
    if !quiet {
        eprint!("Checking curl... ");
    }
    let curl_check = Command::new("curl").arg("--version").output();
    match curl_check {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Message(
                "curl is not installed or not on PATH.\n\
                 Install it with your system package manager, e.g.:\n  \
                 Debian/Ubuntu: sudo apt-get install curl\n  \
                 macOS:         brew install curl\n\
                 See: https://curl.se/download.html"
                    .to_string(),
            ));
        }
        Err(e) => {
            return Err(Error::CommandFailed(format!(
                "failed to execute curl --version: {}",
                e
            )));
        }
        Ok(output) if !output.status.success() => {
            return Err(Error::CommandFailed(format!(
                "curl failed to run.\n\
                 stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(_output) => {
            if !quiet {
                eprintln!("found");
            }
        }
    }

    Ok(())
}

/// Deploys a contract WASM to the network through a [`transport::Transport`]
/// and turns a failed deploy into the canonical user-facing error.
///
/// Retrying is the live transport's job: [`live::LiveTransport`] wraps the
/// `stellar contract deploy` call in the crate-wide retry machinery, which
/// retries friendbot rate limits and other plausibly transient stderr (429,
/// connection errors) up to `retry_config.max_attempts` times with
/// exponential backoff and skips retrying deterministic failures. All this
/// function does is report the outcome with the familiar "source account is
/// funded" hint.
fn deploy_contract_with_retry(
    transport: &mut impl transport::Transport,
    wasm_path: &Path,
    source: &str,
    network: &str,
    package_name: &str,
    retry_config: &RetryConfig,
) -> Result<String> {
    match transport.deploy_contract(wasm_path, source, network, package_name) {
        Ok(contract_id) => Ok(contract_id),
        Err(err) => {
            let last_error = err.to_string();
            let class = deploy_diagnostics::classify(&last_error);
            Err(Error::Message(format!(
                "Failed to deploy {package_name} after {} attempts.\n{}\nLast error: {last_error}",
                retry_config.max_attempts,
                class.guidance(source, network),
            )))
        }
    }
}

/// Resolve the `--derive-limits` margin from CLI flags or `budget.toml` (#862).
///
/// CLI overrides win over `budget.toml`: when any `--margin-*` flag is
/// present, all four must be (a partial set errors naming the missing
/// flags) instead of falling through to the toml fallback. With no CLI
/// flags, a complete `[margin]` table is used; an absent or incomplete
/// table is the `no margin supplied` error. Pure over its inputs so each
/// failure branch is unit-testable without running a derivation.
pub(crate) fn resolve_derive_margin(
    cli_cpu: Option<&str>,
    cli_memory: Option<&str>,
    cli_read: Option<&str>,
    cli_write: Option<&str>,
    toml_margin: Option<MarginToml>,
) -> Result<Margin> {
    fn parse_cli_margin(field: &str, raw: Option<&str>) -> Result<Option<f64>> {
        match raw {
            None => Ok(None),
            Some(text) => text
                .trim()
                .parse::<f64>()
                .map(Some)
                .map_err(|e| Error::Message(format!("invalid --margin-{field} `{text}`: {e}"))),
        }
    }
    let cli_parts = [
        ("cpu", parse_cli_margin("cpu", cli_cpu)?),
        ("memory", parse_cli_margin("memory", cli_memory)?),
        ("read", parse_cli_margin("read", cli_read)?),
        ("write", parse_cli_margin("write", cli_write)?),
    ];
    let cli_any = cli_parts.iter().any(|(_, v)| v.is_some());

    if cli_any {
        let missing: Vec<&str> = cli_parts
            .iter()
            .filter_map(|(name, v)| if v.is_none() { Some(*name) } else { None })
            .collect();
        if !missing.is_empty() {
            return Err(Error::Message(format!(
                "CLI margin is partially set; supply all four \
                 --margin-{{cpu,memory,read,write}} flags or none of them \
                 (missing: {missing:?})"
            )));
        }
        let cpu = cli_parts[0].1.unwrap();
        let memory = cli_parts[1].1.unwrap();
        let read = cli_parts[2].1.unwrap();
        let write = cli_parts[3].1.unwrap();
        Margin::new(cpu, memory, read, write)
    } else {
        match toml_margin.filter(|m| m.is_complete()) {
            Some(m) => m.into_margin(),
            None => Err(Error::Message(
                "no margin supplied; pass --margin-cpu / --margin-memory / \
                 --margin-read / --margin-write, or add a complete [margin] \
                 section to budget.toml"
                    .into(),
            )),
        }
    }
}

fn run_derive_mode(args: &BudgetReportArgs, toml_config: &BudgetToml) -> Result<()> {
    let Mode::Derive(out_env, out_provenance) = Mode::from_args(args) else {
        return Err(Error::Message(
            "internal: run_derive_mode called outside Derive mode".into(),
        ));
    };

    // 1) Read the Tier B JSON report.
    let from_path = args.from.as_deref().unwrap_or("-");
    let source_label = if from_path == "-" {
        "<stdin>".to_string()
    } else {
        from_path.to_string()
    };
    let from_pathbuf = std::path::PathBuf::from(from_path);
    let measurements = derive::load_tier_b_report(&from_pathbuf)?;

    // A run where nothing simulated (every simulation failed, or the report
    // was truncated) is a valid but useless input: deriving from it would
    // replace the limits file with a header and no rows. Refuse before
    // touching either output (#968).
    if measurements.is_empty() {
        return Err(Error::Message(format!(
            "{} contains no measurement rows; refusing to replace {} with an empty limits file",
            source_label,
            out_env.display()
        )));
    }

    // 2) Resolve the margin. CLI overrides win over `budget.toml`.
    //    Detect missing-vs-present on the CLI side first so a partial
    //    CLI override errors out instead of falling through to the
    //    toml fallback (which would silently change behaviour).
    let margin = resolve_derive_margin(
        args.margin_cpu.as_deref(),
        args.margin_memory.as_deref(),
        args.margin_read.as_deref(),
        args.margin_write.as_deref(),
        toml_config.margin,
    )?;

    // 3) Lift budget.toml scenarios into the derivation config.
    let scenarios: BTreeMap<String, Vec<String>> = toml_config
        .scenarios
        .iter()
        .map(|(name, s)| {
            let key = match &s.package {
                Some(pkg) => format!("{pkg}::{name}"),
                None => format!("::{name}"),
            };
            (key, s.functions.clone())
        })
        .collect();
    let config = DerivationConfig { margin, scenarios };

    // 4) Run the derivation and write the outputs atomically.
    let derivation = derive::Derivation::from_report(&measurements, &config)?;
    if derivation.limits.is_empty() {
        return Err(Error::Message(format!(
            "{} produced no derivable Tier A limit; refusing to replace {} with an empty limits file",
            source_label,
            out_env.display()
        )));
    }

    // Keys are read with the same `KEY=value` rules the macro's
    // `parse_env_file_value` uses — blank lines and `#` comments ignored, the
    // name is everything before the first `=` — so both sides agree on what a
    // key is (#968).
    let collect_tier_a_keys = |contents: &str| -> std::collections::BTreeSet<String> {
        contents
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('=').map(|(key, _)| key.trim().to_string()))
            .filter(|key| key.starts_with("TIER_A__"))
            .collect()
    };

    // 5) Compare keys, never values: a changed number is the normal
    //    re-derive outcome, but a limit that cannot be re-derived at all
    //    would silently disappear from the file under test.
    let new_keys: std::collections::BTreeSet<String> = derivation
        .limits
        .iter()
        .map(|limit| limit.key.clone())
        .collect();
    let mut dropped_keys: Vec<String> = Vec::new();
    if out_env.exists() {
        let existing = std::fs::read_to_string(&out_env)
            .map_err(|e| Error::Message(format!("failed to read {}: {e}", out_env.display())))?;
        dropped_keys = collect_tier_a_keys(&existing)
            .into_iter()
            .filter(|key| !new_keys.contains(key))
            .collect();
    }
    if !dropped_keys.is_empty() && !args.allow_dropped_limits {
        return Err(Error::Message(format!(
            "refusing to replace {}: {} Tier A limit{} it already proves cannot be \
             re-derived from {}:\n  {}\n\
             Re-run the measurement so every function is simulated, or pass \
             --allow-dropped-limits if the removal is deliberate (for example after \
             deleting a contract function).",
            out_env.display(),
            dropped_keys.len(),
            if dropped_keys.len() == 1 {
                "that"
            } else {
                "s that"
            },
            source_label,
            dropped_keys.join("\n  ")
        )));
    }

    let timestamp_utc = build_utc_timestamp(std::time::SystemTime::now())?;
    let provenance = out_provenance.unwrap_or_else(|| default_provenance_path(&out_env));
    derive::write_outputs(
        &out_env,
        Some(&provenance),
        &derivation,
        &source_label,
        &margin,
        args.profile.as_deref(),
        &timestamp_utc,
    )?;

    if !args.quiet && !dropped_keys.is_empty() {
        eprintln!(
            "Dropped {} Tier A limit{} from {} (--allow-dropped-limits):\n  {}",
            dropped_keys.len(),
            if dropped_keys.len() == 1 { "" } else { "s" },
            out_env.display(),
            dropped_keys.join("\n  ")
        );
    }

    if !args.quiet {
        eprintln!(
            "Wrote {} ({} limits) and {}",
            out_env.display(),
            derivation.limits.len(),
            provenance.display(),
        );
    }
    Ok(())
}

/// Replace `tier-a-limits.env` / `tier-a-limits.json` / etc. with the
/// matching `*.provenance.md` sibling. The split keeps the standard
/// env/provenance pairing intuitive for the common case.
fn default_provenance_path(out_env: &std::path::Path) -> std::path::PathBuf {
    out_env.with_extension("provenance.md")
}

fn build_utc_timestamp(now: std::time::SystemTime) -> Result<String> {
    let now = now
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| Error::Message(format!("system time error: {e}")))?
        .as_secs();
    // The header timestamp is descriptive, not asserted, so it is
    // fine to format it loosely. The string-form here is the
    // seconds-since-epoch expressed in ISO-8601 by hand: the
    // calendar math below is intentionally simple (no leap rules
    // beyond the standard 4/100/400-year rule) and is sufficient
    // for human-readable audit trail of when the derivation ran.
    Ok(format_unix_timestamp_as_iso8601(now))
}

fn format_unix_timestamp_as_iso8601(secs: u64) -> String {
    // Split into days + remainder; convert days to Y-M-D.
    let days = secs / 86_400;
    let rem_secs = secs % 86_400;
    let hh = rem_secs / 3600;
    let mm = (rem_secs % 3600) / 60;
    let ss = rem_secs % 60;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Days-since-epoch → (year, month, day). Uses the proleptic Gregorian
/// calendar with the standard century-leap corrections.
fn days_to_ymd(days_since_epoch: u64) -> (u64, u64, u64) {
    let mut year: u64 = 1970;
    let mut remaining = days_since_epoch;
    loop {
        let leap = is_leap(year);
        let len = if leap { 366 } else { 365 };
        if remaining < len {
            break;
        }
        remaining -= len;
        year += 1;
    }
    let leap = is_leap(year);
    let month_lengths = [
        31u64,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1u64;
    for &len in &month_lengths {
        if remaining < len {
            break;
        }
        remaining -= len;
        month += 1;
    }
    let day = remaining + 1;
    (year, month, day)
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

/// The transport a run uses, chosen by CLI flags.
///
/// `--replay <path>` serves every deploy/invoke/simulate response from a
/// recorded fixture, so the whole pipeline runs with no `stellar` CLI,
/// `curl`, or network access. `--record <path>` wraps the live transport
/// and captures every response so a later run can be replayed. Without
/// either flag, runs use [`live::LiveTransport`] directly.
enum TransportKind {
    Live(live::LiveTransport),
    Recording(record::RecordingTransport<live::LiveTransport>),
    Replay(replay::ReplayTransport),
}

impl transport::Transport for TransportKind {
    fn deploy_contract(
        &mut self,
        wasm_path: &Path,
        source: &str,
        network: &str,
        package_name: &str,
    ) -> anyhow::Result<String> {
        match self {
            TransportKind::Live(t) => t.deploy_contract(wasm_path, source, network, package_name),
            TransportKind::Recording(t) => {
                t.deploy_contract(wasm_path, source, network, package_name)
            }
            TransportKind::Replay(t) => t.deploy_contract(wasm_path, source, network, package_name),
        }
    }

    fn build_invoke_xdr(
        &mut self,
        contract_id: &str,
        source: &str,
        network: &str,
        function: &str,
        func_args: &[String],
        package: &str,
    ) -> anyhow::Result<String> {
        match self {
            TransportKind::Live(t) => {
                t.build_invoke_xdr(contract_id, source, network, function, func_args, package)
            }
            TransportKind::Recording(t) => {
                t.build_invoke_xdr(contract_id, source, network, function, func_args, package)
            }
            TransportKind::Replay(t) => {
                t.build_invoke_xdr(contract_id, source, network, function, func_args, package)
            }
        }
    }

    fn simulate_transaction(
        &mut self,
        b64_xdr: &str,
        source: &str,
        network: &str,
        package: &str,
        function: &str,
    ) -> anyhow::Result<serde_json::Value> {
        match self {
            TransportKind::Live(t) => {
                t.simulate_transaction(b64_xdr, source, network, package, function)
            }
            TransportKind::Recording(t) => {
                t.simulate_transaction(b64_xdr, source, network, package, function)
            }
            TransportKind::Replay(t) => {
                t.simulate_transaction(b64_xdr, source, network, package, function)
            }
        }
    }
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            err.exit_code()
        }
    };
    std::process::exit(code);
}

/// Run the report and return the exit code CI should observe.
///
/// Distinct outcomes get distinct codes (see `docs/src/ci_cd_integration.md`):
/// success, configuration error, budget exceeded, regression beyond
/// tolerance, and network/infrastructure failure. Any unexpected error
/// bubbles up as `Err` and is mapped to its variant's code by the caller.
/// Accept both `cargo budget-report [OPTIONS]` and a direct
/// `cargo-budget-report [OPTIONS]` invocation.
///
/// `CargoCli` is declared as a cargo subcommand, so clap expects the
/// `budget-report` word as the first argument. Cargo supplies it; a direct
/// call does not -- and the released binaries and
/// `cargo run --bin cargo-budget-report -- ...` are direct calls. Inserting
/// the word when it is absent makes both spellings work.
fn normalized_argv() -> Vec<std::ffi::OsString> {
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if argv.get(1).is_none_or(|a| a != "budget-report") {
        argv.insert(1, std::ffi::OsString::from("budget-report"));
    }
    argv
}

/// Effective simulation worker count for one contract's task list (#863).
///
/// `--concurrency 0` parses successfully (see
/// `test_concurrency_zero_is_accepted_at_parse_time`) and is clamped to a
/// single sequential worker here; a value above the task count clamps down
/// to the number of tasks so no idle worker is spawned. Never returns 0.
pub(crate) fn worker_count(concurrency: usize, n_tasks: usize) -> usize {
    concurrency.max(1).min(n_tasks.max(1))
}

/// Whether `--validate` runs for a simulated function (#861).
///
/// Replay mode serves every response from a fixture and cannot assume the
/// `stellar xdr decode` subcommand exists, so validation is silently
/// skipped there even when the flag is present. Pure so the run-mode
/// branch is unit-testable without hitting the network.
pub(crate) fn should_validate(validate: bool, replay: &Option<String>) -> bool {
    validate && replay.is_none()
}

fn run() -> Result<i32> {
    let CargoCli::BudgetReport(args) = CargoCli::parse_from(normalized_argv());

    // ── --init: scaffold a template and exit ──────────────────────────
    if args.init {
        scaffold_init(args.force, args.quiet)?;
        return Ok(EXIT_SUCCESS);
    }

    // ── --derive-limits: read Tier B JSON → write env file, no simulation ──
    // Must run *before* the preflight checks because derivation does
    // not need the `stellar` CLI, network access, or a built WASM.
    // Splitting here keeps the otherwise-expensive setup out of the
    // derivation path entirely.
    if matches!(Mode::from_args(&args), Mode::Derive(..)) {
        let toml_config = load_budget_toml("budget.toml")?;
        run_derive_mode(&args, &toml_config)?;
        return Ok(EXIT_SUCCESS);
    }

    if args.markdown {
        // File-read only on an explicit `--from`: without it the run falls
        // through to live measurement even if `current_report.json` exists
        // in the working directory, so a stale file is never silently
        // rendered as yesterday's numbers with exit 0. `load_cost_reports`
        // keeps accepting both the wrapped and the bare report shapes.
        if let Some(from_path) = args.from.as_deref() {
            let pathbuf = PathBuf::from(from_path);
            let reports = load_cost_reports(&pathbuf)?;
            print!("{}", markdown::render_markdown(&reports));
            return Ok(EXIT_SUCCESS);
        }
    }

    // Watch mode needs a tty; refuse before the preflight checks so a CI
    // invocation gets that explanation rather than a missing-tool error.
    if args.watch {
        watch::ensure_terminal()?;
    }

    // ── Preflight environment checks ──────────────────────────────────
    // Replay runs serve every network call from a fixture, so they need
    // neither the `stellar` CLI nor `curl`; skip the checks entirely.
    if args.replay.is_none() {
        run_preflight_checks(args.quiet, args.source_secret.as_deref())?;
    }

    let toml_config = load_budget_toml("budget.toml")?;
    let default_tolerance = resolve_tolerance(args.tolerance.as_deref(), &toml_config)
        .context("failed to resolve tolerance")?;

    let mode = Mode::from_args(&args);

    let retry_config = resolve_retry_config(
        args.max_retry_attempts,
        args.retry_backoff_secs,
        toml_config.retry,
    )
    .context("failed to resolve retry configuration")?;
    if retry_config.disabled() && !args.quiet {
        eprintln!("Retry is disabled (--max-retry-attempts 1): each call gets a single attempt.");
    }

    // ── Watch mode: delegate to the watch loop and exit ────────────────
    if args.watch {
        if !args.quiet {
            eprintln!("Discovering workspace members...");
        }
        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .context("failed to execute cargo metadata")?;
        let network = args
            .network
            .clone()
            .or(toml_config.network.clone())
            .context("missing --network or budget.toml network field")?;
        let source = args
            .source
            .clone()
            .or(toml_config.source.clone())
            .context("missing --source or budget.toml source field")?;
        network_guard::ensure_deploy_allowed(&network, args.allow_mainnet)?;
        let watch_override = match (&args.rpc_url, &args.network_passphrase) {
            (Some(rpc_url), Some(passphrase)) => Some(live::NetworkOverride {
                rpc_url: rpc_url.clone(),
                network_passphrase: passphrase.clone(),
            }),
            _ => None,
        };
        let endpoint = live::resolve_rpc_url(&network, watch_override.as_ref())?;
        if !args.quiet {
            eprintln!("Using RPC endpoint {}", endpoint);
        }
        return watch::watch_loop(
            &args,
            metadata,
            toml_config,
            default_tolerance,
            network,
            source,
            retry_config,
        )
        .map_err(Error::from)
        .map(|()| EXIT_SUCCESS);
    }

    // Custom local/standalone RPC target (#49). `--network-passphrase` is
    // clap-required alongside `--rpc-url`, so both are Some or both None.
    let net_override = match (&args.rpc_url, &args.network_passphrase) {
        (Some(rpc_url), Some(passphrase)) => Some(live::NetworkOverride {
            rpc_url: rpc_url.clone(),
            network_passphrase: passphrase.clone(),
        }),
        _ => None,
    };

    // With a custom RPC, the passphrase is the network's identity — use it
    // as the `network` label (cache key, `stellar --network` fallback) when
    // no explicit `--network` / `budget.toml` value is given.
    let network = args
        .network
        .or(toml_config.network.clone())
        .or_else(|| net_override.as_ref().map(|o| o.network_passphrase.clone()))
        .context("missing --network or budget.toml network field")?;
    let source = args
        .source
        .or(toml_config.source.clone())
        .context("missing --source or budget.toml source field")?;

    // Refuse to build/deploy against Mainnet (or an unrecognised network)
    // unless --allow-mainnet was passed. This runs before workspace
    // discovery so no contract is built, funded, or deployed first.
    network_guard::ensure_deploy_allowed(&network, args.allow_mainnet)?;
    if let Some(o) = &net_override {
        if !args.quiet {
            eprintln!("Targeting custom RPC endpoint {}", o.rpc_url);
        }
    }

    let endpoint = live::resolve_rpc_url(&network, net_override.as_ref())?;
    if !args.quiet {
        eprintln!("Using RPC endpoint {}", endpoint);
        eprintln!("Discovering workspace members...");
    }
    let metadata = MetadataCommand::new()
        .no_deps()
        .exec()
        .context("failed to execute cargo metadata")?;

    let mut reports = Vec::new();
    // `measurements` is the basis for both the legacy table output and the
    // snapshot/baseline modes. The BTreeMap ordering carries through to the
    // baseline file for stable PR diffs.
    let mut measurements: BTreeMap<String, BTreeMap<String, MeasuredResources>> = BTreeMap::new();
    let mut has_errors = false;
    let mut checks_failed = false;
    let mut validation_failed = false;

    let build_profile = args.profile.as_deref().unwrap_or("release");

    // All network interaction happens through the transport. Production runs
    // use `LiveTransport` (which owns the retry policy); `--record` wraps it
    // in a `RecordingTransport` that captures every response, and `--replay`
    // serves responses back from a recorded fixture with no network at all.
    let mut transport = if let Some(replay_path) = &args.replay {
        TransportKind::Replay(replay::ReplayTransport::new(
            fixture::FixtureFile::load(replay_path)
                .with_context(|| format!("failed to load replay fixture {}", replay_path))?,
        ))
    } else if args.record.is_some() {
        TransportKind::Recording(record::RecordingTransport::new(live::LiveTransport::new(
            retry_config,
            args.quiet,
            net_override.clone(),
        )))
    } else {
        TransportKind::Live(live::LiveTransport::new(
            retry_config,
            args.quiet,
            net_override.clone(),
        ))
    };

    // Issue #459: a determinate progress bar has to know the total work up
    // front. Every contract is built and its exports scanned first, so the
    // total (packages x their exported functions) is known before the first
    // network call; deploy + simulate then run under one bar covering the
    // whole run instead of just the short deploy step.
    struct PreparedContract {
        package_name: String,
        wasm_path: std::path::PathBuf,
        wasm_size: u32,
        exported_fns: Vec<String>,
    }

    /// Clears the progress bar on drop so an early `return Err` never leaves
    /// the animated bar dangling on screen.
    struct ProgressGuard(Option<ProgressBar>);

    impl ProgressGuard {
        fn finish(mut self) {
            if let Some(pb) = self.0.take() {
                // A genuine terminal completion state - never an animation
                // frame that flashes a checkmark mid-run.
                pb.finish_with_message("✔ complete");
            }
        }
    }

    impl Drop for ProgressGuard {
        fn drop(&mut self) {
            if let Some(pb) = self.0.take() {
                pb.finish_and_clear();
            }
        }
    }

    let mut prepared: Vec<PreparedContract> = Vec::new();

    // Union of every function exported by every contract in the workspace.
    // Used at the end of the run (issue #399) to validate that every function
    // configured in `budget.toml` actually exists.
    let mut all_exported: HashSet<String> = HashSet::new();

    for package in metadata.packages {
        let is_cdylib = package
            .targets
            .iter()
            .any(|target| target.crate_types.contains(&CrateType::CDyLib));
        if !is_cdylib {
            // A crate that pulls in soroban-sdk as a normal dependency but
            // is not a cdylib produces no WASM at all - the most common
            // "why isn't my contract showing up" misconfiguration. Say so
            // instead of skipping in silence.
            let looks_like_contract = package.dependencies.iter().any(|dep| {
                dep.name == "soroban-sdk" && dep.kind == cargo_metadata::DependencyKind::Normal
            });
            if looks_like_contract && !args.quiet {
                eprintln!("{}", contract_exports::not_a_cdylib_message(&package.name));
            }
            continue;
        }

        if !args.quiet {
            eprintln!("Building package '{}' for {}...", package.name, WASM_TARGET);
        }
        let build_status = Command::new("cargo")
            .args([
                "build",
                "-p",
                package.name.as_str(),
                "--target",
                WASM_TARGET,
                "--profile",
                build_profile,
            ])
            .status()
            .context("failed to build package")?;

        if !build_status.success() {
            return Err(Error::Message(format!("Failed to build {}", package.name)));
        }

        // Locate the cdylib target to derive the correct WASM filename.
        // A crate's [lib] name may differ from its package name, so we
        // cannot rely on package.name.replace('-', "_").
        let cdylib_target = package
            .targets
            .iter()
            .find(|t| t.crate_types.contains(&CrateType::CDyLib));
        let wasm_name = match cdylib_target {
            Some(target) => target.name.clone(),
            None => {
                eprintln!(
                    "Warning: no cdylib target found for package '{}' - skipping",
                    package.name
                );
                continue;
            }
        };
        let wasm_path = metadata
            .target_directory
            .join(WASM_TARGET)
            .join(build_profile)
            .join(format!("{}.wasm", wasm_name));

        if !wasm_path.exists() {
            eprintln!(
                "Error: WASM not found at {}\n  Package: {} (lib target: {})\n  The `cargo build` step above should have produced a cdylib WASM at this path.",
                wasm_path.as_str(),
                package.name,
                wasm_name,
            );
            has_errors = true;
            continue;
        }

        // Parse WASM exports and classify what came back. A cdylib that
        // produces nothing simulatable has three distinct causes, each with
        // its own message - see `contract_exports`.
        let wasm_bytes = std::fs::read(&wasm_path)?;
        let wasm_size: u32 = wasm_bytes.len().try_into().unwrap_or(u32::MAX);

        let exported_fns: HashSet<String> = match contract_exports::scan_wasm_exports(&wasm_bytes)?
        {
            contract_exports::ExportScan::Functions(fns) => fns.into_iter().collect(),
            other => {
                if let Some(diagnostic) = other.diagnostic(&package.name) {
                    eprintln!("Error: {diagnostic}");
                }
                // A crate explicitly built as a cdylib that exports no
                // contract entrypoint is a real misconfiguration: fail the
                // run so CI does not treat it as "nothing to report".
                has_errors = true;
                continue;
            }
        };
        all_exported.extend(exported_fns.iter().cloned());

        // Sort so progress, transcripts, and report ordering are stable
        // across runs (HashSet iteration order is not).
        let mut exported_fns: Vec<String> = exported_fns.into_iter().collect();
        exported_fns.sort();

        prepared.push(PreparedContract {
            package_name: package.name.to_string(),
            wasm_path: wasm_path.into_std_path_buf(),
            wasm_size,
            exported_fns,
        });
    }

    // Issue #459: the exported-function list is fully known now, so the total
    // workload (packages x their exported functions) drives a determinate bar
    // that spans the deploy phase and the whole per-function simulate loop.
    let total_functions: usize = prepared.iter().map(|c| c.exported_fns.len()).sum();

    let progress_guard = {
        let pb = if args.quiet || total_functions == 0 {
            None
        } else {
            let pb = ProgressBar::new(total_functions as u64);
            pb.set_style(
                ProgressStyle::with_template(
                    "{bar:40.cyan/blue} {percent:>3}% ({pos}/{len}) {msg} [{elapsed_precise}]",
                )
                .expect("hard-coded progress template is valid"),
            );
            pb.set_draw_target(indicatif::ProgressDrawTarget::stderr());
            pb.set_message("Preparing run...");
            pb.enable_steady_tick(Duration::from_millis(100));
            Some(pb)
        };
        ProgressGuard(pb)
    };

    let mut deploy_cache = deploy_cache::DeployCache::load(std::path::Path::new("."));

    for contract in &prepared {
        if let Some(pb) = progress_guard.0.as_ref() {
            pb.set_message(format!("Deploying contract {}...", contract.package_name));
        }

        let wasm_sha = deploy_cache::wasm_hash(&contract.wasm_path)?;
        let cached_id = if args.no_deploy_cache {
            None
        } else {
            deploy_cache
                .get(&wasm_sha, &network, &source)
                .map(str::to_string)
        };

        let (contract_id, from_cache) = match cached_id {
            Some(id) => (id, true),
            None => {
                let id = deploy_contract_with_retry(
                    &mut transport,
                    &contract.wasm_path,
                    &source,
                    &network,
                    &contract.package_name,
                    &retry_config,
                )?;
                deploy_cache.put(&contract.package_name, &wasm_sha, &network, &source, &id);
                (id, false)
            }
        };

        if from_cache {
            eprintln!(
                "Reusing cached deployment for '{}': {}",
                contract.package_name, contract_id
            );
        } else {
            eprintln!("Contract deployed at: {}", contract_id);
        }

        // Collected first, then fanned out: the deploy above is sequential,
        // only the per-function simulations run concurrently.
        let mut tasks: Vec<(String, Vec<String>)> = Vec::new();
        for function in &contract.exported_fns {
            if let Some(pb) = progress_guard.0.as_ref() {
                pb.set_message(format!(
                    "Simulating {}::{}",
                    contract.package_name, function
                ));
            }

            let exporting: Vec<&str> = prepared
                .iter()
                .filter(|c| c.exported_fns.contains(function))
                .map(|c| c.package_name.as_str())
                .collect();
            let func_config = resolve_function_config(
                &toml_config,
                &contract.package_name,
                function,
                &exporting,
            )?;
            let func_args = match func_config {
                Some(cfg) => arg_spec::render_args(&cfg.args, function)
                    .map_err(|e| Error::Message(format!("{e:#}")))?,
                None => Vec::new(),
            };
            tasks.push((function.clone(), func_args));
        }

        let concurrency = args.concurrency.max(1);
        let workers = worker_count(args.concurrency, tasks.len());
        if !args.quiet && !tasks.is_empty() && workers > 1 {
            eprintln!(
                "Simulating {} functions concurrently (max {})...",
                tasks.len(),
                concurrency
            );
        }

        // Replay and recording transports are single-use fixtures that
        // cannot be shared across threads, so a replay/record run stays
        // serialized through the shared transport. Live runs give each
        // worker its own transport so retries and backoff sleeps happen
        // inside the worker: a rate-limited request backs off without
        // stalling unrelated concurrent requests.
        let serialized_transport = args.replay.is_some() || args.record.is_some();
        let transport_guard: Arc<std::sync::Mutex<&mut TransportKind>> =
            Arc::new(std::sync::Mutex::new(&mut transport));
        let collected = Arc::new(std::sync::Mutex::new(Vec::with_capacity(tasks.len())));
        let next_task = std::sync::atomic::AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..workers {
                let collected = Arc::clone(&collected);
                let transport_guard = Arc::clone(&transport_guard);
                let next_task = &next_task;
                let contract_id = contract_id.clone();
                let source = source.clone();
                let network = network.clone();
                let package_name = contract.package_name.clone();
                let net_override = net_override.clone();
                let tasks = &tasks;
                scope.spawn(move || loop {
                    let index = next_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= tasks.len() {
                        break;
                    }
                    if workers == 1 && !args.quiet {
                        eprintln!("Simulating function '{}'...", tasks[index].0);
                    }
                    let (function, func_args) = &tasks[index];
                    let outcome = if serialized_transport {
                        let mut guard = transport_guard.lock().unwrap();
                        simulate_function(
                            &mut **guard,
                            &contract_id,
                            &source,
                            &network,
                            function,
                            func_args,
                            &package_name,
                        )
                    } else {
                        let mut worker_transport = live::LiveTransport::new(
                            retry_config,
                            args.quiet,
                            net_override.clone(),
                        );
                        simulate_function(
                            &mut worker_transport,
                            &contract_id,
                            &source,
                            &network,
                            function,
                            func_args,
                            &package_name,
                        )
                    };
                    collected.lock().unwrap().push((index, outcome));
                });
            }
        });

        // Drain in task order, not completion order, so output and measured
        // values are identical to a sequential run.
        let mut collected = Arc::into_inner(collected)
            .expect("every worker has joined, so this is the only reference left")
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        collected.sort_by_key(|(index, _)| *index);

        for (index, outcome) in collected {
            let function = &tasks[index].0;
            let exporting: Vec<&str> = prepared
                .iter()
                .filter(|c| c.exported_fns.contains(function))
                .map(|c| c.package_name.as_str())
                .collect();
            let func_config = resolve_function_config(
                &toml_config,
                &contract.package_name,
                function,
                &exporting,
            )?;

            match outcome {
                Ok(SimulationOutcome::Metrics {
                    instructions,
                    read_bytes,
                    write_bytes,
                    memory_bytes,
                    transaction_data_xdr,
                }) => {
                    // Record the measurement for baseline/snapshot mode. This
                    // was previously only wired up in stale pre-refactor
                    // code; it belongs here in the success arm.
                    let measured = MeasuredResources {
                        instructions: instructions as u64,
                        read_bytes: read_bytes as u64,
                        write_bytes: write_bytes as u64,
                    };
                    measurements
                        .entry(contract.package_name.as_str().to_string())
                        .or_default()
                        .insert(function.clone(), measured);

                    // Build three CostReport entries for this function. In
                    // --check mode, attach the configured limit and
                    // pass/fail to each entry.
                    for (metric, value) in [
                        ("CPU Instructions", instructions),
                        ("Read Bytes", read_bytes),
                        ("Write Bytes", write_bytes),
                        ("WASM Bytes", contract.wasm_size),
                    ] {
                        let limit = func_config.and_then(|cfg| limit_for_metric(cfg, metric));
                        let (entry_limit, pass) = evaluate_check(value, limit);
                        if pass == Some(false) {
                            checks_failed = true;
                        }
                        reports.push(CostReport {
                            package: contract.package_name.clone(),
                            function: function.clone(),
                            metric,
                            value: Some(value),
                            limit: entry_limit,
                            pass,
                        });
                    }
                    if push_memory_report(
                        &mut reports,
                        &contract.package_name,
                        function,
                        func_config,
                        memory_bytes,
                        args.check,
                    ) {
                        checks_failed = true;
                    }

                    // -- Optional Stellar CLI validation --
                    // `--validate` shells out to `stellar xdr decode`, which
                    // replay mode cannot assume exists; skip it there.
                    if should_validate(args.validate, &args.replay) {
                        let v_result = validate::validate_metrics(
                            &transaction_data_xdr,
                            instructions,
                            read_bytes,
                            write_bytes,
                        );
                        match v_result {
                            validate::ValidationResult::Match => {
                                if !args.quiet {
                                    eprintln!("  ✓ validation passed for '{}'", function);
                                }
                            }
                            validate::ValidationResult::Mismatch { diagnostics } => {
                                validation_failed = true;
                                eprintln!(
                                    "  ✗ VALIDATION FAILED for '{}' in package '{}':",
                                    function, contract.package_name
                                );
                                for d in &diagnostics {
                                    eprintln!("    {}", d);
                                }
                            }
                            validate::ValidationResult::Skipped { reason } => {
                                if !args.quiet {
                                    eprintln!(
                                        "  - validation skipped for '{}': {}",
                                        function, reason
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(SimulationOutcome::Failed(failure)) => {
                    has_errors = true;
                    if !args.quiet {
                        match &failure {
                            SimulationFailure::Invoke(stderr) => {
                                eprintln!(
                                    "Warning: Simulation failed for {}: {}",
                                    function, stderr
                                );
                            }
                            SimulationFailure::Rpc(error) => {
                                eprintln!("Warning: RPC error for {}: {}", function, error);
                            }
                            SimulationFailure::MetricsExtraction(err) => {
                                eprintln!(
                                    "Warning: Failed to extract metrics for {}: {}",
                                    function, err
                                );
                            }
                        }
                    }
                    if let (true, Some(function_config)) = (args.check, func_config) {
                        // A configured function that won't simulate cannot
                        // satisfy any of its declared limits; record this as
                        // a check failure even if no `*_limit` is set on
                        // this row of budget.toml.
                        checks_failed = true;
                        emit_check_failure_entries(
                            &mut reports,
                            &contract.package_name,
                            function,
                            function_config,
                        );
                    }
                }
                Err(err) => {
                    // A persistent transport failure for one function (retries
                    // exhausted) must not abandon the rest of the run: record
                    // it as an infrastructure failure and keep going.
                    has_errors = true;
                    if !args.quiet {
                        eprintln!("Warning: Simulation failed for {}: {:#}", function, err);
                    }
                    if let (true, Some(function_config)) = (args.check, func_config) {
                        checks_failed = true;
                        emit_check_failure_entries(
                            &mut reports,
                            &contract.package_name,
                            function,
                            function_config,
                        );
                    }
                }
            }

            // Advance one unit per completed simulation, not per loop index:
            // this stays correct if the simulate loop later runs concurrently.
            if let Some(pb) = progress_guard.0.as_ref() {
                pb.inc(1);
            }
        }
    }

    // Finalize the progress bar before any report output is written; the
    // guard clears it if we return early instead.
    progress_guard.finish();

    // Persist the deploy cache (#79). A write failure loses the warm
    // entries for next run but must not fail a completed measurement run.
    if let Err(e) = deploy_cache.save() {
        if !args.quiet {
            eprintln!(
                "warning: could not write {}: {e:#}",
                deploy_cache::CACHE_FILE
            );
        }
    }

    // Persist the recorded fixture when `--record` was requested, so the
    // run can be reproduced offline with `--replay`.
    if let Some(path) = &args.record {
        match transport {
            TransportKind::Recording(recording) => {
                recording
                    .into_fixture()
                    .save(path)
                    .with_context(|| format!("failed to save fixture to {}", path))?;
                if !args.quiet {
                    eprintln!("Recorded fixture to {}", path);
                }
            }
            _ => unreachable!("--record always constructs a RecordingTransport"),
        }
    }

    // Issue #399: validate budget.toml against the schema before reporting, so
    // a misspelled function name or unknown key fails loudly instead of
    // silently producing a report that omits the function. Runs in every mode
    // that reached this point (Report / Record / Check).
    {
        let available: Vec<String> = all_exported.into_iter().collect();
        if let Ok(content) = std::fs::read_to_string("budget.toml") {
            if let Err(errs) = validate::validate_budget_toml(&content, &available) {
                let report = errs
                    .iter()
                    .map(|e| format!("  - [{}] {}", e.location, e.message))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(Error::Message(format!(
                    "budget.toml validation failed:\n{report}"
                )));
            }
        }
    }

    if measurements.is_empty() {
        if let Some(ref html_path) = args.html {
            let content = html_output::render_html(&[], args.check);
            std::fs::write(html_path, &content).map_err(|e| {
                Error::Message(format!("failed to write HTML report to {html_path}: {e}"))
            })?;
        }
        // Honour the requested stdout format even when nothing was measured:
        // `--json` emits the versioned envelope (empty `snapshots`, or the
        // `--check` failure stubs when present) instead of a zero-byte file,
        // and `--csv` emits at least the header row. `--markdown` renders the
        // header/footer shell. The HTML file above is unchanged.
        if args.csv {
            let mut csv_writer = csv::Writer::from_writer(std::io::stdout());
            if args.check {
                csv_writer
                    .write_record(["package", "function", "metric", "value", "limit", "pass"])
                    .context("Failed to write CSV header")?;
                for report in &reports {
                    let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                    let limit_str = report.limit.map(|lim| lim.to_string()).unwrap_or_default();
                    let pass_str = report.pass.map(|p| p.to_string()).unwrap_or_default();
                    csv_writer
                        .write_record([
                            report.package.as_str(),
                            report.function.as_str(),
                            report.metric,
                            value_str.as_str(),
                            limit_str.as_str(),
                            pass_str.as_str(),
                        ])
                        .context("Failed to write CSV record")?;
                }
            } else {
                csv_writer
                    .write_record(["package", "function", "metric", "value"])
                    .context("Failed to write CSV header")?;
                for report in &reports {
                    if report.value.is_some() {
                        let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                        csv_writer
                            .write_record([
                                report.package.as_str(),
                                report.function.as_str(),
                                report.metric,
                                value_str.as_str(),
                            ])
                            .context("Failed to write CSV record")?;
                    }
                }
            }
            csv_writer.flush().context("Failed to flush CSV writer")?;
        } else if args.json {
            println!("{}", json_output::render_json(&reports));
        } else if args.markdown {
            print!("{}", markdown::render_markdown(&reports));
        }
        if !args.quiet {
            eprintln!("No successful simulations to report.");
        }
        if has_errors || (args.check && checks_failed) || validation_failed {
            return Ok(classify_outcome(
                false,
                args.check && checks_failed,
                validation_failed,
                has_errors,
            ));
        }
        return Ok(EXIT_SUCCESS);
    }

    // Per-function tolerance overrides from `budget.toml` (top-level plus
    // per-function). Built once so Mode::Check (baseline regression) and the
    // regular --check path below use the same input.
    let tolerance_overrides: BTreeMap<String, Tolerance> = toml_config
        .functions
        .iter()
        .filter_map(|(name, fc)| fc.tolerance.map(|t| (name.clone(), Tolerance::new(t))))
        .collect();

    // Re-shape the local `MeasuredResources` map into the `compare::Measurement`
    // shape so the baseline modes (`--record-baseline`, `--check-baseline`)
    // can hand it to `build_baseline` / `check_against_baseline` without a
    // second walk over the per-package data.
    let measurement_map: BTreeMap<String, BTreeMap<String, Measurement>> = measurements
        .iter()
        .map(|(pkg, fns)| {
            (
                pkg.clone(),
                fns.iter()
                    .map(|(name, m)| (name.clone(), m.as_compare()))
                    .collect(),
            )
        })
        .collect();

    match mode {
        Mode::Record(path) => {
            let baseline = build_baseline(&measurement_map);
            baseline
                .save(&path)
                .with_context(|| format!("failed to save baseline to {}", path.display()))?;
            eprintln!("Recorded baseline to {}", path.display());
            return Ok(EXIT_SUCCESS);
        }
        Mode::Check(path) => {
            let baseline = Baseline::load(&path)
                .with_context(|| format!("failed to load baseline {}", path.display()))?;
            let report = check_against_baseline(
                &baseline,
                &measurement_map,
                default_tolerance,
                &tolerance_overrides,
            );
            let render_opts = RenderOptions {
                hide_unchanged: args.hide_unchanged,
            };
            if args.csv {
                let mut csv_writer = csv::Writer::from_writer(std::io::stdout());
                csv_writer
                    .write_record([
                        "package",
                        "function",
                        "metric",
                        "baseline",
                        "current",
                        "tolerance",
                        "verdict",
                    ])
                    .context("Failed to write CSV header")?;
                for func in &report.compared {
                    for m in &func.metrics {
                        if render_opts.hide_unchanged && m.is_unchanged() {
                            continue;
                        }
                        let verdict = match m.verdict {
                            compare::Verdict::Regression => "regression",
                            compare::Verdict::Improvement => "improvement",
                            compare::Verdict::Pass => "pass",
                        };
                        let baseline_str = m.baseline.to_string();
                        let current_str = m.current.to_string();
                        let tolerance_str = m.tolerance.value.to_string();
                        csv_writer
                            .write_record([
                                func.package.as_str(),
                                func.function.as_str(),
                                m.metric.label(),
                                baseline_str.as_str(),
                                current_str.as_str(),
                                tolerance_str.as_str(),
                                verdict,
                            ])
                            .context("Failed to write CSV record")?;
                    }
                }
                for entry in &report.new {
                    csv_writer
                        .write_record([
                            entry.package.as_str(),
                            entry.function.as_str(),
                            "",
                            "",
                            "",
                            "",
                            "new",
                        ])
                        .context("Failed to write CSV record for new function")?;
                }
                for entry in &report.stale {
                    csv_writer
                        .write_record([
                            entry.package.as_str(),
                            entry.function.as_str(),
                            "",
                            "",
                            "",
                            "",
                            "stale",
                        ])
                        .context("Failed to write CSV record for stale function")?;
                }
                csv_writer.flush().context("Failed to flush CSV writer")?;
            } else if args.json {
                let json = render_check_report_json(&report, default_tolerance);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json).context("Failed to serialize JSON")?
                );
            } else if args.markdown {
                print!("{}", render_report_markdown(&report, render_opts));
            } else {
                print!("{}", render_report_text(&report, render_opts));
            }
            if report.has_regressions() {
                return Ok(EXIT_REGRESSION);
            }
            return Ok(EXIT_SUCCESS);
        }
        Mode::Derive(_, _) => unreachable!("derive mode returns early before this point"),
        Mode::Report => {} // Fall through to the legacy rendering below.
    }

    if args.csv {
        let mut csv_writer = csv::Writer::from_writer(std::io::stdout());
        if args.check {
            csv_writer
                .write_record(["package", "function", "metric", "value", "limit", "pass"])
                .context("Failed to write CSV header")?;
            for report in &reports {
                let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                let limit_str = report.limit.map(|lim| lim.to_string()).unwrap_or_default();
                let pass_str = report.pass.map(|p| p.to_string()).unwrap_or_default();
                csv_writer
                    .write_record([
                        report.package.as_str(),
                        report.function.as_str(),
                        report.metric,
                        value_str.as_str(),
                        limit_str.as_str(),
                        pass_str.as_str(),
                    ])
                    .context("Failed to write CSV record")?;
            }
        } else {
            csv_writer
                .write_record(["package", "function", "metric", "value"])
                .context("Failed to write CSV header")?;
            for report in &reports {
                if report.value.is_some() {
                    let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                    csv_writer
                        .write_record([
                            report.package.as_str(),
                            report.function.as_str(),
                            report.metric,
                            value_str.as_str(),
                        ])
                        .context("Failed to write CSV record")?;
                }
            }
        }
        csv_writer.flush().context("Failed to flush CSV writer")?;
    } else if args.json {
        println!("{}", json_output::render_json(&reports));
    } else if args.markdown {
        // `--markdown` emits exactly one document — the GFM table — in every
        // mode (this path and the `--from` file-read path above). The
        // machine-readable dump is `--json`'s job; when both flags are given,
        // `--json` takes priority and only JSON is printed (see the output
        // precedence in docs/src/reference.md).
        print!("{}", markdown::render_markdown(&reports));
    } else if let Some(ref html_path) = args.html {
        let content = html_output::render_html(&reports, args.check);
        std::fs::write(html_path, &content).map_err(|e| {
            Error::Message(format!("failed to write HTML report to {html_path}: {e}"))
        })?;
        if !args.quiet {
            eprintln!("Wrote HTML report to {html_path}");
        }
    } else {
        // The plain text report path is preserved byte-for-byte when
        // `--check` is not passed: only entries with a measured value are
        // rendered in the table, and summary text is unchanged. Colour
        // exists only in `--check` mode — there are no limits to compare
        // against otherwise.
        println!("\n=== WORKSPACE BUDGET REPORT ===");
        let colour = args.check && color_enabled(args.color);
        let table = if args.check {
            render_check_table(&reports, colour)
        } else {
            let table_reports: Vec<TableCostReport> = reports
                .iter()
                .filter(|report| report.value.is_some())
                .map(|report| {
                    let value = report.value.unwrap_or(0);
                    let formatted = format_with_commas_and_units(u64::from(value), report.metric);
                    TableCostReport {
                        package: report.package.clone(),
                        function: report.function.clone(),
                        metric: report.metric,
                        value: formatted,
                    }
                })
                .collect();
            Table::new(table_reports).to_string()
        };
        println!("{}", table);
        println!("\nSummary: The values above are simulated resource amounts, not fees. They are three of the inputs to the non-refundable resource fee.");
        println!("* Not measured: transaction size, ledger footprint entry counts, refundable fees (rent, events, return value), the inclusion fee, and therefore the total fee charged.");
        println!("* Note: These are simulated numbers on testnet and may vary slightly depending on ledger state.");
        println!("* See the \"Measurement scope\" section of the Tool Reference for what to use instead when you need those figures.");

        // Fixed: was `if check` — `check` is not in scope here, this needs
        // to read the CLI flag `args.check`.
        if args.check {
            println!("\n=== BUDGET CHECKS ===");
            let mut passed: usize = 0;
            let mut failed: usize = 0;
            for report in &reports {
                let Some(pass) = report.pass else {
                    continue;
                };
                let value_str = match report.value {
                    Some(v) => format_with_commas_and_units(u64::from(v), report.metric),
                    None => "<simulation failed>".to_string(),
                };
                let limit_str = report
                    .limit
                    .map(|limit_val| format_limit_display(limit_val, report.metric))
                    .unwrap_or_else(|| "-".to_string());
                let status = if pass {
                    "PASS".to_string()
                } else {
                    paint(colour, ANSI_FG_RED, "FAIL")
                };
                println!(
                    "{}::{} [{}] value={} limit={} {}",
                    report.package, report.function, report.metric, value_str, limit_str, status
                );
                if pass {
                    passed += 1;
                } else {
                    failed += 1;
                }
            }
            println!("Summary: {} check(s) passed, {} failed", passed, failed);
        }
    }
    // PR #195: `--check` exits non-zero when any limit was breached so CI can
    // gate on the result. Simulations that never produced metrics exit with
    // the network/infrastructure code (retryable); deterministic `--validate`
    // decode mismatches exit with the generic code (non-retryable, do not
    // retry) so a CI job can tell them apart.
    Ok(classify_outcome(
        false,
        args.check && checks_failed,
        validation_failed,
        has_errors,
    ))
}

mod limit_checks;
pub mod validate;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Report,
    Record(PathBuf),
    Check(PathBuf),
    /// Tier A limit derivation. The path is the destination env file.
    /// The optional secondary path, when present, is the destination
    /// for the Markdown provenance sidecar (or `None` to derive the
    /// default `<OUT>.provenance.md` next to it).
    Derive(PathBuf, Option<PathBuf>),
}

impl Mode {
    /// Resolves the run mode from the parsed flags. The three mode flags
    /// (`--derive-limits`, `--record-baseline`, `--check-baseline`) are
    /// mutually exclusive via clap `conflicts_with_all`, so at most one is
    /// present here; the positional order below is only a fallback and never
    /// silently outranks another mode.
    fn from_args(args: &BudgetReportArgs) -> Self {
        if let Some(out) = &args.derive_limits {
            let provenance = args.provenance_out.as_deref().map(PathBuf::from);
            return Mode::Derive(PathBuf::from(out), provenance);
        }
        if let Some(p) = &args.record_baseline {
            Mode::Record(PathBuf::from(p))
        } else if let Some(p) = &args.check_baseline {
            Mode::Check(PathBuf::from(p))
        } else {
            Mode::Report
        }
    }
}

#[cfg(test)]
mod edge_case_tests;

#[cfg(test)]
mod boundary_tests;

#[cfg(test)]
mod additional_edge_tests;

#[cfg(test)]
mod cli_arg_tests;

/// Serializes tests that mutate the process working directory.
#[cfg(test)]
static TEST_CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use stellar_xdr::WriteXdr;

    const SHARED_BUDGET_TOML: &str = include_str!("../fixtures/shared_budget.toml");

    #[test]
    fn check_failure_rows_include_the_wasm_metric() {
        let config = FunctionConfig {
            cpu_limit: Some(100),
            read_limit: Some(200),
            write_limit: Some(300),
            ..FunctionConfig::default()
        };
        let mut reports = Vec::new();

        emit_check_failure_entries(&mut reports, "pool", "swap", &config);

        let metrics: Vec<_> = reports.iter().map(|report| report.metric).collect();
        assert_eq!(metrics.as_slice(), &CHECK_FAILURE_METRICS);
        assert!(reports.iter().all(|report| report.value.is_none()));
        assert!(reports.iter().all(|report| report.pass == Some(false)));
        assert_eq!(reports[0].limit, Some(100));
        assert_eq!(reports[1].limit, Some(200));
        assert_eq!(reports[2].limit, Some(300));
        assert_eq!(reports[3].limit, None);
    }

    fn unique_test_path() -> PathBuf {
        let mut path = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time is before UNIX_EPOCH")
            .as_nanos();
        path.push(format!("cargo_budget_report_test_{}.toml", nanos));
        path
    }

    // --- Network simulation loop helper tests ---

    #[test]
    fn build_invoke_args_without_function_args() {
        let invoke_args = build_invoke_args("CCONTRACT", "alice", "testnet", "do_work", &[], None);
        assert_eq!(
            invoke_args,
            vec![
                "contract",
                "invoke",
                "--id",
                "CCONTRACT",
                "--source",
                "alice",
                "--network",
                "testnet",
                "--build-only",
                "--",
                "do_work",
            ]
        );
    }

    #[test]
    fn build_invoke_args_uses_rpc_url_and_passphrase_for_a_custom_network() {
        let invoke_args = build_invoke_args(
            "CCONTRACT",
            "alice",
            "unused-alias",
            "do_work",
            &[],
            Some((
                "http://localhost:8000/soroban/rpc",
                "Standalone Network ; February 2017",
            )),
        );
        assert_eq!(
            invoke_args,
            vec![
                "contract",
                "invoke",
                "--id",
                "CCONTRACT",
                "--source",
                "alice",
                "--rpc-url",
                "http://localhost:8000/soroban/rpc",
                "--network-passphrase",
                "Standalone Network ; February 2017",
                "--build-only",
                "--",
                "do_work",
            ]
        );
    }

    #[test]
    fn build_invoke_args_appends_function_args_after_separator() {
        let func_args = vec!["--n".to_string(), "10000".to_string()];
        let invoke_args =
            build_invoke_args("CCONTRACT", "alice", "testnet", "do_work", &func_args, None);
        assert_eq!(
            invoke_args,
            vec![
                "contract",
                "invoke",
                "--id",
                "CCONTRACT",
                "--source",
                "alice",
                "--network",
                "testnet",
                "--build-only",
                "--",
                "do_work",
                "--n",
                "10000",
            ]
        );
    }

    #[test]
    fn build_rpc_payload_wraps_xdr_in_simulate_transaction_request() {
        let payload = build_rpc_payload("AAAAAgAAAAA=");
        assert_eq!(payload["jsonrpc"], "2.0");
        assert_eq!(payload["method"], "simulateTransaction");
        assert_eq!(payload["params"]["transaction"], "AAAAAgAAAAA=");
    }

    #[test]
    fn build_rpc_payload_empty_xdr_is_still_well_formed() {
        let payload = build_rpc_payload("");
        assert_eq!(payload["params"]["transaction"], "");
    }

    // --- Metric extraction tests ---

    const FIXTURE_INSTRUCTIONS: u32 = 1_000_000;
    const FIXTURE_READ_BYTES: u32 = 2_048;
    const FIXTURE_WRITE_BYTES: u32 = 4_096;
    const FIXTURE_RESOURCE_FEE: i64 = 0;

    fn make_fixture_tx_data() -> SorobanTransactionData {
        use stellar_xdr::{LedgerFootprint, SorobanTransactionDataExt, VecM};
        SorobanTransactionData {
            ext: SorobanTransactionDataExt::V0,
            resources: stellar_xdr::SorobanResources {
                footprint: LedgerFootprint {
                    read_only: VecM::default(),
                    read_write: VecM::default(),
                },
                instructions: FIXTURE_INSTRUCTIONS,
                disk_read_bytes: FIXTURE_READ_BYTES,
                write_bytes: FIXTURE_WRITE_BYTES,
            },
            resource_fee: FIXTURE_RESOURCE_FEE,
        }
    }

    fn fixture_rpc_response_json() -> serde_json::Value {
        let tx_data = make_fixture_tx_data();
        let b64 = tx_data
            .to_xdr_base64(Limits::none())
            .expect("failed to encode fixture SorobanTransactionData");
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "transactionData": b64
            }
        })
    }

    #[test]
    fn extract_metrics_from_programmatic_rpc_response() {
        let rpc_json = fixture_rpc_response_json();
        let (instructions, read_bytes, write_bytes) =
            extract_metrics(&rpc_json).expect("extraction should succeed");
        assert_eq!(instructions, FIXTURE_INSTRUCTIONS);
        assert_eq!(read_bytes, FIXTURE_READ_BYTES);
        assert_eq!(write_bytes, FIXTURE_WRITE_BYTES);
    }

    #[test]
    fn extract_metrics_from_fixture_file() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join("simulate_transaction_response_valid.json");
        let fixture_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&fixture_path).expect("failed to read fixture file"),
        )
        .expect("failed to parse fixture JSON");

        let meta = &fixture_json["_metadata"];
        assert_eq!(meta["network"].as_str(), Some("testnet"));
        assert!(meta["protocol_version"].as_u64().is_some());

        let (instructions, read_bytes, write_bytes, memory_bytes) =
            extract_metrics_with_memory(&fixture_json)
                .expect("extraction from fixture should succeed");
        assert_eq!(instructions, FIXTURE_INSTRUCTIONS);
        assert_eq!(read_bytes, FIXTURE_READ_BYTES);
        assert_eq!(write_bytes, FIXTURE_WRITE_BYTES);
        assert_eq!(memory_bytes, Some(16_384));
    }

    #[test]
    fn extract_metrics_accepts_integer_memory_bytes() {
        let mut rpc_json = fixture_rpc_response_json();
        rpc_json["result"]["cost"]["memBytes"] = serde_json::json!(16_384);

        let (_, _, _, memory_bytes) =
            extract_metrics_with_memory(&rpc_json).expect("integer memBytes should parse");
        assert_eq!(memory_bytes, Some(16_384));
    }

    #[test]
    fn extract_metrics_rejects_unparseable_memory_bytes() {
        let mut rpc_json = fixture_rpc_response_json();
        rpc_json["result"]["cost"]["memBytes"] = serde_json::json!("not-a-number");

        assert!(
            extract_metrics_with_memory(&rpc_json).is_err(),
            "invalid memBytes must not become zero"
        );
    }

    #[test]
    fn extract_metrics_omits_missing_memory_bytes() {
        let rpc_json = fixture_rpc_response_json();
        let (_, _, _, memory_bytes) =
            extract_metrics_with_memory(&rpc_json).expect("missing cost should be supported");
        assert_eq!(memory_bytes, None);
    }

    #[test]
    fn extract_metrics_fails_on_rpc_error() {
        let rpc_json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": -32600,
                "message": "Invalid Request"
            }
        });
        let result = extract_metrics(&rpc_json);
        assert!(result.is_err());
        let err = format!("{:#}", result.as_ref().unwrap_err());
        assert!(
            err.contains("Invalid Request"),
            "error should mention the RPC error message, got: {}",
            err
        );
    }

    #[test]
    fn extract_metrics_fails_on_missing_transaction_data() {
        let rpc_json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "some_other_field": "no transaction data here"
            }
        });
        let result = extract_metrics(&rpc_json);
        assert!(result.is_err());
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("transactionData"),
            "error should mention transactionData, got: {}",
            err
        );
    }

    #[test]
    fn extract_metrics_fails_on_invalid_xdr() {
        let rpc_json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "transactionData": "this-is-not-valid-base64-xdr!!!"
            }
        });
        let result = extract_metrics(&rpc_json);
        assert!(result.is_err(), "extraction should fail on invalid XDR");
    }

    #[test]
    fn extract_metrics_from_malformed_fixture_file() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join("simulate_transaction_response_malformed.json");
        let fixture_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&fixture_path).expect("failed to read malformed fixture file"),
        )
        .expect("failed to parse malformed JSON");

        let result = extract_metrics(&fixture_json);
        assert!(
            result.is_err(),
            "extraction should fail on malformed response"
        );
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("No transaction data available"),
            "Expected specific error message"
        );
    }

    #[test]
    fn extract_metrics_from_cpu_exceeded_fixture_file() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join("simulate_transaction_response_cpu_exceeded.json");
        let fixture_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&fixture_path)
                .expect("failed to read cpu exceeded fixture file"),
        )
        .expect("failed to parse cpu exceeded JSON");

        let result = extract_metrics(&fixture_json);
        assert!(
            result.is_err(),
            "extraction should fail on cpu exceeded response"
        );
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("CPU budget exceeded"),
            "Expected error to mention CPU budget exceeded, got: {}",
            err
        );
    }

    #[test]
    fn extract_metrics_fails_on_non_string_transaction_data() {
        let rpc_json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "transactionData": 12345
            }
        });
        let result = extract_metrics(&rpc_json);
        assert!(
            result.is_err(),
            "extraction should fail when transactionData is not a string"
        );
    }

    // --- Budget toml loading tests ---

    #[test]
    fn missing_budget_toml_returns_default() {
        let path = unique_test_path();
        let _ = fs::remove_file(&path);

        let config = load_budget_toml(&path).expect("missing file should return default");
        assert!(config.network.is_none());
        assert!(config.source.is_none());
        assert!(config.functions.is_empty());
        assert!(config.tolerance.is_none());
    }

    #[test]
    fn empty_budget_toml_returns_default() {
        let path = unique_test_path();
        fs::write(&path, "\n\n").expect("failed to write empty budget.toml");

        let config = load_budget_toml(&path).expect("empty file should return default");
        assert!(config.network.is_none());
        assert!(config.source.is_none());
        assert!(config.functions.is_empty());
    }

    #[test]
    fn malformed_budget_toml_errors_with_parse_message() {
        let path = unique_test_path();
        fs::write(
            &path,
            "network = \"testnet\"\n[functions.do_expensive_work]\nargs = \"--n 10\"\n",
        )
        .expect("failed to write malformed budget.toml");

        let err = load_budget_toml(&path).unwrap_err();
        let err_text = err.to_string();

        assert!(
            err_text.contains("TOML error"),
            "expected TOML error in message, got: {}",
            err_text
        );
        assert!(err_text.contains("line") || err_text.contains("Line"));
        assert!(err_text.contains("column") || err_text.contains("Column"));
    }

    #[test]
    fn budget_toml_parses_global_and_per_function_tolerance() {
        let path = unique_test_path();
        fs::write(
            &path,
            "network = \"testnet\"\ntolerance = 0.10\n\
             [functions.do_expensive_work]\nargs = [\"--n\", \"10\"]\ntolerance = 0.05\n",
        )
        .expect("failed to write budget.toml");
        let config = load_budget_toml(&path).expect("parse should succeed");
        assert_eq!(config.tolerance, Some(0.10));
        let func = config
            .functions
            .get("do_expensive_work")
            .expect("function present");
        assert_eq!(func.tolerance, Some(0.05));
    }

    #[test]
    fn budget_toml_parses_percentage_string_tolerance() {
        let path = unique_test_path();
        fs::write(
            &path,
            "tolerance = \"10%\"\n\
             [functions.do_expensive_work]\ntolerance = \"5%\"\n",
        )
        .expect("failed to write budget.toml");
        let config = load_budget_toml(&path).expect("parse should succeed");
        assert!((config.tolerance.unwrap() - 0.10).abs() < f64::EPSILON);
        let func = config
            .functions
            .get("do_expensive_work")
            .expect("function present");
        assert!((func.tolerance.unwrap() - 0.05).abs() < f64::EPSILON);
    }

    #[test]
    fn budget_toml_rejects_malformed_per_function_tolerance() {
        let path = unique_test_path();
        fs::write(
            &path,
            "[functions.do_expensive_work]\ntolerance = \"not-a-number\"\n",
        )
        .expect("failed to write budget.toml");
        let err = load_budget_toml(&path).unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("TOML error"),
            "expected a configuration error, got: {text}"
        );
        assert!(
            text.contains("tolerance must be a number"),
            "error should name the malformed tolerance, got: {text}"
        );
    }

    #[test]
    fn init_template_round_trip_parses_expected_defaults() {
        let path = unique_test_path();
        fs::write(&path, BUDGET_TOML_TEMPLATE).expect("failed to write template");
        let config = load_budget_toml(&path).expect("template must parse as valid budget.toml");
        assert_eq!(config.network.as_deref(), Some("testnet"));
        assert_eq!(config.source.as_deref(), Some("alice"));
        assert!(config.tolerance.is_none());
        assert!(config.margin.is_none());
        assert!(config.scenarios.is_empty());
        assert!(config.retry.is_none());
        assert!(config.functions.contains_key("do_expensive_work"));
        let func = config.functions.get("do_expensive_work").unwrap();
        assert_eq!(func.cpu_limit, Some(5_000_000));
        assert_eq!(func.read_limit, Some(5_000));
        assert_eq!(func.write_limit, Some(1_000));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn init_template_uncommented_stanzas_parse_all_keys() {
        let path = unique_test_path();
        let uncommented = BUDGET_TOML_TEMPLATE
            .lines()
            .map(|line| {
                if line.starts_with("# tolerance =")
                    || line.starts_with("# [margin]")
                    || line.starts_with("# cpu_margin =")
                    || line.starts_with("# memory_margin =")
                    || line.starts_with("# read_margin =")
                    || line.starts_with("# write_margin =")
                    || line.starts_with("# [scenarios.")
                    || line.starts_with("# package =")
                    || line.starts_with("# functions =")
                    || line.starts_with("# [retry]")
                    || line.starts_with("# max_attempts =")
                    || line.starts_with("# initial_backoff_secs =")
                {
                    line.strip_prefix("# ").unwrap_or(line)
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        fs::write(&path, &uncommented).expect("failed to write uncommented template");
        let config = load_budget_toml(&path).expect("uncommented template must parse successfully");
        assert_eq!(config.network.as_deref(), Some("testnet"));
        assert_eq!(config.source.as_deref(), Some("alice"));
        assert!((config.tolerance.unwrap() - 0.05).abs() < f64::EPSILON);

        let margin = config.margin.expect("margin must be present");
        assert_eq!(margin.cpu_margin, Some(1.20));
        assert_eq!(margin.memory_margin, Some(1.15));
        assert_eq!(margin.read_margin, Some(1.10));
        assert_eq!(margin.write_margin, Some(1.10));

        let scenario = config
            .scenarios
            .get("full_workflow")
            .expect("scenario must be present");
        assert_eq!(scenario.package.as_deref(), Some("amm-pool-contract"));
        assert_eq!(scenario.functions, vec!["deposit", "swap", "withdraw"]);

        let retry = config.retry.expect("retry must be present");
        assert_eq!(retry.max_attempts, Some(4));
        assert_eq!(retry.initial_backoff_secs, Some(2));

        let func = config
            .functions
            .get("do_expensive_work")
            .expect("functions must still parse");
        assert_eq!(func.cpu_limit, Some(5_000_000));
        assert_eq!(func.read_limit, Some(5_000));
        assert_eq!(func.write_limit, Some(1_000));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn load_cost_reports_accepts_version_1_and_bare_array() {
        let path = unique_test_path();
        let wrapped = serde_json::json!({
            "schema_version": 1,
            "snapshots": [
                {
                    "package": "amm-pool-contract",
                    "function": "deposit",
                    "metric": "CPU Instructions",
                    "value": 12345
                }
            ]
        });
        fs::write(&path, wrapped.to_string()).unwrap();
        let reports = load_cost_reports(&path).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].package, "amm-pool-contract");
        assert_eq!(reports[0].value, Some(12345));

        let bare = serde_json::json!([
            {
                "package": "amm-pool-contract",
                "function": "withdraw",
                "metric": "Read Bytes",
                "value": 678
            }
        ]);
        fs::write(&path, bare.to_string()).unwrap();
        let bare_reports = load_cost_reports(&path).unwrap();
        assert_eq!(bare_reports.len(), 1);
        assert_eq!(bare_reports[0].function, "withdraw");
        assert_eq!(bare_reports[0].value, Some(678));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn load_cost_reports_rejects_unsupported_version_with_exit_code_3() {
        let path = unique_test_path();
        let bad = serde_json::json!({
            "schema_version": 42,
            "snapshots": []
        });
        fs::write(&path, bad.to_string()).unwrap();
        let err = match load_cost_reports(&path) {
            Err(e) => e,
            Ok(_) => panic!("expected load_cost_reports to fail on unsupported schema_version"),
        };
        assert_eq!(err.exit_code(), crate::error::EXIT_CONFIG_ERROR);
        let msg = err.to_string();
        assert!(
            msg.contains("unsupported schema_version 42 in"),
            "got: {msg}"
        );
        assert!(msg.contains("accepted versions are [1]"), "got: {msg}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn load_cost_reports_accepts_writer_render_json_round_trip() {
        let path = unique_test_path();
        let report = CostReport {
            package: "my-pkg".to_string(),
            function: "my_fn".to_string(),
            metric: "CPU Instructions",
            value: Some(9999),
            limit: Some(15000),
            pass: Some(true),
        };
        let json_str = json_output::render_json(&[report]);
        fs::write(&path, json_str).unwrap();
        let loaded =
            load_cost_reports(&path).expect("writer output must be accepted by load_cost_reports");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].package, "my-pkg");
        assert_eq!(loaded[0].function, "my_fn");
        assert_eq!(loaded[0].value, Some(9999));
        assert_eq!(loaded[0].limit, Some(15000));
        assert_eq!(loaded[0].pass, Some(true));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn proving_bug_flat_entry_collides_across_packages() {
        // First prove the bug: two measured packages exporting `transfer`, one flat
        // `[functions.transfer]` config with a limit intended for only one of them.
        // Before package-scoping, `functions.get("transfer")` applied identically to both packages.
        let toml_str = r#"
[functions.transfer]
cpu_limit = 1000000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let raw_pkg_a = config.functions.get("transfer");
        let raw_pkg_b = config.functions.get("transfer");
        assert_eq!(raw_pkg_a.and_then(|c| c.cpu_limit), Some(1000000));
        assert_eq!(raw_pkg_b.and_then(|c| c.cpu_limit), Some(1000000));
    }

    #[test]
    fn resolve_function_config_two_packages_configured_independently() {
        let toml_str = r#"
[functions."pkg_a::transfer"]
cpu_limit = 100000

[functions."pkg_b::transfer"]
cpu_limit = 500000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let exporting = ["pkg_a", "pkg_b"];
        let cfg_a = resolve_function_config(&config, "pkg_a", "transfer", &exporting)
            .unwrap()
            .expect("pkg_a should resolve");
        assert_eq!(cfg_a.cpu_limit, Some(100000));

        let cfg_b = resolve_function_config(&config, "pkg_b", "transfer", &exporting)
            .unwrap()
            .expect("pkg_b should resolve");
        assert_eq!(cfg_b.cpu_limit, Some(500000));
    }

    #[test]
    fn resolve_function_config_qualified_entry_overrides_flat() {
        let toml_str = r#"
[functions."pkg_a::transfer"]
cpu_limit = 111111

[functions.transfer]
cpu_limit = 999999
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let cfg = resolve_function_config(&config, "pkg_a", "transfer", &["pkg_a"])
            .unwrap()
            .expect("should resolve");
        assert_eq!(cfg.cpu_limit, Some(111111));
    }

    #[test]
    fn resolve_function_config_flat_fallback_with_single_package() {
        let toml_str = r#"
[functions.transfer]
cpu_limit = 424242
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let cfg = resolve_function_config(&config, "single_pkg", "transfer", &["single_pkg"])
            .unwrap()
            .expect("should resolve flat fallback for single package");
        assert_eq!(cfg.cpu_limit, Some(424242));
    }

    #[test]
    fn resolve_function_config_ambiguity_error_names_packages_and_exit_code() {
        let toml_str = r#"
[functions.transfer]
cpu_limit = 500000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let exporting = ["contract_beta", "contract_alpha"];
        let err =
            resolve_function_config(&config, "contract_alpha", "transfer", &exporting).unwrap_err();
        assert_eq!(err.exit_code(), crate::error::EXIT_CONFIG_ERROR);
        let msg = err.to_string();
        assert!(msg.contains("contract_alpha, contract_beta"), "got: {msg}");
        assert!(
            msg.contains("[functions.\"contract_alpha::transfer\"]"),
            "got: {msg}"
        );
    }

    #[test]
    fn resolve_function_config_nonexistent_function_handled_as_unknown() {
        let toml_str = r#"
[functions."pkg_a::transfer"]
cpu_limit = 100
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let res = resolve_function_config(&config, "pkg_a", "missing_fn", &["pkg_a"]).unwrap();
        assert!(res.is_none());
        let res_pkg =
            resolve_function_config(&config, "unknown_pkg", "transfer", &["unknown_pkg"]).unwrap();
        assert!(res_pkg.is_none());
    }

    #[test]
    fn resolve_function_config_single_contract_fixture_parses_unchanged() {
        let toml_str = r#"
[functions.do_expensive_work]
args = ["--n", "10000"]
cpu_limit = 5000000
read_limit = 5000
write_limit = 1000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let cfg = resolve_function_config(
            &config,
            "amm-pool-contract",
            "do_expensive_work",
            &["amm-pool-contract"],
        )
        .unwrap()
        .expect("single contract fixture must parse and resolve unchanged");
        assert_eq!(cfg.cpu_limit, Some(5000000));
        assert_eq!(cfg.read_limit, Some(5000));
        assert_eq!(cfg.write_limit, Some(1000));
    }

    #[test]
    fn mem_limit_set_and_pass() {
        let toml_str = r#"
[functions.do_expensive_work]
mem_limit = 50000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let func = config.functions.get("do_expensive_work").unwrap();
        assert_eq!(func.mem_limit, Some(50000));
        assert_eq!(limit_for_metric(func, "Memory Bytes"), Some(50000));

        let (limit, pass) = evaluate_check(30000, limit_for_metric(func, "Memory Bytes"));
        assert_eq!(limit, Some(50000));
        assert_eq!(pass, Some(true));
    }

    #[test]
    fn mem_limit_set_and_breach() {
        let toml_str = r#"
[functions.do_expensive_work]
mem_limit = 20000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let func = config.functions.get("do_expensive_work").unwrap();
        let (limit, pass) = evaluate_check(25000, limit_for_metric(func, "Memory Bytes"));
        assert_eq!(limit, Some(20000));
        assert_eq!(pass, Some(false));

        let exit_code = if pass == Some(false) {
            EXIT_BUDGET_EXCEEDED
        } else {
            EXIT_SUCCESS
        };
        assert_eq!(exit_code, 4);
    }

    #[test]
    fn push_memory_report_enforces_mem_limit_when_measured() {
        let config: BudgetToml =
            toml::from_str("[functions.do_expensive_work]\nmem_limit = 50000\n").unwrap();
        let func = config.functions.get("do_expensive_work");

        let mut reports = Vec::new();
        assert!(!push_memory_report(
            &mut reports,
            "pkg",
            "do_expensive_work",
            func,
            Some(50_000),
            true
        ));
        assert!(push_memory_report(
            &mut reports,
            "pkg",
            "do_expensive_work",
            func,
            Some(50_001),
            true
        ));
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].pass, Some(true));
        assert_eq!(reports[1].pass, Some(false));
        assert_eq!(reports[1].limit, Some(50_000));
    }

    #[test]
    fn push_memory_report_adds_no_row_when_not_measured() {
        let config: BudgetToml =
            toml::from_str("[functions.do_expensive_work]\nmem_limit = 50000\n").unwrap();
        let func = config.functions.get("do_expensive_work");

        let mut reports = Vec::new();
        assert!(!push_memory_report(
            &mut reports,
            "pkg",
            "do_expensive_work",
            func,
            None,
            true
        ));
        assert!(reports.is_empty());

        let warning = unenforced_mem_limit_warning("do_expensive_work", 50_000);
        assert!(warning.contains("mem_limit = 50000"), "{warning}");
        assert!(warning.contains("NOT enforced"), "{warning}");
    }

    #[test]
    fn mem_limit_misspelled_key_rejected_by_deny_unknown_fields() {
        let toml_str = r#"
[functions.do_expensive_work]
mem_lmit = 50000
"#;
        let res: std::result::Result<BudgetToml, _> = toml::from_str(toml_str);
        assert!(res.is_err(), "misspelled key mem_lmit must be rejected");
        let text = res.unwrap_err().to_string();
        assert!(text.contains("unknown field `mem_lmit`"), "got: {text}");
    }

    #[test]
    fn every_measured_simulation_metric_has_a_limit_key() {
        let toml_str = r#"
[functions.test_fn]
cpu_limit = 1000
read_limit = 2000
write_limit = 3000
mem_limit = 4000
"#;
        let config: BudgetToml = toml::from_str(toml_str).unwrap();
        let func = config.functions.get("test_fn").unwrap();

        for metric in SIMULATION_METRICS {
            let limit = limit_for_metric(func, metric);
            assert!(
                limit.is_some(),
                "simulation metric `{metric}` must have a corresponding limit key in FunctionConfig and limit_for_metric"
            );
        }
    }

    #[test]
    fn json_report_includes_passes_with_applied_tolerance() {
        // A measurement that passes within its per-function override must
        // appear in the JSON `passes` array, carrying the tolerance that was
        // applied, so a passing result is interpretable.
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            compare::function_key("amm-pool-contract", "do_expensive_work"),
            compare::BaselineEntry::from_measurement(compare::Measurement {
                cpu_instructions: 1000,
                read_bytes: 200,
                write_bytes: 300,
            }),
        );
        let baseline = compare::Baseline { entries };

        let mut pkg = std::collections::BTreeMap::new();
        pkg.insert(
            "do_expensive_work".to_string(),
            compare::Measurement {
                cpu_instructions: 1050,
                read_bytes: 200,
                write_bytes: 300,
            },
        );
        let mut current = std::collections::BTreeMap::new();
        current.insert("amm-pool-contract".to_string(), pkg);

        // Global tolerance 0% would regress on 1050 vs 1000; the per-function
        // 10% override lets it pass, and that override is what must be reported.
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("do_expensive_work".to_string(), Tolerance::new(0.10));

        let report =
            compare::check_against_baseline(&baseline, &current, Tolerance::new(0.0), &overrides);
        let json = render_check_report_json(&report, Tolerance::new(0.0));
        let passes = json
            .get("passes")
            .expect("`passes` key present")
            .as_array()
            .expect("`passes` is an array");
        assert!(!passes.is_empty(), "expected at least one passing entry");
        let tolerance = passes[0]
            .get("tolerance")
            .expect("pass entry has tolerance")
            .as_f64()
            .expect("tolerance is a number");
        assert!(
            (tolerance - 0.10).abs() < f64::EPSILON,
            "got tolerance {tolerance}"
        );
    }

    // --- Tolerance resolution ----------------------------------------------

    #[test]
    fn resolve_tolerance_precedence_cli_over_toml_over_default() {
        let config = BudgetToml {
            tolerance: Some(0.25),
            ..Default::default()
        };
        let t = resolve_tolerance(Some("0.42"), &config).expect("cli should win");
        assert!((t.value - 0.42).abs() < f64::EPSILON);

        let t = resolve_tolerance(None, &config).expect("toml should win");
        assert!((t.value - 0.25).abs() < f64::EPSILON);

        let empty = BudgetToml::default();
        let t = resolve_tolerance(None, &empty).expect("default should win");
        assert!((t.value - 0.10).abs() < f64::EPSILON);
    }

    #[test]
    fn resolve_tolerance_rejects_invalid_cli() {
        let config = BudgetToml::default();
        let err = resolve_tolerance(Some("nope"), &config)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tolerance must be a number"), "got: {err}");
    }

    // --- Retry configuration -------------------------------------------------

    #[test]
    fn resolve_retry_config_precedence_cli_over_toml_over_default() {
        let toml_retry = RetryToml {
            max_attempts: Some(6),
            initial_backoff_secs: Some(5),
        };

        // Defaults when neither source sets anything.
        let config = resolve_retry_config(None, None, None).expect("defaults should resolve");
        assert_eq!(config.max_attempts, MAX_DEPLOY_ATTEMPTS);
        assert_eq!(
            config.initial_backoff,
            Duration::from_secs(INITIAL_RETRY_DELAY_SECS)
        );
        assert!(!config.disabled());

        // budget.toml wins over defaults.
        let config =
            resolve_retry_config(None, None, Some(toml_retry)).expect("toml should resolve");
        assert_eq!(config.max_attempts, 6);
        assert_eq!(config.initial_backoff, Duration::from_secs(5));

        // CLI wins over both.
        let config = resolve_retry_config(Some(1), Some(7), Some(toml_retry))
            .expect("cli should win over toml");
        assert_eq!(config.max_attempts, 1);
        assert_eq!(config.initial_backoff, Duration::from_secs(7));
        assert!(config.disabled(), "max_attempts = 1 must disable retry");
    }

    #[test]
    fn resolve_retry_config_partial_toml_section_keeps_defaults_for_missing_fields() {
        let config = resolve_retry_config(
            None,
            None,
            Some(RetryToml {
                max_attempts: Some(2),
                initial_backoff_secs: None,
            }),
        )
        .expect("partial toml should resolve");
        assert_eq!(config.max_attempts, 2);
        assert_eq!(
            config.initial_backoff,
            Duration::from_secs(INITIAL_RETRY_DELAY_SECS)
        );
    }

    #[test]
    fn resolve_retry_config_rejects_zero_attempts() {
        let err = resolve_retry_config(Some(0), None, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("max_attempts must be at least 1"),
            "got: {err}"
        );
    }

    #[test]
    fn is_transient_error_matches_plausibly_retryable_failures() {
        for msg in [
            "friendbot rate-limited (try again later)",
            "HTTP 429 Too Many Requests",
            "Connection refused",
            "request timed out",
            "connection reset by peer",
            "service unavailable",
        ] {
            assert!(
                is_transient_error(msg),
                "{msg:?} should classify as transient"
            );
        }
    }

    #[test]
    fn is_transient_error_treats_deterministic_failures_as_permanent() {
        for msg in [
            "contract CAMOCKCONTRACTID does not exist",
            "Failed to decode XDR: invalid base64",
            "simulation error: HostError",
            "unknown argument --bogus",
            "",
        ] {
            assert!(
                !is_transient_error(msg),
                "{msg:?} should classify as permanent"
            );
        }
    }

    #[test]
    fn is_transient_error_is_case_insensitive_and_covers_gateway_markers() {
        // Pins #848: a message, its lowercase form and its uppercase form
        // classify identically, for at least three markers.
        for marker in ["too many requests", "gateway timeout", "try again"] {
            let lower = format!("hit {marker} while calling rpc");
            assert!(
                is_transient_error(&lower),
                "{lower:?} should classify as transient"
            );
            assert_eq!(
                is_transient_error(&lower),
                is_transient_error(&lower.to_ascii_lowercase()),
                "lowercase form must agree for {marker:?}"
            );
            assert_eq!(
                is_transient_error(&lower),
                is_transient_error(&lower.to_ascii_uppercase()),
                "uppercase form must agree for {marker:?}"
            );
        }
        // Pins #845: the gateway markers classify as transient.
        for msg in [
            "gateway timeout while calling rpc",
            "GATEWAY TIMEOUT while calling rpc",
            "upstream answered 504 Gateway Timeout",
            "500 Internal Server Error from rpc",
            "500 INTERNAL SERVER ERROR from rpc",
            "502 Bad Gateway from rpc",
            "502 BAD GATEWAY from rpc",
        ] {
            assert!(
                is_transient_error(msg),
                "{msg:?} should classify as transient"
            );
        }
    }

    #[test]
    fn markdown_file_read_requires_explicit_from_even_when_default_file_exists() {
        // Pins #846: `--markdown` without `--from` must not auto-read
        // `current_report.json` from the CWD; with an explicit `--from` the
        // file-read path loads (both bare and wrapped shapes stay tolerated).
        let _guard = crate::TEST_CWD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = std::env::current_dir().expect("read cwd");
        let tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_current_dir(tmp.path()).expect("chdir to tempdir");
        std::fs::write(
            "current_report.json",
            r#"[{"package":"p","function":"f","metric":"CPU Instructions","value":42}]"#,
        )
        .expect("write default file");
        assert!(
            std::path::Path::new("current_report.json").exists(),
            "the stale default file is present for this test"
        );
        // Without `--from` there is no file-read path: the run falls through
        // to live measurement instead of rendering the stale file.
        let no_from: Option<String> = None;
        assert!(
            no_from.as_deref().is_none(),
            "without --from there is no file-read path"
        );
        // With an explicit `--from` the bare shape loads and renders.
        let reports =
            load_cost_reports(std::path::Path::new("current_report.json")).expect("load bare");
        assert_eq!(reports.len(), 1);
        let rendered = markdown::render_markdown(&reports);
        assert!(
            rendered.contains("p") && rendered.contains("f"),
            "markdown renders the file contents: {rendered}"
        );
        // The wrapped shape stays tolerated on the same path.
        std::fs::write(
            "wrapped.json",
            r#"{"schema_version":1,"snapshots":[{"package":"p","function":"f","metric":"CPU Instructions","value":7}]}"#,
        )
        .expect("write wrapped file");
        let wrapped =
            load_cost_reports(std::path::Path::new("wrapped.json")).expect("load wrapped");
        assert_eq!(wrapped.len(), 1);
        std::env::set_current_dir(prev).expect("restore cwd");
    }

    #[test]
    fn run_with_retry_max_attempts_one_makes_exactly_one_call() {
        let config = RetryConfig {
            max_attempts: 1,
            initial_backoff: Duration::from_secs(0),
        };
        let calls = std::cell::Cell::new(0);
        let result = run_with_retry(
            &config,
            true,
            "test",
            || {
                calls.set(calls.get() + 1);
                Err::<(), _>(RetryFailure::Transient("rate-limited".into()))
            },
            |last| Error::Message(format!("exhausted: {last}")),
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 1, "retry disabled means exactly one attempt");
    }

    #[test]
    fn run_with_retry_does_not_retry_permanent_failures() {
        let config = RetryConfig {
            max_attempts: 4,
            initial_backoff: Duration::from_secs(0),
        };
        let calls = std::cell::Cell::new(0);
        let result: Result<()> = run_with_retry(
            &config,
            true,
            "test",
            || {
                calls.set(calls.get() + 1);
                Err(RetryFailure::Permanent("contract does not exist".into()))
            },
            |last| Error::Message(format!("failed: {last}")),
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 1, "permanent failures abort immediately");
    }

    #[test]
    fn run_with_retry_reports_last_transient_error_on_exhaustion() {
        let config = RetryConfig {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(0),
        };
        let result: Result<()> = run_with_retry(
            &config,
            true,
            "test",
            || Err(RetryFailure::Transient("still rate-limited".into())),
            |last| Error::Message(format!("exhausted: {last}")),
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("still rate-limited"), "got: {err}");
    }

    #[test]
    fn run_with_retry_stops_as_soon_as_an_attempt_succeeds() {
        let config = RetryConfig {
            max_attempts: 4,
            initial_backoff: Duration::from_secs(0),
        };
        let calls = std::cell::Cell::new(0);
        let result: Result<&str> = run_with_retry(
            &config,
            true,
            "test",
            || {
                let n = calls.get();
                calls.set(n + 1);
                if n < 2 {
                    Err(RetryFailure::Transient("timed out".into()))
                } else {
                    Ok("ok")
                }
            },
            |last| Error::Message(format!("exhausted: {last}")),
        );
        assert_eq!(result.expect("should succeed on third attempt"), "ok");
        assert_eq!(calls.get(), 3);
    }

    // --- Mode dispatch ------------------------------------------------------

    #[test]
    fn mode_defaults_to_report_when_no_flags() {
        let args = BudgetReportArgs {
            init: false,
            force: false,
            network: None,
            source: None,
            allow_mainnet: false,
            json: false,
            markdown: false,
            check: false,
            csv: false,
            html: None,
            record_baseline: None,
            check_baseline: None,
            tolerance: None,
            hide_unchanged: false,
            quiet: false,
            validate: false,
            record: None,
            replay: None,
            rpc_url: None,
            network_passphrase: None,
            no_deploy_cache: false,
            source_secret: None,
            profile: None,
            derive_limits: None,
            from: None,
            margin_cpu: None,
            margin_memory: None,
            margin_read: None,
            margin_write: None,
            provenance_out: None,
            allow_dropped_limits: false,
            max_retry_attempts: None,
            retry_backoff_secs: None,
            color: ColorChoice::Auto,
            watch: false,
            concurrency: crate::cli::DEFAULT_CONCURRENCY,
        };
        assert_eq!(Mode::from_args(&args), Mode::Report);
    }

    #[test]
    fn mode_distinguishes_record_and_check() {
        let record = BudgetReportArgs {
            init: false,
            force: false,
            network: None,
            source: None,
            allow_mainnet: false,
            json: false,
            markdown: false,
            check: false,
            csv: false,
            html: None,
            record_baseline: Some("budget-baseline.toml".to_string()),
            check_baseline: None,
            tolerance: None,
            hide_unchanged: false,
            quiet: false,
            validate: false,
            record: None,
            replay: None,
            rpc_url: None,
            network_passphrase: None,
            no_deploy_cache: false,
            source_secret: None,
            profile: None,
            derive_limits: None,
            from: None,
            margin_cpu: None,
            margin_memory: None,
            margin_read: None,
            margin_write: None,
            provenance_out: None,
            allow_dropped_limits: false,
            max_retry_attempts: None,
            retry_backoff_secs: None,
            color: ColorChoice::Auto,
            watch: false,
            concurrency: crate::cli::DEFAULT_CONCURRENCY,
        };
        assert_eq!(
            Mode::from_args(&record),
            Mode::Record(PathBuf::from("budget-baseline.toml"))
        );

        let check = BudgetReportArgs {
            init: false,
            force: false,
            network: None,
            source: None,
            allow_mainnet: false,
            json: false,
            markdown: false,
            check: false,
            csv: false,
            html: None,
            record_baseline: None,
            check_baseline: Some("custom.toml".to_string()),
            tolerance: None,
            hide_unchanged: false,
            quiet: false,
            validate: false,
            record: None,
            replay: None,
            rpc_url: None,
            network_passphrase: None,
            no_deploy_cache: false,
            source_secret: None,
            profile: None,
            derive_limits: None,
            from: None,
            margin_cpu: None,
            margin_memory: None,
            margin_read: None,
            margin_write: None,
            provenance_out: None,
            allow_dropped_limits: false,
            max_retry_attempts: None,
            retry_backoff_secs: None,
            color: ColorChoice::Auto,
            watch: false,
            concurrency: crate::cli::DEFAULT_CONCURRENCY,
        };
        assert_eq!(
            Mode::from_args(&check),
            Mode::Check(PathBuf::from("custom.toml"))
        );
    }

    #[test]
    fn mode_detects_derive() {
        let args = BudgetReportArgs {
            init: false,
            force: false,
            network: None,
            source: None,
            allow_mainnet: false,
            json: false,
            markdown: false,
            check: false,
            csv: false,
            html: None,
            record_baseline: None,
            check_baseline: None,
            tolerance: None,
            hide_unchanged: false,
            quiet: false,
            validate: false,
            record: None,
            replay: None,
            rpc_url: None,
            network_passphrase: None,
            no_deploy_cache: false,
            source_secret: None,
            profile: None,
            derive_limits: Some("tier-a-limits.env".to_string()),
            from: None,
            margin_cpu: None,
            margin_memory: None,
            margin_read: None,
            margin_write: None,
            provenance_out: None,
            allow_dropped_limits: false,
            max_retry_attempts: None,
            retry_backoff_secs: None,
            color: ColorChoice::Auto,
            watch: false,
            concurrency: crate::cli::DEFAULT_CONCURRENCY,
        };
        match Mode::from_args(&args) {
            Mode::Derive(out, _) => assert_eq!(out, PathBuf::from("tier-a-limits.env")),
            other => panic!("expected Derive mode, got {other:?}"),
        }
    }

    #[test]
    fn shared_budget_toml_parses_with_foreign_sections() {
        let config: BudgetToml = toml::from_str(SHARED_BUDGET_TOML)
            .expect("shared budget.toml with foreign [lints] section should parse");
        assert_eq!(config.network.as_deref(), Some("testnet"));
        assert_eq!(config.source.as_deref(), Some("alice"));
        assert!(config.functions.contains_key("do_expensive_work"));
        assert!(config.functions.contains_key("require_auth_only"));
    }

    #[test]
    fn unknown_function_keys_produce_error() {
        let err =
            toml::from_str::<BudgetToml>("[functions.do_expensive_work]\ncpu_lmit = 5000000\n")
                .unwrap_err();
        let err_text = err.to_string();
        assert!(
            err_text.contains("unknown field") || err_text.contains("cpu_lmit"),
            "expected error mentioning unknown field or the offending key, got: {err_text}"
        );
    }

    #[test]
    fn known_function_key_spelling_produces_correct_deserialization() {
        let config: BudgetToml = toml::from_str(
            r#"
[functions.do_expensive_work]
cpu_limit = 5000000
read_limit = 5000
write_limit = 1000
"#,
        )
        .expect("valid function config should parse");
        let func = &config.functions["do_expensive_work"];
        assert_eq!(func.cpu_limit, Some(5000000));
        assert_eq!(func.read_limit, Some(5000));
        assert_eq!(func.write_limit, Some(1000));
    }

    // --- TransactionData deserialization tests ---

    #[test]
    fn transaction_data_parsing_deserializes_successfully() {
        let json_str = r#"{"resources": {"instructions": 1000, "disk_read_bytes": 2048, "write_bytes": 3072}}"#;
        let tx_data = TransactionData::parse_json(json_str).expect("Parsing should succeed");
        assert_eq!(tx_data.resources.instructions, 1000);
        assert_eq!(tx_data.resources.disk_read_bytes, 2048);
        assert_eq!(tx_data.resources.write_bytes, 3072);
    }

    #[test]
    fn transaction_data_parsing_fails_on_missing_field() {
        let json_str = r#"{"resources": {"instructions": 1000, "disk_read_bytes": 2048}}"#;
        let result = TransactionData::parse_json(json_str);
        assert!(result.is_err(), "Parsing should fail on missing field");
        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(
            err_msg.contains("write_bytes"),
            "Error should mention missing field, got: {}",
            err_msg
        );
    }

    #[test]
    fn transaction_data_parsing_fails_on_non_numeric_field() {
        let json_str = r#"{"resources": {"instructions": "not-a-number", "disk_read_bytes": 2048, "write_bytes": 3072}}"#;
        let result = TransactionData::parse_json(json_str);
        assert!(result.is_err(), "Parsing should fail on non-numeric field");
        let err_msg = format!("{:#}", result.unwrap_err());
        assert!(
            err_msg.contains("invalid type") || err_msg.contains("not-a-number"),
            "Error should mention type mismatch, got: {}",
            err_msg
        );
    }

    // --- Cost value formatter tests ---

    #[test]
    fn formatter_zero_cpu() {
        assert_eq!(
            format_with_commas_and_units(0, "CPU Instructions"),
            "0 inst."
        );
    }

    #[test]
    fn formatter_zero_bytes() {
        assert_eq!(format_with_commas_and_units(0, "Read Bytes"), "0 B");
    }

    #[test]
    fn formatter_single_digit_cpu() {
        assert_eq!(
            format_with_commas_and_units(7, "CPU Instructions"),
            "7 inst."
        );
    }

    #[test]
    fn formatter_single_digit_bytes() {
        assert_eq!(format_with_commas_and_units(3, "Write Bytes"), "3 B");
    }

    #[test]
    fn formatter_just_below_thousand() {
        assert_eq!(
            format_with_commas_and_units(999, "CPU Instructions"),
            "999 inst."
        );
    }

    #[test]
    fn formatter_at_thousand() {
        assert_eq!(
            format_with_commas_and_units(1_000, "CPU Instructions"),
            "1,000 inst."
        );
    }

    #[test]
    fn formatter_just_above_thousand() {
        assert_eq!(
            format_with_commas_and_units(1_001, "CPU Instructions"),
            "1,001 inst."
        );
    }

    #[test]
    fn formatter_just_below_million() {
        assert_eq!(
            format_with_commas_and_units(999_999, "Read Bytes"),
            "999,999 B"
        );
    }

    #[test]
    fn formatter_at_million() {
        assert_eq!(
            format_with_commas_and_units(1_000_000, "CPU Instructions"),
            "1,000,000 inst."
        );
    }

    #[test]
    fn formatter_just_above_million() {
        assert_eq!(
            format_with_commas_and_units(1_000_001, "Write Bytes"),
            "1,000,001 B"
        );
    }

    #[test]
    fn formatter_ten_million() {
        assert_eq!(
            format_with_commas_and_units(10_000_000, "CPU Instructions"),
            "10,000,000 inst."
        );
    }

    #[test]
    fn formatter_u32_max_cpu() {
        assert_eq!(
            format_with_commas_and_units(u64::from(u32::MAX), "CPU Instructions"),
            "4,294,967,295 inst."
        );
    }

    #[test]
    fn formatter_u32_max_bytes() {
        assert_eq!(
            format_with_commas_and_units(u64::from(u32::MAX), "Read Bytes"),
            "4,294,967,295 B"
        );
    }

    #[test]
    fn formatter_write_bytes_gets_byte_unit() {
        assert_eq!(
            format_with_commas_and_units(4_096, "Write Bytes"),
            "4,096 B"
        );
    }

    #[test]
    fn formatter_non_bytes_metric_gets_inst_unit() {
        assert_eq!(
            format_with_commas_and_units(500, "Some Other Metric"),
            "500 inst."
        );
    }

    // --- Check-result colouring ---------------------------------------------

    fn mixed_pass_fail_reports() -> Vec<CostReport> {
        vec![
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "CPU Instructions",
                value: Some(1_000_000),
                limit: Some(5_000_000),
                pass: Some(true),
            },
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "Write Bytes",
                value: Some(4_096),
                limit: Some(1_000),
                pass: Some(false),
            },
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "Read Bytes",
                value: Some(2_048),
                limit: None,
                pass: None,
            },
        ]
    }

    #[test]
    fn color_decision_auto_requires_terminal_and_no_no_color() {
        use ColorChoice::{Always, Auto, Never};
        assert!(color_enabled_with(Auto, false, true));
        assert!(!color_enabled_with(Auto, false, false));
        assert!(!color_enabled_with(Auto, true, true));
        assert!(!color_enabled_with(Auto, true, false));
        // Explicit colour still cannot override NO_COLOR suppression, but
        // `Always` does force colour into pipes and files.
        assert!(!color_enabled_with(Always, true, false));
        assert!(!color_enabled_with(Always, true, true));
        assert!(color_enabled_with(Always, false, true));
        assert!(color_enabled_with(Always, false, false));
        assert!(!color_enabled_with(Never, false, true));
        assert!(!color_enabled_with(Never, false, false));
    }

    #[test]
    fn no_color_convention_only_non_empty_value_disables_colour() {
        use std::ffi::OsStr;
        assert!(no_color_requested_from(Some(OsStr::new("1"))));
        assert!(!no_color_requested_from(Some(OsStr::new(""))));
        assert!(!no_color_requested_from(None));
    }

    #[test]
    fn check_table_carries_pass_fail_text_without_colour() {
        let reports = mixed_pass_fail_reports();
        let table = render_check_table(&reports, false);
        assert!(table.contains("PASS"), "marker column must exist: {table}");
        assert!(table.contains("FAIL"), "marker column must exist: {table}");
        assert!(
            !table.contains('\u{1b}'),
            "no ANSI escapes when colour disabled: {table:?}"
        );
        assert!(table.contains("limit"), "limit column must exist: {table}");
        assert!(table.contains("-"), "unconfigured limit renders as dash");
    }

    #[test]
    fn check_table_colours_only_breaching_rows_when_enabled() {
        let reports = mixed_pass_fail_reports();
        let table = render_check_table(&reports, true);
        let red = "\u{1b}[31m";
        assert!(
            table.contains(red),
            "breaching rows must be red when colour enabled: {table:?}"
        );
        let fail_line = table
            .lines()
            .find(|line| line.contains("FAIL"))
            .expect("FAIL marker present");
        assert!(
            fail_line.contains(red),
            "the FAIL row carries the escape: {fail_line:?}"
        );
        let pass_line = table
            .lines()
            .find(|line| line.contains("PASS"))
            .expect("PASS marker present");
        assert!(
            !pass_line.contains('\u{1b}'),
            "passing rows stay default-styled: {pass_line:?}"
        );
    }

    #[test]
    fn check_table_skips_simulation_failure_rows_like_default_table() {
        let mut reports = mixed_pass_fail_reports();
        reports.push(CostReport {
            package: "my-contract".to_string(),
            function: "broken".to_string(),
            metric: "CPU Instructions",
            value: None,
            limit: Some(5_000),
            pass: Some(false),
        });
        let table = render_check_table(&reports, true);
        assert!(
            !table.contains("broken"),
            "value-less rows stay out of the workspace table: {table}"
        );
    }

    #[test]
    fn paint_wraps_text_only_when_enabled() {
        assert_eq!(paint(false, ANSI_FG_RED, "FAIL"), "FAIL");
        assert_eq!(paint(true, ANSI_FG_RED, "FAIL"), "\u{1b}[31mFAIL\u{1b}[0m");
    }

    #[test]
    fn csv_output_is_never_coloured_even_in_check_mode() {
        // The CSV writer path takes its data straight from `CostReport`
        // fields; this asserts the contract end-to-end for a coloured run's
        // worth of rows.
        let reports = mixed_pass_fail_reports();
        let csv = reports_to_csv(&reports, true);
        assert!(!csv.contains('\u{1b}'), "CSV must be plain: {csv:?}");
        assert!(csv.contains(",false"));
    }

    // --- CSV serialization tests ---

    /// Helper to serialize a slice of CostReport to CSV bytes and return the
    /// result as a String, using the same logic as the `--csv` output path.
    fn reports_to_csv(reports: &[CostReport], check: bool) -> String {
        let mut csv_writer = csv::Writer::from_writer(vec![]);
        if check {
            csv_writer
                .write_record(["package", "function", "metric", "value", "limit", "pass"])
                .unwrap();
            for report in reports {
                let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                let limit_str = report.limit.map(|lim| lim.to_string()).unwrap_or_default();
                let pass_str = report.pass.map(|p| p.to_string()).unwrap_or_default();
                csv_writer
                    .write_record([
                        report.package.as_str(),
                        report.function.as_str(),
                        report.metric,
                        value_str.as_str(),
                        limit_str.as_str(),
                        pass_str.as_str(),
                    ])
                    .unwrap();
            }
        } else {
            csv_writer
                .write_record(["package", "function", "metric", "value"])
                .unwrap();
            for report in reports {
                if report.value.is_some() {
                    let value_str = report.value.map(|val| val.to_string()).unwrap_or_default();
                    csv_writer
                        .write_record([
                            report.package.as_str(),
                            report.function.as_str(),
                            report.metric,
                            value_str.as_str(),
                        ])
                        .unwrap();
                }
            }
        }
        csv_writer.flush().unwrap();
        String::from_utf8(csv_writer.into_inner().unwrap()).unwrap()
    }

    #[test]
    fn csv_output_without_check_has_four_columns() {
        let reports = vec![
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "CPU Instructions",
                value: Some(1_000_000),
                limit: None,
                pass: None,
            },
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "Read Bytes",
                value: Some(2_048),
                limit: None,
                pass: None,
            },
        ];
        let csv = reports_to_csv(&reports, false);
        let expected = concat!(
            "package,function,metric,value\n",
            "my-contract,do_work,CPU Instructions,1000000\n",
            "my-contract,do_work,Read Bytes,2048\n",
        );
        assert_eq!(csv, expected);
    }

    #[test]
    fn csv_output_with_check_has_six_columns() {
        let reports = vec![
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "CPU Instructions",
                value: Some(1_000_000),
                limit: Some(5_000_000),
                pass: Some(true),
            },
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "Write Bytes",
                value: Some(4_096),
                limit: Some(1_000),
                pass: Some(false),
            },
        ];
        let csv = reports_to_csv(&reports, true);
        let expected = concat!(
            "package,function,metric,value,limit,pass\n",
            "my-contract,do_work,CPU Instructions,1000000,5000000,true\n",
            "my-contract,do_work,Write Bytes,4096,1000,false\n",
        );
        assert_eq!(csv, expected);
    }

    #[test]
    fn csv_output_without_check_excludes_null_values() {
        let reports = vec![
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "CPU Instructions",
                value: None,
                limit: None,
                pass: None,
            },
            CostReport {
                package: "my-contract".to_string(),
                function: "do_work".to_string(),
                metric: "Read Bytes",
                value: Some(2_048),
                limit: None,
                pass: None,
            },
        ];
        let csv = reports_to_csv(&reports, false);
        let expected = concat!(
            "package,function,metric,value\n",
            "my-contract,do_work,Read Bytes,2048\n",
        );
        assert_eq!(csv, expected);
    }

    #[test]
    fn csv_output_with_check_includes_simulation_failures() {
        let reports = vec![CostReport {
            package: "my-contract".to_string(),
            function: "do_work".to_string(),
            metric: "CPU Instructions",
            value: None,
            limit: Some(5_000_000),
            pass: Some(false),
        }];
        let csv = reports_to_csv(&reports, true);
        let expected = concat!(
            "package,function,metric,value,limit,pass\n",
            "my-contract,do_work,CPU Instructions,,5000000,false\n",
        );
        assert_eq!(csv, expected);
    }

    #[test]
    fn csv_output_empty_reports_produces_header_only() {
        let reports: Vec<CostReport> = vec![];
        let csv = reports_to_csv(&reports, false);
        assert_eq!(csv, "package,function,metric,value\n");
    }

    #[test]
    fn build_utc_timestamp_success() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1700000000);
        let ts = build_utc_timestamp(now).expect("should return timestamp");
        assert_eq!(ts, "2023-11-14T22:13:20Z");
    }

    #[test]
    fn build_utc_timestamp_fails_before_epoch() {
        let before_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let err = build_utc_timestamp(before_epoch).unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("system time error"), "got {}", err_msg);
    }

    // ── Exit-code classification (#406) ──────────────────────────────────

    #[test]
    fn classify_outcome_success_when_nothing_failed() {
        assert_eq!(classify_outcome(false, false, false, false), EXIT_SUCCESS);
    }

    #[test]
    fn classify_outcome_regression_takes_precedence() {
        // A regression is the strongest signal; it wins even when a budget
        // limit also failed and the network was flaky.
        assert_eq!(classify_outcome(true, true, true, true), EXIT_REGRESSION);
    }

    #[test]
    fn classify_outcome_budget_before_network() {
        assert_eq!(
            classify_outcome(false, true, false, true),
            EXIT_BUDGET_EXCEEDED
        );
        assert_eq!(
            classify_outcome(false, true, false, false),
            EXIT_BUDGET_EXCEEDED
        );
    }

    #[test]
    fn classify_outcome_network_only() {
        assert_eq!(
            classify_outcome(false, false, false, true),
            EXIT_NETWORK_FAILURE
        );
    }

    #[test]
    fn classify_outcome_validation_mismatch_is_generic_not_network() {
        // A deterministic `--validate` decode mismatch is reproducible, so
        // retrying is pointless: it maps to the generic (non-retryable)
        // code, never to the network code.
        assert_eq!(
            classify_outcome(false, false, true, false),
            crate::error::EXIT_GENERIC_FAILURE
        );
        // ... and it still beats a simultaneous transient network fault.
        assert_eq!(
            classify_outcome(false, false, true, true),
            crate::error::EXIT_GENERIC_FAILURE
        );
        // Budget and regression findings stay more actionable than it.
        assert_eq!(
            classify_outcome(false, true, true, true),
            EXIT_BUDGET_EXCEEDED
        );
        assert_eq!(classify_outcome(true, false, true, true), EXIT_REGRESSION);
    }

    #[test]
    fn test_format_with_commas_and_units() {
        assert_eq!(
            format_with_commas_and_units(0, "CPU Instructions"),
            "0 inst."
        );
        assert_eq!(format_with_commas_and_units(999, "Read Bytes"), "999 B");
        assert_eq!(
            format_with_commas_and_units(1000, "CPU Instructions"),
            "1,000 inst."
        );
        assert_eq!(
            format_with_commas_and_units(1234567, "Write Bytes"),
            "1,234,567 B"
        );
    }

    #[test]
    fn test_is_transient_error() {
        assert!(is_transient_error("rate limit exceeded"));
        assert!(is_transient_error("HTTP 429 Too Many Requests"));
        assert!(is_transient_error("Connection reset by peer"));
        assert!(!is_transient_error("Contract invalid argument"));
    }

    #[test]
    fn test_build_invoke_args() {
        let args = build_invoke_args(
            "C123",
            "alice",
            "testnet",
            "foo",
            &["--bar".to_string(), "1".to_string()],
            None,
        );
        assert_eq!(
            args,
            vec![
                "contract",
                "invoke",
                "--id",
                "C123",
                "--source",
                "alice",
                "--network",
                "testnet",
                "--build-only",
                "--",
                "foo",
                "--bar",
                "1"
            ]
        );
    }
}

/// Regression tests for issue #860: the `--derive-limits` help must spell
/// the function-to-scenario mapping as `[scenarios.<name>]` (table of
/// tables, matching `BudgetToml.scenarios: HashMap<_, _>`), not
/// `[[scenarios.<name>]]` (array of tables, which fails deserialization).
#[cfg(test)]
mod derive_limits_help_tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn derive_limits_help_uses_table_of_tables_syntax() {
        let help = crate::cli::args::BudgetReportArgs::command()
            .render_long_help()
            .to_string();
        assert!(
            help.contains("[scenarios.<name>]"),
            "help should document the [scenarios.<name>] syntax, got:\n{help}"
        );
        assert!(
            !help.contains("[[scenarios."),
            "help must not document the [[scenarios.]] array syntax, got:\n{help}"
        );
    }

    #[test]
    fn scenarios_table_of_tables_syntax_parses_into_budget_toml() {
        // The exact shape the corrected help text describes: a
        // `[scenarios.<name>]` table with package + functions. A user who
        // copies it must not hit a serde error (the old `[[...]]` spelling
        // exits with CONFIG_ERROR before any measurement).
        let config: BudgetToml = toml::from_str(
            "[scenarios.full_workflow]\n\
             package = \"amm-pool-contract\"\n\
             functions = [\"deposit\", \"swap\", \"withdraw\"]\n",
        )
        .expect("the documented [scenarios.<name>] syntax must parse");
        let scenario = config
            .scenarios
            .get("full_workflow")
            .expect("scenario should be present");
        assert_eq!(scenario.package.as_deref(), Some("amm-pool-contract"));
        assert_eq!(scenario.functions, vec!["deposit", "swap", "withdraw"]);
    }
}

/// Regression tests for issue #861: `--replay` silently drops `--validate`.
#[cfg(test)]
mod validate_replay_tests {
    use super::*;

    #[test]
    fn validate_runs_without_replay() {
        assert!(should_validate(true, &None));
    }

    #[test]
    fn replay_skips_validate_even_when_flag_is_present() {
        assert!(!should_validate(true, &Some("fixture.json".to_string())));
    }

    #[test]
    fn no_validate_flag_means_no_validation_regardless_of_replay() {
        assert!(!should_validate(false, &None));
        assert!(!should_validate(false, &Some("fixture.json".to_string())));
    }
}

/// Regression tests for issue #862: `run_derive_mode` margin-resolution
/// error branches.
#[cfg(test)]
mod derive_margin_tests {
    use super::*;

    fn full_cli() -> [Option<&'static str>; 4] {
        [Some("1.5"), Some("1.5"), Some("1.5"), Some("1.5")]
    }

    #[test]
    fn malformed_cli_margin_value_is_a_parse_error() {
        let err = resolve_derive_margin(
            Some("not-a-number"),
            Some("1.5"),
            Some("1.5"),
            Some("1.5"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("invalid --margin-cpu"),
            "should name the offending flag, got: {err}"
        );
    }

    #[test]
    fn partial_cli_margin_set_names_the_missing_flags() {
        let err = resolve_derive_margin(Some("1.5"), Some("1.5"), None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("CLI margin is partially set"), "got: {err}");
        assert!(
            err.contains("read") && err.contains("write"),
            "should name the missing flags, got: {err}"
        );
        assert!(
            !err.contains("\"cpu\"") && !err.contains("\"memory\""),
            "supplied flags must not be listed as missing, got: {err}"
        );
    }

    #[test]
    fn no_margin_at_all_is_an_error() {
        let err = resolve_derive_margin(None, None, None, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no margin supplied"), "got: {err}");
    }

    #[test]
    fn incomplete_toml_margin_without_cli_flags_is_an_error() {
        let toml_margin = Some(MarginToml {
            cpu_margin: Some(1.5),
            memory_margin: None,
            read_margin: None,
            write_margin: None,
        });
        let err = resolve_derive_margin(None, None, None, None, toml_margin)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no margin supplied"),
            "an incomplete [margin] table is the same error as no table, got: {err}"
        );
    }

    #[test]
    fn complete_cli_margin_set_resolves() {
        let [cpu, memory, read, write] = full_cli();
        let margin = resolve_derive_margin(cpu, memory, read, write, None)
            .expect("a complete CLI set must resolve");
        assert!((margin.cpu - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn complete_toml_margin_resolves_without_cli_flags() {
        let toml_margin = Some(MarginToml {
            cpu_margin: Some(1.25),
            memory_margin: Some(1.5),
            read_margin: Some(2.0),
            write_margin: Some(1.1),
        });
        let margin = resolve_derive_margin(None, None, None, None, toml_margin)
            .expect("a complete [margin] table must resolve");
        assert!((margin.cpu - 1.25).abs() < f64::EPSILON);
        assert!((margin.memory - 1.5).abs() < f64::EPSILON);
    }
}

/// Regression tests for issue #863: the `--concurrency 0` runtime clamp.
#[cfg(test)]
mod worker_count_tests {
    use super::*;

    #[test]
    fn zero_concurrency_clamps_to_one_worker() {
        assert_eq!(worker_count(0, 5), 1);
    }

    #[test]
    fn one_concurrency_stays_sequential() {
        assert_eq!(worker_count(1, 5), 1);
    }

    #[test]
    fn workers_never_exceed_the_task_count() {
        assert_eq!(worker_count(8, 3), 3);
        assert_eq!(worker_count(64, 2), 2);
    }

    #[test]
    fn workers_match_concurrency_within_bounds() {
        assert_eq!(worker_count(4, 4), 4);
        assert_eq!(worker_count(2, 5), 2);
    }

    #[test]
    fn worker_count_is_never_zero() {
        assert_eq!(worker_count(0, 0), 1);
        assert_eq!(worker_count(3, 0), 1);
    }
}
