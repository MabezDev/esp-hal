use std::{path::Path, process::Command};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use strum::IntoEnumIterator;

use crate::{
    UPSTREAM_REPO,
    cargo::CargoToml,
    commands::{
        VersionBump,
        checker::generate_baseline,
        do_version_bump,
        release::{
            plan::{
                PackagePlan,
                Plan,
                StaleDependency,
                format_stale_dependency_warnings,
                print_stale_dependency_warnings,
                validate_plan,
            },
            registry::RegistrySnapshot,
        },
        update_package,
    },
    git::{current_branch, ensure_workspace_clean, get_remote_name_for},
    github::{self, GitHub},
    metadata::Chip,
};

/// Arguments for executing the release plan.
#[derive(Debug, Args)]
pub struct ApplyPlanArgs {
    /// Actually make git changes. Without this flag, the command will only
    /// update code.
    #[arg(long)]
    no_dry_run: bool,

    /// Instead of opening the pull request, just print base URL and body.
    #[arg(long)]
    manual_pull_request: bool,
}

/// Execute the release plan: bump versions, merge changelog entries, commit the
/// changes to a fresh release branch, and open (or update) the release PR.
pub fn execute_plan(workspace: &Path, args: ApplyPlanArgs) -> Result<()> {
    ensure_workspace_clean(workspace)
        .with_context(|| format!("Workspace {workspace:?} is not clean!"))?;

    let plan_path = workspace.join("release_plan.jsonc");
    let plan_path = crate::windows_safe_path(&plan_path);

    let mut plan = Plan::from_path(&plan_path)
        .with_context(|| format!("Failed to read release plan from {}", plan_path.display()))?;

    ensure!(
        current_branch()? == plan.base,
        "The release plan must be executed on the same branch it was created on. \
        Please switch to the {} branch and try again.",
        plan.base
    );

    if let Some(ref bp) = plan.backport {
        ensure!(
            plan.packages.len() == 1 && plan.packages[0].package == bp.package,
            "Patch release plan must contain exactly one package ({}) matching the backport branch.",
            bp.package
        );
        ensure!(
            plan.packages[0].bump == VersionBump::patch(),
            "Backport release for {} has a non-patch bump ({:?}); only Patch bumps are allowed.",
            plan.packages[0].package,
            plan.packages[0].bump
        );
    }

    // Recompute each version and tag from `current_version` and `bump` before
    // validation, so a hand-edited `bump` (not a stale `new_version`) decides
    // what is released, and a drifted manifest aborts before any file changes.
    //
    // Do not reuse these manifests in the apply loop: bumping a package rewrites
    // its workspace dependents on disk, so each must be re-read there or an
    // earlier dependency bump would be silently reverted.
    let mut bump_decisions = Vec::with_capacity(plan.packages.len());
    for step in plan.packages.iter_mut() {
        let package = CargoToml::new(workspace, step.package).with_context(|| {
            format!(
                "Couldn't create Cargo.toml in workspace {workspace:?} for {:?}",
                step.package
            )
        })?;

        match recompute_and_validate_package(&package, step)? {
            Preflight::Bump => bump_decisions.push(true),
            Preflight::AlreadyReleased => {
                println!(
                    "Package {} is already at version {}. Skipping.",
                    step.package, step.new_version
                );
                bump_decisions.push(false);
            }
        }
    }

    // The plan is hand-edited between `plan` and here (packages get removed and
    // bumps get tweaked), so run every planner gate against the recomputed
    // versions before touching any files.
    let warnings = validate_plan(workspace, &plan.packages)?;
    print_stale_dependency_warnings(&warnings);

    // Must run before the apply loop: `update_package` finalizes Unreleased into
    // the new version section, so fragments added after would land in the wrong
    // (new, empty) Unreleased.
    if args.no_dry_run {
        let modified = crate::commands::release::plan::generate_changelog_draft(workspace, &plan);
        if modified.is_empty() {
            println!(
                "Note: No changelog entries were merged. Run \
                `cargo xtask release changelog-preview` manually if needed."
            );
        } else {
            println!("Merged changelog entries into the following files:");
            for path in &modified {
                println!("  {}", path.display());
            }
        }
    } else {
        println!("Dry run: would merge PR changelog entries into CHANGELOG.md / MIGRATING-*.md");
    }

    // The bumps are re-derived here, so they are re-checked against the index
    let registry = RegistrySnapshot::fetch(plan.packages.iter().map(|step| step.package))?;

    // Make code changes. Re-read each manifest from disk instead of reusing the
    // preflight copies: earlier steps in this loop may have rewritten this
    // package's dependency versions on disk, and saving a stale in-memory copy
    // would revert them. Packages already at their target version are skipped.
    let skip_dependent_rewrites = plan.backport.is_some();
    for (step, should_bump) in plan.packages.iter_mut().zip(bump_decisions) {
        if !should_bump {
            continue;
        }

        let mut package = CargoToml::new(workspace, step.package).with_context(|| {
            format!(
                "Couldn't create Cargo.toml in workspace {workspace:?} for {:?}",
                step.package
            )
        })?;

        let new_version = update_package(
            &mut package,
            &step.bump,
            &registry,
            !args.no_dry_run,
            skip_dependent_rewrites,
        )?;

        step.tag_name = package.package.tag(&new_version);
        step.new_version = new_version;

        if step.package.is_semver_checked() {
            if args.no_dry_run {
                generate_baseline(
                    workspace,
                    vec![step.package],
                    if step.package.chip_features_matter() {
                        Chip::iter()
                            .filter(|c| step.package.validate_package_chip(c).is_ok())
                            .collect::<Vec<_>>()
                    } else {
                        vec![Chip::Esp32c6]
                    },
                )?;
            } else {
                println!(
                    "Dry run: would create semver baseline for package {}",
                    step.package
                );
            }
        }
    }

    // Update release plan file
    let plan_source = serde_json::to_string_pretty(&plan).with_context(|| {
        format!(
            "Failed to serialize release plan to {}",
            plan_path.display()
        )
    })?;

    if args.no_dry_run {
        std::fs::write(&plan_path, &plan_source)
            .with_context(|| format!("Failed to write release plan to {}", plan_path.display()))?;
    } else {
        println!(
            "Dry run: would write the updated release plan to {}",
            plan_path.display()
        );
    }

    let branch_name = format!("release-branch-{}", plan.slug);
    let branch = make_git_changes(!args.no_dry_run, &branch_name, &commit_message(&plan))?;

    // Report-only: include the compile-test chip coverage in the PR body. A read
    // failure is logged and the section omitted rather than aborting the release.
    let coverage_section = compile_test_coverage_section(workspace);

    open_pull_request(
        &branch,
        !args.no_dry_run,
        args.manual_pull_request,
        &plan_source,
        &plan,
        &warnings,
        &coverage_section,
    )
    .with_context(|| "Failed to open pull request")?;

    if !args.no_dry_run {
        println!(
            "Dry run completed. To make changes, run `cargo xrelease execute-plan --no-dry-run`."
        );
    }

    Ok(())
}

