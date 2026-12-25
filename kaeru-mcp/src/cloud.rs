//! Cloud sharing & recall tools — the local↔cloud bridge.
//!
//! - `policy`  — read / set an initiative's sticky `share_policy` (Gate 1).
//! - `share`   — push a node to the team cloud through both gates.
//! - `cloud_recall` — list what the cloud holds for an initiative (discovery).
//! - `pull`    — materialise a cloud node into the local vault (the recall).
//!
//! `policy` is purely local (no HTTP); the other three talk to `kaeru-cloud`
//! and are async. Sharing is gated: the initiative must permit it
//! (`SharePolicy::permits_share`) and the node must clear the deterministic
//! pre-share secret guard. Both gates fail *safe* — a refusal returns an
//! explanatory message, never a silent push.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaeru_core::api::{EdgeChange, EdgeMirror};
use kaeru_core::guard::scan_public;
use kaeru_core::{
    CloudEdge, EdgeImportResult, EdgeType, Error, GuardHit, Layer, NodeFull, NodeType, Store, Tier,
    Visibility, cloud_links as core_cloud_links, edges_of, get_share_policy, get_visibility,
    initiative_clouds, link_remote_to, local_nodes_for_review, permits_cloud, read_node_full,
    restore_cloud_edges_cancellable, set_visibility, visibilities_of, visibilities_of_cancellable,
};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, from_str, json};
use tokio::task::spawn_blocking;
use tokio::time::{Instant as TokioInstant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::cloud_client::{CloudClient, CloudRegistry};
use crate::utils::{resolve_name_or_id, text, to_mcp, with_initiative};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReason {
    Cancelled,
    TimedOut,
}

#[derive(Clone)]
struct ShareBudget {
    cancel: CancellationToken,
    deadline: Option<Instant>,
}

impl ShareBudget {
    fn new(cancel: CancellationToken, timeout: Option<Duration>) -> Self {
        let deadline = timeout
            .filter(|d| !d.is_zero())
            .and_then(|d| Instant::now().checked_add(d));
        Self { cancel, deadline }
    }

    fn stop_reason(&self) -> Option<StopReason> {
        if self.cancel.is_cancelled() {
            Some(StopReason::Cancelled)
        } else if self.deadline.is_some_and(|d| Instant::now() >= d) {
            Some(StopReason::TimedOut)
        } else {
            None
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop_reason().is_some()
    }

    async fn wait_stop(&self) -> StopReason {
        if let Some(reason) = self.stop_reason() {
            return reason;
        }
        match self.deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => StopReason::Cancelled,
                    () = sleep_until(TokioInstant::from_std(deadline)) => StopReason::TimedOut,
                }
            }
            None => {
                self.cancel.cancelled().await;
                StopReason::Cancelled
            }
        }
    }
}

fn stop_error(
    reason: StopReason,
    node_shared: bool,
    edges_pushed: usize,
    edges_remaining: Option<usize>,
) -> McpError {
    let why = match reason {
        StopReason::Cancelled => "share cancelled",
        StopReason::TimedOut => "share timed out",
    };
    let msg = if let Some(remaining) = edges_remaining {
        format!("{why} after sharing node ({edges_pushed} edge(s) pushed, {remaining} remaining)")
    } else if node_shared {
        format!("{why} after sharing node, before determining which edges to send")
    } else {
        format!("{why} before cloud upload completed")
    };
    McpError::internal_error(
        msg,
        Some(json!({
            "reason": match reason {
                StopReason::Cancelled => "cancelled",
                StopReason::TimedOut => "timeout",
            },
            "node_shared": node_shared,
            "edges_pushed": edges_pushed,
            "edges_remaining": edges_remaining,
        })),
    )
}

enum PrepareShare {
    Refused(String),
    Ready { full: NodeFull, body: Value },
}

enum PostNodeEdges {
    Stopped(StopReason),
    Ready {
        eligible: Vec<(String, String, String, f64)>,
        held_back: usize,
        generation: u64,
    },
}

fn not_configured() -> McpError {
    McpError::internal_error(
        "cloud not configured — set up clouds.toml or KAERU_MCP_CLOUD_URL (and KAERU_MCP_CLOUD_TOKEN)".to_string(),
        None,
    )
}

/// Renders a guard hit as `rule: "fragment"`. The fragment is
/// `GuardHit.matched`, which the guard already truncates for safe display —
/// showing it is what lets a human tell a real secret from a false positive
/// without re-reading the whole body.
fn format_hit(h: &GuardHit) -> String {
    format!("{}: {:?}", h.rule, h.matched)
}

/// Runs both share gates on node `id` and, if they pass, pushes it to the
/// cloud — marking the local copy `shared` only **after** the cloud accepts
/// it (so `shared` always means "is in the cloud"). Returns a human-readable
/// outcome. Shared by the `share` tool and the capture verbs that take
/// `visibility: shared`, so a capture-and-share is a single call.
pub async fn push_to_cloud(
    store: Arc<Store>,
    cloud: &CloudClient,
    id: &str,
    initiative: &str,
    force: bool,
    cancel: CancellationToken,
    timeout: Option<Duration>,
) -> Result<String, McpError> {
    let budget = ShareBudget::new(cancel, timeout);
    push_to_cloud_with_budget(store, cloud, id, initiative, force, budget).await
}

