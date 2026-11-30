// Copyright © 2026 Manuel Koch
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use anyhow::Result;
use git2::{Repository, Status};
use std::collections::HashMap;

/// Number of hex characters shown for abbreviated commit hashes.
const COMMIT_HASH_SHORT_LEN: usize = 8;

/// Maximum bytes collected from a diff before truncating.
const DIFF_TRUNCATION_LIMIT: usize = 1024 * 1024; // 1 MB

#[derive(Debug, Clone)]
pub struct AheadBehind {
    pub ahead: usize,
    pub behind: usize,
    /// Human-readable name of the reference being compared against
    /// (e.g. "origin/main", "origin/develop").
    pub branch: String,
}

/// Change type for a file within a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Other,
}

impl DeltaKind {
    /// Single-letter identifier used in the history sub-row.
    pub fn code(&self) -> &'static str {
        match self {
            DeltaKind::Added => "A",
            DeltaKind::Modified => "M",
            DeltaKind::Deleted => "D",
            DeltaKind::Renamed => "R",
            DeltaKind::Other => "?",
        }
    }
}

/// One file touched by a commit.
#[derive(Debug, Clone)]
pub struct CommitFileDelta {
    pub kind: DeltaKind,
    pub path: String,
}

/// A git tag pointing at a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    /// Short tag name (e.g. `v1.0`).
    pub name: String,
    /// Annotation message for annotated tags; `None` for lightweight tags.
    pub annotation: Option<String>,
}

/// One commit in the history pane.
#[derive(Debug, Clone)]
pub struct CommitEntry {
    /// First 8 characters of the commit SHA.
    pub short_hash: String,
    /// Commit timestamp formatted as `YYYY-MM-DD HH:MM:SS` in local time.
    pub timestamp: String,
    /// Author name.
    pub author: String,
    /// Author email.
    pub author_email: String,
    /// First line of the commit message.
    pub summary: String,
    /// Everything after the first line of the commit message (may be empty).
    pub body: String,
    /// Files changed in this commit.
    pub files: Vec<CommitFileDelta>,
    /// Git tags pointing at this commit's OID (sorted alphabetically by name).
    pub tags: Vec<TagEntry>,
}

/// Filter applied when loading commit history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryFilter {
    /// All commits reachable from HEAD (newest first, up to limit).
    Full,
    /// Commits reachable from HEAD but NOT from the given remote ref
    /// (i.e. local commits not yet present in that ref — "ahead" commits).
    AheadOf(String),
    /// Commits reachable from the given remote ref but NOT from HEAD
    /// (i.e. remote commits not yet merged locally — "behind" commits).
    BehindOf(String),
    /// All commits reachable from the named local branch tip.
    BranchFull(String),
    /// Commits in the named local branch that are not in the given ref.
    BranchAheadOf { branch: String, of: String },
    /// Commits in the given ref that are not in the named local branch.
    BranchBehindOf { branch: String, of: String },
}

impl HistoryFilter {
    /// Short human-readable label shown in the history pane title.
    pub fn label(&self) -> String {
        match self {
            HistoryFilter::Full => String::new(),
            HistoryFilter::AheadOf(r) => format!("ahead of {r}"),
            HistoryFilter::BehindOf(r) => format!("behind {r}"),
            HistoryFilter::BranchFull(b) => b.clone(),
            HistoryFilter::BranchAheadOf { branch, of } => format!("{branch} ahead of {of}"),
            HistoryFilter::BranchBehindOf { branch, of } => format!("{branch} behind {of}"),
        }
    }
}

/// Build a map from commit OID to the list of tags pointing at that commit.
/// Both lightweight and annotated tags are resolved via `.peel_to_commit()`.
/// For annotated tags the annotation message (first line) is captured.
/// Tag lists within each entry are sorted alphabetically by name.
pub fn collect_commit_tags(repo: &git2::Repository) -> HashMap<git2::Oid, Vec<TagEntry>> {
    let mut map: HashMap<git2::Oid, Vec<TagEntry>> = HashMap::new();
    if let Ok(tag_names) = repo.tag_names(None) {
        for name in tag_names.iter().filter_map(Result::ok).flatten() {
            let refname = format!("refs/tags/{}", name);
            let reference = match repo.find_reference(&refname) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let commit_oid = match reference.peel_to_commit() {
                Ok(c) => c.id(),
                Err(_) => continue,
            };
            // An annotated tag's ref target is a tag object (not a commit OID directly).
            // We detect this by checking whether the direct target resolves to a tag object.
            let annotation = reference
                .target()
                .and_then(|oid| repo.find_tag(oid).ok())
                .and_then(|tag| {
                    tag.message()
                        .ok()
                        .flatten()
                        .map(|message| message.trim().to_string())
                });
            map.entry(commit_oid).or_default().push(TagEntry {
                name: name.to_string(),
                annotation,
            });
        }
    }
    for entries in map.values_mut() {
        entries.sort_by(|a, b| a.name.cmp(&b.name));
    }
    map
}

