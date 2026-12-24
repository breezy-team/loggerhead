use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{
    routing::{any, get, post},
    Router,
};
use moka::sync::Cache;
use tower::ServiceExt;
use tower_http::services::ServeDir;
use tower_http::trace::TraceLayer;

use breezyshim::branch::Branch;
use breezyshim::revisionid::RevisionId;

use crate::cache::RevInfoDiskCache;
use crate::history::WholeHistory;
use crate::util::errors::{AppError, ErrorPage};

/// Shared application state handed to every handler.
pub struct AppState {
    /// Location (filesystem path or URL) of the branch served by this
    /// router instance. In directory mode each sub-branch gets its own
    /// nested `AppState`, so every handler can just read this without
    /// knowing whether we're in single- or multi-branch mode.
    pub root: String,
    /// URL prefix under which this branch is served. Empty (`""`) in
    /// single-branch mode; `"/<name>"` in directory mode. Every
    /// template-facing link computed by a controller is prefixed with
    /// this so that output works behind an additional mount point.
    pub url_prefix: String,
    /// URL path under which the static files are linked, as
    /// `{static_prefix}/css/...`, separate from `url_prefix`.
    pub static_prefix: String,
    /// Whether `root` is a single branch or a directory of branches.
    /// Only meaningful on the top-level AppState; the per-branch
    /// AppState created for each nested directory mount is always
    /// `ServeMode::Branch`.
    pub serve_mode: ServeMode,
    /// Cached whole-branch graph, invalidated when the branch tip changes.
    pub whole_history_cache: Cache<RevisionId, Arc<WholeHistory>>,
    /// Optional SQLite-backed persistent cache.
    pub disk_cache: Option<Arc<RevInfoDiskCache>>,
    /// Whether tarball exports are permitted.
    pub export_tarballs: bool,
    /// Filesystem directory containing CSS/JS/image assets (served under
    /// `/static`).
    pub static_dir: std::path::PathBuf,
    /// Cached value of the branch-config `http_serve` flag. Filled on
    /// first request via `http_serveable()` so subsequent requests
    /// don't re-read the config.
    pub http_serve_cache: std::sync::OnceLock<bool>,
    /// Name of the colocated branch this state serves, or `None` for
    /// the default branch of the control directory at `root`.
    pub branch_name: Option<String>,
    /// URL prefix of the default branch at `root`. Equal to
    /// `url_prefix` unless this state serves a colocated branch.
    pub base_url_prefix: String,
}

