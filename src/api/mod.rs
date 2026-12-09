//! HTTP API。`/health` と `/api/agent/*` 以外の全ルート（SPA 配信を含む）は `auth::guard` の配下に置く。
//! `/api/agent/*` は `agent::guard`（Bearer）で守る

pub mod agent;
pub mod agent_rips;
pub mod albums;
pub mod archive;
pub mod artwork;
pub mod auth;
pub mod batch;
pub mod categories;
pub mod cd;
pub mod config;
pub mod devices;
pub mod downloads;
pub mod error;
pub mod events;
pub mod flaccheck;
pub mod gc;
pub mod health;
pub mod hirescheck;
pub mod history;
pub mod inbox;
pub mod jobs;
pub mod logs;
pub mod md5fill;
pub mod normalize;
pub mod playlists;
pub mod rename;
pub mod rg;
pub mod scan;
pub mod selection;
pub mod spa;
mod state;
pub mod stream;
pub mod subscriptions;
pub mod tags;
pub mod tracks;
pub mod upload;
pub mod verify;
pub mod ytmusic;

use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, patch, post, put};
use axum::{middleware, Router};

pub use state::{AppState, BeforeLockHook};

/// ルータを組み立てる
pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/session", get(auth::session))
        .route("/devices", get(devices::list).post(devices::create))
        .route(
            "/devices/{id}",
            patch(devices::patch).delete(devices::delete),
        )
        .route("/devices/{id}/playlists", put(devices::put_playlists))
        .route("/devices/{id}/diff", get(devices::diff))
        .route("/devices/{id}/estimate", get(devices::estimate))
        .route("/devices/adb/unregistered", get(devices::unregistered))
        .route("/devices/adb/adopt-preview", get(devices::adopt_preview))
        .route("/devices/{id}/sync", post(devices::sync))
        .route("/devices/{id}/plans/open/resume", post(devices::resume))
        .route("/devices/{id}/plans/open/abandon", post(devices::abandon))
        .route("/devices/{id}/verify", post(devices::verify))
        .route("/devices/{id}/pair-code", post(devices::pair_code))
        .route("/tags/keys", get(tags::keys))
        .route("/tracks", get(tracks::list))
        .route("/tracks/{id}", get(tracks::get))
        .route("/tracks/batch", patch(batch::apply))
        .route("/tracks/batch/preview", post(batch::preview))
        .route("/rename/preview", post(rename::preview))
        .route("/rename/apply", post(rename::apply))
        .route("/normalize/preview", post(normalize::preview))
        .route("/normalize/apply", post(normalize::apply))
        .route("/rg", post(rg::start))
        .route("/rg/write", post(rg::write))
        .route("/flaccheck", post(flaccheck::start))
        .route("/hirescheck", post(hirescheck::start))
        .route("/md5fill", post(md5fill::start))
        .route("/verify", post(verify::start))
        .route("/cd/lookup", post(cd::lookup))
        .route("/cd/library", post(cd::library))
        .route("/cd/status", get(cd::status))
        .route("/cd/cover/{release_id}", get(cd::cover))
        .route("/cd/release-group/{id}/releases", get(cd::group_releases))
        .route("/cd/eject", post(cd::eject))
        .route("/cd/rip", post(cd::rip))
        .route("/search", get(tracks::search))
        .route("/albums", get(albums::list))
        .route(
            "/categories",
            get(categories::list).post(categories::create),
        )
        .route(
            "/categories/{id}",
            axum::routing::delete(categories::delete),
        )
        .route("/albums/{id}", get(albums::get).patch(albums::patch))
        .route("/artwork/{hash}", get(artwork::get))
        .route(
            "/artwork/upload",
            post(artwork::upload).layer(DefaultBodyLimit::max(artwork::UPLOAD_LIMIT)),
        )
        .route("/artwork/embed", post(artwork::embed))
        .route("/artwork/from-caa", post(artwork::from_caa))
        .route("/playlists", get(playlists::list).post(playlists::create))
        .route(
            "/playlists/import",
            get(playlists::import_list).post(playlists::import_create),
        )
        .route("/playlists/preview", post(playlists::preview))
        .route("/playlists/{id}/refresh", post(playlists::refresh))
        .route("/playlists/{id}/fb2k_query", get(playlists::fb2k_query))
        .route(
            "/playlists/{id}",
            get(playlists::get)
                .patch(playlists::patch)
                .delete(playlists::delete),
        )
        .route(
            "/playlists/{id}/items",
            post(playlists::append).delete(playlists::remove),
        )
        .route("/playlists/{id}/items/move", post(playlists::move_items))
        .route(
            "/playlists/{id}/export",
            get(playlists::export_get).post(playlists::export_post),
        )
        .route("/stream/{id}", get(stream::get))
        .route("/history", get(history::list))
        .route("/history/{id}", get(history::get))
        .route("/history/{id}/revert", post(history::revert))
        .route("/history/{id}/cancel", post(history::cancel))
        .route("/jobs", get(jobs::list).delete(jobs::remove_many))
        .route("/jobs/{id}", axum::routing::delete(jobs::remove))
        .route("/jobs/{id}/cancel", post(jobs::cancel))
        .route("/jobs/{id}/retry", post(jobs::retry))
        .route("/events", get(events::stream))
        .route("/config", get(config::get))
        .route("/archive", get(archive::list))
        .route("/logs", get(logs::list))
        .route("/logs/{key}/text", get(logs::text))
        .route("/scan", post(scan::start))
        .route("/gc", post(gc::start))
        .route("/gc/preview", get(gc::preview))
        .route("/inbox", get(inbox::list))
        .route("/inbox/summary", get(inbox::summary))
        .route("/inbox/scan", post(inbox::scan))
        .route("/inbox/{id}/approve", post(inbox::approve))
        .route("/inbox/{id}/rejudge", post(inbox::rejudge))
        .route("/inbox/{id}/reject", post(inbox::reject))
        .route("/inbox/{id}/reopen", post(inbox::reopen))
        .route("/inbox/{id}/discard", post(inbox::discard))
        .route("/inbox/{id}/undiscard", post(inbox::undiscard))
        .route("/inbox/{id}/artwork/{hash}", get(inbox::artwork))
        .route("/inbox/{id}/files/{name}", get(inbox::file))
        .route("/inbox/{id}/preview", post(inbox::preview))
        .route("/uploads", get(upload::list).post(upload::create))
        .route(
            "/uploads/broken/{dir}",
            axum::routing::delete(upload::discard_broken),
        )
        .route(
            "/uploads/{id}",
            get(upload::get_one)
                .patch(upload::patch)
                .delete(upload::discard),
        )
        .route("/uploads/{id}/origins", post(upload::begin))
        .route(
            "/uploads/{id}/origins/{origin}",
            put(upload::chunk).layer(DefaultBodyLimit::max(upload::CHUNK_LIMIT)),
        )
        .route(
            "/uploads/{id}/origins/{origin}/unpack",
            post(upload::retry_unpack),
        )
        .route("/uploads/{id}/publish", post(upload::publish))
        .route("/downloads", get(downloads::list).post(downloads::create))
        .route("/downloads/preview", post(downloads::preview))
        .route(
            "/downloads/{job_id}",
            axum::routing::delete(downloads::remove),
        )
        .route("/downloads/{job_id}/file", get(downloads::file))
        .route("/ytmusic/download", post(ytmusic::download))
        .route("/ytmusic/lookup", post(ytmusic::lookup))
        .route("/ytmusic/playlist", post(ytmusic::playlist))
        .route(
            "/ytmusic/subscriptions",
            get(subscriptions::list).post(subscriptions::create),
        )
        .route(
            "/ytmusic/subscriptions/{id}",
            patch(subscriptions::update).delete(subscriptions::delete),
        )
        .route(
            "/ytmusic/subscriptions/{id}/sync",
            post(subscriptions::sync),
        )
        .route(
            "/ytmusic/subscriptions/{id}/progress",
            get(subscriptions::progress),
        )
        .fallback(api_not_found);

    let protected = Router::new()
        .nest("/api", api)
        .fallback(spa::serve)
        .layer(middleware::from_fn_with_state(state.clone(), auth::guard));

    // エージェントの経路は auth::guard の外（Cookie・CSRF・trusted_cidrs のどれでも通らない）。
    // pair 以外は agent::guard（Bearer）、pair はロックモードの判定だけを通す
    let agent = agent::router(state.clone());
    Router::new()
        .route("/health", get(health::get))
        .route(
            "/api/agent/pair",
            post(agent::pair).route_layer(middleware::from_fn_with_state(
                state.clone(),
                agent::locked_guard,
            )),
        )
        .nest("/api/agent", agent)
        .merge(protected)
        .with_state(state)
}

/// `/api/*` に一致しないパスは SPA の index.html に倒さず JSON の 404 を返す
async fn api_not_found() -> Response {
    error::error_response(StatusCode::NOT_FOUND, "not_found")
}
