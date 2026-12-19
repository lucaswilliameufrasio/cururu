//! Whole-codebase review input: the committed files at one revision, shown to
//! the review pipeline as a diff from the empty tree so chunking, anchors,
//! validation and context are reused unchanged.

use crate::scm::ScmProvider;
use std::fmt::Write as _;

/// Default bound on the file content collected for one codebase review.
pub const DEFAULT_MAX_BYTES: usize = 1_000_000;
/// Most files read for one codebase review; empty and binary files do not
/// count toward the byte bound but still cost a read each.
pub const MAX_FILES: usize = 5_000;

/// One file of the selection that reaches the diff.
#[derive(Debug)]
pub enum CodebaseFile {
    Text {
        path: String,
        content: String,
    },
    /// Binary content, shown as a binary change so the pipeline reports it as
    /// not reviewed.
    Binary {
        path: String,
    },
}

/// Whether `path` can be written into a `diff --git` header unambiguously.
pub fn header_safe(path: &str) -> bool {
    !path.chars().any(char::is_control) && !path.contains(" b/")
}

/// Diff that adds every file to an empty tree. Empty files are left out:
/// they have nothing to review.
#[must_use]
pub fn diff_from_empty_tree(files: &[CodebaseFile]) -> String {
    let mut diff = String::new();
    for file in files {
        match file {
            CodebaseFile::Binary { path } => {
                let _ = write!(
                    diff,
                    "diff --git a/{path} b/{path}\nnew file mode 100644\nBinary files /dev/null and b/{path} differ\n"
                );
            }
            CodebaseFile::Text { path, content } => {
                if content.is_empty() {
                    continue;
                }
                let lines: Vec<&str> = content.split_inclusive('\n').collect();
                let _ = write!(
                    diff,
                    "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
                    lines.len()
                );
                for line in &lines {
                    diff.push('+');
                    diff.push_str(line);
                }
                if !content.ends_with('\n') {
                    diff.push_str("\n\\ No newline at end of file\n");
                }
            }
        }
    }
    diff
}

/// The files of a codebase review and the paths `review.ignore` left out.
#[derive(Debug)]
pub struct Selection {
    /// Blobs that reach the diff, as text or as a binary change.
    pub files: Vec<CodebaseFile>,
    pub ignored: Vec<String>,
    /// Paths that cannot be reviewed as text and have no diff entry: paths
    /// unsafe in a diff header, gitlinks and blobs that do not fit the
    /// remaining `codebase.max_bytes` budget. They are reported, never
    /// silently classified as binary or left out of the coverage.
    pub not_reviewed: Vec<String>,
}

