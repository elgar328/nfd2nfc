//! A minimal FSEvents stream.
//!
//! Used instead of the `notify` crate because it needs things `notify` drops or hides:
//! - dropped-event notices whose path lies outside the watched roots (FSEvents may
//!   report `/` or a common ancestor);
//! - `OwnEvent` (via `MarkSelf`), to ignore the events caused by our own renames;
//! - the item-is-directory flag on renames, and event ids to resume from.
//!
//! Events are delivered on a private serial dispatch queue (`fsevent-sys` does not
//! bind the dispatch API, so the few functions needed are declared here); the
//! run-loop scheduling API is deprecated since macOS 13.

use fsevent_sys as fs;
use fsevent_sys::core_foundation as cf;
use log::error;
use std::ffi::{CString, OsStr, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use tokio::sync::mpsc;

pub use fs::{
    kFSEventStreamEventFlagEventIdsWrapped as IDS_WRAPPED,
    kFSEventStreamEventFlagHistoryDone as HISTORY_DONE,
    kFSEventStreamEventFlagItemCloned as CLONED, kFSEventStreamEventFlagItemCreated as CREATED,
    kFSEventStreamEventFlagItemIsDir as IS_DIR, kFSEventStreamEventFlagItemRenamed as RENAMED,
    kFSEventStreamEventFlagKernelDropped as KERNEL_DROPPED,
    kFSEventStreamEventFlagMustScanSubDirs as MUST_SCAN_SUBDIRS,
    kFSEventStreamEventFlagOwnEvent as OWN_EVENT,
    kFSEventStreamEventFlagRootChanged as ROOT_CHANGED,
    kFSEventStreamEventFlagUserDropped as USER_DROPPED,
};

/// Any of these means events were lost and the reported path must be rescanned.
pub const DROPPED: u32 = MUST_SCAN_SUBDIRS | USER_DROPPED | KERNEL_DROPPED;

/// Seconds FSEvents may wait to batch events (the first one is sent at once).
const LATENCY: f64 = 0.05;

/// Batches buffered between the callback and the event loop.
pub const CHANNEL_CAPACITY: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEvent {
    pub path: PathBuf,
    pub flags: u32,
    /// The event id (the tests check stream handovers with it).
    pub id: u64,
}

impl RawEvent {
    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }
}

pub type Batch = Vec<RawEvent>;

/// A path to watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    /// Whether events below the direct children are wanted.
    pub recursive: bool,
}

/// Where the callback delivers events.
#[derive(Clone)]
pub struct Sink {
    pub tx: mpsc::Sender<Batch>,
    /// Set when a batch had to be thrown away because the channel was full.
    pub overflow: Arc<AtomicBool>,
}

/// Decide in the callback whether an event is worth sending on.
///
/// Dropped-event notices always pass. Our own events are dropped unless they also
/// report a creation (a coalesced record may mix ours with someone else's). Other
/// events must lie inside a root (only one level deep for non-recursive roots) and
/// be either an NFD name or a folder that appeared.
pub fn keep(path: &Path, flags: u32, roots: &[Root]) -> bool {
    if flags & (DROPPED | ROOT_CHANGED) != 0 {
        return true;
    }
    if flags & OWN_EVENT != 0 && flags & (CREATED | CLONED) == 0 {
        return false;
    }
    let inside = roots.iter().any(|r| {
        if r.recursive {
            path.starts_with(&r.path)
        } else {
            path == r.path || path.parent() == Some(r.path.as_path())
        }
    });
    if !inside {
        return false;
    }
    let arrival = flags & IS_DIR != 0 && flags & (CREATED | RENAMED | CLONED) != 0;
    arrival || name_needs_conversion(path)
}

/// Whether the last component of `path` is a name with decomposed parts to compose.
pub(crate) fn name_needs_conversion(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| !nfd2nfc_core::is_composed(n))
}

