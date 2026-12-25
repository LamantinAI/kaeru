//! Background hygiene: where the sweep actually runs.
//!
//! The pass itself lives in `kaeru_core::hygiene`; this is the part that
//! decides *when* and keeps it out of everybody's way.
//!
//! Why inside the daemon rather than a cron job or a sidecar: the substrate is
//! a single-writer RocksDB, and this process holds the lock (see the module
//! docs in `main.rs`). A second process opening the same vault loses the LOCK
//! race — the exact reason this daemon exists. An external scheduler can still
//! drive it, but only by asking the daemon, not by opening the vault itself.
//!
//! Three properties this module is responsible for:
//!
//! * **Non-blocking.** Every pass runs on the blocking pool via
//!   `spawn_blocking`, so it never occupies a reactor thread; the tool call
//!   that triggered it returns immediately. `run_pass` takes the store guard
//!   per batch, and the pause between batches happens here — with a real
//!   sleep, because `std::sync::Mutex` is not fair and a tight
//!   release→acquire loop can keep barging past a waiting client thread.
//! * **Coalesced.** Each initiative has one in-memory reservation covering
//!   queueing, checking, running and the rest of the one-second batch window.
//!   The first check can run immediately. A trigger during or after that check
//!   can request one trailing check. A shared permit serializes database work
//!   across initiatives.
//! * **Interruptible.** The cancellation token is checked between batches, so
//!   a shutdown stops the sweep cleanly instead of tearing a batch in half.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kaeru_core::hygiene::{self, HygieneReport};
use kaeru_core::{EpisodeKind, Significance, Store};
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

const CHECK_INTERVAL: Duration = Duration::from_secs(1);

type PendingChecks = Mutex<HashMap<String, bool>>;

fn lock_pending(checks: &PendingChecks) -> MutexGuard<'_, HashMap<String, bool>> {
    checks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Reservation {
    checks: Arc<PendingChecks>,
    initiative: String,
    active: bool,
}

impl Reservation {
    fn begin_check(&self) {
        // Work already queued will see all writes that triggered it.
        *lock_pending(&self.checks)
            .get_mut(&self.initiative)
            .expect("check owns the reservation") = false;
    }

    fn keep_for_trailing_check(&mut self) -> bool {
        let mut checks = lock_pending(&self.checks);
        if checks.get(&self.initiative) == Some(&true) {
            return true;
        }

        // Release atomically with observing that no trigger is pending.
        checks.remove(&self.initiative);
        self.active = false;
        false
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.active {
            lock_pending(&self.checks).remove(&self.initiative);
        }
    }
}

/// Schedules hygiene passes for a store shared by every MCP session.
#[derive(Clone)]
pub struct HygieneScheduler {
    store: Arc<Store>,
    /// Reserved initiatives, with a bit for triggers since the last check began.
    pending_checks: Arc<PendingChecks>,
    background_slot: Arc<Semaphore>,
    cancel: CancellationToken,
    /// On by default; set `KAERU_MCP_HYGIENE_ENABLE=0` to disable, which makes
    /// every trigger a no-op. It was opt-in until 0.7.3, on the reasoning that
    /// a first sweep should be asked for — but off also silently disabled the
    /// fixes that depend on a pass ever running, and hygiene is the one part
    /// of the product that demonstrably works without being called.
    enabled: bool,
    /// Passes actually started since the daemon came up.
    passes_started: Arc<AtomicUsize>,
}

impl HygieneScheduler {
    pub fn new(store: Arc<Store>, cancel: CancellationToken, enabled: bool) -> Self {
        Self {
            store,
            pending_checks: Arc::new(Mutex::new(HashMap::new())),
            background_slot: Arc::new(Semaphore::new(1)),
            cancel,
            enabled,
            passes_started: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Considers a pass for `initiative` and returns immediately. The decision
    /// (`hygiene::due`) and the pass itself both happen on the blocking pool,
    /// so the caller — a tool handler — is never held up.
    ///
    /// Repeated calls share the reserved check or request one trailing check.
    pub fn consider(&self, initiative: Option<&str>) {
        if !self.enabled || self.cancel.is_cancelled() {
            return;
        }
        let Some(initiative) = initiative.map(str::trim).filter(|name| !name.is_empty()) else {
            // The sweep timer covers initiatives missed by unscoped calls.
            return;
        };

        {
            let mut checks = lock_pending(&self.pending_checks);
            if let Some(pending) = checks.get_mut(initiative) {
                *pending = true;
                return;
            }
            checks.insert(initiative.to_owned(), false);
        }

        let reservation = Reservation {
            checks: Arc::clone(&self.pending_checks),
            initiative: initiative.to_owned(),
            active: true,
        };
        let scheduler = self.clone();
        tokio::spawn(scheduler.run_reserved(reservation));
    }

    async fn run_reserved(self, mut reservation: Reservation) {
        loop {
            let permit = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return,
                permit = Arc::clone(&self.background_slot).acquire_owned() => {
                    let Ok(permit) = permit else { return };
                    permit
                }
            };

            let scheduler = self.clone();
            let result = tokio::task::spawn_blocking(move || {
                // Both guards stay with the blocking job even if its async
                // task is dropped while the database work is in progress.
                let _permit = permit;
                reservation.begin_check();
                let next_check = Instant::now() + CHECK_INTERVAL;
                scheduler.check_and_run(&reservation.initiative);
                (reservation, next_check)
            })
            .await;

            let (completed, next_check) = match result {
                Ok(completed) => completed,
                Err(error) => {
                    tracing::warn!(%error, "hygiene background job failed");
                    return;
                }
            };
            reservation = completed;

            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return,
                _ = sleep_until(next_check) => {}
            }
            if !reservation.keep_for_trailing_check() {
                return;
            }
        }
    }

