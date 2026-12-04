use super::{CommanderService, PR_FANOUT_CONCURRENCY};
use crate::error::{GitError, Result, SessionError};
use crate::git::hosting::gitlab::{LinkedMergeRequest, MergeRequestUrl};
use crate::git::{PrInfo, effective_pr_state};
use crate::session::{SectionConfig, SessionId, WorktreeSession, effective_sections, review_order};
use chrono::{DateTime, Utc};
use claude_commander_protocol::api::SessionMergeRequest;
use futures::{StreamExt, stream};
use std::path::Path;

pub(super) type LinkedReviewResult = (SessionId, String, Option<PrInfo>);
pub(super) type LinkedReviewTarget = (SessionId, String, String);

pub(super) async fn poll_linked_reviews(
    targets: Vec<LinkedReviewTarget>,
) -> Vec<LinkedReviewResult> {
    stream::iter(targets.into_iter().map(|(id, key, url)| async move {
        let info = match MergeRequestUrl::parse(&url) {
            Ok(request) => request.fetch().await,
            Err(_) => None,
        };
        (id, key, info)
    }))
    .buffer_unordered(PR_FANOUT_CONCURRENCY)
    .collect()
    .await
}

pub(super) fn assign_review_section(
    session: &mut WorktreeSession,
    sections: &[SectionConfig],
    now: DateTime<Utc>,
    previous_review: Option<&str>,
) {
    let current = session.primary_open_review();
    let restart = current.is_some()
        && (previous_review.is_some_and(|url| Some(url) != current)
            || crate::session::section::is_in_settled_review_section(session, sections));
    crate::session::section::apply_review_assignment(session, sections, now, restart);
}

impl CommanderService {
    pub async fn session_for_worktree(&self, cwd: &Path) -> Result<SessionId> {
        let failure = || {
            GitError::OperationFailed(
            "Run this from a Commander session's worktree or pass --session with its title or full ID".into(),
        )
        };
        let cwd = tokio::fs::canonicalize(cwd).await.map_err(|_| failure())?;
        let worktrees: Vec<_> = self
            .store
            .read()
            .await
            .sessions
            .values()
            .map(|session| (session.id, session.worktree_path.clone()))
            .collect();
        let mut matches = Vec::new();
        for (id, path) in worktrees {
            if let Ok(path) = tokio::fs::canonicalize(path).await
                && cwd.starts_with(&path)
            {
                matches.push((path.components().count(), id));
            }
        }
        matches.sort_unstable_by_key(|&(depth, _)| std::cmp::Reverse(depth));
        match matches.as_slice() {
            [(depth, _), (next, _), ..] if depth == next => Err(failure().into()),
            [(_, id), ..] => Ok(*id),
            [] => Err(failure().into()),
        }
    }

    pub async fn link_merge_request(&self, id: SessionId, url: &str) -> Result<String> {
        self.ensure_session_exists(&id).await?;
        let request = MergeRequestUrl::parse(url)?;
        let checked_at = Utc::now();
        let info = request.fetch().await.ok_or_else(|| {
            GitError::OperationFailed(
                "Could not read that merge request. Check the URL and your glab authentication"
                    .into(),
            )
        })?;
        let url = info.url.clone();
        self.persist_linked_merge_request(id, request, info, checked_at)
            .await?;
        Ok(url)
    }

    pub(super) async fn persist_linked_merge_request(
        &self,
        id: SessionId,
        request: MergeRequestUrl,
        info: PrInfo,
        checked_at: DateTime<Utc>,
    ) -> Result<()> {
        let sections = effective_sections(&self.config_store.read().sections).into_owned();
        self.store
            .try_mutate(move |state| {
                let session = state
                    .get_session_mut(&id)
                    .ok_or(SessionError::NotFound(id))?;
                let previous_review = session.primary_review_url().map(str::to_owned);
                let canonical = MergeRequestUrl::parse(&info.url)?;
                let existing = session
                    .linked_merge_requests
                    .iter_mut()
                    .find(|(key, linked)| {
                        request.matches(key) || canonical.matches(&linked.info.url)
                    });
                if let Some((_, linked)) = existing {
                    linked.update(Some(info), checked_at);
                } else {
                    session.linked_merge_requests.insert(
                        request.url,
                        LinkedMergeRequest {
                            info,
                            checked_at: Some(checked_at),
                            checks_observed_at: Some(checked_at),
                        },
                    );
                }
                assign_review_section(session, &sections, Utc::now(), previous_review.as_deref());
                Ok(())
            })
            .await
    }

    pub async fn unlink_merge_request(&self, id: SessionId, url: &str) -> Result<bool> {
        let request = MergeRequestUrl::parse(url)?;
        let sections = effective_sections(&self.config_store.read().sections).into_owned();
        self.store
            .try_mutate(move |state| {
                let session = state
                    .get_session_mut(&id)
                    .ok_or(SessionError::NotFound(id))?;
                let previous_review = session.primary_review_url().map(str::to_owned);
                let count = session.linked_merge_requests.len();
                session.linked_merge_requests.retain(|key, linked| {
                    !request.matches(key) && !request.matches(&linked.info.url)
                });
                let removed = session.linked_merge_requests.len() < count;
                if removed {
                    let restart = session.primary_review_url() != previous_review.as_deref();
                    crate::session::section::apply_review_assignment(
                        session,
                        &sections,
                        Utc::now(),
                        restart,
                    );
                }
                Ok(removed)
            })
            .await
    }

    pub async fn session_merge_requests(&self, id: SessionId) -> Result<Vec<SessionMergeRequest>> {
        let state = self.store.read().await;
        let session = state.get_session(&id).ok_or(SessionError::NotFound(id))?;
        let branch = session.branch_review_for_display();
        let mut requests = session
            .linked_merge_requests
            .values()
            .filter_map(|request| {
                let info = &request.info;
                (Some(info.url.as_str()) != branch).then(|| {
                    (
                        info.created_at,
                        SessionMergeRequest {
                            pr_url: info.url.clone(),
                            pr_number: info.number,
                            pr_title: info.title.clone(),
                            pr_state: info.state,
                            pr_draft: info.is_draft,
                            approval_summary: info.approval_summary.as_deref().cloned(),
                        },
                    )
                })
            })
            .collect::<Vec<_>>();
        if let (Some(url), Some(number)) = (branch, session.pr_number)
            && (MergeRequestUrl::parse(url).is_ok() || !requests.is_empty())
        {
            requests.push((
                session.pr_created_at,
                SessionMergeRequest {
                    pr_url: url.to_owned(),
                    pr_number: number,
                    pr_title: session.pr_title.clone(),
                    pr_state: effective_pr_state(session.pr_state, session.pr_merged),
                    pr_draft: session.pr_draft,
                    approval_summary: session.approval_summary.clone(),
                },
            ));
        }
        requests.sort_by(|(left_time, left), (right_time, right)| {
            review_order(Some(right.pr_state), *right_time, &right.pr_url).cmp(&review_order(
                Some(left.pr_state),
                *left_time,
                &left.pr_url,
            ))
        });
        Ok(requests.into_iter().map(|(_, request)| request).collect())
    }

    pub(super) async fn linked_review_targets(
        &self,
        target: Option<&SessionId>,
    ) -> Vec<LinkedReviewTarget> {
        self.store
            .read()
            .await
            .sessions
            .values()
            .filter(|session| target.is_none_or(|id| session.id == *id))
            .flat_map(|session| {
                session
                    .linked_merge_requests
                    .iter()
                    .map(move |(key, linked)| (session.id, key.clone(), linked.info.url.clone()))
            })
            .collect()
    }
}