/// Collect the selected committed files at `revision` through any SCM
/// adapter (a local checkout or the hosting API). Each blob is read within
/// the remaining `max_bytes` budget; a file that does not fit is listed as
/// not reviewed instead of failing the whole review.
pub async fn collect(
    scm: &dyn ScmProvider,
    revision: &str,
    patterns: &[String],
    ignore: &globset::GlobSet,
    max_bytes: usize,
) -> anyhow::Result<Selection> {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(globset::Glob::new(pattern).map_err(|error| {
            anyhow::anyhow!("invalid codebase path pattern {pattern}: {error}")
        })?);
    }
    let selection = builder.build()?;
    let (mut entries, ignored_entries): (Vec<_>, Vec<_>) = scm
        .list_repository_entries_at_revision(revision)
        .await?
        .into_iter()
        .filter(|entry| patterns.is_empty() || selection.is_match(&entry.path))
        .partition(|entry| !ignore.is_match(&entry.path));
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    let mut ignored: Vec<String> = ignored_entries
        .into_iter()
        .map(|entry| entry.path)
        .collect();
    ignored.sort();
    anyhow::ensure!(
        !entries.is_empty(),
        "no committed file matches the codebase selection"
    );
    anyhow::ensure!(
        entries.len() <= MAX_FILES,
        "the selection has {} files, more than {MAX_FILES}; select fewer paths (for example --path 'src/**')",
        entries.len()
    );
    let mut total = 0usize;
    let mut files = Vec::with_capacity(entries.len());
    let mut not_reviewed = Vec::new();
    for entry in entries {
        // A gitlink is a submodule commit, not a file: nothing to read, but
        // it must appear in the coverage report instead of being dropped.
        if entry.kind == crate::scm::RepositoryEntryKind::Gitlink {
            not_reviewed.push(entry.path);
            continue;
        }
        if !header_safe(&entry.path) {
            not_reviewed.push(entry.path);
            continue;
        }
        let remaining = max_bytes.saturating_sub(total);
        let file = match scm
            .fetch_repository_blob(&entry, revision, remaining)
            .await?
        {
            crate::scm::BlobContent::Text(content)
                if content.contains('\0') || content.contains('\u{FFFD}') =>
            {
                CodebaseFile::Binary { path: entry.path }
            }
            crate::scm::BlobContent::Text(content) => {
                total = total.saturating_add(content.len());
                CodebaseFile::Text {
                    path: entry.path,
                    content,
                }
            }
            // Binary content is still shown as a binary change, so the
            // pipeline reports it as not reviewed in the usual section.
            crate::scm::BlobContent::NotText => CodebaseFile::Binary { path: entry.path },
            // A text blob that does not fit is reported by name with the
            // other coverage gaps; it must not look like a binary file.
            crate::scm::BlobContent::TooLarge => {
                not_reviewed.push(entry.path);
                continue;
            }
        };
        files.push(file);
    }
    not_reviewed.sort();
    Ok(Selection {
        files,
        ignored,
        not_reviewed,
    })
}

/// A hosted repository seen at one fixed revision: both its base and its
/// head are that revision, so the trusted configuration, repository context
/// and files of a codebase review all come from the commit being reviewed.
pub struct AtRevision<'a> {
    inner: &'a dyn ScmProvider,
    revision: String,
}

impl<'a> AtRevision<'a> {
    pub fn new(inner: &'a dyn ScmProvider, revision: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "a codebase review needs a full 40-character commit SHA"
        );
        Ok(Self { inner, revision })
    }
}

