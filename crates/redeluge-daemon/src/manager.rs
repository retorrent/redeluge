// SPDX-License-Identifier: GPL-3.0-or-later
//! The torrent manager.
//!
//! # Why a thread rather than a lock
//!
//! The libtorrent session is `Send` but not `Sync`, and its alert loop parks on
//! a blocking call. Putting it behind a mutex would mean either holding that
//! mutex across the blocking wait, which stalls every caller, or waking
//! constantly, which burns a core. So the session lives on one thread that owns
//! it outright, and everything else sends it work.
//!
//! Work is a closure rather than a command enum. Fifty-odd operations would
//! otherwise be fifty-odd variants, each with its own reply type, for no gain.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use redeluge_libtorrent::{
    flags, AddTorrent, Alert, AlertKind, FlagChange, Session, SessionSettings,
    TorrentStatus as LtStatus,
};
use tokio::sync::oneshot;

use crate::events::Event;
use crate::state::TorrentState;
use crate::torrent::{Torrent, TorrentOptions};

/// What the session thread owns.
pub struct SessionState {
    pub session: Session,
    pub torrents: BTreeMap<String, Torrent>,
    /// Set by `core.pause_session`, which pauses everything at once.
    pub session_paused: bool,
    /// The address libtorrent last observed for us.
    pub external_ip: Option<String>,
    /// The last session counters, from `session_stats_alert`.
    pub counters: Vec<i64>,
    /// Resume data waiting to be written, by infohash.
    pub resume_data: BTreeMap<String, Vec<u8>>,
    /// When each download was first seen transferring below the idle rule's
    /// rate. Here rather than in the task that maintains it, because the
    /// torrent status reports the countdown and has to read the same numbers
    /// the rule is acting on.
    pub idle_since: BTreeMap<String, f64>,
    /// Whether a filesystem the session writes to is under the disk-space
    /// rule's floor. Written by that rule, read by the idle one, which must
    /// not start a download it was holding while there is nowhere to put it.
    pub low_space: bool,
    /// Which torrents the session-wide pause actually stopped.
    ///
    /// Resuming the session must start those and only those. It used to resume
    /// everything, so a torrent paused by hand, by the share-ratio rule or by
    /// the idle rule was started again by the next session resume, and the
    /// scheduler performs one at startup: every pause was lost on restart.
    pub paused_by_session: std::collections::BTreeSet<String>,
    /// What the daemon has done on its own, for the interface to show.
    ///
    /// Shared with everything else that acts by itself: the rules on this
    /// thread and the ones on the async side write to the same history, or it
    /// would answer "why is this paused" for half the reasons.
    pub activity: std::sync::Arc<crate::activity::Log>,
    /// Which torrents already carry their tracker's limits, and which
    /// version of them.
    ///
    /// Keyed by torrent, holding the rule's fingerprint. It is how the limits
    /// are applied when a torrent is first seen under a rule and again when
    /// the rule changes, without being re-applied every minute: a standing
    /// rule that overwrote a limit somebody set by hand, every minute, would
    /// be unusable. Not saved: after a restart every torrent is seen for the
    /// first time again, and re-applying a rule that has not changed writes
    /// the same numbers.
    pub tracker_limits: BTreeMap<String, String>,
    /// When each tracker domain last went up or down. Saved: see
    /// `trackerinfo::Changes`.
    pub tracker_changes: crate::trackerinfo::Changes,
    /// Torrents that are not to be downloaded. See `banned.rs`.
    pub banned: crate::banned::Banned,
    /// Which *arr instance each label reports to. See `arr.rs`.
    pub arr: crate::arr::Settings,
    /// The first tracker each torrent lists, for the fallback below.
    ///
    /// Only the first, and only its URL: that is all the fallback reads. The
    /// list itself is never served from here, because what a client asks the
    /// `trackers` key for includes how each one is doing, and that changes
    /// with every announce.
    ///
    /// Not saved. It is rebuilt the first time each torrent is looked at.
    first_tracker: BTreeMap<String, String>,
    /// Where each torrent's byte count last moved, in its own active seconds.
    ///
    /// The clock the stuck rule measures from. Not saved, deliberately: a
    /// restart sets every clock again, so the rule that deletes files waits
    /// longer than asked rather than shorter. `stuck.rs` says why the wall
    /// clock will not do.
    pub progress_marks: BTreeMap<String, crate::features::stuck::Mark>,
    /// The paths of archive targets that did not answer the last probe.
    ///
    /// Read by everything that would touch files there — removal with data,
    /// moves, the disk-space rule — so that none of them acts on a mount that
    /// is down or hangs. See `archive.rs`.
    pub archive_offline: Vec<String>,
    /// What each peer has done, across connections and restarts.
    ///
    /// Written by the sampler on the async side and saved from this thread on
    /// the way out, which is the only moment the connection counters have to
    /// be forgotten.
    pub peers: std::sync::Arc<std::sync::Mutex<crate::peers::Ledger>>,
    /// Where peer countries come from, when the operator provided a database.
    countries: Option<crate::geoip::CountryLookup>,
    pub(crate) config_dir: PathBuf,
    /// Set when something changed that the state file does not yet reflect.
    dirty: bool,
    /// The thread that puts state files on disk.
    ///
    /// This thread serialises, that one writes. Every call a client makes goes
    /// through this thread, so a write that happens on it is a write every
    /// client waits for.
    writer: crate::statewriter::StateWriter,
    /// Work handed back by helper threads, run on the next pass of the loop.
    ///
    /// Not a sender on the job channel: one held here would keep the channel
    /// open for ever, and the thread would never notice it should stop.
    pub(crate) deferred: std::sync::Arc<std::sync::Mutex<Vec<Job>>>,
}

impl SessionState {
    /// The other torrents seeding this one's files from the same place: its
    /// cross-seed source and the source's other cross-seeds, or its own.
    pub fn sharing_files(&self, id: &str) -> Vec<String> {
        let Some(torrent) = self.torrents.get(id) else {
            return Vec::new();
        };
        let root = if torrent.options.xseed_of.is_empty() {
            id
        } else {
            torrent.options.xseed_of.as_str()
        };
        let place = &torrent.options.save_path;
        self.torrents
            .iter()
            .filter(|(other, t)| {
                other.as_str() != id
                    && (other.as_str() == root || t.options.xseed_of == root)
                    && &t.options.save_path == place
            })
            .map(|(other, _)| other.clone())
            .collect()
    }

