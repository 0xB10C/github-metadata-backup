use chrono::{DateTime, Utc};
use clap::Parser;
use octocrab::models::{issues, pulls, timelines};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::error;
use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum WriteError {
    IoError(io::Error),
    JsonSerdeError(serde_json::Error),
}

impl From<io::Error> for WriteError {
    fn from(err: io::Error) -> Self {
        WriteError::IoError(err)
    }
}

impl From<serde_json::Error> for WriteError {
    fn from(err: serde_json::Error) -> Self {
        WriteError::JsonSerdeError(err)
    }
}

impl error::Error for WriteError {}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            WriteError::IoError(e) => write!(f, "WriteError::IoError: {}", e),
            WriteError::JsonSerdeError(e) => write!(f, "WriteError::JsonSerdeError: {}", e),
        }
    }
}

#[derive(Parser, Debug, Clone)]
#[command(author, version, about, long_about = None)]
pub struct Args {
    /// Owner of the repository to backup
    #[arg(short, long)]
    pub owner: String,
    /// Name of the repository to backup
    #[arg(short, long)]
    pub repo: String,
    /// Personal Access Token to the GitHub API supplied via the command line
    #[arg(short, long, group = "pat")]
    pub personal_access_token: Option<String>,
    /// Personal Access Token to the GitHub API read from a file
    #[arg(short = 'f', long, value_name = "PATH", group = "pat")]
    pub personal_access_token_file: Option<PathBuf>,
    /// Destination where the backup should be written to
    #[arg(short, long, value_name = "PATH")]
    pub destination: PathBuf,
}

#[derive(Debug, Clone)]
pub enum EntryWithMetadata {
    Issue(IssueWithMetadata),
    Pull(PullWithMetadata),
}

impl fmt::Display for EntryWithMetadata {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            EntryWithMetadata::Issue(i) => write!(f, "issue #{}", i.issue.number),
            EntryWithMetadata::Pull(p) => write!(f, "pull-request #{}", p.pull.number),
        }
    }
}

/// The `event` of a timeline entry that stands in for an event that was
/// skipped. GitHub's event types are plain words, so the colon keeps this one
/// from ever being mistaken for an event GitHub sends.
pub const SKIPPED_EVENT: &str = "github-metadata-backup:skipped";

/// One entry of an issue's or pull request's timeline, as written to the backup.
#[derive(Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum TimelineEntry {
    /// An event octocrab could parse, written exactly as octocrab serializes it.
    Event(timelines::TimelineEvent),
    /// An event octocrab could not parse, typically of a type it doesn't know yet.
    Skipped(SkippedEvent),
}

/// Stands in for a timeline event that could not be parsed, so a reader of the
/// backup can tell that the timeline is missing an event, and which.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct SkippedEvent {
    /// Always `SKIPPED_EVENT`.
    pub event: &'static str,
    /// The `event` GitHub sent, if it sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_event: Option<String>,
    /// The `id` of the skipped event, if it had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<serde_json::Value>,
    /// The `created_at` of the skipped event, if it had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<serde_json::Value>,
}

impl SkippedEvent {
    pub fn from_raw(raw_event: &serde_json::Value) -> Self {
        let field = |name| raw_event.get(name).filter(|v| !v.is_null()).cloned();
        Self {
            event: SKIPPED_EVENT,
            skipped_event: raw_event
                .get("event")
                .and_then(|e| e.as_str())
                .map(str::to_string),
            id: field("id"),
            created_at: field("created_at"),
        }
    }
}

/// A GitHub Issue with metadata. Can be serialized.
#[derive(Serialize, Debug, Clone)]
pub struct IssueWithMetadata {
    pub r#type: String,
    pub issue: issues::Issue,
    pub events: Vec<TimelineEntry>,
}

impl IssueWithMetadata {
    pub fn new(issue: issues::Issue, events: Vec<TimelineEntry>) -> Self {
        Self {
            r#type: "issue".to_string(),
            issue,
            events,
        }
    }
}

/// A GitHub Pull-Request with metadata. Can be serialized.
#[derive(Serialize, Debug, Clone)]
pub struct PullWithMetadata {
    pub r#type: String,
    pub pull: pulls::PullRequest,
    pub events: Vec<TimelineEntry>,
    pub comments: Vec<pulls::Comment>,
}