/// Characters that are percent-encoded in a branch or tag name used as
/// a single URL path segment. Notably includes `/`.
const BRANCH_NAME_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: String,
        disk_cache: Option<Arc<RevInfoDiskCache>>,
        export_tarballs: bool,
        static_dir: std::path::PathBuf,
        user_dirs: bool,
        trunk_dir: Option<String>,
        url_prefix: String,
        static_prefix: String,
    ) -> Self {
        let serve_mode = detect_serve_mode(&root, user_dirs, trunk_dir);
        Self {
            root,
            base_url_prefix: url_prefix.clone(),
            url_prefix,
            static_prefix,
            branch_name: None,
            serve_mode,
            whole_history_cache: Cache::new(10),
            disk_cache,
            export_tarballs,
            static_dir,
            http_serve_cache: std::sync::OnceLock::new(),
        }
    }

    /// Build a per-branch `AppState` for a sub-branch inside a
    /// directory-mode deployment. Shares the disk cache and static-dir
    /// with the parent; gets its own in-memory history cache.
    pub fn nested(parent: &AppState, root: String, name: &str) -> Self {
        let url_prefix = format!("{}/{name}", parent.url_prefix);
        Self {
            root,
            base_url_prefix: url_prefix.clone(),
            url_prefix,
            static_prefix: parent.static_prefix.clone(),
            branch_name: None,
            serve_mode: ServeMode::Branch,
            whole_history_cache: Cache::new(10),
            disk_cache: parent.disk_cache.clone(),
            export_tarballs: parent.export_tarballs,
            static_dir: parent.static_dir.clone(),
            http_serve_cache: std::sync::OnceLock::new(),
        }
    }

    /// Build the `AppState` for the colocated branch `name` living in
    /// the same control directory as `parent`. Cheap enough to do per
    /// request: the history cache is keyed by tip revision, so it is
    /// shared with the parent.
    pub fn colocated(parent: &AppState, name: &str) -> Self {
        Self {
            root: parent.root.clone(),
            url_prefix: parent.colocated_url_prefix(name),
            static_prefix: parent.static_prefix.clone(),
            base_url_prefix: parent.base_url_prefix.clone(),
            branch_name: Some(name.to_string()),
            serve_mode: ServeMode::Branch,
            whole_history_cache: parent.whole_history_cache.clone(),
            disk_cache: parent.disk_cache.clone(),
            export_tarballs: parent.export_tarballs,
            static_dir: parent.static_dir.clone(),
            http_serve_cache: std::sync::OnceLock::new(),
        }
    }

    /// URL prefix under which the colocated branch `name` is served.
    pub fn colocated_url_prefix(&self, name: &str) -> String {
        format!(
            "{}/+branch/{}",
            self.base_url_prefix,
            percent_encoding::utf8_percent_encode(name, BRANCH_NAME_ENCODE_SET)
        )
    }

    /// Open the branch served by this state. Must be called from a
    /// blocking context (holds the GIL).
    pub fn open_branch(&self) -> Result<breezyshim::branch::GenericBranch, AppError> {
        match &self.branch_name {
            Some(name) => crate::breezy::open_colocated_branch(&self.root, name),
            None => crate::breezy::open_branch(&self.root),
        }
    }

    /// Resolve whether this branch may be served over HTTP. On first
    /// call, opens the branch (GIL-bound) to read the
    /// `http_serve` user option; result is cached.
    pub fn http_serveable(&self) -> Result<bool, AppError> {
        if let Some(v) = self.http_serve_cache.get() {
            return Ok(*v);
        }
        let computed = tokio::task::block_in_place(move || -> Result<bool, AppError> {
            let branch = self.open_branch()?;
            Ok(crate::breezy::is_http_serveable(&branch))
        })?;
        // If another thread won the race it's fine: OnceLock::set just
        // fails with Err(existing); we use `get_or_init` semantics.
        let _ = self.http_serve_cache.set(computed);
        Ok(computed)
    }

    /// Absolute `http(s)://host/<prefix>` URL this branch is served
    /// at, as seen by the client that sent `headers`.
    pub fn base_url(&self, headers: &HeaderMap) -> String {
        request_base_url(headers, &self.url_prefix)
    }

    /// Location to follow `clone_command` with to get a copy of this
    /// branch. A colocated branch is cloned from the location of its
    /// control directory, selected by name.
    pub fn clone_url(&self, headers: &HeaderMap, clone_command: &str) -> String {
        let base = request_base_url(headers, &self.base_url_prefix);
        match &self.branch_name {
            None => base,
            Some(name) if clone_command == crate::breezy::GIT_CLONE => {
                format!("{base} -b {name}")
            }
            Some(name) => format!("{base},branch={name}"),
        }
    }

    /// Produce an absolute URL for `path` under this branch's prefix.
    pub fn url(&self, path: &str) -> String {
        if self.url_prefix.is_empty() {
            path.to_string()
        } else {
            format!("{}{}", self.url_prefix, path)
        }
    }

    /// URL that leads to the revision the tag `name` points at.
    pub fn tag_url(&self, name: &str) -> String {
        self.url(&format!(
            "/+tag/{}",
            percent_encoding::utf8_percent_encode(name, BRANCH_NAME_ENCODE_SET)
        ))
    }

    /// URL of the page showing the revision `revid`.
    pub fn revision_url(&self, revid: &RevisionId) -> String {
        self.url(&format!(
            "/revision/{}",
            percent_encoding::utf8_percent_encode(
                revid.as_str(),
                percent_encoding::NON_ALPHANUMERIC
            )
        ))
    }

    /// Fetch the whole-history for `branch`'s current tip, consulting the
    /// in-memory LRU and optional disk cache, computing + storing on miss.
    /// Must be called from a blocking context (holds the GIL).
    pub fn load_whole_history(&self, branch: &dyn Branch) -> Result<Arc<WholeHistory>, AppError> {
        let tip = branch.last_revision();
        if let Some(w) = self.whole_history_cache.get(&tip) {
            return Ok(w);
        }
        // Scope disk-cache entries by branch root so a single shared cache
        // file can back multiple branches (directory / user-dirs mode).
        let branch_key = self.root.as_bytes();
        if let Some(from_disk) = self
            .disk_cache
            .as_ref()
            .and_then(|d| d.get_whole_history(branch_key, &tip))
        {
            tracing::debug!("whole_history: disk cache hit");
            let w = Arc::new(from_disk);
            self.whole_history_cache.insert(tip, w.clone());
            return Ok(w);
        }
        tracing::debug!("whole_history: computing (miss on memory & disk)");
        let computed = WholeHistory::compute(branch)?;
        if let Some(d) = self.disk_cache.as_ref() {
            d.set_whole_history(branch_key, &tip, &computed);
        }
        let w = Arc::new(computed);
        self.whole_history_cache.insert(tip, w.clone());
        Ok(w)
    }
}