    fn check_and_run(&self, initiative: &str) {
        if self.cancel.is_cancelled() {
            return;
        }
        match hygiene::due(&self.store, initiative) {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(e) => {
                tracing::debug!(%initiative, error = %e, "hygiene: due-check failed");
                return;
            }
        }
        if self.cancel.is_cancelled() {
            return;
        }
        self.passes_started.fetch_add(1, Ordering::Relaxed);

        match run_and_record(&self.store, initiative, &self.cancel, false) {
            Ok(Some(report)) => tracing::info!(
                %initiative,
                archived = report.archived,
                demoted = report.demoted,
                promoted = report.promoted,
                skipped = report.skipped,
                stopped_early = report.stopped_early,
                "hygiene pass finished"
            ),
            Ok(None) => {}
            Err(e) => tracing::warn!(%initiative, error = %e, "hygiene pass failed"),
        }
    }

    /// Starts the periodic sweep. Without it the "N days since the last pass"
    /// trigger is dead for any initiative nobody opens: that condition is only
    /// ever evaluated when something touches the initiative.
    pub fn spawn_sweeper(&self) {
        if !self.enabled {
            tracing::info!("hygiene off (KAERU_MCP_HYGIENE_ENABLE=0; unset it to turn it on)");
            return;
        }
        let interval_secs = self.store.config().hygiene_sweep_interval_secs;
        let scheduler = self.clone();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(60)));
            // The first tick fires immediately; skip it so startup stays quiet.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let store = Arc::clone(&scheduler.store);
                        let names = tokio::task::spawn_blocking(move || {
                            kaeru_core::list_initiatives(&store).unwrap_or_default()
                        })
                        .await
                        .unwrap_or_default();
                        for name in names {
                            scheduler.consider(Some(&name));
                        }
                    }
                }
            }
        });
        tracing::info!(
            interval_secs,
            "hygiene sweeper started (also triggered by writes and by awake)"
        );
    }

    #[cfg(test)]
    pub fn is_disabled(&self) -> bool {
        !self.enabled
    }

    /// Passes started since this daemon came up.
    #[cfg(test)]
    pub fn passes_started(&self) -> usize {
        self.passes_started.load(Ordering::Relaxed)
    }
}