/// Load the commit history for the repository at `path`.
/// Returns up to `limit` commits, newest first, optionally filtered.
/// Files within each commit entry are sorted by path; `case_sensitive_sort`
/// controls whether the comparison is case-sensitive.
pub fn get_commit_history(
    path: &str,
    filter: &HistoryFilter,
    limit: usize,
    case_sensitive_sort: bool,
) -> Result<Vec<CommitEntry>> {
    let repo = Repository::open(path)?;
    let commit_tags = collect_commit_tags(&repo);
    let mut revwalk = repo.revwalk()?;
    revwalk.set_sorting(git2::Sort::TIME)?;

    match filter {
        HistoryFilter::Full => {
            revwalk.push_head()?;
        }
        HistoryFilter::AheadOf(refname) => {
            // Commits reachable from HEAD but not from the remote ref.
            revwalk.push_head()?;
            // Try as a direct ref first, then as refs/remotes/<refname>.
            let hidden = repo
                .find_reference(&format!("refs/remotes/{refname}"))
                .or_else(|_| repo.find_reference(refname));
            if let Ok(r) = hidden {
                if let Some(oid) = r.target() {
                    revwalk.hide(oid)?;
                }
            }
        }
        HistoryFilter::BehindOf(refname) => {
            // Commits reachable from the remote ref but not from HEAD.
            let r = repo
                .find_reference(&format!("refs/remotes/{refname}"))
                .or_else(|_| repo.find_reference(refname))?;
            if let Some(oid) = r.target() {
                revwalk.push(oid)?;
            }
            if let Ok(head) = repo.head() {
                if let Some(head_oid) = head.target() {
                    revwalk.hide(head_oid)?;
                }
            }
        }
        HistoryFilter::BranchFull(branch_name) => {
            let oid = repo
                .find_branch(branch_name, git2::BranchType::Local)
                .ok()
                .and_then(|b| b.get().target())
                .or_else(|| {
                    repo.find_reference(&format!("refs/remotes/origin/{branch_name}"))
                        .ok()
                        .and_then(|r| r.target())
                });
            if let Some(oid) = oid {
                revwalk.push(oid)?;
            }
        }
        HistoryFilter::BranchAheadOf { branch, of } => {
            let branch_oid = repo
                .find_branch(branch, git2::BranchType::Local)
                .ok()
                .and_then(|b| b.get().target())
                .or_else(|| {
                    repo.find_reference(&format!("refs/remotes/origin/{branch}"))
                        .ok()
                        .and_then(|r| r.target())
                });
            if let Some(oid) = branch_oid {
                revwalk.push(oid)?;
            }
            let hidden = repo
                .find_reference(&format!("refs/remotes/{of}"))
                .or_else(|_| repo.find_reference(of));
            if let Ok(r) = hidden {
                if let Some(oid) = r.target() {
                    revwalk.hide(oid)?;
                }
            }
        }
        HistoryFilter::BranchBehindOf { branch, of } => {
            let r = repo
                .find_reference(&format!("refs/remotes/{of}"))
                .or_else(|_| repo.find_reference(of))?;
            if let Some(oid) = r.target() {
                revwalk.push(oid)?;
            }
            let branch_oid = repo
                .find_branch(branch, git2::BranchType::Local)
                .ok()
                .and_then(|b| b.get().target())
                .or_else(|| {
                    repo.find_reference(&format!("refs/remotes/origin/{branch}"))
                        .ok()
                        .and_then(|r| r.target())
                });
            if let Some(oid) = branch_oid {
                revwalk.hide(oid)?;
            }
        }
    }

    let mut entries = Vec::new();
    for oid_result in revwalk.take(limit) {
        let oid = oid_result?;
        let commit = repo.find_commit(oid)?;

        let short_hash = format!("{:.prec$}", commit.id(), prec = COMMIT_HASH_SHORT_LEN);
        let author = commit.author().name().unwrap_or("?").to_string();
        let author_email = commit.author().email().unwrap_or("").to_string();
        let summary = commit.summary().ok().flatten().unwrap_or("").to_string();
        let body = commit.body().ok().flatten().unwrap_or("").to_string();

        // Format timestamp as local time YYYY-MM-DD HH:MM:SS
        let ts = commit.time();
        let timestamp = {
            use chrono::{Local, TimeZone};
            let dt = Local
                .timestamp_opt(ts.seconds(), 0)
                .single()
                .unwrap_or_else(Local::now);
            dt.format("%Y-%m-%d %H:%M:%S").to_string()
        };

        // Collect file deltas by diffing against first parent (or empty tree).
        let files = {
            let tree = commit.tree()?;
            let parent_tree = commit.parents().next().and_then(|p| p.tree().ok());
            let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
            let mut deltas = Vec::new();
            for delta in diff.deltas() {
                let kind = match delta.status() {
                    git2::Delta::Added => DeltaKind::Added,
                    git2::Delta::Modified => DeltaKind::Modified,
                    git2::Delta::Deleted => DeltaKind::Deleted,
                    git2::Delta::Renamed => DeltaKind::Renamed,
                    _ => DeltaKind::Other,
                };
                let path = delta
                    .new_file()
                    .path()
                    .or_else(|| delta.old_file().path())
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                deltas.push(CommitFileDelta { kind, path });
            }
            if case_sensitive_sort {
                deltas.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            } else {
                deltas.sort_unstable_by_key(|delta| delta.path.to_lowercase());
            }
            deltas
        };

        entries.push(CommitEntry {
            short_hash,
            timestamp,
            author,
            author_email,
            summary,
            body,
            files,
            tags: commit_tags.get(&oid).cloned().unwrap_or_default(),
        });
    }
    Ok(entries)
}

