use std::sync::Arc;

use axum::body::Body;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, Request, State};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use http::{HeaderValue, StatusCode, header, uri::Authority};
use matrix_protocol::{CONTROL_PATH, INSTANCE_PATH, InstanceInfo, SCREEN_PATH};
use serde::Serialize;
use tokio_util::io::ReaderStream;

use crate::clients::Filters;
use crate::release::Catalog;
use crate::{RELEASE_VERSION, ServerState, control};

pub(crate) fn public_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/download/") }))
        .route(
            "/download/",
            get(|| async { Html(include_str!("../../web/dist/download/index.html")) }),
        )
        .route(
            "/download/assets/app.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_str!("../../web/dist/download/assets/app.js"),
                )
            }),
        )
        .route(
            "/download/assets/app.css",
            get(|| async {
                asset(
                    "text/css; charset=utf-8",
                    include_str!("../../web/dist/download/assets/app.css"),
                )
            }),
        )
        .route(INSTANCE_PATH, get(instance_info))
        .route("/api/v1/releases", get(public_release))
        .route("/downloads/{version}/{platform}/{arch}", get(download))
        .route(CONTROL_PATH, any(control::upgrade))
        .route(SCREEN_PATH, any(crate::screen::upgrade))
        .with_state(state)
        .layer(from_fn(response_headers))
}

pub(crate) fn admin_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route(
            "/admin/",
            get(|| async { Html(include_str!("../../web/dist/admin/index.html")) }),
        )
        .route(
            "/admin/assets/app.js",
            get(|| async {
                asset(
                    "text/javascript; charset=utf-8",
                    include_str!("../../web/dist/admin/assets/app.js"),
                )
            }),
        )
        .route(
            "/admin/assets/app.css",
            get(|| async {
                asset(
                    "text/css; charset=utf-8",
                    include_str!("../../web/dist/admin/assets/app.css"),
                )
            }),
        )
        .route("/admin/api/v1/summary", get(summary))
        .route("/admin/api/v1/clients", get(clients))
        .route("/healthz", get(health))
        .with_state(state.clone())
        .layer(from_fn_with_state(state, admin_access))
        .layer(from_fn(response_headers))
}

async fn response_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    ));
    response
}

async fn admin_access(
    State(state): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let host = headers.get(header::HOST).map(HeaderValue::as_bytes);
    let authority = request
        .uri()
        .authority()
        .cloned()
        .or_else(|| host.and_then(|host| Authority::try_from(host).ok()));
    let Some(authority) = authority else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if headers.get_all(header::HOST).iter().count() > 1
        || host.is_some_and(|host| !host.eq_ignore_ascii_case(authority.as_str().as_bytes()))
        || !state
            .admin_hosts
            .iter()
            .any(|value| value.as_str().eq_ignore_ascii_case(authority.as_str()))
        || headers
            .get("sec-fetch-site")
            .is_some_and(|site| !matches!(site.as_bytes(), b"same-origin" | b"none"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }

    if let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin
            .to_str()
            .ok()
            .and_then(|value| value.parse::<http::Uri>().ok());
        if !origin.is_some_and(|origin| {
            matches!(origin.scheme_str(), Some("http" | "https"))
                && origin
                    .authority()
                    .is_some_and(|value| value.as_str().eq_ignore_ascii_case(authority.as_str()))
                && origin.path() == "/"
                && origin.query().is_none()
        }) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    next.run(request).await
}

async fn instance_info(State(state): State<Arc<ServerState>>) -> Json<InstanceInfo> {
    Json(state.instance.clone())
}

async fn public_release(State(state): State<Arc<ServerState>>) -> Response {
    Json(state.release.as_ref()).into_response()
}

async fn download(
    State(state): State<Arc<ServerState>>,
    Path((version, platform, arch)): Path<(String, String, String)>,
) -> Response {
    let Some(package) = state
        .release
        .as_ref()
        .and_then(|release| release.find(&version, &platform, &arch))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(file) = tokio::fs::File::open(&package.path).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !file
        .metadata()
        .await
        .is_ok_and(|metadata| metadata.len() == package.bytes)
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let content_type = match package.extension {
        "deb" => "application/vnd.debian.binary-package",
        _ => "application/zip",
    };
    (
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::CONTENT_LENGTH, package.bytes.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", package.filename),
            ),
        ],
        Body::from_stream(ReaderStream::with_capacity(file, 64 * 1024)),
    )
        .into_response()
}

#[derive(Serialize)]
struct Summary<'a> {
    health: &'a str,
    display_name: &'a str,
    version: &'a str,
    online_clients: usize,
    active_sessions: usize,
    transfer_bytes: u64,
    download_page: &'a str,
    release: Option<&'a Catalog>,
}

async fn summary(State(state): State<Arc<ServerState>>) -> Response {
    Json(Summary {
        health: state.release_health(),
        display_name: &state.instance.display_name,
        version: RELEASE_VERSION,
        online_clients: state.clients().online(),
        active_sessions: 0,
        transfer_bytes: 0,
        download_page: &state.download_page,
        release: state.release.as_ref(),
    })
    .into_response()
}

async fn clients(
    State(state): State<Arc<ServerState>>,
    query: Result<Query<Filters>, QueryRejection>,
) -> Response {
    let Ok(Query(filters)) = query else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    Json(state.clients().page(filters)).into_response()
}

async fn health(State(state): State<Arc<ServerState>>) -> impl IntoResponse {
    let status = state.release_health();
    (
        if status == "ready" {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(Health { status }),
    )
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
}

fn asset(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, content_type)], body)
}
