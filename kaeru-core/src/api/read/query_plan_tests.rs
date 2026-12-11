use cozo::ScriptMutability;
use serde_json::json;

use crate::api::{self, ApiOptions};
use crate::store::test_support::capture;
use crate::{Layer, NodeType, Store, Tier, Visibility, upsert_node};

#[test]
fn compact_graph_uses_bulk_structural_queries_without_bodies_or_node_revisions() {
    let store = Store::open_in_memory().unwrap();
    store.run("?[id,validity,type,tier,name,body,tags,initiatives,properties,visibility,layer] := i in int_range(0,500),id=concat('node-',to_string(i)),validity=[1000.0,true],type='episode',tier='operational',name=id,body='not loaded',tags=null,initiatives=null,properties=null,visibility='shared',layer='warm' :put node {id,validity=>type,tier,name,body,tags,initiatives,properties,visibility,layer}").unwrap();
    store.run("?[initiative,node_id] := *node{id:node_id @ 'NOW'},initiative='perf' :put node_initiative {initiative,node_id}").unwrap();
    let (result, queries) = capture(|| {
        api::execute(
            &store,
            "context",
            json!({"view":"graph","budget_chars":64000}),
            &ApiOptions::local(),
        )
    });
    assert!(!result.is_error(), "{result:?}");
    assert!(queries.len() < 15, "{} queries: {queries:?}", queries.len());
    for (sql, params) in queries {
        assert!(
            !sql.contains("body")
                && !sql.contains("properties")
                && !sql.contains("api_trail_summary"),
            "{sql}"
        );
        assert!(!params.contains_key("id"), "no scalar hydration: {sql}");
        if sql.contains("*node{") {
            assert!(
                sql.contains("@ 'NOW'"),
                "no history without created_at: {sql}"
            );
        }
    }
}

#[test]
fn real_api_point_reads_use_prefix_joins_including_quoted_legacy_ids() {
    let store = Store::open_in_memory().unwrap();
    let id = "legacy-'quoted\\id".to_string();
    upsert_node(
        &store,
        &id,
        NodeType::Episode,
        Tier::Operational,
        "legacy",
        Some("literal"),
        &[],
        Some("perf"),
        Visibility::Local,
        Layer::Warm,
        None,
    )
    .unwrap();
    let (result, queries) = capture(|| {
        api::execute(
            &store,
            "read",
            json!({"initiative":"perf","node":{"id":id}}),
            &ApiOptions::local(),
        )
    });
    assert!(!result.is_error(), "{result:?}");
    let mut nodes = 0;
    let mut memberships = 0;
    for (sql, params) in queries {
        let keyed_node = sql.contains("*node{") && params.contains_key("id");
        let membership = sql.contains("*node_initiative{") && params.contains_key("nid");
        if !keyed_node && !membership {
            continue;
        }
        let plan = store
            .db_ref()
            .run_script(
                &format!("::explain {{{sql}}}"),
                params,
                ScriptMutability::Immutable,
            )
            .unwrap();
        let text = format!("{plan:?}");
        assert!(text.contains("stored_prefix_join"), "{sql}\n{text}");
        if membership {
            assert!(text.contains(":node_initiative:by_node"));
            memberships += 1;
        } else {
            nodes += 1;
        }
    }
    assert!(
        nodes >= 3 && memberships >= 1,
        "nodes={nodes} memberships={memberships}"
    );
}