/// Outcome of validating a package against its plan entry.
enum Preflight {
    /// The package is at its expected current version and should be bumped.
    Bump,
    /// The package is already at the planned new version, so there is nothing
    /// to do (e.g. `execute-plan` is being re-run). Skip it.
    AlreadyReleased,
}

/// Recompute a package's `new_version`/`tag_name` from its `bump`, validate it
/// against the manifest on disk, and update the plan entry in place.
///
/// Run for every package before any changelog or version edits happen, so that
/// a bad plan aborts cleanly instead of leaving the workspace half-edited, and
/// so the checks that follow see the version the `bump` actually produces rather
/// than a possibly-stale `new_version` field.
fn recompute_and_validate_package(
    package: &CargoToml,
    step: &mut PackagePlan,
) -> Result<Preflight> {
    let current = package.package_version();

    let new_version = do_version_bump(&step.current_version, &step.bump).with_context(|| {
        format!(
            "Failed to compute the new version of {} from its bump",
            step.package
        )
    })?;

    // Re-run after the bump was already applied: the manifest already carries
    // the recomputed target version.
    if current != step.current_version {
        if current == new_version {
            step.new_version = new_version;
            step.tag_name = step.package.tag(&step.new_version);
            return Ok(Preflight::AlreadyReleased);
        }
        bail!(
            "The manifest version of {} is {current}, but the plan's current_version is {}. \
             Re-run `cargo xrelease plan`.",
            step.package,
            step.current_version
        );
    }

    // Special case: some packages are perma-unstable, meaning they won't ever
    // have a stable release. For these packages, we always use a patch release.
    if let Some(true) = package.espressif_metadata_bool("forever-unstable")
        && step.bump != VersionBump::patch()
    {
        bail!(
            "Cannot bump perma-unstable package {} to a non-patch version",
            step.package
        );
    }

    step.new_version = new_version;
    step.tag_name = step.package.tag(&step.new_version);
    Ok(Preflight::Bump)
}

