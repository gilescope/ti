use crate::diff::smallest_unified_diff;
use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Staged,
    Unstaged,
    Untracked,
    LastCommit,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Staged => "STAGED",
            Self::Unstaged => "UNSTAGED",
            Self::Untracked => "UNTRACKED",
            Self::LastCommit => "LAST COMMIT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub kind: ChangeKind,
    /// Git's one-letter status for this side (`A`, `M`, `D`, `R`, ...; `?`
    /// for untracked), shown in the file list like `tig status`.
    pub status: char,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub revision: String,
    pub subject: String,
}

/// The commits a branch adds to the default branch it forked from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchHistory {
    /// Where the branch forked from, e.g. `origin/main`.
    pub base: String,
    /// `base..HEAD`, newest first as `git log` lists them.
    pub commits: Vec<BranchCommit>,
    /// Upstream commits HEAD does not have yet.
    pub behind: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCommit {
    pub commit: Commit,
    pub added: usize,
    pub removed: usize,
    /// Already on the branch's upstream. A branch with no upstream has
    /// pushed nothing.
    pub pushed: bool,
}

/// One status section, listed flat like `tig status`: every file on its own
/// line with its repository-relative path, sorted by path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeGroup {
    pub kind: ChangeKind,
    pub changes: Vec<Change>,
}

#[derive(Debug, Clone)]
pub struct Repository {
    root: PathBuf,
}

impl Repository {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let repository = gix::discover(path.as_ref()).context("not inside a Git worktree")?;
        let root = repository
            .workdir()
            .context("bare repositories do not have a worktree")?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn commit_name_status(&self, revision: &str) -> Result<String> {
        let args = [
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-status",
            "-r",
        ];
        run_git(&self.root, args.into_iter().chain([revision]))
    }

    pub fn changes(&self) -> Result<Vec<ChangeGroup>> {
        // `-uall` lists untracked files one by one, so no second walk of the
        // worktree is needed to expand untracked directories.
        let status = run_git_bytes(&self.root, ["status", "--porcelain=v1", "-z", "-uall"])?;
        let (staged, unstaged, untracked) = parse_status(&status);
        let mut groups = groups_from_changes(staged, unstaged, untracked);
        if !groups
            .iter()
            .any(|group| matches!(group.kind, ChangeKind::Staged | ChangeKind::Unstaged))
            && self.has_head()
        {
            let last_commit = parse_name_status(&self.commit_name_status("HEAD")?);
            let last_group = group_from_changes(ChangeKind::LastCommit, last_commit);
            if !last_group.changes.is_empty() {
                groups.push(last_group);
            }
        }
        Ok(groups)
    }

