use async_recursion::async_recursion;
use chrono::prelude::*;
use clap::Parser;
use env_logger::Env;
use log::{debug, error, info, warn};
use octocrab::models::{issues, pulls};
use octocrab::Page;
use octocrab::{models, params};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::io::prelude::*;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::task;
use tokio::time::{sleep, Duration};

use types::*;

const STATE_FILE: &str = "state.json";

const MAX_PER_PAGE: u8 = 100;
const START_PAGE: u32 = 1; // GitHub starts indexing at page 1
const STATE_VERSION: u32 = 2;
/// How long before the last backup started an incremental backup lists issues
/// and PRs from. `last_backup` is by our clock, but GitHub compares it to
/// `updated_at`, by its own. When GitHub's clock is behind ours, an update
/// made just after the last backup started, after the issue or PR was backed
/// up, would be before `last_backup` by GitHub's clock, and not listed again.
const SINCE_OVERLAP_MINUTES: i64 = 10;

const EXIT_CREATING_DIRS: u8 = 1;
const EXIT_CREATING_OCTOCRAB_INSTANCE: u8 = 2;
const EXIT_API_ERROR: u8 = 3;
const EXIT_WRITING: u8 = 6;
const EXIT_NO_PAT: u8 = 4;
const EXIT_INTERNAL_ERROR: u8 = 5;

mod types;

#[cfg(test)]
mod fake_github;

/// How long to wait for a rate limit that resets at Unix time `reset`, when
/// it is `now`: until then, and two seconds longer to be sure. GitHub's clock
/// and ours are a little apart, so the reset can be in the past by ours.
fn seconds_until_reset(reset: u64, now: u64) -> u64 {
    reset.saturating_sub(now) + 2
}

async fn wait_on_ratelimit() {
    let gh = octocrab::instance();

    loop {
        // This runs after a request to GitHub failed, so this one can fail
        // too. Then go on with the retry: should it fail as well, the issue
        // or PR is recorded as failed and retried on the next run.
        let ratelimit = match gh.ratelimit().get().await {
            Ok(ratelimit) => ratelimit,
            Err(e) => {
                warn!("Could not get the GitHub rate-limit, not waiting: {}", e);
                return;
            }
        };
        let remaining = ratelimit.resources.core.remaining;

        if remaining > 0 {
            break;
        }

        let reset = ratelimit.resources.core.reset;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("SystemTime before UNIX EPOCH!")
            .as_secs();
        let reset_in = seconds_until_reset(reset, now);

        info!(
            "GitHub rate-limit hit (remaining={}): should reset in {} seconds (at {}).",
            remaining, reset_in, reset
        );
        info!("Waiting..");
        sleep(Duration::from_secs(reset_in)).await;
    }
    info!("Github rate-limiting has reset.");
}

#[async_recursion]
async fn get_pull_body(
    number: u64,
    owner: String,
    repo: String,
    attempt: u8,
) -> octocrab::Result<pulls::PullRequest> {
    match octocrab::instance()
        .pulls(owner.clone(), repo.clone())
        .get(number)
        .await
    {
        Ok(p) => Ok(p),
        Err(e) => {
            match e {
                octocrab::Error::GitHub { .. } => {
                    if attempt > 0 {
                        return Err(e);
                    }
                    // retry once incase we hit the rate-limiting
                    wait_on_ratelimit().await;
                    get_pull_body(number, owner, repo, attempt + 1).await
                }
                _ => Err(e),
            }
        }
    }
}

#[async_recursion]
async fn get_pull_comments_page(
    number: u64,
    page: u32,
    owner: String,
    repo: String,
    attempt: u8,
) -> octocrab::Result<Page<pulls::Comment>> {
    match octocrab::instance()
        .pulls(owner.clone(), repo.clone())
        .list_comments(Some(number))
        .per_page(MAX_PER_PAGE)
        .page(page)
        .send()
        .await
    {
        Ok(p) => Ok(p),
        Err(e) => {
            match e {
                octocrab::Error::GitHub { .. } => {
                    if attempt > 0 {
                        return Err(e);
                    }
                    // retry once incase we hit the rate-limiting
                    wait_on_ratelimit().await;
                    get_pull_comments_page(number, page, owner, repo, attempt + 1).await
                }
                _ => Err(e),
            }
        }
    }
}

async fn get_pull_comments(
    number: u64,
    owner: String,
    repo: String,
) -> Result<Vec<models::pulls::Comment>, octocrab::Error> {
    let mut comments = Vec::<models::pulls::Comment>::new();

    for page in 1..u32::MAX {
        match get_pull_comments_page(number, page, owner.clone(), repo.clone(), 0).await {
            Ok(mut comments_page) => {
                comments.append(&mut comments_page.take_items());

                debug!(
                    "Loaded {} comments for pull {} in {}:{}",
                    comments.len(),
                    number,
                    owner,
                    repo
                );

                if comments_page.next.is_none() {
                    return Ok(comments);
                }
            }
            Err(e) => return Err(e),
        }
    }

    Ok(comments)
}

/// Fetches one page of an issue's or pull request's timeline as raw JSON.
///
/// This is the same request octocrab's `list_timeline_events()` makes, but
/// that one deserializes the whole page into `TimelineEvent`s at once, so a
/// single event of a type octocrab doesn't know yet fails the page and with it
/// the whole issue or pull request. Getting the raw JSON lets
/// `parse_timeline_events()` handle each event on its own.
#[async_recursion]
async fn get_timeline_page(
    number: u64,
    page: u32,
    owner: String,
    repo: String,
    attempt: u8,
) -> octocrab::Result<Page<serde_json::Value>> {
    let route = format!("/repos/{owner}/{repo}/issues/{number}/timeline");
    let parameters = [("per_page", u32::from(MAX_PER_PAGE)), ("page", page)];
    match octocrab::instance().get(route, Some(&parameters)).await {
        Ok(p) => Ok(p),
        Err(e) => {
            match e {
                octocrab::Error::GitHub { .. } => {
                    if attempt > 0 {
                        return Err(e);
                    }
                    // retry once incase we hit the rate-limiting
                    wait_on_ratelimit().await;
                    get_timeline_page(number, page, owner, repo, attempt + 1).await
                }
                _ => Err(e),
            }
        }
    }
}

/// Parses raw timeline events into octocrab's `TimelineEvent`s, one by one.
///
/// An event that doesn't parse, typically because GitHub added a new event
/// type that octocrab doesn't know yet, is skipped with a warning instead of
/// failing the whole issue or pull request. A `SkippedEvent` takes its place,
/// so readers of the backup can see that it is missing. Events that parse are
/// serialized exactly as before. Newer event types show up once octocrab
/// supports them.
fn parse_timeline_events(raw_events: Vec<serde_json::Value>, number: u64) -> Vec<TimelineEntry> {
    raw_events
        .into_iter()
        .map(
            |raw_event| match models::timelines::TimelineEvent::deserialize(&raw_event) {
                Ok(event) => TimelineEntry::Event(event),
                Err(e) => {
                    let skipped = SkippedEvent::from_raw(&raw_event);
                    warn!(
                        "Skipping timeline event of type '{}' on #{}: could not parse it: {}",
                        skipped
                            .skipped_event
                            .as_deref()
                            .unwrap_or("<no event type>"),
                        number,
                        e
                    );
                    TimelineEntry::Skipped(skipped)
                }
            },
        )
        .collect()
}