    /// The tracker whose rules a torrent follows. A cross-seed follows its
    /// source's: they share the files, and the other tracker's move or
    /// removal would take them from under the source.
    pub fn rule_host(&mut self, status: &LtStatus) -> String {
        let source = self
            .torrents
            .get(&status.info_hash)
            .map(|torrent| torrent.options.xseed_of.clone())
            .unwrap_or_default();
        let source = (!source.is_empty())
            .then(|| self.session.torrent_status(&source).ok())
            .flatten();
        let status = source.as_ref().unwrap_or(status);
        let trackers = self.tracker_list(status, false);
        crate::torrent::tracker_host(&crate::torrent::current_tracker(
            &status.current_tracker,
            &trackers,
        ))
    }

    /// Whether removing this torrent with its files has to wait: they are on
    /// an archive that is offline, and a deletion half done on a mount that
    /// comes back is the worst outcome there is.
    pub fn removal_blocked(&self, id: &str, with_data: bool) -> bool {
        with_data
            && self
                .session
                .torrent_status(id)
                .is_ok_and(|status| self.on_offline_archive(&status.save_path))
    }

    /// Whether a path is on an archive target that is offline.
    pub fn on_offline_archive(&self, path: &str) -> bool {
        self.archive_offline
            .iter()
            .any(|root| crate::features::archive::is_under(path, root))
    }

    /// Where per-torrent files live: state, resume data, and `.torrent` copies.
    pub fn state_dir(&self) -> PathBuf {
        self.config_dir.join("state")
    }

    /// Writes the rules' clocks: how long each download has been idle and
    /// where each stopped making progress. Without them, every restart gave
    /// every torrent a fresh start against the idle and stuck rules.
    pub fn save_clocks(&self) {
        let body = serde_json::to_vec(&serde_json::json!({
            "idle_since": self.idle_since,
            "progress_marks": self.progress_marks,
        }));
        match body {
            Ok(bytes) => {
                self.writer.write(crate::statewriter::Write {
                    path: self.state_dir().join("clocks.json"),
                    bytes,
                    keep_backup: false,
                });
            }
            Err(err) => tracing::warn!(error = %err, "could not serialise the rule clocks"),
        }
        if let Ok(bytes) = serde_json::to_vec(&self.activity.to_json()) {
            self.writer.write(crate::statewriter::Write {
                path: self.state_dir().join("activity.json"),
                bytes,
                keep_backup: false,
            });
        }
    }

