//! Source `files`: review explicit files, directories, globs or a pasted
//! snippet from disk as existing code, with or without a Git repository.
//! No token, network or `origin` remote is needed. `.gitignore` is respected
//! only for walked/globbed inputs inside a Git repository; a path the user
//! named literally is never dropped by `.gitignore` or `review.ignore`.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context as _;
use sha2::Digest as _;

use crate::codebase::{CodebaseFile, MAX_FILES, diff_from_empty_tree, header_safe};
use crate::config::AppConfig;
use crate::review_input::{self, PreparedReview};

/// A pasted snippet with the name it is shown under in findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snippet {
    pub name: String,
    pub content: String,
}

/// Files collected for a `files` review, the ignored paths and their notices.
#[derive(Debug, Default)]
pub struct Collection {
    pub files: Vec<CodebaseFile>,
    pub skipped: Vec<String>,
    pub warnings: Vec<String>,
}

fn has_glob(text: &str) -> bool {
    text.contains(['*', '?', '[', '{'])
}

fn normalize(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}

fn display_path(path: &Path, absolute_input: bool, root: &Path) -> String {
    let path = if absolute_input || root == Path::new(".") {
        normalize(path)
    } else if let Ok(relative) = path.strip_prefix(root) {
        normalize(relative)
    } else {
        normalize(path)
    };
    path.to_string_lossy().replace('\\', "/")
}

/// Bound on entries visited while walking directories for `files`.
const MAX_WALK_ENTRIES: usize = 10_000;
/// Bound on directory depth while walking for `files`.
const MAX_WALK_DEPTH: usize = 64;

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let mut seen = 0usize;
    walk_files_limited(dir, out, &mut seen, 0, MAX_WALK_ENTRIES)
}

fn walk_files_limited(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    seen: &mut usize,
    depth: usize,
    max_entries: usize,
) -> anyhow::Result<()> {
    if depth > MAX_WALK_DEPTH {
        anyhow::bail!("directory walk exceeds the depth limit of {MAX_WALK_DEPTH}");
    }
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?;
    let mut entries: Vec<_> = entries.collect::<Result<_, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        *seen += 1;
        if *seen > max_entries {
            anyhow::bail!(
                "directory walk exceeds {max_entries} entries; select fewer paths or a narrower glob"
            );
        }
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            walk_files_limited(&path, out, seen, depth + 1, max_entries)?;
        } else if file_type.is_file() {
            out.push(path);
        }
        // Symlinks are never followed: they can escape the selected tree or loop.
    }
    Ok(())
}

fn git_root_for(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let root = String::from_utf8(output.stdout).ok()?;
    let root = root.trim();
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// Paths in `files` ignored by Git (only meaningful inside a repository).
fn git_ignored(repo_root: &Path, files: &[PathBuf]) -> HashSet<PathBuf> {
    let mut ignored = HashSet::new();
    let Ok(repo_canon) = std::fs::canonicalize(repo_root) else {
        return ignored;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut relative: Vec<(PathBuf, String)> = Vec::new();
    for file in files {
        let absolute = if file.is_absolute() {
            file.clone()
        } else {
            cwd.join(file)
        };
        let canonical = std::fs::canonicalize(&absolute).unwrap_or(absolute);
        if let Ok(rel) = canonical.strip_prefix(&repo_canon) {
            let text = rel.to_string_lossy().replace('\\', "/");
            if !text.is_empty() {
                relative.push((file.clone(), text));
            }
        }
    }
    if relative.is_empty() {
        return ignored;
    }
    let Ok(mut child) = Command::new("git")
        .current_dir(&repo_canon)
        .args([
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "--stdin",
            "-z",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ignored;
    };
    let input: Vec<u8> = relative
        .iter()
        .flat_map(|(_, rel)| rel.bytes().chain(std::iter::once(0)))
        .collect();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        })
    });
    let Ok(output) = child.wait_with_output() else {
        return ignored;
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    // 0: some paths ignored; 1: none ignored; anything else: do not filter.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return ignored;
    }
    let returned: HashSet<String> = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    for (file, rel) in relative {
        if returned.contains(&rel) {
            ignored.insert(file);
        }
    }
    ignored
}