async fn get_timeline(
    number: u64,
    owner: String,
    repo: String,
) -> Result<Vec<TimelineEntry>, octocrab::Error> {
    let mut events = Vec::<TimelineEntry>::new();

    for page in 1..u32::MAX {
        match get_timeline_page(number, page, owner.clone(), repo.clone(), 0).await {
            Ok(mut events_page) => {
                events.append(&mut parse_timeline_events(events_page.take_items(), number));

                debug!(
                    "loaded {} events for issue {} in {}:{}",
                    events.len(),
                    number,
                    owner,
                    repo
                );

                if events_page.next.is_none() {
                    return Ok(events);
                }
            }
            Err(e) => return Err(e),
        }
    }

    Ok(events)
}

#[async_recursion]
async fn get_issue_page(
    page: u32,
    since: Option<DateTime<Utc>>,
    owner: String,
    repo: String,
    attempt: u8,
) -> octocrab::Result<Page<octocrab::models::issues::Issue>> {
    // A full backup lists everything, oldest first. An incremental one lists
    // what was updated since, most recently updated first: an issue updated
    // while the backup runs then moves to the front of the list, and pushes
    // the ones behind it back a place. That can only list an issue twice. In
    // the oldest-first order, the updated issue moves to the end, pulling the
    // ones behind it forward, and the first one of each page still to come
    // slips onto the page before, already read. That issue would be skipped,
    // and missing from every later backup too, as it was last updated before
    // this one started.
    let (sort, direction) = match since {
        None => (params::issues::Sort::Created, params::Direction::Ascending),
        Some(_) => (params::issues::Sort::Updated, params::Direction::Descending),
    };

    match octocrab::instance()
        .issues(&owner, &repo)
        .list()
        .per_page(100)
        .direction(direction)
        .sort(sort)
        // for some reason, the GitHub API doesn't return anything
        // if you give it 1970-01-01 00:00:00 UTC, so give it 1970-01-02.
        .since(since.unwrap_or(Utc.with_ymd_and_hms(1970, 1, 2, 0, 0, 0).unwrap()))
        .state(params::State::All)
        .page(page)
        .send()
        .await
    {
        Ok(p) => Ok(p),
        Err(e) => {
            match e {
                octocrab::Error::GitHub { .. } => {
                    if attempt > 0 {
                        return Err(e);
                    }
                    // retry once incase we hit the rate-limiting
                    wait_on_ratelimit().await;
                    get_issue_page(page, since, owner, repo, attempt + 1).await
                }
                _ => Err(e),
            }
        }
    }
}

#[async_recursion]
async fn fetch_issue(
    issue_number: u64,
    owner: String,
    repo: String,
    attempt: u8,
) -> octocrab::Result<octocrab::models::issues::Issue> {
    match octocrab::instance()
        .issues(&owner, &repo)
        .get(issue_number)
        .await
    {
        Ok(p) => Ok(p),
        Err(e) => {
            match e {
                octocrab::Error::GitHub { .. } => {
                    if attempt > 0 {
                        return Err(e);
                    }
                    // retry once incase we hit the rate-limiting
                    wait_on_ratelimit().await;
                    fetch_issue(issue_number, owner, repo, attempt + 1).await
                }
                _ => Err(e),
            }
        }
    }
}

async fn get_pull(
    number: u64,
    owner: String,
    repo: String,
) -> Result<EntryWithMetadata, octocrab::Error> {
    let body_future = get_pull_body(number, owner.clone(), repo.clone(), 0);
    let events_future = get_timeline(number, owner.clone(), repo.clone());
    let comments_future = get_pull_comments(number, owner, repo);

    let pull = match body_future.await {
        Ok(pull) => pull,
        Err(e) => {
            error!("Error in get_pull_body() for pull={}: {}", number, e);
            return Err(e);
        }
    };
    let events = match events_future.await {
        Ok(events) => events,
        Err(e) => {
            error!("Error in get_timeline() for pull={}: {}", number, e);
            return Err(e);
        }
    };
    let comments = match comments_future.await {
        Ok(events) => events,
        Err(e) => {
            error!("Error in get_pull_comments() for pull={}: {}", number, e);
            return Err(e);
        }
    };

    Ok(EntryWithMetadata::Pull(PullWithMetadata::new(
        pull, events, comments,
    )))
}

async fn get_issue(
    issue: Option<issues::Issue>,
    number: u64,
    owner: String,
    repo: String,
) -> Result<Option<EntryWithMetadata>, octocrab::Error> {
    let issue = if let Some(issue) = issue {
        // Issue has already been fetched as part of the pagination:
        issue
    } else {
        // Issue has not been fetched yet, need to get it:
        match fetch_issue(number, owner.clone(), repo.clone(), 0).await {
            Ok(issue) => issue,
            Err(e) => {
                error!("Error in get_issue_body() for issue={}: {}", number, e);
                return Err(e);
            }
        }
    };
    // GitHub redirects requests for an issue that was transferred to another
    // repository to where it is now, and there it has another number. Written
    // to the backup, it would replace the issue of that number in this one.
    if issue.number != number {
        warn!(
            "Issue #{} was transferred to {} as #{}, not backing it up",
            number, issue.repository_url, issue.number
        );
        return Ok(None);
    }

    let events_future = get_timeline(number, owner.clone(), repo.clone());

    let events = match events_future.await {
        Ok(events) => events,
        Err(e) => {
            error!("Error in get_timeline() for issue={}: {}", number, e);
            return Err(e);
        }
    };

    Ok(Some(EntryWithMetadata::Issue(IssueWithMetadata::new(
        issue, events,
    ))))
}

struct FetchResult {
    failed_issues: Vec<u64>,
    failed_pulls: Vec<u64>,
    /// Whether the failed issues or PRs differ from the last run's.
    failed_changed: bool,
}

enum EntryType {
    /// An issue number, with the issue itself if it was already fetched as
    /// part of the issue list.
    Issue(u64, Option<issues::Issue>),
    Pr(u64),
}

impl EntryType {
    fn number(&self) -> u64 {
        match self {
            EntryType::Issue(number, _) | EntryType::Pr(number) => *number,
        }
    }
}

#[derive(Default)]
struct FetchCounts {
    loaded_issues: usize,
    loaded_pulls: usize,
    failed_issues: Vec<u64>,
    failed_pulls: Vec<u64>,
}

/// Whether GitHub answered that an issue or PR isn't there (404) or was
/// deleted (410). Retrying it won't help.
fn is_gone(e: &octocrab::Error) -> bool {
    matches!(e, octocrab::Error::GitHub { source, .. }
        if matches!(source.status_code.as_u16(), 404 | 410))
}

