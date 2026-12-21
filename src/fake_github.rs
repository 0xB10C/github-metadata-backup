//! A fake of the parts of GitHub's REST API the backup uses, for tests.
//!
//! It serves issues, pull requests, their timelines and review comments from
//! memory, pages them like GitHub does, and can fail requests or change issues
//! while a backup is running.

use chrono::{DateTime, Duration, TimeZone, Utc};
use octocrab::service::middleware::retry::RetryConfig;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

pub const OWNER: &str = "owner";
pub const REPO: &str = "repo";
/// Where transferred issues end up.
pub const OTHER_REPO: &str = "other";

/// Only one test at a time can talk to a fake GitHub: octocrab's instance,
/// which the backup uses, is global.
static GITHUB: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct FakeGitHub {
    pub server: MockServer,
    state: Arc<Mutex<State>>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

#[derive(Default)]
struct State {
    /// Issues and pull requests by number, as the issue list returns them.
    entries: BTreeMap<u64, Entry>,
    timelines: HashMap<u64, Vec<Value>>,
    comments: HashMap<u64, Vec<Value>>,
    /// How often requests to a path still fail, and with which status.
    failures: HashMap<String, (u32, u16)>,
    /// When the timeline of the key is fetched, the issue or pull request of
    /// the value is updated: the backup is running while people use GitHub.
    updates: HashMap<u64, u64>,
    /// The `remaining` of the next answers to /rate_limit, then 5000.
    rate_limit_remaining: Vec<usize>,
    rate_limit_reset: u64,
    /// How far GitHub's clock is ahead of ours, or behind if negative.
    clock_offset: Duration,
    /// Deleted issues and pull requests, which GitHub answers with 410 Gone.
    deleted: HashSet<u64>,
    /// Issues transferred to OTHER_REPO, by their number here and there.
    transferred: HashMap<u64, u64>,
}

#[derive(Clone, Copy)]
struct Entry {
    is_pull: bool,
    updated_at: DateTime<Utc>,
}

/// When the fake's issues were created. Issue `n` is created `n` minutes
/// after this.
pub fn epoch() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2020, 1, 1, 0, 0, 0).unwrap()
}

impl FakeGitHub {
    pub async fn start() -> Self {
        let lock = GITHUB.lock().await;
        let server = MockServer::start().await;
        let state = Arc::new(Mutex::new(State::default()));
        Mock::given(wiremock::matchers::any())
            .respond_with(Responder {
                state: state.clone(),
                base: server.uri(),
            })
            .mount(&server)
            .await;
        octocrab::initialise(
            octocrab::OctocrabBuilder::default()
                .base_uri(server.uri())
                .unwrap()
                // The backup's own retries are under test, not octocrab's.
                .add_retry_config(RetryConfig::None)
                .build()
                .unwrap(),
        );
        Self {
            server,
            state,
            _lock: lock,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Adds issues, last updated when they were created.
    pub fn add_issues(&self, numbers: impl IntoIterator<Item = u64>) {
        self.add(numbers, false);
    }

    /// Adds pull requests, last updated when they were created.
    pub fn add_pulls(&self, numbers: impl IntoIterator<Item = u64>) {
        self.add(numbers, true);
    }

    fn add(&self, numbers: impl IntoIterator<Item = u64>, is_pull: bool) {
        let mut state = self.state();
        for number in numbers {
            let updated_at = created_at(number);
            state.entries.insert(
                number,
                Entry {
                    is_pull,
                    updated_at,
                },
            );
        }
    }

    pub fn set_updated_at(&self, number: u64, updated_at: DateTime<Utc>) {
        self.state().entries.get_mut(&number).unwrap().updated_at = updated_at;
    }

    pub fn set_timeline(&self, number: u64, events: Vec<Value>) {
        self.state().timelines.insert(number, events);
    }

    /// Deletes an issue or pull request.
    pub fn delete(&self, number: u64) {
        let mut state = self.state();
        state.entries.remove(&number);
        state.deleted.insert(number);
    }

    /// Transfers an issue to OTHER_REPO, where it is `new_number`. GitHub
    /// redirects requests for it there.
    pub fn transfer(&self, number: u64, new_number: u64) {
        let mut state = self.state();
        state.entries.remove(&number);
        state.transferred.insert(number, new_number);
    }

    pub fn set_comments(&self, number: u64, comments: Vec<Value>) {
        self.state().comments.insert(number, comments);
    }

    /// Makes the next `times` requests to `path` fail with a GitHub error.
    pub fn fail(&self, path: impl Into<String>, times: u32) {
        self.fail_with(path, times, 500);
    }

    /// Makes the next `times` requests to `path` fail with `status`.
    pub fn fail_with(&self, path: impl Into<String>, times: u32, status: u16) {
        self.state().failures.insert(path.into(), (times, status));
    }

    /// Answers the next requests for the rate limit with these `remaining`,
    /// then with 5000. The limit resets at Unix time `reset`.
    pub fn set_rate_limit(&self, remaining: Vec<usize>, reset: u64) {
        let mut state = self.state();
        state.rate_limit_remaining = remaining;
        state.rate_limit_reset = reset;
    }

    /// Sets GitHub's clock `offset` ahead of ours, or behind if negative.
    pub fn set_clock_offset(&self, offset: Duration) {
        self.state().clock_offset = offset;
    }

    /// Updates `updated` right now, by GitHub's clock, as soon as the timeline of `fetched` is
    /// requested.
    pub fn update_when_fetched(&self, fetched: u64, updated: u64) {
        self.state().updates.insert(fetched, updated);
    }

    /// The query parameters of each request to exactly `path`.
    pub async fn queries(&self, path: &str) -> Vec<HashMap<String, String>> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == path)
            .map(|r| r.url.query_pairs().into_owned().collect())
            .collect()
    }

