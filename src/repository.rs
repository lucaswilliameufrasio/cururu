use anyhow::Context;
use std::{
    io,
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryIdentity {
    pub host: Option<String>,
    pub path: String,
}

impl RepositoryIdentity {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let value = value.trim();
        anyhow::ensure!(!value.is_empty(), "repository identity is empty");

        let (host, path) = Url::parse(value).map_or_else(
            |_| {
                if let Some((authority, path)) = value.split_once(':')
                    && (authority.contains('@') || !authority.contains('/'))
                {
                    let host = authority
                        .rsplit('@')
                        .next()
                        .filter(|host| !host.is_empty())
                        .map(str::to_ascii_lowercase);
                    (host, path.to_string())
                } else {
                    (None, value.to_string())
                }
            },
            |url| {
                let host = url.host_str().map(str::to_ascii_lowercase);
                (host, url.path().to_string())
            },
        );

        let mut path = path.trim_matches('/').to_string();
        if let Some(without_git) = path.strip_suffix(".git") {
            path = without_git.to_string();
        }
        let components: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
        anyhow::ensure!(
            components.len() >= 2 && components.iter().all(|part| *part != "." && *part != ".."),
            "repository identity must include namespace and repository"
        );

        Ok(Self { host, path })
    }

    pub fn owner_and_repository(&self) -> anyhow::Result<(&str, &str)> {
        let mut parts = self.path.split('/');
        let owner = parts.next().unwrap_or_default();
        let repository = parts.next().unwrap_or_default();
        anyhow::ensure!(
            !owner.is_empty() && !repository.is_empty() && parts.next().is_none(),
            "the configured SCM adapter requires a two-part repository path"
        );
        Ok((owner, repository))
    }

    pub fn from_origin_remote() -> anyhow::Result<Option<Self>> {
        let cwd = std::env::current_dir().context("failed to determine current directory")?;
        Self::from_origin_remote_at(&cwd)
    }

    fn from_origin_remote_at(directory: &Path) -> anyhow::Result<Option<Self>> {
        let output = Command::new("git")
            .current_dir(directory)
            .args(["remote", "get-url", "origin"])
            .output()
            .context("could not inspect the current Git checkout")?;
        if !output.status.success() {
            return Ok(None);
        }
        let remote =
            String::from_utf8(output.stdout).context("the origin remote URL is not valid UTF-8")?;
        Self::parse(&remote).map(Some)
    }
}

pub fn change_request_number_from_host_cli(provider: &str) -> Option<u64> {
    if !provider.eq_ignore_ascii_case("github") {
        return None;
    }
    let output = run_github_cli(&["pr", "view", "--json", "number", "--jq", ".number"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_change_request_number(&text)
}

/// How long a `gh` call may take before it is stopped.
const GITHUB_CLI_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs `gh` with the given arguments, stopping it after
/// [`GITHUB_CLI_TIMEOUT`] so a stuck CLI cannot hang Cururu.
pub fn run_github_cli(args: &[&str]) -> io::Result<Output> {
    run_with_timeout(Command::new("gh").args(args), GITHUB_CLI_TIMEOUT)
}

fn run_with_timeout(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + timeout;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("did not finish within {} s", timeout.as_secs()),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output()
}

pub fn github_token_from_host_cli(
    run: impl FnOnce(&[&str]) -> io::Result<Output>,
) -> anyhow::Result<String> {
    // Name the host: GH_HOST or a single Enterprise login would otherwise make
    // gh return another host's token, which would then be sent to github.com.
    let output = match run(&["auth", "token", "--hostname", "github.com"]) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            anyhow::bail!("GitHub CLI not found; install gh and run `gh auth login`");
        }
        Err(error) if error.kind() == io::ErrorKind::TimedOut => {
            anyhow::bail!(
                "`gh auth token` {error}; check `gh auth status`, or set CURURU_SCM_TOKEN"
            );
        }
        result => result.context("could not run `gh auth token`")?,
    };
    if !output.status.success() {
        // Inspect gh's known unauthenticated diagnostic, but never relay either stream.
        if output.status.code() == Some(4)
            || String::from_utf8_lossy(&output.stderr).contains("no oauth token found")
        {
            anyhow::bail!("gh is not authenticated to github.com: run `gh auth login`");
        }
        anyhow::bail!("`gh auth token` failed ({})", output.status);
    }
    let token =
        String::from_utf8(output.stdout).context("`gh auth token` returned invalid UTF-8")?;
    let token = token.trim();
    anyhow::ensure!(
        !token.is_empty(),
        "`gh auth token` returned no token; run `gh auth login`"
    );
    Ok(token.to_owned())
}

fn parse_change_request_number(text: &str) -> Option<u64> {
    text.trim().parse().ok().or_else(|| {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()?
            .get("number")?
            .as_u64()
    })
}