/// What one stream has delivered so far. Each stream has its own.
#[derive(Debug, Default)]
pub struct StreamProgress {
    /// Highest id of a path event that has been handed to the event loop (or
    /// filtered out). Every change up to it has been delivered.
    pub latest_id: AtomicU64,
    /// Events received while replaying history, before filtering.
    pub raw_events: AtomicU64,
    /// The history replay has finished.
    pub history_done: AtomicBool,
    /// FSEvents reported that event ids wrapped around.
    pub ids_wrapped: AtomicBool,
    /// The event loop has been told about the wrap (see `take_wrap`).
    wrap_reported: AtomicBool,
    /// Still replaying history (events are historical).
    history_active: AtomicBool,
    /// The stream was given up: ignore everything it still delivers.
    abandoned: AtomicBool,
}

impl StreamProgress {
    /// Whether event ids wrapped around and the event loop has not been told yet
    /// (true once per stream).
    pub fn take_wrap(&self) -> bool {
        self.ids_wrapped.load(Ordering::Acquire) && !self.wrap_reported.swap(true, Ordering::AcqRel)
    }
}

struct Context {
    sink: Sink,
    roots: Vec<Root>,
    progress: Arc<StreamProgress>,
    /// Path events up to this id were already handled (the `since` id; 0 for none).
    /// With full history FSEvents also sends some older ones again.
    handled_through: u64,
}

extern "C" fn release_context(info: *const c_void) {
    // SAFETY: `info` is the Box created in `start`, released exactly once by FSEvents
    // when the stream is released, after the last callback.
    unsafe { drop(Box::from_raw(info as *mut Context)) };
}

/// Whether an event was handled before: a path event up to `handled_through`, unless
/// event ids wrapped around since (smaller ids are new then). Notices (dropped events,
/// a changed root, wrapped ids) are always kept.
fn already_handled(flags: u32, id: u64, handled_through: u64, wrapped: bool) -> bool {
    flags & (IDS_WRAPPED | ROOT_CHANGED | DROPPED) == 0 && !wrapped && id <= handled_through
}

extern "C" fn callback(
    _stream: fs::FSEventStreamRef,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const fs::FSEventStreamEventFlags,
    event_ids: *const fs::FSEventStreamEventId,
) {
    if num_events == 0 {
        return;
    }
    // SAFETY: FSEvents passes `num_events` C strings, flags and ids, and the context
    // pointer given at creation, which lives until `release_context`.
    let (ctx, paths, flags, ids) = unsafe {
        (
            &*(info as *const Context),
            std::slice::from_raw_parts(event_paths as *const *const libc::c_char, num_events),
            std::slice::from_raw_parts(event_flags, num_events),
            std::slice::from_raw_parts(event_ids, num_events),
        )
    };
    let progress = &ctx.progress;
    if progress.abandoned.load(Ordering::Acquire) {
        return;
    }
    if progress.history_active.load(Ordering::Acquire) {
        progress
            .raw_events
            .fetch_add(num_events as u64, Ordering::AcqRel);
    }
    let mut batch = Vec::new();
    let mut max_id = 0u64;
    for i in 0..num_events {
        if flags[i] & IDS_WRAPPED != 0 {
            progress.ids_wrapped.store(true, Ordering::Release);
        }
        if flags[i] & HISTORY_DONE != 0 {
            progress.history_active.store(false, Ordering::Release);
            progress.history_done.store(true, Ordering::Release);
            continue;
        }
        let wrapped = progress.ids_wrapped.load(Ordering::Acquire);
        if already_handled(flags[i], ids[i], ctx.handled_through, wrapped) {
            continue;
        }
        // Only real path events count towards the resume point.
        if flags[i] & (IDS_WRAPPED | ROOT_CHANGED) == 0 {
            max_id = max_id.max(ids[i]);
        }
        // SAFETY: each path is a NUL-terminated C string owned by FSEvents.
        let bytes = unsafe { std::ffi::CStr::from_ptr(paths[i]) }.to_bytes();
        let path = Path::new(OsStr::from_bytes(bytes));
        if keep(path, flags[i], &ctx.roots) {
            batch.push(RawEvent {
                path: path.to_path_buf(),
                flags: flags[i],
                id: ids[i],
            });
        }
    }
    if !batch.is_empty() && ctx.sink.tx.try_send(batch).is_err() {
        // Never block here: a slow callback makes FSEvents drop events.
        ctx.sink.overflow.store(true, Ordering::Release);
    }
    // Only after the batch is in the channel: the event loop sees the events no
    // later than it sees their ids.
    if max_id > 0 {
        progress.latest_id.fetch_max(max_id, Ordering::AcqRel);
    }
}