impl PullWithMetadata {
    pub fn new(
        pull: pulls::PullRequest,
        events: Vec<TimelineEntry>,
        comments: Vec<pulls::Comment>,
    ) -> Self {
        Self {
            r#type: "pull".to_string(),
            pull,
            events,
            comments,
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct BackupState<'a> {
    /// Version of the BackupState
    pub version: u32,
    /// UTC Unix timestamp when the last backup was completed.
    pub last_backup: DateTime<Utc>,
    /// Failed issues on last run, to be retried.
    #[serde(default = "failed_issues_default")]
    pub failed_issues: Cow<'a, [u64]>,
    /// Failed pull requests on last run, to be retried.
    // Serde default value provided for compatibility / upgrade path
    // from state version 1.
    #[serde(default = "failed_pulls_default")]
    pub failed_pulls: Cow<'a, [u64]>,
}

// Serde default value generator provided for compatibility / upgrade
// path from state version 1.
fn failed_issues_default() -> Cow<'static, [u64]> {
    Cow::Borrowed(&[])
}

// Serde default value generator provided for compatibility / upgrade
// path from state version 1.
fn failed_pulls_default() -> Cow<'static, [u64]> {
    Cow::Borrowed(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Issue #19 and pull request #18 of this repository, as GitHub's API
    /// returns them.
    fn issue() -> issues::Issue {
        serde_json::from_str(include_str!("../testdata/issue.json")).unwrap()
    }

    fn pull() -> pulls::PullRequest {
        serde_json::from_str(include_str!("../testdata/pull.json")).unwrap()
    }

    #[test]
    fn skipped_event_keeps_the_event_type_id_and_created_at() {
        let raw = json!({"event": "some_new_event", "id": 42, "node_id": "x",
                         "created_at": "2026-12-01T10:00:00Z", "actor": {"login": "a"}});
        assert_eq!(
            serde_json::to_value(SkippedEvent::from_raw(&raw)).unwrap(),
            json!({"event": SKIPPED_EVENT, "skipped_event": "some_new_event",
                   "id": 42, "created_at": "2026-12-01T10:00:00Z"})
        );
    }

    #[test]
    fn skipped_event_leaves_out_what_is_missing_or_null() {
        for raw in [
            json!({}),
            json!({"event": null, "id": null, "created_at": null}),
            json!([1, 2]),
            json!("labeled"),
        ] {
            assert_eq!(
                serde_json::to_value(SkippedEvent::from_raw(&raw)).unwrap(),
                json!({"event": SKIPPED_EVENT}),
                "for {raw}"
            );
        }
    }

    #[test]
    fn skipped_event_ignores_an_event_type_that_is_not_a_string() {
        let skipped = SkippedEvent::from_raw(&json!({"event": 5, "id": "abc"}));
        assert_eq!(skipped.skipped_event, None);
        assert_eq!(skipped.id, Some(json!("abc")));
    }

    #[test]
    fn the_skipped_event_type_cannot_be_a_github_event_type() {
        // GitHub's event types are snake_case words. The marker has to stay
        // outside that space, or it could collide with a real event one day.
        assert!(SKIPPED_EVENT
            .chars()
            .any(|c| !(c.is_ascii_lowercase() || c == '_')));
    }

    #[test]
    fn a_skipped_timeline_entry_serializes_without_a_wrapper() {
        let entry = TimelineEntry::Skipped(SkippedEvent::from_raw(&json!({"event": "x"})));
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            json!({"event": SKIPPED_EVENT, "skipped_event": "x"})
        );
    }

    #[test]
    fn issue_files_are_tagged_as_issues() {
        let value = serde_json::to_value(IssueWithMetadata::new(issue(), vec![])).unwrap();
        assert_eq!(value["type"], "issue");
        assert_eq!(value["issue"]["number"], 19);
        assert_eq!(value["events"], json!([]));
        assert_eq!(value.as_object().unwrap().len(), 3);
    }