pub fn github_host_urls(identity: &RepositoryIdentity) -> (String, String) {
    let server_url = std::env::var("CURURU_SCM_SERVER_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("GITHUB_SERVER_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| {
            identity
                .host
                .as_deref()
                .map(|host| format!("https://{host}"))
        })
        .unwrap_or_else(|| "https://github.com".to_string());
    let api_url = std::env::var("CURURU_SCM_API_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("GITHUB_API_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if server_url == "https://github.com" {
                "https://api.github.com".to_string()
            } else {
                format!("{}/api/v3", server_url.trim_end_matches('/'))
            }
        });
    (api_url, server_url)
}

pub fn github_identity_from_environment() -> anyhow::Result<Option<RepositoryIdentity>> {
    if let Some(identity) = github_identity_from_env_vars()? {
        return Ok(Some(identity));
    }
    RepositoryIdentity::from_origin_remote()
}

/// Like [`github_identity_from_environment`], but never inspects the `origin`
/// remote: non-PR review sources must not depend on or contact it.
pub fn github_identity_from_env_vars() -> anyhow::Result<Option<RepositoryIdentity>> {
    if let Ok(value) = std::env::var("CURURU_REPOSITORY")
        && !value.trim().is_empty()
    {
        return RepositoryIdentity::parse(&value).map(Some);
    }
    if let Ok(value) = std::env::var("GITHUB_REPOSITORY")
        && !value.trim().is_empty()
    {
        let mut identity = RepositoryIdentity::parse(&value)?;
        if let Ok(server) = std::env::var("GITHUB_SERVER_URL")
            && let Ok(url) = Url::parse(&server)
        {
            identity.host = url.host_str().map(str::to_ascii_lowercase);
        }
        return Ok(Some(identity));
    }
    Ok(None)
}

pub fn validate_github_adapter(
    identity: &RepositoryIdentity,
    provider: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        provider.eq_ignore_ascii_case("github"),
        "the configured source-control adapter is not available in this build"
    );

    let has_custom_host = [
        "CURURU_SCM_SERVER_URL",
        "CURURU_SCM_API_URL",
        "GITHUB_SERVER_URL",
        "GITHUB_API_URL",
    ]
    .iter()
    .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()));
    anyhow::ensure!(
        identity
            .host
            .as_deref()
            .is_none_or(|host| host == "github.com" || has_custom_host),
        "the detected remote host has no configured source-control adapter"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_stuck_command_is_stopped_at_the_timeout() {
        let started = std::time::Instant::now();
        let error = run_with_timeout(Command::new("sleep").arg("5"), Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));

        let output =
            run_with_timeout(Command::new("printf").arg("ok"), Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"ok");
    }

    #[test]
    fn parses_https_ssh_and_bare_repository_identities() {
        assert_eq!(
            RepositoryIdentity::parse("https://github.example/acme/service.git").unwrap(),
            RepositoryIdentity {
                host: Some("github.example".into()),
                path: "acme/service".into(),
            }
        );
        assert_eq!(
            RepositoryIdentity::parse("git@github.example:acme/service.git").unwrap(),
            RepositoryIdentity {
                host: Some("github.example".into()),
                path: "acme/service".into(),
            }
        );
        assert_eq!(
            RepositoryIdentity::parse("acme/service").unwrap(),
            RepositoryIdentity {
                host: None,
                path: "acme/service".into(),
            }
        );
    }

    #[test]
    fn rejects_repository_paths_that_cannot_map_to_owner_and_repository() {
        let identity = RepositoryIdentity::parse("group/subgroup/service").unwrap();
        assert!(identity.owner_and_repository().is_err());
        assert!(RepositoryIdentity::parse("../service").is_err());
    }

    #[test]
    fn reads_origin_remote_without_invoking_a_shell() {
        let directory = tempfile::tempdir().unwrap();
        let init = Command::new("git")
            .current_dir(directory.path())
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(init.success());
        let remote = Command::new("git")
            .current_dir(directory.path())
            .args([
                "remote",
                "add",
                "origin",
                "git@example.test:team/project.git",
            ])
            .status()
            .unwrap();
        assert!(remote.success());

        assert_eq!(
            RepositoryIdentity::from_origin_remote_at(directory.path()).unwrap(),
            Some(RepositoryIdentity {
                host: Some("example.test".into()),
                path: "team/project".into(),
            })
        );
    }

    #[test]
    fn parses_host_cli_change_request_number_output() {
        assert_eq!(parse_change_request_number("42\n"), Some(42));
        assert_eq!(parse_change_request_number("{\"number\":42}"), Some(42));
        assert_eq!(parse_change_request_number("not a number"), None);
    }
}
