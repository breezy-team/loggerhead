use askama::Template;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

/// Error type surfaced by controllers and returned to axum.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("branch not found: {0}")]
    NotFound(String),

    #[error("breezy error: {0}")]
    Breezy(Box<breezyshim::error::Error>),

    #[error("template render: {0}")]
    Template(#[from] askama::Error),

    #[error("join error: {0}")]
    Join(#[from] tokio::task::JoinError),

    #[error("url parse: {0}")]
    Url(#[from] url::ParseError),

    #[error("{0}")]
    Other(String),
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    // base-template fields
    nick: String,
    #[allow(dead_code)]
    fileview_active: bool,
    url_prefix: String,
    static_prefix: String,
    // page
    error_title: String,
    error_description: String,
}

/// What an error page shows, kept on the response for `render_error_page`.
#[derive(Clone)]
pub(crate) struct ErrorPage {
    title: String,
    description: String,
}

impl ErrorPage {
    /// Render the page, linking the static files under `static_prefix`.
    pub(crate) fn render(&self, static_prefix: &str) -> askama::Result<String> {
        ErrorTemplate {
            nick: String::new(),
            fileview_active: false,
            url_prefix: String::new(),
            static_prefix: static_prefix.to_string(),
            error_title: self.title.clone(),
            error_description: self.description.clone(),
        }
        .render()
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            AppError::NotFound(_) => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let title = match &self {
            AppError::NotFound(_) => "Not Found".to_string(),
            AppError::Breezy(_) => "Breezy error".to_string(),
            AppError::Template(_) => "Template rendering error".to_string(),
            AppError::Join(_) => "Task join error".to_string(),
            AppError::Url(_) => "Invalid URL".to_string(),
            AppError::Other(_) => "Error".to_string(),
        };
        let description = self.to_string();
        tracing::error!(error = %self, "request failed");

        // `render_error_page` in `build_router` renders this as HTML.
        let mut response = (status, description.clone()).into_response();
        response
            .extensions_mut()
            .insert(ErrorPage { title, description });
        response
    }
}

pub type AppResult<T> = Result<T, AppError>;

impl From<breezyshim::error::Error> for AppError {
    fn from(e: breezyshim::error::Error) -> Self {
        match e {
            breezyshim::error::Error::NoSuchRevision(revid) => {
                AppError::NotFound(format!("no revision {revid}"))
            }
            breezyshim::error::Error::NoSuchFile(path) => {
                AppError::NotFound(format!("no file {}", path.display()))
            }
            e => AppError::Breezy(Box::new(e)),
        }
    }
}
