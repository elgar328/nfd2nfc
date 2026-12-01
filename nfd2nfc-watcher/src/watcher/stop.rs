//! Stopping: save the resume point when everything up to it was handled.

use super::events::{Handling, Seen, mark_dirty, merge_batch, process_path, spawn_arrival_checks};
use super::state::Active;
use crate::fsevents::{Batch, Sink};
use crate::resume::{self, ResumeState};
use log::{debug, warn};
use nfd2nfc_core::scan::rules_fingerprint;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// The resume point to save if everything up to it has been handled, else `None`.
fn resume_state(
    active: &Active,
    h: &Handling,
    rx: &mpsc::Receiver<Batch>,
    pending: &HashMap<PathBuf, Seen>,
    sink: &Sink,
) -> Option<ResumeState> {
    if !active.coverage_ok || active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
        return None;
    }
    // Snapshot first: anything checked below was delivered no later than this id.
    let event_id = active.latest_id();
    // Rename tasks request their arrival scans before they end, so check them
    // before the queue.
    let quiet = h.in_flight.load(Ordering::Acquire) == 0
        && rx.is_empty()
        && pending.is_empty()
        && h.queue.is_idle()
        && !sink.overflow.load(Ordering::Acquire)
        && active.replay.is_none();
    if !quiet {
        return None;
    }
    // Read again: a rename task marks the run dirty before it stops counting as in
    // flight, and a scan before its lane goes idle, so a failure that finished
    // during the checks above is seen here.
    if active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
        return None;
    }
    let (_, uuid) = resume::data_volume()?;
    Some(ResumeState {
        version: resume::build_id()?.to_string(),
        config_hash: active.applied_hash.clone(),
        rules_fingerprint: rules_fingerprint(&active.root_inodes, &active.protect),
        uuid,
        event_id,
        last_full_scan: active.last_full_scan,
    })
}

/// Stopping: finish pending work for a moment and save the resume point if
/// everything was handled; otherwise make sure the next start scans in full.
pub(super) async fn save_on_stop(
    active: &Active,
    h: &Handling,
    rx: &mut mpsc::Receiver<Batch>,
    pending: &mut HashMap<PathBuf, Seen>,
    sink: &Sink,
) {
    // Nothing to wait for when saving is already ruled out.
    if active.replay.is_some()
        || !active.coverage_ok
        || active.dirty.load(Ordering::Acquire)
        || h.queue.dirty()
        || resume::build_id().is_none()
        || resume::data_volume().is_none()
    {
        resume::discard();
        return;
    }
    let deadline = Instant::now() + resume::DRAIN_TIMEOUT;
    loop {
        // Events were lost: there is no point in waiting.
        if sink.overflow.load(Ordering::Acquire) {
            debug!("Not saving the change history position: events were dropped.");
            resume::discard();
            return;
        }
        let (_, rules) = h.queue.rules().snapshot();
        while let Ok(batch) = rx.try_recv() {
            if !merge_batch(pending, batch).is_empty() {
                mark_dirty(&h.dirty, "events arrived while stopping");
            }
        }
        let checks = pending
            .drain()
            .filter_map(|(path, seen)| process_path(path, seen, &rules, h))
            .collect();
        spawn_arrival_checks(checks, h);
        if active.dirty.load(Ordering::Acquire) || h.queue.dirty() {
            debug!("Not saving the change history position: something went wrong.");
            resume::discard();
            return;
        }
        if let Some(state) = resume_state(active, h, rx, pending, sink) {
            match resume::save(&state) {
                Ok(()) => debug!("Saved the change history position for the next start."),
                Err(e) => {
                    warn!("Failed to save the change history position: {}", e);
                    resume::discard();
                }
            }
            return;
        }
        if Instant::now() >= deadline {
            debug!("Not saving the change history position: work was still pending.");
            resume::discard();
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