/// A libdispatch queue (`dispatch_queue_t`).
type DispatchQueue = *mut c_void;

unsafe extern "C" {
    fn FSEventStreamSetDispatchQueue(stream: fs::FSEventStreamRef, queue: DispatchQueue);
    fn dispatch_queue_create(label: *const libc::c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_sync_f(
        queue: DispatchQueue,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: DispatchQueue);
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> cf::CFRef;
    fn CFUUIDCreateString(alloc: cf::CFAllocatorRef, uuid: cf::CFRef) -> cf::CFStringRef;
    fn CFStringCreateWithBytes(
        alloc: cf::CFAllocatorRef,
        bytes: *const u8,
        num_bytes: cf::CFIndex,
        encoding: cf::CFStringEncoding,
        is_external: cf::Boolean,
    ) -> cf::CFStringRef;
}

extern "C" fn dispatch_noop(_: *mut c_void) {}

/// The most recent event id, system-wide.
pub fn current_event_id() -> u64 {
    // SAFETY: plain call without arguments.
    unsafe { fs::FSEventsGetCurrentEventId() }
}

/// The FSEvents database id of the volume `dev`, or `None` if the volume keeps no
/// change history.
pub fn volume_uuid(dev: u64) -> Option<String> {
    // SAFETY: Core Foundation calls; every object created here is released.
    unsafe {
        let uuid = FSEventsCopyUUIDForDevice(dev as libc::dev_t);
        if uuid.is_null() {
            return None;
        }
        let s = CFUUIDCreateString(cf::kCFAllocatorDefault, uuid);
        cf::CFRelease(uuid);
        if s.is_null() {
            return None;
        }
        let mut buf = [0 as libc::c_char; 64];
        let ok = cf::CFStringGetCString(
            s,
            buf.as_mut_ptr(),
            buf.len() as cf::CFIndex,
            cf::kCFStringEncodingUTF8,
        );
        cf::CFRelease(s);
        if !ok {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// A running FSEvents stream. Dropping it delivers what it still holds (unless it
/// was abandoned) and stops it.
pub struct EventStream {
    stream: fs::FSEventStreamRef,
    queue: DispatchQueue,
    progress: Arc<StreamProgress>,
}

// SAFETY: FSEvents streams and dispatch queues may be used from any thread; the
// stream is only started and torn down by its owner, and callbacks run on the queue.
unsafe impl Send for EventStream {}

impl EventStream {
    /// Start watching `roots`. Returns `None` when there is nothing to watch.
    ///
    /// With `since`, the change history after that id is replayed first, then live
    /// events follow. `prev_latest` carries the resume point over from the stream
    /// this one replaces.
    pub fn start(
        roots: &[Root],
        sink: Sink,
        since: Option<u64>,
        prev_latest: u64,
    ) -> std::io::Result<Option<EventStream>> {
        if roots.is_empty() {
            return Ok(None);
        }
        let progress = Arc::new(StreamProgress::default());
        let initial = match since {
            Some(id) => {
                progress.history_active.store(true, Ordering::Release);
                id
            }
            // Only live events: whatever happened before is covered otherwise (a
            // startup scan, or the full scan that follows an abandoned replay).
            None => current_event_id().max(prev_latest),
        };
        progress.latest_id.store(initial, Ordering::Release);

        let (stream, queue) = create_stream(roots, sink, progress.clone(), since)?;
        Ok(Some(EventStream {
            stream,
            queue,
            progress,
        }))
    }

    /// Start a stream that takes over from one about to be dropped.
    ///
    /// It replays the history from the current event id instead of starting "now":
    /// ids are given when an event reaches FSEvents, and an event that reaches it
    /// before the new stream is registered would otherwise reach neither stream if
    /// the old one is stopped first. Events up to that id are delivered by the old
    /// stream when it is dropped (flushed), later ones by this one, some by both.
    /// Changes in newly watched folders from before now are covered by the config
    /// scan that comes with them.
    pub fn start_replacement(roots: &[Root], sink: Sink) -> std::io::Result<Option<EventStream>> {
        Self::start(roots, sink, Some(current_event_id()), 0)
    }

    pub fn progress(&self) -> &Arc<StreamProgress> {
        &self.progress
    }

    /// Give the stream up: it delivers nothing more, is not flushed, and is torn
    /// down on its own thread so the caller never waits for a long history.
    pub fn abandon(self) {
        self.progress.abandoned.store(true, Ordering::Release);
        let _ = thread::Builder::new()
            .name("nfd2nfc-fsevents-drop".to_string())
            .spawn(move || drop(self));
    }
}

/// Build the CFArray of root paths. Roots that cannot be expressed are skipped.
fn paths_array(roots: &[Root]) -> cf::CFMutableArrayRef {
    // SAFETY: plain Core Foundation calls; every created string is released after
    // being added (the array retains it).
    unsafe {
        let array =
            cf::CFArrayCreateMutable(cf::kCFAllocatorDefault, 0, &cf::kCFTypeArrayCallBacks);
        for root in roots {
            let bytes = root.path.as_os_str().as_bytes();
            if CString::new(bytes).is_err() {
                error!("Cannot watch path with a NUL byte: {}", root.path.display());
                continue;
            }
            let s = CFStringCreateWithBytes(
                cf::kCFAllocatorDefault,
                bytes.as_ptr(),
                bytes.len() as cf::CFIndex,
                cf::kCFStringEncodingUTF8,
                0,
            );
            if s.is_null() {
                error!(
                    "Cannot watch path that is not UTF-8: {}",
                    root.path.display()
                );
                continue;
            }
            cf::CFArrayAppendValue(array, s);
            cf::CFRelease(s);
        }
        array
    }
}

/// Create and start a stream delivering to a new serial queue.
fn create_stream(
    roots: &[Root],
    sink: Sink,
    progress: Arc<StreamProgress>,
    since: Option<u64>,
) -> std::io::Result<(fs::FSEventStreamRef, DispatchQueue)> {
    let fail = |msg: &str| Err(std::io::Error::other(msg.to_string()));
    let paths = paths_array(roots);
    // SAFETY: `paths` was just created.
    if unsafe { cf::CFArrayGetCount(paths) } == 0 {
        unsafe { cf::CFRelease(paths) };
        return fail("no watchable paths");
    }
    let info = Box::into_raw(Box::new(Context {
        sink,
        roots: roots.to_vec(),
        progress,
        handled_through: since.unwrap_or(0),
    }));
    let context = fs::FSEventStreamContext {
        version: 0,
        info: info as *mut c_void,
        retain: None,
        release: Some(release_context),
        copy_description: None,
    };
    let mut flags = fs::kFSEventStreamCreateFlagFileEvents
        | fs::kFSEventStreamCreateFlagNoDefer
        | fs::kFSEventStreamCreateFlagMarkSelf
        | fs::kFSEventStreamCreateFlagWatchRoot;
    if since.is_some() {
        // Without it, history stored around the resume point may be skipped.
        flags |= fs::kFSEventStreamCreateFlagFullHistory;
    }

    // SAFETY: arguments are valid; FSEvents copies the context and the paths.
    let stream = unsafe {
        fs::FSEventStreamCreate(
            cf::kCFAllocatorDefault,
            callback,
            &context,
            paths,
            since.unwrap_or(fs::kFSEventStreamEventIdSinceNow),
            LATENCY,
            flags,
        )
    };
    // SAFETY: the stream holds its own reference to the paths.
    unsafe { cf::CFRelease(paths) };
    if stream.is_null() {
        // The context was never handed over, so free it here.
        // SAFETY: `info` came from Box::into_raw above and was not released.
        unsafe { drop(Box::from_raw(info)) };
        return fail("FSEventStreamCreate failed");
    }

    // SAFETY: the stream was just created and is only used here until returned.
    // Releasing it frees the context through `release_context`.
    unsafe {
        let queue = dispatch_queue_create(
            c"io.github.elgar328.nfd2nfc.fsevents".as_ptr(),
            std::ptr::null(),
        );
        if queue.is_null() {
            fs::FSEventStreamRelease(stream);
            return fail("dispatch_queue_create failed");
        }
        FSEventStreamSetDispatchQueue(stream, queue);
        if fs::FSEventStreamStart(stream) == 0 {
            fs::FSEventStreamInvalidate(stream);
            fs::FSEventStreamRelease(stream);
            dispatch_release(queue);
            return fail("FSEventStreamStart failed");
        }
        Ok((stream, queue))
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        // SAFETY: the stream and queue are owned by this value and torn down once,
        // never from the queue itself (callbacks only touch their context).
        unsafe {
            // Deliver what is still waiting out the latency before stopping, unless
            // the stream was given up (it may still hold a long history).
            if !self.progress.abandoned.load(Ordering::Acquire) {
                fs::FSEventStreamFlushSync(self.stream);
            }
            fs::FSEventStreamStop(self.stream);
            fs::FSEventStreamInvalidate(self.stream);
            // No callback is scheduled after invalidation; wait for one that may
            // still be running before its context is freed.
            dispatch_sync_f(self.queue, std::ptr::null_mut(), dispatch_noop);
            // Frees the context through `release_context`.
            fs::FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn root(p: &str, recursive: bool) -> Root {
        Root {
            path: PathBuf::from(p),
            recursive,
        }
    }

    #[test]
    fn filter_rules() {
        let roots = [root("/w", true), root("/t", false)];
        let nfd = "\u{1100}\u{1161}";
        let f = |p: &str, flags: u32| keep(Path::new(p), flags, &roots);

        // Dropped events pass from anywhere.
        assert!(f("/", MUST_SCAN_SUBDIRS));
        assert!(f("/Users", KERNEL_DROPPED));
        // NFD names inside roots; top-level roots only one level deep.
        assert!(f(&format!("/w/a/{nfd}"), CREATED));
        assert!(f(&format!("/t/{nfd}"), CREATED));
        assert!(!f(&format!("/t/a/{nfd}"), CREATED));
        assert!(!f(&format!("/elsewhere/{nfd}"), CREATED));
        // NFC files are not sent; folders that appear are.
        assert!(!f("/w/a.txt", CREATED));
        assert!(f("/w/folder", CREATED | IS_DIR));
        assert!(f("/w/folder", RENAMED | IS_DIR));
        // Our own renames are dropped, unless the record also reports a creation.
        assert!(!f(&format!("/w/{nfd}"), RENAMED | OWN_EVENT));
        assert!(f("/w/folder", CREATED | IS_DIR | OWN_EVENT));
    }

    #[test]
    fn already_handled_until_ids_wrap() {
        assert!(already_handled(CREATED, 5, 10, false));
        assert!(!already_handled(CREATED, 11, 10, false));
        // After a wrap, small ids are new events.
        assert!(!already_handled(CREATED, 5, 10, true));
        // Notices always pass.
        for notice in [MUST_SCAN_SUBDIRS, ROOT_CHANGED, IDS_WRAPPED] {
            assert!(!already_handled(notice, 5, 10, false));
        }
        let progress = StreamProgress::default();
        assert!(!progress.take_wrap());
        progress.ids_wrapped.store(true, Ordering::Release);
        assert!(progress.take_wrap());
        assert!(!progress.take_wrap());
    }

    /// Collect events until `pred` holds or the timeout passes.
    fn wait_for(
        rx: &mut mpsc::Receiver<Batch>,
        timeout: Duration,
        pred: impl Fn(&RawEvent) -> bool,
    ) -> Option<RawEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(batch) => {
                    if let Some(e) = batch.into_iter().find(|e| pred(e)) {
                        return Some(e);
                    }
                }
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
        None
    }

    #[test]
    fn delivers_foreign_events_and_marks_own_ones() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
        let sink = Sink {
            tx,
            overflow: Arc::new(AtomicBool::new(false)),
        };
        let stream = EventStream::start(
            &[Root {
                path: dir.clone(),
                recursive: true,
            }],
            sink,
            None,
            0,
        )
        .unwrap()
        .unwrap();
        thread::sleep(Duration::from_millis(200));

        // Created by another process: delivered.
        let nfd_file = dir.join("\u{1100}\u{1161}.txt");
        Command::new("touch").arg(&nfd_file).status().unwrap();
        let e = wait_for(&mut rx, Duration::from_secs(5), |e| e.path == nfd_file)
            .expect("foreign event");
        assert!(!e.has(OWN_EVENT));

        // A folder moved in by another process: delivered with the folder flag.
        let outside = tempfile::TempDir::new().unwrap();
        let moved_src = outside.path().join("moved");
        std::fs::create_dir(&moved_src).unwrap();
        let moved = dir.join("moved");
        Command::new("mv")
            .arg(&moved_src)
            .arg(&moved)
            .status()
            .unwrap();
        let e =
            wait_for(&mut rx, Duration::from_secs(5), |e| e.path == moved).expect("folder event");
        assert!(e.has(IS_DIR));

        // Renamed by this process: filtered out in the callback.
        let own_src = dir.join("\u{1100}\u{1161}2.txt");
        Command::new("touch").arg(&own_src).status().unwrap();
        wait_for(&mut rx, Duration::from_secs(5), |e| e.path == own_src).expect("foreign create");
        let own_dst = dir.join("\u{AC00}2.txt");
        std::fs::rename(&own_src, &own_dst).unwrap();
        let own = wait_for(&mut rx, Duration::from_secs(1), |e| {
            e.path == own_src && !e.has(CREATED)
        });
        assert!(own.is_none(), "own rename should be filtered: {own:?}");

        drop(stream);
    }

    fn test_stream(dir: &Path) -> (EventStream, mpsc::Receiver<Batch>) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let sink = Sink {
            tx,
            overflow: Arc::new(AtomicBool::new(false)),
        };
        let root = Root {
            path: dir.to_path_buf(),
            recursive: true,
        };
        let stream = EventStream::start(&[root], sink, None, 0).unwrap().unwrap();
        (stream, rx)
    }

    fn drain(rx: &mut mpsc::Receiver<Batch>) -> Vec<RawEvent> {
        let mut out = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            out.extend(batch);
        }
        out
    }

    /// Replacing a stream loses nothing: an event from right before the swap is
    /// delivered by the old stream or the new one, and the new stream's resume
    /// point does not pass it. (With a new stream that starts "now", about one swap
    /// in a few hundred lost the event here.)
    #[test]
    fn replacing_a_stream_loses_no_event() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let (mut by_old, mut by_new) = (0, 0);
        let mut slowest = Duration::ZERO;
        for round in 0..20 {
            let (old, mut old_rx) = test_stream(&dir);
            thread::sleep(Duration::from_millis(50));
            let file = dir.join(format!("\u{1100}\u{1161}{round}"));
            Command::new("touch").arg(&file).status().unwrap();
            // As `replace_stream` does: start the new one, then drop the old one.
            let (tx, mut new_rx) = mpsc::channel(CHANNEL_CAPACITY);
            let sink = Sink {
                tx,
                overflow: Arc::new(AtomicBool::new(false)),
            };
            let root = Root {
                path: dir.clone(),
                recursive: true,
            };
            let new = EventStream::start_replacement(&[root], sink)
                .unwrap()
                .unwrap();
            let new_start = new.progress().latest_id.load(Ordering::Acquire);
            drop(old);
            let old_events = drain(&mut old_rx);
            let swapped = Instant::now();
            let deadline = swapped + Duration::from_secs(10);
            let mut new_events = Vec::new();
            while Instant::now() < deadline && !new_events.iter().any(|e: &RawEvent| e.path == file)
            {
                thread::sleep(Duration::from_millis(20));
                new_events.extend(drain(&mut new_rx));
            }
            assert!(
                new_events.iter().all(|e| e.id > new_start),
                "round {round}: the new stream sent events it starts after"
            );
            let old_has = old_events.iter().find(|e| e.path == file);
            let new_has = new_events.iter().find(|e| e.path == file);
            match (old_has, new_has) {
                (Some(_), _) => by_old += 1,
                (None, Some(e)) => {
                    slowest = slowest.max(swapped.elapsed());
                    // A resume point saved right after the swap must not pass it.
                    assert!(
                        e.id > new_start,
                        "round {round}: resume point {new_start} passes event {}",
                        e.id
                    );
                    by_new += 1;
                }
                (None, None) => panic!("round {round}: event lost in the swap"),
            }
            drop(new);
        }
        eprintln!(
            "delivered by the old stream: {by_old}, by the new one: {by_new} (slowest {slowest:?})"
        );
    }

    #[test]
    fn replays_history_since_an_event_id() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let since = current_event_id();
        // Made by another process while "the watcher is off".
        let nfd_file = dir.join("\u{1100}\u{1161}.txt");
        Command::new("touch").arg(&nfd_file).status().unwrap();
        thread::sleep(Duration::from_millis(500));

        let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
        let sink = Sink {
            tx,
            overflow: Arc::new(AtomicBool::new(false)),
        };
        let stream = EventStream::start(
            &[Root {
                path: dir.clone(),
                recursive: true,
            }],
            sink,
            Some(since),
            0,
        )
        .unwrap()
        .unwrap();
        // Created before the stream started: it can only come from the history.
        wait_for(&mut rx, Duration::from_secs(5), |e| e.path == nfd_file)
            .expect("replayed file event");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !stream.progress().history_done.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(stream.progress().history_done.load(Ordering::Acquire));
        assert!(stream.progress().latest_id.load(Ordering::Acquire) >= since);

        let dev = std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(&dir).unwrap());
        assert!(volume_uuid(dev as u64).is_some());
        stream.abandon();
    }

    #[test]
    fn only_names_with_decomposed_parts_need_conversion() {
        // U+FA19 is a CJK compatibility ideograph, U+212B the Angstrom sign; "한" is
        // U+D55C, or its jamo U+1112 U+1161 U+11AB.
        assert!(!name_needs_conversion(Path::new("/a/\u{FA19}\u{793E}.txt")));
        assert!(!name_needs_conversion(Path::new("/a/\u{212B}")));
        assert!(name_needs_conversion(Path::new(
            "/a/\u{1112}\u{1161}\u{11AB}"
        )));
        assert!(name_needs_conversion(Path::new(
            "/a/\u{1112}\u{1161}\u{11AB}\u{FA19}"
        )));
        assert!(!name_needs_conversion(Path::new("/a/\u{D55C}\u{FA19}")));
    }
}
