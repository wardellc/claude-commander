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

pub(super) async fn poll_linked_reviews(
    targets: Vec<(SessionId, String)>,
) -> Vec<LinkedReviewResult> {
    stream::iter(targets.into_iter().map(|(id, url)| async move {
        let info = match MergeRequestUrl::parse(&url) {
            Ok(request) => request.fetch().await,
            Err(_) => None,
        };
        (id, url, info)
    }))
    .buffer_unordered(PR_FANOUT_CONCURRENCY)
    .collect()
    .await
}

pub(super) fn assign_review_section(
    session: &mut WorktreeSession,
    sections: &[SectionConfig],
    now: DateTime<Utc>,
    previously_open: Option<&str>,
) {
    let current = session.primary_open_review();
    let restart = current.is_some()
        && (current != previously_open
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
        self.persist_linked_merge_request(id, info, checked_at)
            .await?;
        Ok(url)
    }

    pub(super) async fn persist_linked_merge_request(
        &self,
        id: SessionId,
        info: PrInfo,
        checked_at: DateTime<Utc>,
    ) -> Result<()> {
        let sections = effective_sections(&self.config_store.read().sections).into_owned();
        self.store
            .try_mutate(move |state| {
                let session = state
                    .get_session_mut(&id)
                    .ok_or(SessionError::NotFound(id))?;
                let previously_open = session.primary_open_review().map(str::to_owned);
                match session.linked_merge_requests.entry(info.url.clone()) {
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().update(Some(info), checked_at);
                    }
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(LinkedMergeRequest {
                            info,
                            checked_at: Some(checked_at),
                        });
                    }
                }
                assign_review_section(session, &sections, Utc::now(), previously_open.as_deref());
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
                let previously_open = session.primary_open_review().map(str::to_owned);
                let removed = session.linked_merge_requests.remove(&request.url).is_some();
                if removed {
                    let restart =
                        session.pr_number.is_none() && session.linked_merge_requests.is_empty();
                    if restart {
                        crate::session::section::apply_review_assignment(
                            session,
                            &sections,
                            Utc::now(),
                            true,
                        );
                    } else {
                        assign_review_section(
                            session,
                            &sections,
                            Utc::now(),
                            previously_open.as_deref(),
                        );
                    }
                }
                Ok(removed)
            })
            .await
    }

    pub async fn session_merge_requests(&self, id: SessionId) -> Result<Vec<SessionMergeRequest>> {
        let state = self.store.read().await;
        let session = state.get_session(&id).ok_or(SessionError::NotFound(id))?;
        let mut requests = session
            .linked_merge_requests
            .values()
            .filter_map(|request| {
                let info = &request.info;
                (Some(info.url.as_str()) != session.pr_url.as_deref()).then(|| {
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
        if let (Some(url), Some(number)) = (&session.pr_url, session.pr_number)
            && (MergeRequestUrl::parse(url).is_ok() || !requests.is_empty())
        {
            requests.push((
                session.pr_created_at,
                SessionMergeRequest {
                    pr_url: url.clone(),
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
    ) -> Vec<(SessionId, String)> {
        self.store
            .read()
            .await
            .sessions
            .values()
            .filter(|session| target.is_none_or(|id| session.id == *id))
            .flat_map(|session| {
                session
                    .linked_merge_requests
                    .keys()
                    .map(move |url| (session.id, url.clone()))
            })
            .collect()
    }
}