    #[test]
    fn pull_files_are_tagged_as_pulls() {
        let value = serde_json::to_value(PullWithMetadata::new(pull(), vec![], vec![])).unwrap();
        assert_eq!(value["type"], "pull");
        assert_eq!(value["pull"]["number"], 18);
        assert_eq!(value["events"], json!([]));
        assert_eq!(value["comments"], json!([]));
        assert_eq!(value.as_object().unwrap().len(), 4);
    }

    #[test]
    fn entries_display_as_their_kind_and_number() {
        let issue = EntryWithMetadata::Issue(IssueWithMetadata::new(issue(), vec![]));
        let pull = EntryWithMetadata::Pull(PullWithMetadata::new(pull(), vec![], vec![]));
        assert_eq!(issue.to_string(), "issue #19");
        assert_eq!(pull.to_string(), "pull-request #18");
    }

    #[test]
    fn write_errors_wrap_and_display_their_cause() {
        let io = WriteError::from(io::Error::new(io::ErrorKind::NotFound, "gone"));
        assert!(matches!(io, WriteError::IoError(_)));
        assert_eq!(io.to_string(), "WriteError::IoError: gone");

        let serde_error = serde_json::from_str::<u32>("x").unwrap_err();
        let message = serde_error.to_string();
        let json = WriteError::from(serde_error);
        assert!(matches!(json, WriteError::JsonSerdeError(_)));
        assert_eq!(
            json.to_string(),
            format!("WriteError::JsonSerdeError: {message}")
        );
    }

    #[test]
    fn a_version_1_state_has_no_failed_issues_or_pulls() {
        let state: BackupState =
            serde_json::from_str(r#"{"version": 1, "last_backup": "2026-12-01T10:00:00Z"}"#)
                .unwrap();
        assert_eq!(state.version, 1);
        assert_eq!(
            state.last_backup,
            "2026-12-01T10:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert!(state.failed_issues.is_empty());
        assert!(state.failed_pulls.is_empty());
    }

    #[test]
    fn the_state_round_trips() {
        let state = BackupState {
            version: 2,
            last_backup: "2026-12-01T10:00:00Z".parse().unwrap(),
            failed_issues: Cow::Owned(vec![3, 1]),
            failed_pulls: Cow::Owned(vec![2]),
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(
            json,
            json!({"version": 2, "last_backup": "2026-12-01T10:00:00Z",
                   "failed_issues": [3, 1], "failed_pulls": [2]})
        );
        let read: BackupState = serde_json::from_value(json).unwrap();
        assert_eq!(read.version, 2);
        assert_eq!(read.last_backup, state.last_backup);
        assert_eq!(&*read.failed_issues, &[3, 1]);
        assert_eq!(&*read.failed_pulls, &[2]);
    }

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(["github-metadata-backup"].iter().chain(args))
    }

    #[test]
    fn args_take_a_token_on_the_command_line_or_from_a_file() {
        let args = parse(&["-o", "bitcoin", "-r", "bitcoin", "-d", "out", "-p", "tok"]).unwrap();
        assert_eq!(args.owner, "bitcoin");
        assert_eq!(args.repo, "bitcoin");
        assert_eq!(args.destination, PathBuf::from("out"));
        assert_eq!(args.personal_access_token.as_deref(), Some("tok"));
        assert_eq!(args.personal_access_token_file, None);

        let args = parse(&[
            "--owner",
            "o",
            "--repo",
            "r",
            "--destination",
            "d",
            "--personal-access-token-file",
            "pat.txt",
        ])
        .unwrap();
        assert_eq!(args.personal_access_token, None);
        assert_eq!(
            args.personal_access_token_file,
            Some(PathBuf::from("pat.txt"))
        );
    }

    #[test]
    fn args_reject_a_token_given_both_ways() {
        let error = parse(&["-o", "o", "-r", "r", "-d", "d", "-p", "t", "-f", "f"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn args_need_owner_repo_and_destination() {
        for missing in [
            &["-r", "r", "-d", "d"][..],
            &["-o", "o", "-d", "d"][..],
            &["-o", "o", "-r", "r"][..],
        ] {
            let error = parse(missing).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "for {missing:?}"
            );
        }
    }
}