#[test]
fn indexed_incident_edges_match_full_scan_payload_across_versions_and_retractions() {
    use std::collections::BTreeMap;

    use cozo::{DataValue, JsonData};
    use serde_json::Value;
    let store = Store::open_in_memory().unwrap();
    let a = "a".to_string();
    let b = "b".to_string();
    for id in [&a, &b] {
        upsert_node(
            &store,
            id,
            NodeType::Episode,
            Tier::Operational,
            id,
            Some("body"),
            &[],
            Some("perf"),
            Visibility::Local,
            Layer::Warm,
            None,
        )
        .unwrap();
    }
    let compare = || {
        let rows=store.db_ref().run_script("?[src,dst,edge_type,weight,properties,dst_store] := *edge{src,dst,edge_type,weight,properties,dst_store @ 'NOW'},src=$id\n?[src,dst,edge_type,weight,properties,dst_store] := *edge{src,dst,edge_type,weight,properties,dst_store @ 'NOW'},dst=$id",BTreeMap::from([("id".into(),DataValue::Str(a.clone().into()))]),ScriptMutability::Immutable).unwrap();
        let actual = super::relations(&store, &a, &ApiOptions::local())
            .unwrap()
            .into_iter()
            .map(|e| {
                json!([
                    e.from,
                    e.to,
                    e.edge_type,
                    e.weight,
                    e.properties,
                    e.dst_store
                ])
            })
            .collect::<Vec<_>>();
        let expected = rows
            .rows
            .into_iter()
            .map(|row| Value::Array(row.into_iter().map(Value::from).collect()))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    };
    let put = |src: &str,
               dst: &str,
               kind: &str,
               time: i64,
               asserted: bool,
               weight: f64,
               scope: &str| {
        store.db_ref().run_script(&format!("?[src,dst,edge_type,validity,weight,properties,dst_store] <- [[$src,$dst,$kind,[{time}.0,{asserted}],$weight,$props,$scope]] :put edge {{src,dst,edge_type,validity=>weight,properties,dst_store}}"),BTreeMap::from([("src".into(),DataValue::Str(src.into())),("dst".into(),DataValue::Str(dst.into())),("kind".into(),DataValue::Str(kind.into())),("weight".into(),DataValue::from(weight)),("props".into(),DataValue::Json(JsonData(json!({"version":time})))),("scope".into(),DataValue::Str(scope.into()))]),ScriptMutability::Mutable).unwrap();
    };
    compare();
    put(&a, &a, "refers_to", 10, true, 0.25, "local");
    compare();
    put(&b, &a, "causal", 10, true, 0.5, "local");
    put(&a, &b, "derived_from", 10, true, 0.75, "local");
    compare();
    put(&b, &a, "causal", 11, true, 0.8, "remote");
    compare();
    put(&a, &a, "refers_to", 11, false, 0.0, "local");
    compare();
    put(&a, &a, "refers_to", 12, true, 1.0, "local");
    compare();
    put(
        &b,
        &a,
        "causal",
        chrono::Utc::now().timestamp_micros() + 60_000_000,
        true,
        0.99,
        "future",
    );
    compare();
}