    /// How many requests were made to exactly `path`.
    pub async fn count(&self, path: &str) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == path)
            .count()
    }
}

pub fn created_at(number: u64) -> DateTime<Utc> {
    epoch() + Duration::minutes(number as i64)
}

pub fn issue_path(number: u64) -> String {
    format!("/repos/{OWNER}/{REPO}/issues/{number}")
}

pub fn timeline_path(number: u64) -> String {
    format!("/repos/{OWNER}/{REPO}/issues/{number}/timeline")
}

pub fn pull_path(number: u64) -> String {
    format!("/repos/{OWNER}/{REPO}/pulls/{number}")
}

pub fn comments_path(number: u64) -> String {
    format!("/repos/{OWNER}/{REPO}/pulls/{number}/comments")
}

pub fn issue_json(number: u64, is_pull: bool, updated_at: DateTime<Utc>) -> Value {
    let mut issue: Value = serde_json::from_str(include_str!("../testdata/issue.json")).unwrap();
    issue["number"] = json!(number);
    issue["id"] = json!(1_000_000 + number);
    issue["title"] = json!(format!("#{number}"));
    issue["created_at"] = json!(created_at(number));
    issue["updated_at"] = json!(updated_at);
    if is_pull {
        let url = format!("https://api.github.com/repos/{OWNER}/{REPO}/pulls/{number}");
        issue["pull_request"] = json!({
            "url": url, "html_url": url, "diff_url": url, "patch_url": url,
        });
    }
    issue
}

pub fn pull_json(number: u64) -> Value {
    let mut pull: Value = serde_json::from_str(include_str!("../testdata/pull.json")).unwrap();
    pull["number"] = json!(number);
    pull["id"] = json!(1_000_000 + number);
    pull
}

pub fn comment_json(id: u64) -> Value {
    let mut comment: Value =
        serde_json::from_str(include_str!("../testdata/pull_comment.json")).unwrap();
    comment["id"] = json!(id);
    comment
}

/// A timeline event that octocrab parses.
pub fn event_json(id: u64) -> Value {
    json!({"event": "closed", "id": id, "state_reason": null})
}

struct Responder {
    state: Arc<Mutex<State>>,
    base: String,
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.state.lock().unwrap();
        let path = request.url.path().to_string();
        let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();

        if let Some((left, status)) = state.failures.get_mut(&path) {
            if *left > 0 {
                *left -= 1;
                return ResponseTemplate::new(*status)
                    .set_body_json(json!({"message": "fake GitHub error"}));
            }
        }

        if path == "/rate_limit" {
            let remaining = if state.rate_limit_remaining.is_empty() {
                5000
            } else {
                state.rate_limit_remaining.remove(0)
            };
            let rate = json!({"limit": 5000, "used": 5000 - remaining,
                              "remaining": remaining, "reset": state.rate_limit_reset});
            return ResponseTemplate::new(200)
                .set_body_json(json!({"resources": {"core": rate, "search": rate}, "rate": rate}));
        }

