use cozo::DataValue;
use serde_json::json;

use crate::api::{ApiOptions, execute};
use crate::models::{Response, ResponseData, SearchData};
use crate::store::test_support::capture;
use crate::{
    EdgeType, Layer, NodeType, Store, Tier, Visibility, attach_node, forget, link, upsert_node,
};

fn record(
    store: &Store,
    id: &str,
    node_type: NodeType,
    tags: &[&str],
    visibility: Visibility,
) -> String {
    let id = id.to_string();
    upsert_node(
        store,
        &id,
        node_type,
        Tier::Operational,
        &id,
        Some("record body"),
        &tags.iter().map(|tag| tag.to_string()).collect::<Vec<_>>(),
        Some("work"),
        visibility,
        Layer::Warm,
        None,
    )
    .unwrap();
    id
}

fn search_data(result: Response) -> SearchData {
    assert!(!result.is_error(), "{result:?}");
    let ResponseData::Search(data) = result.data else {
        panic!("expected search data");
    };
    data
}

#[test]
fn task_filters_prefetch_only_matching_live_versions() {
    let store = Store::open_in_memory().unwrap();
    let task = |id, tags: &[&str]| record(&store, id, NodeType::Task, tags, Visibility::Local);
    task("z-open", &["status:open", "status:done"]);
    task("a-queued", &["status:queued"]);
    task("b-revised", &["status:open"]);
    task("b-revised", &["status:done", "status:open"]);
    let retracted = task("c-retracted", &["status:open"]);
    forget(&store, &retracted).unwrap();
    task("d-no-status", &[]);
    record(
        &store,
        "e-non-task",
        NodeType::Hypothesis,
        &["status:open"],
        Visibility::Local,
    );

    let (result, queries) = capture(|| {
        execute(
            &store,
            "search",
            json!({
                "initiatives":["work"],
                "filters":{"types":["task"],"statuses":["open","queued"]}
            }),
            &ApiOptions::local(),
        )
    });
    let data = search_data(result);
    let ids = data
        .hits
        .iter()
        .map(|node| node.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["a-queued", "z-open"]);
    assert_eq!(data.total, 2);

    let body_queries = queries
        .iter()
        .filter(|(sql, _)| sql.contains("?[id,type,tier,name,body"))
        .collect::<Vec<_>>();
    assert_eq!(body_queries.len(), 1);
    assert_eq!(
        body_queries[0].1["ids"],
        DataValue::List(
            ids.into_iter()
                .map(|id| DataValue::List(vec![DataValue::Str(id.into())]))
                .collect()
        )
    );
}

#[test]
fn scoped_metadata_filter_excludes_local_candidates() {
    let store = Store::open_in_memory().unwrap();
    record(
        &store,
        "hidden",
        NodeType::Task,
        &["status:open"],
        Visibility::Local,
    );
    record(
        &store,
        "shared",
        NodeType::Task,
        &["status:open"],
        Visibility::Shared,
    );
    let filters = json!({"types":["task"],"statuses":["open"]});
    assert_eq!(
        super::filtered_scope_ids(&store, "work", &filters, false).unwrap(),
        ["shared"]
    );
}

#[test]
fn filtered_search_keeps_cross_scope_order_and_authorized_successors() {
    let store = Store::open_in_memory().unwrap();
    let task = |id, visibility| record(&store, id, NodeType::Task, &["status:open"], visibility);
    let old = task("b-old", Visibility::Shared);
    let other = task("a-other", Visibility::Shared);
    let hidden = task("c-hidden", Visibility::Local);
    attach_node(&store, &old, "first").unwrap();
    let replacement = record(
        &store,
        "z-replacement",
        NodeType::Episode,
        &[],
        Visibility::Shared,
    );
    link(&store, &replacement, &old, EdgeType::Supersedes).unwrap();
    link(&store, &hidden, &old, EdgeType::Supersedes).unwrap();

    let options = ApiOptions {
        allowed_initiatives: Some(vec!["first".into(), "work".into()]),
        include_local: false,
        ..ApiOptions::local()
    };
    for (mode, expected) in [
        (
            "preferred",
            vec![replacement.as_str(), old.as_str(), other.as_str()],
        ),
        ("all", vec![old.as_str(), other.as_str()]),
    ] {
        let data = search_data(execute(
            &store,
            "search",
            json!({
                "initiatives":["first","work"],
                "filters":{"types":["task"],"statuses":["open"],"current":mode}
            }),
            &options,
        ));
        assert_eq!(data.total, expected.len());
        let ids = data
            .hits
            .iter()
            .map(|node| node.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, expected);
        let old_hit = data.hits.iter().find(|node| node.id == old).unwrap();
        assert_eq!(old_hit.currentness, "superseded");
        assert_eq!(old_hit.successors, [replacement.clone()]);
    }
}