async fn push_to_cloud_with_budget(
    store: Arc<Store>,
    cloud: &CloudClient,
    id: &str,
    initiative: &str,
    force: bool,
    budget: ShareBudget,
) -> Result<String, McpError> {
    if let Some(reason) = budget.stop_reason() {
        return Err(stop_error(reason, false, 0, None));
    }

    let prep_store = store.clone();
    let prep_id = id.to_string();
    let prep_init = initiative.to_string();
    let prep_cloud = cloud.name().to_string();
    let prep_budget = budget.clone();
    let prepared = spawn_blocking(move || -> Result<PrepareShare, McpError> {
        if let Some(reason) = prep_budget.stop_reason() {
            return Err(stop_error(reason, false, 0, None));
        }
        // Gate 1a — may this initiative leave at all?
        let pol = get_share_policy(&prep_store, &prep_init).map_err(to_mcp)?;
        if !pol.permits_share() {
            return Ok(PrepareShare::Refused(format!(
                "not shared: initiative `{prep_init}` is `{}` — run `policy {prep_init} team` to allow.",
                pol.as_str()
            )));
        }

        // Gate 1b — and may it leave to THIS cloud? `team` used to open an
        // initiative to every configured cloud at once, leaving the destination
        // entirely to the caller's argument. That is fine with one cloud and is
        // not a permission model with several of differing trust: a valid cloud
        // name is accepted whatever the initiative, so naming the wrong one is
        // still a way out. An initiative with no list is unrestricted, so this
        // changes nothing until someone asks for it.
        if !permits_cloud(&prep_store, &prep_init, &prep_cloud).map_err(to_mcp)? {
            let allowed = initiative_clouds(&prep_store, &prep_init).map_err(to_mcp)?;
            return Ok(PrepareShare::Refused(format!(
                "not shared: initiative `{prep_init}` may only be shared into {} — not `{prep_cloud}`. \
                 Change it with `policy {prep_init} team --clouds <names>`.",
                allowed
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
            )));
        }

        if let Some(reason) = prep_budget.stop_reason() {
            return Err(stop_error(reason, false, 0, None));
        }

        let full = read_node_full(&prep_store, &prep_id)
            .map_err(to_mcp)?
            .ok_or_else(|| to_mcp(Error::NotFound(format!("node {prep_id} not found at NOW"))))?;

        // Gate 2 — pre-share secret guard over name + body. Use the strict
        // scanner: sharing leaves the machine, so the gate must be at least as
        // strict as the local markdown export (which uses `scan_public`).
        // `properties` joined the payload in #85, so it joins the guard's remit in
        // the same change — a URL or a status registry is content leaving the
        // machine like any other. `tags` are still unscanned; see AGENTS.md.
        let scan_target = format!(
            "{}\n{}\n{}",
            full.name,
            full.body.clone().unwrap_or_default(),
            full.properties
                .as_ref()
                .map(|p| p.to_string())
                .unwrap_or_default()
        );
        let hits = scan_public(&scan_target);
        if !hits.is_empty() && !force {
            let shown: Vec<String> = hits.iter().map(format_hit).collect();
            return Ok(PrepareShare::Refused(format!(
                "not shared: pre-share guard flagged {} secret(s) [{}]. Remove them, or force=true to override.",
                hits.len(),
                shown.join("; ")
            )));
        }

        let body = json!({
            "id": full.id,
            "node_type": full.node_type,
            "tier": full.tier,
            "name": full.name,
            "body": full.body,
            "tags": full.tags,
            "initiative": prep_init,
            "layer": full.layer,
            // A `reference`'s URL and a `board`'s status registry live here. The
            // payload omitted the field entirely, so of 78 references in a live
            // cloud not one carried the link it was cited for (#85).
            "properties": full.properties,
        });
        Ok(PrepareShare::Ready { full, body })
    })
    .await
    .map_err(|e| McpError::internal_error(format!("share prepare task failed: {e}"), None))??;

    let (full, body) = match prepared {
        PrepareShare::Refused(msg) => return Ok(msg),
        PrepareShare::Ready { full, body } => (full, body),
    };

    if let Some(reason) = budget.stop_reason() {
        return Err(stop_error(reason, false, 0, None));
    }
    let (code, resp) = tokio::select! {
        biased;
        outcome = cloud.post_node(&body) => {
            outcome.map_err(|e| McpError::internal_error(format!("cloud POST failed: {e}"), None))?
        }
        reason = budget.wait_stop() => return Err(stop_error(reason, false, 0, None)),
    };

    if !(200..300).contains(&code) {
        return Ok(format!("not shared: cloud rejected ({code}): {resp}"));
    }

    // The cloud accepted the node; always reflect `Visibility::Shared` locally
    // before checking cancellation so local state stays truthful, then resolve
    // eligible neighbour edges in one batched keyed lookup.
    let edge_store = store.clone();
    let node_id = full.id.clone();
    let edge_budget = budget.clone();
    let post_node = spawn_blocking(move || -> Result<PostNodeEdges, McpError> {
        set_visibility(&edge_store, &node_id, Visibility::Shared).map_err(to_mcp)?;
        if let Some(reason) = edge_budget.stop_reason() {
            return Ok(PostNodeEdges::Stopped(reason));
        }

        let generation = edge_store.generation();
        let edges = edges_of(&edge_store, &node_id).map_err(to_mcp)?;
        if let Some(reason) = edge_budget.stop_reason() {
            return Ok(PostNodeEdges::Stopped(reason));
        }
        let others: Vec<String> = edges
            .iter()
            .map(|(src, dst, _, _)| {
                if *src == node_id {
                    dst.clone()
                } else {
                    src.clone()
                }
            })
            .filter(|other| other != &node_id)
            .collect();
        let visibilities =
            match visibilities_of_cancellable(&edge_store, &others, || edge_budget.is_stopped()) {
                Ok(vis) => vis,
                Err(_) if edge_budget.is_stopped() => {
                    return Ok(PostNodeEdges::Stopped(
                        edge_budget.stop_reason().unwrap_or(StopReason::Cancelled),
                    ));
                }
                Err(err) => return Err(to_mcp(err)),
            };

        let mut eligible = Vec::new();
        let mut held_back = 0;
        for edge in edges {
            let other = if edge.0 == node_id { &edge.1 } else { &edge.0 };
            let shared =
                other == &node_id || visibilities.get(other).copied() == Some(Visibility::Shared);
            if shared {
                eligible.push(edge);
            } else {
                held_back += 1;
            }
        }
        Ok(PostNodeEdges::Ready {
            eligible,
            held_back,
            generation,
        })
    })
    .await
    .map_err(|e| McpError::internal_error(format!("share edge lookup task failed: {e}"), None))??;

    let (eligible, mut held_back, generation) = match post_node {
        PostNodeEdges::Stopped(reason) => return Err(stop_error(reason, true, 0, None)),
        PostNodeEdges::Ready {
            eligible,
            held_back,
            generation,
        } => (eligible, held_back, generation),
    };

    // Push edges to/from already-shared neighbours so the cloud keeps the
    // graph structure, not just the nodes. An edge whose other endpoint is
    // still local is skipped — it gets pushed when that endpoint is shared.
    let mut edges_pushed = 0;
    let mut rejected: Vec<String> = Vec::new();
    for (idx, (src, dst, edge_type, weight)) in eligible.iter().enumerate() {
        if let Some(reason) = budget.stop_reason() {
            return Err(stop_error(
                reason,
                true,
                edges_pushed,
                Some(eligible.len() - idx),
            ));
        }
        // The visibility batch is valid until a write commits. Revalidate
        // endpoints after an intervening write before sending another edge.
        if store.generation() != generation {
            let store = store.clone();
            let endpoints = [src.clone(), dst.clone()];
            let shared = spawn_blocking(move || {
                endpoints
                    .iter()
                    .all(|id| get_visibility(&store, id).is_ok_and(|v| v == Visibility::Shared))
            })
            .await
            .map_err(|e| {
                McpError::internal_error(format!("share visibility check failed: {e}"), None)
            })?;
            if !shared {
                held_back += 1;
                continue;
            }
        }
        let ebody = json!({ "src": src, "dst": dst, "edge_type": edge_type, "weight": weight });
        let (ecode, eresp) = tokio::select! {
            biased;
            reason = budget.wait_stop() => {
                return Err(stop_error(
                    reason,
                    true,
                    edges_pushed,
                    Some(eligible.len() - idx),
                ));
            }
            outcome = cloud.post_edge(&ebody) => {
                outcome.map_err(|e| {
                    McpError::internal_error(
                        format!("cloud POST edge failed: {e}"),
                        Some(json!({
                            "node_shared": true,
                            "edges_pushed": edges_pushed,
                            "edges_remaining": eligible.len() - idx,
                        })),
                    )
                })?
            }
        };
        if (200..300).contains(&ecode) {
            edges_pushed += 1;
        } else {
            // A non-2xx used to just skip the increment, so an edge the cloud
            // refused looked exactly like an edge that was never eligible.
            rejected.push(format!("{edge_type} ({ecode}): {}", first_line(&eresp)));
        }
    }

    Ok(format!(
        "shared `{}` → cloud (id {}){}",
        full.name,
        full.id,
        edge_outcome(edges_pushed, held_back, &rejected)
    ))
}

/// The edge half of a share result, always stated.
///
/// It used to be printed only when at least one edge went up, so a share that
/// carried the node's whole neighbourhood and a share that carried a bare node
/// produced byte-identical lines — and since `visibility=shared` at capture
/// runs when the node has no edges at all, the silent case was the common one
/// (#85).
fn edge_outcome(pushed: usize, held_back: usize, rejected: &[String]) -> String {
    let mut parts = Vec::new();
    parts.push(format!("+{pushed} edge(s)"));
    if held_back > 0 {
        parts.push(format!(
            "{held_back} held back, other endpoint not shared — re-run `share` on this node once              it is"
        ));
    }
    if !rejected.is_empty() {
        parts.push(format!(
            "{} REJECTED: {}",
            rejected.len(),
            rejected.join("; ")
        ));
    }
    format!(" ({})", parts.join(" · "))
}