fn add_file(
    map: &mut BTreeMap<String, String>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<String>,
    display: String,
    fs_path: &Path,
    limit: usize,
) {
    if map.contains_key(&display) {
        return;
    }
    if let Ok(metadata) = std::fs::metadata(fs_path)
        && metadata.len() > u64::try_from(limit).unwrap_or(u64::MAX)
    {
        warnings.push(format!(
            "arquivo ignorado por exceder {limit} bytes: {display}"
        ));
        skipped.push(display);
        return;
    }
    let mut bytes = Vec::new();
    let read_result = std::fs::File::open(fs_path).and_then(|file| {
        file.take(u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1))
            .read_to_end(&mut bytes)
    });
    if let Err(error) = read_result {
        warnings.push(format!(
            "arquivo ignorado por não poder ser lido: {display} ({error})"
        ));
        skipped.push(display);
        return;
    }
    add_bytes(map, skipped, warnings, display, bytes, limit);
}

fn add_bytes(
    map: &mut BTreeMap<String, String>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<String>,
    display: String,
    bytes: Vec<u8>,
    limit: usize,
) {
    if map.contains_key(&display) {
        return;
    }
    if bytes.len() > limit {
        warnings.push(format!(
            "arquivo ignorado por exceder {limit} bytes: {display}"
        ));
        skipped.push(display);
        return;
    }
    if bytes.contains(&0) {
        warnings.push(format!("arquivo ignorado por ser binário: {display}"));
        skipped.push(display);
        return;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        warnings.push(format!("arquivo ignorado por ser binário: {display}"));
        skipped.push(display);
        return;
    };
    if !header_safe(&display) {
        warnings.push(format!(
            "caminho ignorado por não ser seguro em um diff: {display:?}"
        ));
        skipped.push(display);
        return;
    }
    map.insert(display, content);
}