/// axum 0.8 dropped the `Host` extractor, so the host comes straight
/// from the Host header. Scheme comes from X-Forwarded-Proto when set,
/// else defaults to "http".
fn request_base_url(headers: &HeaderMap, url_prefix: &str) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    format!("{scheme}://{host}{url_prefix}")
}

/// Trivial liveness probe, matching Python loggerhead's `/health`.
async fn health() -> &'static str {
    "ok"
}

/// Middleware that 404s a request when the branch's config has
/// `http_serve=false`. Runs on every request to a per-branch router.
/// The check is done inside `spawn_blocking` because it touches
/// breezy. Uses a small per-state cache (an `OnceLock`) so repeated
/// requests don't re-read the config.
async fn http_serve_layer(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let allowed = state.http_serveable();
    let allowed = match allowed {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "failed to read http_serve; allowing by default");
            true
        }
    };
    if !allowed {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    next.run(req).await
}

/// Forward a `/+branch/<name>/<rest>` request to a router for the
/// colocated branch `<name>`.
async fn colocated_dispatch(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> Result<Response, AppError> {
    let path = req.uri().path();
    let tail = path
        .strip_prefix("/+branch/")
        .ok_or_else(|| AppError::Other(format!("unexpected colocated branch path {path}")))?;
    let (name_enc, rest) = match tail.find('/') {
        Some(i) => tail.split_at(i),
        None => (tail, "/"),
    };
    let name = percent_encoding::percent_decode_str(name_enc)
        .decode_utf8()
        .map_err(|e| AppError::NotFound(format!("invalid branch name {name_enc}: {e}")))?
        .into_owned();
    let mut inner_uri = rest.to_string();
    if let Some(q) = req.uri().query() {
        inner_uri.push('?');
        inner_uri.push_str(q);
    }
    let inner_uri: axum::http::Uri = inner_uri
        .parse()
        .map_err(|e| AppError::Other(format!("invalid request path {rest}: {e}")))?;

    let router = build_branch_router_inner(Arc::new(AppState::colocated(&state, &name)));

    // Build a fresh request rather than reusing the extensions: they
    // carry the path parameters matched so far, which would confuse the
    // `Path` extractors of the inner handlers.
    let (parts, body) = req.into_parts();
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.version_mut() = parts.version;
    *inner.headers_mut() = parts.headers;
    *inner.uri_mut() = inner_uri;
    match router.oneshot(inner).await {
        Ok(resp) => Ok(resp),
        Err(e) => match e {},
    }
}

/// Returns the most recent tip-timestamp known for this branch, if any.
/// We consult the in-memory LRU by picking the maximum timestamp across
/// currently-cached `WholeHistory` entries. Usually there's just one.
fn cached_last_modified(state: &AppState) -> Option<f64> {
    let mut best: Option<f64> = None;
    for (_, wh) in state.whole_history_cache.iter() {
        if let Some(t) = wh.tip_timestamp {
            best = Some(best.map_or(t, |b| b.max(t)));
        }
    }
    best
}

/// Axum middleware that adds `Last-Modified` to successful responses
/// and short-circuits to 304 Not Modified when the client's
/// `If-Modified-Since` is at least as new as the branch tip. Only
/// attached to per-branch HTML routers.
async fn last_modified_layer(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let ims = req
        .headers()
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| httpdate::parse_http_date(s).ok());
    let last_ts = cached_last_modified(&state);

    if let (Some(ims), Some(ts)) = (ims, last_ts) {
        let tip_secs = ts as i64;
        let ims_secs = ims
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if ims_secs >= tip_secs {
            return StatusCode::NOT_MODIFIED.into_response();
        }
    }

    let mut resp = next.run(req).await;
    if resp.status().is_success() && !resp.headers().contains_key(header::LAST_MODIFIED) {
        if let Some(ts) = last_ts {
            if let Some(rfc) = crate::util::fmt::http_date(ts) {
                if let Ok(v) = HeaderValue::from_str(&rfc) {
                    resp.headers_mut().insert(header::LAST_MODIFIED, v);
                }
            }
        }
    }
    resp
}

/// Serve mode determined at startup.
#[derive(Clone, Debug)]
pub enum ServeMode {
    /// `root` points directly at a single branch.
    Branch,
    /// `root` is a directory containing branches at `<root>/<name>`.
    /// `/` shows a listing; `/<name>/…` drills into the branch.
    Directory,
    /// `root` is a directory structured as `<root>/<user>/<branch>`.
    /// Each user branch is exposed at `/~<user>/<branch>/…`.
    /// Optionally a `trunk_dir` subdir under `<root>` hosts
    /// "common" branches served at `/<branch>/…` without a
    /// `~user` prefix.
    UserDirs {
        /// Subdirectory under `<root>` whose children are branches
        /// served at `/<name>/`. `None` means no trunk section.
        trunk_dir: Option<String>,
    },
}

