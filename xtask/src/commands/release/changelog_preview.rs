use std::{
    collections::{BTreeMap, HashMap, btree_map::Entry},
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use serde::Deserialize;

use crate::{changelog::Changelog, pr_changelog::PrChangelog};

// ---------------------------------------------------------------------------
// Baseline helpers

/// Coarse date + exact Unix timestamp derived from a git ref.
struct Baseline {
    /// `YYYY-MM-DD` used for the GitHub `merged:>=` search qualifier.
    date: String,
    /// Exact committer Unix timestamp — used for client-side filtering so
    /// PRs merged on the same calendar day as the ref are not dropped.
    unix: i64,
}

/// Derive a `Baseline` from `git_ref` by running `git log` once.
fn ref_to_baseline(workspace: &Path, git_ref: &str) -> Result<Baseline> {
    // Request both the short date and the Unix timestamp in one invocation.
    let output = Command::new("git")
        .args(["log", "-1", "--format=%cs%n%ct", git_ref])
        .current_dir(workspace)
        .output()
        .context("Failed to run `git log`")?;

    if !output.status.success() {
        bail!(
            "`git log` failed for ref '{git_ref}': {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();

    let date = lines
        .next()
        .filter(|s| !s.trim().is_empty())
        .context("No date in `git log` output")?
        .trim()
        .to_string();

    let unix = lines
        .next()
        .context("No Unix timestamp in `git log` output")?
        .trim()
        .parse::<i64>()
        .context("Could not parse Unix timestamp from `git log`")?;

    Ok(Baseline { date, unix })
}

use crate::UPSTREAM_REPO;

/// Arguments for the `release changelog-preview` subcommand.
#[derive(Debug, Args)]
pub struct ChangelogPreviewArgs {
    /// Git ref (tag, branch, commit) to use as the baseline.
    ///
    /// Only PRs merged after this ref are included.
    /// Defaults to the most recently reachable tag.
    #[arg(long)]
    pub since: Option<String>,

    /// Only include PRs merged into this base branch (GitHub `base:` qualifier).
    ///
    /// Backport PRs are merged into a release branch (e.g. `esp-hal-1.1.x`),
    /// while regular development lands on `main`. Without this filter the harvest
    /// would pull entries from every branch, so backport changelogs would leak
    /// into the next `main` release and all `main` PRs would leak into a patch
    /// release. Pass `--base esp-hal-1.1.x` when previewing a backport release.
    #[arg(long, default_value = "main")]
    pub base: String,
}

/// Migration guide entries: `(area, pr_number, guide_text)`.
pub(crate) type MigrationEntries = BTreeMap<String, Vec<(Option<String>, u64, String)>>;

/// PR changelog and migration guide entries, keyed by crate name.
#[derive(Default)]
pub(crate) struct Harvest {
    /// Each crate's `CHANGELOG.md` with the PR entries added to `Unreleased`.
    pub changelogs: BTreeMap<String, Changelog>,
    pub migrations: MigrationEntries,
    /// Number of changelog entries added per crate.
    pub entry_counts: BTreeMap<String, usize>,
}

/// Which crates [`collect_changelogs`] collects entries for.
pub(crate) enum Scope<'a> {
    /// Every crate. A `CHANGELOG.md` that cannot be parsed is skipped with a warning.
    Preview,
    /// Only these crates. Each may have a cutoff (Unix seconds, the crate's last
    /// release): it only takes entries from PRs merged after it. Every error is fatal.
    Release(&'a HashMap<String, Option<i64>>),
}

/// Collect PR changelog entries merged since `since_ref` into per-crate changelogs.
///
/// `base` restricts the harvest to PRs merged into that branch (see
/// [`ChangelogPreviewArgs::base`]); pass the branch the release is cut from
/// (`main` for regular releases, the backport branch for patch releases) so
/// changelogs cannot leak across release lines.
///
/// Requires the `gh` CLI to be installed and authenticated.
pub(crate) fn collect_changelogs(
    workspace: &Path,
    since_ref: &str,
    base: &str,
    scope: Scope<'_>,
) -> Result<Harvest> {
    log::info!("Collecting PRs merged into `{base}` since `{since_ref}`…");

    let baseline = ref_to_baseline(workspace, since_ref)?;
    // The search only filters by date, so trim client-side to PRs merged after the ref.
    let mut prs = Vec::new();
    for pr in list_merged_prs(&baseline.date, base)? {
        let merged = pr
            .merged_at
            .parse::<Timestamp>()
            .with_context(|| {
                format!(
                    "PR #{} has no valid merge timestamp: {:?}",
                    pr.number, pr.merged_at
                )
            })?
            .as_second();
        if merged > baseline.unix {
            prs.push((pr, merged));
        }
    }

    log::info!(
        "Found {} merged PR(s). Parsing changelog entries…",
        prs.len()
    );

    let mut pr_changelogs: Vec<(PrChangelog, i64)> = Vec::new();
    let mut skipped = 0usize;
    let mut parse_errors: Vec<String> = Vec::new();

    for (pr, merged) in prs {
        match PrChangelog::parse(pr.number, &pr.body) {
            Ok(Some(cl)) => pr_changelogs.push((cl, merged)),
            Ok(None) => skipped += 1,
            Err(e) => parse_errors.push(format!("PR #{}: {e}", pr.number)),
        }
    }

    if skipped > 0 {
        log::info!("{skipped} PR(s) had no changelog entries and were skipped.");
    }

    // A malformed PR description must stop the harvest: entries after the error are
    // lost, and a release built from them would be incomplete.
    if !parse_errors.is_empty() {
        bail!(
            "{} PR description(s) could not be parsed:\n{}",
            parse_errors.len(),
            parse_errors.join("\n")
        );
    }

    // Load each relevant crate's CHANGELOG.md, merge in the PR entries.
    //
    // keyed by crate name (e.g. "esp-hal")
    let mut harvest = Harvest::default();

    for (pr_cl, merged) in &pr_changelogs {
        for section in &pr_cl.sections {
            let crate_name = &section.crate_name;

            if let Scope::Release(crates) = scope {
                match crates.get(crate_name) {
                    None => continue,
                    // The crate's last release already shipped this PR's entries.
                    Some(Some(since)) if merged <= since => continue,
                    Some(_) => {}
                }
            }

            for entry in &section.changelog {
                let changelog = match harvest.changelogs.entry(crate_name.clone()) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => match load_changelog(workspace, crate_name) {
                        Ok(changelog) => e.insert(changelog.unwrap_or_else(Changelog::empty)),
                        Err(err) if matches!(scope, Scope::Preview) => {
                            log::warn!("Skipping changelog entries for '{crate_name}': {err:#}");
                            continue;
                        }
                        Err(err) => {
                            return Err(err.context(format!(
                                "Cannot merge the entries of PR #{}",
                                pr_cl.pr_number
                            )));
                        }
                    },
                };

                let text = match &section.area {
                    Some(area) => format!("{area}: {}", entry.text),
                    None => entry.text.clone(),
                };
                changelog.add_entry(entry.kind.as_str(), &text, pr_cl.pr_number);
                *harvest.entry_counts.entry(crate_name.clone()).or_default() += 1;
            }

            if let Some(guide) = &section.migration_guide {
                harvest
                    .migrations
                    .entry(crate_name.clone())
                    .or_default()
                    .push((section.area.clone(), pr_cl.pr_number, guide.clone()));
            }
        }
    }

    Ok(harvest)
}

/// Run the `release changelog-preview` subcommand.
pub fn changelog_preview(workspace: &Path, args: ChangelogPreviewArgs) -> Result<()> {
    let since = match args.since {
        Some(r) => r,
        None => latest_tag(workspace)?,
    };

    let Harvest {
        changelogs,
        migrations,
        ..
    } = collect_changelogs(workspace, &since, &args.base, Scope::Preview)?;

    if changelogs.is_empty() && migrations.is_empty() {
        println!("(No changelog entries found.)");
        return Ok(());
    }

    // Print unreleased changelog sections
    for (crate_name, changelog) in &changelogs {
        if let Some(text) = changelog.format_unreleased() {
            println!("<!-- {crate_name} -->");
            println!("{text}");
        }
    }

    // Print migration guide sections
    if !migrations.is_empty() {
        println!("---");
        println!("# Migration guide\n");
        for (crate_name, entries) in &migrations {
            println!("## {crate_name}\n");
            for (area, _pr, guide) in entries {
                if let Some(area) = area {
                    println!("### {area}\n");
                }
                println!("{guide}\n");
            }
        }
    }

    Ok(())
}

/// Load and parse an existing `CHANGELOG.md` for the given crate name.
///
/// Returns `Ok(None)` when no `CHANGELOG.md` exists for the crate (normal for
/// new or changelog-free crates). Returns `Err` when the file exists but
/// cannot be parsed — callers **must not** write a derived changelog back to
/// disk in that case, to avoid accidentally overwriting good history with a
/// partially-constructed file.
fn load_changelog(workspace: &Path, crate_name: &str) -> Result<Option<Changelog>> {
    let path = workspace.join(crate_name).join("CHANGELOG.md");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            log::debug!("No CHANGELOG.md found for '{crate_name}' (checked {path:?})");
            return Ok(None);
        }
        Err(e) => return Err(e).context(format!("Failed to read {}", path.display())),
    };
    Changelog::parse(&text)
        .map(Some)
        .with_context(|| format!("Failed to parse {}", path.display()))
}

