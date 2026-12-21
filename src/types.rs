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