/// Collect the selected files (and optional snippet). Literal paths named by
/// the person are never filtered by `.gitignore` or `review.ignore`.
#[allow(clippy::too_many_lines)]
pub fn collect(
    paths: &[String],
    snippet: Option<&Snippet>,
    config: &AppConfig,
    root: &Path,
) -> anyhow::Result<Collection> {
    anyhow::ensure!(
        !paths.is_empty() || snippet.is_some(),
        "source files requires at least one path or pasted content"
    );
    let limit = config.review.max_diff_bytes;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut warnings = Vec::new();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();

    for input in paths {
        anyhow::ensure!(
            !input.trim().is_empty(),
            "an empty path was supplied for source files"
        );
        if has_glob(input) {
            collect_glob(
                input,
                root,
                config,
                limit,
                &mut map,
                &mut skipped,
                &mut warnings,
                &mut seen_files,
            )?;
            continue;
        }
        let absolute_input = Path::new(input).is_absolute();
        let fs_path = if absolute_input {
            PathBuf::from(input)
        } else {
            root.join(input)
        };
        let symlink_metadata = std::fs::symlink_metadata(&fs_path)
            .with_context(|| format!("arquivo ou diretório não encontrado: {input}"))?;
        if symlink_metadata.file_type().is_symlink() {
            let display = display_path(&fs_path, absolute_input, root);
            warnings.push(format!("arquivo ignorado por ser symlink: {display}"));
            skipped.push(display);
            continue;
        }
        let metadata = std::fs::metadata(&fs_path)
            .with_context(|| format!("arquivo ou diretório não encontrado: {input}"))?;
        if metadata.is_file() {
            let display = display_path(&fs_path, absolute_input, root);
            add_file(
                &mut map,
                &mut skipped,
                &mut warnings,
                display,
                &fs_path,
                limit,
            );
        } else if metadata.is_dir() {
            let mut walked = Vec::new();
            walk_files(&fs_path, &mut walked)?;
            let candidates: Vec<(String, PathBuf)> = walked
                .into_iter()
                .map(|path| (display_path(&path, absolute_input, root), path))
                .filter(|(display, _)| !config.review.ignore.is_match(display))
                .collect();
            let kept = filter_git_ignored(&fs_path, candidates, &mut warnings);
            for (display, path) in kept {
                add_file(&mut map, &mut skipped, &mut warnings, display, &path, limit);
            }
        } else {
            anyhow::bail!("unsupported file type for source files: {input}");
        }
    }

    if let Some(snippet) = snippet {
        let name = snippet.name.trim();
        anyhow::ensure!(
            !name.is_empty(),
            "content.name must be a non-empty file name"
        );
        anyhow::ensure!(
            header_safe(name),
            "content.name contains characters unsafe for a diff header"
        );
        add_bytes(
            &mut map,
            &mut skipped,
            &mut warnings,
            name.to_owned(),
            snippet.content.as_bytes().to_vec(),
            limit,
        );
    }

    let mut files: Vec<CodebaseFile> = map
        .into_iter()
        .map(|(path, content)| CodebaseFile::Text { path, content })
        .collect();
    files.sort_by(|a, b| match (a, b) {
        (CodebaseFile::Text { path: x, .. }, CodebaseFile::Text { path: y, .. }) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    });
    skipped.sort();
    skipped.dedup();
    Ok(Collection {
        files,
        skipped,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_glob(
    pattern: &str,
    root: &Path,
    config: &AppConfig,
    limit: usize,
    map: &mut BTreeMap<String, String>,
    skipped: &mut Vec<String>,
    warnings: &mut Vec<String>,
    seen_files: &mut HashSet<PathBuf>,
) -> anyhow::Result<()> {
    let normalized_pattern = pattern.replace('\\', "/");
    let pattern_for_match = normalized_pattern
        .strip_prefix("./")
        .unwrap_or(&normalized_pattern);
    let absolute_pattern = pattern_for_match.starts_with('/');
    let meta = pattern_for_match
        .find(['*', '?', '[', '{'])
        .unwrap_or(pattern_for_match.len());
    let base_str = pattern_for_match[..meta]
        .rfind('/')
        .map_or("", |index| &pattern_for_match[..index]);
    let base = if base_str.is_empty() {
        root.to_path_buf()
    } else if absolute_pattern {
        PathBuf::from(base_str)
    } else {
        root.join(base_str)
    };
    let glob = globset::GlobBuilder::new(pattern_for_match)
        .literal_separator(true)
        .build()
        .with_context(|| format!("invalid files glob: {pattern}"))?
        .compile_matcher();
    if !base.is_dir() {
        anyhow::bail!("no files match the pattern: {pattern}");
    }
    let mut walked = Vec::new();
    walk_files(&base, &mut walked)?;
    let mut matched: Vec<(String, PathBuf)> = Vec::new();
    for path in walked {
        let display = display_path(&path, absolute_pattern, root);
        if glob.is_match(&display) && !config.review.ignore.is_match(&display) {
            matched.push((display, path));
        }
    }
    if matched.is_empty() {
        anyhow::bail!("no files match the pattern: {pattern}");
    }
    let matched = filter_git_ignored(&base, matched, warnings);
    for (display, path) in matched {
        if seen_files.insert(normalize(&path)) {
            add_file(map, skipped, warnings, display, &path, limit);
        }
    }
    Ok(())
}

fn filter_git_ignored(
    base: &Path,
    candidates: Vec<(String, PathBuf)>,
    _warnings: &mut [String],
) -> Vec<(String, PathBuf)> {
    let Some(repo) = git_root_for(base) else {
        return candidates;
    };
    let fs_files: Vec<PathBuf> = candidates.iter().map(|(_, path)| path.clone()).collect();
    let ignored = git_ignored(&repo, &fs_files);
    candidates
        .into_iter()
        .filter(|(_, path)| !ignored.contains(path))
        .collect()
}

/// Build the added-to-empty-tree diff for the collection, prepare it with
/// the shared chunking/limits, and bind skipped paths, warnings and optional
/// local repository context. Never needs a token or network.
pub async fn prepare_files(
    config: &AppConfig,
    root: &Path,
    mut collection: Collection,
) -> anyhow::Result<PreparedReview> {
    anyhow::ensure!(
        collection.files.len() <= MAX_FILES,
        "the files selection has more than {MAX_FILES} files; select fewer paths"
    );
    let raw = diff_from_empty_tree(&collection.files);
    let mut prepared = review_input::prepare(config, &raw, "files".into(), "files")?;
    collection.skipped.sort();
    collection.skipped.dedup();
    for warning in collection.warnings {
        review_input::push_warning(&mut prepared, warning);
    }
    prepared.unreviewable_paths.extend(collection.skipped);
    prepared.unreviewable_paths.sort();
    prepared.unreviewable_paths.dedup();
    let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &prepared.unreviewable_paths))?;
    prepared.snapshot_sha256 = hex::encode(sha2::Sha256::digest(bytes));

    if review_input::context_configured(config) {
        let has_repo = git_root_for(root).is_some();
        if has_repo {
            let local = crate::local_git::LocalGit::new(root);
            match crate::review::fetch_repo_context(config, &local).await {
                Ok(mut context) => {
                    if config.context.auto.enabled
                        && let Err(error) = crate::review::append_auto_context(
                            config,
                            &local,
                            &mut context,
                            &prepared.files,
                        )
                        .await
                    {
                        review_input::push_warning(
                            &mut prepared,
                            format!(
                                "contexto automático indisponível para source files: {error:#}; a revisão segue sem ele"
                            ),
                        );
                    }
                    let bytes = serde_json::to_vec(&(&prepared.snapshot_sha256, &context))?;
                    prepared.snapshot_sha256 = hex::encode(sha2::Sha256::digest(bytes));
                    prepared.repository_context = Some(context);
                }
                Err(error) => review_input::push_warning(
                    &mut prepared,
                    format!(
                        "contexto do repositório indisponível para source files: {error:#}; a revisão segue sem ele"
                    ),
                ),
            }
        } else {
            review_input::push_warning(
                &mut prepared,
                format!(
                    "contexto do repositório configurado indisponível para source files fora de um repositório Git em {}; a revisão segue sem ele",
                    root.display()
                ),
            );
        }
    }
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AppConfig {
        AppConfig::from_local_env_without_origin().unwrap()
    }

    #[test]
    fn a_file_outside_any_repository_is_read_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("snippet.rs");
        std::fs::write(&file, "fn outside() {}\n").unwrap();
        let collection = collect(
            &[file.to_string_lossy().into_owned()],
            None,
            &config(),
            Path::new("."),
        )
        .unwrap();
        assert_eq!(collection.files.len(), 1);
        let CodebaseFile::Text { path, content } = &collection.files[0] else {
            panic!("expected text");
        };
        assert_eq!(path, file.to_string_lossy().as_ref());
        assert_eq!(content, "fn outside() {}\n");
    }

    #[test]
    fn an_untracked_ignored_named_file_inside_a_repo_is_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(dir.path())
                    .args(args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(dir.path().join("ignored.rs"), "fn ignored(){}\n").unwrap();
        let collection = collect(&["ignored.rs".into()], None, &config(), dir.path()).unwrap();
        assert_eq!(collection.files.len(), 1);
        let CodebaseFile::Text { path, .. } = &collection.files[0] else {
            panic!("expected text");
        };
        assert_eq!(path, "ignored.rs");
    }

    #[test]
    fn a_directory_walk_respects_gitignore_only_inside_a_repo() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .current_dir(dir.path())
                    .args(args)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q"]);
        std::fs::write(dir.path().join(".gitignore"), "skip.rs\n").unwrap();
        std::fs::write(dir.path().join("keep.rs"), "fn keep(){}\n").unwrap();
        std::fs::write(dir.path().join("skip.rs"), "fn skip(){}\n").unwrap();
        let collection = collect(&[".".into()], None, &config(), dir.path()).unwrap();
        let paths: Vec<&str> = collection
            .files
            .iter()
            .filter_map(|file| match file {
                CodebaseFile::Text { path, .. } => Some(path.as_str()),
                CodebaseFile::Binary { .. } => None,
            })
            .collect();
        assert!(paths.contains(&"keep.rs"), "{paths:?}");
        assert!(!paths.contains(&"skip.rs"), "{paths:?}");

        // Outside Git, `.gitignore` has no effect.
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join(".gitignore"), "skip.rs\n").unwrap();
        std::fs::write(plain.path().join("skip.rs"), "fn skip(){}\n").unwrap();
        let collection = collect(&[".".into()], None, &config(), plain.path()).unwrap();
        assert!(
            collection
                .files
                .iter()
                .any(|file| matches!(file, CodebaseFile::Text { path, .. } if path == "skip.rs"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn walks_and_literal_inputs_do_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "private token\n").unwrap();
        std::fs::write(dir.path().join("ok.txt"), "ok\n").unwrap();
        symlink(&secret, dir.path().join("linked.txt")).unwrap();
        let collection = collect(&[".".into()], None, &config(), dir.path()).unwrap();
        let paths: Vec<&str> = collection
            .files
            .iter()
            .filter_map(|file| match file {
                CodebaseFile::Text { path, .. } => Some(path.as_str()),
                CodebaseFile::Binary { .. } => None,
            })
            .collect();
        assert!(paths.contains(&"ok.txt"), "{paths:?}");
        assert!(!paths.contains(&"linked.txt"), "{paths:?}");

        let collection = collect(
            &[dir.path().join("linked.txt").to_string_lossy().into_owned()],
            None,
            &config(),
            Path::new("."),
        )
        .unwrap();
        assert!(collection.files.is_empty());
        assert!(
            collection
                .skipped
                .iter()
                .any(|path| path.contains("linked.txt"))
        );
    }

    #[test]
    fn walk_stops_at_the_entry_limit() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..5 {
            std::fs::write(dir.path().join(format!("{index}.txt")), "x").unwrap();
        }
        let mut out = Vec::new();
        let mut seen = 0usize;
        let error = walk_files_limited(dir.path(), &mut out, &mut seen, 0, 10)
            .err()
            .map(|error| error.to_string());
        assert!(error.is_none(), "a limit of ten fits five files");
        // A tiny entry budget fails instead of walking everything.
        let mut out = Vec::new();
        let mut seen = 0usize;
        let error = walk_files_limited(dir.path(), &mut out, &mut seen, 0, 3)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds 3 entries"), "{error}");
    }

    #[test]
    fn binary_and_oversized_files_are_skipped_with_warnings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        std::fs::write(dir.path().join("big.txt"), "x".repeat(200)).unwrap();
        std::fs::write(dir.path().join("ok.rs"), "fn ok() {}\n").unwrap();
        let mut config = config();
        config.review.max_diff_bytes = 50;
        let collection = collect(
            &["bin.dat".into(), "big.txt".into(), "ok.rs".into()],
            None,
            &config,
            dir.path(),
        )
        .unwrap();
        assert_eq!(collection.files.len(), 1);
        assert!(
            collection
                .warnings
                .iter()
                .any(|warning| warning.contains("bin.dat") && warning.contains("binário"))
        );
        assert!(
            collection
                .warnings
                .iter()
                .any(|warning| warning.contains("big.txt") && warning.contains("50 bytes"))
        );
        assert!(collection.skipped.contains(&"bin.dat".to_string()));
        assert!(collection.skipped.contains(&"big.txt".to_string()));
    }

    #[test]
    fn a_snippet_is_included_under_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let snippet = Snippet {
            name: "snippet.rs".into(),
            content: "fn pasted() {}\n".into(),
        };
        let collection = collect(&[], Some(&snippet), &config(), dir.path()).unwrap();
        let CodebaseFile::Text { path, content } = &collection.files[0] else {
            panic!("expected text");
        };
        assert_eq!(path, "snippet.rs");
        assert_eq!(content, "fn pasted() {}\n");
    }

    #[tokio::test]
    async fn files_without_git_prepare_validate_and_assemble_by_file_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("standalone.rs");
        std::fs::write(&file, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();
        let collection = collect(
            &[file.to_string_lossy().into_owned()],
            None,
            &config(),
            Path::new("."),
        )
        .unwrap();
        let prepared = prepare_files(&config(), Path::new("."), collection)
            .await
            .unwrap();
        assert_eq!(prepared.source, "files");
        assert_eq!(prepared.warnings, Vec::<String>::new());
        assert_eq!(prepared.files.len(), 1);
        assert!(prepared.files[0].right_lines.contains(&3));
        let review = cururu_core::ReviewResult {
            model: "m".into(),
            files_reviewed: 1,
            summary: "ok".into(),
            findings: vec![cururu_core::ReviewFinding {
                severity: "high".into(),
                path: file.to_string_lossy().into_owned(),
                line: Some(3),
                title: "t".into(),
                message: "m".into(),
                suggestion: "s".into(),
                confidence: 0.9,
                suggested_change: None,
                source: None,
                rule: None,
            }],
        };
        review_input::validate_findings(&prepared, &review).unwrap();
        let assembled = review_input::assemble_review(
            &prepared,
            &prepared.snapshot_sha256,
            vec![review_input::ChunkReview {
                chunk_index: 0,
                review,
            }],
        )
        .unwrap();
        assert_eq!(assembled.findings.len(), 1);
    }

    #[test]
    fn a_glob_selects_matching_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.txt"), "text\n").unwrap();
        let collection =
            collect(&["*.rs".into()], None, &config(), &dir.path().join("src")).unwrap();
        assert_eq!(collection.files.len(), 1);
        let CodebaseFile::Text { path, .. } = &collection.files[0] else {
            panic!("expected text");
        };
        assert_eq!(path, "a.rs");
    }
}