/// First line of a response body, capped — enough to see why a push failed
/// without pasting a page of HTML into a tool result.
fn first_line(body: &str) -> String {
    let line = body.lines().next().unwrap_or("").trim();
    if line.chars().count() > 120 {
        format!("{}…", line.chars().take(120).collect::<String>())
    } else {
        line.to_string()
    }
}

/// Mirrors a committed edit only when both endpoints are already shared.
/// A failure is supplementary: the local mutation remains committed.
pub async fn propagate_edge(
    store: Arc<Store>,
    clouds: &CloudRegistry,
    cloud_name: Option<&str>,
    edge: &EdgeMirror,
    initiative: &str,
    cancel: CancellationToken,
) -> Result<(), String> {
    if clouds.is_empty() {
        return Ok(());
    }
    if cancel.is_cancelled() {
        return Err("edge mirror cancelled".into());
    }
    let check_store = store.clone();
    let check_from = edge.from.clone();
    let check_to = edge.to.clone();
    let check_cancel = cancel.clone();
    let shared = spawn_blocking(move || -> Result<bool, String> {
        if check_cancel.is_cancelled() {
            return Err("edge mirror cancelled".into());
        }
        let vis = visibilities_of(&check_store, &[check_from.clone(), check_to.clone()])
            .map_err(|e| e.to_string())?;
        Ok(vis.get(&check_from).copied() == Some(Visibility::Shared)
            && vis.get(&check_to).copied() == Some(Visibility::Shared))
    })
    .await
    .map_err(|e| format!("edge mirror task failed: {e}"))??;
    if !shared {
        return Ok(());
    }
    let cloud = clouds.resolve(cloud_name)?;
    let policy_store = store;
    let policy_init = initiative.to_string();
    let policy_cloud = cloud.name().to_string();
    let policy_cancel = cancel.clone();
    let permitted = spawn_blocking(move || -> Result<bool, String> {
        if policy_cancel.is_cancelled() {
            return Err("edge mirror cancelled".into());
        }
        let allows = get_share_policy(&policy_store, &policy_init)
            .map_err(|e| e.to_string())?
            .permits_share()
            && permits_cloud(&policy_store, &policy_init, &policy_cloud)
                .map_err(|e| e.to_string())?;
        Ok(allows)
    })
    .await
    .map_err(|e| format!("edge mirror task failed: {e}"))??;
    if !permitted {
        return Err(format!(
            "{initiative} no longer permits sharing to cloud `{}`",
            cloud.name()
        ));
    }
    let mut body = json!({"src":edge.from,"dst":edge.to,"edge_type":edge.edge_type.as_str()});
    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err("edge mirror cancelled".into()),
        res = async {
            match edge.change {
                EdgeChange::Upsert(weight) => {
                    body["weight"] = json!(weight);
                    cloud.post_edge(&body).await
                }
                EdgeChange::Retract => cloud.delete_edge(&body).await,
            }
        } => res.map_err(|e| format!("cloud `{}`: {e}", cloud.name()))?,
    };
    if (200..300).contains(&outcome.0) {
        Ok(())
    } else {
        Err(format!(
            "cloud `{}` returned {}: {}",
            cloud.name(),
            outcome.0,
            first_line(&outcome.1)
        ))
    }
}

/// Initiative names out of a cloud's `GET /api/v1/initiatives` payload.
/// Best-effort: a shape we do not recognise yields nothing rather than an
/// error, since this only ever enriches a message.
fn initiative_names(body: &str) -> Vec<String> {
    from_str::<Value>(body)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|it| {
            it.get("name")
                .or_else(|| it.get("initiative"))
                .and_then(|x| x.as_str())
                .map(String::from)
        })
        .collect()
}

/// Shares an existing node by name/id to the team cloud (both gates → push).
pub async fn share(
    store: Arc<Store>,
    cloud: Option<&CloudClient>,
    name: &str,
    initiative: &str,
    force: bool,
    cancel: CancellationToken,
    timeout: Option<Duration>,
) -> Result<CallToolResult, McpError> {
    let cloud = cloud.ok_or_else(not_configured)?;
    let budget = ShareBudget::new(cancel, timeout);
    if let Some(reason) = budget.stop_reason() {
        return Err(stop_error(reason, false, 0, None));
    }
    let resolve_store = store.clone();
    let resolve_init = initiative.to_string();
    let resolve_name = name.to_string();
    let resolve_budget = budget.clone();
    let id = spawn_blocking(move || -> Result<String, McpError> {
        if let Some(reason) = resolve_budget.stop_reason() {
            return Err(stop_error(reason, false, 0, None));
        }
        with_initiative(&resolve_store, Some(&resolve_init), || {
            if let Some(reason) = resolve_budget.stop_reason() {
                return Err(stop_error(reason, false, 0, None));
            }
            resolve_name_or_id(&resolve_store, &resolve_name)
        })
    })
    .await
    .map_err(|e| McpError::internal_error(format!("share resolve task failed: {e}"), None))??;
    let msg = push_to_cloud_with_budget(store, cloud, &id, initiative, force, budget).await?;
    Ok(text(&msg))
}

/// Lists the initiatives a cloud holds, with node counts.
///
/// The REST endpoint always existed and nothing on the agent's surface reached
/// it, so in a real session the answer to "what's in the cloud?" was the agent
/// shelling out to `curl` against kaeru's own API — and the user asking why it
/// wasn't using kaeru. A tool that exists in the transport but not in the verb
/// set is a tool the agent has to work around.
///
/// Not to be confused with `clouds`, which lists the clouds this daemon can
/// reach. This lists what is *inside* one of them.
pub async fn cloud_initiatives(
    store: &Store,
    cloud: Option<&CloudClient>,
) -> Result<CallToolResult, McpError> {
    let cloud = cloud.ok_or_else(not_configured)?;
    let (code, resp) = cloud
        .list_initiatives()
        .await
        .map_err(|e| McpError::internal_error(format!("cloud list failed: {e}"), None))?;
    if !(200..300).contains(&code) {
        return Ok(text(&format!(
            "cloud `{}`: list failed ({code}): {resp}",
            cloud.name()
        )));
    }
    let items = from_str::<Value>(&resp)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    store.record_read_trace(
        "cloud_initiatives",
        vec![],
        items
            .iter()
            .filter_map(|it| it.get("name")?.as_str().map(str::to_owned))
            .collect(),
    );
    if items.is_empty() {
        return Ok(text(&format!(
            "cloud `{}` holds no initiatives yet.",
            cloud.name()
        )));
    }
    let mut out = format!("cloud `{}` ({} initiatives):\n", cloud.name(), items.len());
    for it in &items {
        let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let nodes = it.get("nodes").and_then(|x| x.as_u64()).unwrap_or(0);
        out.push_str(&format!("  - {name} — {nodes} shared node(s)\n"));
    }
    out.push_str(
        "\n↳ `cloud_recall <initiative>` lists or searches one; an initiative here is \
         independent of the local one with the same name.",
    );
    Ok(text(&out))
}

