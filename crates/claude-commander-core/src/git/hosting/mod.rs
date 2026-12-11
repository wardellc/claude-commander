//! Provider-neutral facade over hosted repository and code-review CLIs.

pub mod github;
pub mod gitlab;

use std::time::Duration;

use claude_commander_protocol::hosting::{CodeHost, CodeHostProvider, RepositoryListing};

use crate::error::Result;
use crate::git::{EnrichedPrInfo, PrCheckResult};
use chrono::{DateTime, Utc};
use std::path::Path;

/// List repositories for one provider snapshot.
pub async fn list_repositories(mut host: CodeHost, timeout: Duration) -> Result<RepositoryListing> {
    let repositories = match host.provider {
        CodeHostProvider::Github => {
            host.hostname = None;
            github::list_repositories(timeout).await?
        }
        CodeHostProvider::Gitlab => {
            gitlab::list_repositories(host.hostname.as_deref(), timeout).await?
        }
    };
    Ok(RepositoryListing { host, repositories })
}

pub(crate) fn review_provider(
    origin: Option<&str>,
    gitlab_hostname: Option<&str>,
    fallback: CodeHostProvider,
) -> CodeHostProvider {
    let remote = origin.and_then(|url| gix::url::parse(url.as_bytes().into()).ok());
    let configured_gitlab = gitlab_hostname
        .and_then(|hostname| gix::url::parse(format!("https://{hostname}").as_bytes().into()).ok());
    let gitlab_host = configured_gitlab.as_ref().and_then(gix::url::Url::host);
    let Some(host) = remote.as_ref().and_then(gix::url::Url::host) else {
        return fallback;
    };
    if host.eq_ignore_ascii_case("github.com") {
        CodeHostProvider::Github
    } else if host.eq_ignore_ascii_case("gitlab.com")
        || gitlab_host.is_some_and(|configured| host.eq_ignore_ascii_case(configured))
    {
        CodeHostProvider::Gitlab
    } else {
        fallback
    }
}

/// Identify the provider that returned a stored review URL.
pub fn provider_from_review_url(review_url: &str) -> Option<CodeHostProvider> {
    if gitlab::MergeRequestUrl::parse(review_url).is_ok() {
        return Some(CodeHostProvider::Gitlab);
    }
    let url = url::Url::parse(review_url).ok()?;
    let [_, _, "pull", number] = url.path_segments()?.collect::<Vec<_>>()[..] else {
        return None;
    };
    (matches!(url.scheme(), "https" | "http") && number.parse::<u32>().is_ok())
        .then_some(CodeHostProvider::Github)
}

pub async fn is_cli_available(provider: CodeHostProvider) -> bool {
    match provider {
        CodeHostProvider::Github => crate::git::is_gh_available().await,
        CodeHostProvider::Gitlab => gitlab::is_available().await,
    }
}

pub async fn check_review_for_branch(
    provider: CodeHostProvider,
    repo_path: &Path,
    branch: &str,
    branch_owned_since: DateTime<Utc>,
) -> PrCheckResult {
    match provider {
        CodeHostProvider::Github => {
            crate::git::check_pr_for_branch(repo_path, branch, branch_owned_since).await
        }
        CodeHostProvider::Gitlab => {
            gitlab::check_review_for_branch(repo_path, branch, branch_owned_since).await
        }
    }
}

pub async fn fetch_enriched_review(
    provider: CodeHostProvider,
    repo_path: &Path,
    number: u32,
) -> Option<EnrichedPrInfo> {
    match provider {
        CodeHostProvider::Github => crate::git::fetch_enriched_pr(repo_path, number).await,
        CodeHostProvider::Gitlab => gitlab::fetch_enriched_review(repo_path, number).await,
    }
}

pub async fn try_retarget_review_base(
    provider: CodeHostProvider,
    repo_path: &Path,
    number: u32,
    new_base: &str,
) -> std::result::Result<(), String> {
    match provider {
        CodeHostProvider::Github => {
            crate::git::try_retarget_pr_base(repo_path, number, new_base).await
        }
        CodeHostProvider::Gitlab => {
            gitlab::try_retarget_review_base(repo_path, number, new_base).await
        }
    }
}

pub fn stack_instruction(provider: CodeHostProvider, parent_branch: &str) -> String {
    match provider {
        CodeHostProvider::Github => format!(
            "This branch is stacked on `{parent_branch}` (not main).\n\
             When creating a pull request for this session, use:\n\
             gh pr create --base {parent_branch}"
        ),
        CodeHostProvider::Gitlab => format!(
            "This branch is stacked on `{parent_branch}` (not main).\n\
             When creating a merge request for this session, use:\n\
             glab mr create --target-branch {parent_branch}"
        ),
    }
}

/// Bound hosted-review commands and clean up their process trees on cancellation.
pub(crate) async fn review_output(
    command: tokio::process::Command,
    program: &str,
) -> std::io::Result<std::process::Output> {
    review_output_with_timeout(command, program, Duration::from_secs(30)).await
}

pub(super) async fn review_output_with_timeout(
    command: tokio::process::Command,
    program: &str,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    match super::bounded::run_bounded(command, program, timeout).await? {
        super::bounded::Bounded::Finished {
            status,
            stdout,
            stderr,
        } => Ok(std::process::Output {
            status,
            stdout,
            stderr,
        }),
        super::bounded::Bounded::TimedOut => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "review command timed out",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_instructions_use_each_clis_exact_create_flag() {
        assert!(
            stack_instruction(CodeHostProvider::Github, "parent")
                .ends_with("gh pr create --base parent")
        );
        assert!(
            stack_instruction(CodeHostProvider::Gitlab, "parent")
                .ends_with("glab mr create --target-branch parent")
        );
    }
}

#[cfg(test)]
mod review_provider_tests {
    use super::*;

    #[test]
    fn provider_from_completion_url_handles_github_and_self_hosted_gitlab() {
        assert_eq!(
            provider_from_review_url("https://github.com/example/repo/pull/42"),
            Some(CodeHostProvider::Github),
        );
        assert_eq!(
            provider_from_review_url(
                "https://gitlab.example:8443/group/subgroup/repo/-/merge_requests/42"
            ),
            Some(CodeHostProvider::Gitlab),
        );
        assert_eq!(provider_from_review_url("https://example.com/path"), None);
    }

    #[test]
    fn review_provider_follows_origin_in_a_mixed_workspace() {
        use CodeHostProvider::{Github, Gitlab};
        for (url, fallback, expected) in [
            ("git@github.com:wardellc/cc-gui.git", Gitlab, Github),
            ("https://gitlab.com/example/repo.git", Github, Gitlab),
            (
                "ssh://git@code.example.com:2222/team/repo.git",
                Github,
                Gitlab,
            ),
            ("/local/repo", Github, Github),
            ("https://enterprise.example/repo.git", Gitlab, Gitlab),
        ] {
            assert_eq!(
                review_provider(Some(url), Some("code.example.com:8443"), fallback),
                expected
            );
        }
    }
}