/// Load the configured commit-message template for `repo_path`, if present and readable.
/// Git resolves configuration precedence and expands `~` with `--path`; relative
/// template paths are interpreted from the repository root.
pub fn get_commit_template(repo_path: &str, git_bin: &str) -> Option<String> {
    let repo_root = std::path::Path::new(repo_path).canonicalize().ok()?;
    let output = std::process::Command::new(git_bin)
        .args(["config", "--path", "--get", "commit.template"])
        .current_dir(&repo_root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let configured_path = String::from_utf8(output.stdout).ok()?;
    let configured_path = configured_path.trim_end_matches(['\r', '\n']);
    if configured_path.is_empty() {
        return None;
    }

    let template_path = std::path::Path::new(configured_path);
    let template_path = if template_path.is_absolute() {
        template_path.to_path_buf()
    } else {
        repo_root.join(template_path)
    };
    std::fs::read_to_string(template_path).ok()
}

/// Return the full commit message of HEAD (summary + blank line + body), or `None`
/// if the repository has no commits or the path cannot be opened.
pub fn get_head_commit_message(path: &str) -> Option<String> {
    let repo = Repository::open(path).ok()?;
    let commit = repo.head().ok()?.peel_to_commit().ok()?;
    Some(commit.message().ok()?.to_string())
}

/// Return the number of files changed in the HEAD commit (diff vs its first parent).
/// Returns 0 when the repository has no commits or the path cannot be opened.
pub fn get_head_commit_file_count(path: &str) -> usize {
    (|| -> Option<usize> {
        let repo = Repository::open(path).ok()?;
        let commit = repo.head().ok()?.peel_to_commit().ok()?;
        let tree = commit.tree().ok()?;
        let parent_tree = commit.parents().next().and_then(|p| p.tree().ok());
        let diff = repo
            .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
            .ok()?;
        Some(diff.deltas().count())
    })()
    .unwrap_or(0)
}

/// One entry in a repo's changed-files list — drives the detail panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatusKind {
    Staged,
    Modified,
    Deleted,
    Conflict,
    Untracked,
}