/// Withdraws a node from a cloud and returns it to `local`.
///
/// `share` had no inverse at all, which made every mistake permanent: a node
/// sent to the wrong cloud, a body the pre-share guard should have caught, an
/// experiment that should never have left the machine. The only removal the
/// cloud offered was deleting the whole initiative around it.
///
/// Both halves run, and the local half runs even if the remote one fails: a
/// node still marked `shared` locally while the cloud no longer holds it would
/// make `revise` promise a re-share that has nothing to update, and the local
/// vault is the copy the agent actually reads. The result says plainly which
/// halves happened.
pub async fn unshare(
    store: &Store,
    cloud: Option<&CloudClient>,
    name: &str,
    initiative: &str,
) -> Result<CallToolResult, McpError> {
    let cloud = cloud.ok_or_else(not_configured)?;
    let id = with_initiative(store, Some(initiative), || resolve_name_or_id(store, name))?;

    let remote = cloud.delete_node(&id).await;
    with_initiative(store, Some(initiative), || {
        set_visibility(store, &id, Visibility::Local).map_err(to_mcp)
    })?;

    let msg = match remote {
        Ok((code, _)) if (200..300).contains(&code) => format!(
            "unshared: {name} — retracted from cloud `{}` and marked local again.\n\
             ↳ the cloud keeps its history: a read at a past moment still sees it, but \
             `cloud_recall` and the listings do not.",
            cloud.name()
        ),
        Ok((code, body)) => format!(
            "unshared LOCALLY only: {name} is marked local again, but cloud `{}` answered \
             {code} — {body}\n↳ the cloud may still serve it; retry `unshare` once the cloud \
             is reachable.",
            cloud.name()
        ),
        Err(e) => format!(
            "unshared LOCALLY only: {name} is marked local again, but cloud `{}` was \
             unreachable — {e}\n↳ the cloud may still serve it; retry `unshare` when it is back.",
            cloud.name()
        ),
    };
    Ok(text(&msg))
}