// ---------------------------------------------------------------------------
// GitHub / git helpers

#[derive(Debug, Deserialize)]
struct GhPr {
    number: u64,
    #[serde(default)]
    body: String,
    /// RFC 3339 merge timestamp from GitHub (e.g. `2024-01-15T10:30:00Z`).
    #[serde(rename = "mergedAt", default)]
    merged_at: String,
}

/// Return the most recent tag reachable from `HEAD`.
fn latest_tag(workspace: &Path) -> Result<String> {
    let output = Command::new("git")
        .args(["describe", "--tags", "--abbrev=0"])
        .current_dir(workspace)
        .output()
        .context("Failed to run `git describe`")?;

    if !output.status.success() {
        bail!(
            "`git describe` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// GitHub search returns at most this many results for one query.
const SEARCH_RESULT_CAP: usize = 1000;

/// Days covered by one search query. Keeps each query far below
/// [`SEARCH_RESULT_CAP`]; [`list_merged_prs`] fails if one reaches it.
const SEARCH_WINDOW_DAYS: i64 = 14;

/// Fetch every PR merged into `base` on or after `since_date` (`YYYY-MM-DD`).
///
/// One search caps out at [`SEARCH_RESULT_CAP`] results and `gh` sorts them by PR
/// number, so a single query over a long release cycle silently drops the oldest
/// PRs. The range is split into date windows instead. The caller filters on the
/// exact `mergedAt` timestamp.
///
/// `base` is applied as a `base:<branch>` qualifier so only PRs merged into
/// that branch are returned, keeping backport and `main` changelogs separate.
fn list_merged_prs(since_date: &str, base: &str) -> Result<Vec<GhPr>> {
    let since: Date = since_date
        .parse()
        .with_context(|| format!("Invalid baseline date {since_date:?}"))?;
    // Start a day early: the baseline date is in the committer's time zone.
    let since = since.checked_sub(1.day())?;
    let today = Timestamp::now().to_zoned(TimeZone::UTC).date();

    let mut prs: BTreeMap<u64, GhPr> = BTreeMap::new();
    for range in search_windows(since, today)? {
        let search = merged_pr_query(&range, base);
        let page = gh_merged_prs(&search)?;
        ensure!(
            page.len() < SEARCH_RESULT_CAP,
            "`{search}` returned {SEARCH_RESULT_CAP} PRs, the most GitHub returns for one \
             search, so some may be missing. Lower SEARCH_WINDOW_DAYS."
        );
        for pr in page {
            prs.insert(pr.number, pr);
        }
    }

    // Newest first, the order the changelogs list entries in.
    Ok(prs.into_values().rev().collect())
}

/// `merged:` ranges covering `since` to `today` without gaps. The last one is
/// open-ended, so PRs merged after `today` in UTC are not lost.
fn search_windows(since: Date, today: Date) -> Result<Vec<String>> {
    let mut windows = Vec::new();
    let mut start = since;
    loop {
        let end = start.checked_add((SEARCH_WINDOW_DAYS - 1).days())?;
        if end >= today {
            windows.push(format!(">={start}"));
            return Ok(windows);
        }
        windows.push(format!("{start}..{end}"));
        start = end.checked_add(1.day())?;
    }
}

fn gh_merged_prs(search: &str) -> Result<Vec<GhPr>> {
    let output = Command::new("gh")
        .args([
            "pr",
            "list",
            "--repo",
            UPSTREAM_REPO,
            "--state",
            "merged",
            "--search",
            search,
            "--limit",
            &SEARCH_RESULT_CAP.to_string(),
            "--json",
            "number,body,mergedAt",
        ])
        .output()
        .context("`gh pr list` failed. Is the GitHub CLI installed and authenticated?")?;

    if !output.status.success() {
        bail!(
            "`gh pr list` failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    serde_json::from_slice(&output.stdout).context("Failed to parse `gh pr list` output")
}

/// Build the GitHub search query for PRs merged into `base` within `range`
/// (a `merged:` qualifier value such as `>=2026-04-24` or `2026-04-24..2026-05-07`).
///
/// The `base:<branch>` qualifier scopes the results to a single release line so
/// backport PRs (merged into e.g. `esp-hal-1.1.x`) and regular PRs (merged into
/// `main`) never appear in each other's changelog.
fn merged_pr_query(range: &str, base: &str) -> String {
    format!("repo:{UPSTREAM_REPO} is:pr is:merged merged:{range} base:{base}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_scopes_to_base_branch() {
        // A `main` release must not see backport branches, and vice versa.
        let main = merged_pr_query(">=2026-04-24", "main");
        assert!(main.contains("base:main"));
        assert!(main.contains("merged:>=2026-04-24"));
        assert!(!main.contains("base:esp-hal-1.1.x"));

        let backport = merged_pr_query(">=2026-05-07", "esp-hal-1.1.x");
        assert!(backport.contains("base:esp-hal-1.1.x"));
        assert!(!backport.contains("base:main"));
    }

    #[test]
    fn search_windows_cover_the_range_without_gaps() {
        let since = jiff::civil::date(2026, 8, 23);
        let today = jiff::civil::date(2026, 10, 1);
        let windows = search_windows(since, today).unwrap();

        assert_eq!(
            windows,
            [
                "2026-08-23..2026-09-05",
                "2026-09-06..2026-09-19",
                ">=2026-09-20",
            ]
        );
    }

    #[test]
    fn a_short_range_is_one_open_window() {
        let day = jiff::civil::date(2026, 12, 1);
        assert_eq!(search_windows(day, day).unwrap(), [">=2026-12-01"]);
    }
}