    /// Reads what [`save_clocks`](Self::save_clocks) wrote. A missing or bad
    /// file is a fresh start, which is what there was before it existed.
    fn load_clocks(&mut self) {
        #[derive(serde::Deserialize)]
        struct Clocks {
            #[serde(default)]
            idle_since: BTreeMap<String, f64>,
            #[serde(default)]
            progress_marks: BTreeMap<String, crate::features::stuck::Mark>,
        }
        if let Some(history) = std::fs::read_to_string(self.state_dir().join("activity.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        {
            self.activity.restore(&history);
        }
        let path = self.state_dir().join("clocks.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        match serde_json::from_str::<Clocks>(&text) {
            Ok(clocks) => {
                self.idle_since = clocks.idle_since;
                self.progress_marks = clocks.progress_marks;
            }
            Err(err) => tracing::warn!(path = %path.display(), error = %err,
                "could not read the rule clocks; starting them again"),
        }
    }

    /// Loads the country database named by the configuration, if there is one.
    pub fn set_country_lookup(&mut self, lookup: Option<crate::geoip::CountryLookup>) {
        self.countries = lookup;
    }

    /// The country of a peer address, when a database is loaded.
    pub fn country_of(&self, address: &str) -> Option<String> {
        self.countries
            .as_ref()
            .and_then(|lookup| lookup.country_of_text(address))
    }

    /// The country's name, for the tooltip beside the flag.
    pub fn country_name_of(&self, address: &str) -> Option<String> {
        self.countries
            .as_ref()
            .and_then(|lookup| lookup.name_of_text(address))
    }

    /// Both at once, which is what the peer list wants: one search of the
    /// database per peer rather than two.
    pub fn country_and_name_of(&self, address: &str) -> (Option<String>, Option<String>) {
        match self.countries.as_ref() {
            Some(lookup) => lookup.country_and_name_of_text(address),
            None => (None, None),
        }
    }

    /// A torrent's tracker list, fetched only when the answer needs it.
    ///
    /// `trackers()` copies every announce entry, with each of its endpoints,
    /// under the session's lock, and every caller of this sits in a loop over
    /// the whole library. Two things want the list: the `trackers` status key,
    /// and the fallback [`crate::torrent::current_tracker`] makes when
    /// libtorrent has not announced yet. When `current_tracker` is set and
    /// nobody asked for the list, neither applies and an empty list is the
    /// same answer for less work.
    pub fn tracker_list(
        &mut self,
        status: &LtStatus,
        needs_list: bool,
    ) -> Vec<redeluge_libtorrent::TrackerEntry> {
        if needs_list {
            let list = self.session.trackers(&status.info_hash).unwrap_or_default();
            self.note_first_tracker(&status.info_hash, &list);
            return list;
        }
        if !status.current_tracker.is_empty() {
            return Vec::new();
        }

        // Nothing has been announced to, so the fallback is the first tracker
        // the torrent lists — and that does not change while the daemon runs,
        // except where this cache is dropped. Asking libtorrent for it costs
        // about thirty microseconds: `torrent_handle` methods are answered by
        // libtorrent's own thread, so each one is a round trip between
        // threads whatever it returns. Thirty microseconds is nothing until
        // it is once per torrent, four times a second, and then it is the
        // most expensive thing a poll does — on a library of four hundred it
        // was two thirds of the whole answer, and every torrent in a paused
        // library takes this path, as does every torrent for the first minute
        // after a restart.
        if let Some(url) = self.first_tracker.get(&status.info_hash) {
            return one_tracker(url);
        }
        let list = self.session.trackers(&status.info_hash).unwrap_or_default();
        self.note_first_tracker(&status.info_hash, &list);
        list
    }

    /// Remembers what the fallback should answer for this torrent.
    fn note_first_tracker(&mut self, id: &str, list: &[redeluge_libtorrent::TrackerEntry]) {
        let first = list
            .first()
            .map(|entry| entry.url.clone())
            .unwrap_or_default();
        self.first_tracker.insert(id.to_owned(), first);
    }

    /// Drops what is remembered about a torrent's trackers.
    ///
    /// Called wherever the list can change under us: somebody replaces it, or
    /// a magnet's metadata arrives carrying trackers the magnet did not name.
    pub fn forget_trackers(&mut self, id: &str) {
        self.first_tracker.remove(id);
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Writes the peer ledger out.
    ///
    /// The per-connection counters go first: they describe connections that
    /// will not exist next time, and a stored counter that the next sample
    /// cannot beat would swallow that peer's next few gibibytes.
    pub fn save_peers(&mut self) {
        let Ok(mut ledger) = self.peers.lock() else {
            return;
        };
        ledger.forget_connections();
        if let Err(err) = ledger.save(&self.config_dir) {
            tracing::warn!(error = %err, "could not write the peer ledger");
        }
    }

    /// Drops everything on disk that belongs to one torrent.
    ///
    /// Not the downloaded data: the stored `.torrent` and its resume file.
    /// Without this a removed torrent comes back at the next restart.
    pub fn forget(&mut self, id: &str) {
        let state_dir = self.state_dir();
        // Through the writer, so a removal cannot overtake a write of the same
        // file that is still queued.
        self.writer.delete(torrent_file_path(&state_dir, id));
        self.writer
            .delete(state_dir.join("resume").join(format!("{id}.resume")));
        self.resume_data.remove(id);
        // Keyed by infohash, which comes back if the same torrent is added
        // again. Leaving the old mark behind would hand the new one a clock
        // that had already been running for hours.
        self.progress_marks.remove(id);
        self.tracker_limits.remove(id);
        self.first_tracker.remove(id);
    }

    /// The status of one torrent, or None when it is gone.
    pub fn status_of(&self, id: &str) -> Option<LtStatus> {
        self.session.torrent_status(id).ok()
    }

    /// Writes the torrent list.
    ///
    /// JSON rather than the Python pickle Deluge wrote: a pickle names the
    /// class it came from, so nothing but Python can read one, and writing a
    /// pickle reader in Rust would be a bad idea. `tools/migrate_state.py`
    /// converts an existing list once, which is what the wiki's *Migrating
    /// from Deluge* describes.
    pub fn save_state(&mut self) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        // In queue order, because a restart re-adds them in the order of this
        // file and libtorrent queues them in the order they are added. Sorted
        // by hash, as the map is, every restart shuffled the queue. Seeds have
        // no position (-1) and go after.
        let mut options: Vec<(i32, &TorrentOptions)> = self
            .torrents
            .iter()
            .map(|(id, torrent)| {
                let position = self.session.queue_position(id).unwrap_or(-1);
                let key = if position < 0 { i32::MAX } else { position };
                (key, &torrent.options)
            })
            .collect();
        options.sort_by_key(|(key, _)| *key);
        let options: Vec<&TorrentOptions> = options.into_iter().map(|(_, o)| o).collect();
        // Compact rather than pretty: this is a file the daemon writes and the
        // daemon reads, and on a large library the indentation was most of it.
        // `tools/migrate_state.py` and anything else that wants to look at it
        // can pipe it through a formatter.
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "torrents": options,
        }))?;

        self.writer.write(crate::statewriter::Write {
            path: self.state_dir().join("torrents.json"),
            bytes: body,
            keep_backup: true,
        });

        self.dirty = false;
        Ok(())
    }

    /// Writes every resume blob that has arrived since the last write.
    ///
    /// One file per torrent rather than one file for all of them: a bad write
    /// then costs one torrent's resume data instead of the whole session's.
    pub fn save_resume_data(&mut self) -> std::io::Result<usize> {
        if self.resume_data.is_empty() {
            return Ok(0);
        }
        let dir = self.state_dir().join("resume");

        let pending = std::mem::take(&mut self.resume_data);
        let count = pending.len();
        for (id, blob) in pending {
            // One file per torrent, so a restore of a thousand torrents is a
            // thousand writes — which is exactly why they do not happen here.
            self.writer.write(crate::statewriter::Write {
                path: dir.join(format!("{id}.resume")),
                bytes: blob,
                keep_backup: false,
            });
        }
        Ok(count)
    }

    /// Waits for everything queued to reach the disk.
    ///
    /// On the way out, and nowhere else: a shutdown that returns before the
    /// state it just saved is written is a shutdown that loses it.
    pub fn flush_writes(&self) {
        self.writer.flush();
    }

    /// Reads a torrent's resume data, when there is any.
    pub fn load_resume_data(&self, id: &str) -> Option<Vec<u8>> {
        std::fs::read(self.state_dir().join("resume").join(format!("{id}.resume"))).ok()
    }

    /// Reads the torrent list written by a previous run.
    pub fn load_state(config_dir: &Path) -> Vec<TorrentOptions> {
        let path = config_dir.join("state").join("torrents.json");

        for candidate in [path.clone(), path.with_extension("bak")] {
            let Ok(text) = std::fs::read_to_string(&candidate) else {
                continue;
            };
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(value) => {
                    let torrents = value
                        .get("torrents")
                        .and_then(|v| v.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| {
                                    serde_json::from_value::<TorrentOptions>(item.clone()).ok()
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    tracing::info!(count = torrents.len(), path = %candidate.display(),
                        "loaded the torrent state");
                    return torrents;
                }
                Err(err) => {
                    tracing::warn!(path = %candidate.display(), error = %err,
                        "unreadable torrent state, trying the backup");
                }
            }
        }

        // An old install has a pickle here, which this daemon cannot read. Say
        // so loudly rather than starting with an empty list and looking like
        // every torrent was lost.
        if config_dir.join("state").join("torrents.state").exists() {
            tracing::error!(
                "found torrents.state from the Python daemon. Convert it first: \
                 python3 tools/migrate_state.py <config dir>"
            );
        }
        Vec::new()
    }
}