/// Detect at startup whether `root` is itself a branch or a directory
/// containing branches. The `user_dirs_config` option forces UserDirs
/// mode regardless of whether `root` itself is openable as a branch.
/// Errors fall back to Branch mode — the per-branch handlers will
/// produce a sensible error on the first request.
pub fn detect_serve_mode(root: &str, user_dirs: bool, trunk_dir: Option<String>) -> ServeMode {
    if user_dirs {
        return ServeMode::UserDirs { trunk_dir };
    }
    if crate::breezy::open_branch(root).is_ok() {
        ServeMode::Branch
    } else if std::path::Path::new(root).is_dir() {
        ServeMode::Directory
    } else {
        ServeMode::Branch
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let static_prefix = state.static_prefix.clone();
    let router = match &state.serve_mode {
        ServeMode::Directory => build_directory_router(state),
        ServeMode::Branch => build_branch_router(state),
        ServeMode::UserDirs { trunk_dir } => {
            let trunk = trunk_dir.clone();
            build_user_dirs_router(state, trunk)
        }
    };
    router.layer(axum::middleware::map_response_with_state(
        static_prefix,
        render_error_page,
    ))
}

/// Render the `ErrorPage` that an `AppError` response carries as HTML,
/// linking the static files under `static_prefix`.
async fn render_error_page(State(static_prefix): State<String>, mut res: Response) -> Response {
    if let Some(page) = res.extensions().get::<ErrorPage>().cloned() {
        if let Ok(body) = page.render(&static_prefix) {
            let headers = res.headers_mut();
            headers.remove(header::CONTENT_LENGTH);
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/html; charset=utf-8"),
            );
            *res.body_mut() = axum::body::Body::from(body);
        }
    }
    res
}

fn build_directory_router(state: Arc<AppState>) -> Router {
    use crate::controllers::directory;
    let static_dir = state.static_dir.clone();
    let subdirs = list_subdirs(&state.root);
    let top = Router::new()
        .route("/", get(directory::show))
        .with_state(state.clone());
    let mut router: Router<()> = top
        .nest_service("/static", ServeDir::new(&static_dir))
        .route(
            "/favicon.ico",
            get(favicon_redirect).with_state(state.static_prefix.clone()),
        );
    // Discover branches once at startup and mount each under /<name>.
    // New branches added to the directory after startup will 404 until
    // the server restarts — acceptable for a loggerhead deployment.
    // Branches whose config sets `http_serve=false` are skipped here
    // (mirrors Python's per-branch gate).
    for name in subdirs {
        let child_root = format!("{}/{}", state.root.trim_end_matches('/'), name);
        match crate::breezy::open_branch(&child_root) {
            Ok(b) if !crate::breezy::is_http_serveable(&b) => {
                tracing::info!(branch = %name, "skipping: http_serve=false");
                continue;
            }
            Ok(_) => {}
            Err(_) => continue,
        }
        let child_state = Arc::new(AppState::nested(&state, child_root, &name));
        let branch_router = build_branch_router_inner(child_state);
        router = router.nest(&format!("/{name}"), branch_router);
    }
    router.layer(TraceLayer::new_for_http())
}