pub(crate) struct Branch {
    pub name: String,
    pub upstream: String,
}

pub(crate) fn make_git_changes(dry_run: bool, branch_name: &str, commit: &str) -> Result<Branch> {
    let branch_name = branch_name.to_string();
    let upstream = get_remote_name_for("esp-rs/esp-hal")?;

    // `git switch -C` creates the branch, or resets it to HEAD if it already
    // exists — carrying our uncommitted version-bump edits along. This is
    // what makes re-running `execute-plan` idempotent: the branch simply
    // snaps back to a single fresh commit off the base.
    if dry_run {
        println!("Dry run: would switch to branch: {branch_name}");
    } else {
        let status = Command::new("git")
            .arg("switch")
            .arg("-C")
            .arg(&branch_name)
            .status()
            .context("Failed to switch to release branch")?;

        if !status.success() {
            bail!("Failed to switch to release branch: {branch_name}");
        }
    }

    // Commit the changes
    if dry_run {
        println!("Dry run: would commit changes to branch: {branch_name}");
    } else {
        let status = Command::new("git")
            .arg("add")
            .arg(".")
            .status()
            .context("Failed to stage changes")?;
        if !status.success() {
            bail!("Failed to stage changes");
        }

        let status = Command::new("git")
            .arg("commit")
            .arg("-m")
            .arg(commit)
            .status()
            .context("Failed to commit changes")?;
        if !status.success() {
            bail!("Failed to commit changes to branch: {branch_name}");
        }
    }

    // Push the branch. If the remote branch already exists (e.g. this is a
    // re-run), fetch it first so the remote-tracking ref is current, then use
    // --force-with-lease so we overwrite our own prior push but bail if
    // someone else pushed in the meantime.
    let url = if dry_run {
        println!("Dry run: would push branch: {branch_name}");
        String::from("https://github.com/esp-rs/esp-hal/")
    } else {
        let remote_exists = Command::new("git")
            .args(["ls-remote", "--exit-code", "--heads"])
            .arg(&upstream)
            .arg(&branch_name)
            .status()
            .context("Failed to query remote branches")?
            .success();

        if remote_exists {
            log::info!("Remote branch {branch_name} already exists — fetching before force-push");
            let fetch_status = Command::new("git")
                .arg("fetch")
                .arg(&upstream)
                .arg(&branch_name)
                .status()
                .context("Failed to fetch existing release branch before force-push")?;
            if !fetch_status.success() {
                bail!("Failed to fetch existing release branch {branch_name} from {upstream}");
            }
        }

        let mut push = Command::new("git");
        push.arg("push").arg(&upstream).arg(&branch_name);
        if remote_exists {
            log::info!("Force-pushing {branch_name} with lease");
            push.arg("--force-with-lease");
        }
        let message = push.output().context("Failed to push branch")?;

        if !message.status.success() {
            bail!(
                "Failed to push branch: {}",
                String::from_utf8_lossy(&message.stderr)
            );
        }

        log::info!("Pushed release branch: {upstream}/{branch_name}");

        // Extract the URL from the output
        extract_url_from_push(&String::from_utf8_lossy(&message.stderr)) // git outputs to stderr
    };

    Ok(Branch {
        name: branch_name,
        upstream: url,
    })
}