impl FileStatusKind {
    pub fn code(&self) -> &'static str {
        match self {
            FileStatusKind::Staged => "S",
            FileStatusKind::Modified => "M",
            FileStatusKind::Deleted => "D",
            FileStatusKind::Conflict => "C",
            FileStatusKind::Untracked => "U",
        }
    }

    #[allow(dead_code)]
    pub fn label(&self) -> &'static str {
        match self {
            FileStatusKind::Staged => "staged",
            FileStatusKind::Modified => "modified",
            FileStatusKind::Deleted => "deleted",
            FileStatusKind::Conflict => "conflict",
            FileStatusKind::Untracked => "untracked",
        }
    }

    /// Sort priority for display: Conflict first, then Staged, Modified,
    /// Deleted, Untracked (lowest priority).
    pub fn sort_priority(&self) -> u8 {
        match self {
            FileStatusKind::Conflict => 0,
            FileStatusKind::Staged => 1,
            FileStatusKind::Modified => 2,
            FileStatusKind::Deleted => 3,
            FileStatusKind::Untracked => 4,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: String,
    pub status: FileStatusKind,
}

#[derive(Debug, Clone)]
pub struct RepoStatus {
    pub path: String,
    pub branch: String,
    pub added: usize,
    pub modified: usize,
    pub staged: usize,
    pub deleted: usize,
    pub conflict: usize,
    /// ahead/behind vs the configured upstream tracking branch
    pub upstream: Option<AheadBehind>,
    /// ahead/behind vs the trunk branch
    pub trunk: Option<AheadBehind>,
    /// All local branch names
    pub local_branches: Vec<String>,
    /// Remote branches that have no corresponding local branch
    pub remote_only_branches: Vec<String>,
    /// Local branches already merged into the trunk branch
    #[allow(dead_code)]
    pub merged_branches: Vec<String>,
    /// Per-file status entries, used by the detail panel.
    pub files: Vec<FileEntry>,
    /// Error message when scanning this path failed (invalid path, not a git
    /// repo, etc). When `Some`, the entry should be rendered as an error row.
    pub error: Option<String>,
}

impl RepoStatus {
    pub fn is_clean(&self) -> bool {
        self.error.is_none()
            && self.added == 0
            && self.modified == 0
            && self.staged == 0
            && self.deleted == 0
            && self.conflict == 0
    }

    /// Construct a minimal placeholder entry used when `get_repo_status` fails.
    /// This keeps the path visible in the table with an inline error message
    /// instead of silently dropping it.
    pub fn error_entry(path: &str, msg: impl Into<String>) -> Self {
        RepoStatus {
            path: path.to_string(),
            branch: String::new(),
            added: 0,
            modified: 0,
            staged: 0,
            deleted: 0,
            conflict: 0,
            upstream: None,
            trunk: None,
            local_branches: Vec::new(),
            remote_only_branches: Vec::new(),
            merged_branches: Vec::new(),
            files: Vec::new(),
            error: Some(msg.into()),
        }
    }
}

pub fn get_repo_status(path: &str, case_sensitive_sort: bool) -> Result<RepoStatus> {
    let repo = Repository::open(path)?;

    let branch = get_branch_name(&repo);
    let statuses = repo.statuses(None)?;

    let mut added = 0usize;
    let mut modified = 0usize;
    let mut staged = 0usize;
    let mut deleted = 0usize;
    let mut conflict = 0usize;
    let mut files: Vec<FileEntry> = Vec::new();

    for entry in statuses.iter() {
        let s = entry.status();
        let entry_path = entry.path().unwrap_or("?").to_string();

        if s.contains(Status::CONFLICTED) {
            conflict += 1;
            files.push(FileEntry {
                path: entry_path,
                status: FileStatusKind::Conflict,
            });
            continue;
        }
        if s.contains(Status::INDEX_NEW)
            || s.contains(Status::INDEX_MODIFIED)
            || s.contains(Status::INDEX_DELETED)
            || s.contains(Status::INDEX_RENAMED)
            || s.contains(Status::INDEX_TYPECHANGE)
        {
            staged += 1;
            files.push(FileEntry {
                path: entry_path.clone(),
                status: FileStatusKind::Staged,
            });
        }
        if s.contains(Status::WT_NEW) {
            added += 1;
            files.push(FileEntry {
                path: entry_path.clone(),
                status: FileStatusKind::Untracked,
            });
        }
        if s.contains(Status::WT_MODIFIED) || s.contains(Status::WT_TYPECHANGE) {
            modified += 1;
            files.push(FileEntry {
                path: entry_path.clone(),
                status: FileStatusKind::Modified,
            });
        }
        if s.contains(Status::WT_DELETED) {
            deleted += 1;
            files.push(FileEntry {
                path: entry_path,
                status: FileStatusKind::Deleted,
            });
        }
    }

    let upstream = get_ahead_behind_upstream(&repo);
    let trunk = get_ahead_behind_trunk(&repo);
    let local_branches = get_local_branches(&repo);
    let remote_only_branches = get_remote_only_branches(&repo, &local_branches);
    let merged_branches = get_merged_branches(&repo);

    // Sort files: Conflict → Staged → Modified → Deleted → Untracked,
    // then alphabetically within each group (case-sensitivity controlled by flag).
    files.sort_by(|a, b| {
        a.status
            .sort_priority()
            .cmp(&b.status.sort_priority())
            .then_with(|| {
                if case_sensitive_sort {
                    a.path.cmp(&b.path)
                } else {
                    a.path.to_lowercase().cmp(&b.path.to_lowercase())
                }
            })
    });

    Ok(RepoStatus {
        path: path.to_string(),
        branch,
        added,
        modified,
        staged,
        deleted,
        conflict,
        upstream,
        trunk,
        local_branches,
        remote_only_branches,
        merged_branches,
        files,
        error: None,
    })
}

fn get_branch_name(repo: &Repository) -> String {
    match repo.head() {
        Ok(head) => {
            if head.is_branch() {
                // Normal branch — return its short name
                head.shorthand().unwrap_or("unknown").to_string()
            } else {
                // Detached HEAD — show first 8 chars of the commit SHA
                match head.target() {
                    Some(oid) => format!("detached {}", &oid.to_string()[..COMMIT_HASH_SHORT_LEN]),
                    None => "detached".to_string(),
                }
            }
        }
        Err(ref e) if e.code() == git2::ErrorCode::UnbornBranch => {
            // The repo has no commits yet but HEAD points to a branch name.
            // Read the branch name directly from the HEAD symbolic reference.
            repo.find_reference("HEAD")
                .ok()
                .and_then(|reference| {
                    reference
                        .symbolic_target()
                        .ok()
                        .flatten()
                        .map(str::to_string)
                })
                .and_then(|refname| {
                    // refname is e.g. "refs/heads/main" — strip the prefix
                    refname.strip_prefix("refs/heads/").map(|s| s.to_string())
                })
                .unwrap_or_else(|| "unborn".to_string())
        }
        Err(_) => "detached".to_string(),
    }
}

/// ahead/behind vs the tracking branch configured for the current branch.
fn get_ahead_behind_upstream(repo: &Repository) -> Option<AheadBehind> {
    let head = repo.head().ok()?;
    let local_oid = head.target()?;

    let branch_name = head.shorthand().ok()?;
    let branch = repo
        .find_branch(branch_name, git2::BranchType::Local)
        .ok()?;
    let upstream = branch.upstream().ok()?;
    let upstream_oid = upstream.get().target()?;

    // Capture the upstream branch's short name for display
    let upstream_branch = upstream
        .name()
        .ok()
        .flatten()
        .unwrap_or("upstream")
        .to_string();

    let (ahead, behind) = repo.graph_ahead_behind(local_oid, upstream_oid).ok()?;
    Some(AheadBehind {
        ahead,
        behind,
        branch: upstream_branch,
    })
}

/// ahead/behind vs the trunk branch.
/// Resolution order:
///   1. git config gitover.trunkbranch  (local repo config)
///   2. origin/main
///   3. origin/develop
///   4. origin/master
fn get_ahead_behind_trunk(repo: &Repository) -> Option<AheadBehind> {
    let head = repo.head().ok()?;
    let local_oid = head.target()?;

    let (trunk_ref, trunk_name) = resolve_trunk_ref(repo)?;
    let trunk_oid = trunk_ref.target()?;

    let (ahead, behind) = repo.graph_ahead_behind(local_oid, trunk_oid).ok()?;
    Some(AheadBehind {
        ahead,
        behind,
        branch: trunk_name,
    })
}

fn resolve_trunk_ref(repo: &Repository) -> Option<(git2::Reference<'_>, String)> {
    // 1. Check gitover.trunkbranch in repo config
    if let Ok(cfg) = repo.config() {
        if let Ok(name) = cfg.get_string("gitover.trunkbranch") {
            let refname = format!("refs/remotes/{name}");
            if let Ok(r) = repo.find_reference(&refname) {
                return Some((r, name));
            }
            let refname2 = format!("refs/remotes/origin/{name}");
            let display = format!("origin/{name}");
            if let Ok(r) = repo.find_reference(&refname2) {
                return Some((r, display));
            }
        }
    }

    // 2. origin/main
    if let Ok(r) = repo.find_reference("refs/remotes/origin/main") {
        return Some((r, "origin/main".to_string()));
    }

    // 3. origin/develop
    if let Ok(r) = repo.find_reference("refs/remotes/origin/develop") {
        return Some((r, "origin/develop".to_string()));
    }

    // 4. origin/master
    if let Ok(r) = repo.find_reference("refs/remotes/origin/master") {
        return Some((r, "origin/master".to_string()));
    }

    None
}

/// Per-branch info used by the Branches pane.
#[derive(Debug, Clone)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
    /// True when no local branch exists — branch lives only on the remote.
    pub is_remote_only: bool,
    pub upstream: Option<AheadBehind>,
    pub trunk: Option<AheadBehind>,
    /// True when all commits on this branch are already reachable from trunk (ahead == 0)
    /// and trunk has since moved forward (behind > 0). Indicates the branch is a candidate
    /// for deletion. Excludes branches sitting exactly at the trunk tip (the trunk branch itself).
    pub is_merged: bool,
    /// True when this branch is the local counterpart of the resolved trunk ref
    /// (e.g. local `main` when trunk is `origin/main`). Such branches must not be deleted.
    pub is_trunk: bool,
}