fn build_user_dirs_router(state: Arc<AppState>, trunk_dir: Option<String>) -> Router {
    use crate::controllers::directory;
    let static_dir = state.static_dir.clone();
    let top = Router::new()
        .route("/", get(directory::show))
        .with_state(state.clone());
    let mut router: Router<()> = top
        .nest_service("/static", ServeDir::new(&static_dir))
        .route(
            "/favicon.ico",
            get(favicon_redirect).with_state(state.static_prefix.clone()),
        );

    // ~user/branch branches. Each user directory under <root> holds
    // branches; each branch is mounted at /~<user>/<branch>/.
    let root_trimmed = state.root.trim_end_matches('/');
    for user in list_subdirs(&state.root) {
        // Users whose name starts with `.` are skipped by list_subdirs,
        // but also skip the trunk_dir here to avoid double-mounting.
        if Some(&user) == trunk_dir.as_ref() {
            continue;
        }
        let user_root = format!("{root_trimmed}/{user}");
        for branch_name in list_subdirs(&user_root) {
            let child_root = format!("{user_root}/{branch_name}");
            match crate::breezy::open_branch(&child_root) {
                Ok(b) if !crate::breezy::is_http_serveable(&b) => {
                    tracing::info!(
                        branch = %format!("~{user}/{branch_name}"),
                        "skipping: http_serve=false"
                    );
                    continue;
                }
                Ok(_) => {}
                Err(_) => continue,
            }
            let nested_name = format!("~{user}/{branch_name}");
            let child_state = Arc::new(AppState::nested(&state, child_root, &nested_name));
            let branch_router = build_branch_router_inner(child_state);
            router = router.nest(&format!("/{nested_name}"), branch_router);
        }
    }

    // Optional trunk area: <root>/<trunk_dir>/<branch> at /<branch>/.
    if let Some(trunk) = trunk_dir.as_deref() {
        let trunk_root = format!("{root_trimmed}/{trunk}");
        for branch_name in list_subdirs(&trunk_root) {
            let child_root = format!("{trunk_root}/{branch_name}");
            match crate::breezy::open_branch(&child_root) {
                Ok(b) if !crate::breezy::is_http_serveable(&b) => {
                    tracing::info!(
                        branch = %branch_name,
                        "skipping trunk: http_serve=false"
                    );
                    continue;
                }
                Ok(_) => {}
                Err(_) => continue,
            }
            let child_state = Arc::new(AppState::nested(&state, child_root, &branch_name));
            let branch_router = build_branch_router_inner(child_state);
            router = router.nest(&format!("/{branch_name}"), branch_router);
        }
    }

    router.layer(TraceLayer::new_for_http())
}

fn list_subdirs(root: &str) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') {
                None
            } else if e.file_type().ok().is_some_and(|t| t.is_dir()) {
                Some(n)
            } else {
                None
            }
        })
        .collect();
    names.sort_by_key(|s| s.to_lowercase());
    names
}

fn build_branch_router(state: Arc<AppState>) -> Router {
    let static_dir = state.static_dir.clone();
    let static_prefix = state.static_prefix.clone();
    build_branch_router_inner(state)
        .nest_service("/static", ServeDir::new(&static_dir))
        .route(
            "/favicon.ico",
            get(favicon_redirect).with_state(static_prefix),
        )
        .layer(TraceLayer::new_for_http())
}

/// Redirect `/favicon.ico` to the static asset so browsers that request
/// the conventional path don't hit a 404. Matches Python loggerhead's
/// top-level `favicon_app` handler.
async fn favicon_redirect(State(static_prefix): State<String>) -> Redirect {
    Redirect::permanent(&format!("{static_prefix}/images/favicon.ico"))
}

