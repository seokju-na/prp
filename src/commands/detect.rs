use crate::commands::Outcome;
use crate::git::Git;
use crate::release_record::{RELEASES_DIR, ReleaseRecord};
use crate::workspace::Workspace;
use anyhow::{Context, Result, ensure};
use clap::Args;
use semver::Version;
use serde::Serialize;

#[derive(Args, Default)]
pub struct DetectArgs {
  /// Look for a release added after this commit, such as `github.event.before`, instead of
  /// only in the current one. Ignored when empty or all zeros.
  #[arg(long)]
  pub since: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Detected {
  id: Option<String>,
  packages: Vec<DetectedPackage>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct DetectedPackage {
  name: String,
  path: String,
  prev_version: String,
  version: String,
  tag: String,
}

pub fn detect(workspace: &Workspace, args: DetectArgs) -> Result<Outcome> {
  let detected = find_release(workspace, args.since.as_deref())?;
  println!("{}", serde_json::to_string(&detected)?);
  Ok(Outcome::Done)
}

fn find_release(workspace: &Workspace, since: Option<&str>) -> Result<Detected> {
  let git = &workspace.git;
  let Some(base) = base_commit(git, since)? else {
    return Ok(Detected::default());
  };
  let added = git.added_paths(&base, "HEAD", RELEASES_DIR)?;
  let branch = git.branch().ok();
  let selected = ReleaseRecord::select_added(
    &workspace.root,
    branch.as_deref(),
    &added,
    &workspace.packages,
  )?;
  let Some((id, record)) = selected else {
    return Ok(Detected::default());
  };

  let packages = record
    .resolve(&workspace.packages)?
    .into_iter()
    .map(|(package, record)| {
      let version = Version::parse(&record.next_version)?;
      Ok(DetectedPackage {
        name: package.name().to_string(),
        path: package.id(),
        prev_version: record.prev_version.clone(),
        version: record.next_version.clone(),
        tag: package.tag(&workspace.config.git, &version),
      })
    })
    .collect::<Result<_>>()?;
  Ok(Detected {
    id: Some(id),
    packages,
  })
}

/// The commit to compare with, or `None` for the first commit of a repository.
fn base_commit(git: &Git, since: Option<&str>) -> Result<Option<String>> {
  // GitHub sends zeros as the previous commit of a new branch.
  if let Some(since) = since.filter(|since| since.chars().any(|c| c != '0')) {
    return git
      .resolve(since)
      .map(Some)
      .with_context(|| format!("Cannot find commit \"{since}\", its history may not be fetched"));
  }
  let parent = git.parents("HEAD")?.into_iter().next();
  // Without its parent, every release file would look like a new one.
  ensure!(
    parent.is_some() || !git.shallow()?,
    "The parent of the current commit is not fetched, fetch at least 2 commits"
  );
  Ok(parent)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::config::{CONFIG_PATH, ResolvedConfig};
  use rstest::rstest;
  use std::path::Path;
  use tempfile::TempDir;

  const ZEROS: &str = "0000000000000000000000000000000000000000";

  struct Repo(TempDir);

  impl Repo {
    fn new() -> Self {
      let repo = Self(TempDir::new().unwrap());
      repo.git(&["init", "--quiet", "--initial-branch", "main"]);
      repo.write(
        CONFIG_PATH,
        "[packages]\nincludes = [\"packages/*\"]\n[packages.\"packages/a\"]\nname = \"a\"\n",
      );
      repo.set_version("1.0.0");
      repo.commit("init");
      repo
    }

    fn root(&self) -> &Path {
      self.0.path()
    }

    fn git(&self, args: &[&str]) -> String {
      Git::new(self.root()).run(args).unwrap()
    }

    fn write(&self, path: &str, content: &str) {
      let path = self.root().join(path);
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(path, content).unwrap();
    }

    fn set_version(&self, version: &str) {
      let manifest = format!(r#"{{ "name": "@test/a", "version": "{version}" }}"#);
      self.write("packages/a/package.json", &manifest);
    }

    fn commit(&self, message: &str) -> String {
      self.git(&["add", "--all"]);
      self.git(&[
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--quiet",
        "--allow-empty",
        "--message",
        message,
      ]);
      self.git(&["rev-parse", "HEAD"]).trim().to_string()
    }

    fn record(&self, branch: &str, id: &str, prev: &str, next: &str) {
      self.write(
        &format!("{RELEASES_DIR}/{branch}/{id}.toml"),
        &format!(
          "[packages.\"packages/a\"]\nprev_version = \"{prev}\"\nnext_version = \"{next}\"\nbump_rule = {{ type = \"minor\" }}\n"
        ),
      );
    }

    fn release(&self, id: &str, prev: &str, next: &str) -> String {
      self.set_version(next);
      self.record("main", id, prev, next);
      self.commit("release")
    }

    fn detect(&self, since: Option<&str>) -> Result<Detected> {
      detect_in(self.root(), since)
    }
  }

  fn detect_in(root: &Path, since: Option<&str>) -> Result<Detected> {
    let config = ResolvedConfig::load(&root.join(CONFIG_PATH))?;
    find_release(&Workspace::load(root, config)?, since)
  }

  fn released(id: &str, prev: &str, next: &str) -> Detected {
    Detected {
      id: Some(id.to_string()),
      packages: vec![DetectedPackage {
        name: "a".to_string(),
        path: "packages/a".to_string(),
        prev_version: prev.to_string(),
        version: next.to_string(),
        tag: format!("a-v{next}"),
      }],
    }
  }

  #[rstest]
  #[case::default(None)]
  #[case::empty(Some(""))]
  #[case::new_branch(Some(ZEROS))]
  fn finds_the_release_of_the_current_commit(#[case] since: Option<&str>) {
    let repo = Repo::new();
    assert_eq!(repo.detect(since).unwrap(), Detected::default());

    repo.release("1", "1.0.0", "1.1.0");
    assert_eq!(repo.detect(since).unwrap(), released("1", "1.0.0", "1.1.0"));

    repo.commit("later");
    assert_eq!(repo.detect(since).unwrap(), Detected::default());
  }

  #[test]
  fn finds_the_newest_release_since_a_commit() {
    let repo = Repo::new();
    let before = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.release("1", "1.0.0", "1.1.0");
    repo.release("2", "1.1.0", "1.2.0");
    let after = repo.commit("later");

    assert_eq!(
      repo.detect(Some(&before)).unwrap(),
      released("2", "1.1.0", "1.2.0")
    );
    assert_eq!(repo.detect(Some(&after)).unwrap(), Detected::default());
  }

  #[test]
  fn finds_the_release_of_a_merge_commit() {
    let repo = Repo::new();
    repo.git(&["checkout", "--quiet", "-b", "prp/main"]);
    repo.release("1", "1.0.0", "1.1.0");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.git(&["merge", "--quiet", "--no-ff", "--no-commit", "prp/main"]);
    repo.commit("merge");

    assert_eq!(repo.detect(None).unwrap(), released("1", "1.0.0", "1.1.0"));
  }

  #[test]
  fn ignores_a_release_of_another_branch() {
    let repo = Repo::new();
    repo.record("release/0.x", "1", "0.1.0", "0.2.0");
    repo.commit("merge back");

    assert_eq!(repo.detect(None).unwrap(), Detected::default());
  }

  #[test]
  fn fails_when_versions_do_not_match_the_release() {
    let repo = Repo::new();
    repo.record("main", "1", "1.0.0", "1.1.0");
    repo.commit("release");

    let error = repo.detect(None).unwrap_err();
    assert!(error.to_string().contains("does not match the versions"));
  }

  #[test]
  fn fails_when_history_is_not_fetched() {
    let repo = Repo::new();
    let before = repo.git(&["rev-parse", "HEAD"]).trim().to_string();
    repo.release("1", "1.0.0", "1.1.0");
    repo.commit("later");
    let clone = TempDir::new().unwrap();
    let url = format!("file://{}", repo.root().display());
    Git::new(clone.path())
      .run(&["clone", "--quiet", "--depth", "1", &url, "."])
      .unwrap();

    let error = detect_in(clone.path(), None).unwrap_err();
    assert!(error.to_string().contains("fetch at least 2 commits"));
    let error = detect_in(clone.path(), Some(&before)).unwrap_err();
    assert!(error.to_string().contains("Cannot find commit"));
  }
}
