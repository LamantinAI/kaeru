//! `kaeru-mcp` — Model Context Protocol server, exposed as a long-lived
//! HTTP service. **One daemon owns the substrate**; agent sessions
//! (Claude Code, Cursor, etc.) connect concurrently as MCP clients to
//! `http://<listen_address>:<listen_port><mount_path>`.
//!
//! Why service-mode rather than stdio: kaeru's substrate is a single-
//! writer RocksDB (Cozo). With stdio transport every agent session
//! would spawn its own kaeru-mcp subprocess, the second one to start
//! losing the LOCK race and silently failing. The service model puts
//! ownership of the vault in one place and lets every session connect.
//!
//! Configuration:
//! - `KAERU_MCP_*` env vars tune the daemon itself (see `config.rs`).
//! - `KAERU_*` env vars tune the curator-API caps and vault path
//!   (see `kaeru-core::config::KaeruConfig`).

// `settings` rather than `config` — avoids a path-resolution clash
// with the external `config` crate that this module imports from.
mod api;
mod auth;
mod canonical;
mod cli;
mod cloud;
mod cloud_client;
mod diagnostics;
mod exports;
mod hygiene;
mod models;
#[cfg(test)]
mod parity;
mod server;
mod session;
mod settings;
mod sse;
mod stdio_bridge;
mod ui;
mod update;
mod utils;

use std::collections::HashMap;
use std::error::Error;
use std::future::IntoFuture;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::http::header::ACCEPT;
use axum::middleware::Next;
use axum::response::Response;
use kaeru_core::{KaeruConfig, Store};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::signal;
use tokio_util::sync::CancellationToken;
use tracing::Level;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

