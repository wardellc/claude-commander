use chrono::{DateTime, Utc};
use claude_commander_protocol::hosting::{
    CodeHostProvider, validate_gitlab_hostname, validate_hosted_repo_slug,
};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use url::{Position, Url};

use crate::error::{GitError, Result};
use crate::git::{PrInfo, PrState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LinkedMergeRequest {
    pub info: PrInfo,
    pub checked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_observed_at: Option<DateTime<Utc>>,
}

impl LinkedMergeRequest {
    pub fn update(&mut self, info: Option<PrInfo>, checked_at: DateTime<Utc>) {
        let now = Utc::now();
        if self
            .checked_at
            .is_some_and(|previous| previous > checked_at && previous <= now)
        {
            return;
        }
        let checks_current = self
            .checks_observed_at
            .is_none_or(|saved| saved <= checked_at || saved > now);
        if checks_current {
            self.checks_observed_at = Some(checked_at);
        }
        if let Some(mut info) = info {
            self.checked_at = Some(checked_at);
            if info.approval_summary.is_none()
                && info.state == PrState::Open
                && info.head_sha.is_some()
                && info.head_sha == self.info.head_sha
            {
                info.approval_summary = self.info.approval_summary.take();
                if let Some(summary) = &mut info.approval_summary {
                    summary.stale = true;
                }
            }
            if !checks_current {
                info.checks_status = self.info.checks_status;
            }
            self.info = info;
        } else {
            if checks_current {
                self.info.checks_status = None;
            }
            if let Some(summary) = &mut self.info.approval_summary {
                summary.stale = true;
            }
        }
    }
}

pub(crate) struct MergeRequestUrl {
    pub url: String,
    host: String,
    project: String,
    number: u32,
}

impl MergeRequestUrl {
    pub fn matches(&self, other: &str) -> bool {
        Self::parse(other).is_ok_and(|other| {
            self.host == other.host
                && self.project.eq_ignore_ascii_case(&other.project)
                && self.number == other.number
        })
    }

    pub fn parse(input: &str) -> Result<Self> {
        let invalid =
            || GitError::OperationFailed("Expected a full GitLab merge request URL".into());
        let url = Url::parse(input).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid().into());
        }
        let host = &url[Position::BeforeHost..Position::AfterPort];
        validate_gitlab_hostname(host).map_err(|_| invalid())?;
        let (project, number) = url
            .path()
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split_once("/-/merge_requests/")
            .ok_or_else(invalid)?;
        validate_hosted_repo_slug(CodeHostProvider::Gitlab, project).map_err(|_| invalid())?;
        let number: u32 = number
            .parse()
            .ok()
            .filter(|number| *number > 0)
            .ok_or_else(invalid)?;
        Ok(Self {
            url: format!(
                "{}://{host}/{project}/-/merge_requests/{number}",
                url.scheme()
            ),
            host: host.to_owned(),
            project: project.to_owned(),
            number,
        })
    }

    fn command(&self, suffix: &str) -> Command {
        let path = format!(
            "projects/{}/merge_requests/{}{suffix}",
            self.project.replace('/', "%2F"),
            self.number
        );
        let mut command = crate::git::spawn::detached("glab");
        command
            .args(["api", &path, "--method", "GET", "--hostname", &self.host])
            .env("GLAB_NO_PROMPT", "1")
            .env_remove("GITLAB_TOKEN")
            .env_remove("GITLAB_ACCESS_TOKEN")
            .env_remove("OAUTH_TOKEN")
            .env_remove("CI_JOB_TOKEN");
        command
    }

    pub async fn fetch(&self) -> Option<PrInfo> {
        let value = crate::git::approval::api_json(self.command("")).await?;
        let mut info = super::parse_merge_request(&value)?;
        let returned = Self::parse(&info.url).ok()?;
        if returned.host != self.host || returned.number != self.number {
            return None;
        }
        info.url = returned.url;
        if info.state == PrState::Open {
            if let Some(observation) = crate::git::approval::gitlab_review_observation_from(
                |suffix| self.command(suffix),
                info.head_sha.as_deref(),
            )
            .await
            {
                info.approval_summary = observation.approvals.map(Box::new);
                info.checks_status = observation.checks;
            }
        } else {
            info.checks_status = super::merge_request_pipeline_status(&value);
        }
        Some(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_addresses_a_link_independently_of_the_worktree() {
        let request = MergeRequestUrl::parse(
            "https://gitlab.example.com:8443/group/team/repo/-/merge_requests/72#note_123",
        )
        .unwrap();
        assert_eq!(
            request.url,
            "https://gitlab.example.com:8443/group/team/repo/-/merge_requests/72"
        );
        let cmd = request.command("/approval_state");
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            [
                "api",
                "projects/group%2Fteam%2Frepo/merge_requests/72/approval_state",
                "--method",
                "GET",
                "--hostname",
                "gitlab.example.com:8443"
            ]
        );
        for invalid in [
            "https://user:secret@gitlab.com/group/repo/-/merge_requests/72",
            "https://gitlab.com/group/repo/-/merge_requests/72/pipelines",
            "https://gitlab.com/-/merge_requests/72",
            "https://gitlab.com/group/repo/-/merge_requests/0",
        ] {
            assert!(MergeRequestUrl::parse(invalid).is_err());
        }
    }
}