/// Return all local branches with their ahead/behind counts vs upstream and trunk.
/// Current branch is listed first, then alphabetically.
pub fn get_branches_with_ahead_behind(path: &str) -> Result<Vec<BranchInfo>> {
    let repo = Repository::open(path)?;
    let trunk_pair = resolve_trunk_ref(&repo);
    // Local branch name that is the counterpart of the trunk ref (e.g. "main" from "origin/main").
    let trunk_local_name: Option<String> = trunk_pair.as_ref().map(|(_, display)| {
        display
            .split('/')
            .next_back()
            .unwrap_or(display)
            .to_string()
    });
    let mut result = Vec::new();

    let branches = repo.branches(Some(git2::BranchType::Local))?;
    for (branch, _) in branches.flatten() {
        let name = match branch.name() {
            Ok(Some(n)) => n.to_string(),
            _ => continue,
        };
        let is_current = branch.is_head();
        let branch_oid = match branch.get().target() {
            Some(oid) => oid,
            None => continue,
        };

        let upstream = branch.upstream().ok().and_then(|up| {
            let up_oid = up.get().target()?;
            let (ahead, behind) = repo.graph_ahead_behind(branch_oid, up_oid).ok()?;
            let up_name = up.name().ok().flatten().unwrap_or("upstream").to_string();
            Some(AheadBehind {
                ahead,
                behind,
                branch: up_name,
            })
        });

        let trunk = trunk_pair.as_ref().and_then(|(trunk_ref, trunk_name)| {
            let trunk_oid = trunk_ref.target()?;
            let (ahead, behind) = repo.graph_ahead_behind(branch_oid, trunk_oid).ok()?;
            Some(AheadBehind {
                ahead,
                behind,
                branch: trunk_name.clone(),
            })
        });

        let is_merged = trunk
            .as_ref()
            .is_some_and(|ab| ab.ahead == 0 && ab.behind > 0);
        let is_trunk = trunk_local_name.as_deref() == Some(name.as_str());
        result.push(BranchInfo {
            name,
            is_current,
            is_remote_only: false,
            upstream,
            trunk,
            is_merged,
            is_trunk,
        });
    }

    result.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| a.name.cmp(&b.name))
    });

    // Append remote-only branches (no local counterpart) sorted alphabetically.
    let local_names: Vec<String> = result.iter().map(|b| b.name.clone()).collect();
    if let Ok(remote_branches) = repo.branches(Some(git2::BranchType::Remote)) {
        let mut remote_only: Vec<BranchInfo> = remote_branches
            .flatten()
            .filter_map(|(branch, _)| {
                let full_name = branch.name().ok().flatten()?.to_string();
                if full_name.ends_with("/HEAD") {
                    return None;
                }
                let short = full_name
                    .find('/')
                    .map(|i| &full_name[i + 1..])
                    .unwrap_or(&full_name)
                    .to_string();
                if local_names.iter().any(|l| l == &short) {
                    return None;
                }
                let branch_oid = branch.get().target()?;
                let trunk = trunk_pair.as_ref().and_then(|(trunk_ref, trunk_name)| {
                    let trunk_oid = trunk_ref.target()?;
                    let (ahead, behind) = repo.graph_ahead_behind(branch_oid, trunk_oid).ok()?;
                    Some(AheadBehind {
                        ahead,
                        behind,
                        branch: trunk_name.clone(),
                    })
                });
                let is_merged = trunk
                    .as_ref()
                    .is_some_and(|ab| ab.ahead == 0 && ab.behind > 0);
                let is_trunk = trunk_local_name.as_deref() == Some(short.as_str());
                Some(BranchInfo {
                    name: short,
                    is_current: false,
                    is_remote_only: true,
                    upstream: None,
                    trunk,
                    is_merged,
                    is_trunk,
                })
            })
            .collect();
        remote_only.sort_by(|a, b| a.name.cmp(&b.name));
        result.extend(remote_only);
    }

    Ok(result)
}

