//! Bounded retrieval with currentness and stored reasoning on the ordinary path.

use std::collections::{BTreeMap, BTreeSet};

use cozo::DataValue;
use serde_json::Value;

use super::context::hydrate_scope_ids;
use super::node::status_from_tags;
use super::session::query;
use super::{node, scope_nodes};
use crate::Store;
use crate::api::access::check_scope;
use crate::api::control::checkpoint;
use crate::api::{ApiOptions, ApiResult, Args, issue_from_error};
use crate::config::api::API_SEARCH_CANDIDATE_LIMIT;
use crate::config::search::FTS_SCAN_LIMIT;
use crate::models::{Issue, NodeData, Omission, Response, ResponseData, SearchData};
use crate::recall::literal_ids;

pub(in crate::api) fn search(
    store: &Store,
    args: &Args,
    options: &ApiOptions,
) -> ApiResult<Response> {
    let scopes: Vec<String> = args.parse("initiatives")?;
    for scope in &scopes {
        check_scope(scope, options)?;
    }
    let filters = args.value("filters");
    let lexical_query = args.text("text").map(|text| {
        let prefix = args.value("prefix").as_bool().unwrap_or(false);
        let tokens: Vec<_> = text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|s| {
                if prefix {
                    format!("{}*", s.to_lowercase())
                } else {
                    format!("\"{}\"", s.to_lowercase())
                }
            })
            .collect();
        tokens.join(if args.text("match").as_deref() == Some("all") {
            " AND "
        } else {
            " OR "
        })
    });
    if lexical_query.as_ref().is_some_and(String::is_empty) {
        return Err(Issue::new(
            "INVALID_ARGUMENT",
            "text must contain a lexical term",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut hits = vec![];
    let mut truncated = false;
    let mut scan_truncated = false;
    for scope in &scopes {
        checkpoint()?;
        store.use_initiative(scope);
        let nodes = if let Some(query) = &lexical_query {
            let candidates =
                literal_ids(store, query, API_SEARCH_CANDIDATE_LIMIT).map_err(issue_from_error)?;
            truncated |= candidates.candidates_truncated;
            scan_truncated |= candidates.scan_truncated;
            candidates
                .ids
                .into_iter()
                .filter_map(|n| node(store, &n, options, false).ok())
                .collect()
        } else if filters.get("types").is_some_and(Value::is_array)
            || filters.get("statuses").is_some_and(Value::is_array)
        {
            let ids = filtered_scope_ids(store, scope, filters, options.include_local)?;
            hydrate_scope_ids(store, &ids, options)?
        } else {
            scope_nodes(store, scope, options)?
        };
        for n in nodes {
            if !matches_filters(&n, filters) || !seen.insert(n.id.clone()) {
                continue;
            }
            // A stale match carries its accessible current successor too.
            if n.currentness == "superseded"
                && filters.get("current").and_then(Value::as_str) != Some("all")
            {
                for successor in &n.successors {
                    if seen.insert(successor.clone())
                        && let Ok(s) = node(store, successor, options, false)
                    {
                        hits.push(s);
                    }
                }
            }
            hits.push(n);
        }
    }
    store.clear_initiative();
    let total = hits.len();
    let mut response = Response::read(
        "search",
        ResponseData::Search(SearchData { hits, total }),
        scopes,
    );
    if truncated {
        let c = response.coverage.as_mut().unwrap();
        c.complete = false;
        c.omitted.push(Omission {
            section: "candidate_scan".into(),
            count: 1,
            reason: format!("{API_SEARCH_CANDIDATE_LIMIT}_candidate_cap"),
        });
    }
    if scan_truncated {
        let c = response.coverage.as_mut().unwrap();
        c.complete = false;
        c.omitted.push(Omission {
            section: "candidate_scan".into(),
            count: 1,
            reason: format!("{FTS_SCAN_LIMIT}_fts_scan_cap"),
        });
    }
    Ok(response)
}

fn filtered_scope_ids(
    store: &Store,
    scope: &str,
    filters: &Value,
    include_local: bool,
) -> ApiResult<Vec<String>> {
    // Match the live version used by hydration. Keep tag order so legacy rows
    // with multiple status tags use the same first status as NodeData.
    let script = if include_local {
        "?[id,type,tags] := initiative=$scope,*node_initiative{initiative,node_id:id},*node{id,type,tags @ 'NOW'}"
    } else {
        "?[id,type,tags] := initiative=$scope,*node_initiative{initiative,node_id:id},*node{id,type,tags,visibility @ 'NOW'},visibility='shared'"
    };
    let rows = query(
        store,
        script,
        BTreeMap::from([("scope".into(), DataValue::Str(scope.into()))]),
    )?;
    Ok(rows
        .rows
        .iter()
        .filter_map(|row| {
            let id = row[0].get_str()?;
            let node_type = row[1].get_str().unwrap_or_default();
            if !matches_value(filters, "types", node_type) {
                return None;
            }
            let status = match &row[2] {
                DataValue::List(tags) => {
                    status_from_tags(tags.iter().filter_map(DataValue::get_str))
                }
                _ => None,
            };
            matches_value(filters, "statuses", status.unwrap_or_default()).then(|| id.to_string())
        })
        .collect())
}

fn matches_value(filters: &Value, key: &str, value: &str) -> bool {
    filters
        .get(key)
        .and_then(Value::as_array)
        .is_none_or(|values| values.iter().any(|v| v.as_str() == Some(value)))
}

pub(in crate::api) fn matches_filters(n: &NodeData, filters: &Value) -> bool {
    for (key, value) in [
        ("types", n.node_type.as_str()),
        ("tiers", n.tier.as_str()),
        ("layers", n.layer.as_str()),
        ("statuses", n.status.as_deref().unwrap_or("")),
    ] {
        if !matches_value(filters, key, value) {
            return false;
        }
    }
    if let Some(a) = filters.get("tags").and_then(Value::as_array)
        && !a
            .iter()
            .any(|v| v.as_str().is_some_and(|v| n.tags.iter().any(|t| t == v)))
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests;