#[test]
fn share_and_hygiene_queries_use_indexed_prefix_joins_including_quoted_ids() {
    use crate::hygiene;
    use crate::{
        EdgeType, SharePolicy, edges_of, get_share_policy, get_visibility, initiative_clouds, link,
        set_initiative_clouds, set_share_policy, set_visibility, visibilities_of,
    };

    let store = Store::open_in_memory().unwrap();
    let id = "legacy-'quoted\\id".to_string();
    let peer = "peer-node".to_string();
    for nid in [&id, &peer] {
        upsert_node(
            &store,
            nid,
            NodeType::Episode,
            Tier::Operational,
            nid,
            Some("body"),
            &[],
            Some("perf"),
            Visibility::Local,
            Layer::Warm,
            None,
        )
        .unwrap();
    }
    set_share_policy(&store, "perf", SharePolicy::Team).unwrap();
    set_initiative_clouds(&store, "perf", &["team".into()]).unwrap();
    link(&store, &id, &peer, EdgeType::RefersTo).unwrap();

    let explain = |sql: &str, params: std::collections::BTreeMap<String, cozo::DataValue>| {
        let plan = store
            .db_ref()
            .run_script(
                &format!("::explain {{{sql}}}"),
                params,
                ScriptMutability::Immutable,
            )
            .unwrap();
        format!("{plan:?}")
    };

    let (vis, queries) = capture(|| get_visibility(&store, &id).unwrap());
    assert_eq!(vis, Visibility::Local);
    assert_eq!(queries.len(), 1);
    let text = explain(&queries[0].0, queries[0].1.clone());
    assert!(
        text.contains("stored_prefix_join"),
        "{}\n{text}",
        queries[0].0
    );

    let (vis_map, queries) =
        capture(|| visibilities_of(&store, &[id.clone(), peer.clone()]).unwrap());
    assert_eq!(vis_map.get(&id), Some(&Visibility::Local));
    assert_eq!(queries.len(), 1);
    let text = explain(&queries[0].0, queries[0].1.clone());
    assert!(
        text.contains("stored_prefix_join"),
        "{}\n{text}",
        queries[0].0
    );

    let (edges, queries) = capture(|| edges_of(&store, &id).unwrap());
    assert_eq!(edges.len(), 1);
    assert_eq!(queries.len(), 1);
    let text = explain(&queries[0].0, queries[0].1.clone());
    assert!(
        text.contains("stored_prefix_join") && text.contains(":edge:by_dst"),
        "{}\n{text}",
        queries[0].0
    );

    let (_, queries) = capture(|| set_visibility(&store, &id, Visibility::Shared).unwrap());
    assert!(!queries.is_empty());
    for (sql, params) in queries {
        if sql.contains("*node{") {
            let text = explain(&sql, params);
            assert!(text.contains("stored_prefix_join"), "{sql}\n{text}");
        }
    }

    let (_, queries) = capture(|| {
        assert_eq!(get_share_policy(&store, "perf").unwrap(), SharePolicy::Team);
        assert_eq!(initiative_clouds(&store, "perf").unwrap(), vec!["team"]);
        assert_eq!(hygiene::node_count(&store, "perf").unwrap(), 2);
        assert_eq!(hygiene::core_count(&store, "perf").unwrap(), 0);
        let _ = hygiene::state(&store, "perf").unwrap();
    });
    assert!(queries.len() >= 5);
    for (sql, params) in queries {
        let text = explain(&sql, params);
        assert!(text.contains("stored_prefix_join"), "{sql}\n{text}");
    }
}