        if let Some(rest) = path.strip_prefix(&format!("/repos/{OWNER}/{OTHER_REPO}/issues/")) {
            let parts: Vec<&str> = rest.split('/').collect();
            return match parts[..] {
                [number] => {
                    let number: u64 = number.parse().unwrap();
                    let mut issue = issue_json(number, false, Utc::now());
                    issue["repository_url"] =
                        json!(format!("https://api.github.com/repos/{OWNER}/{OTHER_REPO}"));
                    ResponseTemplate::new(200).set_body_json(issue)
                }
                [_, "timeline"] => ResponseTemplate::new(200).set_body_json(json!([])),
                _ => not_found(),
            };
        }

        let repo = format!("/repos/{OWNER}/{REPO}/");
        let Some(rest) = path.strip_prefix(&repo) else {
            return not_found();
        };
        let parts: Vec<&str> = rest.split('/').collect();
        if let ["issues" | "pulls", number, ..] = parts[..] {
            let number: u64 = number.parse().unwrap();
            if state.deleted.contains(&number) {
                return ResponseTemplate::new(410)
                    .set_body_json(json!({"message": "This issue was deleted"}));
            }
            if let Some(new_number) = state.transferred.get(&number) {
                let mut moved = format!("/repos/{OWNER}/{OTHER_REPO}/issues/{new_number}");
                if parts.len() > 2 {
                    moved = format!("{moved}/{}", parts[2..].join("/"));
                }
                let url = format!("{}{}", self.base, moved);
                return ResponseTemplate::new(301)
                    .insert_header("Location", url.as_str())
                    .set_body_json(json!({"message": "Moved Permanently", "url": url}));
            }
        }
        match parts[..] {
            ["issues"] => {
                let mut entries: Vec<(u64, Entry)> =
                    state.entries.iter().map(|(n, e)| (*n, *e)).collect();
                if let Some(since) = query.get("since") {
                    let since: DateTime<Utc> = since.parse().unwrap();
                    entries.retain(|(_, e)| e.updated_at >= since);
                }
                match query.get("sort").map(String::as_str) {
                    Some("updated") => entries.sort_by_key(|(n, e)| (e.updated_at, *n)),
                    _ => entries.sort_by_key(|(n, _)| *n),
                }
                if query.get("direction").map(String::as_str) != Some("asc") {
                    entries.reverse();
                }
                let items = entries
                    .into_iter()
                    .map(|(n, e)| issue_json(n, e.is_pull, e.updated_at))
                    .collect();
                self.page(&path, &query, items)
            }
            ["issues", number] => match state.entries.get(&number.parse().unwrap()) {
                Some(e) => ResponseTemplate::new(200).set_body_json(issue_json(
                    number.parse().unwrap(),
                    e.is_pull,
                    e.updated_at,
                )),
                None => not_found(),
            },
            ["issues", number, "timeline"] => {
                let number: u64 = number.parse().unwrap();
                if let Some(updated) = state.updates.remove(&number) {
                    let now = Utc::now() + state.clock_offset;
                    state.entries.get_mut(&updated).unwrap().updated_at = now;
                }
                let events = state.timelines.get(&number).cloned().unwrap_or_default();
                self.page(&path, &query, events)
            }
            ["pulls", number] => match state.entries.get(&number.parse().unwrap()) {
                Some(e) if e.is_pull => {
                    ResponseTemplate::new(200).set_body_json(pull_json(number.parse().unwrap()))
                }
                _ => not_found(),
            },
            ["pulls", number, "comments"] => {
                let number: u64 = number.parse().unwrap();
                let comments = state.comments.get(&number).cloned().unwrap_or_default();
                self.page(&path, &query, comments)
            }
            _ => not_found(),
        }
    }
}

impl Responder {
    /// Answers with one page of `items`, and a Link header to the next page
    /// if there is one, like GitHub.
    fn page(
        &self,
        path: &str,
        query: &HashMap<String, String>,
        items: Vec<Value>,
    ) -> ResponseTemplate {
        let per_page: usize = query.get("per_page").map_or(30, |p| p.parse().unwrap());
        let page: usize = query.get("page").map_or(1, |p| p.parse().unwrap());
        let start = (page - 1) * per_page;
        let page_items: Vec<Value> = items.iter().skip(start).take(per_page).cloned().collect();
        let mut response = ResponseTemplate::new(200).set_body_json(page_items);
        if start + per_page < items.len() {
            let mut next = query.clone();
            next.insert("page".to_string(), (page + 1).to_string());
            let next: Vec<String> = next.iter().map(|(k, v)| format!("{k}={v}")).collect();
            response = response.insert_header(
                "Link",
                format!("<{}{}?{}>; rel=\"next\"", self.base, path, next.join("&")).as_str(),
            );
        }
        response
    }
}

fn not_found() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"}))
}