/// Unix seconds, for the history of what the rules on this thread did.
fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or(0.0)
}

/// A job for the session thread.
type Job = Box<dyn FnOnce(&mut SessionState) + Send>;

/// A handle onto the session thread.
///
/// `jobs` is declared first on purpose: dropping the last handle has to close
/// the channel before `_thread` waits for the thread to notice it.
#[derive(Clone)]
pub struct Manager {
    jobs: mpsc::Sender<Job>,
    events: tokio::sync::broadcast::Sender<Event>,
    activity: std::sync::Arc<crate::activity::Log>,
    peers: std::sync::Arc<std::sync::Mutex<crate::peers::Ledger>>,
    /// Held for its `Drop` and never read, hence the underscore.
    _thread: std::sync::Arc<SessionThread>,
}

/// The session thread, waited for when the last handle to it goes.
///
/// Detached, the thread outlives the last caller: it is still inside `stop`,
/// or inside libtorrent's own session destructor, when the process returns
/// from `main` and the C++ runtime starts tearing itself down underneath it.
/// That is the SIGSEGV the test binaries hit after the last test had already
/// passed, and the daemon had the same race on every shutdown.
struct SessionThread(Option<std::thread::JoinHandle<()>>);

impl Drop for SessionThread {
    fn drop(&mut self) {
        let Some(handle) = self.0.take() else {
            return;
        };
        // A handle dropped on the session thread itself would be a join on
        // self, which never returns. Nothing does that today; a hang would be
        // a worse failure than the one this fixes.
        if handle.thread().id() == std::thread::current().id() {
            return;
        }
        let _ = handle.join();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the torrent manager has stopped")]
    Stopped,
    #[error("{0}")]
    Libtorrent(#[from] redeluge_libtorrent::Error),
    #[error("no such torrent: {0}")]
    UnknownTorrent(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Manager {
    /// Starts the session thread.
    pub fn start(
        config_dir: PathBuf,
        settings: SessionSettings,
        events: tokio::sync::broadcast::Sender<Event>,
    ) -> Result<Self> {
        let session = Session::new(&settings)?;
        let (jobs, inbox) = mpsc::channel::<Job>();
        let activity = std::sync::Arc::new(crate::activity::Log::default());
        // Read before the session runs, because the first sample has to know
        // what was already there or it would start everybody at zero.
        let peers = std::sync::Arc::new(std::sync::Mutex::new(crate::peers::Ledger::load(
            &config_dir,
        )));

        let state = SessionState {
            session,
            torrents: BTreeMap::new(),
            session_paused: false,
            external_ip: None,
            counters: Vec::new(),
            resume_data: BTreeMap::new(),
            idle_since: BTreeMap::new(),
            low_space: false,
            paused_by_session: std::collections::BTreeSet::new(),
            tracker_limits: BTreeMap::new(),
            tracker_changes: crate::trackerinfo::Changes::load(&config_dir),
            banned: crate::banned::Banned::load(&config_dir),
            arr: crate::arr::Settings::load(&config_dir),
            first_tracker: BTreeMap::new(),
            progress_marks: BTreeMap::new(),
            archive_offline: Vec::new(),
            activity: std::sync::Arc::clone(&activity),
            peers: std::sync::Arc::clone(&peers),
            countries: None,
            config_dir,
            dirty: false,
            writer: crate::statewriter::StateWriter::start(),
            deferred: std::sync::Arc::default(),
        };
        let mut state = state;
        state.load_clocks();

        let events_for_handle = events.clone();

        let thread = std::thread::Builder::new()
            .name("libtorrent".to_owned())
            .spawn(move || run(state, inbox, events))
            .map_err(|err| Error::Other(err.to_string()))?;

        Ok(Self {
            jobs,
            events: events_for_handle,
            activity,
            peers,
            _thread: std::sync::Arc::new(SessionThread(Some(thread))),
        })
    }

    /// Runs a closure on the session thread and waits for its answer.
    pub async fn with<T, F>(&self, job: F) -> Result<T>
    where
        F: FnOnce(&mut SessionState) -> T + Send + 'static,
        T: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        self.jobs
            .send(Box::new(move |state| {
                let _ = reply.send(job(state));
            }))
            .map_err(|_| Error::Stopped)?;
        answer.await.map_err(|_| Error::Stopped)
    }

    /// Runs a closure without waiting, for work whose result nobody reads.
    pub fn spawn<F>(&self, job: F) -> Result<()>
    where
        F: FnOnce(&mut SessionState) + Send + 'static,
    {
        self.jobs.send(Box::new(job)).map_err(|_| Error::Stopped)
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// What the daemon has done on its own.
    pub fn activity(&self) -> &std::sync::Arc<crate::activity::Log> {
        &self.activity
    }

    /// What each peer has done.
    pub fn peers(&self) -> &std::sync::Arc<std::sync::Mutex<crate::peers::Ledger>> {
        &self.peers
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }
}

/// How long the session thread waits for a job before going round again.
///
/// This is what a caller waits for, and it used to be the alert timeout below:
/// every call that touched the session queued behind a hundred-millisecond
/// sleep, so `core.get_external_ip`, which reads one string out of memory,
/// answered in about a tenth of a second. A poll from the Web UI is six such
/// calls in a row on a connection that handles one at a time, which is where
/// half a second of lag on every filter click came from.
const JOB_WAIT: Duration = Duration::from_millis(10);

/// How often every torrent's state is compared with the last pass.
///
/// On a timer rather than every time round the loop. The sweep asks libtorrent
/// for the status of every torrent, which is the most expensive thing this
/// thread does and grows with the library; doing it a hundred times a second
/// now that the loop is quick would be absurd, and doing it before answering
/// each call is what made the calls slow.
const SWEEP_EVERY: Duration = Duration::from_millis(250);
const SUMMARY_EVERY: Duration = Duration::from_secs(15 * 60);

/// The session thread: run jobs, drain alerts, save on a timer.
fn run(
    mut state: SessionState,
    inbox: mpsc::Receiver<Job>,
    events: tokio::sync::broadcast::Sender<Event>,
) {
    let mut last_save = Instant::now();
    let mut last_resume_save = Instant::now();
    let mut last_ratio_check = Instant::now();
    let mut states: BTreeMap<String, TorrentState> = BTreeMap::new();

    let emit = |event: Event| {
        let _ = events.send(event);
    };

    // Far enough in the past that the first pass sweeps rather than waiting a
    // quarter of a second to notice what was restored.
    let mut last_sweep = Instant::now() - SWEEP_EVERY;
    let mut last_summary = Instant::now();
    let mut last_clocks_save = Instant::now();

    loop {
        // Jobs first, and waited for rather than polled: this is the whole of
        // what a caller's latency is, so the thread sleeps here and nowhere
        // else.
        match inbox.recv_timeout(JOB_WAIT) {
            Ok(job) => {
                job(&mut state);
                // Then whatever else is already waiting, before alerts or the
                // sweep. A poll from the Web UI arrives as several calls in a
                // row and they should cost one pass, not one each.
                loop {
                    match inbox.try_recv() {
                        Ok(job) => job(&mut state),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            stop(&mut state);
                            return;
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stop(&mut state);
                return;
            }
        }

        let handed_back = std::mem::take(
            &mut *state
                .deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for job in handed_back {
            job(&mut state);
        }

        // Never blocks, so it costs nothing on a pass with no alerts, and the
        // loop now comes round often enough that alerts are handled sooner
        // than they were with a hundred-millisecond wait.
        for alert in state.session.pop_alerts() {
            handle_alert(&mut state, &alert, &emit);
        }

        // State changes are noticed here rather than pushed from each
        // operation, because libtorrent changes state on its own too: a torrent
        // finishes, the queue starts one, a tracker fails.
        if last_sweep.elapsed() >= SWEEP_EVERY {
            last_sweep = Instant::now();
            let session_paused = state.session_paused;
            // States only. The full status walks every torrent's pieces for
            // counters this never reads, on libtorrent's network thread, four
            // times a second, and every call queued behind it waited too.
            for status in state.session.all_torrent_states() {
                let Some(torrent) = state.torrents.get(&status.info_hash) else {
                    continue;
                };
                let now = torrent.state(&status, session_paused);
                let before = states.insert(status.info_hash.clone(), now);
                if before != Some(now) {
                    emit(Event::TorrentStateChanged {
                        torrent_id: status.info_hash.clone(),
                        state: now.to_string(),
                    });
                }
            }
            states.retain(|id, _| state.torrents.contains_key(id));
        }

        // A line now and then that says the daemon is alive and what it holds.
        // ponytail: counts only; rates would need the full status walk.
        if last_summary.elapsed() >= SUMMARY_EVERY {
            last_summary = Instant::now();
            let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
            for now in states.values() {
                *by_state.entry(now.to_string()).or_default() += 1;
            }
            tracing::info!(torrents = states.len(), by_state = ?by_state, "summary");
        }

        // Seeding rules, checked on a timer rather than on an alert: a ratio
        // creeps past its limit while nothing happens, so there is no event to
        // hang this on.
        if last_ratio_check.elapsed() > Duration::from_secs(5) {
            last_ratio_check = Instant::now();
            enforce_seeding_rules(&mut state, &emit);
        }

        if last_clocks_save.elapsed() > Duration::from_secs(60) {
            last_clocks_save = Instant::now();
            state.save_clocks();
        }

        if last_resume_save.elapsed() > Duration::from_secs(10) {
            last_resume_save = Instant::now();
            match state.save_resume_data() {
                Ok(count) if count > 0 => {
                    tracing::debug!(count, "wrote resume data")
                }
                Err(err) => tracing::warn!(error = %err, "could not write resume data"),
                _ => {}
            }
        }

        if last_save.elapsed() > Duration::from_secs(60) {
            last_save = Instant::now();
            if let Err(err) = state.save_state() {
                tracing::warn!(error = %err, "could not write the torrent state");
            }
        }
    }
}

/// Saves everything on the way out. Both ends of the job channel lead here.
fn stop(state: &mut SessionState) {
    tracing::info!("torrent manager stopping");
    let _ = state.save_state();
    let _ = state.save_resume_data();
    state.save_clocks();
    state.save_peers();
    // Queued, not written, until this returns.
    state.flush_writes();
}

/// Pauses or removes torrents that have reached their share ratio.
///
/// Deluge's own rule, and its two surprises. A torrent is only considered once
/// it has finished, so a ratio reached while still downloading does not stop
/// it. And removing is checked before pausing, because `remove_at_ratio`
/// without `stop_at_ratio` means nothing in Deluge: the remove is what the
/// stop turns into.
fn enforce_seeding_rules<F: Fn(Event)>(state: &mut SessionState, emit: &F) {
    if state.session_paused {
        return;
    }
    // Every five seconds on the session thread itself, and most torrents carry
    // no ratio rule at all: a status sweep of the whole library to find none
    // was the most frequent thing this daemon did.
    if !state
        .torrents
        .values()
        .any(|torrent| torrent.options.stop_at_ratio && torrent.options.is_finished)
    {
        return;
    }

    let mut pause = Vec::new();
    let mut remove = Vec::new();

    for status in state.session.all_torrent_status() {
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        if !torrent.options.stop_at_ratio || !torrent.options.is_finished {
            continue;
        }
        let ratio = torrent.ratio(&status);
        if ratio < 0.0 || ratio < torrent.options.stop_ratio {
            continue;
        }

        if torrent.options.remove_at_ratio {
            remove.push(status.info_hash.clone());
        } else if !status.is_paused {
            pause.push(status.info_hash.clone());
        }
    }

    for id in pause {
        // Clearing auto-manage, not just pausing. libtorrent's queue resumes
        // an auto-managed torrent it finds paused, within about half a minute,
        // so a bare `pause()` here did nothing at all on the torrents that had
        // reached their ratio: they stopped and started again. Auto-management
        // is on by default, so that was most of them.
        let change = FlagChange::new()
            .set_to(flags::PAUSED, true)
            .set_to(flags::AUTO_MANAGED, false);
        match state.session.set_flags(&id, change) {
            Ok(()) => {
                // Recorded on the torrent as well, because a restart re-adds
                // every torrent from its stored options: a stop kept only in
                // the session came back running.
                let mut name = String::new();
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.options.paused = true;
                    torrent.options.auto_managed = false;
                    name = torrent.options.name.clone().unwrap_or_default();
                }
                state.dirty = true;
                tracing::info!(torrent = %id, "stopped at its share ratio");
                state.activity.record(
                    crate::activity::Action::new(
                        crate::activity::rule::RATIO,
                        crate::activity::did::PAUSED,
                        now_seconds(),
                    )
                    .torrent(&id, &name)
                    .detail("it reached its share ratio"),
                );
            }
            Err(err) => tracing::warn!(torrent = %id, error = %err,
                "could not stop a torrent at its share ratio"),
        }
    }

    for id in remove {
        emit(Event::PreTorrentRemoved {
            torrent_id: id.clone(),
        });
        // The data stays. Deluge removes the torrent, not the download, and a
        // rule that deleted files on a timer would be a bad surprise.
        let name = state
            .torrents
            .get(&id)
            .and_then(|torrent| torrent.options.name.clone())
            .unwrap_or_default();
        match state.session.remove_torrent(&id, false) {
            Ok(()) => {
                state.torrents.remove(&id);
                state.forget(&id);
                state.dirty = true;
                tracing::info!(torrent = %id, "removed at its share ratio");
                state.activity.record(
                    crate::activity::Action::new(
                        crate::activity::rule::RATIO,
                        crate::activity::did::REMOVED,
                        now_seconds(),
                    )
                    .torrent(&id, &name)
                    .detail("it reached its share ratio; the files were kept"),
                );
                emit(Event::TorrentRemoved { torrent_id: id });
            }
            Err(err) => tracing::warn!(torrent = %id, error = %err,
                "could not remove a torrent at its share ratio"),
        }
    }
}

/// Moves a finished torrent to its completion directory, if it has one.
///
/// The move is asynchronous: libtorrent answers with a `storage_moved` alert,
/// which is where `save_path` is updated. Recording the destination in
/// `moving_to` is what makes the status say "Moving" in the meantime.
fn move_on_completion(state: &mut SessionState, id: &str) {
    let Some(torrent) = state.torrents.get(id) else {
        return;
    };
    if !torrent.options.move_completed {
        return;
    }
    // One the archive holds or is taking is the archive's to place.
    if torrent.archive_state.is_some() || torrent.archive_target.is_some() {
        return;
    }
    let Some(destination) = torrent.options.move_completed_path.clone() else {
        return;
    };
    if destination.is_empty() || torrent.options.save_path.as_deref() == Some(destination.as_str())
    {
        return;
    }

    // The destination is measured on a thread of its own: a `statvfs` on a
    // mount that hangs would stall every call waiting on this one.
    let from = torrent.options.save_path.clone().unwrap_or_default();
    let size = state
        .session
        .torrent_status(id)
        .map_or(0, |status| status.total_wanted);
    let deferred = std::sync::Arc::clone(&state.deferred);
    let id = id.to_owned();
    std::thread::spawn(move || {
        let free = crate::features::free_space_at(Path::new(&destination));
        let same =
            crate::features::on_the_same_filesystem(Path::new(&from), Path::new(&destination));
        let roomy = crate::features::tracker::room_to_move(free, size, same);
        let job: Job = Box::new(move |state: &mut SessionState| {
            if roomy {
                start_completed_move(state, &id, destination);
            } else {
                tracing::warn!(torrent = %id, destination, free, size,
                    "not moving a finished torrent: under a gibibyte would be left at the destination");
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.forced_error =
                        Some("not enough room at the move destination".to_owned());
                }
            }
        });
        deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(job);
    });
}

fn start_completed_move(state: &mut SessionState, id: &str, destination: String) {
    match state.session.move_storage(id, &destination) {
        Ok(()) => {
            tracing::info!(torrent = %id, destination, "moving a finished torrent");
            if let Some(torrent) = state.torrents.get_mut(id) {
                torrent.moving_to = Some(destination);
            }
        }
        Err(err) => {
            tracing::warn!(torrent = %id, error = %err, "could not move a finished torrent");
            if let Some(torrent) = state.torrents.get_mut(id) {
                torrent.forced_error = Some(format!("could not move the files: {err}"));
            }
        }
    }
}

/// libtorrent's text for an alert, without the torrent name it starts with.
///
/// Logs carry the hash, never the name. When the name cannot be found the
/// text is withheld rather than risk it.
fn without_name(state: &SessionState, id: &str, message: &str) -> String {
    if id.is_empty() {
        return message.to_owned();
    }
    let Ok(status) = state.session.torrent_status(id) else {
        return "(withheld: the torrent is gone)".to_owned();
    };
    match message.strip_prefix(status.name.as_str()) {
        Some(rest) if !status.name.is_empty() => rest.trim_start_matches([':', ' ']).to_owned(),
        _ if status.name.is_empty() => message.to_owned(),
        _ => "(withheld: the message does not start with the torrent name)".to_owned(),
    }
}

/// The host of a tracker URL. The rest can hold a private tracker's passkey.
fn tracker_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    host.rsplit_once('@').map_or(host, |(_, host)| host)
}

/// Turns a libtorrent alert into daemon state and daemon events.
fn handle_alert<F: Fn(Event)>(state: &mut SessionState, alert: &Alert, emit: &F) {
    let id = alert.info_hash.clone().unwrap_or_default();

    match alert.kind {
        AlertKind::TorrentFinished => {
            // libtorrent posts this on the transition, but also after a
            // recheck of a torrent that was already complete. Moving the files
            // every time that happened would move them out from under
            // themselves on each restart, so the move is only for a torrent
            // that was not already finished.
            let was_finished = state
                .torrents
                .get(&id)
                .map(|torrent| torrent.options.is_finished)
                .unwrap_or(true);

            if let Some(torrent) = state.torrents.get_mut(&id) {
                torrent.options.is_finished = true;
                state.dirty = true;
            }
            emit(Event::TorrentFinished {
                torrent_id: id.clone(),
            });
            // Resume data is worth having the moment a torrent completes, not
            // on the next timer tick.
            let _ = state.session.save_resume_data(&id, false);

            if !was_finished {
                tracing::info!(torrent = %id, "download finished");
                move_on_completion(state, &id);
            }
        }

        AlertKind::TorrentPaused => {
            // The state sweep reports the change; nothing extra to do here.
        }
        AlertKind::TorrentResumed => emit(Event::TorrentResumed { torrent_id: id }),

        AlertKind::SaveResumeData => {
            if let Some(blob) = alert.resume_data() {
                state.resume_data.insert(id, blob.to_vec());
            }
        }
        AlertKind::SaveResumeDataFailed => {
            // "Not modified" is libtorrent declining to rebuild data that has
            // not changed, which is the ordinary case and not a failure.
            let reason = alert.error().unwrap_or_default();
            if reason.contains("not modified") {
                tracing::debug!(torrent = %id, reason, "resume data unchanged");
            } else {
                tracing::warn!(torrent = %id, reason, "libtorrent could not build resume data");
            }
        }

        AlertKind::StorageMoved => {
            if let Some(path) = alert.path() {
                tracing::info!(torrent = %id, to = path, "files moved");
                // The torrents sharing these files would be left pointing at
                // where they were: they follow. Asked before the path changes,
                // since sharing is being in the same place.
                for other in state.sharing_files(&id) {
                    let already = state
                        .torrents
                        .get(&other)
                        .is_some_and(|t| t.moving_to.is_some());
                    if !already {
                        tracing::info!(torrent = %other, with = %id, "moving with the torrent it shares files with");
                        start_completed_move(state, &other, path.to_owned());
                    }
                }
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.moving_to = None;
                    torrent.options.save_path = Some(path.to_owned());
                    // Copied into the mount, which is rclone's cache: the
                    // upload starts now. The archive's next pass says whether
                    // it is still going (with rclone's rc) or done.
                    // Any other move took it off where it was: back to local
                    // disk, or to another target. Unknown until the archive's
                    // next pass looks, which beats "Archived" on a torrent
                    // that is now local.
                    torrent.archive_state = match torrent.archive_state {
                        Some(crate::features::archive::ArchiveState::Archiving) => {
                            Some(crate::features::archive::ArchiveState::Syncing)
                        }
                        _ => None,
                    };
                    state.dirty = true;
                }
                emit(Event::TorrentStorageMoved {
                    torrent_id: id,
                    path: path.to_owned(),
                });
            }
        }
        AlertKind::StorageMovedFailed => {
            tracing::error!(torrent = %id, error = alert.error().unwrap_or("unknown"),
                "could not move the files");
            if let Some(torrent) = state.torrents.get_mut(&id) {
                torrent.moving_to = None;
                torrent.forced_error = Some(
                    alert
                        .error()
                        .unwrap_or("could not move the torrent's files")
                        .to_owned(),
                );
            }
        }

        AlertKind::FileRenamed => {
            if let (Some(index), Some(name)) = (alert.file_index(), alert.path()) {
                emit(Event::TorrentFileRenamed {
                    torrent_id: id,
                    index,
                    name: name.to_owned(),
                });
            }
        }
        AlertKind::FileCompleted => {
            if let Some(index) = alert.file_index() {
                emit(Event::TorrentFileCompleted {
                    torrent_id: id,
                    index,
                });
            }
        }
        AlertKind::FileError => {
            // The error only: the file's path carries the torrent's name.
            tracing::error!(torrent = %id, error = alert.error().unwrap_or("unknown"),
                "file error");
            if let Some(torrent) = state.torrents.get_mut(&id) {
                torrent.forced_error = Some(alert.error().unwrap_or("file error").to_owned());
            }
        }

        AlertKind::TrackerReply => {
            if let Some(torrent) = state.torrents.get_mut(&id) {
                if !torrent.tracker_logged.is_empty() {
                    torrent.tracker_logged.clear();
                    tracing::info!(torrent = %id,
                        tracker = tracker_host(alert.tracker_url().unwrap_or_default()),
                        "tracker answers again");
                }
                let peers = alert.num_peers().unwrap_or(0);
                torrent.tracker_status = format!("Announce OK ({peers} peers)");
            }
            emit(Event::TorrentTrackerStatus {
                torrent_id: id,
                status: "Announce OK".to_owned(),
            });
        }
        AlertKind::TrackerAnnounce => {
            if let Some(torrent) = state.torrents.get_mut(&id) {
                torrent.tracker_status = "Announce Sent".to_owned();
            }
        }
        AlertKind::TrackerWarning | AlertKind::TrackerError => {
            let message = alert
                .error()
                .map(str::to_owned)
                .unwrap_or_else(|| alert.message.clone());
            let status = format!("Error: {message}");

            // A socket's complaint must not overwrite what the tracker itself
            // said. Both arrive for every announce on a dual-stack host — one
            // per listen socket — and the socket's is usually last, which
            // silently emptied the Unregistered group: the sentence that says
            // the torrent no longer exists was replaced, within milliseconds,
            // by "skipping tracker announce (unreachable)".
            //
            // Narrow on purpose. Only a verdict of that kind is protected, and
            // only from a transport error; an announce that succeeds sets
            // `Announce OK` unconditionally a few lines above, so nothing can
            // latch here once the tracker changes its mind.
            let keep = !alert.tracker_answered()
                && state.torrents.get(&id).is_some_and(|torrent| {
                    crate::torrent::tracker_says_unregistered(&torrent.tracker_status)
                });

            if !keep {
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    // Once per change, not once per announce: a dead tracker
                    // fails every few minutes for as long as it is dead.
                    if torrent.tracker_logged != status {
                        torrent.tracker_logged = status.clone();
                        tracing::warn!(torrent = %id,
                        tracker = tracker_host(alert.tracker_url().unwrap_or_default()),
                        error = alert.error().unwrap_or("unknown"),
                        "{}", if alert.kind == AlertKind::TrackerError {
                            "tracker error"
                        } else {
                            "tracker warning"
                        });
                    }
                    torrent.tracker_status = status.clone();
                }
                emit(Event::TorrentTrackerStatus {
                    torrent_id: id,
                    status,
                });
            }
        }

        AlertKind::ExternalIp => {
            if let Some(ip) = alert.external_ip() {
                if state.external_ip.as_deref() != Some(ip) {
                    tracing::info!(ip, "external address");
                }
                state.external_ip = Some(ip.to_owned());
                emit(Event::ExternalIp {
                    external_ip: ip.to_owned(),
                });
            }
        }
        AlertKind::SessionStats => {
            if let Some(counters) = alert.counters() {
                state.counters = counters.to_vec();
            }
        }

        AlertKind::FastresumeRejected => {
            // The files are not where the resume data said. libtorrent rechecks
            // on its own; saying so in the log is what the operator needs.
            tracing::warn!(torrent = %id, reason = %without_name(state, &id, &alert.message),
                "resume data rejected, rechecking");
        }

        AlertKind::MetadataReceived => {
            tracing::info!(torrent = %id, "metadata received");
            // A magnet becomes a real torrent here, and the metadata can name
            // trackers the magnet link did not.
            state.forget_trackers(&id);
            // Writing the file now is what lets it restart without
            // re-fetching its metadata.
            let state_dir = state.state_dir();
            if let Ok(bytes) = state.session.torrent_file(&id) {
                let path = torrent_file_path(&state_dir, &id);
                if let Err(err) =
                    std::fs::create_dir_all(&state_dir).and_then(|()| std::fs::write(&path, &bytes))
                {
                    tracing::warn!(torrent = %id, error = %err,
                        "could not store the torrent file");
                }
            }
            state.dirty = true;
            let _ = state.session.save_resume_data(&id, false);
        }

        AlertKind::TorrentChecked => {
            tracing::info!(torrent = %id, "check finished");
        }

        AlertKind::Performance => {
            // libtorrent repeats these for as long as the condition lasts.
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let last = LAST.load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(last) >= 600 {
                LAST.store(now, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(torrent = %id, warning = %without_name(state, &id, &alert.message),
                    "libtorrent performance warning (repeats hidden for 10 minutes)");
            }
        }

        // Not in the contract's alert list, so they arrive by libtorrent's
        // own name.
        AlertKind::Unknown => match alert.what.as_str() {
            "torrent_error" => tracing::error!(torrent = %id,
                error = %without_name(state, &id, &alert.message), "torrent error"),
            "listen_failed" => tracing::error!(error = %alert.message,
                "could not listen for peers"),
            "listen_succeeded" => tracing::debug!(detail = %alert.message, "listening for peers"),
            "portmap_error" => tracing::warn!(error = %alert.message, "port mapping failed"),
            "portmap" => tracing::info!(detail = %alert.message, "port mapped"),
            _ => tracing::trace!(what = %alert.what,
                message = %without_name(state, &id, &alert.message), "unhandled alert"),
        },

        _ => {}
    }
}

/// Where a torrent's `.torrent` file is kept.
///
/// Named by infohash, not by the name it was uploaded under: two torrents can
/// arrive as `download.torrent` and one would overwrite the other. The
/// `filename` field keeps the original name for display, which is what Deluge
/// uses it for too.
pub fn torrent_file_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join(format!("{id}.torrent"))
}

/// The fallback's answer, in the shape the callers read.
///
/// One entry carrying a URL, because [`crate::torrent::current_tracker`] takes
/// a tracker list and reads the first one's URL out of it. Nothing else is
/// filled in and nothing reads anything else: a caller that wants how a
/// tracker is doing asks for the list itself, which is never served from the
/// cache.
fn one_tracker(url: &str) -> Vec<redeluge_libtorrent::TrackerEntry> {
    if url.is_empty() {
        return Vec::new();
    }
    vec![redeluge_libtorrent::TrackerEntry {
        url: url.to_owned(),
        ..Default::default()
    }]
}

/// Builds the libtorrent request for a torrent the daemon is restoring.
pub fn restore_request(options: &TorrentOptions, state_dir: &Path) -> Option<AddTorrent> {
    let stored = torrent_file_path(state_dir, &options.torrent_id);

    let mut request = if stored.is_file() {
        AddTorrent::from_file(std::fs::read(stored).ok()?, String::new())
    } else if let Some(magnet) = &options.magnet {
        AddTorrent::from_magnet(magnet.clone(), String::new())
    } else {
        // No metadata and no magnet: nothing to add it from. A torrent whose
        // file went missing is better reported than silently forgotten.
        return None;
    };

    request.save_path = options.save_path.clone().unwrap_or_default();
    request.file_priorities = options.file_priorities.clone();
    request.pre_allocate = options.storage_mode == "allocate";
    request.flags = request
        .flags
        .set_to(redeluge_libtorrent::flags::PAUSED, options.paused)
        .set_to(
            redeluge_libtorrent::flags::AUTO_MANAGED,
            options.auto_managed,
        )
        .set_to(
            redeluge_libtorrent::flags::SEQUENTIAL_DOWNLOAD,
            options.sequential_download,
        );
    Some(request)
}

impl Manager {
    /// Emits an event without going through the session thread.
    pub fn announce(&self, event: Event) {
        self.emit(event);
    }
}

#[cfg(test)]
mod log_tests {
    use super::tracker_host;

    #[test]
    fn a_tracker_is_logged_by_its_host_alone() {
        assert_eq!(
            tracker_host("https://t.example.org/abc123passkey/announce"),
            "t.example.org"
        );
        assert_eq!(
            tracker_host("udp://open.example:1337/announce"),
            "open.example:1337"
        );
        assert_eq!(
            tracker_host("http://user:pw@t.example/a?passkey=x"),
            "t.example"
        );
        assert_eq!(tracker_host(""), "");
    }
}