use crate::cloud_client::{CloudClient, CloudRegistry};
use crate::server::KaeruServer;
use crate::settings::KaeruMcpConfig;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let startup = cli::run()?;
    if startup == cli::Startup::Handled {
        return Ok(());
    }
    let mcp_config = KaeruMcpConfig::new()?;
    let web_path = settings::web::optional_config_path()?;

    // `--stdio` is the bridge, not a second server: it forwards to the daemon
    // that owns the vault rather than opening the vault itself. The flag
    // remains independent of local browser-account setup commands.
    if startup == cli::Startup::Stdio {
        let url = format!(
            "http://{}:{}{}",
            mcp_config.listen_address, mcp_config.listen_port, mcp_config.mount_path
        );
        // stdout carries the protocol, so every log line has to go to stderr —
        // one stray byte on stdout and the client sees a malformed frame.
        tracing_subscriber::registry()
            .with(EnvFilter::from(mcp_config.log_level.as_str()))
            .with(fmt::layer().with_writer(std::io::stderr))
            .init();
        let web_config = web_path
            .as_ref()
            .map(|path| auth::store::read_config(path))
            .transpose()?
            .flatten();
        let access = settings::web::access_mode(web_config.as_ref(), &mcp_config.auth_token);
        let bridge = stdio_bridge::Bridge::new(url, mcp_config.listen_port, Some(access.mcp_token));
        bridge.ensure_daemon().await?;
        bridge.run().await?;
        return Ok(());
    }

    let level = Level::from_str(&mcp_config.log_level)?;
    tracing_subscriber::registry()
        .with(EnvFilter::from(level.as_str()))
        .with(
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .compact(),
        )
        .init();

    tracing::info!(
        listen_address = %mcp_config.listen_address,
        listen_port    = mcp_config.listen_port,
        mount_path     = %mcp_config.mount_path,
        "kaeru-mcp starting"
    );

    let store_config = KaeruConfig::from_env()?;
    let vault_path = store_config.vault_path.clone();
    let store = Store::open_with_config(store_config)?;
    tracing::info!(?vault_path, "kaeru substrate ready");

    // Bridge(s) to the shared kaeru-cloud service. Named clouds come from the
    // clouds TOML; the legacy single `cloud_url`/`cloud_token` pair, if set,
    // is folded in as an extra named cloud. Empty registry → the cloud tools
    // (share / pull / cloud_recall) report the cloud is not configured.
    let mut clients: HashMap<String, CloudClient> = mcp_config
        .clouds
        .iter()
        .filter(|(_, ep)| !ep.url.trim().is_empty())
        .map(|(name, ep)| {
            (
                name.clone(),
                CloudClient::new(name.clone(), ep.url.clone(), ep.token.clone()),
            )
        })
        .collect();

    if !mcp_config.cloud_url.trim().is_empty() {
        // Fold the legacy single-cloud config in under the default name (or
        // "default" when none is set), without clobbering a same-named TOML
        // entry.
        let legacy_name = if mcp_config.default_cloud.trim().is_empty() {
            "default".to_string()
        } else {
            mcp_config.default_cloud.clone()
        };
        let folded = legacy_name.clone();
        clients.entry(legacy_name).or_insert_with(|| {
            CloudClient::new(
                folded,
                mcp_config.cloud_url.clone(),
                mcp_config.cloud_token.clone(),
            )
        });
    }

    // Best-effort mcp <-> cloud version-skew warning. Spawned so a slow or
    // unreachable cloud never delays startup; a version mismatch only warns
    // (the schema is forward-additive), and an unreachable cloud stays quiet
    // here — the first real cloud op surfaces a hard error with more context.
    for (name, client) in &clients {
        let (name, client) = (name.clone(), client.clone());
        tokio::spawn(async move {
            match client.fetch_core_version().await {
                Ok(Some(remote)) if remote != kaeru_core::version() => tracing::warn!(
                    cloud = %name,
                    mcp_version = kaeru_core::version(),
                    cloud_version = %remote,
                    "kaeru-mcp and kaeru-cloud run different kaeru-core versions — usually fine \
                     (schema is forward-additive), but watch for skew"
                ),
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(cloud = %name, error = %e, "couldn't check cloud version at startup")
                }
            }
        });
    }

    let default_name =
        (!mcp_config.default_cloud.trim().is_empty()).then(|| mcp_config.default_cloud.clone());
    let clouds = CloudRegistry::new(clients, default_name);

    if clouds.is_empty() {
        tracing::info!("cloud sharing disabled (no clouds configured)");
    } else {
        tracing::info!(
            clouds = ?clouds.names(),
            default = ?clouds.default_name(),
            "cloud sharing enabled"
        );
    }

    // The cancellation token is created before the server so the background
    // hygiene scheduler can hold a child of it and stop cleanly on shutdown.
    let cancel = CancellationToken::new();

    // Hygiene keeps memory from silting up, and it is ON by default.
    //
    // It used to be opt-in, on the reasoning that a first pass re-layers a
    // live graph in one go and that should be deliberate. Two things retired
    // that argument. It is the only part of the product that does its work
    // without being asked — 33 nodes re-layered on its first real pass, with
    // nobody told to run anything — while every feature that needed the agent
    // to *choose* to call it went unused however well it was advertised. And
    // being off silently disables fixes that depend on it: #75 made an
    // oversized `core` demote back to its ceiling, and with no pass running
    // that never happens at all.
    //
    // A pass only ever changes a node's `layer`, is audited under the
    // `hygiene` actor, skips anything an agent touched since collection, and
    // reverses with one `layer` call — so the cost of it being wrong is a
    // command, while the cost of it never running is a memory that silts up
    // invisibly.
    //
    // `KAERU_MCP_HYGIENE_ENABLE=0` turns it off for a vault that wants the old
    // behaviour; `hygiene <initiative>` still shows what the next pass would
    // move without moving it.
    let hygiene_enabled =
        hygiene_enabled_from(std::env::var("KAERU_MCP_HYGIENE_ENABLE").ok().as_deref());

    let share_timeout = (mcp_config.share_timeout_secs > 0)
        .then(|| Duration::from_secs(mcp_config.share_timeout_secs));
    let server = KaeruServer::new(store, clouds, cancel.child_token(), hygiene_enabled)
        .with_share_timeout(share_timeout);
    server.hygiene_scheduler().spawn_sweeper();

    // Shared HTTP memory API (`/v1/<operation>`) — OFF
    // unless a browser account or `KAERU_MCP_VIZ_ENABLE` enables it; a daemon never exposes a
    // whole-graph export unasked. When on, scope is operator-configured (no
    // names in source): `KAERU_MCP_VIZ_INITIATIVES` is the allow ceiling
    // (empty = nothing), `KAERU_MCP_VIZ_DENY` is always denied, and only
    // `shared` nodes export unless `KAERU_MCP_VIZ_INCLUDE_LOCAL=1`. The env
    // names still say VIZ because operators already set them; the surface they
    // gate is no longer viz-specific.
    let web_enabled = !matches!(
        std::env::var("KAERU_MCP_UI_ENABLE").ok().as_deref(),
        Some("0" | "false" | "no")
    );
    let account = web_path
        .map(auth::store::AccountStore::open)
        .transpose()?
        .flatten();
    let web_config = account.as_ref().map(auth::store::AccountStore::snapshot);
    let access = settings::web::access_mode(web_config.as_ref(), &mcp_config.auth_token);
    let web_session = auth::session::WebSession::new(account);
    let viz_enabled = web_enabled
        || web_config.as_ref().is_some_and(|cfg| cfg.enabled)
        || matches!(
            std::env::var("KAERU_MCP_VIZ_ENABLE").ok().as_deref(),
            Some("1" | "true" | "yes")
        );
    let viz_csv = |key: &str| -> Vec<String> {
        std::env::var(key)
            .ok()
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let api_config = api::ApiConfig {
        allow: viz_csv("KAERU_MCP_VIZ_INITIATIVES"),
        deny: viz_csv("KAERU_MCP_VIZ_DENY"),
        include_local: matches!(
            std::env::var("KAERU_MCP_VIZ_INCLUDE_LOCAL").ok().as_deref(),
            Some("1" | "true" | "yes")
        ),
        allow_origin: std::env::var("KAERU_MCP_VIZ_ALLOW_ORIGIN")
            .ok()
            .filter(|s| !s.is_empty()),
    };
    let browser = ui::BrowserAuth {
        mount: mcp_config.ui_base_path.clone(),
        auth_enabled: access.enabled,
        session: web_session,
        static_token: access.mcp_token.clone(),
        api: api_config.clone(),
        clouds: server
            .cloud_registry()
            .names()
            .into_iter()
            .map(str::to_owned)
            .collect(),
    };
    let api_router = viz_enabled.then(|| {
        api::router_with_clouds(
            server.store(),
            api_config.clone(),
            server.cloud_registry(),
            share_timeout,
        )
        .layer(axum::middleware::from_fn_with_state(
            browser.clone(),
            ui::api_access,
        ))
    });

    let browser_reads = (web_enabled && browser.mount.prefixed()).then(|| {
        api::browser_read_router(server.store(), api_config, server.cloud_registry()).layer(
            axum::middleware::from_fn_with_state(browser.clone(), ui::api_access),
        )
    });

    let mut session_manager = LocalSessionManager::default();
    // The SDK timer observes transport events rather than active handlers.
    // Managed expiry below waits for application work and response delivery.
    session_manager.session_config.keep_alive = None;

    // Asks once a day whether this binary is behind, and leaves the answer
    // where initialization will hand it to an agent. Spawned: a slow or unreachable
    // GitHub must never delay startup, and a failure is silence (#99).
    update::spawn(server.update_notice(), cancel.child_token());

    let sse_router = sse::router(
        server.clone(),
        cancel.child_token(),
        &mcp_config.sse_path,
        &mcp_config.messages_path,
    );
    // rmcp's Streamable HTTP transport rejects any request whose `Host`
    // header isn't in `allowed_hosts` (default: loopback only) as a
    // DNS-rebinding guard — answering `403 Forbidden: Host header is not
    // allowed`, which clients like Claude Code mislabel as "Needs
    // authentication". When exposed on a routable address the operator
    // must whitelist the host(s) clients use; we keep the loopback
    // defaults so localhost sessions keep working regardless.
    let default_config = StreamableHttpServerConfig::default();
    let mut allowed_hosts = default_config.allowed_hosts.clone();
    allowed_hosts.extend(
        mcp_config
            .allowed_hosts
            .split(',')
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_string),
    );
    tracing::info!(?allowed_hosts, "host allow-list for inbound MCP requests");

    let session_manager = Arc::new(session::BoundedSessionManager::new(
        session_manager,
        mcp_config.max_sessions,
    ));
    session_manager.spawn_idle_reaper(
        Duration::from_secs(mcp_config.keep_alive_secs),
        cancel.child_token(),
    );
    let service = StreamableHttpService::new(
        // Each MCP session reuses the same KaeruServer (and therefore
        // the same Arc<Store> / RocksDB lock); cloning the server is
        // cheap and shares state across sessions.
        move || Ok(server.clone().stateful_http()),
        session_manager.clone(),
        default_config
            .with_allowed_hosts(allowed_hosts)
            .with_legacy_session_mode(true)
            .with_max_request_body_bytes(if mcp_config.max_request_body_bytes == 0 {
                usize::MAX
            } else {
                mcp_config.max_request_body_bytes
            })
            .with_cancellation_token(cancel.child_token()),
    );

    let router = axum::Router::new()
        .nest_service(&mcp_config.mount_path, service)
        .layer(axum::middleware::from_fn_with_state(
            session_manager.clone(),
            session::admit,
        ))
        .merge(sse_router);

    // Authentication is one installation-level choice for MCP, HTTP and UI.
    // A required mode without a token fails closed instead of reopening MCP.
    let auth_enabled = access.enabled;
    let router = if auth_enabled {
        tracing::info!("Authentication enabled for inbound MCP requests");
        router.layer(axum::middleware::from_fn_with_state(
            Arc::<str>::from(access.mcp_token.as_str()),
            auth::require_bearer,
        ))
    } else {
        tracing::info!("Authentication disabled by local configuration");
        router
    };

    let mut router = router;
    if let Some(api_router) = api_router {
        router = router.merge(api_router);
    }
    if web_enabled {
        router = router.merge(ui::router_with_reads(browser, browser_reads));
    } else if auth_enabled {
        router = router.merge(ui::auth_routes(browser));
    }

    // rmcp's Streamable HTTP transport returns `406 Not Acceptable` to any
    // request whose `Accept` header doesn't list BOTH `application/json` and
    // `text/event-stream`. Several MCP clients send only `application/json` —
    // Claude Code's HTTP transport and the `claude mcp list` health check among
    // them — and would never connect. Normalize `Accept` on the MCP mount path
    // so those clients are accepted. Outermost layer: runs before auth and the
    // transport. Other paths (`/sse`, `/graph.json`) are untouched.
    let mount: Arc<str> = Arc::from(mcp_config.mount_path.as_str());
    let router = router.layer(axum::middleware::from_fn_with_state(
        mount,
        normalize_mcp_accept,
    ));
    let router = if mcp_config.diagnostics_interval_secs == 0 {
        router
    } else {
        diagnostics::attach(
            router,
            session_manager,
            Duration::from_secs(mcp_config.diagnostics_interval_secs),
            cancel.child_token(),
        )
    };

    let address = format!("{}:{}", mcp_config.listen_address, mcp_config.listen_port);
    let listener = TcpListener::bind(&address).await?;

    tracing::info!(
        streamable_http = %format!("http://{address}{}", mcp_config.mount_path),
        sse             = %format!("http://{address}{}", mcp_config.sse_path),
        messages        = %format!("http://{address}{}", mcp_config.messages_path),
        "kaeru-mcp listening — point MCP clients here"
    );

    // Serve with graceful shutdown, but bound the drain: long-lived MCP
    // streams (the streamable-HTTP GET channel, legacy SSE) don't always
    // close the instant their sessions are cancelled, so an unbounded
    // graceful shutdown can block until systemd's `TimeoutStopSec` (90s by
    // default) SIGKILLs the daemon. Once shutdown is requested we give
    // in-flight work a short grace window, then force the process to exit.
    let graceful = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown(cancel.clone()))
        .into_future();
    tokio::pin!(graceful);
    tokio::select! {
        res = &mut graceful => {
            res?;
            tracing::info!("kaeru-mcp stopped");
        }
        () = grace_deadline(cancel, SHUTDOWN_GRACE) => {
            tracing::warn!(
                grace_secs = SHUTDOWN_GRACE.as_secs(),
                "shutdown grace window elapsed with connections still open; forcing exit"
            );
        }
    }
    Ok(())
}

