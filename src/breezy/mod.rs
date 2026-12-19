//! Thin ergonomics layer over breezyshim.
//!
//! All calls into breezyshim hold the Python GIL, so every public function
//! here is synchronous and intended to run on a blocking thread. Wrap calls
//! from async code in [`tokio::task::spawn_blocking`].

use std::path::Path;

use breezyshim::branch::{Branch, GenericBranch};
use breezyshim::foreign::VcsType;
use url::Url;

use crate::util::errors::AppError;

/// True iff the branch's config permits being served over HTTP.
/// Mirrors Python loggerhead's
/// `branch.get_config().get_user_option_as_bool("http_serve",
/// default=True)` check. Errors reading the config fall back to
/// `true` (permissive) — matching Python's behaviour when the key
/// is missing.
pub fn is_http_serveable(branch: &dyn Branch) -> bool {
    branch
        .get_config()
        .get_user_option_as_bool("http_serve", true)
        .unwrap_or(true)
}

pub const GIT_CLONE: &str = "git clone";

/// Command (without the location) to suggest for getting a copy of
/// `branch`: the native git client for git repositories, Breezy for
/// everything else.
pub fn clone_command(branch: &dyn Branch) -> &'static str {
    match branch.vcs_type() {
        VcsType::Git => GIT_CLONE,
        _ => "brz clone",
    }
}

fn location_url(location: &str) -> Result<Url, AppError> {
    match Url::parse(location) {
        Ok(u) => Ok(u),
        Err(_) => {
            let abs = Path::new(location)
                .canonicalize()
                .map_err(|e| AppError::Other(format!("canonicalize {location}: {e}")))?;
            Url::from_directory_path(&abs)
                .map_err(|()| AppError::Other(format!("cannot turn {abs:?} into file:// URL")))
        }
    }
}

/// Open a Breezy branch from a filesystem path or URL.
pub fn open_branch(location: &str) -> Result<GenericBranch, AppError> {
    let branch = breezyshim::branch::open_as_generic(&location_url(location)?)?;
    Ok(branch)
}

/// Open the colocated branch `name` in the control directory at `location`.
pub fn open_colocated_branch(location: &str, name: &str) -> Result<GenericBranch, AppError> {
    let controldir = breezyshim::controldir::open(&location_url(location)?, None)?;
    match controldir.open_branch(Some(name)) {
        Ok(branch) => Ok(*branch),
        Err(breezyshim::error::Error::NotBranchError(..)) => {
            Err(AppError::NotFound(format!("no branch named {name}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Names of the branches in the control directory at `location`,
/// sorted. The default branch, if there is one, is listed as `""`; in
/// Git it also appears under its own name.
pub fn branch_names(location: &str) -> Result<Vec<String>, AppError> {
    let controldir = breezyshim::controldir::open(&location_url(location)?, None)?;
    let mut names = controldir.branch_names()?;
    names.sort();
    Ok(names)
}

/// Information about a branch suitable for the landing page.
pub struct BranchInfo {
    pub nick: String,
    pub last_revision: String,
    pub revno: u32,
}

pub fn branch_info(location: &str) -> Result<BranchInfo, AppError> {
    let branch = open_branch(location)?;
    let (revno, last_rev) = branch.last_revision_info();
    let nick = branch.name().unwrap_or_else(|| "<unnamed>".to_string());
    Ok(BranchInfo {
        nick,
        last_revision: last_rev.as_str().to_string(),
        revno,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_branch(format: &str) -> (tempfile::TempDir, GenericBranch) {
        breezyshim::init();
        let td = tempfile::tempdir().unwrap();
        let format = breezyshim::controldir::FORMAT_REGISTRY
            .make_controldir(format)
            .unwrap();
        breezyshim::controldir::create_standalone_workingtree(td.path(), &format).unwrap();
        let branch = open_branch(td.path().to_str().unwrap()).unwrap();
        (td, branch)
    }

    #[test]
    fn clone_command_git() {
        let (_td, branch) = make_branch("git");
        assert_eq!(clone_command(&branch), "git clone");
    }

    #[test]
    fn clone_command_bzr() {
        let (_td, branch) = make_branch("2a");
        assert_eq!(clone_command(&branch), "brz clone");
    }
}