    pub fn commit_at(&self, offset: usize) -> Result<Option<Commit>> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args([
                "log",
                "--format=%H%x00%s",
                "-n",
                "1",
                &format!("--skip={offset}"),
            ])
            .output()
            .context("could not read Git history")?;
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8(output.stdout).context("Git returned a non-UTF-8 commit")?;
        let Some((revision, subject)) = text.trim_end().split_once('\0') else {
            return Ok(None);
        };
        Ok(Some(Commit {
            revision: revision.to_owned(),
            subject: subject.to_owned(),
        }))
    }

    /// Measured from the default branch (`origin/HEAD`, else a local `main`
    /// or `master`), not from `@{upstream}`: once a branch is pushed its
    /// upstream is itself, which would always count zero commits.
    pub fn branch_history(&self) -> Option<BranchHistory> {
        let git = |args: &[&str]| {
            run_git(&self.root, args)
                .ok()
                .map(|out| out.trim().to_owned())
                .filter(|out| !out.is_empty())
        };
        let branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
        let upstream = git(&[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ]);
        let remote_default = git(&[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ]);
        let base = remote_default
            .into_iter()
            .chain(["main", "master"].map(str::to_owned))
            .filter(|candidate| branch.as_ref() != Some(candidate))
            .chain(upstream.clone())
            .find(|candidate| git(&["rev-parse", "--verify", "--quiet", candidate]).is_some())?;
        let log = run_git(
            &self.root,
            [
                "log",
                "--format=%x01%H%x00%s",
                "--shortstat",
                "-n",
                "200",
                &format!("{base}..HEAD"),
            ],
        )
        .ok()?;
        let unpushed = upstream
            .as_ref()
            .map(|upstream| git(&["rev-list", &format!("{upstream}..HEAD")]).unwrap_or_default());
        let unpushed: Option<Vec<&str>> = unpushed.as_deref().map(|list| list.lines().collect());
        let behind = upstream
            .and_then(|upstream| git(&["rev-list", "--count", &format!("HEAD..{upstream}")]))
            .and_then(|count| count.parse().ok())
            .unwrap_or(0);
        Some(BranchHistory {
            base,
            commits: parse_branch_log(&log, unpushed.as_deref()),
            behind,
        })
    }

    pub fn changes_for_commit(&self, commit: &Commit) -> Result<Vec<ChangeGroup>> {
        let changes = parse_name_status(&self.commit_name_status(&commit.revision)?);
        let group = group_from_changes(ChangeKind::LastCommit, changes);
        Ok((!group.changes.is_empty())
            .then_some(group)
            .into_iter()
            .collect())
    }

    /// The commit's full message as a Markdown page: subject as the heading,
    /// body below, then the short hash, author and date.
    pub fn commit_message(&self, commit: &Commit) -> Result<String> {
        let text = run_git(
            &self.root,
            [
                "log",
                "-1",
                "--date=short",
                "--format=%h%x00%an%x00%ad%x00%s%x00%b",
                &commit.revision,
            ],
        )?;
        let mut fields = text.splitn(5, '\0');
        let mut next = || fields.next().unwrap_or("").trim();
        let (short, author, date, subject, body) = (next(), next(), next(), next(), next());
        let body = if body.is_empty() {
            String::new()
        } else {
            format!("{body}\n\n")
        };
        Ok(format!(
            "# {subject}\n\n{body}---\n\n`{short}` · {author} · {date}\n"
        ))
    }

    pub fn diff(&self, change: &Change, context_lines: usize) -> Result<String> {
        let path = change.path.to_string_lossy();
        let unified = format!("--unified={context_lines}");
        let args: Vec<&str> = match change.kind {
            ChangeKind::Staged => vec!["diff", "--cached", &unified, "--", &path],
            ChangeKind::Unstaged => vec!["diff", &unified, "--", &path],
            ChangeKind::LastCommit => vec!["show", "--format=", &unified, "--", &path],
            ChangeKind::Untracked => return self.untracked_diff(&change.path),
        };
        let git_patch = run_git(&self.root, args)?;
        Ok(self
            .adaptive_text_diff(change, context_lines)
            .unwrap_or(git_patch))
    }

    pub fn file_contents(&self, change: &Change) -> Result<String> {
        let path = change.path.to_string_lossy();
        let contents = match change.kind {
            ChangeKind::Staged => self
                .git_contents(&format!(":{path}"))
                .or_else(|| self.git_contents(&format!("HEAD:{path}"))),
            ChangeKind::Unstaged => std::fs::read_to_string(self.root.join(&change.path))
                .ok()
                .or_else(|| self.git_contents(&format!(":{path}"))),
            ChangeKind::LastCommit => self
                .git_contents(&format!("HEAD:{path}"))
                .or_else(|| self.git_contents(&format!("HEAD^:{path}"))),
            ChangeKind::Untracked => std::fs::read_to_string(self.root.join(&change.path)).ok(),
        };
        contents.context("this file has no text version to display")
    }

    pub fn diff_for_commit(
        &self,
        change: &Change,
        commit: &Commit,
        context_lines: usize,
    ) -> Result<String> {
        let path = change.path.to_string_lossy();
        let git_patch = run_git(
            &self.root,
            ["show", "--format=", &commit.revision, "--", &path],
        )?;
        let old = self.git_contents(&format!("{}^:{path}", commit.revision));
        let new = self.git_contents(&format!("{}:{path}", commit.revision));
        Ok(smallest_unified_diff(
            &old.unwrap_or_default(),
            &new.unwrap_or_default(),
            &format!("a/{path}"),
            &format!("b/{path}"),
            context_lines,
            Duration::from_secs(1),
        )
        .map_or(git_patch, |chosen| chosen.patch))
    }

    pub fn file_contents_for_commit(&self, change: &Change, commit: &Commit) -> Result<String> {
        let path = change.path.to_string_lossy();
        self.git_contents(&format!("{}:{path}", commit.revision))
            .context("this commit has no text version to display")
    }

    fn untracked_diff(&self, path: &Path) -> Result<String> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["diff", "--no-index", "--", "/dev/null"])
            .arg(path)
            .output()
            .context("could not run git diff for untracked file")?;
        // git diff --no-index deliberately exits with 1 when it finds a diff.
        if output.status.success() || output.status.code() == Some(1) {
            return String::from_utf8(output.stdout).context("Git returned a non-UTF-8 diff");
        }
        bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }

    pub fn apply_hunk(&self, patch: &str, reverse: bool) -> Result<()> {
        let mut command = Command::new("git");
        command.current_dir(&self.root).args(["apply", "--cached"]);
        if reverse {
            command.arg("--reverse");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start git apply")?;
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(patch.as_bytes())
            .context("could not send patch to git")?;
        let output = child
            .wait_with_output()
            .context("could not wait for git apply")?;
        if output.status.success() {
            Ok(())
        } else {
            bail!(
                "Git could not apply this hunk: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        }
    }

    pub fn stage_file(&self, path: &Path) -> Result<()> {
        let path = path.to_string_lossy();
        run_git(&self.root, ["add", "--", &path]).map(|_| ())
    }

    pub fn unstage_file(&self, path: &Path) -> Result<()> {
        let path = path.to_string_lossy();
        let restore = Command::new("git")
            .current_dir(&self.root)
            .args(["restore", "--staged", "--", &path])
            .output()
            .context("could not run git restore")?;
        if restore.status.success() {
            return Ok(());
        }
        // A newly-added file has no HEAD version, for which `restore --staged`
        // may not be available. Removing it from the index leaves it untracked.
        run_git(
            &self.root,
            ["rm", "--cached", "--force", "--ignore-unmatch", "--", &path],
        )
        .map(|_| ())
    }

    /// Remove an empty index entry produced by reversing the final hunk of a
    /// newly-added file. `git apply --cached --reverse` preserves the file as
    /// an empty staged creation; that is never useful in the review tree.
    pub fn unstage_empty_added_file(&self, path: &Path) -> Result<bool> {
        let path_text = path.to_string_lossy();
        if self.head_has_path(&path_text)
            || self.git_contents(&format!(":{path_text}")).as_deref() != Some("")
        {
            return Ok(false);
        }
        self.unstage_file(path)?;
        Ok(true)
    }

    fn adaptive_text_diff(&self, change: &Change, context_lines: usize) -> Option<String> {
        let path = change.path.to_string_lossy();
        let (old, new, old_name, new_name) = match change.kind {
            ChangeKind::Staged => (
                self.git_contents(&format!("HEAD:{path}")),
                self.git_contents(&format!(":{path}")),
                format!("a/{path}"),
                format!("b/{path}"),
            ),
            ChangeKind::Unstaged => (
                self.git_contents(&format!(":{path}")),
                std::fs::read_to_string(self.root.join(&change.path)).ok(),
                format!("a/{path}"),
                format!("b/{path}"),
            ),
            ChangeKind::LastCommit => (
                self.git_contents(&format!("HEAD^:{path}")),
                self.git_contents(&format!("HEAD:{path}")),
                format!("a/{path}"),
                format!("b/{path}"),
            ),
            ChangeKind::Untracked => (
                Some(String::new()),
                std::fs::read_to_string(self.root.join(&change.path)).ok(),
                "/dev/null".into(),
                format!("b/{path}"),
            ),
        };
        smallest_unified_diff(
            &old.unwrap_or_default(),
            &new.unwrap_or_default(),
            &old_name,
            &new_name,
            context_lines,
            Duration::from_secs(1),
        )
        .map(|chosen| chosen.patch)
    }

    fn git_contents(&self, spec: &str) -> Option<String> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["show", spec])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).ok())
            .flatten()
    }

    fn has_head(&self) -> bool {
        Command::new("git")
            .current_dir(&self.root)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            // `--quiet` hides only errors: the hash would paint over the TUI.
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn head_has_path(&self, path: &str) -> bool {
        Command::new("git")
            .current_dir(&self.root)
            .args(["cat-file", "-e", &format!("HEAD:{path}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// Splits `git status --porcelain=v1 -z` output into staged, unstaged and
/// untracked changes, each carrying its side's status letter. A rename or
/// copy (`R`/`C` in either column) is followed by a second record holding the
/// source path, which is consumed here rather than read as a status line.
fn parse_status(status: &[u8]) -> (Vec<Change>, Vec<Change>, Vec<Change>) {
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();
    let mut untracked = Vec::new();
    let mut records = status
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .map(String::from_utf8_lossy);
    while let Some(record) = records.next() {
        let mut chars = record.chars();
        let (Some(x), Some(y), Some(' ')) = (chars.next(), chars.next(), chars.next()) else {
            continue;
        };
        let path = PathBuf::from(chars.as_str());
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            records.next();
        }
        let change = |kind, status| Change {
            path: path.clone(),
            kind,
            status,
        };
        if x == '?' {
            untracked.push(change(ChangeKind::Untracked, '?'));
            continue;
        }
        if x != ' ' {
            staged.push(change(ChangeKind::Staged, x));
        }
        if y != ' ' {
            unstaged.push(change(ChangeKind::Unstaged, y));
        }
    }
    (staged, unstaged, untracked)
}

/// Parses `git diff-tree --name-status` lines (`M\tpath`, `R100\told\tnew`)
/// into last-commit changes; a rename or copy keeps its destination path.
fn parse_name_status(output: &str) -> Vec<Change> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let status = fields.next()?.chars().next()?;
            let path = fields.next_back()?;
            Some(Change {
                path: PathBuf::from(path),
                kind: ChangeKind::LastCommit,
                status,
            })
        })
        .collect()
}

pub fn groups_from_changes(
    staged: Vec<Change>,
    unstaged: Vec<Change>,
    untracked: Vec<Change>,
) -> Vec<ChangeGroup> {
    [
        (ChangeKind::Staged, staged),
        (ChangeKind::Unstaged, unstaged),
        (ChangeKind::Untracked, untracked),
    ]
    .into_iter()
    .filter_map(|(kind, changes)| {
        let group = group_from_changes(kind, changes);
        (!group.changes.is_empty()).then_some(group)
    })
    .collect()
}

fn group_from_changes(kind: ChangeKind, mut changes: Vec<Change>) -> ChangeGroup {
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    ChangeGroup { kind, changes }
}

/// Parse `git log --format=%x01%H%x00%s --shortstat` output. `unpushed`
/// holds the revisions not yet on the upstream; `None` means no upstream.
fn parse_branch_log(log: &str, unpushed: Option<&[&str]>) -> Vec<BranchCommit> {
    let count = |stat: &str, noun: &str| {
        stat.split(", ")
            .find(|part| part.contains(noun))
            .and_then(|part| part.split_whitespace().next()?.parse().ok())
            .unwrap_or(0)
    };
    log.split('\x01')
        .filter_map(|entry| {
            let (header, rest) = entry.split_once('\n').unwrap_or((entry, ""));
            let (revision, subject) = header.split_once('\0')?;
            let stat = rest
                .lines()
                .find(|line| line.contains("changed"))
                .unwrap_or("");
            Some(BranchCommit {
                commit: Commit {
                    revision: revision.to_owned(),
                    subject: subject.to_owned(),
                },
                added: count(stat, "insertion"),
                removed: count(stat, "deletion"),
                pushed: unpushed.is_some_and(|unpushed| !unpushed.contains(&revision)),
            })
        })
        .collect()
}

fn run_git<I, S>(path: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let bytes = run_git_bytes(path, args)?;
    String::from_utf8(bytes).context("Git returned non-UTF-8 output")
}

fn run_git_bytes<I, S>(path: &Path, args: I) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = Command::new("git")
        .current_dir(path)
        .args(args)
        .output()
        .context("could not run git")?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: ChangeKind) -> Change {
        Change {
            path: path.into(),
            kind,
            status: 'M',
        }
    }

    #[test]
    fn porcelain_records_keep_their_status_letter_per_side() {
        let (staged, unstaged, untracked) =
            parse_status(b"A  new.rs\0MM both.rs\0 D gone.rs\0?? note.md\0");
        let letters = |changes: &[Change]| {
            changes
                .iter()
                .map(|c| (c.path.to_str().unwrap().to_owned(), c.status))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            letters(&staged),
            [("new.rs".to_owned(), 'A'), ("both.rs".to_owned(), 'M')]
        );
        assert_eq!(
            letters(&unstaged),
            [("both.rs".to_owned(), 'M'), ("gone.rs".to_owned(), 'D')]
        );
        assert_eq!(letters(&untracked), [("note.md".to_owned(), '?')]);
    }

    #[test]
    fn a_staged_rename_consumes_its_source_record() {
        let (staged, unstaged, _) = parse_status(b"R  src/new.rs\0src/old.rs\0M  other.rs\0");
        let paths: Vec<_> = staged.iter().map(|c| c.path.to_str().unwrap()).collect();
        assert_eq!(paths, ["src/new.rs", "other.rs"]);
        assert_eq!(staged[0].status, 'R');
        assert!(unstaged.is_empty());
    }

    #[test]
    fn commit_files_carry_their_name_status_letter() {
        let changes = parse_name_status("A\tnew.rs\nM\tsrc/lib.rs\nR100\told.rs\tmoved.rs\n");
        let seen: Vec<_> = changes
            .iter()
            .map(|c| (c.path.to_str().unwrap(), c.status))
            .collect();
        assert_eq!(
            seen,
            [("new.rs", 'A'), ("src/lib.rs", 'M'), ("moved.rs", 'R')]
        );
        assert!(changes.iter().all(|c| c.kind == ChangeKind::LastCommit));
    }

    #[test]
    fn groups_files_into_a_flat_list_sorted_by_path() {
        let groups = groups_from_changes(
            vec![
                change("src/main.rs", ChangeKind::Staged),
                change("Cargo.toml", ChangeKind::Staged),
            ],
            vec![],
            vec![],
        );
        assert_eq!(groups.len(), 1);
        let paths: Vec<_> = groups[0].changes.iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, ["Cargo.toml", "src/main.rs"].map(PathBuf::from));
    }

    #[test]
    fn clean_repository_shows_its_last_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "empty",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let repo = Repository::open(path).unwrap();
        assert!(repo.changes().unwrap().is_empty());
    }

    #[test]
    fn discovers_the_worktree_with_gix() {
        let directory = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .current_dir(directory.path())
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            Repository::open(directory.path()).unwrap().root(),
            directory.path()
        );
    }

    #[test]
    fn clean_repository_lists_files_changed_by_the_last_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(path.join("lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
        assert!(
            Command::new("git")
                .current_dir(path)
                .args(["add", "lib.rs"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(path)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "first"
                ])
                .status()
                .unwrap()
                .success()
        );
        let groups = Repository::open(path).unwrap().changes().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].kind, ChangeKind::LastCommit);
        assert_eq!(groups[0].changes[0].path, PathBuf::from("lib.rs"));
    }

    #[test]
    fn reads_older_commits_and_their_file_patches() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(path.join("README.md"), "first\n").unwrap();
        for message in ["first", "second"] {
            if message == "second" {
                std::fs::write(path.join("README.md"), "second\n").unwrap();
            }
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(["add", "README.md"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-m",
                        message,
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let repo = Repository::open(path).unwrap();
        assert_eq!(repo.commit_at(0).unwrap().unwrap().subject, "second");
        let older = repo.commit_at(1).unwrap().unwrap();
        assert_eq!(older.subject, "first");
        let groups = repo.changes_for_commit(&older).unwrap();
        let change = groups[0].changes[0].clone();
        assert!(
            repo.diff_for_commit(&change, &older, 3)
                .unwrap()
                .contains("+first")
        );
    }

    #[test]
    fn stages_and_unstages_only_the_selected_hunk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"],
            &["config", "user.name", "Test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(path)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let original = (1..=14)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        std::fs::write(path.join("sample.rs"), &original).unwrap();
        assert!(
            Command::new("git")
                .current_dir(path)
                .args(["add", "sample.rs"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .current_dir(path)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "first"
                ])
                .status()
                .unwrap()
                .success()
        );
        let changed = original
            .replace("line 1", "first changed")
            .replace("line 14", "last changed");
        std::fs::write(path.join("sample.rs"), changed).unwrap();
        let repo = Repository::open(path).unwrap();
        let change = Change {
            path: "sample.rs".into(),
            kind: ChangeKind::Unstaged,
            status: 'M',
        };
        let patch = crate::app::hunk_patch(&repo.diff(&change, 3).unwrap(), 0).unwrap();
        repo.apply_hunk(&patch, false).unwrap();
        let staged = repo
            .diff(
                &Change {
                    path: "sample.rs".into(),
                    kind: ChangeKind::Staged,
                    status: 'M',
                },
                3,
            )
            .unwrap();
        assert!(staged.contains("first changed"));
        assert!(!staged.contains("last changed"));
        let reverse = crate::app::hunk_patch(&staged, 0).unwrap();
        repo.apply_hunk(&reverse, true).unwrap();
        assert!(
            repo.diff(
                &Change {
                    path: "sample.rs".into(),
                    kind: ChangeKind::Staged,
                    status: 'M',
                },
                3
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn stages_an_untracked_file_as_a_whole_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(
            Command::new("git")
                .current_dir(path)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(path.join("New.lean"), "theorem answer : 1 = 1 := by rfl\n").unwrap();
        let repo = Repository::open(path).unwrap();
        repo.stage_file(Path::new("New.lean")).unwrap();
        let groups = repo.changes().unwrap();
        assert_eq!(groups[0].kind, ChangeKind::Staged);
        assert_eq!(groups[0].changes[0].path, PathBuf::from("New.lean"));
    }

    #[test]
    fn untracked_directory_is_expanded_into_its_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        assert!(
            Command::new("git")
                .current_dir(path)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir(path.join("src")).unwrap();
        std::fs::write(
            path.join("src/New.lean"),
            "theorem answer : 1 = 1 := by rfl\n",
        )
        .unwrap();
        let groups = Repository::open(path).unwrap().changes().unwrap();
        assert_eq!(groups[0].kind, ChangeKind::Untracked);
        assert_eq!(groups[0].changes[0].path, PathBuf::from("src/New.lean"));
    }

    #[test]
    fn parses_branch_log_stats_and_push_state() {
        let log = "\x01aaa\0fix: comments only\n\n 1 file changed, 4 insertions(+), 4 deletions(-)\n\
                   \x01bbb\0feat: real change\n\n 3 files changed, 210 insertions(+), 31 deletions(-)\n\
                   \x01ccc\0test: add only\n\n 1 file changed, 88 insertions(+)\n\
                   \x01ddd\0chore: empty\n";
        let commits = parse_branch_log(log, Some(&["aaa"]));
        let summary: Vec<_> = commits
            .iter()
            .map(|c| {
                (
                    c.commit.revision.as_str(),
                    c.commit.subject.as_str(),
                    c.added,
                    c.removed,
                    c.pushed,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("aaa", "fix: comments only", 4, 4, false),
                ("bbb", "feat: real change", 210, 31, true),
                ("ccc", "test: add only", 88, 0, true),
                ("ddd", "chore: empty", 0, 0, true),
            ]
        );
        assert!(parse_branch_log(log, None).iter().all(|c| !c.pushed));
    }

    fn git(path: &Path, args: &[&str]) {
        let hardened = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ];
        let status = Command::new("git")
            .current_dir(path)
            .args(hardened)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A clone of an upstream with one commit on `main`, switched to `feature`.
    fn feature_clone() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let upstream = directory.path().join("upstream");
        let work = directory.path().join("work");
        std::fs::create_dir(&upstream).unwrap();
        git(&upstream, &["init", "-b", "main"]);
        git(&upstream, &["commit", "--allow-empty", "-m", "base"]);
        git(directory.path(), &["clone", "upstream", "work"]);
        git(&work, &["switch", "-c", "feature"]);
        directory
    }

    fn commit_file(path: &Path, name: &str, text: &str, message: &str) {
        std::fs::write(path.join(name), text).unwrap();
        git(path, &["add", name]);
        git(path, &["commit", "-m", message]);
    }

    #[test]
    fn a_pushed_branch_counts_commits_since_the_default_branch() {
        let directory = feature_clone();
        let work = directory.path().join("work");
        commit_file(&work, "a.txt", "one\n", "first");
        git(&work, &["push", "-u", "origin", "feature"]);
        commit_file(&work, "a.txt", "one\ntwo\nthree\n", "second");
        commit_file(&work, "b.txt", "b\n", "third");

        let history = Repository::open(&work).unwrap().branch_history().unwrap();
        assert_eq!(history.base, "origin/main");
        let rows: Vec<_> = history
            .commits
            .iter()
            .map(|c| (c.commit.subject.as_str(), c.added, c.removed, c.pushed))
            .collect();
        assert_eq!(
            rows,
            [
                ("third", 1, 0, false),
                ("second", 2, 0, false),
                ("first", 1, 0, true)
            ]
        );
        assert_eq!(history.behind, 0);
    }

    #[test]
    fn a_branch_never_pushed_has_history_and_nothing_pushed() {
        let directory = feature_clone();
        let work = directory.path().join("work");
        commit_file(&work, "a.txt", "one\n", "first");

        let history = Repository::open(&work).unwrap().branch_history().unwrap();
        assert_eq!(history.base, "origin/main");
        assert_eq!(history.commits.len(), 1);
        assert!(!history.commits[0].pushed);
    }

    #[test]
    fn the_default_branch_itself_has_no_branch_history() {
        let directory = feature_clone();
        let work = directory.path().join("work");
        git(&work, &["switch", "main"]);
        let history = Repository::open(&work).unwrap().branch_history();
        assert!(
            history
                .as_ref()
                .is_none_or(|history| history.commits.is_empty()),
            "{history:?}"
        );
    }
}