/// Per-branch routes, without the top-level `/static` mount or tracing
/// layer. Used both directly in single-branch mode and from
/// `build_directory_router` at each `/<branch>` nesting point.
fn build_branch_router_inner(state: Arc<AppState>) -> Router {
    use crate::controllers::{
        annotate, atom, changelog, diff, download, filediff, inventory, json, refs, revision,
        revlog, search, smart, view,
    };
    let mut router = Router::new()
        .route("/health", get(health))
        .route("/.bzr/smart", post(smart::handle))
        .route("/changes", get(changelog::show))
        .route("/changes/{revno}", get(changelog::show_from))
        .route("/revision/{revid}", get(revision::show))
        .route("/revision/{revid}/{*path}", get(revision::show_with_path))
        .route("/diff/{new_revid}", get(diff::show_one))
        .route("/diff/{new_revid}/{old_revid}", get(diff::show_two))
        .route(
            "/+filediff/{new_revid}/{old_revid}/{*path}",
            get(filediff::show),
        )
        .route("/files", get(inventory::show_root))
        .route("/files/{revno}", get(inventory::show_rev))
        .route("/files/{revno}/{*path}", get(inventory::show_rev_path))
        .route("/view/{revno}/{*path}", get(view::show))
        .route("/annotate/{revno}/{*path}", get(annotate::show))
        .route("/download", get(download::show_bare))
        .route("/download/", get(download::show_bare))
        .route("/download/{revid}/{*path}", get(download::show_file))
        .route("/tarball/{revid}", get(download::tarball))
        .route("/atom", get(atom::show))
        .route("/+revlog/{revid}", get(revlog::show))
        .route("/search", get(search::show))
        // +json variants: machine-readable versions of the HTML views.
        .route("/+json/changes", get(json::changes))
        .route("/+json/changes/{revno}", get(json::changes_from))
        .route("/+json/revision/{revid}", get(json::revision))
        .route("/+json/files", get(json::files_root))
        .route("/+json/files/{revno}", get(json::files_rev))
        .route("/+json/files/{revno}/{*path}", get(json::files_rev_path))
        .route(
            "/+json/+filediff/{new_revid}/{old_revid}/{*path}",
            get(json::filediff),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            last_modified_layer,
        ))
        // Added after the Last-Modified layer, which only knows about
        // the tip of this state's own branch: branches and tags change
        // without it moving.
        .route("/", get(refs::show))
        .route("/+tag/{name}", get(refs::tag))
        .route("/+json/refs", get(json::refs));
    if state.branch_name.is_none() {
        router = router
            .route("/+branch/{name}", any(colocated_dispatch))
            .route("/+branch/{name}/", any(colocated_dispatch))
            .route("/+branch/{name}/{*rest}", any(colocated_dispatch));
    }
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            http_serve_layer,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::json::{collect_refs, BranchRef, RefsJson, TagRef};
    use crate::controllers::refs::{collect_listing, RefEntry, RefListing, RevisionSummary};
    use axum::body::Body;
    use breezyshim::repository::Repository;
    use breezyshim::workingtree::WorkingTree;

    /// A git repository with branches `master` (two commits, tagged
    /// `v0` and `v1`) and `feature/dev` (only the first commit).
    /// Returns the revision ids of the two commits.
    fn make_repo(path: &std::path::Path) -> (RevisionId, RevisionId) {
        breezyshim::init();
        let url = url::Url::from_directory_path(path).unwrap();
        let master =
            breezyshim::controldir::create_branch_convenience_as_generic(&url, None, "git")
                .unwrap();
        let controldir = master.controldir();
        let wt = controldir.open_workingtree().unwrap();
        let commit = |message: &str| {
            wt.build_commit()
                .message(message)
                .committer("Joe Tester <joe@example.com>")
                .allow_pointless(true)
                .commit()
                .unwrap()
        };
        let one = commit("one");
        master.tags().unwrap().set_tag("v0", &one).unwrap();
        let dev = controldir.create_branch(Some("feature/dev")).unwrap();
        dev.generate_revision_history(&one).unwrap();
        let two = commit("two");
        master.tags().unwrap().set_tag("v1", &two).unwrap();
        (one, two)
    }

    fn make_state(path: &std::path::Path) -> Arc<AppState> {
        Arc::new(AppState::new(
            path.to_str().unwrap().to_string(),
            None,
            false,
            path.join("static"),
            false,
            None,
            String::new(),
            "/static".to_string(),
        ))
    }

    /// Point `HEAD` of the repository at `path` at a branch that does
    /// not exist.
    fn dangle_head(path: &std::path::Path) {
        std::fs::write(path.join(".git/HEAD"), "ref: refs/heads/gone\n").unwrap();
    }

    fn branch_refs(current: &str) -> Vec<BranchRef> {
        vec![
            BranchRef {
                name: Some("feature/dev".to_string()),
                url: "/+branch/feature%2Fdev/changes".to_string(),
                current: current == "feature/dev",
            },
            BranchRef {
                name: Some("master".to_string()),
                url: "/+branch/master/changes".to_string(),
                current: current == "master",
            },
        ]
    }

    #[test]
    fn refs_of_default_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = make_repo(tmp.path());
        let state = make_state(tmp.path());
        assert_eq!(
            collect_refs(&state).unwrap(),
            RefsJson {
                current: Some("master".to_string()),
                branches: branch_refs("master"),
                tags: vec![
                    TagRef {
                        name: "v0".to_string(),
                        revid: one.as_str().to_string(),
                        revno: Some("1".to_string()),
                        url: "/changes/1".to_string(),
                    },
                    TagRef {
                        name: "v1".to_string(),
                        revid: two.as_str().to_string(),
                        revno: Some("2".to_string()),
                        url: "/changes/2".to_string(),
                    },
                ],
            }
        );
    }

    #[test]
    fn refs_of_colocated_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = make_repo(tmp.path());
        let state = AppState::colocated(&make_state(tmp.path()), "feature/dev");
        assert_eq!(
            collect_refs(&state).unwrap(),
            RefsJson {
                current: Some("feature/dev".to_string()),
                branches: branch_refs("feature/dev"),
                tags: vec![
                    TagRef {
                        name: "v0".to_string(),
                        revid: one.as_str().to_string(),
                        revno: Some("1".to_string()),
                        url: "/+branch/feature%2Fdev/changes/1".to_string(),
                    },
                    TagRef {
                        name: "v1".to_string(),
                        revid: two.as_str().to_string(),
                        revno: None,
                        url: "/+branch/feature%2Fdev/+tag/v1".to_string(),
                    },
                ],
            }
        );
    }

    #[test]
    fn current_ref_of_page() {
        use crate::history::{CurrentRef, History};
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = make_repo(tmp.path());
        let branch = make_state(tmp.path()).open_branch().unwrap();
        let _lock = branch.lock_read().unwrap();
        let history = History::new(&branch).unwrap();
        // The tip is tagged too, but there the branch wins.
        assert_eq!(
            history.current_ref(&two),
            Some(CurrentRef {
                name: "master".to_string(),
                is_tag: false,
            })
        );
        assert_eq!(
            history.current_ref(&one),
            Some(CurrentRef {
                name: "v0".to_string(),
                is_tag: true,
            })
        );
    }

    #[test]
    fn listing_of_dangling_head() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = make_repo(tmp.path());
        let state = make_state(tmp.path());
        assert_eq!(collect_listing(&state).unwrap(), None);

        dangle_head(tmp.path());
        let repo = state.open_branch().unwrap().repository();
        let revision_summary = |revid: &RevisionId| {
            let rev = repo.get_revision(revid).unwrap();
            Some(RevisionSummary {
                committer: "Joe Tester".to_string(),
                timestamp: rev.timestamp,
                timezone: rev.timezone,
            })
        };
        assert_eq!(
            collect_listing(&state).unwrap(),
            Some(RefListing {
                default_branch: Some("gone".to_string()),
                branches: vec![
                    RefEntry {
                        name: "feature/dev".to_string(),
                        url: "/+branch/feature%2Fdev/changes".to_string(),
                        revision: revision_summary(&one),
                    },
                    RefEntry {
                        name: "master".to_string(),
                        url: "/+branch/master/changes".to_string(),
                        revision: revision_summary(&two),
                    },
                ],
                tags: vec![
                    RefEntry {
                        name: "v0".to_string(),
                        url: "/+tag/v0".to_string(),
                        revision: revision_summary(&one),
                    },
                    RefEntry {
                        name: "v1".to_string(),
                        url: "/+tag/v1".to_string(),
                        revision: revision_summary(&two),
                    },
                ],
            })
        );
    }

    #[test]
    fn no_listing_for_empty_repository() {
        breezyshim::init();
        let tmp = tempfile::tempdir().unwrap();
        let url = url::Url::from_directory_path(tmp.path()).unwrap();
        breezyshim::controldir::create_branch_convenience_as_generic(&url, None, "git").unwrap();
        assert_eq!(collect_listing(&make_state(tmp.path())).unwrap(), None);
    }

    async fn get(router: &Router, uri: &str) -> Response {
        let req = Request::builder()
            .uri(uri)
            .header(header::HOST, "localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        router.clone().oneshot(req).await.unwrap()
    }

    /// Fetch the page at `uri`, which must be served successfully, and
    /// parse it.
    async fn get_html(router: &Router, uri: &str) -> scraper::Html {
        let resp = get(router, uri).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        scraper::Html::parse_document(std::str::from_utf8(&body).unwrap())
    }

    /// Text of each element matching the CSS `selector`.
    fn texts(page: &scraper::Html, selector: &str) -> Vec<String> {
        let selector = scraper::Selector::parse(selector).unwrap();
        page.select(&selector)
            .map(|e| e.text().collect::<String>().trim().to_string())
            .collect()
    }

    /// Target and text of each link matching the CSS `selector`.
    fn links(page: &scraper::Html, selector: &str) -> Vec<(String, String)> {
        let selector = scraper::Selector::parse(selector).unwrap();
        page.select(&selector)
            .map(|e| {
                (
                    e.value().attr("href").unwrap().to_string(),
                    e.text().collect::<String>().trim().to_string(),
                )
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn colocated_branch_routes() {
        let tmp = tempfile::tempdir().unwrap();
        make_repo(tmp.path());
        let router = build_router(make_state(tmp.path()));

        let resp = get(&router, "/+branch/feature%2Fdev/changes").await;
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = get(&router, "/+branch/feature%2Fdev").await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "/+branch/feature%2Fdev/changes"
        );

        // The second commit only exists on master.
        let resp = get(&router, "/+branch/master/revision/2").await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = get(&router, "/+branch/feature%2Fdev/revision/2").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let resp = get(&router, "/+branch/missing/changes").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let page = get_html(&router, "/+branch/feature%2Fdev/changes").await;
        assert_eq!(
            texts(&page, "#branch-info code"),
            vec!["git clone http://localhost -b feature/dev"]
        );

        // Colocated branches are not nested.
        let resp = get(&router, "/+branch/master/+branch/master/changes").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revision_outside_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (_one, two) = make_repo(tmp.path());
        let state = make_state(tmp.path());
        let router = build_router(state.clone());
        // Only master has the second revision, tagged v1.
        let dev = "/+branch/feature%2Fdev";
        let revision_url = format!("{dev}{}", state.revision_url(&two));

        let resp = get(&router, &format!("{dev}/+tag/v1")).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            revision_url.as_str()
        );
        let resp = get(&router, &format!("{dev}/+tag/missing")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let page = get_html(&router, &revision_url).await;
        assert_eq!(
            texts(&page, "#loggerheadCont > h1"),
            vec![format!("Viewing all changes in revision {}.", two.as_str())]
        );
        // The parent is in the branch, so it goes by its revno.
        assert_eq!(
            links(&page, "li.parent a"),
            vec![(
                "/+branch/feature%2Fdev/revision/1".to_string(),
                "1".to_string()
            )]
        );

        let resp = get(&router, &format!("{dev}/+json/revision/{}", two.as_str())).await;
        assert_eq!(resp.status(), StatusCode::OK);

        for page in ["diff", "+revlog", "files"] {
            let resp = get(&router, &format!("{dev}/{page}/{}", two.as_str())).await;
            assert_eq!(resp.status(), StatusCode::OK, "{page}");
        }

        let resp = get(
            &router,
            &format!("{dev}/revision/git-v1:{}", "0".repeat(40)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// A git repository whose only file is `docs/readme.txt`. Returns
    /// the revision id of the commit adding it.
    fn make_repo_with_subdir(path: &std::path::Path) -> RevisionId {
        use breezyshim::tree::MutableTree;
        breezyshim::init();
        let url = url::Url::from_directory_path(path).unwrap();
        let master =
            breezyshim::controldir::create_branch_convenience_as_generic(&url, None, "git")
                .unwrap();
        let wt = master.controldir().open_workingtree().unwrap();
        std::fs::create_dir(path.join("docs")).unwrap();
        std::fs::write(path.join("docs/readme.txt"), "hello\n").unwrap();
        wt.add(&[
            std::path::Path::new("docs"),
            std::path::Path::new("docs/readme.txt"),
        ])
        .unwrap();
        wt.build_commit()
            .message("add docs")
            .committer("Joe Tester <joe@example.com>")
            .commit()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn download_link_in_subdirectory() {
        let tmp = tempfile::tempdir().unwrap();
        let revid = make_repo_with_subdir(tmp.path());
        let router = build_router(make_state(tmp.path()));

        let page = get_html(&router, "/files/1/docs").await;
        let download = format!("/download/{}/docs/readme.txt", revid.as_str());
        assert_eq!(
            links(&page, "a[title^=Download]"),
            vec![(download.clone(), String::new())]
        );
        let resp = get(&router, &download).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"hello\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_file_is_not_found() {
        let tmp = tempfile::tempdir().unwrap();
        let revid = make_repo_with_subdir(tmp.path());
        let router = build_router(make_state(tmp.path()));

        for uri in [
            format!("/download/{}/readme.txt", revid.as_str()),
            "/view/1/readme.txt".to_string(),
            "/annotate/1/readme.txt".to_string(),
            "/files/1/missing".to_string(),
        ] {
            let resp = get(&router, &uri).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn front_page() {
        let tmp = tempfile::tempdir().unwrap();
        make_repo(tmp.path());
        let router = build_router(make_state(tmp.path()));

        let resp = get(&router, "/").await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/changes");

        dangle_head(tmp.path());
        let page = get_html(&router, "/").await;
        assert_eq!(
            texts(&page, "#logentries th.summarycell"),
            vec!["Branch", "Tag"]
        );
        let link = |href: &str, text: &str| (href.to_string(), text.to_string());
        assert_eq!(
            links(&page, "#logentries td.summcell a"),
            vec![
                link("/+branch/feature%2Fdev/changes", "feature/dev"),
                link("/+branch/master/changes", "master"),
                link("/+tag/v0", "v0"),
                link("/+tag/v1", "v1"),
            ]
        );
    }

    #[test]
    fn request_base_url_plain() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("example.com:8080"));
        assert_eq!(
            request_base_url(&headers, "/foo"),
            "http://example.com:8080/foo"
        );
    }

    #[test]
    fn request_base_url_forwarded_proto() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("example.com"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(request_base_url(&headers, ""), "https://example.com");
    }

    #[tokio::test]
    async fn favicon_redirects_under_static_prefix() {
        breezyshim::init();
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(
            tmp.path().to_string_lossy().into_owned(),
            None,
            false,
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static"),
            false,
            None,
            "/bzr".to_string(),
            "/assets".to_string(),
        );
        let router = Router::new().nest("/bzr", build_router(Arc::new(state)));
        let req = Request::builder()
            .uri("/bzr/favicon.ico")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(
            resp.headers()[header::LOCATION],
            "/assets/images/favicon.ico"
        );
    }
}