/// How long graceful shutdown is allowed to drain in-flight connections
/// after a stop is requested before the daemon forces exit. Kept well under
/// systemd's default `TimeoutStopSec` (90s) so a clean stop never escalates
/// to SIGKILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Waits for either Ctrl-C or SIGTERM, then cancels the rmcp service
/// token so in-flight sessions wind down cleanly. SIGTERM coverage is
/// what makes the daemon usable under systemd / launchd.
async fn shutdown(cancel: CancellationToken) {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to register Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Ctrl-C received"),
        _ = terminate => tracing::info!("SIGTERM received"),
    }
    cancel.cancel();
}

/// Resolves once shutdown has been requested (`cancel` fired) **and** the
/// grace window has elapsed — the backstop that bounds how long the daemon
/// waits for stubborn long-lived connections to drain.
async fn grace_deadline(cancel: CancellationToken, grace: Duration) {
    cancel.cancelled().await;
    tokio::time::sleep(grace).await;
}

/// Rewrites the `Accept` header to `application/json, text/event-stream` on the
/// MCP mount path. rmcp's Streamable HTTP transport answers `406 Not
/// Acceptable` unless the client accepts *both* JSON and an SSE stream; some
/// clients (Claude Code's HTTP transport, the `claude mcp list` health check)
/// send only `application/json` and would never connect. Scoped to `mount` so
/// `/sse` and `/graph.json` pass through unchanged.
async fn normalize_mcp_accept(
    State(mount): State<Arc<str>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.uri().path().starts_with(mount.as_ref()) {
        request.headers_mut().insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
    }
    next.run(request).await
}

