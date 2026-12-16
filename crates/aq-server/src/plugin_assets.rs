//! Read-only plugin routes over the single startup catalog decision.
use crate::{AppState, authz::CurrentUser, config::Config, dashboard_assets};
use aq_dashboard_contract::files::{plugin_mime as mime, read_path as read};
use aq_playbook_host::{model::Registry, plugins::Plugins};
use axum::{
    Json, Router,
    body::Body,
    extract::{FromRequestParts, OriginalUri, Path, Request},
    http::{HeaderValue, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, os::unix::fs::OpenOptionsExt, sync::Arc};

#[derive(Clone, Debug)]
pub(crate) struct Startup {
    pub(crate) plugins: Arc<Plugins>,
    pub(crate) registry: Arc<Registry>,
    directories: Arc<BTreeMap<String, File>>,
}

pub(crate) fn startup(
    config: &Config,
    profile: Option<aq_playbook_domain::review_domain::CatalogProfile>,
) -> &Startup {
    config.server.plugins.get_or_init(|| {
        let settings = &config.server;
        let discovered = Plugins::discover(
            &settings.plugins_dir,
            &settings.state_root,
            &settings.vault_dir,
        );
        let base = profile.map_or_else(Registry::default, |profile| profile.registry());
        let (plugins, registry) = discovered.overlay(base);
        Startup::new(&settings.plugins_dir, plugins, registry)
    })
}
impl Startup {
    pub(crate) fn new(plugins_dir: &std::path::Path, plugins: Plugins, registry: Registry) -> Self {
        let root = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(plugins_dir)
            .ok();
        let directories = plugins
            .dashboards()
            .filter_map(|dashboard| {
                let package =
                    dashboard_assets::open_at(root.as_ref()?, &dashboard.name, true).ok()?;
                let directory = dashboard_assets::open_at(&package, "dashboard", true).ok()?;
                Some((dashboard.name.clone(), directory))
            })
            .collect();
        Self {
            plugins: Arc::new(plugins),
            registry: Arc::new(registry),
            directories: Arc::new(directories),
        }
    }
}

pub(crate) fn routes(startup: &Startup) -> Router<AppState> {
    let plugins = startup.plugins.clone();
    let directories = startup.directories.clone();
    Router::new()
        .route(
            "/api/plugins",
            get(move |_: CurrentUser, OriginalUri(uri): OriginalUri| {
                let plugins = plugins.clone();
                async move {
                    let base = uri.path().strip_suffix("/api/plugins").unwrap_or("");
                    let plugins: Vec<_> = plugins
                        .dashboards()
                        .map(|p| {
                            let entry = p.entry.strip_prefix("dashboard").expect("validated entry");
                            let mut url =
                                reqwest::Url::parse("https://localhost/").expect("static URL");
                            url.path_segments_mut()
                                .expect("hierarchical URL")
                                .extend(entry.iter().map(|s| s.to_string_lossy()));
                            serde_json::json!({
                                "name": p.name, "version": p.version, "host_api": p.host_api,
                                "entry": format!("{base}/plugin-assets/{}{}", p.name, url.path()),
                                "commands": p.commands,
                            })
                        })
                        .collect();
                    Json(serde_json::json!({"plugins": plugins}))
                }
            }),
        )
        .route(
            "/plugin-assets/{name}/{*path}",
            get(
                move |axum::extract::State(state): axum::extract::State<AppState>,
                      Path((name, path)): Path<(String, String)>,
                      request: Request| {
                    let directories = directories.clone();
                    async move {
                        let (mut parts, _) = request.into_parts();
                        if CurrentUser::from_request_parts(&mut parts, &state)
                            .await
                            .is_err()
                        {
                            return not_found();
                        }
                        let Some(mime) = mime(&path) else {
                            return not_found();
                        };
                        let bytes = tokio::task::spawn_blocking(move || {
                            read(directories.get(&name)?, &path)
                        })
                        .await
                        .ok()
                        .flatten();
                        let Some(bytes) = bytes else {
                            return not_found();
                        };
                        let etag = format!("\"{}\"", hex::encode(Sha256::digest(&bytes)));
                        let matched = parts
                            .headers
                            .get(header::IF_NONE_MATCH)
                            .and_then(|h| h.to_str().ok())
                            .is_some_and(|h| {
                                h.split(',')
                                    .map(str::trim)
                                    .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag)
                            });
                        let mut response = if matched {
                            StatusCode::NOT_MODIFIED.into_response()
                        } else {
                            let length = bytes.len();
                            let mut response = Body::from(bytes).into_response();
                            response
                                .headers_mut()
                                .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
                            response
                        };
                        let headers = response.headers_mut();
                        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                        headers.insert(
                            header::ETAG,
                            HeaderValue::from_str(&etag).expect("hex digest"),
                        );
                        response
                    }
                },
            ),
        )
}

fn not_found() -> axum::response::Response {
    crate::error::AppError::NotFound("no such route".into()).into_response()
}
