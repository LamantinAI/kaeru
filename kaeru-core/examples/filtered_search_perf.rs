//! Run with cargo run -p kaeru-core --locked --release --example filtered_search_perf.
//! Compare the stdout JSON from both revisions byte for byte. Timings go to stderr.

use std::hint::black_box;
use std::io::{self, Write};
use std::time::Instant;

use clap::Parser;
use kaeru_core::api::{ApiOptions, ResponseData, execute};
use kaeru_core::{KaeruConfig, Store};
use serde_json::json;
use tempfile::tempdir;

const SCOPE: &str = "search-perf";
const TASKS: usize = 96;

#[derive(Parser)]
struct Arguments {
    /// Non-task nodes in the searched initiative. Another quarter are seeded outside it.
    #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    unrelated: u32,
    #[arg(long, default_value_t = 11, value_parser = clap::value_parser!(u32).range(1..=100))]
    repeats: u32,
}

fn seed(store: &Store, unrelated: u32) -> kaeru_core::Result<()> {
    let episodes = unrelated + unrelated / 4;
    store.run(&format!(
        r#"
        ?[id, validity, type, tier, name, body, tags, initiatives, properties, visibility, layer] :=
            i in int_range(0, {episodes}), v in [0, 1, 2],
            id = concat('note-', to_string(i)), validity = [1700000000.0 + v, true],
            type = 'episode', tier = 'operational', name = concat('Planning note ', to_string(i)),
            body = 'Reviewed the schedule and dependencies for the next delivery. The team recorded decisions and follow-up questions for the next planning session.',
            tags = ['planning', 'status:ready'], initiatives = null, properties = null,
            visibility = 'local', layer = 'warm'
        ?[id, validity, type, tier, name, body, tags, initiatives, properties, visibility, layer] :=
            i in int_range(0, {TASKS}), id = concat('task-', to_string(i)),
            validity = [1700001000.0 + i, true], type = 'task', tier = 'operational',
            name = concat('Follow-up task ', to_string(i)),
            body = 'Confirm the delivery checklist with the team and record any outstanding dependencies.',
            status = if(i % 4 == 0, 'status:done', if(i % 4 == 1, 'status:ready', if(i % 4 == 2, 'status:doing', 'legacy'))),
            tags = [status, 'planning'], initiatives = null, properties = null,
            visibility = 'local', layer = 'warm'
        :put node {{id, validity => type, tier, name, body, tags, initiatives, properties, visibility, layer}}
        "#
    ))?;
    store.run(&format!(
        r#"
        ?[initiative, node_id, added_at] :=
            i in int_range(0, {episodes}), node_id = concat('note-', to_string(i)),
            initiative = if(i < {unrelated}, '{SCOPE}', 'outside-search-perf'),
            added_at = 1700000000.0
        ?[initiative, node_id, added_at] :=
            i in int_range(0, {TASKS}), node_id = concat('task-', to_string(i)),
            initiative = '{SCOPE}', added_at = 1700000000.0
        :put node_initiative {{initiative, node_id => added_at}}
        "#
    ))?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Arguments::parse();
    let temporary = tempdir()?;
    let store = Store::open_with_config(KaeruConfig {
        vault_path: temporary.path().join("vault"),
        ..KaeruConfig::default()
    })?;
    seed(&store, args.unrelated)?;

    let request = json!({
        "initiatives": [SCOPE],
        "filters": {"types": ["task"], "statuses": ["ready", "doing"]},
        "limit": 50,
        "budget_chars": 64000
    });
    let options = ApiOptions::local();
    let search = |request| execute(&store, "search", request, &options);

    let warmup = search(request.clone());
    assert!(!warmup.is_error(), "{warmup:?}");
    assert!(
        warmup.continuation.is_none(),
        "benchmark requires a single page"
    );
    let ResponseData::Search(data) = &warmup.data else {
        panic!("expected search data");
    };
    assert_eq!(data.total, TASKS / 2);
    assert_eq!(data.hits.len(), TASKS / 2);
    let expected = serde_json::to_value(warmup)?;

    let mut samples = Vec::new();
    for _ in 0..args.repeats {
        let input = request.clone();
        let start = Instant::now();
        let response = black_box(search(input));
        samples.push(start.elapsed());
        assert_eq!(serde_json::to_value(response)?, expected);
    }
    samples.sort_unstable();
    let middle = samples.len() / 2;
    let median = (samples[(samples.len() - 1) / 2] + samples[middle]) / 2;
    eprintln!(
        "rocksdb scoped_unrelated={} outside_unrelated={} tasks={} hits={} samples={} median_ms={:.3}",
        args.unrelated,
        args.unrelated / 4,
        TASKS,
        TASKS / 2,
        args.repeats,
        median.as_secs_f64() * 1000.0
    );
    let mut output = io::stdout().lock();
    serde_json::to_writer(&mut output, &expected)?;
    writeln!(output)?;
    Ok(())
}