/// Whether background hygiene runs, from `KAERU_MCP_HYGIENE_ENABLE`.
///
/// Unset means ON. The variable exists to turn it OFF, which is the inverse of
/// what it meant before 0.7.3 — so it is a named function with tests rather
/// than an inline `matches!`, because silently flipping the sense of an env var
/// a vault already sets is exactly the kind of thing that should fail a test
/// if anyone reverses it again.
fn hygiene_enabled_from(var: Option<&str>) -> bool {
    !matches!(
        var.map(str::trim),
        Some("0") | Some("false") | Some("FALSE") | Some("no") | Some("off")
    )
}

#[cfg(test)]
mod hygiene_flag_tests {
    use super::hygiene_enabled_from;

    /// The change: a daemon nobody configured sweeps. Off meant the fixes that
    /// depend on a pass ever running were silently inert — #75's oversized
    /// `core` never came down, because nothing ever ran to bring it down.
    #[test]
    fn unset_means_on() {
        assert!(hygiene_enabled_from(None));
    }

    /// The variable now exists to opt OUT.
    #[test]
    fn the_documented_off_values_turn_it_off() {
        for v in ["0", "false", "FALSE", "no", "off", " 0 "] {
            assert!(!hygiene_enabled_from(Some(v)), "{v:?} should disable");
        }
    }

    /// A vault that set `=1` under the old opt-in rule keeps working, and says
    /// the same thing it always did.
    #[test]
    fn the_old_opt_in_value_still_means_on() {
        for v in ["1", "true", "TRUE", "yes", ""] {
            assert!(hygiene_enabled_from(Some(v)), "{v:?} should enable");
        }
    }
}

#[cfg(test)]
mod read_trace_tests;