#[async_trait::async_trait]
impl ScmProvider for AtRevision<'_> {
    async fn fetch_head_sha(&self) -> anyhow::Result<String> {
        Ok(self.revision.clone())
    }
    async fn fetch_base_sha(&self) -> anyhow::Result<String> {
        Ok(self.revision.clone())
    }
    async fn fetch_diff_with_limit(&self, _: usize) -> anyhow::Result<(String, bool)> {
        anyhow::bail!("a codebase review has no change-request diff")
    }
    async fn fetch_file_at_ref(&self, path: &str, revision: &str) -> anyhow::Result<String> {
        self.inner.fetch_file_at_ref(path, revision).await
    }
    async fn list_repository_paths_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.list_repository_paths_at_revision(revision).await
    }
    async fn list_repository_entries_at_revision(
        &self,
        revision: &str,
    ) -> anyhow::Result<Vec<crate::scm::RepositoryEntry>> {
        self.inner
            .list_repository_entries_at_revision(revision)
            .await
    }
    async fn fetch_repository_blob(
        &self,
        entry: &crate::scm::RepositoryEntry,
        revision: &str,
        max_bytes: usize,
    ) -> anyhow::Result<crate::scm::BlobContent> {
        self.inner
            .fetch_repository_blob(entry, revision, max_bytes)
            .await
    }
    async fn fetch_config_toml(&self, revision: &str) -> anyhow::Result<Option<String>> {
        self.inner.fetch_config_toml(revision).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) {
        assert!(
            std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    #[tokio::test]
    async fn collects_selected_files_and_reports_what_does_not_fit() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "t@example.invalid"]);
        git(dir.path(), &["config", "user.name", "t"]);
        for (path, content) in [
            ("src/lib.rs", b"pub fn a() {}\n".as_slice()),
            ("src/gen/out.rs", b"generated\n"),
            ("docs/guide.md", b"# Guide\n"),
            ("assets/logo.png", b"\x89PNG\x00\x01"),
            ("big.txt", b"0123456789ABCDEFGHIJKL\n"),
            ("odd\nname.txt", b"text\n"),
        ] {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        // A submodule is a gitlink in the tree, not a file.
        let commit = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let gitlink = format!("160000,{},vendor/sub", commit.trim());
        git(
            dir.path(),
            &["update-index", "--add", "--cacheinfo", &gitlink],
        );
        git(dir.path(), &["commit", "-q", "-m", "submodule"]);
        // Uncommitted content is never part of the review.
        std::fs::write(dir.path().join("src/lib.rs"), "uncommitted\n").unwrap();
        let local = crate::local_git::LocalGit::new(dir.path());
        let head = crate::scm::ScmProvider::fetch_head_sha(&local)
            .await
            .unwrap();
        let ignore = {
            let mut builder = globset::GlobSetBuilder::new();
            builder.add(globset::Glob::new("**/gen/**").unwrap());
            builder.build().unwrap()
        };
        let names = |files: &[CodebaseFile]| -> Vec<String> {
            files
                .iter()
                .map(|file| match file {
                    CodebaseFile::Text { path, .. } => path.clone(),
                    CodebaseFile::Binary { path } => format!("{path} (binary)"),
                })
                .collect()
        };

        let selection = collect(&local, &head, &[], &ignore, 1000).await.unwrap();
        assert_eq!(selection.ignored, ["src/gen/out.rs"]);
        assert_eq!(selection.not_reviewed, ["odd\nname.txt", "vendor/sub"]);
        let all = selection.files;
        assert_eq!(
            names(&all),
            [
                "assets/logo.png (binary)",
                "big.txt",
                "docs/guide.md",
                "src/lib.rs"
            ]
        );
        assert!(
            matches!(&all[3], CodebaseFile::Text { content, .. } if content == "pub fn a() {}\n")
        );

        let src = collect(&local, &head, &["src/**".into()], &ignore, 1000)
            .await
            .unwrap()
            .files;
        assert_eq!(names(&src), ["src/lib.rs"]);

        // A text file that does not fit the remaining budget is reported by
        // name, never turned into a binary change and never a hard failure.
        let tight = collect(&local, &head, &[], &ignore, 20).await.unwrap();
        assert_eq!(
            tight.not_reviewed,
            ["big.txt", "odd\nname.txt", "src/lib.rs", "vendor/sub"]
        );
        assert_eq!(
            names(&tight.files),
            ["assets/logo.png (binary)", "docs/guide.md"]
        );
        assert!(
            collect(&local, &head, &["nothing/**".into()], &ignore, 1000)
                .await
                .is_err()
        );
    }

    #[test]
    fn files_become_a_diff_from_the_empty_tree_with_every_line_anchorable() {
        let files = [
            CodebaseFile::Text {
                path: "src/a.rs".into(),
                content: "fn a() {}\nfn b() {}\n".into(),
            },
            CodebaseFile::Text {
                path: "src/empty.rs".into(),
                content: String::new(),
            },
            CodebaseFile::Text {
                path: "README".into(),
                content: "no newline".into(),
            },
            CodebaseFile::Binary {
                path: "logo.png".into(),
            },
        ];
        let diff = diff_from_empty_tree(&files);
        let parsed = crate::diff::parse_unified_diff(&diff);
        let lines: Vec<(&str, Vec<u32>)> = parsed
            .iter()
            .map(|file| (file.path.as_str(), file.right_lines.clone()))
            .collect();
        assert_eq!(
            lines,
            [
                ("src/a.rs", vec![1, 2]),
                ("README", vec![1]),
                ("logo.png", vec![])
            ]
        );
        assert!(!diff.contains("src/empty.rs"));
        assert!(diff.contains("+no newline\n\\ No newline at end of file\n"));
        assert!(diff.contains("Binary files /dev/null and b/logo.png differ"));
        assert!(
            !diff.contains("evil"),
            "an unsafe path never reaches a diff header"
        );
        assert!(header_safe("src/a b.rs") && !header_safe("a b/c") && !header_safe("x\ny"));
    }
}