fn release_subject(plan: &Plan) -> String {
    match plan.packages.len() {
        1 => {
            let step = &plan.packages[0];
            format!(
                "Release {}: {} → {}",
                step.package, step.current_version, step.new_version
            )
        }
        n => format!("Release {n} packages"),
    }
}

fn format_package_list(plan: &Plan) -> String {
    plan.packages
        .iter()
        .map(|step| {
            format!(
                "- {}: {} → {}",
                step.package, step.current_version, step.new_version
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn commit_message(plan: &Plan) -> String {
    let subject = release_subject(plan);
    let body = format_package_list(plan);
    format!("{subject}\n\n{body}\n")
}

// `manual-changelog` exempts the PR from the direct-CHANGELOG-edit check (the release
// tooling writes the changelog wholesale). `release:docs` gates the docs build.
// `merge-freeze-exempt` lets the PR through the merge queue during a release freeze; it is a
// no-op when no freeze is active.
//
// The registry compile-test runs on every release PR and the examples/tests step runs by
// default, skipped only by adding `release:registry:skip-ci` (see `pre-rel-check.yml`), so
// neither is applied here as an opt-in gate.
const PR_LABELS: &[&str] = &["manual-changelog", "release:docs", "merge-freeze-exempt"];

/// The compile-test chip coverage section for the PR body, or an empty string
/// when it cannot be computed. Report-only.
fn compile_test_coverage_section(workspace: &Path) -> String {
    match crate::firmware::compile_test_coverage(workspace) {
        Ok(coverage) => format!(
            "\n### Compile-test chip coverage\n\n{}\n",
            crate::firmware::format_compile_test_coverage(&coverage)
        ),
        Err(e) => {
            log::warn!("Could not compute compile-test coverage: {e}");
            String::new()
        }
    }
}

fn build_pr_body(
    plan: &Plan,
    release_plan_str: &str,
    warnings: &[StaleDependency],
    coverage_section: &str,
) -> String {
    let packages = format_package_list(plan);

    let stale_section = if warnings.is_empty() {
        String::new()
    } else {
        format!(
            "\n### Stale-dependency warnings\n\nThese in-repo dependencies have commits since \
             their last release. The registry check decides whether this release needs them:\n\n{}\n",
            format_stale_dependency_warnings(warnings).join("\n")
        )
    };

    let mut body = format!(
        r#"This pull request prepares the following packages for release:

{packages}
{stale_section}{coverage_section}
<details>

<summary>Release plan (click to expand)</summary>

```jsonc
{release_plan_str}
```

</details>

Please review the changes and merge them into the `{base}` branch.

After merging, please make sure you have this release plan in the repo root,
then run the following command on the `{base}` branch to tag and publish the packages:

```
cargo xrelease publish-plan --no-dry-run
```
"#,
        base = plan.base,
    );

    if plan.base != "main" {
        body = format!(
            "⚠️ This pull request was branched off from `{}`. ⚠️\n\n{body}",
            plan.base
        );
    }

    body
}

fn open_pull_request(
    branch: &Branch,
    dry_run: bool,
    manual_pull_request: bool,
    release_plan_str: &str,
    release_plan: &Plan,
    warnings: &[StaleDependency],
    coverage_section: &str,
) -> Result<()> {
    let body = build_pr_body(release_plan, release_plan_str, warnings, coverage_section);

    if dry_run {
        println!("Dry run: would create/update the release PR with body:");
        println!("----");
        println!("{body}");
        println!("----");
        return Ok(());
    }

    if manual_pull_request || github::token().is_none() {
        if !manual_pull_request {
            log::warn!(
                "`{}` not set - falling back to manual PR instructions",
                github::TOKEN_VAR
            );
        }
        return print_manual_instructions(branch, release_plan, &body);
    }

    let github = GitHub::new()?;
    let pr_number = upsert_pull_request(&github, branch, release_plan, &body)?;

    println!(
        "Release PR ready: https://github.com/{UPSTREAM_REPO}/pull/{pr_number} — review and merge to continue."
    );
    Ok(())
}

fn head_spec(upstream_url: &str, branch_name: &str) -> Result<String> {
    if upstream_url.starts_with("https://github.com/esp-rs/") || upstream_url.is_empty() {
        Ok(branch_name.to_string())
    } else {
        let user = upstream_url
            .split('/')
            .nth(3)
            .with_context(|| format!("Failed to extract user from URL: {upstream_url}"))?;
        Ok(format!("{user}:{branch_name}"))
    }
}

#[derive(Debug, Deserialize)]
struct PullRequest {
    number: u64,
    head: PullRequestHead,
}

#[derive(Debug, Deserialize)]
struct PullRequestHead {
    #[serde(rename = "ref")]
    branch: String,
}

/// The open PR whose head branch is `branch_name`, from any fork.
fn find_existing_pr(github: &GitHub, branch_name: &str) -> Result<Option<u64>> {
    let prs: Vec<PullRequest> = github
        .get_all(
            &format!("/repos/{UPSTREAM_REPO}/pulls"),
            &[("state", "open")],
        )
        .context("Listing open PRs failed")?;
    Ok(prs
        .into_iter()
        .find(|pr| pr.head.branch == branch_name)
        .map(|pr| pr.number))
}

/// The open PR from `head`, given as `owner:branch` or as a branch of the upstream repository.
fn find_pr_by_head(github: &GitHub, head: &str) -> Result<Option<u64>> {
    let head = if head.contains(':') {
        head.to_string()
    } else {
        let owner = UPSTREAM_REPO.split('/').next().unwrap_or_default();
        format!("{owner}:{head}")
    };
    let prs: Vec<PullRequest> = github
        .get(
            &format!("/repos/{UPSTREAM_REPO}/pulls"),
            &[("state", "open"), ("head", head.as_str())],
        )
        .with_context(|| format!("Looking up the open PR from `{head}` failed"))?;
    Ok(prs.first().map(|pr| pr.number))
}

/// Update the title and body of an existing release PR, leaving labels and
/// reviewers untouched.
fn edit_release_pr(github: &GitHub, number: u64, title: &str, body: &str) -> Result<()> {
    let response = github.send_json(
        Method::PATCH,
        &format!("/repos/{UPSTREAM_REPO}/pulls/{number}"),
        &serde_json::json!({ "title": title, "body": body }),
    )?;
    github::ensure_success(response, &format!("Updating PR #{number} failed"))?;
    Ok(())
}

fn upsert_pull_request(github: &GitHub, branch: &Branch, plan: &Plan, body: &str) -> Result<u64> {
    let title = release_subject(plan);

    // Reuse an existing open release PR when we can find one, so re-running the
    // release edits the same PR instead of opening (and re-labelling) another.
    if let Some(num) = find_existing_pr(github, &branch.name)? {
        log::info!("Updating existing release PR #{num}");
        edit_release_pr(github, num, &title, body)?;
        return Ok(num);
    }

    let head = head_spec(&branch.upstream, &branch.name)?;
    log::info!("Creating release PR (head: {head}, base: {})", plan.base);
    let response = github.send_json(
        Method::POST,
        &format!("/repos/{UPSTREAM_REPO}/pulls"),
        &serde_json::json!({
            "title": title,
            "head": head,
            "base": plan.base,
            "body": body,
        }),
    )?;

    if response.status().is_success() {
        let pr: PullRequest = response
            .json()
            .context("Failed to parse the created PR from the GitHub API response")?;
        let number = pr.number;
        // Labels are applied only when the PR is first created. A maintainer may
        // later remove one to skip its optional CI check, so the edit path above
        // deliberately never re-applies them.
        let response = github.send_json(
            Method::POST,
            &format!("/repos/{UPSTREAM_REPO}/issues/{number}/labels"),
            &serde_json::json!({ "labels": PR_LABELS }),
        )?;
        github::ensure_success(
            response,
            &format!("Release PR #{number} was created, but adding its labels failed"),
        )?;
        return Ok(number);
    }

    // GitHub's PR listing lags for a moment after the branch is pushed, so
    // `find_existing_pr` can miss a PR that actually exists and we land here on
    // a re-run. Creating the PR then fails with "A pull request already exists".
    // Recover by editing that PR instead of bailing: creating it a second time
    // is what re-applied every release label and re-requested reviews, showing
    // up as duplicated PR timeline entries.
    let status = response.status();
    let message = github::error_message(response);
    if status == StatusCode::UNPROCESSABLE_ENTITY
        && message.contains("already exists")
        && let Some(num) = find_pr_by_head(github, &head)?
    {
        log::info!("Release PR #{num} already exists - updating it instead of opening a duplicate");
        edit_release_pr(github, num, &title, body)?;
        return Ok(num);
    }

    bail!("Creating the release PR failed: {status}: {message}");
}

fn print_manual_instructions(branch: &Branch, plan: &Plan, body: &str) -> Result<()> {
    let url = comparison_url(&plan.base, &branch.upstream, &branch.name)?;
    println!();
    println!("Open the following URL in a browser to create the PR:");
    println!("  {url}");
    println!();
    println!("Paste this as the PR description:");
    println!("----");
    println!("{body}");
    println!("----");
    Ok(())
}

fn extract_url_from_push(output: &str) -> String {
    output
        .lines()
        .map(|s| s.trim_start_matches("remote:"))
        .map(|s| s.trim())
        .find(|&s| s.starts_with("https://"))
        .unwrap_or("")
        .to_string()
}

pub(crate) fn comparison_url(base: &str, url: &str, branch_name: &str) -> Result<String> {
    let url = if url.starts_with("https://github.com/esp-rs/") {
        format!("https://github.com/esp-rs/esp-hal/compare/{base}...{branch_name}")
    } else {
        let Some(user) = url.split('/').nth(3) else {
            bail!("Failed to extract user from URL: {url}");
        };
        format!("https://github.com/esp-rs/esp-hal/compare/{base}...{user}:esp-hal:{branch_name}")
    };

    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_url() {
        let message = "Enumerating objects: 20, done.
Counting objects: 100% (20/20), done.
Delta compression using up to 16 threads
Compressing objects: 100% (14/14), done.
Writing objects: 100% (14/14), 2.61 KiB | 2.61 MiB/s, done.
Total 14 (delta 13), reused 0 (delta 0), pack-reused 0 (from 0)
remote: Resolving deltas: 100% (13/13), completed with 6 local objects.
remote:
remote: Create a pull request for 'foo' on GitHub by visiting:
remote:      https://github.com/bugadani/esp-hal/pull/new/foo
remote:
To https://github.com/bugadani/esp-hal.git
 * [new branch]          foo -> foo
branch 'foo' set up to track 'origin/foo'.
";

        let url = extract_url_from_push(message);
        assert_eq!(url, "https://github.com/bugadani/esp-hal/pull/new/foo");
    }

    #[test]
    fn create_comparison_url() {
        let cases = [
            // From forked repo
            (
                "https://github.com/bugadani/esp-hal/pull/new/foo",
                ("main", "foo"),
                "https://github.com/esp-rs/esp-hal/compare/main...bugadani:esp-hal:foo",
            ),
            (
                "https://github.com/bugadani/esp-hal/pull/new/foo",
                ("backport", "foo"),
                "https://github.com/esp-rs/esp-hal/compare/backport...bugadani:esp-hal:foo",
            ),
            // From upstream
            (
                "https://github.com/esp-rs/esp-hal/pull/new/foo",
                ("main", "foo"),
                "https://github.com/esp-rs/esp-hal/compare/main...foo",
            ),
        ];

        for (input_url, (current_branch, release_branch), expected_url) in cases {
            let url = comparison_url(current_branch, input_url, release_branch)
                .expect("Failed to create PR URL");
            assert_eq!(url, expected_url);
        }
    }
}