/// Fetches one issue or PR with its metadata and sends it to the writer, or
/// records it as failed. An issue or PR that failed on the last run as well
/// (`is_retry`) is not recorded again if GitHub says it is gone: by now, that
/// is not GitHub catching up on one it just created.
async fn fetch_entry(
    entry: EntryType,
    is_retry: bool,
    sender: &mpsc::Sender<EntryWithMetadata>,
    owner: &str,
    repo: &str,
    counts: &mut FetchCounts,
) {
    match entry {
        EntryType::Issue(issue_number, issue_opt) => {
            match get_issue(issue_opt, issue_number, owner.to_string(), repo.to_string()).await {
                Ok(Some(issue)) => {
                    sender.send(issue).await.unwrap();
                    counts.loaded_issues += 1;
                }
                Ok(None) => {}
                Err(e) if is_retry && is_gone(&e) => {
                    warn!("Issue #{} is gone, not retrying it: {}", issue_number, e);
                }
                Err(e) => {
                    error!("Could not get issue #{}: {}", issue_number, e);
                    counts.failed_issues.push(issue_number);
                }
            }
        }
        EntryType::Pr(pr_number) => {
            match get_pull(pr_number, owner.to_string(), repo.to_string()).await {
                Ok(pull) => {
                    sender.send(pull).await.unwrap();
                    counts.loaded_pulls += 1;
                }
                Err(e) if is_retry && is_gone(&e) => {
                    warn!(
                        "Pull-request #{} is gone, not retrying it: {}",
                        pr_number, e
                    );
                }
                Err(e) => {
                    error!("Could not get pull-request #{}: {}", pr_number, e);
                    counts.failed_pulls.push(pr_number);
                }
            }
        }
    }
}

async fn get_issues_and_pulls(
    sender: mpsc::Sender<EntryWithMetadata>,
    last_backup_state: Option<BackupState<'_>>,
    owner: String,
    repo: String,
) -> Result<FetchResult, octocrab::Error> {
    let mut counts = FetchCounts::default();
    // Issue and PR numbers share one number space on GitHub.
    let mut fetched: HashSet<u64> = HashSet::new();
    info!(
        "Start to load issues and pulls for {}:{} from GitHub",
        owner, repo
    );
    for page_num in START_PAGE..u32::MAX {
        let page = match get_issue_page(
            page_num,
            last_backup_state
                .as_ref()
                .map(|s| s.last_backup - chrono::Duration::minutes(SINCE_OVERLAP_MINUTES)),
            owner.clone(),
            repo.clone(),
            0,
        )
        .await
        {
            Ok(page) => page,
            Err(e) => {
                error!(
                    "Could not load issue page {} for {}:{} from GitHub: {}",
                    page_num, owner, repo, e
                );
                return Err(e);
            }
        };

        let is_last_page = page.next.is_none();
        for entry in page.items {
            fetched.insert(entry.number);
            let entry = if entry.pull_request.is_none() {
                EntryType::Issue(entry.number, Some(entry))
            } else {
                EntryType::Pr(entry.number)
            };
            fetch_entry(entry, false, &sender, &owner, &repo, &mut counts).await;
        }

        if is_last_page {
            break;
        }
    }

    // Retry the issues and PRs that failed on the last run, once each. Skip the
    // ones that were already fetched above because they were updated since.
    let retries = last_backup_state.as_ref().map_or(Vec::new(), |s| {
        let issues = s.failed_issues.iter().map(|n| EntryType::Issue(*n, None));
        let pulls = s.failed_pulls.iter().map(|n| EntryType::Pr(*n));
        issues.chain(pulls).collect()
    });
    for entry in retries {
        // `insert` returns false for numbers already fetched this run, which
        // also drops duplicates from state files written by older versions.
        if fetched.insert(entry.number()) {
            fetch_entry(entry, true, &sender, &owner, &repo, &mut counts).await;
        }
    }

    let FetchCounts {
        loaded_issues,
        loaded_pulls,
        failed_issues,
        failed_pulls,
    } = counts;
    info!(
        "Loaded {} issues and {} pulls from {}:{}",
        loaded_issues, loaded_pulls, owner, repo
    );

    let failed_changed = last_backup_state
        .as_ref()
        .map_or(!failed_issues.is_empty() || !failed_pulls.is_empty(), |s| {
            *s.failed_issues != failed_issues[..] || *s.failed_pulls != failed_pulls[..]
        });

    Ok(FetchResult {
        failed_issues,
        failed_pulls,
        failed_changed,
    })
}

fn write(x: EntryWithMetadata, destination: PathBuf) -> Result<(), WriteError> {
    let mut path = destination;
    let json: String = match x {
        EntryWithMetadata::Issue(i) => {
            path.push("issues");
            path.push(format!("{}.json", i.issue.number));
            serde_json::to_string_pretty(&i)?
        }
        EntryWithMetadata::Pull(p) => {
            path.push("pulls");
            path.push(format!("{}.json", p.pull.number));
            serde_json::to_string_pretty(&p)?
        }
    };
    let mut file = File::create(path.clone())?;
    file.write_all(json.as_bytes())?;
    info!("Written {}", path.display());
    Ok(())
}

fn write_backup_state(
    start_time: DateTime<Utc>,
    failed_issues: &[u64],
    failed_pulls: &[u64],
    mut destination: PathBuf,
) -> Result<(), WriteError> {
    let state = BackupState {
        version: STATE_VERSION,
        last_backup: start_time,
        failed_issues: Cow::Borrowed(failed_issues),
        failed_pulls: Cow::Borrowed(failed_pulls),
    };
    destination.push(STATE_FILE);
    let json = serde_json::to_string_pretty(&state)?;
    let mut file = File::create(destination.clone())?;
    file.write_all(json.as_bytes())?;
    info!("Written backup state to {}", destination.display());
    Ok(())
}

fn load_backup_state(destination: PathBuf) -> Option<BackupState<'static>> {
    let mut path = destination;
    path.push(STATE_FILE);
    info!("Trying to read {} file", path.display());
    match fs::read_to_string(path.clone()) {
        Ok(contents) => {
            info!("Trying deserialize {} file", path.display());
            match serde_json::from_str::<BackupState>(&contents) {
                Ok(state) => match state.version {
                    // We can load both `STATE_VERSION` (2) and version
                    // 1. Version 2 simply adds `failed_issues` and
                    // `failed_pulls` fields, which we can default-populate.
                    STATE_VERSION | 1 => {
                        info!(
                            "Doing an incremental GitHub backup starting from {}.",
                            state.last_backup
                        );
                        if !state.failed_issues.is_empty() {
                            info!("Retrying to fetch failed issues: {:?}", state.failed_issues,);
                        }
                        if !state.failed_pulls.is_empty() {
                            info!("Retrying to fetch failed PRs: {:?}", state.failed_pulls,);
                        }
                        Some(state)
                    }
                    _ => {
                        warn!("BackupState version {} is unknown.", state.version);
                        None
                    }
                },
                Err(e) => {
                    warn!(
                        "BackupState file {} could not be deserialized: {}",
                        path.display(),
                        e
                    );
                    None
                }
            }
        }
        Err(e) => {
            info!(
                "BackupState file {} could not be found: {}",
                path.display(),
                e
            );
            None
        }
    }
}

fn personal_access_token(args: Args) -> Option<String> {
    if let Some(pat) = args.personal_access_token {
        info!("Using the GitHub personal access token specified on the command line");
        return Some(pat);
    } else if let Some(pat_file) = args.personal_access_token_file {
        info!(
            "Reading the GitHub personal access token from '{}'",
            pat_file.display()
        );
        match fs::read_to_string(pat_file.clone()) {
            Ok(pat) => {
                return Some(pat.trim().to_string());
            }
            Err(e) => {
                error!(
                    "Could not read GitHub personal access token from '{}': {}",
                    pat_file.display(),
                    e
                );
                return None;
            }
        }
    }
    None
}

