use std::path::Path;
use std::process::Command;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum GitError {
    #[error("Git command failed: {0}")]
    CommandFailed(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TurnSnapshot {
    pub turn_id: String,
    pub commit_or_stash_sha: String,
    pub had_uncommitted_changes: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

pub struct GitSnapshotManager;

impl GitSnapshotManager {
    /// Checks whether the given workspace path is inside an active git repository.
    pub fn is_git_repo(workspace: &Path) -> bool {
        Command::new("git")
            .arg("rev-parse")
            .arg("--is-inside-work-tree")
            .current_dir(workspace)
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    /// Returns the current active branch name if inside a git repository.
    pub fn current_branch(workspace: &Path) -> Option<String> {
        let output = Command::new("git")
            .arg("rev-parse")
            .arg("--abbrev-ref")
            .arg("HEAD")
            .current_dir(workspace)
            .output()
            .ok()?;
        if output.status.success() {
            let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !branch.is_empty() {
                return Some(branch);
            }
        }
        None
    }

    /// Checks if the working tree has uncommitted modifications or untracked files.
    pub fn has_uncommitted_changes(workspace: &Path) -> Result<bool, GitError> {
        let output = Command::new("git")
            .arg("status")
            .arg("--porcelain")
            .current_dir(workspace)
            .output()?;

        if !output.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(!stdout.trim().is_empty())
    }

    /// Returns git diff summary (`git diff --stat`) and porcelain status.
    pub fn get_diff_summary(workspace: &Path) -> Result<String, GitError> {
        if !Self::is_git_repo(workspace) {
            return Ok(String::new());
        }
        let status_out = Command::new("git")
            .arg("status")
            .arg("--short")
            .current_dir(workspace)
            .output()?;
        let status = String::from_utf8_lossy(&status_out.stdout).trim().to_string();

        let diff_out = Command::new("git")
            .arg("diff")
            .arg("--stat")
            .current_dir(workspace)
            .output()?;
        let diff_stat = String::from_utf8_lossy(&diff_out.stdout).trim().to_string();

        let mut summary = String::new();
        if !status.is_empty() {
            summary.push_str("Modified/Untracked files:\n");
            summary.push_str(&status);
            summary.push('\n');
        }
        if !diff_stat.is_empty() {
            summary.push_str("Diff stat:\n");
            summary.push_str(&diff_stat);
        }
        Ok(summary)
    }

    /// Creates a non-destructive turn snapshot before an agent turn executes tools.
    /// Uses `git stash create` or `HEAD` SHA.
    ///
    /// Compass Rule: 1 snapshot per agent turn (not per patch), zero cost on non-git repos.
    pub fn create_turn_snapshot(
        workspace: &Path,
        turn_id: &str,
    ) -> Result<Option<TurnSnapshot>, GitError> {
        if !Self::is_git_repo(workspace) {
            tracing::warn!("Workspace is not a git repository. Turn snapshots disabled.");
            return Ok(None);
        }

        let is_dirty = Self::has_uncommitted_changes(workspace)?;
        if is_dirty {
            tracing::warn!(
                "Working tree has uncommitted changes prior to turn '{}'.",
                turn_id
            );
        }

        // Try `git stash create` which generates a commit object representing
        // the current worktree state without modifying HEAD or index.
        let stash_output = Command::new("git")
            .arg("stash")
            .arg("create")
            .arg(format!("nexus-turn-{}", turn_id))
            .current_dir(workspace)
            .output()?;

        let stash_sha = String::from_utf8_lossy(&stash_output.stdout)
            .trim()
            .to_string();

        let ref_sha = if !stash_sha.is_empty() {
            stash_sha
        } else {
            // Clean worktree: grab current HEAD commit SHA
            let head_output = Command::new("git")
                .arg("rev-parse")
                .arg("HEAD")
                .current_dir(workspace)
                .output()?;

            if !head_output.status.success() {
                return Err(GitError::CommandFailed(
                    "Failed to resolve HEAD commit".to_string(),
                ));
            }
            String::from_utf8_lossy(&head_output.stdout)
                .trim()
                .to_string()
        };

        Ok(Some(TurnSnapshot {
            turn_id: turn_id.to_string(),
            commit_or_stash_sha: ref_sha,
            had_uncommitted_changes: is_dirty,
            created_at: chrono::Utc::now(),
        }))
    }

    /// Restores the workspace to the state captured in `snapshot` and removes files created in that turn.
    pub fn restore_turn_snapshot(
        workspace: &Path,
        snapshot: &TurnSnapshot,
        files_created: &[String],
    ) -> Result<(), GitError> {
        if !Self::is_git_repo(workspace) {
            return Err(GitError::CommandFailed(
                "Workspace is not a git repository".to_string(),
            ));
        }

        // Remove newly created files from the reverted turn before restoring pre-turn content
        for rel in files_created {
            let candidate = workspace.join(rel);
            if candidate.is_file() {
                let _ = std::fs::remove_file(&candidate);
            }
        }

        let reset_out = Command::new("git")
            .arg("checkout")
            .arg("HEAD")
            .arg("--")
            .arg(".")
            .current_dir(workspace)
            .output()?;
        if !reset_out.status.success() {
            return Err(GitError::CommandFailed(
                String::from_utf8_lossy(&reset_out.stderr).to_string(),
            ));
        }

        if snapshot.had_uncommitted_changes {
            let apply_out = Command::new("git")
                .arg("stash")
                .arg("apply")
                .arg("--quiet")
                .arg(&snapshot.commit_or_stash_sha)
                .current_dir(workspace)
                .output()?;
            if !apply_out.status.success() {
                return Err(GitError::CommandFailed(
                    String::from_utf8_lossy(&apply_out.stderr).to_string(),
                ));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_git_repo_detection() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        assert!(GitSnapshotManager::is_git_repo(repo_root));

        let non_git = std::env::temp_dir();
        // Temp dir may or may not be git repo, but won't crash
        let _ = GitSnapshotManager::is_git_repo(&non_git);
    }

    #[test]
    fn test_create_turn_snapshot() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let snapshot =
            GitSnapshotManager::create_turn_snapshot(repo_root, "test-turn-123").unwrap();
        assert!(snapshot.is_some());
        let snap = snapshot.unwrap();
        assert_eq!(snap.turn_id, "test-turn-123");
        assert!(!snap.commit_or_stash_sha.is_empty());
    }

    #[test]
    fn test_restore_turn_snapshot_reverts_changes() {
        let temp_dir =
            std::env::temp_dir().join(format!("nexus_undo_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();

        Command::new("git").arg("init").current_dir(&temp_dir).output().unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@nexus.local"])
            .current_dir(&temp_dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Nexus Test"])
            .current_dir(&temp_dir)
            .output()
            .unwrap();

        std::fs::write(temp_dir.join("lib.rs"), "pub fn v1() {}\n").unwrap();
        Command::new("git").args(["add", "."]).current_dir(&temp_dir).output().unwrap();
        Command::new("git").args(["commit", "-m", "init"]).current_dir(&temp_dir).output().unwrap();

        // Take snapshot on clean tree, then simulate AI edits + file creation
        let snap = GitSnapshotManager::create_turn_snapshot(&temp_dir, "t1")
            .unwrap()
            .unwrap();
        std::fs::write(temp_dir.join("lib.rs"), "pub fn broken() {}\n").unwrap();
        std::fs::write(temp_dir.join("extra.rs"), "pub fn extra() {}\n").unwrap();

        GitSnapshotManager::restore_turn_snapshot(&temp_dir, &snap, &["extra.rs".to_string()])
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(temp_dir.join("lib.rs")).unwrap(),
            "pub fn v1() {}\n"
        );
        assert!(!temp_dir.join("extra.rs").exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
