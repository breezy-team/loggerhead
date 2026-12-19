//! The front page of a branch: normally a redirect to its changes, but
//! a list of the other branches and tags when the default branch has no
//! revisions, e.g. a Git `HEAD` that points at a branch that does not
//! exist. Also `/+tag/<name>`, which leads to a tagged revision.

use std::sync::Arc;

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use breezyshim::branch::Branch;
use breezyshim::repository::Repository;
use breezyshim::revisionid::RevisionId;

use crate::app::AppState;
use crate::util::errors::{AppError, AppResult};
use crate::util::fmt::{approximate_date, hide_email, utc_iso};

#[derive(Template)]
#[template(path = "refs.html")]
struct RefsTemplate {
    // base-template fields
    nick: String,
    #[allow(dead_code)]
    fileview_active: bool,
    url_prefix: String,
    static_prefix: String,
    // page-specific
    listing: RefListing,
}

/// The branches and tags to offer in place of a default branch that
/// has no revisions.
#[derive(Debug, PartialEq)]
pub(crate) struct RefListing {
    /// Name of the default branch; `None` if it is unnamed.
    pub default_branch: Option<String>,
    pub branches: Vec<RefEntry>,
    pub tags: Vec<RefEntry>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct RefEntry {
    pub name: String,
    pub url: String,
    /// `None` if the ref points at a revision that is not present.
    pub revision: Option<RevisionSummary>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct RevisionSummary {
    pub committer: String,
    pub timestamp: f64,
    pub timezone: i32,
}

impl RevisionSummary {
    fn utc_iso(&self) -> String {
        utc_iso(self.timestamp, self.timezone)
    }

    fn relative_date(&self) -> String {
        approximate_date(self.timestamp)
    }
}

fn revision_summary(
    repo: &dyn Repository,
    revid: &RevisionId,
) -> AppResult<Option<RevisionSummary>> {
    if revid.is_null() {
        return Ok(None);
    }
    match repo.get_revision(revid) {
        Ok(rev) => Ok(Some(RevisionSummary {
            committer: hide_email(&rev.committer),
            timestamp: rev.timestamp,
            timezone: rev.timezone,
        })),
        Err(breezyshim::error::Error::NoSuchRevision(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The refs to list instead of the default branch of `state`, or `None`
/// if that branch has revisions or there is nothing else to show. Must
/// be called from a blocking context (holds the GIL).
pub(crate) fn collect_listing(state: &AppState) -> AppResult<Option<RefListing>> {
    let default = state.open_branch()?;
    let _lock = default.lock_read()?;
    if !default.last_revision().is_null() {
        return Ok(None);
    }
    let repo = default.repository();

    let mut branches = Vec::new();
    for name in crate::breezy::branch_names(&state.root)? {
        // The default branch itself.
        if name.is_empty() {
            continue;
        }
        let branch = crate::breezy::open_colocated_branch(&state.root, &name)?;
        branches.push(RefEntry {
            url: format!("{}/changes", state.colocated_url_prefix(&name)),
            revision: revision_summary(&repo, &branch.last_revision())?,
            name,
        });
    }

    let mut tags = default
        .tags()?
        .get_tag_dict()?
        .into_iter()
        .map(|(name, revid)| {
            Ok(RefEntry {
                url: state.tag_url(&name),
                revision: revision_summary(&repo, &revid)?,
                name,
            })
        })
        .collect::<AppResult<Vec<_>>>()?;
    tags.sort_by(|a, b| a.name.cmp(&b.name));

    if branches.is_empty() && tags.is_empty() {
        return Ok(None);
    }
    Ok(Some(RefListing {
        default_branch: default.name().filter(|n| !n.is_empty()),
        branches,
        tags,
    }))
}

/// `GET /`: the changes of the branch, or a list of other branches and
/// tags if the default branch has no revisions.
pub async fn show(State(state): State<Arc<AppState>>) -> AppResult<Response> {
    // Only a default branch has others to offer in its place.
    if state.branch_name.is_none() {
        let state2 = state.clone();
        let listing = tokio::task::spawn_blocking(move || collect_listing(&state2)).await??;
        if let Some(listing) = listing {
            let nick = std::path::Path::new(&state.root)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| state.root.clone());
            let tmpl = RefsTemplate {
                nick,
                fileview_active: false,
                url_prefix: state.url_prefix.clone(),
                static_prefix: state.static_prefix.clone(),
                listing,
            };
            return Ok(Html(tmpl.render()?).into_response());
        }
    }
    // Not permanent: the listing shows up here once the branch is empty.
    Ok(Redirect::temporary(&state.url("/changes")).into_response())
}

/// `GET /+tag/:name`: the revision that the tag `name` points at.
pub async fn tag(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> AppResult<Redirect> {
    let state2 = state.clone();
    let revid = tokio::task::spawn_blocking(move || -> AppResult<RevisionId> {
        let branch = state2.open_branch()?;
        let _lock = branch.lock_read()?;
        match branch.tags()?.lookup_tag(&name) {
            Ok(revid) => Ok(revid),
            Err(breezyshim::error::Error::NoSuchTag(_)) => {
                Err(AppError::NotFound(format!("no tag named {name}")))
            }
            Err(e) => Err(e.into()),
        }
    })
    .await??;
    Ok(Redirect::temporary(&state.revision_url(&revid)))
}