/// Names the issues and PRs that could not be fetched, as in "Failed to fetch
/// issues 1, 2 and PRs 3".
fn failed_issues_pulls_message(failed_issues: &[u64], failed_pulls: &[u64]) -> String {
    let list = |label: &str, numbers: &[u64]| {
        let numbers: Vec<String> = numbers.iter().map(u64::to_string).collect();
        format!("{label} {}", numbers.join(", "))
    };
    let mut failed = vec![];
    if !failed_issues.is_empty() {
        failed.push(list("issues", failed_issues));
    }
    if !failed_pulls.is_empty() {
        failed.push(list("PRs", failed_pulls));
    }
    format!("Failed to fetch {}", failed.join(" and "))
}

/// Once the issues and PRs are fetched and written, writes the state for the
/// next run and returns the exit code. `written_anything` is whether any
/// issue or PR was written.
fn finish(
    fetched: Result<FetchResult, octocrab::Error>,
    written_anything: bool,
    start_time: DateTime<Utc>,
    destination: PathBuf,
) -> u8 {
    let FetchResult {
        failed_issues,
        failed_pulls,
        failed_changed,
    } = match fetched {
        Ok(result) => result,
        Err(e) => {
            // There was an error preventing us from loading any issues or
            // PRs, exit with `API_ERROR`:
            error!("Error loading issues and pulls: {}", e);
            return EXIT_API_ERROR;
        }
    };

    // Without anything written, there is no new state to write, unless the
    // issues and PRs to retry next time changed. Say one of them is gone.
    if written_anything || failed_changed {
        if let Err(e) = write_backup_state(
            start_time,
            &failed_issues,
            &failed_pulls,
            destination.clone(),
        ) {
            error!(
                "Failed to write {} to {}: {}",
                STATE_FILE,
                destination.display(),
                e
            );
            return EXIT_WRITING;
        }
    }

    if !failed_issues.is_empty() || !failed_pulls.is_empty() {
        // There were errors fetching at least some issues or PRs, exit with
        // `API_ERROR`:
        warn!(
            "{}",
            failed_issues_pulls_message(&failed_issues, &failed_pulls)
        );
        return EXIT_API_ERROR;
    }
    if !written_anything {
        info!("No updated issues or pull requests to save.");
    }
    0
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();

    let args: Args = Args::parse();
    info!(
        "Starting backup of {}:{} on GitHub to '{}'",
        args.owner,
        args.repo,
        args.destination.display()
    );

    let pat = match personal_access_token(args.clone()) {
        Some(pat) => pat,
        None => {
            error!("No GitHub personal access token present - exiting.");
            return ExitCode::from(EXIT_NO_PAT);
        }
    };

    let issues_dir = args.destination.join("issues");
    let pulls_dir = args.destination.join("pulls");
    info!(
        "If not existing yet, creating 'issues' and 'pulls' directory as {} and {}",
        issues_dir.display(),
        pulls_dir.display()
    );
    if let Err(e) = fs::create_dir_all(issues_dir.clone()) {
        error!(
            "Could not create 'issues' directory in {}: {}",
            issues_dir.display(),
            e
        );
        return ExitCode::from(EXIT_CREATING_DIRS);
    }
    if let Err(e) = fs::create_dir_all(pulls_dir.clone()) {
        error!(
            "Could not create 'pulls' directory in {}: {}",
            pulls_dir.display(),
            e
        );
        return ExitCode::from(EXIT_CREATING_DIRS);
    }

    let start_time = chrono::Utc::now();
    let last_backup_state: Option<BackupState> = load_backup_state(args.destination.clone());

    let instance = match octocrab::OctocrabBuilder::default()
        .personal_token(pat)
        .build()
    {
        Ok(instance) => instance,
        Err(e) => {
            error!(
                "Could not create Octocrab instance with the supplied personal access token: {}",
                e
            );
            return ExitCode::from(EXIT_CREATING_OCTOCRAB_INSTANCE);
        }
    };
    octocrab::initialise(instance);

    // Fetched issues and PRs are send into this mpsc channel and received by
    // the writer which persist them to the disk.
    let (sender, mut receiver) = mpsc::channel(100);

    let task = task::spawn(async move {
        get_issues_and_pulls(sender, last_backup_state, args.owner, args.repo).await
    });

    let mut written_anything = false;
    while let Some(data) = receiver.recv().await {
        written_anything = true;
        if let Err(e) = write(data.clone(), args.destination.clone()) {
            error!(
                "Could not write {} to {}: {}",
                data,
                args.destination.clone().display(),
                e
            );
            receiver.close();
            return ExitCode::from(EXIT_WRITING);
        }
    }

    match task.await {
        Ok(fetched) => ExitCode::from(finish(
            fetched,
            written_anything,
            start_time,
            args.destination,
        )),
        Err(join_error) => {
            error!("Failed to join task: {:?}", join_error);
            ExitCode::from(EXIT_INTERNAL_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octocrab::models::Event;
    use serde_json::json;

    /// An event type GitHub doesn't send, so octocrab won't learn it either.
    const UNKNOWN_EVENT: &str = "github_metadata_backup_test_unknown_event";

    /// The event types of parsed entries, and None for skipped ones.
    fn event_types(entries: &[TimelineEntry]) -> Vec<Option<Event>> {
        entries
            .iter()
            .map(|entry| match entry {
                TimelineEntry::Event(e) => Some(e.event.clone()),
                TimelineEntry::Skipped(_) => None,
            })
            .collect()
    }

    #[test]
    fn unknown_event_types_are_replaced_by_a_skipped_event() {
        let raw = vec![
            json!({"event": "labeled", "label": {"name": "Bug", "color": "ff0000"}}),
            json!({"event": UNKNOWN_EVENT, "id": 7, "actor": null,
                   "created_at": "2026-12-01T10:00:00Z"}),
            json!({"event": "closed", "state_reason": null}),
        ];
        let entries = parse_timeline_events(raw, 1992);
        assert_eq!(
            event_types(&entries),
            vec![Some(Event::Labeled), None, Some(Event::Closed)]
        );
        assert_eq!(
            serde_json::to_value(&entries[1]).unwrap(),
            json!({"event": "github-metadata-backup:skipped", "skipped_event": UNKNOWN_EVENT,
                   "id": 7, "created_at": "2026-12-01T10:00:00Z"})
        );
    }

    #[test]
    fn events_without_a_type_are_replaced_by_a_skipped_event() {
        let raw = vec![json!({"id": 1}), json!({"event": "merged"})];
        let entries = parse_timeline_events(raw, 1);
        assert_eq!(event_types(&entries), vec![None, Some(Event::Merged)]);
        assert_eq!(
            serde_json::to_value(&entries[0]).unwrap(),
            json!({"event": "github-metadata-backup:skipped", "id": 1})
        );
    }

    #[test]
    fn parsed_events_serialize_like_the_typed_route() {
        // Events that parse must be written exactly as before, so downstream
        // readers of the backups see no format change.
        let raw = vec![
            json!({"event": "reviewed", "id": 5, "body": null, "state": "approved",
                   "user": {"login": "a", "id": 1, "node_id": "n", "avatar_url": "https://a/a",
                            "gravatar_id": "", "url": "https://a/u", "html_url": "https://a/h",
                            "followers_url": "https://a/f", "following_url": "https://a/f{/o}",
                            "gists_url": "https://a/g{/g}", "starred_url": "https://a/s{/o}{/r}",
                            "subscriptions_url": "https://a/s", "organizations_url": "https://a/o",
                            "repos_url": "https://a/r", "events_url": "https://a/e{/p}",
                            "received_events_url": "https://a/re", "type": "User",
                            "site_admin": false}}),
            json!({"event": "merged", "id": 6, "commit_id": null}),
        ];
        let typed: Vec<models::timelines::TimelineEvent> =
            serde_json::from_value(serde_json::Value::Array(raw.clone())).unwrap();
        assert_eq!(
            serde_json::to_string(&parse_timeline_events(raw, 1)).unwrap(),
            serde_json::to_string(&typed).unwrap()
        );
    }

    mod against_a_fake_github {
        use super::*;
        use crate::fake_github::*;
        use std::collections::HashMap;

        fn owner() -> String {
            OWNER.to_string()
        }

        fn repo() -> String {
            REPO.to_string()
        }

        fn ids<T: serde::Serialize>(items: &[T]) -> Vec<u64> {
            items
                .iter()
                .map(|i| serde_json::to_value(i).unwrap()["id"].as_u64().unwrap())
                .collect()
        }

        #[tokio::test]
        async fn the_timeline_is_read_page_by_page() {
            let github = FakeGitHub::start().await;
            github.add_issues([1]);
            github.set_timeline(1, (0..250).map(event_json).collect());

            let events = get_timeline(1, owner(), repo()).await.unwrap();
            assert_eq!(ids(&events), (0..250).collect::<Vec<_>>());
            assert_eq!(github.count(&timeline_path(1)).await, 3);
        }

        #[tokio::test]
        async fn review_comments_are_read_page_by_page() {
            let github = FakeGitHub::start().await;
            github.add_pulls([1]);
            github.set_comments(1, (0..150).map(comment_json).collect());

            let comments = get_pull_comments(1, owner(), repo()).await.unwrap();
            assert_eq!(ids(&comments), (0..150).collect::<Vec<_>>());
            assert_eq!(github.count(&comments_path(1)).await, 2);
        }

        #[tokio::test]
        async fn a_github_error_is_retried_once_after_checking_the_rate_limit() {
            let github = FakeGitHub::start().await;
            github.add_pulls([1]);
            github.add_issues([2]);
            let list_path = format!("/repos/{OWNER}/{REPO}/issues");

            // One failure is retried, after a look at the rate limit.
            github.fail(timeline_path(1), 1);
            assert!(get_timeline_page(1, 1, owner(), repo(), 0).await.is_ok());
            github.fail(comments_path(1), 1);
            assert!(get_pull_comments_page(1, 1, owner(), repo(), 0)
                .await
                .is_ok());
            github.fail(pull_path(1), 1);
            assert!(get_pull_body(1, owner(), repo(), 0).await.is_ok());
            github.fail(issue_path(2), 1);
            assert!(fetch_issue(2, owner(), repo(), 0).await.is_ok());
            github.fail(&list_path, 1);
            assert!(get_issue_page(1, None, owner(), repo(), 0).await.is_ok());
            assert_eq!(github.count("/rate_limit").await, 5);

            // A second failure is returned.
            github.fail(timeline_path(1), 2);
            assert!(get_timeline_page(1, 1, owner(), repo(), 0).await.is_err());
            github.fail(comments_path(1), 2);
            assert!(get_pull_comments_page(1, 1, owner(), repo(), 0)
                .await
                .is_err());
            github.fail(pull_path(1), 2);
            assert!(get_pull_body(1, owner(), repo(), 0).await.is_err());
            github.fail(issue_path(2), 2);
            assert!(fetch_issue(2, owner(), repo(), 0).await.is_err());
            github.fail(&list_path, 2);
            assert!(get_issue_page(1, None, owner(), repo(), 0).await.is_err());
            assert_eq!(github.count("/rate_limit").await, 10);

            for path in [
                timeline_path(1),
                comments_path(1),
                pull_path(1),
                issue_path(2),
            ] {
                assert_eq!(github.count(&path).await, 4, "{path}");
            }
            assert_eq!(github.count(&list_path).await, 4);
        }

        #[tokio::test]
        async fn a_full_backup_lists_everything_by_creation_and_an_incremental_one_by_update() {
            let github = FakeGitHub::start().await;
            let since = epoch();
            get_issue_page(1, None, owner(), repo(), 0).await.unwrap();
            get_issue_page(2, Some(since), owner(), repo(), 0)
                .await
                .unwrap();

            let queries = github
                .queries(&format!("/repos/{OWNER}/{REPO}/issues"))
                .await;
            let query = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            };
            assert_eq!(
                queries,
                vec![
                    query(&[
                        ("per_page", "100"),
                        ("page", "1"),
                        ("direction", "asc"),
                        ("sort", "created"),
                        ("state", "all"),
                        ("since", "1970-01-02T00:00:00Z"),
                    ]),
                    query(&[
                        ("per_page", "100"),
                        ("page", "2"),
                        ("direction", "desc"),
                        ("sort", "updated"),
                        ("state", "all"),
                        ("since", "2020-01-01T00:00:00Z"),
                    ]),
                ]
            );
        }

        /// Runs `get_issues_and_pulls()` and returns what it sent to be
        /// written, by number.
        async fn backup(
            state: Option<BackupState<'static>>,
        ) -> (Vec<(u64, EntryWithMetadata)>, FetchResult) {
            let (sender, mut receiver) = mpsc::channel(1000);
            let result = get_issues_and_pulls(sender, state, owner(), repo())
                .await
                .unwrap();
            let mut entries = vec![];
            while let Ok(entry) = receiver.try_recv() {
                let number = match &entry {
                    EntryWithMetadata::Issue(i) => i.issue.number,
                    EntryWithMetadata::Pull(p) => p.pull.number,
                };
                entries.push((number, entry));
            }
            (entries, result)
        }

        fn numbers(entries: &[(u64, EntryWithMetadata)]) -> Vec<u64> {
            entries.iter().map(|(n, _)| *n).collect()
        }

        fn state(
            last_backup: DateTime<Utc>,
            failed_issues: Vec<u64>,
            failed_pulls: Vec<u64>,
        ) -> Option<BackupState<'static>> {
            Some(BackupState {
                version: STATE_VERSION,
                last_backup,
                failed_issues: Cow::Owned(failed_issues),
                failed_pulls: Cow::Owned(failed_pulls),
            })
        }

        #[tokio::test]
        async fn issues_and_pulls_are_fetched_with_their_metadata() {
            let github = FakeGitHub::start().await;
            github.add_issues([1, 3]);
            github.add_pulls([2]);
            github.set_timeline(1, (0..3).map(event_json).collect());
            github.set_timeline(2, (0..2).map(event_json).collect());
            github.set_comments(2, (0..4).map(comment_json).collect());

            let (entries, result) = backup(None).await;
            assert_eq!(numbers(&entries), vec![1, 2, 3]);
            match &entries[..] {
                [(_, EntryWithMetadata::Issue(one)), (_, EntryWithMetadata::Pull(two)), (_, EntryWithMetadata::Issue(three))] =>
                {
                    assert_eq!(one.events.len(), 3);
                    assert_eq!(two.events.len(), 2);
                    assert_eq!(two.comments.len(), 4);
                    assert_eq!(three.events.len(), 0);
                }
                _ => panic!("expected an issue, a pull and an issue"),
            }
            assert!(result.failed_issues.is_empty());
            assert!(result.failed_pulls.is_empty());
            assert!(!result.failed_changed);
            // The issues come with the list, only pulls are fetched again.
            assert_eq!(github.count(&issue_path(1)).await, 0);
            assert_eq!(github.count(&pull_path(2)).await, 1);
        }

        #[tokio::test]
        async fn every_page_of_the_issue_list_is_fetched() {
            let github = FakeGitHub::start().await;
            github.add_issues(1..=250);

            let (entries, _) = backup(None).await;
            assert_eq!(numbers(&entries), (1..=250).collect::<Vec<_>>());
        }

        #[tokio::test]
        async fn what_fails_is_recorded_and_the_rest_is_fetched() {
            let github = FakeGitHub::start().await;
            github.add_issues([1, 3]);
            github.add_pulls([2, 4]);
            github.fail(timeline_path(1), 2);
            github.fail(comments_path(2), 2);

            let (entries, result) = backup(None).await;
            assert_eq!(numbers(&entries), vec![3, 4]);
            assert_eq!(result.failed_issues, vec![1]);
            assert_eq!(result.failed_pulls, vec![2]);
            assert!(result.failed_changed);
        }

        #[tokio::test]
        async fn what_failed_last_run_is_retried_once() {
            let github = FakeGitHub::start().await;
            github.add_issues([1, 3, 5]);
            github.add_pulls([2, 4]);
            // 3 and 4 were updated since the last backup, so they are listed.
            let last_backup = created_at(100);
            github.set_updated_at(3, created_at(101));
            github.set_updated_at(4, created_at(102));

            // 1 is in the state twice, as older versions could write it.
            let (entries, result) = backup(state(last_backup, vec![1, 3, 1], vec![2, 4])).await;
            let mut fetched = numbers(&entries);
            fetched.sort();
            assert_eq!(fetched, vec![1, 2, 3, 4]);
            assert!(result.failed_issues.is_empty());
            assert!(result.failed_pulls.is_empty());
            assert!(result.failed_changed);
            for number in 1..=4 {
                assert_eq!(github.count(&timeline_path(number)).await, 1, "#{number}");
            }
            // Issue 1 isn't in the list, so it is fetched on its own.
            assert_eq!(github.count(&issue_path(1)).await, 1);
            assert_eq!(github.count(&issue_path(3)).await, 0);
        }

        #[tokio::test]
        async fn a_change_in_only_the_failed_issues_or_pulls_is_a_change() {
            let github = FakeGitHub::start().await;
            github.add_pulls([2]);
            github.fail(pull_path(2), 2);
            let (_, result) = backup(None).await;
            assert!(result.failed_changed);

            // #1 fails again, #2 is new.
            github.add_issues([1]);
            github.fail(timeline_path(1), 2);
            github.fail(pull_path(2), 2);
            let (_, result) = backup(state(epoch(), vec![1], vec![])).await;
            assert!(result.failed_changed);

            // #2 fails again, #1 is new.
            github.fail(timeline_path(1), 2);
            github.fail(pull_path(2), 2);
            let (_, result) = backup(state(epoch(), vec![], vec![2])).await;
            assert!(result.failed_changed);
        }

        #[tokio::test]
        async fn what_fails_again_stays_failed() {
            let github = FakeGitHub::start().await;
            github.add_issues([1]);
            github.add_pulls([2]);
            github.fail(timeline_path(1), 2);
            github.fail(pull_path(2), 2);

            let (entries, result) = backup(state(created_at(100), vec![1], vec![2])).await;
            assert!(entries.is_empty());
            assert_eq!(result.failed_issues, vec![1]);
            assert_eq!(result.failed_pulls, vec![2]);
            assert!(!result.failed_changed);
        }
    }

    mod files {
        use super::*;
        use crate::fake_github::{issue_json, pull_json};
        use tempfile::TempDir;

        fn backup_dir() -> TempDir {
            let dir = TempDir::new().unwrap();
            fs::create_dir(dir.path().join("issues")).unwrap();
            fs::create_dir(dir.path().join("pulls")).unwrap();
            dir
        }

        fn read_json(path: PathBuf) -> serde_json::Value {
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        }

        #[test]
        fn issues_and_pulls_are_written_to_their_directories() {
            let dir = backup_dir();
            let issue = serde_json::from_value(issue_json(7, false, Utc::now())).unwrap();
            let pull = serde_json::from_value(pull_json(8)).unwrap();
            write(
                EntryWithMetadata::Issue(IssueWithMetadata::new(issue, vec![])),
                dir.path().to_path_buf(),
            )
            .unwrap();
            write(
                EntryWithMetadata::Pull(PullWithMetadata::new(pull, vec![], vec![])),
                dir.path().to_path_buf(),
            )
            .unwrap();

            let issue = read_json(dir.path().join("issues/7.json"));
            assert_eq!(issue["type"], "issue");
            assert_eq!(issue["issue"]["number"], 7);
            let pull = read_json(dir.path().join("pulls/8.json"));
            assert_eq!(pull["type"], "pull");
            assert_eq!(pull["pull"]["number"], 8);
        }

        #[test]
        fn writing_without_the_directories_fails() {
            let dir = TempDir::new().unwrap();
            let issue = serde_json::from_value(issue_json(7, false, Utc::now())).unwrap();
            let result = write(
                EntryWithMetadata::Issue(IssueWithMetadata::new(issue, vec![])),
                dir.path().to_path_buf(),
            );
            assert!(matches!(result, Err(WriteError::IoError(_))));
        }

        #[test]
        fn the_state_is_read_back_as_written() {
            let dir = TempDir::new().unwrap();
            let start = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
            write_backup_state(start, &[1, 3], &[2], dir.path().to_path_buf()).unwrap();

            let state = load_backup_state(dir.path().to_path_buf()).unwrap();
            assert_eq!(state.version, STATE_VERSION);
            assert_eq!(state.last_backup, start);
            assert_eq!(&*state.failed_issues, &[1, 3]);
            assert_eq!(&*state.failed_pulls, &[2]);
        }

        #[test]
        fn writing_the_state_to_a_missing_directory_fails() {
            let dir = TempDir::new().unwrap();
            let result = write_backup_state(Utc::now(), &[], &[], dir.path().join("missing"));
            assert!(matches!(result, Err(WriteError::IoError(_))));
        }

        fn load(contents: &str) -> Option<BackupState<'static>> {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join(STATE_FILE), contents).unwrap();
            load_backup_state(dir.path().to_path_buf())
        }

        #[test]
        fn a_version_1_state_is_read() {
            let state = load(r#"{"version": 1, "last_backup": "2026-12-01T10:00:00Z"}"#).unwrap();
            assert_eq!(state.version, 1);
            assert!(state.failed_issues.is_empty());
        }

        #[test]
        fn a_state_that_cannot_be_used_means_a_full_backup() {
            assert!(load(r#"{"version": 3, "last_backup": "2026-12-01T10:00:00Z"}"#).is_none());
            assert!(load(r#"{"version": 0, "last_backup": "2026-12-01T10:00:00Z"}"#).is_none());
            assert!(load("not json").is_none());
            assert!(load_backup_state(TempDir::new().unwrap().path().to_path_buf()).is_none());
        }

        fn args(token: Option<&str>, token_file: Option<PathBuf>) -> Args {
            Args {
                owner: "o".to_string(),
                repo: "r".to_string(),
                personal_access_token: token.map(str::to_string),
                personal_access_token_file: token_file,
                destination: PathBuf::from("d"),
            }
        }

        #[test]
        fn the_token_comes_from_the_command_line_or_a_file() {
            assert_eq!(
                personal_access_token(args(Some("tok"), None)).as_deref(),
                Some("tok")
            );

            let dir = TempDir::new().unwrap();
            let file = dir.path().join("pat.sec");
            fs::write(&file, "  ghp_secret\n").unwrap();
            assert_eq!(
                personal_access_token(args(None, Some(file))).as_deref(),
                Some("ghp_secret")
            );

            assert_eq!(
                personal_access_token(args(None, Some(dir.path().join("missing")))),
                None
            );
            assert_eq!(personal_access_token(args(None, None)), None);
        }
    }

    #[test]
    fn the_warning_names_what_failed() {
        assert_eq!(
            failed_issues_pulls_message(&[1, 2], &[3]),
            "Failed to fetch issues 1, 2 and PRs 3"
        );
        assert_eq!(
            failed_issues_pulls_message(&[4], &[]),
            "Failed to fetch issues 4"
        );
        assert_eq!(
            failed_issues_pulls_message(&[], &[5, 6]),
            "Failed to fetch PRs 5, 6"
        );
    }

    #[test]
    fn every_exit_code_means_one_thing() {
        let mut codes = vec![
            EXIT_CREATING_DIRS,
            EXIT_CREATING_OCTOCRAB_INSTANCE,
            EXIT_API_ERROR,
            EXIT_WRITING,
            EXIT_NO_PAT,
            EXIT_INTERNAL_ERROR,
        ];
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), 6);
        // 0 is success.
        assert!(!codes.contains(&0));
    }

    mod finishing {
        use super::*;
        use crate::fake_github::*;
        use tempfile::TempDir;

        fn fetched(
            failed_issues: Vec<u64>,
            failed_pulls: Vec<u64>,
        ) -> Result<FetchResult, octocrab::Error> {
            Ok(FetchResult {
                failed_issues,
                failed_pulls,
                failed_changed: false,
            })
        }

        fn start_time() -> DateTime<Utc> {
            Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()
        }

        fn state_in(dir: &TempDir) -> Option<BackupState<'static>> {
            load_backup_state(dir.path().to_path_buf())
        }

        #[test]
        fn a_backup_without_failures_writes_the_state_and_succeeds() {
            let dir = TempDir::new().unwrap();
            let code = finish(
                fetched(vec![], vec![]),
                true,
                start_time(),
                dir.path().into(),
            );
            assert_eq!(code, 0);
            let state = state_in(&dir).unwrap();
            assert_eq!(state.last_backup, start_time());
            assert!(state.failed_issues.is_empty());
            assert!(state.failed_pulls.is_empty());
        }

        #[test]
        fn failures_are_written_to_the_state_and_exit_with_an_api_error() {
            for (issues, pulls) in [(vec![1], vec![]), (vec![], vec![2]), (vec![1], vec![2])] {
                let dir = TempDir::new().unwrap();
                let code = finish(
                    fetched(issues.clone(), pulls.clone()),
                    true,
                    start_time(),
                    dir.path().into(),
                );
                assert_eq!(code, EXIT_API_ERROR);
                let state = state_in(&dir).unwrap();
                assert_eq!(&*state.failed_issues, &issues[..]);
                assert_eq!(&*state.failed_pulls, &pulls[..]);
            }
        }

        #[test]
        fn nothing_written_leaves_the_state_alone() {
            let dir = TempDir::new().unwrap();
            assert_eq!(
                finish(
                    fetched(vec![], vec![]),
                    false,
                    start_time(),
                    dir.path().into()
                ),
                0
            );
            assert!(state_in(&dir).is_none());

            for (issues, pulls) in [(vec![1], vec![]), (vec![], vec![2])] {
                let code = finish(
                    fetched(issues, pulls),
                    false,
                    start_time(),
                    dir.path().into(),
                );
                assert_eq!(code, EXIT_API_ERROR);
                assert!(state_in(&dir).is_none());
            }
        }

        #[test]
        fn a_change_in_what_to_retry_is_written_though_nothing_else_is() {
            let dir = TempDir::new().unwrap();
            let fetched = Ok(FetchResult {
                failed_issues: vec![],
                failed_pulls: vec![2],
                failed_changed: true,
            });
            let code = finish(fetched, false, start_time(), dir.path().into());
            assert_eq!(code, EXIT_API_ERROR);
            let state = state_in(&dir).unwrap();
            assert!(state.failed_issues.is_empty());
            assert_eq!(&*state.failed_pulls, &[2]);
        }

        #[test]
        fn a_state_that_cannot_be_written_exits_with_a_write_error() {
            let dir = TempDir::new().unwrap();
            let missing = dir.path().join("missing");
            assert_eq!(
                finish(fetched(vec![], vec![]), true, start_time(), missing.clone()),
                EXIT_WRITING
            );
            assert_eq!(
                finish(fetched(vec![1], vec![]), true, start_time(), missing),
                EXIT_WRITING
            );
        }

        #[tokio::test]
        async fn a_failed_issue_list_exits_with_an_api_error_and_leaves_the_state_alone() {
            let github = FakeGitHub::start().await;
            github.fail(format!("/repos/{OWNER}/{REPO}/issues"), 2);
            let (sender, _receiver) = mpsc::channel(1);
            let result =
                get_issues_and_pulls(sender, None, OWNER.to_string(), REPO.to_string()).await;
            assert!(result.is_err());

            let dir = TempDir::new().unwrap();
            assert_eq!(
                finish(result, true, start_time(), dir.path().into()),
                EXIT_API_ERROR
            );
            assert!(state_in(&dir).is_none());
        }
    }

    mod rate_limit {
        use super::*;
        use crate::fake_github::*;

        fn unix_now() -> u64 {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        }

        /// Waits on the rate limit, but fails the test instead of waiting for
        /// longer than `seconds`.
        async fn wait_at_most(seconds: u64) {
            tokio::time::timeout(Duration::from_secs(seconds), wait_on_ratelimit())
                .await
                .expect("waited on the rate limit for too long")
        }

        #[test]
        fn the_wait_ends_two_seconds_after_the_reset() {
            assert_eq!(seconds_until_reset(1060, 1000), 62);
            assert_eq!(seconds_until_reset(1000, 1000), 2);
            assert_eq!(seconds_until_reset(1000, 1010), 2);
            assert_eq!(seconds_until_reset(0, u64::MAX), 2);
        }

        #[tokio::test]
        async fn requests_left_need_no_wait() {
            let github = FakeGitHub::start().await;
            github.set_rate_limit(vec![1], unix_now() + 3600);
            wait_at_most(1).await;
            assert_eq!(github.count("/rate_limit").await, 1);
        }

        #[tokio::test]
        async fn no_requests_left_wait_until_the_reset() {
            let github = FakeGitHub::start().await;
            github.set_rate_limit(vec![0], unix_now() + 1);
            let start = std::time::Instant::now();
            wait_at_most(10).await;
            // Until the reset, and two seconds longer to be sure.
            assert!(start.elapsed() >= Duration::from_secs(2));
            assert_eq!(github.count("/rate_limit").await, 2);
        }

        #[tokio::test]
        async fn a_reset_that_is_already_past_is_not_waited_for_long() {
            // GitHub's clock and ours are a little apart, or the limit reset
            // just now: GitHub says it resets at a time that already passed.
            let github = FakeGitHub::start().await;
            github.set_rate_limit(vec![0], unix_now() - 10);
            wait_at_most(10).await;
            assert_eq!(github.count("/rate_limit").await, 2);
        }

        #[tokio::test]
        async fn a_failed_rate_limit_request_does_not_end_the_backup() {
            // GitHub has trouble: a request fails, and so does the look at
            // the rate limit before it is retried.
            let github = FakeGitHub::start().await;
            github.add_issues([1, 2]);
            github.fail(timeline_path(1), 1);
            github.fail("/rate_limit", 1);

            let (sender, mut receiver) = mpsc::channel(10);
            let result = get_issues_and_pulls(sender, None, OWNER.to_string(), REPO.to_string())
                .await
                .unwrap();
            assert!(result.failed_issues.is_empty());
            let mut written = vec![];
            while let Ok(EntryWithMetadata::Issue(i)) = receiver.try_recv() {
                written.push(i.issue.number);
            }
            assert_eq!(written, vec![1, 2]);
        }
    }

    mod while_people_use_github {
        use super::*;
        use crate::fake_github::*;

        async fn backup(state: Option<BackupState<'static>>) -> Vec<u64> {
            let (sender, mut receiver) = mpsc::channel(1000);
            get_issues_and_pulls(sender, state, OWNER.to_string(), REPO.to_string())
                .await
                .unwrap();
            let mut numbers = vec![];
            while let Ok(EntryWithMetadata::Issue(i)) = receiver.try_recv() {
                numbers.push(i.issue.number);
            }
            numbers.sort();
            numbers.dedup();
            numbers
        }

        fn since(last_backup: DateTime<Utc>) -> Option<BackupState<'static>> {
            Some(BackupState {
                version: STATE_VERSION,
                last_backup,
                failed_issues: Cow::Borrowed(&[]),
                failed_pulls: Cow::Borrowed(&[]),
            })
        }

        /// Whatever is updated while an incremental backup runs, every issue
        /// is backed up as it was last updated: the ones updated before the
        /// backup started by that backup, and the one updated while it ran
        /// by the next.
        #[tokio::test]
        async fn an_update_during_an_incremental_backup_skips_no_issue() {
            // When the first issue is fetched, the second is updated. 1 is
            // the oldest update and 150 the newest, and 100 per page.
            for (fetched, updated) in [
                (1, 1),
                (1, 150),
                (150, 150),
                (150, 1),
                (100, 101),
                (101, 100),
                (50, 120),
                (120, 50),
            ] {
                let github = FakeGitHub::start().await;
                github.add_issues(1..=150);
                github.update_when_fetched(fetched, updated);

                // All 150 were updated since the last backup.
                let start = Utc::now();
                let first = backup(since(epoch())).await;
                let next = backup(since(start)).await;

                let not_updated: Vec<u64> = (1..=150).filter(|n| *n != updated).collect();
                assert!(
                    not_updated.iter().all(|n| first.contains(n)),
                    "#{fetched} updating #{updated} skipped {:?}",
                    not_updated
                        .iter()
                        .filter(|n| !first.contains(n))
                        .collect::<Vec<_>>()
                );
                assert_eq!(next, vec![updated], "#{fetched} updating #{updated}");
            }
        }

        #[tokio::test]
        async fn an_update_during_a_backup_is_in_the_next_one_when_clocks_are_apart() {
            let github = FakeGitHub::start().await;
            github.add_issues(1..=10);
            // GitHub's clock is 30 seconds behind ours. #10 is updated right
            // after the backup fetched it, a moment after the backup started
            // by our clock, but 30 seconds before by GitHub's.
            github.set_clock_offset(chrono::Duration::seconds(-30));
            github.update_when_fetched(10, 10);

            let start = Utc::now();
            backup(since(epoch())).await;
            assert_eq!(backup(since(start)).await, vec![10]);
        }
    }

    mod gone_from_the_repository {
        use super::*;
        use crate::fake_github::*;

        async fn retry(
            failed_issues: Vec<u64>,
            failed_pulls: Vec<u64>,
        ) -> (Vec<EntryWithMetadata>, FetchResult) {
            let state = Some(BackupState {
                version: STATE_VERSION,
                last_backup: created_at(1000),
                failed_issues: Cow::Owned(failed_issues),
                failed_pulls: Cow::Owned(failed_pulls),
            });
            let (sender, mut receiver) = mpsc::channel(10);
            let result = get_issues_and_pulls(sender, state, OWNER.to_string(), REPO.to_string())
                .await
                .unwrap();
            let mut written = vec![];
            while let Ok(entry) = receiver.try_recv() {
                written.push(entry);
            }
            (written, result)
        }

        #[tokio::test]
        async fn a_listed_issue_or_pull_that_is_not_found_is_retried_next_run() {
            // GitHub can answer 404 for an issue or PR it just created, until
            // it has caught up with itself.
            let github = FakeGitHub::start().await;
            github.add_issues([1]);
            github.add_pulls([2]);
            github.fail_with(timeline_path(1), 2, 404);
            github.fail_with(pull_path(2), 2, 404);

            let (sender, _receiver) = mpsc::channel(10);
            let result = get_issues_and_pulls(sender, None, OWNER.to_string(), REPO.to_string())
                .await
                .unwrap();
            assert_eq!(result.failed_issues, vec![1]);
            assert_eq!(result.failed_pulls, vec![2]);
        }

        #[tokio::test]
        async fn what_failed_last_run_and_was_deleted_since_is_not_retried_again() {
            let github = FakeGitHub::start().await;
            github.add_issues([1]);
            github.add_pulls([2]);
            github.delete(1);
            github.delete(2);

            // #3 never existed: GitHub answers 404 for it.
            let (written, result) = retry(vec![1, 3], vec![2]).await;
            assert!(written.is_empty());
            assert_eq!(result.failed_issues, Vec::<u64>::new());
            assert_eq!(result.failed_pulls, Vec::<u64>::new());
            // So the state is written without them, though nothing else is.
            assert!(result.failed_changed);
        }

        #[tokio::test]
        async fn what_failed_last_run_and_was_transferred_since_is_not_written() {
            let github = FakeGitHub::start().await;
            // #5 is transferred to another repository, where it is #7. This
            // repository has a #7 of its own.
            github.add_issues([5, 7]);
            github.transfer(5, 7);

            let (written, result) = retry(vec![5], vec![]).await;
            let written: Vec<String> = written.iter().map(|e| e.to_string()).collect();
            assert_eq!(written, Vec::<String>::new());
            assert_eq!(result.failed_issues, Vec::<u64>::new());
        }
    }
}