/// Runs one pass and writes the durable record of it: the detail lines go
/// into a `cold` episode so "what did the sweep do on the 12th" survives long
/// after the one-line headline has been delivered.
fn run_and_record(
    store: &Arc<Store>,
    initiative: &str,
    cancel: &CancellationToken,
    force: bool,
) -> kaeru_core::Result<Option<HygieneReport>> {
    let pause_ms = store.config().hygiene_batch_pause_ms;
    let cancel = cancel.clone();
    let pause = move || {
        if cancel.is_cancelled() {
            return false;
        }
        // Yield the (unfair) store guard to whoever is waiting for it.
        std::thread::sleep(Duration::from_millis(pause_ms));
        !cancel.is_cancelled()
    };
    let report = if force {
        hygiene::force_pass(store, initiative, pause)?
    } else {
        hygiene::run_pass(store, initiative, pause)?
    };

    let Some(report) = report else {
        return Ok(None);
    };
    if report.applied() == 0 {
        return Ok(Some(report));
    }

    // The episode is written inside a scope so it lands in the right
    // initiative; `run_pass` has already released the guard by now.
    let body = format!(
        "{}\n\n{}",
        report.summary(),
        report
            .lines
            .iter()
            .map(|l| format!("• {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("hygiene-{initiative}-{stamp}");
    let store_for_write = Arc::clone(store);
    store_for_write.scoped(Some(initiative), |s| -> kaeru_core::Result<()> {
        let id = kaeru_core::write_episode_with_layer(
            s,
            EpisodeKind::Action,
            Significance::Low,
            &name,
            &body,
            kaeru_core::Layer::Cold,
        )?;
        kaeru_core::attach_node(s, &id, initiative)?;
        Ok(())
    })?;

    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use kaeru_core::{EpisodeKind, KaeruConfig, Significance, Store, write_episode};

    use super::*;

    /// A store whose thresholds fire on a handful of nodes.
    fn eager_store() -> Arc<Store> {
        let mut cfg = KaeruConfig::defaults();
        cfg.hygiene_writes_trigger = 2;
        cfg.hygiene_batch_pause_ms = 0;
        Arc::new(Store::open_in_memory_with(cfg).expect("open"))
    }

    fn seed(store: &Store, initiative: &str, count: usize) {
        for i in 0..count {
            let id = write_episode(
                store,
                EpisodeKind::Observation,
                Significance::Low,
                &format!("note-{i}"),
                "body",
            )
            .expect("write");
            kaeru_core::attach_node(store, &id, initiative).expect("attach");
        }
    }

    /// Counts the pass-record episodes the scheduler leaves behind.
    fn pass_records(store: &Store) -> usize {
        kaeru_core::nodes_in_initiative(store, "proj")
            .map(|nodes| {
                nodes
                    .iter()
                    .filter(|b| b.name.starts_with("hygiene-"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// A burst shares the leading check and can request at most one recheck.
    /// Once the first pass resets the trigger, a recheck should find no work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_triggers_start_a_single_pass() {
        let store = eager_store();
        seed(&store, "proj", 6);

        let scheduler = HygieneScheduler::new(Arc::clone(&store), CancellationToken::new(), true);
        for _ in 0..8 {
            scheduler.consider(Some("proj"));
        }

        // Let the blocking pool drain.
        tokio::time::sleep(Duration::from_millis(400)).await;

        assert_eq!(
            scheduler.passes_started(),
            1,
            "the leading pass should start without waiting for the batch window"
        );
        wait_until(|| lock_pending(&scheduler.pending_checks).is_empty()).await;
        assert_eq!(scheduler.passes_started(), 1);
        assert!(pass_records(&store) <= 1);
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scheduler did not reach the expected state");
    }

    #[tokio::test]
    async fn writes_in_the_batch_window_get_a_trailing_pass() {
        let store = eager_store();
        seed(&store, "proj", 6);
        let scheduler = HygieneScheduler::new(Arc::clone(&store), CancellationToken::new(), true);

        scheduler.consider(Some("proj"));
        wait_until(|| {
            scheduler.passes_started() == 1 && scheduler.background_slot.available_permits() == 1
        })
        .await;

        assert_eq!(
            lock_pending(&scheduler.pending_checks).get("proj"),
            Some(&false)
        );
        seed(&store, "proj", 6);
        for _ in 0..8 {
            scheduler.consider(Some("proj"));
        }
        assert_eq!(
            lock_pending(&scheduler.pending_checks).get("proj"),
            Some(&true)
        );
        assert_eq!(scheduler.passes_started(), 1);

        wait_until(|| lock_pending(&scheduler.pending_checks).is_empty()).await;
        assert_eq!(scheduler.passes_started(), 2);
    }

    #[tokio::test]
    async fn queued_initiatives_share_the_slot_and_release_reservations_on_cancel() {
        let store = eager_store();
        seed(&store, "proj", 6);
        seed(&store, "other", 6);
        let cancel = CancellationToken::new();
        let scheduler = HygieneScheduler::new(store, cancel.clone(), true);
        let permit = scheduler
            .background_slot
            .acquire()
            .await
            .expect("slot open");

        scheduler.consider(Some("proj"));
        scheduler.clone().consider(Some("other"));
        scheduler.consider(Some("proj"));
        assert_eq!(lock_pending(&scheduler.pending_checks).len(), 2);
        tokio::task::yield_now().await;
        assert_eq!(scheduler.passes_started(), 0);

        cancel.cancel();
        wait_until(|| lock_pending(&scheduler.pending_checks).is_empty()).await;
        drop(permit);
        assert_eq!(scheduler.background_slot.available_permits(), 1);
        assert_eq!(scheduler.passes_started(), 0);
    }

    /// The disable switch is absolute: no pass, no record, whatever happens.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hygiene_off_by_default_never_runs() {
        let store = eager_store();
        seed(&store, "proj", 6);

        let scheduler = HygieneScheduler::new(Arc::clone(&store), CancellationToken::new(), false);
        scheduler.consider(Some("proj"));
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            scheduler.passes_started(),
            0,
            "an opt-out scheduler stayed idle"
        );
        assert_eq!(pass_records(&store), 0);
        assert!(scheduler.is_disabled());
    }

    /// A cross-initiative call has no scope to sweep and must not panic or
    /// spawn anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unscoped_call_is_ignored() {
        let store = eager_store();
        seed(&store, "proj", 6);

        let scheduler = HygieneScheduler::new(Arc::clone(&store), CancellationToken::new(), true);
        scheduler.consider(None);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(scheduler.passes_started(), 0);
        assert_eq!(pass_records(&store), 0);
    }
}