/// Lists the shared nodes the cloud holds for an initiative — discovery
/// before `pull`.
pub async fn cloud_recall(
    store: &Store,
    cloud: Option<&CloudClient>,
    initiative: &str,
    id: Option<&str>,
    query: Option<&str>,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<CallToolResult, McpError> {
    /// Page size when the caller does not choose one. Deliberately smaller
    /// than the server's own default: this output lands in a context window.
    const DEFAULT_LIMIT: usize = 25;

    let cloud = cloud.ok_or_else(not_configured)?;
    if let Some(node_id) = id {
        let (code, resp) = cloud
            .get_node_in_initiative(initiative, node_id)
            .await
            .map_err(|e| McpError::internal_error(format!("cloud GET failed: {e}"), None))?;
        if code == 404 {
            return Ok(text(&format!(
                "cloud `{}`: has no node {node_id}",
                cloud.name()
            )));
        }
        if !(200..300).contains(&code) {
            return Ok(text(&format!(
                "cloud `{}`: GET failed ({code}): {resp}",
                cloud.name()
            )));
        }
        let v: Value = serde_json::from_str(&resp)
            .map_err(|e| McpError::internal_error(format!("bad cloud response: {e}"), None))?;
        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let nt = v.get("node_type").and_then(|x| x.as_str()).unwrap_or("");
        let tier = v.get("tier").and_then(|x| x.as_str()).unwrap_or("");
        let layer = v.get("layer").and_then(|x| x.as_str()).unwrap_or("");
        let body = v.get("body").and_then(|x| x.as_str()).unwrap_or("");
        let tags: Vec<String> = v
            .get("tags")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let properties_line = v
            .get("properties")
            .filter(|p| !p.is_null())
            .map(|p| format!("\nproperties: {p}"))
            .unwrap_or_default();
        let tag_line = if tags.is_empty() {
            String::new()
        } else {
            format!("\ntags: {}", tags.join(", "))
        };
        store.record_read_trace(
            "cloud_recall",
            vec![node_id.into()],
            vec![initiative.into()],
        );
        return Ok(text(&format!(
            "cloud `{}` · `{initiative}`: node {node_id} (read-only, not imported)\n\
             name: {name}\ntype: {nt} · tier: {tier} · layer: {layer}{tag_line}{properties_line}\n\n{body}\n\n\
             ⤷ `pull {node_id} {initiative}` materialises it locally with edges.",
            cloud.name()
        )));
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let offset = offset.unwrap_or(0);

    let (code, resp) = cloud
        .list_initiative(initiative, limit, offset, query)
        .await
        .map_err(|e| McpError::internal_error(format!("cloud list failed: {e}"), None))?;
    if !(200..300).contains(&code) {
        return Ok(text(&format!(
            "cloud `{}`: list failed ({code}): {resp}",
            cloud.name()
        )));
    }

    let arr: Value = from_str(&resp)
        .map_err(|e| McpError::internal_error(format!("bad cloud response: {e}"), None))?;
    let items = arr.as_array().cloned().unwrap_or_default();

    // The true total comes from the initiative listing, which already carries
    // per-initiative counts — so a bounded page can still report honestly how
    // much there is, without changing the listing's response shape.
    let total = cloud
        .list_initiatives()
        .await
        .ok()
        .filter(|(code, _)| (200..300).contains(code))
        .and_then(|(_, body)| initiative_total(&body, initiative));

    if items.is_empty() {
        store.record_read_trace("cloud_recall", vec![], vec![initiative.into()]);
        // "Empty" and "not here" used to read identically, which in a
        // multi-cloud setup is the difference between "nobody has shared
        // anything" and "you asked the wrong cloud".
        if let Some(q) = query {
            return Ok(text(&format!(
                "cloud `{}` · `{initiative}`: nothing matching {q:?}{}. \
                 Drop `query` to list everything shared.",
                cloud.name(),
                total
                    .map(|t| format!(" (of {t} shared)"))
                    .unwrap_or_default()
            )));
        }
        if offset > 0 {
            return Ok(text(&format!(
                "cloud `{}` · `{initiative}`: no nodes past offset {offset}{}.",
                cloud.name(),
                total.map(|t| format!(" (total {t})")).unwrap_or_default()
            )));
        }
        let known = cloud
            .list_initiatives()
            .await
            .ok()
            .and_then(|(code, body)| (200..300).contains(&code).then(|| initiative_names(&body)));
        let tail = match known {
            Some(names) if !names.iter().any(|n| n == initiative) => {
                let listed = if names.is_empty() {
                    "it holds none at all".to_string()
                } else {
                    format!("it holds: {}", names.join(", "))
                };
                format!(
                    " — in fact cloud `{}` has no initiative by that name; {listed}.",
                    cloud.name()
                )
            }
            _ => String::new(),
        };
        return Ok(text(&format!(
            "cloud `{}`: initiative `{initiative}` has no shared nodes yet{tail}",
            cloud.name()
        )));
    }

    let shown = items.len();
    let scope = query
        .map(|q| format!(" matching {q:?}"))
        .unwrap_or_default();
    let header = match total {
        // With a query the total is the initiative's, not the match count —
        // say which, rather than implying the filter found that many.
        Some(t) if query.is_some() => format!(
            "cloud `{}` · `{initiative}`{scope} ({shown} shown, of {t} shared):\n",
            cloud.name()
        ),
        Some(t) => format!(
            "cloud `{}` · `{initiative}` ({}–{} of {t}):\n",
            cloud.name(),
            offset + 1,
            offset + shown
        ),
        None => format!(
            "cloud `{}` · `{initiative}`{scope} ({shown} shared, from {offset}):\n",
            cloud.name()
        ),
    };
    let mut out = header;
    for it in &items {
        let id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
        let nt = it.get("node_type").and_then(|x| x.as_str()).unwrap_or("");
        let nm = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
        out.push_str(&format!("  - {nm} ({nt}) — {id}\n"));
        if let Some(e) = it.get("body_excerpt").and_then(|x| x.as_str()) {
            out.push_str(&format!("    {e}\n"));
        }
    }

    // Never truncate silently: say a page ended and how to ask for the next.
    let more = match total {
        Some(t) if offset + shown < t => Some(t - offset - shown),
        _ => (shown == limit).then_some(0),
    };
    if let Some(rest) = more {
        let rest = if rest > 0 {
            format!("{rest} more")
        } else {
            "more".to_string()
        };
        out.push_str(&format!(
            "\n↳ {rest} — next page: `cloud_recall {initiative}{} --offset {} --limit {limit}`.",
            query.map(|q| format!(" --query {q:?}")).unwrap_or_default(),
            offset + shown
        ));
    }
    out.push_str("\n↳ `pull <id> <initiative>` materialises one locally.");
    store.record_read_trace(
        "cloud_recall",
        items
            .iter()
            .filter_map(|it| it.get("id")?.as_str().map(str::to_owned))
            .collect(),
        vec![initiative.into()],
    );
    Ok(text(&out))
}

/// A named initiative's node count out of `GET /api/v1/initiatives`.
fn initiative_total(body: &str, initiative: &str) -> Option<usize> {
    from_str::<Value>(body)
        .ok()?
        .as_array()?
        .iter()
        .find(|it| it.get("name").and_then(|x| x.as_str()) == Some(initiative))
        .and_then(|it| it.get("nodes").and_then(|x| x.as_u64()))
        .map(|n| n as usize)
}

/// Pulls a shared node from the cloud into the local vault by id — the
/// recall mechanism. Materialises it under the same id, attached to the
/// given initiative, so it joins the local working graph.
pub async fn pull(
    store: Arc<Store>,
    cloud: Option<&CloudClient>,
    id: &str,
    initiative: &str,
    cancel: CancellationToken,
) -> Result<CallToolResult, McpError> {
    let cloud = cloud.ok_or_else(not_configured)?;
    let check_cancelled = || {
        if cancel.is_cancelled() {
            Err(McpError::internal_error(
                "pull cancelled before node import",
                None,
            ))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;

    let (code, resp) = cloud
        .get_node(id)
        .await
        .map_err(|e| McpError::internal_error(format!("cloud GET failed: {e}"), None))?;
    if code == 404 {
        return Ok(text(&format!("cloud has no node {id}")));
    }
    if !(200..300).contains(&code) {
        return Ok(text(&format!("cloud GET failed ({code}): {resp}")));
    }

    let v: Value = serde_json::from_str(&resp)
        .map_err(|e| McpError::internal_error(format!("bad cloud response: {e}"), None))?;
    let node_type_s = v.get("node_type").and_then(|x| x.as_str()).unwrap_or("");
    let tier_s = v.get("tier").and_then(|x| x.as_str()).unwrap_or("");
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let body = v.get("body").and_then(|x| x.as_str()).map(String::from);
    let tags: Vec<String> = v
        .get("tags")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|t| t.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    // Preserve the cloud node's layer so pull keeps its recall priority.
    let layer = v
        .get("layer")
        .and_then(|x| x.as_str())
        .map(|s| Layer::from_str(s).unwrap_or_default())
        .unwrap_or_default();

    let node_type = NodeType::from_str(node_type_s).map_err(to_mcp)?;
    let tier = Tier::from_str(tier_s).map_err(to_mcp)?;
    // A cloud too old to send the field sends nothing, and `None` tells
    // `upsert_node` to keep whatever is local rather than clear it. That
    // ordering matters: the destructive case was pulling a `cite` to refresh
    // it and losing the URL it was cited for (#85).
    let properties = v.get("properties").filter(|p| !p.is_null()).cloned();
    check_cancelled()?;
    let write_cancel = cancel.clone();
    let write_store = store.clone();
    let write_id = id.to_string();
    let write_init = initiative.to_string();
    let write_name = name.clone();
    tokio::task::spawn_blocking(move || {
        write_store.scoped(Some(&write_init), |s| {
            if write_cancel.is_cancelled() {
                return Err(Error::Invalid("pull cancelled before node import".into()));
            }
            kaeru_core::upsert_node(
                s,
                &write_id,
                node_type,
                tier,
                &write_name,
                body.as_deref(),
                &tags,
                Some(&write_init),
                Visibility::Shared,
                layer,
                properties.as_ref(),
            )
        })
    })
    .await
    .map_err(|e| McpError::internal_error(format!("node import task failed: {e}"), None))?
    .map_err(to_mcp)?;

    // Restore this node's incident edges whose endpoints are local. Pulling
    // more nodes fills in more edges; a not-yet-pulled endpoint is skipped.
    let rebuilt = recreate_local_edges(store, cloud, initiative, id, cancel)
        .await
        .map_err(|e| {
            McpError::internal_error(
                format!(
                    "cloud `{}`: node imported, but edge restore failed: {}",
                    cloud.name(),
                    e.message
                ),
                Some(serde_json::json!({ "node_imported": true })),
            )
        })?;
    let mut edge_parts = vec![format!("+{} edge(s) linked", rebuilt.linked)];
    if rebuilt.kept > 0 {
        edge_parts.push(format!("{} already local, left as they are", rebuilt.kept));
    }
    let edge_note = format!(" ({})", edge_parts.join(" · "));

    Ok(text(&format!(
        "pulled `{name}` from cloud into local initiative `{initiative}` (id {id}){edge_note}"
    )))
}

/// Fetch the cloud graph once, then delegate bounded node-local work to core.
async fn recreate_local_edges(
    store: Arc<Store>,
    cloud: &CloudClient,
    initiative: &str,
    target: &str,
    cancel: CancellationToken,
) -> Result<EdgeImportResult, McpError> {
    let (code, resp) = cloud.list_edges(initiative).await.map_err(|e| {
        McpError::internal_error(
            format!("cloud `{}` list edges failed: {e}", cloud.name()),
            None,
        )
    })?;
    if !(200..300).contains(&code) {
        return Err(McpError::internal_error(
            format!(
                "node imported, but cloud `{}` edge restore failed ({code})",
                cloud.name()
            ),
            None,
        ));
    }
    let items: Vec<Value> = serde_json::from_str(&resp)
        .map_err(|e| McpError::internal_error(format!("invalid cloud edge list: {e}"), None))?;
    let edges: Vec<CloudEdge> = items
        .iter()
        .filter_map(|v| {
            Some((
                v.get("src")?.as_str()?.into(),
                v.get("dst")?.as_str()?.into(),
                v.get("edge_type")?.as_str()?.into(),
                v.get("weight").and_then(Value::as_f64).unwrap_or(1.0),
            ))
        })
        .collect();
    let initiative = initiative.to_string();
    let target = target.to_string();
    tokio::task::spawn_blocking(move || {
        restore_cloud_edges_cancellable(&store, &initiative, &target, &edges, || {
            cancel.is_cancelled()
        })
    })
    .await
    .map_err(|e| McpError::internal_error(format!("edge import task failed: {e}"), None))?
    .map_err(to_mcp)
}

/// Creates a soft link from a local node to a cloud node by id — a reference
/// without copying. Purely local; the dst is resolved later via
/// `cloud_links`. `cloud_name` (when given) records which cloud the dst lives
/// in (`dst_store = cloud:<name>`) and must be a configured cloud; omit it
/// for the default cloud.
pub fn link_cloud(
    store: &Store,
    clouds: &CloudRegistry,
    name: &str,
    cloud_id: &str,
    edge_type_str: &str,
    cloud_name: Option<&str>,
    initiative: &str,
) -> Result<CallToolResult, McpError> {
    // Refuse to bake a name we can't resolve later — that would dangle.
    if let Some(cn) = cloud_name
        && !clouds.contains(cn)
    {
        return Ok(text(&format!(
            "unknown cloud `{cn}` — configured: [{}]",
            clouds.names().join(", ")
        )));
    }
    with_initiative(store, Some(initiative), || {
        let edge: EdgeType = edge_type_str.parse().map_err(to_mcp)?;
        let src = resolve_name_or_id(store, name)?;
        link_remote_to(store, &src, &cloud_id.to_string(), edge, cloud_name).map_err(to_mcp)?;
        let tag = cloud_name
            .map(|n| format!("cloud:{n}:"))
            .unwrap_or_else(|| "cloud:".to_string());
        Ok(text(&format!(
            "soft-linked `{name}` -[{}]-> {tag}{cloud_id}",
            edge.as_str()
        )))
    })
}

/// Resolves a node's cloud soft links — fetches each linked cloud node and
/// shows it. The lazy-resolution path for soft links; each link is routed to
/// the cloud it was created against (multi-cloud aware).
pub async fn cloud_links(
    store: &Store,
    clouds: &CloudRegistry,
    name: &str,
    initiative: &str,
) -> Result<CallToolResult, McpError> {
    if clouds.is_empty() {
        return Err(not_configured());
    }

    let links = with_initiative(store, Some(initiative), || {
        let id = resolve_name_or_id(store, name)?;
        core_cloud_links(store, &id).map_err(to_mcp)
    })?;

    if links.is_empty() {
        store.record_read_trace("cloud_links", vec![], vec![initiative.into()]);
        return Ok(text(&format!("`{name}` has no cloud soft links")));
    }

    let mut out = format!("cloud soft links of `{name}` ({}):\n", links.len());
    let mut delivered_ids = Vec::new();
    for (edge_type, cloud_name, dst) in &links {
        // Display tag: cloud:dst for the default, cloud:<name>:dst otherwise.
        let tag = cloud_name
            .as_deref()
            .map(|n| format!("cloud:{n}:{dst}"))
            .unwrap_or_else(|| format!("cloud:{dst}"));
        let Some(client) = clouds.get(cloud_name.as_deref()) else {
            out.push_str(&format!(
                "  -[{edge_type}]-> {tag} (unresolved — cloud `{}` not configured)\n",
                cloud_name.as_deref().unwrap_or("default")
            ));
            continue;
        };
        match client.get_node(dst).await {
            Ok((200..=299, body)) => {
                let v: Value = from_str(&body).unwrap_or(Value::Null);
                if v.get("name").and_then(Value::as_str).is_some() {
                    delivered_ids.push(dst.clone());
                }
                let nm = v.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                let nt = v.get("node_type").and_then(|x| x.as_str()).unwrap_or("?");
                out.push_str(&format!("  -[{edge_type}]-> {nm} ({nt}) — {tag}\n"));
            }
            Ok((code, _)) => {
                out.push_str(&format!("  -[{edge_type}]-> {tag} (unresolved, {code})\n"));
            }
            Err(e) => {
                out.push_str(&format!("  -[{edge_type}]-> {tag} (error: {e})\n"));
            }
        }
    }
    store.record_read_trace("cloud_links", delivered_ids, vec![initiative.into()]);
    Ok(text(&out))
}

/// Batch sync-review: splits a team initiative's still-`local` nodes into
/// PROPOSE SHARE (guard-clean) vs KEEP LOCAL (secret-guard flagged). Review
/// once, then `share` the approved ones — low-friction periodic sharing
/// instead of a decision per capture. Purely local; proposes, never pushes.
pub fn sync_review(store: &Store, initiative: &str) -> Result<CallToolResult, McpError> {
    let pol = get_share_policy(store, initiative).map_err(to_mcp)?;
    if !pol.permits_share() {
        store.record_read_trace("sync_review", vec![], vec![initiative.into()]);
        return Ok(text(&format!(
            "initiative `{initiative}` is `{}` — nothing to sync. \
             Run `policy {initiative} team` to enable sharing.",
            pol.as_str()
        )));
    }

    let locals = local_nodes_for_review(store, initiative).map_err(to_mcp)?;
    if locals.is_empty() {
        store.record_read_trace("sync_review", vec![], vec![initiative.into()]);
        return Ok(text(&format!(
            "`{initiative}`: no local nodes to review (all shared, or empty)"
        )));
    }

    let mut propose: Vec<&NodeFull> = Vec::new();
    let mut keep: Vec<(&NodeFull, Vec<String>)> = Vec::new();
    for n in &locals {
        let target = format!(
            "{}\n{}\n{}",
            n.name,
            n.body.clone().unwrap_or_default(),
            n.properties
                .as_ref()
                .map(|p| p.to_string())
                .unwrap_or_default()
        );
        // Strict scanner — the share gate must be ≥ the export gate (see `share`).
        let hits = scan_public(&target);
        if hits.is_empty() {
            propose.push(n);
        } else {
            // Rule id + the matched fragment (already truncated by the
            // guard for safe display) — without the fragment a false
            // positive can't be recognised without re-reading the body.
            keep.push((n, hits.iter().map(format_hit).collect()));
        }
    }

    let mut out = format!(
        "sync review — initiative `{initiative}` ({} local node(s)):\n\n",
        locals.len()
    );
    out.push_str(&format!(
        "PROPOSE SHARE ({}) — guard-clean, candidate team knowledge:\n",
        propose.len()
    ));
    for n in &propose {
        out.push_str(&format!("  - {} ({}) — {}\n", n.name, n.node_type, n.id));
    }
    out.push_str(&format!(
        "\nKEEP LOCAL ({}) — secret guard flagged:\n",
        keep.len()
    ));
    for (n, hits) in &keep {
        out.push_str(&format!(
            "  - {} ({}) — {} [{}]\n",
            n.name,
            n.node_type,
            n.id,
            hits.join("; ")
        ));
    }
    out.push_str(
        "\nReview the PROPOSE list, then `share <name> <initiative>` the ones you approve.",
    );
    store.record_read_trace(
        "sync_review",
        locals.iter().map(|n| n.id.clone()).collect(),
        vec![initiative.into()],
    );
    Ok(text(&out))
}

#[cfg(test)]
mod cloud_read_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use axum::extract::{Path, Query};
    use axum::http::StatusCode;
    use axum::{Json, Router, routing::get};
    use kaeru_core::{Store, read_node_full, recall_id_by_name};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::{cloud_recall, pull};
    use crate::cloud_client::CloudClient;

    #[tokio::test]
    async fn full_cloud_membership_pages_and_fails_closed() {
        let app = Router::new()
            .route("/api/v1/nodes/{id}", get(|Path(id): Path<String>| async move {
                Json(json!({"id": if id == "wrong-id" { "another-id" } else { &id },
                    "name": "same name", "body": "private full body"}))
            }))
            .route("/api/v1/initiatives/{initiative}/nodes", get(
                |Path(init): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q.get("q").map(String::as_str), Some("same name"));
                    assert_eq!(q.get("limit").map(String::as_str), Some("500"));
                    let offset = q.get("offset").unwrap().parse::<usize>().unwrap();
                    match init.as_str() {
                        "alpha / β?#" if offset == 0 => Json(json!((0..500).map(|i| json!({"id":format!("other-{i}")})).collect::<Vec<_>>())),
                        "alpha / β?#" => { assert_eq!(offset, 500); Json(json!([{"id":"node-a"}])) },
                        "malformed" => Json(json!({"not":"a list"})),
                        _ => Json(json!([])),
                    }
                }
            ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cloud = CloudClient::new("test".into(), format!("http://{addr}"), String::new());
        let (status, body) = cloud
            .get_node_in_initiative("alpha / β?#", "node-a")
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert!(body.contains("private full body"));
        let (status, body) = cloud
            .get_node_in_initiative("beta", "node-a")
            .await
            .unwrap();
        assert_eq!(status, 404);
        assert!(!body.contains("private full body"));
        assert!(
            cloud
                .get_node_in_initiative("malformed", "node-a")
                .await
                .is_err()
        );
        assert!(
            cloud
                .get_node_in_initiative("alpha", "wrong-id")
                .await
                .is_err()
        );
        task.abort();
    }

    #[tokio::test]
    async fn cancelled_pull_never_imports_and_edge_failure_reports_partial_write() {
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let app = Router::new()
            .route(
                "/api/v1/nodes/{id}",
                get(move |Path(id): Path<String>| {
                    let cancel = server_cancel.clone();
                    async move {
                        if id == "cancel-during-get" {
                            cancel.cancel();
                        }
                        Json(
                            json!({"id":id,"name":id,"node_type":"reference", "tier":"archival",
                        "layer":"hot","body":"full body","tags":[]}),
                        )
                    }
                }),
            )
            .route(
                "/api/v1/initiatives/alpha/edges",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cloud = CloudClient::new("test".into(), format!("http://{addr}"), String::new());
        let store = Arc::new(Store::open_in_memory().unwrap());
        let pre_cancel = CancellationToken::new();
        pre_cancel.cancel();
        assert!(
            pull(
                store.clone(),
                Some(&cloud),
                "pre-cancelled",
                "alpha",
                pre_cancel
            )
            .await
            .is_err()
        );
        assert!(
            pull(
                store.clone(),
                Some(&cloud),
                "cancel-during-get",
                "alpha",
                cancel
            )
            .await
            .is_err()
        );
        assert!(
            read_node_full(&store, &"pre-cancelled".into())
                .unwrap()
                .is_none()
        );
        assert!(
            read_node_full(&store, &"cancel-during-get".into())
                .unwrap()
                .is_none()
        );
        let err = pull(
            store.clone(),
            Some(&cloud),
            "partial",
            "alpha",
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.data.unwrap()["node_imported"], true);
        assert!(err.message.contains("node imported"));
        assert!(read_node_full(&store, &"partial".into()).unwrap().is_some());
        task.abort();
    }

    #[tokio::test]
    async fn full_cloud_read_is_scoped_and_does_not_import_then_pull_is_idempotent() {
        let app = Router::new()
            .route("/api/v1/nodes/node-a", get(|| async { Json(json!({
                "id":"node-a", "name":"full-note", "node_type":"reference", "tier":"archival",
                "layer":"hot", "visibility":"shared", "body":"complete body", "tags":[],
                "properties":{"url":"https://example.test/source"}
            })) }))
            .route("/api/v1/initiatives/alpha/nodes", get(|| async {Json(json!([{"id":"node-a"}]))}))
            .route("/api/v1/initiatives/beta/nodes", get(|| async {Json(Vec::<Value>::new())}))
            .route("/api/v1/initiatives/alpha/edges", get(|| async {Json(Vec::<Value>::new())}));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cloud = CloudClient::new("test".into(), format!("http://{addr}"), String::new());
        let store = Arc::new(Store::open_in_memory().unwrap());
        let out = cloud_recall(
            &store,
            Some(&cloud),
            "alpha",
            Some("node-a"),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let text = serde_json::to_string(&out).unwrap();
        assert!(text.contains("complete body") && text.contains("not imported"));
        assert!(text.contains("https://example.test/source"));
        assert!(recall_id_by_name(&store, "full-note").unwrap().is_none());
        let other = cloud_recall(
            &store,
            Some(&cloud),
            "beta",
            Some("node-a"),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            !serde_json::to_string(&other)
                .unwrap()
                .contains("complete body")
        );
        pull(
            store.clone(),
            Some(&cloud),
            "node-a",
            "alpha",
            CancellationToken::new(),
        )
        .await
        .unwrap();
        pull(
            store.clone(),
            Some(&cloud),
            "node-a",
            "alpha",
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            store
                .scoped(Some("alpha"), |s| recall_id_by_name(s, "full-note"))
                .unwrap()
                .as_deref(),
            Some("node-a")
        );
        task.abort();
    }
}

#[cfg(test)]
mod cloud_share_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::{Json, Router, routing::post};
    use kaeru_core::{
        EdgeType, EpisodeKind, SharePolicy, Significance, Store, Visibility, get_visibility,
        link_remote_to, link_with_weight, set_initiative_clouds, set_share_policy, set_visibility,
        unlink, write_episode,
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::{push_to_cloud, share};
    use crate::cloud_client::CloudClient;

    fn seed_hub_with_40_edges(store: &Store) -> (String, Vec<String>) {
        set_share_policy(store, "team-alpha", SharePolicy::Team).unwrap();
        store.scoped(Some("team-alpha"), |s| {
            let hub = write_episode(
                s,
                EpisodeKind::Decision,
                Significance::High,
                "hub-node",
                "Clean hub body",
            )
            .unwrap();
            let mut nbrs = Vec::new();
            for i in 0..40 {
                let n = write_episode(
                    s,
                    EpisodeKind::Observation,
                    Significance::Low,
                    &format!("nbr-{i:02}"),
                    "Clean neighbour body",
                )
                .unwrap();
                if i < 25 {
                    set_visibility(s, &n, Visibility::Shared).unwrap();
                }
                if i < 20 {
                    link_with_weight(s, &hub, &n, EdgeType::RefersTo, 0.75).unwrap();
                } else {
                    link_with_weight(s, &n, &hub, EdgeType::Verifies, 0.5).unwrap();
                }
                nbrs.push(n);
            }
            // Self-loop must be pushed once.
            link_with_weight(s, &hub, &hub, EdgeType::DerivedFrom, 1.0).unwrap();
            // Retracted edge must not be pushed.
            link_with_weight(s, &hub, &nbrs[0], EdgeType::Causal, 0.9).unwrap();
            unlink(s, &hub, &nbrs[0], EdgeType::Causal).unwrap();
            // Soft link must not be pushed as a local edge.
            link_remote_to(
                s,
                &hub,
                &"remote-id".into(),
                EdgeType::RefersTo,
                Some("mock"),
            )
            .unwrap();
            (hub, nbrs)
        })
    }

    #[tokio::test]
    async fn share_preserves_exact_edge_set_and_respects_permission_gates() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let (hub, _nbrs) = seed_hub_with_40_edges(&store);
        let posted_nodes = Arc::new(Mutex::new(Vec::<Value>::new()));
        let posted_edges = Arc::new(Mutex::new(Vec::<Value>::new()));
        let pn = posted_nodes.clone();
        let pe = posted_edges.clone();
        let app = Router::new()
            .route(
                "/api/v1/nodes",
                post(move |Json(body): Json<Value>| {
                    pn.lock().unwrap().push(body);
                    async { Json(json!({"ok": true})) }
                }),
            )
            .route(
                "/api/v1/edges",
                post(move |Json(body): Json<Value>| {
                    pe.lock().unwrap().push(body);
                    async { Json(json!({"ok": true})) }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cloud = CloudClient::new("mock".into(), format!("http://{addr}"), String::new());

        let msg = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert!(msg.contains("+26 edge(s)"), "{msg}");
        assert!(msg.contains("15 held back"), "{msg}");
        assert_eq!(posted_nodes.lock().unwrap().len(), 1);
        assert_eq!(posted_edges.lock().unwrap().len(), 26);
        assert_eq!(get_visibility(&store, &hub).unwrap(), Visibility::Shared);

        // Permission gates: private initiative, restricted cloud, and secret guard.
        let secret_id = store.scoped(Some("team-alpha"), |s| {
            write_episode(
                s,
                EpisodeKind::Observation,
                Significance::Low,
                "secret-note",
                &format!("token sk-{}", "a".repeat(40)),
            )
            .unwrap()
        });
        let priv_id = store.scoped(Some("priv-init"), |s| {
            write_episode(
                s,
                EpisodeKind::Observation,
                Significance::Low,
                "priv-note",
                "private content",
            )
            .unwrap()
        });
        let before = posted_nodes.lock().unwrap().len();
        let priv_msg = push_to_cloud(
            store.clone(),
            &cloud,
            &priv_id,
            "priv-init",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert!(priv_msg.contains("not shared"), "{priv_msg}");
        let secret_msg = push_to_cloud(
            store.clone(),
            &cloud,
            &secret_id,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert!(secret_msg.contains("pre-share guard"), "{secret_msg}");
        set_initiative_clouds(&store, "team-alpha", &["other-cloud".into()]).unwrap();
        let denied_msg = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert!(denied_msg.contains("not `mock`"), "{denied_msg}");
        assert_eq!(
            posted_nodes.lock().unwrap().len(),
            before,
            "refused gates must never contact the cloud"
        );
        assert_eq!(get_visibility(&store, &priv_id).unwrap(), Visibility::Local);
        assert_eq!(
            get_visibility(&store, &secret_id).unwrap(),
            Visibility::Local
        );
        server.abort();
    }

    #[tokio::test]
    async fn share_commits_visibility_without_waiting_for_the_success_body() {
        use axum::body::{Body, Bytes};
        use axum::http::StatusCode;
        use std::convert::Infallible;

        let store = Arc::new(Store::open_in_memory().unwrap());
        let (hub, _) = seed_hub_with_40_edges(&store);
        let app = Router::new()
            .route(
                "/api/v1/nodes",
                post(|| async {
                    let body =
                        Body::from_stream(tokio_stream::pending::<Result<Bytes, Infallible>>());
                    (StatusCode::CREATED, body)
                }),
            )
            .route("/api/v1/edges", post(|| async { StatusCode::NO_CONTENT }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud = CloudClient::new(
            "mock".into(),
            format!("http://{}", listener.local_addr().unwrap()),
            String::new(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert!(result.contains("+26 edge(s)"), "{result}");
        assert_eq!(get_visibility(&store, &hub).unwrap(), Visibility::Shared);
        server.abort();
    }

    #[tokio::test]
    async fn share_rechecks_neighbours_when_visibility_changes_during_an_edge_post() {
        use axum::http::StatusCode;

        let store = Arc::new(Store::open_in_memory().unwrap());
        let (hub, neighbours) = seed_hub_with_40_edges(&store);
        let posts = Arc::new(Mutex::new(Vec::<Value>::new()));
        let received = posts.clone();
        let remote_store = store.clone();
        let app = Router::new()
            .route("/api/v1/nodes", post(|| async { StatusCode::CREATED }))
            .route(
                "/api/v1/edges",
                post(move |Json(edge): Json<Value>| {
                    let first = {
                        let mut posts = received.lock().unwrap();
                        posts.push(edge);
                        posts.len() == 1
                    };
                    let store = remote_store.clone();
                    let neighbours = neighbours.clone();
                    async move {
                        if first {
                            tokio::task::spawn_blocking(move || {
                                for n in neighbours.iter().take(25) {
                                    set_visibility(&store, n, Visibility::Local).unwrap();
                                }
                            })
                            .await
                            .unwrap();
                        }
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cloud = CloudClient::new(
            "mock".into(),
            format!("http://{}", listener.local_addr().unwrap()),
            String::new(),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = push_to_cloud(
            store,
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap();
        let posts = posts.lock().unwrap();
        assert!(!posts.is_empty(), "{result}");
        assert!(
            posts[1..]
                .iter()
                .all(|edge| edge["src"] == hub && edge["dst"] == hub),
            "{posts:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_share_stops_new_posts_preserves_consistency_and_recovers() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        let (hub, _nbrs) = seed_hub_with_40_edges(&store);
        let node_posts = Arc::new(AtomicUsize::new(0));
        let edge_posts = Arc::new(AtomicUsize::new(0));
        let cancel = CancellationToken::new();
        let edge_reached = Arc::new(Notify::new());

        let np = node_posts.clone();
        let ep = edge_posts.clone();
        let c_srv = cancel.clone();
        let notify = edge_reached.clone();
        let app = Router::new()
            .route(
                "/api/v1/nodes",
                post(move || {
                    np.fetch_add(1, Ordering::SeqCst);
                    async { Json(json!({"ok": true})) }
                }),
            )
            .route(
                "/api/v1/edges",
                post(move || {
                    let count = ep.fetch_add(1, Ordering::SeqCst) + 1;
                    let c = c_srv.clone();
                    let n = notify.clone();
                    async move {
                        if count == 2 {
                            c.cancel();
                            n.notify_one();
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                        Json(json!({"ok": true}))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cloud = CloudClient::new("mock".into(), format!("http://{addr}"), String::new());

        // Pre-cancelled share makes zero cloud calls and keeps node Local.
        let pre = CancellationToken::new();
        pre.cancel();
        let err = share(
            store.clone(),
            Some(&cloud),
            "hub-node",
            "team-alpha",
            false,
            pre,
            Some(Duration::from_secs(5)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.data.unwrap()["node_shared"], false);
        assert_eq!(node_posts.load(Ordering::SeqCst), 0);
        assert_eq!(get_visibility(&store, &hub).unwrap(), Visibility::Local);

        // Cancel mid-edges: node was already accepted so visibility becomes Shared,
        // no further edge POSTs start after cancellation.
        let err = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            cancel,
            Some(Duration::from_secs(10)),
        )
        .await
        .unwrap_err();
        let data = err.data.unwrap();
        assert_eq!(data["reason"], "cancelled");
        assert_eq!(data["node_shared"], true);
        assert_eq!(get_visibility(&store, &hub).unwrap(), Visibility::Shared);
        let count_after_cancel = edge_posts.load(Ordering::SeqCst);
        assert!(
            count_after_cancel <= 2,
            "expected <= 2 edge posts before cancel, got {count_after_cancel}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            edge_posts.load(Ordering::SeqCst),
            count_after_cancel,
            "no edge requests may be issued after cancellation"
        );

        // Server-side timeout bounds a slow share even without client cancel.
        let before_timeout = edge_posts.load(Ordering::SeqCst);
        let err = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_millis(120)),
        )
        .await
        .unwrap_err();
        assert_eq!(err.data.unwrap()["reason"], "timeout");
        let after_timeout = edge_posts.load(Ordering::SeqCst);
        assert!(
            after_timeout - before_timeout <= 3,
            "timeout must bound edge posts: delta={}",
            after_timeout - before_timeout
        );

        // Subsequent normal share recovers cleanly with all 26 edges.
        let before_recovery = edge_posts.load(Ordering::SeqCst);
        let ok = push_to_cloud(
            store.clone(),
            &cloud,
            &hub,
            "team-alpha",
            false,
            CancellationToken::new(),
            Some(Duration::from_secs(15)),
        )
        .await
        .unwrap();
        assert!(ok.contains("+26 edge(s)"), "{ok}");
        assert_eq!(edge_posts.load(Ordering::SeqCst) - before_recovery, 26);
        server.abort();
    }
}