#[test]
fn indexed_edges_of_matches_full_scan_on_mem_and_rocksdb() {
    use std::collections::BTreeMap;

    use cozo::{DataValue, JsonData};
    use tempfile::tempdir;

    use crate::edges_of;

    let tmp = tempdir().unwrap();
    let stores = [
        Store::open_in_memory().unwrap(),
        Store::open(tmp.path().join("vault")).unwrap(),
    ];
    for store in stores {
        let a = "a-'quoted".to_string();
        let b = "b-peer".to_string();
        for id in [&a, &b] {
            upsert_node(
                &store,
                id,
                NodeType::Episode,
                Tier::Operational,
                id,
                Some("body"),
                &[],
                Some("perf"),
                Visibility::Shared,
                Layer::Warm,
                None,
            )
            .unwrap();
        }
        let compare = || {
            let rows = store
                .db_ref()
                .run_script(
                    "?[src,dst,edge_type,weight] := *edge{src,dst,edge_type,weight,dst_store @ 'NOW'},src=$id,dst_store='local'\n\
                     ?[src,dst,edge_type,weight] := *edge{src,dst,edge_type,weight,dst_store @ 'NOW'},dst=$id,dst_store='local'",
                    BTreeMap::from([("id".into(), DataValue::Str(a.clone().into()))]),
                    ScriptMutability::Immutable,
                )
                .unwrap();
            let mut expected: Vec<(String, String, String, f64)> = rows
                .rows
                .into_iter()
                .map(|r| {
                    (
                        r[0].get_str().unwrap().to_string(),
                        r[1].get_str().unwrap().to_string(),
                        r[2].get_str().unwrap().to_string(),
                        r[3].get_float().unwrap_or(1.0),
                    )
                })
                .collect();
            expected.sort_by(|x, y| x.0.cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
            let mut actual = edges_of(&store, &a).unwrap();
            actual.sort_by(|x, y| x.0.cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
            assert_eq!(actual, expected);
        };
        let put = |src: &str,
                   dst: &str,
                   kind: &str,
                   time: i64,
                   asserted: bool,
                   weight: f64,
                   scope: &str| {
            store
                .db_ref()
                .run_script(
                    &format!(
                        "?[src,dst,edge_type,validity,weight,properties,dst_store] <- [[$src,$dst,$kind,[{time}.0,{asserted}],$weight,$props,$scope]] :put edge {{src,dst,edge_type,validity=>weight,properties,dst_store}}"
                    ),
                    BTreeMap::from([
                        ("src".into(), DataValue::Str(src.into())),
                        ("dst".into(), DataValue::Str(dst.into())),
                        ("kind".into(), DataValue::Str(kind.into())),
                        ("weight".into(), DataValue::from(weight)),
                        ("props".into(), DataValue::Json(JsonData(json!({"v":time})))),
                        ("scope".into(), DataValue::Str(scope.into())),
                    ]),
                    ScriptMutability::Mutable,
                )
                .unwrap();
        };
        compare();
        put(&a, &a, "refers_to", 10, true, 0.25, "local");
        compare();
        put(&b, &a, "causal", 10, true, 0.5, "local");
        put(&a, &b, "derived_from", 10, true, 0.75, "local");
        put(&a, "remote-1", "refers_to", 10, true, 1.0, "cloud:team");
        compare();
        put(&b, &a, "causal", 11, true, 0.8, "local");
        compare();
        put(&a, &a, "refers_to", 11, false, 0.0, "local");
        compare();
        put(&a, &a, "refers_to", 12, true, 1.0, "local");
        compare();
        put(
            &b,
            &a,
            "supports",
            chrono::Utc::now().timestamp_micros() + 60_000_000,
            true,
            0.99,
            "local",
        );
        compare();
    }
}

#[test]
fn visibilities_of_batches_chunks_handles_retractions_and_cancels() {
    use std::cell::Cell;

    use crate::{
        forget, get_visibility, set_visibility, visibilities_of, visibilities_of_cancellable,
    };

    let store = Store::open_in_memory().unwrap();
    let mut ids = Vec::new();
    for i in 0..270 {
        let id = if i == 0 {
            "legacy-'quoted\\id".to_string()
        } else {
            format!("node-{i:03}")
        };
        upsert_node(
            &store,
            &id,
            NodeType::Episode,
            Tier::Operational,
            &id,
            Some("body"),
            &[],
            Some("perf"),
            Visibility::Local,
            Layer::Warm,
            None,
        )
        .unwrap();
        if i % 2 == 0 {
            set_visibility(&store, &id, Visibility::Shared).unwrap();
        }
        ids.push(id);
    }
    // Retract a shared node: must read as Local at NOW.
    forget(&store, &ids[2]).unwrap();
    let mut requested = ids.clone();
    requested.push("missing-node".into());
    requested.push(ids[0].clone()); // duplicate

    let batched = visibilities_of(&store, &requested).unwrap();
    for id in &requested {
        assert_eq!(
            batched.get(id).copied(),
            Some(get_visibility(&store, id).unwrap()),
            "mismatch for {id}"
        );
    }
    assert_eq!(batched.get(&ids[2]), Some(&Visibility::Local));
    assert_eq!(batched.get("missing-node"), Some(&Visibility::Local));

    // Pre-cancelled lookup does zero queries.
    let (res, queries) = capture(|| visibilities_of_cancellable(&store, &requested, || true));
    assert!(res.is_err());
    assert!(queries.is_empty());

    // Mid-batch cancellation stops before the second 256-item chunk.
    let checks = Cell::new(0usize);
    let (res, queries) = capture(|| {
        visibilities_of_cancellable(&store, &requested, || {
            let n = checks.get() + 1;
            checks.set(n);
            n >= 3
        })
    });
    assert!(res.is_err());
    assert_eq!(queries.len(), 1, "stopped between chunks");
}