/// Return the names of all local branches, sorted alphabetically.
fn get_local_branches(repo: &Repository) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(branches) = repo.branches(Some(git2::BranchType::Local)) {
        for (branch, _) in branches.flatten() {
            if let Ok(Some(name)) = branch.name() {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    names
}

/// Return remote branch names (stripped of the remote prefix, e.g. "origin/")
/// that have no corresponding local branch.
fn get_remote_only_branches(repo: &Repository, local_branches: &[String]) -> Vec<String> {
    let mut remote_only = Vec::new();
    if let Ok(branches) = repo.branches(Some(git2::BranchType::Remote)) {
        for (branch, _) in branches.flatten() {
            if let Ok(Some(full_name)) = branch.name() {
                // Skip HEAD pointer refs like "origin/HEAD"
                if full_name.ends_with("/HEAD") {
                    continue;
                }
                // Strip the remote prefix: "origin/feature-x" → "feature-x"
                let short = full_name
                    .find('/')
                    .map(|i| &full_name[i + 1..])
                    .unwrap_or(full_name);
                if !local_branches.iter().any(|l| l == short) {
                    remote_only.push(full_name.to_string());
                }
            }
        }
    }
    remote_only.sort();
    remote_only
}

/// Read the raw content of an untracked file, truncated at `DIFF_TRUNCATION_LIMIT` bytes.
/// Appends `\n...diff truncated` when the file was cut.
pub fn get_untracked_file_content(repo_path: &str, file_path: &str) -> Result<String> {
    let full = std::path::Path::new(repo_path).join(file_path);
    let bytes = std::fs::read(&full)?;
    if bytes.contains(&b'\0') {
        return Ok("<binary file>".to_string());
    }
    let (content, truncated) = if bytes.len() > DIFF_TRUNCATION_LIMIT {
        (
            std::str::from_utf8(&bytes[..DIFF_TRUNCATION_LIMIT])
                .unwrap_or("")
                .to_string(),
            true,
        )
    } else {
        (String::from_utf8_lossy(&bytes).into_owned(), false)
    };
    if truncated {
        Ok(format!("{}\n...diff truncated", content))
    } else {
        Ok(content)
    }
}

/// Truncate `text` to `DIFF_TRUNCATION_LIMIT` bytes, appending `\n...diff truncated` if cut.
fn truncate_text(text: String) -> Result<String> {
    if text.len() <= DIFF_TRUNCATION_LIMIT {
        return Ok(text);
    }
    let cut = text[..DIFF_TRUNCATION_LIMIT].to_string();
    Ok(format!("{}\n...diff truncated", cut))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_template_test_repo(path: &std::path::Path) {
        let repo = Repository::init(path).unwrap();
        repo.config().unwrap().set_str("user.name", "Test").unwrap();
    }

    #[test]
    fn get_commit_template_reads_relative_configured_path_from_repo_root() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let repo_path = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo_path).unwrap();
        init_template_test_repo(&repo_path);
        let template_path = repo_path.join("message-template.txt");
        std::fs::write(&template_path, "# Template\n\nSubject\n").unwrap();
        Repository::open(&repo_path)
            .unwrap()
            .config()
            .unwrap()
            .set_str("commit.template", "message-template.txt")
            .unwrap();

        assert_eq!(
            get_commit_template(repo_path.to_str().unwrap(), "git").as_deref(),
            Some("# Template\n\nSubject\n")
        );
    }

    #[test]
    fn get_commit_template_reads_absolute_configured_path() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let repo_path = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo_path).unwrap();
        init_template_test_repo(&repo_path);
        let template_path = temp_dir.path().join("absolute-template.txt");
        std::fs::write(&template_path, "absolute template").unwrap();
        Repository::open(&repo_path)
            .unwrap()
            .config()
            .unwrap()
            .set_str("commit.template", template_path.to_str().unwrap())
            .unwrap();

        assert_eq!(
            get_commit_template(repo_path.to_str().unwrap(), "git").as_deref(),
            Some("absolute template")
        );
    }

    #[test]
    fn get_commit_template_returns_none_when_unset_or_unreadable() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let repo_path = temp_dir.path().join("repo");
        std::fs::create_dir_all(&repo_path).unwrap();
        init_template_test_repo(&repo_path);
        let repo = Repository::open(&repo_path).unwrap();
        repo.config()
            .unwrap()
            .set_str("commit.template", "missing-template.txt")
            .unwrap();

        assert_eq!(
            get_commit_template(repo_path.to_str().unwrap(), "git"),
            None
        );
        repo.config().unwrap().remove("commit.template").unwrap();
        assert_eq!(
            get_commit_template(repo_path.to_str().unwrap(), "git"),
            None
        );
    }

    #[test]
    fn truncate_text_short_text_unchanged() {
        let text = "hello world".to_string();
        assert_eq!(truncate_text(text).unwrap(), "hello world");
    }

    #[test]
    fn truncate_text_at_limit_unchanged() {
        let text = "x".repeat(DIFF_TRUNCATION_LIMIT);
        let result = truncate_text(text.clone()).unwrap();
        assert_eq!(result, text);
    }

    #[test]
    fn truncate_text_over_limit_appends_marker() {
        let text = "x".repeat(DIFF_TRUNCATION_LIMIT + 100);
        let result = truncate_text(text).unwrap();
        assert!(result.ends_with("\n...diff truncated"));
        assert_eq!(
            &result[..DIFF_TRUNCATION_LIMIT],
            "x".repeat(DIFF_TRUNCATION_LIMIT)
        );
    }
}

