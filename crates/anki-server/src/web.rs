use crate::error::Error;
use axum::{
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};

#[cfg(web_assets)]
#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/dist"]
struct Web;

pub async fn assets(method: Method, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if matches!(method, Method::GET | Method::HEAD)
        && path != "api"
        && !path.starts_with("api/")
        && !path.contains(['%', '\\'])
        && !path.split('/').any(|p| p.starts_with('.'))
    {
        #[cfg(web_assets)]
        {
            let name = if path.is_empty() || !path.contains('.') {
                "index.html"
            } else {
                path
            };
            if let Some(asset) = Web::get(name) {
                let mime = mime_guess::from_path(name).first_or_octet_stream();
                return (
                    [(axum::http::header::CONTENT_TYPE, mime.to_string())],
                    asset.data.into_owned(),
                )
                    .into_response();
            }
        }
        #[cfg(not(web_assets))]
        if path.is_empty() {
            return Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "assets_unavailable",
                "Build web/dist and recompile to enable the UI",
            )
            .into_response();
        }
    }
    Error::new(StatusCode::NOT_FOUND, "not_found", "Resource not found").into_response()
}
