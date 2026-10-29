use crate::diff::smallest_unified_diff;
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub name: String,
    pub folders: BTreeMap<String, Folder>,
    pub changes: Vec<Change>,
}

impl Folder {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            folders: BTreeMap::new(),
            changes: Vec::new(),
        }
    }

    fn insert(&mut self, change: Change) {
        let mut components = change.path.components().peekable();
        let mut current = self;
        while let Some(component) = components.next() {
            let name = component.as_os_str().to_string_lossy().into_owned();
            if components.peek().is_some() {
                current = current
                    .folders
                    .entry(name.clone())
                    .or_insert_with(|| Folder::new(name));
            } else {
                current.changes.push(change.clone());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeGroup {
    pub kind: ChangeKind,
    pub root: Folder,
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

    pub fn changes(&self) -> Result<Vec<ChangeGroup>> {
        let status = run_git_bytes(&self.root, ["status", "--porcelain=v1", "-z"])?;
        let mut staged = Vec::new();
        let mut unstaged = Vec::new();
        let mut untracked = Vec::new();

        for record in status
            .split(|byte| *byte == 0)
            .filter(|record| !record.is_empty())
        {
            let record = std::str::from_utf8(record).context("Git returned a non-UTF-8 path")?;
            if record.len() < 3 {
                continue;
            }
            let xy = &record[..2];
            let path_text = &record[3..];
            let path = PathBuf::from(path_text);
            if xy == "??" {
                if path_text.ends_with('/') {
                    untracked.extend(self.untracked_files(&path)?);
                } else {
                    untracked.push(Change {
                        path,
                        kind: ChangeKind::Untracked,
                    });
                }
                continue;
            }
            let mut chars = xy.chars();
            if chars.next().unwrap() != ' ' {
                staged.push(Change {
                    path: path.clone(),
                    kind: ChangeKind::Staged,
                });
            }
            if chars.next().unwrap() != ' ' {
                unstaged.push(Change {
                    path,
                    kind: ChangeKind::Unstaged,
                });
            }
        }

        let mut groups = groups_from_changes(staged, unstaged, untracked);
        if !groups
            .iter()
            .any(|group| matches!(group.kind, ChangeKind::Staged | ChangeKind::Unstaged))
            && self.has_head()
        {
            let names = run_git(
                &self.root,
                [
                    "diff-tree",
                    "--root",
                    "--no-commit-id",
                    "--name-only",
                    "-r",
                    "HEAD",
                ],
            )?;
            let last_commit = names
                .lines()
                .filter(|path| !path.is_empty())
                .map(|path| Change {
                    path: PathBuf::from(path),
                    kind: ChangeKind::LastCommit,
                })
                .collect();
            let last_group = group_from_changes(ChangeKind::LastCommit, last_commit);
            if !last_group.root.changes.is_empty() || !last_group.root.folders.is_empty() {
                groups.push(last_group);
            }
        }
        Ok(groups)
    }

    pub fn diff(&self, change: &Change) -> Result<String> {
        let path = change.path.to_string_lossy();
        let args: Vec<&str> = match change.kind {
            ChangeKind::Staged => vec!["diff", "--cached", "--", &path],
            ChangeKind::Unstaged => vec!["diff", "--", &path],
            ChangeKind::LastCommit => vec!["show", "--format=", "--", &path],
            ChangeKind::Untracked => return self.untracked_diff(&change.path),
        };
        let git_patch = run_git(&self.root, args)?;
        Ok(self.adaptive_text_diff(change).unwrap_or(git_patch))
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

    fn untracked_files(&self, directory: &Path) -> Result<Vec<Change>> {
        let output = run_git_bytes(
            &self.root,
            ["ls-files", "--others", "--exclude-standard", "-z", "--"],
        )?;
        Ok(output
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .filter_map(|path| std::str::from_utf8(path).ok())
            .map(PathBuf::from)
            .filter(|path| path.starts_with(directory))
            .map(|path| Change {
                path,
                kind: ChangeKind::Untracked,
            })
            .collect())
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
            ["rm", "--cached", "--ignore-unmatch", "--", &path],
        )
        .map(|_| ())
    }

    fn adaptive_text_diff(&self, change: &Change) -> Option<String> {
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
            .status()
            .is_ok_and(|status| status.success())
    }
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
        (!group.root.changes.is_empty() || !group.root.folders.is_empty()).then_some(group)
    })
    .collect()
}

fn group_from_changes(kind: ChangeKind, changes: Vec<Change>) -> ChangeGroup {
    let mut root = Folder::new(kind.label());
    for change in changes {
        root.insert(change);
    }
    ChangeGroup { kind, root }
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
        }
    }

    #[test]
    fn groups_files_into_a_sorted_directory_tree() {
        let groups = groups_from_changes(
            vec![
                change("src/main.rs", ChangeKind::Staged),
                change("Cargo.toml", ChangeKind::Staged),
            ],
            vec![],
            vec![],
        );
        assert_eq!(groups.len(), 1);
        let root = &groups[0].root;
        assert_eq!(root.changes[0].path, PathBuf::from("Cargo.toml"));
        assert_eq!(
            root.folders["src"].changes[0].path,
            PathBuf::from("src/main.rs")
        );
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
        assert_eq!(groups[0].root.changes[0].path, PathBuf::from("lib.rs"));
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
        };
        let patch = crate::app::hunk_patch(&repo.diff(&change).unwrap(), 0).unwrap();
        repo.apply_hunk(&patch, false).unwrap();
        let staged = repo
            .diff(&Change {
                path: "sample.rs".into(),
                kind: ChangeKind::Staged,
            })
            .unwrap();
        assert!(staged.contains("first changed"));
        assert!(!staged.contains("last changed"));
        let reverse = crate::app::hunk_patch(&staged, 0).unwrap();
        repo.apply_hunk(&reverse, true).unwrap();
        assert!(
            repo.diff(&Change {
                path: "sample.rs".into(),
                kind: ChangeKind::Staged
            })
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
        assert_eq!(groups[0].root.changes[0].path, PathBuf::from("New.lean"));
    }

    #[test]
    fn untracked_directory_is_expanded_into_a_real_tree() {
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
        assert_eq!(
            groups[0].root.folders["src"].changes[0].path,
            PathBuf::from("src/New.lean")
        );
    }
}