/// Get the patch-format diff of `file_path` in the working tree (staged + unstaged) vs HEAD.
/// Equivalent to `git diff HEAD -- <file>`.
pub fn get_file_diff(repo_path: &str, file_path: &str, git_bin: &str) -> Result<String> {
    let output = std::process::Command::new(git_bin)
        .args(["-C", repo_path, "diff", "HEAD", "--", file_path])
        .output()?;
    truncate_text(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Get the patch-format diff of `file_path` as changed by the commit identified by
/// `short_hash`, diffed against the commit's first parent.
/// Equivalent to `git show --format="" <hash> -- <file>`.
pub fn get_commit_file_diff(
    repo_path: &str,
    short_hash: &str,
    file_path: &str,
    git_bin: &str,
) -> Result<String> {
    // Use diff against first parent so merge commits show correctly.
    // git show's combined-diff for merges only shows conflict resolutions,
    // producing empty output for clean merges even when files changed.
    let parent_ref = format!("{}^1", short_hash);
    let diff_out = std::process::Command::new(git_bin)
        .args([
            "-C",
            repo_path,
            "diff",
            &parent_ref,
            short_hash,
            "--",
            file_path,
        ])
        .output();
    if let Ok(out) = diff_out {
        if out.status.success() && !out.stdout.is_empty() {
            return truncate_text(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    // Fallback for root commits (no parent) and other edge cases.
    let output = std::process::Command::new(git_bin)
        .args([
            "-C",
            repo_path,
            "show",
            "--format=",
            short_hash,
            "--",
            file_path,
        ])
        .output()?;
    truncate_text(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Return local branches that are fully merged into the trunk branch.
/// A branch is "merged" if the trunk commit is an ancestor of or equal to
/// the branch tip (i.e. trunk is ahead or equal — branch has 0 ahead commits).
fn get_merged_branches(repo: &Repository) -> Vec<String> {
    let mut merged = Vec::new();

    let trunk_oid = match resolve_trunk_ref(repo) {
        Some((r, _)) => match r.target() {
            Some(oid) => oid,
            None => return merged,
        },
        None => return merged,
    };

    if let Ok(branches) = repo.branches(Some(git2::BranchType::Local)) {
        for (branch, _) in branches.flatten() {
            let name = match branch.name() {
                Ok(Some(n)) => n.to_string(),
                _ => continue,
            };
            let branch_oid = match branch.get().target() {
                Some(oid) => oid,
                None => continue,
            };
            // A branch is merged if it has 0 commits ahead of trunk
            if let Ok((ahead, _behind)) = repo.graph_ahead_behind(branch_oid, trunk_oid) {
                if ahead == 0 {
                    merged.push(name);
                }
            }
        }
    }
    merged.sort();
    merged
}
