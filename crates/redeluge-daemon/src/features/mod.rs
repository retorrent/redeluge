// SPDX-License-Identifier: GPL-3.0-or-later
//! The four features that were plugins in Deluge.
//!
//! Labels, automatic adding, the block list and the schedule. They are part of
//! the daemon now rather than things to install, which is why none of them has
//! an RPC namespace of its own: there is no `autoadd.set_options` to call,
//! because there is no plugin to configure. Each one reads a key of
//! `core.conf`, so `core.get_config` and `core.set_config` are the whole
//! interface and every existing client already speaks it.
//!
//! Labels are split between two places, for a reason. Which label a torrent
//! carries is a torrent option, so it lives in `torrent.rs` and `core.rs` with
//! the other options. Which labels *exist*, and what each one does to the
//! torrents in it, is in `label.rs` here: a label with nothing in it yet still
//! has to be listable, because that is the one an external client is about to
//! start using.
//!
//! Each module keeps its decisions pure and testable. This file is where those
//! decisions meet a running session, on a timer.

pub mod archive;
pub mod autoadd;
pub mod blocklist;
pub mod countrydb;
pub mod diskspace;
pub mod identity;
pub mod idlepause;
pub mod label;
pub mod rss;
pub mod scheduler;
pub mod stuck;
pub mod tracker;
pub mod webhook;
pub mod xseed;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use redeluge_libtorrent::{AddTorrent, Setting};
use redeluge_rencode::Value;
use serde_json::Value as Json;

use crate::activity::{did, rule, Action};
use crate::core::Core;
use crate::events::Event;

/// Starts the timers. Called once, after the daemon is up.
pub fn spawn(core: Arc<Core>) {
    tokio::spawn(watch_directories(Arc::clone(&core)));
    tokio::spawn(follow_schedule(Arc::clone(&core)));
    tokio::spawn(rotate_idle_downloads(Arc::clone(&core)));
    tokio::spawn(guard_disk_space(Arc::clone(&core)));
    tokio::spawn(apply_tracker_rules(Arc::clone(&core)));
    tokio::spawn(remove_stuck_downloads(Arc::clone(&core)));
    tokio::spawn(keep_archives(Arc::clone(&core)));
    tokio::spawn(keep_the_peer_ledger(Arc::clone(&core)));
    tokio::spawn(announce_torrents(Arc::clone(&core)));
    tokio::spawn(announce_rule_actions(Arc::clone(&core)));
    tokio::spawn(watch_tracker_health(Arc::clone(&core)));
    tokio::spawn(watch_for_a_test_message(Arc::clone(&core)));
    tokio::spawn(maintain_country_database(Arc::clone(&core)));
    tokio::spawn(follow_feeds(Arc::clone(&core)));
    tokio::spawn(cross_seed(Arc::clone(&core)));
    tokio::spawn(maintain_blocklist(core));
}

/// The same value with every `null` taken out of it.
///
/// `serde`'s `default` fills in a key that is absent, not one that is present
/// and null, so a single null in the dictionary made the whole feature
/// configuration unreadable and the feature fell back to its defaults. The Web
/// UI wrote nulls for a while: a blank number field reads as `NaN`, and `NaN`
/// serialises as `null`. That is fixed where it was written, but a
/// configuration already carrying one has to keep working, and a null has no
/// meaning for any of these settings in any case.
pub fn without_nulls(value: &Json) -> Json {
    match value {
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .filter(|(_, field)| !field.is_null())
                .map(|(name, field)| (name.clone(), without_nulls(field)))
                .collect(),
        ),
        Json::Array(items) => Json::Array(items.iter().map(without_nulls).collect()),
        other => other.clone(),
    }
}

/// Reports a configuration this cannot read, once per distinct complaint.
///
/// Every one of these is re-read on a timer, so a mistake nobody has corrected
/// would otherwise write the same line to the log every few seconds and bury
/// everything else.
pub fn warn_malformed(feature: &str, error: &str) {
    if !first_time(feature, error) {
        return;
    }
    tracing::warn!(
        feature,
        error,
        "the configuration is malformed, ignoring it"
    );
}

/// Reports something this cannot do, once per distinct complaint.
///
/// The same guard, for the rules that are re-decided on a timer: a move that
/// is refused because the destination is full is refused again a minute later,
/// and every minute after that until somebody frees the space.
pub fn warn_once(subject: &str, detail: &str) {
    if !first_time(subject, detail) {
        return;
    }
    tracing::warn!(subject, detail, "a rule could not be carried out");
}

/// Whether this complaint about this subject is a new one.
fn first_time(subject: &str, detail: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static REPORTED: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let reported = REPORTED.get_or_init(Default::default);

    let Ok(mut reported) = reported.lock() else {
        return false;
    };
    if reported.get(subject).map(String::as_str) == Some(detail) {
        return false;
    }
    reported.insert(subject.to_owned(), detail.to_owned());
    true
}

/// Seconds since the Unix epoch, as the configuration stores them.
pub(crate) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or(0.0)
}

/// Torrents a sweep acted on: the id, and the name for the history.
///
/// A pair rather than the id alone because the interface has to say what was
/// acted on, and for a removal the torrent is gone before anybody reads it.
type Acted = Vec<(String, String)>;

/// Records something a rule did on its own, for the interface to show.
///
/// A line in the log says it too, and the log is where an operator looks when
/// something has gone wrong. This is where a person looks when nothing has:
/// "why is that paused", "what happened to that download".
fn record(core: &Core, action: crate::activity::Action) {
    core.manager.activity().record(action);
}

async fn setting(core: &Core, key: &str) -> Option<Json> {
    core.config.lock().await.get(key).cloned()
}

// --------------------------------------------------------- country database

/// Keeps a country database on disk, so peers can have flags.
///
/// The same shape as the block list above and for the same reasons: fetch,
/// cache, check on a timer, and never replace a working file with something
/// that is not one.
async fn maintain_country_database(core: Arc<Core>) {
    // A minute after start rather than at once, so a daemon that is still
    // opening its session is not also opening a connection to a web server.
    tokio::time::sleep(Duration::from_secs(60)).await;

    loop {
        let settings = countrydb::Settings::from_config(setting(&core, "countrydb").await.as_ref());

        if settings.enabled && !settings.url.is_empty() {
            let cache = countrydb::Settings::cache_path(&core.config_dir);
            // A file that is there and not stale is the whole job done.
            if !cache.is_file() || settings.is_stale(now()) {
                fetch_country_database(&core, &settings, &cache).await;
            }
        }

        // Hourly. The published file is monthly, so this is only ever asking
        // whether the week is up.
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

/// The daemon's HTTP client.
///
/// One for the whole process. A `reqwest::Client` carries a connection pool, a
/// TLS configuration and a resolver, and building one per call threw all three
/// away — a notification that fires on every finished torrent paid for a new
/// TLS setup each time, and so did every block list retry. The per-call
/// timeouts that used to be baked into each client are set on the request
/// instead, which is where they belong: they differ per caller, the pool does
/// not.
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(concat!("redeluge/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default()
    })
}

async fn fetch_country_database(core: &Core, settings: &countrydb::Settings, cache: &Path) {
    let (year, month) = current_year_and_month();
    let url = settings.resolved_url(year, month);

    for attempt in 1..=settings.try_times.max(1) {
        let last = match http_client()
            .get(&url)
            .timeout(Duration::from_secs(settings.timeout))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(body) => {
                    install_country_database(core, cache, &body, &url).await;
                    return;
                }
                Err(err) => err.to_string(),
            },
            Ok(response) => format!("the server answered {}", response.status()),
            Err(err) => err.to_string(),
        };
        tracing::warn!(attempt, url = %url, error = %last,
            "could not download the country database");
    }
}

/// Unpacks, checks and installs a downloaded database.
async fn install_country_database(core: &Core, cache: &Path, body: &[u8], url: &str) {
    let Some(unpacked) = countrydb::gunzip(body) else {
        tracing::warn!(url, "the country database could not be unpacked");
        return;
    };

    // Checked before it is written. Something that answers 200 with an error
    // page would otherwise replace a working database with nothing, and the
    // only symptom would be flags quietly disappearing.
    if !countrydb::looks_like_a_database(&unpacked) {
        tracing::warn!(
            url,
            bytes = unpacked.len(),
            "what was downloaded is not a MaxMind DB file, keeping the old one"
        );
        return;
    }

    // Written beside the target and renamed, so a failure halfway through
    // leaves the previous database intact rather than a truncated one.
    let temporary = cache.with_extension("mmdb.part");
    if let Err(err) = std::fs::write(&temporary, &unpacked) {
        tracing::warn!(error = %err, "could not write the country database");
        return;
    }
    if let Err(err) = std::fs::rename(&temporary, cache) {
        tracing::warn!(error = %err, "could not install the country database");
        let _ = std::fs::remove_file(&temporary);
        return;
    }

    tracing::info!(
        url,
        bytes = unpacked.len(),
        "installed the country database"
    );
    record_country_fetch(core).await;
    core.load_country_database().await;
}

/// Writes back when the database was fetched, so staleness survives a restart.
async fn record_country_fetch(core: &Core) {
    let mut config = core.config.lock().await;
    let Some(Json::Object(mut stored)) = config.get("countrydb").cloned() else {
        return;
    };
    stored.insert("last_update".to_owned(), Json::from(now()));
    if let Err(err) = config.set("countrydb", Json::Object(stored)) {
        tracing::warn!(error = %err, "could not record the country database fetch");
    }
}

/// The year and month, for a URL that names one.
fn current_year_and_month() -> (i32, u32) {
    // Days since the epoch to a civil date, by Howard Hinnant's algorithm. The
    // alternative is a date library for two numbers used once an hour.
    let days = (now() / 86_400.0) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32)
}

// ------------------------------------------------------------- idle pause

/// Pauses downloads that are getting nowhere, so the queue can move.
///
/// Runs every five seconds because the interface shows a countdown off the
/// times this writes, and a coarser tick makes that countdown jump.
///
/// Everything it does is undone when the rule is turned off: a torrent this
/// paused is released on the next pass. A feature that leaves things paused
/// after being switched off is one nobody dares switch on.
async fn rotate_idle_downloads(core: Arc<Core>) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;

        let settings =
            idlepause::Settings::from_config(setting(&core, "idle_pause").await.as_ref()).sane();
        let labels = label::Settings::from_config(setting(&core, "label").await.as_ref());
        let now = now();

        let outcome = core
            .manager
            .with(move |state| sweep_idle(state, &settings, &labels, now))
            .await;

        match outcome {
            Ok((released, paused)) => {
                for (id, name) in released {
                    tracing::info!(torrent = %id, "released by the idle rule");
                    record(
                        &core,
                        Action::new(rule::IDLE, did::RESUMED, now)
                            .torrent(&id, &name)
                            .detail("its time paused was up"),
                    );
                }
                for (id, name) in paused {
                    tracing::info!(torrent = %id, "paused: idle while something was queued");
                    record(
                        &core,
                        Action::new(rule::IDLE, did::PAUSED, now)
                            .torrent(&id, &name)
                            .detail("it was transferring nothing and something was queued"),
                    );
                }
            }
            Err(err) => tracing::warn!(error = %err, "the torrent manager is not answering"),
        }
    }
}

/// One pass of the idle rule.
///
/// Pure enough to reason about: it is handed the session, the settings, the
/// time and the timers, and answers what it released and what it paused.
fn sweep_idle(
    state: &mut crate::manager::SessionState,
    settings: &idlepause::Settings,
    labels: &label::Settings,
    now: f64,
) -> (Acted, Acted) {
    use redeluge_libtorrent::{flags, FlagChange};

    let mut released = Vec::new();
    let mut paused = Vec::new();

    let session_paused = state.session_paused;

    // Torrents this rule is holding, whose time is up or whose rule has been
    // turned off. A hold is only ever ended here or by somebody pressing
    // Resume, which `core.resume_torrent` handles: inferring it from whether
    // the torrent looks paused raced with startup, where a torrent being
    // checked is not yet reported as paused and lost its hold.
    //
    // The exception is a disk with no room on it: a hold whose time is up is
    // kept until there is somewhere to write, or this rule would start a
    // download that the disk-space rule has to stop again on its next pass.
    let low_space = state.low_space;
    let due_back: Vec<String> = state
        .torrents
        .iter()
        .filter(|(_, torrent)| torrent.options.idle_resume_at > 0.0)
        .filter(|(_, torrent)| {
            !settings.enabled || (torrent.options.idle_resume_at <= now && !low_space)
        })
        .map(|(id, _)| id.clone())
        .collect();

    for id in due_back {
        // To the back of the queue first. It kept its old position while
        // paused, usually ahead of whatever took its slot, so handing it back
        // to the queue as it was makes libtorrent stop a working download to
        // restart this idle one, which then gets paused again, forever.
        let _ = state.session.queue_bottom(&id);
        // Auto-management goes back on because the rule only ever takes
        // torrents that had it: one that is managed by hand is not the queue's
        // business and is never a candidate below.
        let change = FlagChange::new()
            .set_to(flags::PAUSED, false)
            .set_to(flags::AUTO_MANAGED, true);
        if state.session.set_flags(&id, change).is_ok() {
            let mut name = String::new();
            if let Some(torrent) = state.torrents.get_mut(&id) {
                name = torrent.options.name.clone().unwrap_or_default();
                torrent.options.idle_resume_at = 0.0;
                // The options, not just the session flags: a restart re-adds
                // every torrent from these.
                torrent.options.paused = false;
                torrent.options.auto_managed = true;
            }
            state.mark_dirty();
            state.idle_since.remove(&id);
            released.push((id, name));
        }
    }

    if !settings.enabled || session_paused {
        state.idle_since.clear();
        return (released, paused);
    }

    // One snapshot for the rest of the pass: deciding needs to know what is
    // running, what is waiting and what is actually paused, all as of the same
    // moment. Taken only now, because this runs every five seconds and the
    // rule is off on most installs: a status sweep of the whole library to
    // decide nothing was most of what this loop cost.
    let statuses = state.session.all_torrent_status();

    let mut running = 0i64;
    let mut queued = 0i64;
    let mut candidates: Vec<(String, bool)> = Vec::new();

    for status in &statuses {
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        // Already put away by this rule.
        if torrent.options.idle_resume_at > 0.0 {
            continue;
        }
        match torrent.state(status, session_paused) {
            crate::state::TorrentState::Downloading => {
                running += 1;
                // Only torrents the queue is managing. One taken out of
                // auto-management is being run by hand, and a rule that
                // paused it would be overruling a decision somebody made.
                if !torrent.options.auto_managed {
                    continue;
                }
                // Nor one whose label is exempt: it still counts as running.
                if labels.exempt_from_idle(&torrent.options.label) {
                    continue;
                }
                let idle = i64::from(status.download_payload_rate) < settings.inactive_rate;
                candidates.push((status.info_hash.clone(), idle));
            }
            crate::state::TorrentState::Queued => queued += 1,
            _ => {}
        }
    }

    // Forget torrents that have gone away or stopped downloading.
    let known: std::collections::HashSet<&String> = candidates.iter().map(|(id, _)| id).collect();
    state.idle_since.retain(|id, _| known.contains(id));

    for (id, idle) in &candidates {
        if *idle {
            state.idle_since.entry(id.clone()).or_insert(now);
        } else {
            state.idle_since.remove(id);
        }
    }

    // Nothing waiting means nothing to gain, and a torrent paused for no
    // reason is one that cannot find the peer that was about to turn up. The
    // timers are kept either way: a torrent that has been idle for four
    // minutes is still four minutes idle when something queues up behind it.
    if settings.only_when_queued && queued == 0 {
        return (released, paused);
    }

    // Longest idle first, so the one with the least to lose goes first.
    let mut due: Vec<(&String, f64)> = candidates
        .iter()
        .filter(|(_, idle)| *idle)
        .filter_map(|(id, _)| state.idle_since.get(id).map(|since| (id, *since)))
        .filter(|(_, since)| idlepause::due(*since, now, settings.grace))
        .collect();
    due.sort_by(|a, b| a.1.total_cmp(&b.1));

    for (id, _) in due {
        if running <= settings.min_active {
            break;
        }
        if settings.only_when_queued && queued == 0 {
            break;
        }

        // The flag matters as much as the pause. libtorrent's queue resumes an
        // auto-managed torrent it finds paused, within about half a minute, so
        // pausing without clearing it does nothing at all.
        let change = FlagChange::new()
            .set_to(flags::PAUSED, true)
            .set_to(flags::AUTO_MANAGED, false);
        if state.session.set_flags(id, change).is_ok() {
            let mut name = String::new();
            if let Some(torrent) = state.torrents.get_mut(id) {
                name = torrent.options.name.clone().unwrap_or_default();
                torrent.options.idle_resume_at = now + settings.pause_for as f64;
                torrent.options.paused = true;
                torrent.options.auto_managed = false;
            }
            state.mark_dirty();
            paused.push((id.clone(), name));
            running -= 1;
            queued -= 1;
        }
    }

    for (id, _) in &paused {
        state.idle_since.remove(id);
    }

    (released, paused)
}

/// What the interface shows for one torrent.
pub fn countdown_for(
    torrent: &crate::torrent::Torrent,
    idle_since: f64,
    grace: u64,
) -> idlepause::Countdown {
    idlepause::Countdown {
        idle_since,
        pause_at: idlepause::pause_at(idle_since, grace),
        resume_at: torrent.options.idle_resume_at,
    }
}

// ------------------------------------------------------------- disk space

/// Stops downloads before the disk fills, and starts them again after.
///
/// Every fifteen seconds rather than every five: free space moves slowly next
/// to a transfer rate, and each pass costs a `statvfs` per filesystem in use.
///
/// Three steps on purpose. The paths are collected on the session thread, the
/// filesystems are measured off it, and only the decision goes back. Measuring
/// inside the session thread would have put a blocking syscall in front of
/// every torrent operation, and one unresponsive network mount would then stop
/// the whole daemon rather than one rule.
async fn guard_disk_space(core: Arc<Core>) {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;

        let settings =
            diskspace::Settings::from_config(setting(&core, "disk_space").await.as_ref()).sane();
        let labels = label::Settings::from_config(setting(&core, "label").await.as_ref());

        let (paths, statuses) = match core.manager.with(save_paths_in_use).await {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };
        if paths.is_empty() {
            continue;
        }

        // Bounded: a mount that hangs before the archive rule has noticed would
        // otherwise stop this rule for good. The thread is left behind.
        let measuring = tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(|path| {
                    let free = crate::core::free_space(&path);
                    (path, free)
                })
                .collect::<std::collections::BTreeMap<String, i64>>()
        });
        let free = match tokio::time::timeout(Duration::from_secs(10), measuring).await {
            Ok(measured) => measured.unwrap_or_default(),
            Err(_) => {
                tracing::warn!("measuring free space timed out: a mount is not answering");
                continue;
            }
        };

        match core
            .manager
            .with(move |state| sweep_space(state, &settings, &labels, &free, &statuses))
            .await
        {
            Ok((released, paused)) => {
                let at = now();
                for (id, name) in released {
                    tracing::info!(torrent = %id, "released: there is room again");
                    record(
                        &core,
                        Action::new(rule::DISK, did::RESUMED, at)
                            .torrent(&id, &name)
                            .detail("there is room on the disk again"),
                    );
                }
                for (id, name) in paused {
                    tracing::warn!(torrent = %id, "paused: not enough free space to keep writing");
                    record(
                        &core,
                        Action::new(rule::DISK, did::PAUSED, at)
                            .torrent(&id, &name)
                            .detail("the disk it writes to is nearly full"),
                    );
                }
            }
            Err(err) => tracing::warn!(error = %err, "the torrent manager is not answering"),
        }
    }
}

/// Every filesystem the session is writing to, once each, and the snapshot
/// they were read from.
///
/// The snapshot goes on to the pass itself rather than being taken again:
/// this runs every fifteen seconds on every install, and the second status
/// sweep of the whole library cost as much as the first for nothing a few
/// milliseconds would change.
fn save_paths_in_use(
    state: &mut crate::manager::SessionState,
) -> (Vec<String>, Vec<redeluge_libtorrent::TorrentStatus>) {
    let statuses = state.session.all_torrent_status();
    let mut paths: Vec<String> = statuses
        .iter()
        .map(|status| status.save_path.clone())
        // A mount that is down would hang the measurement, and the archive
        // rule already holds whatever is on it.
        .filter(|path| !path.is_empty() && !state.on_offline_archive(path))
        .collect();
    paths.sort();
    paths.dedup();
    (paths, statuses)
}

/// One pass of the disk-space rule.
///
/// Per path rather than per daemon: a download landing on a disk with room is
/// not the reason another disk is full, and stopping it would fix nothing.
fn sweep_space(
    state: &mut crate::manager::SessionState,
    settings: &diskspace::Settings,
    labels: &label::Settings,
    free: &std::collections::BTreeMap<String, i64>,
    statuses: &[redeluge_libtorrent::TorrentStatus],
) -> (Acted, Acted) {
    use redeluge_libtorrent::{flags, FlagChange};

    let session_paused = state.session_paused;

    let mut to_release: Vec<String> = Vec::new();
    let mut to_pause: Vec<String> = Vec::new();
    let mut low_anywhere = false;

    for status in statuses {
        let verdict = free
            .get(&status.save_path)
            .map(|free| diskspace::judge(*free, settings))
            .unwrap_or(diskspace::Verdict::Hold);
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };

        if settings.enabled && verdict == diskspace::Verdict::Low {
            // Recorded even when there is nothing left to pause here, because
            // the idle rule reads it to decide whether now is the moment to
            // start a download it has been holding.
            low_anywhere = true;
        }

        if torrent.options.space_paused {
            // A hold ends when there is room again, or when the rule is turned
            // off. Never on the reading in between, and never on a reading it
            // could not take.
            if !settings.enabled || verdict == diskspace::Verdict::Recovered {
                to_release.push(status.info_hash.clone());
            }
            continue;
        }

        if !settings.enabled || verdict != diskspace::Verdict::Low {
            continue;
        }
        // A seed writes nothing, so it cannot be the reason the disk fills,
        // and pausing it would take it off the swarm for nothing.
        if status.is_seeding || status.is_finished {
            continue;
        }
        if labels.exempt_from_space(&torrent.options.label) {
            continue;
        }
        // Queued and checking count as well as downloading: a queued torrent
        // is one the queue is about to start writing, and leaving it to be
        // promoted onto a full disk is the failure this exists to prevent.
        // Anything already paused, moving or in error is left where it is.
        match torrent.state(status, session_paused) {
            crate::state::TorrentState::Downloading
            | crate::state::TorrentState::Queued
            | crate::state::TorrentState::Checking
            | crate::state::TorrentState::Allocating => to_pause.push(status.info_hash.clone()),
            _ => {}
        }
    }

    state.low_space = low_anywhere;

    let mut released = Vec::new();
    for id in to_release {
        let managed = state
            .torrents
            .get(&id)
            .map(|torrent| torrent.options.space_was_managed)
            .unwrap_or(true);
        let change = FlagChange::new()
            .set_to(flags::PAUSED, false)
            .set_to(flags::AUTO_MANAGED, managed);
        if state.session.set_flags(&id, change).is_ok() {
            let mut name = String::new();
            if let Some(torrent) = state.torrents.get_mut(&id) {
                name = torrent.options.name.clone().unwrap_or_default();
                torrent.options.space_paused = false;
                torrent.options.paused = false;
                torrent.options.auto_managed = managed;
            }
            state.mark_dirty();
            released.push((id, name));
        }
    }

    let mut paused = Vec::new();
    for id in to_pause {
        // Auto-management has to go, or libtorrent's queue starts the torrent
        // again within half a minute and the pause never takes.
        let change = FlagChange::new()
            .set_to(flags::PAUSED, true)
            .set_to(flags::AUTO_MANAGED, false);
        if state.session.set_flags(&id, change).is_ok() {
            let mut name = String::new();
            if let Some(torrent) = state.torrents.get_mut(&id) {
                name = torrent.options.name.clone().unwrap_or_default();
                torrent.options.space_was_managed = torrent.options.auto_managed;
                torrent.options.space_paused = true;
                torrent.options.paused = true;
                torrent.options.auto_managed = false;
            }
            state.mark_dirty();
            state.idle_since.remove(&id);
            paused.push((id, name));
        }
    }

    (released, paused)
}

// ------------------------------------------------------------ peer ledger

/// Keeps a running account of what each peer has done.
///
/// libtorrent's per-peer counters belong to a connection and die with it, so
/// nothing in a torrent client can answer "what has that address ever given
/// back" — every visit looks unremarkable on its own. This samples them and
/// adds the differences, so the answer accumulates.
///
/// Off unless asked for. It costs a peer list per torrent per pass and a
/// record per address, which nobody should pay for a question they never ask.
async fn keep_the_peer_ledger(core: Arc<Core>) {
    // How often the sample is taken. Short enough that a peer that connects,
    // takes what it wants and leaves is caught at least once; long enough that
    // a library of a few hundred torrents is not asked about its peers
    // constantly.
    const EVERY: Duration = Duration::from_secs(15);
    // The ledger is written on the way out, and on this timer as well: a
    // daemon that is killed rather than stopped should lose minutes, not days.
    const SAVE_EVERY: Duration = Duration::from_secs(300);

    let mut last_save = std::time::Instant::now();

    loop {
        tokio::time::sleep(EVERY).await;

        let settings =
            crate::peers::Settings::from_config(setting(&core, "peers").await.as_ref()).sane();
        if !settings.enabled {
            continue;
        }

        let now = now();
        let ttl = settings.ttl_seconds();
        let save = last_save.elapsed() >= SAVE_EVERY;
        if save {
            last_save = std::time::Instant::now();
        }

        // In batches rather than in one pass. Every peer list is a round trip
        // to libtorrent's own thread — about thirty microseconds each — and
        // they used to be taken with the session thread held from the first to
        // the last, so a library of a few thousand stalled every client for
        // the length of the whole sweep. Each batch is its own job, and
        // anything a client asked for goes in between.
        const BATCH: usize = 64;

        let wanted = match core.manager.with(torrents_with_peers).await {
            Ok(wanted) => wanted,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };

        let mut observations: Vec<crate::peers::Observation> = Vec::new();
        let mut lost = false;
        for batch in wanted.chunks(BATCH) {
            let batch = batch.to_vec();
            match core
                .manager
                .with(move |state| observe_peers(state, &batch))
                .await
            {
                Ok(mut seen) => observations.append(&mut seen),
                Err(err) => {
                    tracing::warn!(error = %err, "the torrent manager is not answering");
                    lost = true;
                    break;
                }
            }
        }
        if lost {
            continue;
        }

        let outcome = core
            .manager
            .with(move |state| fold_observations(state, observations, now, ttl, save))
            .await;

        match outcome {
            Ok((seen, forgotten)) => {
                if forgotten > 0 {
                    tracing::debug!(forgotten, "peers dropped from the ledger");
                }
                tracing::trace!(seen, "peers sampled");
            }
            Err(err) => tracing::warn!(error = %err, "the torrent manager is not answering"),
        }
    }
}

/// Which torrents have peers worth asking about.
///
/// One walk of the library, which is cheap; the asking is what is not, and it
/// is done in batches by the caller.
fn torrents_with_peers(state: &mut crate::manager::SessionState) -> Vec<String> {
    state
        .session
        .all_torrent_status()
        .into_iter()
        .filter(|status| status.num_peers > 0)
        .map(|status| status.info_hash)
        .collect()
}

/// The peers of one batch of torrents.
///
/// Inside the session thread, because that is where the peer lists are — but
/// only for as long as this batch takes, so a client asking for something
/// while the sweep runs waits for sixty-odd peer lists rather than for all of
/// them.
fn observe_peers(
    state: &mut crate::manager::SessionState,
    wanted: &[String],
) -> Vec<crate::peers::Observation> {
    // Gathered rather than folded in here, so the ledger's lock is taken once
    // for the whole sweep and not once per batch.
    let mut observations: Vec<crate::peers::Observation> = Vec::new();

    for id in wanted {
        let Ok(peers) = state.session.peers(id) else {
            continue;
        };
        if peers.is_empty() {
            continue;
        }

        // The fingerprint of what this torrent carries, computed the first
        // time it is wanted and kept: the file list cannot change once the
        // metadata is there, and this is the one call in the pass that has to
        // go and fetch something.
        let content = match state.torrents.get(id) {
            Some(torrent) => match &torrent.content_id {
                Some(existing) => existing.clone(),
                None => {
                    let files = state.session.files(id).unwrap_or_default();
                    let fingerprint = crate::torrent::content_fingerprint(&files);
                    if let Some(torrent) = state.torrents.get_mut(id) {
                        // Stored even when empty: an empty answer means the
                        // metadata is not there yet, and asking again next
                        // pass is the point.
                        if !fingerprint.is_empty() {
                            torrent.content_id = Some(fingerprint.clone());
                        }
                    }
                    fingerprint
                }
            },
            None => continue,
        };

        for peer in peers {
            observations.push(crate::peers::Observation {
                address: peer.ip.clone(),
                client: peer.client.clone(),
                torrent: id.clone(),
                content: content.clone(),
                // Ours is what we sent them: libtorrent's `total_upload` is
                // the upload of this connection, which is us to them.
                sent: peer.total_upload,
                received: peer.total_download,
            });
        }
    }

    observations
}

/// Folds a sweep's observations into the ledger, in one lock.
fn fold_observations(
    state: &mut crate::manager::SessionState,
    observations: Vec<crate::peers::Observation>,
    now: f64,
    ttl: f64,
    save: bool,
) -> (usize, usize) {
    let seen = observations.len();
    let Ok(mut ledger) = state.peers.lock() else {
        return (0, 0);
    };
    for observation in &observations {
        ledger.observe(observation, now);
    }
    let forgotten = ledger.forget_old(now, ttl);
    let should_save = save;
    drop(ledger);

    if should_save {
        state.save_peers();
    }

    (seen, forgotten)
}

// ------------------------------------------------------------ tracker rules

/// Applies each tracker's rules to the torrents that announce to it.
///
/// Three rules, in the order that matters when a torrent qualifies for more
/// than one: label it, move it, then remove it. Labelling first so a torrent
/// is filed correctly while it still exists; removing last for the same
/// reason. A torrent whose move is starting in this pass is not removed in it,
/// because the removal would land in the middle of the move.
///
/// The removal is the one rule in the daemon that deletes something nobody
/// pressed a button for, so it is written to be boring and to be refused
/// easily: off unless a named tracker has it on, only ever a torrent
/// libtorrent calls finished, measured from a completion time libtorrent
/// recorded, and the files kept unless that tracker's entry says otherwise.
///
/// A minute between passes. The delays are in hours, so a sweep any more eager
/// than that would only be work; a sweep any lazier would make a delay of zero
/// look broken.
async fn apply_tracker_rules(core: Arc<Core>) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;

        // When each tracker went up or down, whether or not any rule is set:
        // the info window shows it, and a rule turned on later has to find a
        // tracker that has been down for a day already counted as such.
        note_tracker_changes(&core).await;
        // Banned torrents and blocked trackers, whether or not any other
        // rule is set.
        enforce_blocklist(&core).await;

        let settings =
            tracker::Settings::from_config(setting(&core, "tracker").await.as_ref()).sane();
        // A label can forbid the removals below, and the label wins: see
        // `label::Options::never_remove`. It can also have rules of its own.
        let labels = label::Settings::from_config(setting(&core, "label").await.as_ref());
        // Nothing configured is the normal case, and what is behind this check
        // is a status sweep of the whole library.
        if !settings.any_rule() && !labels.any_sweep_rule() {
            continue;
        }
        // Where the archive keeps torrents: a move rule leaves those alone.
        let archive_targets =
            archive::Settings::from_config(setting(&core, "archive").await.as_ref()).usable();

        let now = now();
        let work = match core
            .manager
            .with(move |state| {
                decide_tracker_work(state, &settings, &labels, &archive_targets, now)
            })
            .await
        {
            Ok(work) => work,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };

        // Limits first: a torrent about to be moved or removed may as well
        // spend its last minutes obeying the rule it is under, and a torrent
        // that is merely new gets them before it has downloaded much.
        for wanted in work.limits {
            let options = Value::Dict(
                wanted
                    .options
                    .iter()
                    .map(|(key, value)| {
                        (Value::Str(key.clone()), crate::core::json_to_value(value))
                    })
                    .collect(),
            );
            match core
                .apply_torrent_options(vec![wanted.id.clone()], options)
                .await
            {
                Ok(_) => {
                    core.manager
                        .with({
                            let id = wanted.id.clone();
                            let fingerprint = wanted.fingerprint.clone();
                            move |state| {
                                state.tracker_limits.insert(id, fingerprint);
                            }
                        })
                        .await
                        .ok();
                    tracing::info!(torrent = %wanted.id, tracker = %wanted.host,
                        "limits applied by the tracker's rule");
                    record(
                        &core,
                        Action::new(rule::TRACKER, did::LIMITED, now)
                            .torrent(&wanted.id, &wanted.name)
                            .detail(format!("{} sets the limits here", wanted.host)),
                    );
                }
                Err(err) => tracing::warn!(torrent = %wanted.id, error = %err.message,
                    "could not apply a tracker's limits"),
            }
        }

        for wanted in work.labels {
            // The same call `label.set_torrent` makes, so the label is created
            // if it has gone missing and whatever it applies is applied.
            match core.assign_label(&wanted.id, &wanted.label).await {
                Ok(()) => {
                    tracing::info!(torrent = %wanted.id, tracker = %wanted.host,
                        label = %wanted.label, "labelled by the tracker's rule");
                    record(
                        &core,
                        Action::new(rule::TRACKER, did::LABELLED, now)
                            .torrent(&wanted.id, &wanted.name)
                            .detail(format!(
                                "{} says its torrents go in {}",
                                wanted.host, wanted.label
                            )),
                    );
                }
                Err(err) => tracing::warn!(torrent = %wanted.id, label = %wanted.label,
                    error = %err.message,
                    "could not label a torrent its tracker's rule names"),
            }
        }

        // One move at a time. Free space is measured before a move writes
        // anything, so starting several in one pass lets each of them see the
        // same room and together overfill the destination. Nothing starts while
        // any move is still copying (this rule's, completion's or by hand);
        // the next pass measures again once the disk says what it really has.
        if !work.moving_now {
            for candidate in work.moves {
                if start_move(&core, &candidate, 0, now).await {
                    break;
                }
            }
        }

        for removal in work.removals {
            remove_for_tracker(&core, &removal, now).await;
        }

        for (id, name, label) in work.pauses {
            // As a pause by hand: off the queue too, or it would start again.
            let wanted = id.clone();
            let paused = core
                .manager
                .with(move |state| {
                    use redeluge_libtorrent::{flags, FlagChange};
                    let change = FlagChange::new()
                        .set_to(flags::PAUSED, true)
                        .set_to(flags::AUTO_MANAGED, false);
                    let outcome = state.session.set_flags(&wanted, change);
                    if outcome.is_ok() {
                        if let Some(torrent) = state.torrents.get_mut(&wanted) {
                            torrent.options.paused = true;
                            torrent.options.auto_managed = false;
                        }
                        state.mark_dirty();
                    }
                    outcome
                })
                .await;
            if !matches!(paused, Ok(Ok(()))) {
                tracing::warn!(torrent = %id, "could not pause a torrent at its label's seed time");
                continue;
            }
            tracing::info!(torrent = %id, %label, "paused: its label's seed time is up");
            record(
                &core,
                Action::new(rule::LABEL, did::PAUSED, now)
                    .torrent(&id, &name)
                    .detail(format!("the label {label} seeds this long and no longer")),
            );
        }
    }
}

/// Holds what is banned or announces to a blocked tracker, and tells the *arr
/// instances that are due to hear about it. See `banned.rs`.
async fn enforce_blocklist(core: &Core) {
    let trackers = tracker::Settings::from_config(setting(core, "tracker").await.as_ref());
    let blocked = trackers.blocked();
    let names: Vec<String> = trackers
        .ban_names
        .iter()
        .map(|pattern| pattern.trim().to_owned())
        .filter(|pattern| !pattern.is_empty())
        .collect();
    let at = now();
    let found = core
        .manager
        .with(move |state| {
            // Nothing banned and nothing blocked is the normal case, and what
            // is behind it is a status sweep of the whole library.
            if blocked.is_empty() && names.is_empty() && state.banned.torrents.is_empty() {
                return crate::banned::Found::default();
            }
            let arr = state.arr.clone();
            crate::banned::enforce(state, &blocked, &names, &|label| arr.sends(label), at)
        })
        .await
        .unwrap_or_default();

    for (hash, name, reason) in found.held {
        tracing::info!(torrent = %hash, %reason, "held: it is banned");
        record(
            core,
            Action::new(rule::BLOCKLIST, did::BLOCKED, at)
                .torrent(&hash, &name)
                .detail(reason),
        );
    }
    for (hash, _label) in found.to_send {
        let _ = core.tell_arr(&hash, true).await;
    }

    // Dropped once the *arr has been told, or straight away when there is
    // nobody to tell: the *arr finds a download in its queue only while the
    // client still has it, so it is told first.
    let drops = core
        .manager
        .with(|state| crate::banned::due_to_drop(state))
        .await
        .unwrap_or_default();
    for (hash, name, with_data) in drops {
        match core.remove_one(&hash, with_data).await {
            Ok(()) => {
                tracing::info!(torrent = %hash, data = with_data, "removed: it is banned");
                record(
                    core,
                    Action::new(rule::BLOCKLIST, did::REMOVED, at)
                        .torrent(&hash, &name)
                        .detail(if with_data {
                            "banned, removed with its files"
                        } else {
                            "banned, removed; finished, so its files are kept"
                        }),
                );
            }
            Err(err) => tracing::warn!(torrent = %hash, error = %err.message,
                "could not remove a banned torrent"),
        }
    }
}

/// Records which tracker domains went up or down since the last pass, saves
/// the dates when anything changed, and writes each flip to the activity log.
async fn note_tracker_changes(core: &Core) {
    let rows = match core.tracker_rows().await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(error = %err.message, "the torrent manager is not answering");
            return;
        }
    };
    let health = crate::trackerinfo::by_domain(&rows);
    let at = now();
    let flipped = core
        .manager
        .with(move |state| {
            let (flipped, changed) = state.tracker_changes.observe(&health, at);
            if changed {
                if let Err(err) = state.tracker_changes.save(&state.config_dir) {
                    tracing::warn!(error = %err, "could not save when the trackers went up or down");
                }
            }
            flipped
        })
        .await
        .unwrap_or_default();

    for (host, up) in flipped {
        tracing::info!(tracker = %host, up, "a tracker changed state");
        record(
            core,
            Action::new(
                rule::TRACKER,
                if up { did::CAME_UP } else { did::WENT_DOWN },
                at,
            )
            .detail(format!(
                "{host} {}",
                if up {
                    "is answering again"
                } else {
                    "stopped answering"
                }
            )),
        );
    }
}

/// What one pass of the tracker rules has decided.
#[derive(Default)]
struct TrackerWork {
    limits: Vec<TrackerLimit>,
    labels: Vec<TrackerLabel>,
    moves: Vec<RuleMove>,
    removals: Vec<TrackerRemoval>,
    /// Torrents a label's seed time is up for: id, name, label.
    pauses: Vec<(String, String, String)>,
    /// Whether any torrent's files are being moved right now.
    moving_now: bool,
}

/// Limits a tracker's rule wants a torrent to carry.
struct TrackerLimit {
    id: String,
    name: String,
    host: String,
    /// The rule's limits as `core.set_torrent_options` takes them.
    options: Vec<(String, Json)>,
    /// What was applied, so the same rule is not applied twice.
    fingerprint: String,
}

/// Which torrent, and which tracker's rule is why.
///
/// The name travels with the id everywhere here because the history has to say
/// what was acted on after the fact, and after a removal there is nothing left
/// to look it up in.
struct TrackerLabel {
    id: String,
    name: String,
    host: String,
    label: String,
}

/// A move a rule asks for, before anybody has looked at the disk.
struct RuleMove {
    id: String,
    name: String,
    /// Who asked: a tracker's domain, or a label.
    host: String,
    from: String,
    to: String,
    /// What will have to fit at the destination.
    size: i64,
    /// Which rule, and what the history says about it.
    which: &'static str,
    detail: String,
    /// Onto an archive target, as opposed to back from one or a plain move:
    /// what makes the torrent show "Moving to archive" straight away.
    to_archive: bool,
    /// The archive target's name when the move goes onto one: what the
    /// interface shows from the first second, before the next sweep.
    target_name: Option<String>,
    /// Pause the torrent before the copy and keep it paused until rclone has
    /// uploaded it: a torrent seeding during its upload reopens its files,
    /// and rclone takes a file opened during its upload as changed and starts
    /// it again. Set for moves onto a target whose rc says when it is done.
    hold: bool,
}

/// A removal a tracker's rule asks for.
struct TrackerRemoval {
    id: String,
    name: String,
    /// Who asked: a tracker's host, or "the label …".
    host: String,
    with_data: bool,
    why: Why,
    /// Which rule, for the history.
    rule: &'static str,
}

/// Which of the two removal rules asked.
enum Why {
    Finished,
    TrackerDown,
    Inactive,
    SeedTime,
}

/// Which of a rule's three removals is due for this torrent, if any, and
/// whether it takes the files.
///
/// `finished_strictly` is [`tracker::finished_at`]'s strict answer, and
/// `down_since` when its tracker went down, if it has. The caller has already
/// ruled out a torrent that is moving.
fn removal_due(
    options: &tracker::Options,
    status: &redeluge_libtorrent::TorrentStatus,
    finished_strictly: f64,
    down_since: Option<f64>,
    now: f64,
) -> Option<(bool, Why)> {
    if options.removes()
        && status.is_finished
        && tracker::due(finished_strictly, now, options.remove_after_hours)
    {
        return Some((options.remove_data, Why::Finished));
    }
    // A download whose tracker has been gone too long. Disjoint from the rule
    // above, which only takes finished torrents. From when it went down or
    // when this torrent arrived, whichever is later: a torrent added to a
    // dead tracker gets the whole wait, not what is left of somebody else's.
    if options.remove_when_down
        && !status.is_finished
        && down_since.is_some_and(|since| {
            tracker::due(
                since.max(status.added_time as f64),
                now,
                options.remove_down_hours,
            )
        })
    {
        return Some((options.remove_down_data, Why::TrackerDown));
    }
    // Nothing sent or received for too long, finished or not.
    if !status.is_paused
        && tracker::inactive_due(
            options,
            status.time_since_download,
            status.time_since_upload,
            status.added_time,
            status.distributed_copies,
            now,
        )
    {
        return Some((options.inactive_remove_data, Why::Inactive));
    }
    None
}

/// One pass over the library: what each tracker's rules have to say about it.
///
/// Decided here and carried out by the caller, so the session thread is not
/// held while a disk is measured or a label is written to the configuration.
fn decide_tracker_work(
    state: &mut crate::manager::SessionState,
    settings: &tracker::Settings,
    labels: &label::Settings,
    archive_targets: &[archive::Target],
    now: f64,
) -> TrackerWork {
    let mut work = TrackerWork::default();

    for status in state.session.all_torrent_status() {
        work.moving_now |= status.moving_storage;
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        // Asked for and not yet reported by libtorrent still counts as moving.
        work.moving_now |= torrent.moving_to.is_some();
        // A banned torrent is held, and the promise is that nothing deletes
        // it: no rule of a tracker's touches it until the ban is lifted.
        if state.banned.contains(&status.info_hash) {
            continue;
        }

        // The sidebar's grouping, so a rule applies to the row somebody set it
        // on. The two have to be the same function or the rule silently never
        // matches. Looked up before the torrent is borrowed, because it may
        // fill the cache behind it.
        // A cross-seed follows its source's tracker: see `rule_host`.
        let host = state.rule_host(&status);
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };

        let id = status.info_hash.clone();

        // A label that claims this tracker's new torrents, Deluge's auto_add.
        // Before the tracker's own rule, which only labels what is unlabelled
        // too and so would race it.
        if torrent.options.label.is_empty() {
            if let Some(wanted) = labels.auto_label_for(&host) {
                work.labels.push(TrackerLabel {
                    id: id.clone(),
                    name: status.name.clone(),
                    host: host.clone(),
                    label: wanted.to_owned(),
                });
                continue;
            }
        }
        let label_options = labels.options(&torrent.options.label);
        let label_removal = label_options.and_then(label::Options::removal_rule);
        let seed_limit = label_options.and_then(label::Options::seed_limit);
        let options = settings.options(&host);
        if options.is_none() && label_removal.is_none() && seed_limit.is_none() {
            continue;
        }
        // The sections below that only a tracker rule has.
        let tracker_rule = options;
        let options = options.cloned().unwrap_or_default();

        // When the rules that can be undone consider this finished, and when
        // the one that cannot does. They differ, and `finished_at` says why.
        let finished = tracker::finished_at(status.completed_time, status.added_time, false);
        let finished_strictly =
            tracker::finished_at(status.completed_time, status.added_time, true);

        // ----------------------------------------------------------- limits
        // Applied when this torrent is first seen under the rule, and again
        // when the rule changes. Not every pass: a limit somebody sets by hand
        // is theirs to keep until the rule itself moves.
        if options.limits() {
            let fingerprint = options.limits_fingerprint();
            let applied = state.tracker_limits.get(&id);
            if applied != Some(&fingerprint) {
                work.limits.push(TrackerLimit {
                    id: id.clone(),
                    name: status.name.clone(),
                    host: host.clone(),
                    options: options.to_torrent_options(),
                    fingerprint,
                });
            }
        }

        // ------------------------------------------------------------ label
        if options.labels() {
            // Normalised here rather than compared raw: `assign_label` stores
            // the normal form, so comparing against what was typed would find
            // them different every minute and relabel for ever.
            let wanted = crate::core::normalise_label(&options.label);
            let on_arrival = options.label_on_add && torrent.options.label.is_empty();
            let on_completion = options.label_when_done
                && status.is_finished
                && tracker::due(finished, now, options.label_after_hours);

            if (on_arrival || on_completion)
                && torrent.options.label != wanted
                && !wanted.is_empty()
            {
                work.labels.push(TrackerLabel {
                    id: id.clone(),
                    name: status.name.clone(),
                    host: host.clone(),
                    label: wanted,
                });
            }
        }

        // ------------------------------------------------------------- move
        let mut moving = status.moving_storage;
        if options.moves()
            && status.is_finished
            && !status.moving_storage
            && tracker::due(finished, now, options.move_after_hours)
            && status.save_path.trim_end_matches('/') != options.move_path.trim_end_matches('/')
            && !state.on_offline_archive(&status.save_path)
            && !state.on_offline_archive(&options.move_path)
            // Not one already being moved by anything, and not one on an
            // archive: the archive owns where those live. Without this the
            // two rules took turns — the tracker's brought an archived torrent
            // back, which deleted it from the mount and cancelled rclone's
            // upload, and the archive sent it out again, for ever.
            && torrent.moving_to.is_none()
            && archive::target_of(&status.save_path, archive_targets).is_none()
        {
            moving = true;
            work.moves.push(RuleMove {
                id: id.clone(),
                name: status.name.clone(),
                host: host.clone(),
                from: status.save_path.clone(),
                to: options.move_path.clone(),
                // What the files will take at the other end. `total_wanted` is
                // the files that were asked for; `total_done` covers a torrent
                // that has more on disk than it now wants.
                size: status.total_wanted.max(status.total_done),
                which: rule::TRACKER,
                target_name: None,
                to_archive: false,
                hold: false,
                detail: format!(
                    "{host} says its finished torrents go to {}",
                    options.move_path
                ),
            });
        }

        // ----------------------------------------------------------- remove
        // Not while it is being moved, in this pass or already: removing a
        // torrent out from under libtorrent's own file copy is the one way to
        // end up with half of it in each place.
        //
        // The tracker's rule is asked first, then the label's. And not when
        // the torrent's label says never: the label is somebody naming
        // exceptions by hand, the more specific statement of the two. Nor a
        // finished torrent that has not yet seeded its label's minimum.
        if moving {
            continue;
        }
        let down_since = state.tracker_changes.down_since(&host);
        let label_name = torrent.options.label.clone();
        let decided = tracker_rule
            .and_then(|rule| removal_due(rule, &status, finished_strictly, down_since, now))
            .map(|(with_data, why)| (with_data, why, rule::TRACKER, host.clone()))
            .or_else(|| {
                label_removal
                    .as_ref()
                    .and_then(|rule| removal_due(rule, &status, finished_strictly, down_since, now))
                    .map(|(with_data, why)| {
                        (
                            with_data,
                            why,
                            rule::LABEL,
                            format!("the label {label_name}"),
                        )
                    })
            })
            .or_else(|| {
                let (limit, remove) = seed_limit?;
                let due = status.is_finished && status.seeding_time >= limit;
                let with_data = remove?;
                due.then(|| {
                    (
                        with_data,
                        Why::SeedTime,
                        rule::LABEL,
                        format!("the label {label_name}"),
                    )
                })
            });

        if let Some((with_data, why, by_rule, by)) = decided {
            if labels.never_removes(&label_name) {
                tracing::debug!(torrent = %id, label = %label_name,
                    "a rule is due to remove this, and its label says not to");
            } else if status.is_finished && status.seeding_time < labels.min_seed_secs(&label_name)
            {
                tracing::debug!(torrent = %id, label = %label_name,
                    "a rule is due to remove this, and it has not seeded its label's minimum");
            } else {
                work.removals.push(TrackerRemoval {
                    id,
                    name: status.name.clone(),
                    host: by,
                    with_data,
                    why,
                    rule: by_rule,
                });
            }
        } else if let Some((limit, None)) = seed_limit {
            // Paused rather than removed: once, as it crosses the line.
            if status.is_finished && !status.is_paused && status.seeding_time >= limit {
                work.pauses.push((id, status.name.clone(), label_name));
            }
        }
    }

    work
}

/// Starts a move a rule asked for, if the destination has room. Says whether
/// it started.
///
/// The disk is measured here rather than in the pass above, so the session
/// thread is not held for a `statvfs` per torrent.
async fn start_move(core: &Core, candidate: &RuleMove, reserved: i64, at: f64) -> bool {
    let destination = std::path::Path::new(&candidate.to);
    let source = std::path::Path::new(&candidate.from);

    // Less what moves already running there are about to write: the disk does
    // not report it yet, and several started side by side would each see the
    // same room.
    let measured = free_space_at(destination);
    let free = if measured < 0 {
        measured
    } else {
        measured.saturating_sub(reserved.max(0))
    };
    let same = on_the_same_filesystem(source, destination);

    if !tracker::room_to_move(free, candidate.size, same) {
        // Once per torrent and destination: this is re-decided every minute,
        // and a disk that is full stays full for longer than that.
        warn_once(
            &format!("tracker move {} -> {}", candidate.id, candidate.to),
            &format!(
                "not moving it: {} free at the destination, {} needed with a gibibyte to spare",
                free, candidate.size
            ),
        );
        return false;
    }

    let id = candidate.id.clone();
    let to = candidate.to.clone();
    let archiving = candidate.to_archive;
    let target_name = candidate.target_name.clone();
    let hold = candidate.hold;
    let started = core
        .manager
        .with(move |state| {
            use redeluge_libtorrent::{flags, FlagChange};
            let pause = |paused: bool, managed: bool| {
                FlagChange::new()
                    .set_to(flags::PAUSED, paused)
                    .set_to(flags::AUTO_MANAGED, managed)
            };
            // Paused before the copy starts, so no peer opens the files at any
            // point between here and the end of rclone's upload. The archive's
            // sweep lets it go once rclone says the upload is done.
            let was_managed = state
                .torrents
                .get(&id)
                .is_none_or(|torrent| torrent.options.auto_managed);
            if hold {
                let _ = state.session.set_flags(&id, pause(true, false));
            }
            let outcome = state.session.move_storage(&id, &to);
            if outcome.is_err() && hold {
                let _ = state.session.set_flags(&id, pause(false, was_managed));
            }
            if outcome.is_ok() {
                // What makes the status say "Moving" until libtorrent answers
                // with the alert that updates the save path.
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.moving_to = Some(to);
                    // Now, not at the archive's next pass: a small torrent is
                    // copied into the mount's cache in less than that.
                    if archiving {
                        torrent.archive_state =
                            Some(crate::features::archive::ArchiveState::Archiving);
                        torrent.archive_target = target_name;
                    }
                    if hold {
                        if !torrent.options.archive_paused {
                            torrent.options.archive_was_managed = was_managed;
                        }
                        torrent.options.archive_upload_held = true;
                        torrent.options.paused = true;
                        torrent.options.auto_managed = false;
                    }
                }
                state.mark_dirty();
            }
            outcome
        })
        .await;

    match started {
        Ok(Ok(())) => {
            tracing::info!(torrent = %candidate.id, by = %candidate.host,
                destination = %candidate.to, rule = candidate.which, "moving");
            if candidate.hold {
                tracing::info!(torrent = %candidate.id,
                    "archive: paused until rclone has uploaded it");
            }
            record(
                core,
                Action::new(candidate.which, did::MOVED, at)
                    .torrent(&candidate.id, &candidate.name)
                    .detail(candidate.detail.clone()),
            );
            true
        }
        Ok(Err(err)) => {
            tracing::warn!(torrent = %candidate.id, error = %err,
                "could not move a torrent a rule is due to move");
            false
        }
        Err(err) => {
            tracing::warn!(error = %err, "the torrent manager is not answering");
            false
        }
    }
}

/// Removes a torrent a tracker's rule is done with.
async fn remove_for_tracker(core: &Core, removal: &TrackerRemoval, at: f64) {
    let with_data = removal.with_data;
    let files = if with_data {
        "with their files"
    } else {
        "keeping their files"
    };
    remove_for_rule(
        core,
        &removal.id,
        &removal.name,
        with_data,
        removal.rule,
        match removal.why {
            Why::Finished => format!(
                "{} says its finished torrents go, {}",
                removal.host,
                if with_data {
                    "with their files"
                } else {
                    "keeping their files"
                }
            ),
            Why::TrackerDown => format!(
                "the tracker has been down too long to finish this ({}), {files}",
                removal.host
            ),
            Why::SeedTime => format!("{} seeds this long and no longer, {files}", removal.host),
            Why::Inactive => format!(
                "{} says inactive torrents go, {}",
                removal.host,
                if with_data {
                    "with their files"
                } else {
                    "keeping their files"
                }
            ),
        },
        at,
    )
    .await;
}

/// Removes a torrent because a rule said so.
///
/// One path for every removal nobody pressed a button for: the announcements,
/// the state write and what the history records cannot drift apart between one
/// rule and the next, and the next rule to delete something has one place to
/// hook into rather than fifty lines to copy.
async fn remove_for_rule(
    core: &Core,
    id: &str,
    name: &str,
    with_data: bool,
    which: &'static str,
    detail: String,
    at: f64,
) {
    // Announced before and after, like `core.remove_torrent`, because a client
    // holding the torrent's details has to be told to let go of them before
    // they stop existing.
    //
    // Not while its files are on an archive that is offline. Nothing is lost
    // by waiting: the rule decides again on its next pass.
    let blocked = {
        let id = id.to_owned();
        core.manager
            .with(move |state| state.removal_blocked(&id, with_data))
            .await
            .unwrap_or(true)
    };
    if blocked {
        tracing::debug!(torrent = %id, rule = which, "removal waits for its archive to come back");
        return;
    }
    core.manager.announce(Event::PreTorrentRemoved {
        torrent_id: id.to_owned(),
    });

    let removed = {
        let id = id.to_owned();
        core.manager
            .with(move |state| {
                // Files another torrent still seeds are not this one's to
                // delete: the last of them to go takes them.
                let shared = with_data && !state.sharing_files(&id).is_empty();
                if shared {
                    tracing::info!(torrent = %id, "keeping the files: another torrent seeds them too");
                }
                let outcome = state.session.remove_torrent(&id, with_data && !shared);
                // Only forgotten once libtorrent has let go of it: a torrent
                // still in the session but gone from the daemon's state is
                // one nobody can see or remove any more.
                if outcome.is_ok() {
                    state.torrents.remove(&id);
                    state.forget(&id);
                    state.mark_dirty();
                    if let Err(err) = state.save_state() {
                        tracing::warn!(error = %err, "could not write the torrent state");
                    }
                }
                outcome
            })
            .await
    };

    match removed {
        Ok(Ok(())) => {
            tracing::info!(torrent = %id, rule = which, data = with_data,
                reason = %detail, "removed by a rule");
            record(
                core,
                Action::new(which, did::REMOVED, at)
                    .torrent(id, name)
                    .detail(detail),
            );
            core.manager.announce(Event::TorrentRemoved {
                torrent_id: id.to_owned(),
            });
        }
        Ok(Err(err)) => tracing::warn!(torrent = %id, rule = which, error = %err,
            "could not remove a torrent a rule is due to remove"),
        Err(err) => tracing::warn!(error = %err, "the torrent manager is not answering"),
    }
}

// ------------------------------------------------------------------- feeds

/// Reads the feeds and adds what the rules ask for.
///
/// The watched folders cover the case where something else decides and drops a
/// file in a directory; this is the case where the decision is a line in a
/// rule and a feed somebody follows.
///
/// Every minute is when this wakes; how often a feed is actually read is the
/// interval in the settings, which is in minutes and defaults to half an hour.
/// A feed is a page somebody else pays to serve, and reading it every two
/// seconds because the daemon happens to loop is rude.
async fn follow_feeds(core: Arc<Core>) {
    let config_dir = core.config_dir.clone();
    let mut seen = rss::Seen::load(&config_dir);
    let mut last_read: std::collections::BTreeMap<String, std::time::Instant> =
        std::collections::BTreeMap::new();

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;

        let settings = rss::Settings::from_config(setting(&core, "rss").await.as_ref()).sane();
        if !settings.worth_reading() {
            continue;
        }

        // A feed that is no longer configured stops being remembered, so its
        // record does not grow in a file for ever.
        let names: Vec<String> = settings
            .feeds
            .iter()
            .map(|feed| feed.name.clone())
            .collect();
        seen.keep_only(&names);

        let every = Duration::from_secs(settings.interval * 60);
        let mut changed = false;

        for feed in settings.feeds.iter().filter(|feed| feed.enabled) {
            let due = last_read
                .get(&feed.name)
                .is_none_or(|at| at.elapsed() >= every);
            if !due {
                continue;
            }
            last_read.insert(feed.name.clone(), std::time::Instant::now());

            let body = match read_feed(&feed.url).await {
                Some(body) => body,
                None => continue,
            };

            let items = rss::items(&body);
            if items.is_empty() {
                warn_once(
                    &format!("rss empty {}", feed.url),
                    "nothing in that feed looks like an item with a link",
                );
                continue;
            }

            // The first pass over a feed marks everything and adds nothing. A
            // feed's history is not a wish list, and following one should not
            // be fifty torrents.
            let first_look = !seen.read_before(&feed.name);
            if first_look {
                seen.start(&feed.name);
                tracing::info!(feed = %feed.name, items = items.len(),
                    "first look at a feed: noting what is in it, adding nothing");
            }

            for item in items {
                if seen.knows(&feed.name, &item.id) {
                    continue;
                }
                // Remembered only once it is settled: a .torrent that could
                // not be downloaded is tried again on the next pass rather
                // than never.
                let settled = match settings.rule_for(&feed.name, &item.title) {
                    Some(rule) if !first_look => {
                        let episode = rule
                            .one_per_episode
                            .then(|| rss::episode_of(&item.title))
                            .flatten();
                        if !rule.fits(item.size) {
                            tracing::debug!(feed = %feed.name, rule = %rule.name,
                                size = item.size, "a feed item is outside the rule's size bounds");
                            true
                        } else if episode
                            .as_deref()
                            .is_some_and(|episode| seen.has_episode(&rule.name, episode))
                        {
                            tracing::debug!(feed = %feed.name, rule = %rule.name,
                                "a feed offered an episode the rule already took");
                            true
                        } else {
                            let settled = add_from_feed(&core, feed, rule, &item).await;
                            if let (true, Some(episode)) = (settled, episode) {
                                seen.take_episode(&rule.name, &episode);
                            }
                            settled
                        }
                    }
                    _ => true,
                };
                if settled {
                    seen.remember(&feed.name, &item.id);
                    changed = true;
                }
            }
        }

        if changed {
            seen.save(&config_dir);
        }
    }
}

/// Fetches one feed, or says why it could not.
async fn read_feed(url: &str) -> Option<String> {
    match crate::core::fetch(url).await {
        Ok(body) => match String::from_utf8(body) {
            Ok(text) => Some(text),
            // A feed in another encoding is not something to guess at.
            Err(_) => {
                warn_once(
                    &format!("rss encoding {url}"),
                    "that feed is not UTF-8; it is not being read",
                );
                None
            }
        },
        Err(err) => {
            warn_once(
                &format!("rss fetch {url}"),
                &format!("could not read that feed: {}", err.message),
            );
            None
        }
    }
}

/// Adds one item the way its rule asked for.
/// Adds what a feed rule matched. False when it is worth trying again: the
/// .torrent could not be downloaded.
async fn add_from_feed(core: &Core, feed: &rss::Feed, rule: &rss::Rule, item: &rss::Item) -> bool {
    let mut options = core.torrent_defaults().await;
    options.paused = rule.paused;
    if !rule.save_path.trim().is_empty() {
        options.save_path = Some(rule.save_path.trim().to_owned());
    }
    let save_path = options.save_path.clone().unwrap_or_default();

    let request = if item.link.starts_with("magnet:") {
        options.magnet = Some(item.link.clone());
        redeluge_libtorrent::AddTorrent::from_magnet(item.link.clone(), save_path)
    } else {
        match crate::core::fetch(&item.link).await {
            Ok(dump) => redeluge_libtorrent::AddTorrent::from_file(dump, save_path),
            Err(err) => {
                tracing::warn!(feed = %feed.name, rule = %rule.name, error = %err.message,
                    "could not download what a feed rule wanted; trying again next pass");
                return false;
            }
        }
    };

    match core.add(request, options).await {
        Ok(value) => {
            let id = value.as_str().unwrap_or_default().to_owned();
            if !rule.label.trim().is_empty() {
                if let Err(err) = core.assign_label(&id, rule.label.trim()).await {
                    tracing::warn!(torrent = %id, error = %err.message,
                        "could not label a torrent a feed rule added");
                }
            }
            tracing::info!(torrent = %id, feed = %feed.name, rule = %rule.name,
                "added from a feed");
            record(
                core,
                Action {
                    at: now(),
                    rule: rule::FEED,
                    did: did::ADDED,
                    torrent_id: id,
                    name: item.title.clone(),
                    detail: if rule.name.trim().is_empty() {
                        feed.name.clone()
                    } else {
                        format!("{}, by {}", feed.name, rule.name.trim())
                    },
                },
            );
        }
        Err(err) => {
            // A duplicate is the ordinary case when two feeds carry the same
            // release, and it is not a failure worth a warning every pass.
            if err.exception == "AddTorrentError" && err.message.contains("already") {
                tracing::debug!(feed = %feed.name, "a feed offered a torrent that is already here");
            } else {
                tracing::warn!(feed = %feed.name, rule = %rule.name, error = %err.message,
                    "could not add what a feed rule wanted");
            }
        }
    }
    true
}

// --------------------------------------------------------------- cross-seed

/// A finished torrent to look for on a tracker it may be cross-seeded to.
struct XseedCandidate {
    id: String,
    name: String,
    save_path: String,
    label: String,
    size: i64,
    files: Vec<(String, i64)>,
    target: String,
    torznab: String,
}

/// A cross-seed added over the files and still being checked against them.
struct XseedPending {
    id: String,
    name: String,
    target: String,
    source: String,
}

/// Finds each finished torrent on the trackers its own allows cross-seeding
/// to, and seeds the ones whose files are already here. See `xseed.rs`.
async fn cross_seed(core: Arc<Core>) {
    let config_dir = core.config_dir.clone();
    let mut searched = xseed::Searched::load(&config_dir);
    let mut pending: Vec<XseedPending> = Vec::new();
    // What the last pass found, logged again only when it changes, so a
    // quiet library is not a line a minute.
    let mut last: Option<(bool, usize, usize)> = None;
    tracing::info!(
        every_secs = 60,
        searches_per_pass = xseed::SEARCHES_PER_PASS,
        "cross-seed loop started"
    );

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        pending = confirm_cross_seeds(&core, pending).await;

        let settings =
            tracker::Settings::from_config(setting(&core, "tracker").await.as_ref()).sane();
        for target in xseed::unsearchable(&settings) {
            warn_once(
                &format!("xseed target {target}"),
                "named in a cross-seed rule but has no Torznab search: tick Search and fill its address in that tracker's settings",
            );
        }
        if !xseed::any(&settings) {
            if last != Some((false, 0, 0)) {
                tracing::info!("cross-seed: no tracker can be cross-seeded, nothing to search");
            }
            last = Some((false, 0, 0));
            continue;
        }
        let every_days = settings.xseed_retry_days;
        let Ok((candidates, here)) = core
            .manager
            .with(move |state| {
                let here = state.torrents.keys().cloned().collect();
                (xseed_candidates(state, &settings), here)
            })
            .await
        else {
            continue;
        };
        searched.keep_only(&here);

        let now = now();
        let mut changed = false;
        let candidates_len = candidates.len();
        let due: Vec<XseedCandidate> = candidates
            .into_iter()
            .filter(|c| searched.due(&c.id, &c.target, now, every_days))
            .take(xseed::SEARCHES_PER_PASS)
            .collect();
        let summary = (true, candidates_len, due.len());
        if last != Some(summary) {
            tracing::info!(
                candidates = candidates_len,
                due = due.len(),
                retry_days = every_days,
                "cross-seed pass: finished torrents on a cross-seeding tracker, searched now"
            );
            last = Some(summary);
        }
        for candidate in due {
            // A search that could not be made is made again next pass.
            if let Some(added) = search_cross_seed(&core, &candidate).await {
                pending.extend(added);
                searched.remember(&candidate.id, &candidate.target, now);
                changed = true;
            }
        }
        if changed {
            searched.save(&config_dir);
        }
    }
}

fn xseed_candidates(
    state: &mut crate::manager::SessionState,
    settings: &tracker::Settings,
) -> Vec<XseedCandidate> {
    let mut out = Vec::new();
    let statuses = state.session.all_torrent_status();
    let own_host = |state: &mut crate::manager::SessionState,
                    status: &redeluge_libtorrent::TorrentStatus| {
        let trackers = state.tracker_list(status, false);
        crate::torrent::tracker_host(&crate::torrent::current_tracker(
            &status.current_tracker,
            &trackers,
        ))
    };
    // Where each torrent is already cross-seeded, so its .torrent is not
    // downloaded again every interval only to be refused as a duplicate.
    let mut seeded_on = std::collections::BTreeSet::new();
    for status in &statuses {
        let source = state
            .torrents
            .get(&status.info_hash)
            .map(|torrent| torrent.options.xseed_of.clone())
            .unwrap_or_default();
        if !source.is_empty() {
            seeded_on.insert((source, own_host(state, status)));
        }
    }
    for status in statuses {
        if !status.is_finished || state.banned.contains(&status.info_hash) {
            continue;
        }
        // A cross-seed is not searched from: its source is.
        if state
            .torrents
            .get(&status.info_hash)
            .is_some_and(|torrent| !torrent.options.xseed_of.is_empty())
        {
            continue;
        }
        let host = own_host(state, &status);
        let targets: Vec<(String, String)> = xseed::targets(settings, &host)
            .into_iter()
            .filter(|(target, _)| !seeded_on.contains(&(status.info_hash.clone(), target.clone())))
            .collect();
        if targets.is_empty() {
            continue;
        }
        let files: Vec<(String, i64)> = state
            .session
            .files(&status.info_hash)
            .unwrap_or_default()
            .into_iter()
            .map(|file| (file.path, file.size))
            .collect();
        let label = state
            .torrents
            .get(&status.info_hash)
            .map(|torrent| torrent.options.label.clone())
            .unwrap_or_default();
        for (target, torznab) in targets {
            out.push(XseedCandidate {
                id: status.info_hash.clone(),
                name: status.name.clone(),
                save_path: status.save_path.clone(),
                label: label.clone(),
                size: files.iter().map(|(_, size)| size).sum(),
                files: files.clone(),
                target,
                torznab,
            });
        }
    }
    out
}

/// Searches one tracker for one torrent. `None` when the search itself
/// failed; otherwise what was added and is waiting for its check.
async fn search_cross_seed(core: &Core, candidate: &XseedCandidate) -> Option<Vec<XseedPending>> {
    let url = xseed::search_url(&candidate.torznab, &candidate.name)?;
    // Not `read_feed`: its warning carries the address, which here holds the
    // API key and the torrent's name. Logs say the hash and the tracker only.
    let body = match crate::core::fetch(&url).await.map(String::from_utf8) {
        Ok(Ok(body)) => body,
        _ => {
            warn_once(
                &format!("xseed search {}", candidate.target),
                &format!("could not search {} for a cross-seed", candidate.target),
            );
            tracing::debug!(torrent = %candidate.id, tracker = %candidate.target,
                "a cross-seed search failed; trying again next pass");
            return None;
        }
    };
    let mut added = Vec::new();

    // Only an exact size is worth downloading a .torrent for: that is the
    // whole of the discovery, and it costs the indexer one search.
    let items = rss::items(&body);
    let same_size = items
        .iter()
        .filter(|item| item.size == candidate.size && !item.link.starts_with("magnet:"))
        .count();
    // Hash and tracker only: the name and the search address stay out.
    tracing::info!(torrent = %candidate.id, tracker = %candidate.target,
        results = items.len(), same_size, "searched for a cross-seed");
    for item in items {
        if item.size != candidate.size || item.link.starts_with("magnet:") {
            continue;
        }
        let dump = match crate::core::fetch(&item.link).await {
            Ok(dump) => dump,
            // The error names the link, which carries the tracker's passkey.
            Err(_) => {
                tracing::warn!(torrent = %candidate.id, tracker = %candidate.target,
                    "could not download a cross-seed candidate");
                continue;
            }
        };

        // Paused as far as the saved state goes, so a restart in the middle of
        // the check brings it back paused rather than downloading.
        let mut options = core.torrent_defaults().await;
        options.paused = true;
        options.auto_managed = false;
        options.save_path = Some(candidate.save_path.clone());
        let id = match core
            .add(
                AddTorrent::from_file(dump, candidate.save_path.clone()),
                options,
            )
            .await
        {
            Ok(id) => id.as_str().unwrap_or_default().to_owned(),
            // Already here (cross-seeded before, or the same torrent).
            Err(err) => {
                tracing::debug!(torrent = %candidate.id, error = %err.message,
                    "a cross-seed candidate was not added");
                continue;
            }
        };

        let theirs_match = {
            let id = id.clone();
            let ours = candidate.files.clone();
            core.manager
                .with(move |state| {
                    use redeluge_libtorrent::{flags, FlagChange};
                    let theirs: Vec<(String, i64)> = state
                        .session
                        .files(&id)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|file| (file.path, file.size))
                        .collect();
                    if !xseed::same_files(&ours, &theirs) {
                        return false;
                    }
                    // Checked against the files, then stopped by libtorrent
                    // itself before it can download a byte; upload mode in
                    // case it is ever not.
                    let change = FlagChange::new()
                        .set_to(flags::PAUSED, false)
                        .set_to(flags::STOP_WHEN_READY, true)
                        .set_to(flags::UPLOAD_MODE, true);
                    state.session.set_flags(&id, change).is_ok()
                })
                .await
                .unwrap_or(false)
        };
        if !theirs_match {
            remove_for_rule(
                core,
                &id,
                &item.title,
                false,
                rule::XSEED,
                format!("not the same files as on {}", candidate.target),
                now(),
            )
            .await;
            continue;
        }
        if !candidate.label.is_empty() {
            core.assign_label(&id, &candidate.label).await.ok();
        }
        tracing::info!(torrent = %id, source = %candidate.id, tracker = %candidate.target,
            "checking a cross-seed against the files already here");
        added.push(XseedPending {
            id,
            name: item.title.clone(),
            target: candidate.target.clone(),
            source: candidate.id.clone(),
        });
        // One is enough: the same files on the same tracker twice is a dupe.
        break;
    }
    Some(added)
}

/// Seeds the cross-seeds whose check found every piece, and removes the rest,
/// leaving the files alone. The ones still checking are handed back.
async fn confirm_cross_seeds(core: &Core, pending: Vec<XseedPending>) -> Vec<XseedPending> {
    let mut waiting = Vec::new();
    for cross in pending {
        let verdict = {
            let id = cross.id.clone();
            let source = cross.source.clone();
            core.manager
                .with(move |state| {
                    use redeluge_libtorrent::{flags, FlagChange, TorrentState};
                    let status = state.session.torrent_status(&id).ok()?;
                    if matches!(
                        status.state,
                        TorrentState::CheckingFiles | TorrentState::CheckingResumeData
                    ) || !status.is_paused
                    {
                        return Some(None);
                    }
                    if status.progress < 1.0 {
                        return Some(Some(false));
                    }
                    let change = FlagChange::new()
                        .set_to(flags::UPLOAD_MODE, false)
                        .set_to(flags::STOP_WHEN_READY, false)
                        .set_to(flags::AUTO_MANAGED, true)
                        .set_to(flags::PAUSED, false);
                    state.session.set_flags(&id, change).ok()?;
                    if let Some(torrent) = state.torrents.get_mut(&id) {
                        torrent.options.paused = false;
                        torrent.options.auto_managed = true;
                        torrent.options.xseed_of = source;
                    }
                    state.mark_dirty();
                    Some(Some(true))
                })
                .await
                .ok()
                .flatten()
        };
        match verdict {
            // Gone, or libtorrent would not take the change: nothing to wait for.
            None => {}
            Some(None) => waiting.push(cross),
            Some(Some(true)) => {
                tracing::info!(torrent = %cross.id, tracker = %cross.target, "cross-seeding");
                record(
                    core,
                    Action::new(rule::XSEED, did::ADDED, now())
                        .torrent(&cross.id, &cross.name)
                        .detail(format!("the same files, seeded on {} too", cross.target)),
                );
            }
            Some(Some(false)) => {
                remove_for_rule(
                    core,
                    &cross.id,
                    &cross.name,
                    false,
                    rule::XSEED,
                    format!("not every piece for {} is here", cross.target),
                    now(),
                )
                .await;
            }
        }
    }
    waiting
}

// ------------------------------------------------------------------ archive

/// Keeps the torrents on archive targets alive through their mounts' outages,
/// and sends a label's quiet torrents to its target. See `archive.rs`.
///
/// Every fifteen seconds, the same as the disk-space rule: an outage has to
/// be caught before libtorrent's next read on the mount fails, and a probe is
/// a directory listing and a few `stat`s.
async fn keep_archives(core: Arc<Core>) {
    let client = archive::client();
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;

        let archive_settings =
            archive::Settings::from_config(setting(&core, "archive").await.as_ref());
        let targets = archive_settings.usable();
        let limits = Limits {
            moves: archive_settings.moves_allowed(),
            per_target: archive_settings.uploads_allowed(),
        };
        let labels = label::Settings::from_config(setting(&core, "label").await.as_ref());
        let download = setting(&core, "download_location")
            .await
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| "/downloads".to_owned());

        // Nothing configured is the normal case, and what is behind this is a
        // status sweep of the whole library every fifteen seconds. Unless
        // something is left over to undo — a hold, a state, a note from when
        // there were targets — there is nothing to do.
        if targets.is_empty() && !labels.any_archive_rule() {
            let leftovers = core
                .manager
                .with(|state| {
                    state.torrents.values().any(|torrent| {
                        torrent.options.archive_paused
                            || torrent.archive_state.is_some()
                            || !torrent.archive_note.is_empty()
                    }) || !state.archive_offline.is_empty()
                })
                .await
                .unwrap_or(false);
            if !leftovers {
                continue;
            }
        }

        // All at once: one hung target must not delay noticing the others.
        let mut probes = tokio::task::JoinSet::new();
        for (index, target) in targets.iter().enumerate() {
            let path = target.path.clone();
            probes.spawn(async move { (index, archive::probe(path).await) });
        }
        let mut online = vec![false; targets.len()];
        while let Some(Ok((index, up))) = probes.join_next().await {
            online[index] = up;
        }

        let mut queues: Vec<Option<Vec<archive::Queued>>> = vec![None; targets.len()];
        for (index, target) in targets.iter().enumerate() {
            if online[index] && !target.rc_url.is_empty() {
                queues[index] = archive::upload_queue(client, &target.rc_url).await;
                if queues[index].is_none() {
                    warn_once(
                        &format!("archive rc {}", target.name),
                        &format!(
                            "rclone's remote control at {} is not answering",
                            archive::redact(&target.rc_url)
                        ),
                    );
                }
            }
        }

        let at = now();
        let work = match core
            .manager
            .with(move |state| {
                sweep_archives(
                    state, &targets, &online, &queues, &labels, &download, limits, at,
                )
            })
            .await
        {
            Ok(work) => work,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };

        for name in &work.went_down {
            tracing::warn!(target = %name, "archive target is offline; holding its torrents");
        }
        for name in &work.came_up {
            tracing::info!(target = %name, "archive target is back");
        }
        for (id, name, why) in work.paused {
            tracing::info!(torrent = %id, reason = %why, "archive: paused");
            record(
                &core,
                Action::new(rule::ARCHIVE, did::PAUSED, at)
                    .torrent(&id, &name)
                    .detail(why),
            );
        }
        for (id, name) in work.released {
            tracing::info!(torrent = %id, "archive: resumed, its target answers again");
            record(
                &core,
                Action::new(rule::ARCHIVE, did::RESUMED, at)
                    .torrent(&id, &name)
                    .detail("its archive answers again"),
            );
        }
        for (id, name) in work.uploaded {
            tracing::info!(torrent = %id, "archive: upload done, seeding from the archive");
            record(
                &core,
                Action::new(rule::ARCHIVE, did::RESUMED, at)
                    .torrent(&id, &name)
                    .detail("uploaded; seeding from the archive"),
            );
        }
        for (id, name, target, tries) in &work.failed {
            tracing::warn!(torrent = %id, archive = %target, tries,
                "archive: upload failed; at the back of the queue until nothing else is waiting");
            record(
                &core,
                Action::new(rule::ARCHIVE, did::PAUSED, at)
                    .torrent(id, name)
                    .detail(format!(
                        "the upload to {target} failed; it waits at the back of the queue"
                    )),
            );
        }
        for (rc_url, id, expiry) in &work.reschedule {
            if *expiry <= 0.0 {
                tracing::info!(
                    item = id,
                    "archive: retrying a failed upload, nothing else is waiting"
                );
            } else {
                tracing::info!(
                    item = id,
                    seconds = expiry,
                    "archive: failed upload moved to the back of rclone's queue"
                );
            }
            if !archive::set_expiry(archive::client(), rc_url, *id, *expiry).await {
                warn_once(
                    &format!("archive reschedule {}", archive::redact(rc_url)),
                    "rclone's rc did not take a new time for a failed upload",
                );
            }
        }
        // As many as the copy limit lets the pass choose. Each one counts the
        // room the ones before it, and the moves already running, are about to
        // take at the same destination.
        // ponytail: the tracker loop gates on its own pass, so its one move
        // can run beside these; a shared gate if that ever bites.
        let mut reserved: Vec<(String, i64)> = work.in_flight;
        for candidate in work.moves {
            let taken: i64 = reserved
                .iter()
                .filter(|(to, _)| on_the_same_filesystem(Path::new(to), Path::new(&candidate.to)))
                .map(|(_, size)| *size)
                .sum();
            if start_move(&core, &candidate, taken, at).await {
                reserved.push((candidate.to.clone(), candidate.size));
                continue;
            }
            let id = candidate.id.clone();
            let note = format!("waiting: not enough room at {} to move it", candidate.to);
            core.manager
                .with(move |state| {
                    if let Some(torrent) = state.torrents.get_mut(&id) {
                        torrent.archive_note = note;
                    }
                })
                .await
                .ok();
        }
    }
}

/// What one pass of the archive rule decided.
#[derive(Default)]
struct ArchiveWork {
    went_down: Vec<String>,
    came_up: Vec<String>,
    /// Paused, with why.
    paused: Vec<(String, String, String)>,
    released: Acted,
    /// Let go once rclone had uploaded them.
    uploaded: Acted,
    moves: Vec<RuleMove>,
    /// Moves already running, as destination and size: room they will take
    /// that the destination does not report yet.
    in_flight: Vec<(String, i64)>,
    /// Failed uploads to move in rclone's queue: rc URL, item id, new expiry.
    reschedule: Vec<(String, i64, f64)>,
    /// Torrents whose upload has just failed: id, name, target, tries.
    failed: Vec<(String, String, String, i64)>,
}

/// The archive's two global limits, from Preferences, Archive.
#[derive(Clone, Copy)]
struct Limits {
    /// Torrents copied into or out of archives at once.
    moves: usize,
    /// Torrents on their way into one target at once, when limited.
    per_target: Option<usize>,
}

/// One pass of the archive rule over the library.
#[allow(clippy::too_many_arguments)]
fn sweep_archives(
    state: &mut crate::manager::SessionState,
    targets: &[archive::Target],
    online: &[bool],
    queues: &[Option<Vec<archive::Queued>>],
    labels: &label::Settings,
    download: &str,
    limits: Limits,
    now: f64,
) -> ArchiveWork {
    use archive::{ArchiveState, Hold};
    use redeluge_libtorrent::{flags, FlagChange};

    let mut work = ArchiveWork::default();

    let offline: Vec<String> = targets
        .iter()
        .zip(online)
        .filter(|(_, up)| !**up)
        .map(|(target, _)| target.path.clone())
        .collect();
    for (target, up) in targets.iter().zip(online) {
        let was_down = state.archive_offline.contains(&target.path);
        match (was_down, *up) {
            (false, false) => work.went_down.push(target.name.clone()),
            (true, true) => work.came_up.push(target.name.clone()),
            _ => {}
        }
    }
    state.archive_offline = offline;

    let index_of = |target: &archive::Target| targets.iter().position(|t| t.path == target.path);

    let statuses = state.session.all_torrent_status();
    // Moves running now, of every kind: what the copy limit counts. The
    // destination and size of each, so that starting another one alongside
    // does not count on room they are about to take.
    let in_flight: Vec<(String, i64)> = statuses
        .iter()
        .filter_map(|status| {
            let torrent = state.torrents.get(&status.info_hash)?;
            let to = torrent.moving_to.clone()?;
            Some((to, status.total_wanted.max(status.total_done)))
        })
        .collect();
    let moving_count = statuses
        .iter()
        .filter(|status| {
            status.moving_storage
                || state
                    .torrents
                    .get(&status.info_hash)
                    .is_some_and(|torrent| torrent.moving_to.is_some())
        })
        .count();

    let mut to_pause: Vec<(String, String, bool)> = Vec::new();
    let mut to_release: Vec<String> = Vec::new();
    let mut to_clear: Vec<String> = Vec::new();
    let mut to_hold: Vec<(String, String)> = Vec::new();
    let mut to_unhold: Vec<(String, String)> = Vec::new();
    // Torrents whose every queued file has failed: target, id, those files.
    let mut failed_uploads: Vec<(usize, String, Vec<archive::Queued>)> = Vec::new();
    let mut hand_resumed = false;

    for status in &statuses {
        let Some(torrent) = state.torrents.get_mut(&status.info_hash) else {
            continue;
        };

        // Somebody resumed it by hand: it is theirs again.
        if torrent.options.archive_paused && !status.is_paused {
            torrent.options.archive_paused = false;
            hand_resumed = true;
        }

        let here = archive::target_of(&status.save_path, targets);
        let going = torrent
            .moving_to
            .as_deref()
            .and_then(|to| archive::target_of(to, targets));

        // Where it is going wins over where it is: a move onto a target says
        // that target from its first second.
        torrent.archive_target = going.or(here).map(|target| target.name.clone());
        let before = torrent.archive_state;
        torrent.archive_state = match (here, going) {
            (_, Some(going)) if here.map(|h| &h.path) != Some(&going.path) => {
                Some(ArchiveState::Archiving)
            }
            (Some(target), _) => {
                let index = index_of(target).unwrap_or(0);
                if !online[index] || torrent.options.archive_paused {
                    Some(ArchiveState::Offline)
                } else {
                    let relative = format!(
                        "{}/{}",
                        status.save_path[target.path.len()..].trim_matches('/'),
                        status.name
                    );
                    match &queues[index] {
                        Some(queue) => {
                            let mine = archive::queued_for(&relative, queue);
                            if mine.is_empty() {
                                Some(ArchiveState::Archived)
                            } else if mine.iter().all(|item| item.failed()) {
                                // Every file of it has been tried and failed:
                                // out of the way of the others until they are
                                // done, then tried again.
                                failed_uploads.push((
                                    index,
                                    status.info_hash.clone(),
                                    mine.into_iter().cloned().collect(),
                                ));
                                Some(ArchiveState::SyncError)
                            } else {
                                Some(ArchiveState::Syncing)
                            }
                        }
                        None => Some(ArchiveState::Archived),
                    }
                }
            }
            (None, _) => None,
        };

        if torrent.archive_state == Some(ArchiveState::SyncError)
            && before != Some(ArchiveState::SyncError)
        {
            let tries = failed_uploads
                .last()
                .map(|(_, _, files)| files.iter().map(|item| item.tries).max().unwrap_or(0))
                .unwrap_or(0);
            work.failed.push((
                status.info_hash.clone(),
                status.name.clone(),
                here.map(|target| target.name.clone()).unwrap_or_default(),
                tries,
            ));
        }

        // ------------------------------------------------ upload hold
        // Paused from before the copy until rclone has uploaded it, then let
        // go to seed from the archive. Seeding meanwhile reopens the files,
        // which rclone takes for a change: it cancels the upload and starts
        // again, and with peers coming and going it never finishes.
        let syncing = torrent.archive_state == Some(ArchiveState::Syncing);
        if torrent.options.archive_upload_held && !status.is_paused {
            torrent.options.archive_upload_held = false;
            torrent.upload_hold_declined = true;
            hand_resumed = true;
        }
        if !syncing {
            torrent.upload_hold_declined = false;
        }
        // Whether rclone's queue says where this upload is, or there is no rc
        // to ask: without one nothing will ever say it is done, so the hold
        // ends with the copy.
        let upload_known = here.is_some_and(|target| {
            let index = index_of(target).unwrap_or(0);
            online[index] && (queues[index].is_some() || target.rc_url.is_empty())
        });
        // One that a restart, or an rc URL added later, left seeding during
        // its upload: held now. The pause before the copy covers the rest.
        if syncing
            && !status.is_paused
            && !torrent.options.archive_upload_held
            && !torrent.options.archive_paused
            && !torrent.upload_hold_declined
        {
            to_hold.push((status.info_hash.clone(), status.name.clone()));
        } else if torrent.options.archive_upload_held
            // Never mid-copy: the files are still where they came from then.
            && !status.moving_storage
            && torrent.moving_to.is_none()
            && (here.is_none()
                || (upload_known && torrent.archive_state == Some(ArchiveState::Archived)))
        {
            to_unhold.push((status.info_hash.clone(), status.name.clone()));
        }

        let Some(target) = here else {
            // Off every target — moved away, or the target is gone from the
            // configuration — and still held: nothing is left to wait for.
            if torrent.options.archive_paused {
                to_release.push(status.info_hash.clone());
            }
            continue;
        };
        let up = online[index_of(target).unwrap_or(0)];
        let errored = status.error.is_some();
        let held = torrent.options.archive_paused;

        match archive::hold(
            up,
            held,
            status.is_paused,
            errored,
            torrent.archive_retry_at,
            now,
        ) {
            Hold::Pause => to_pause.push((status.info_hash.clone(), status.name.clone(), up)),
            Hold::Release => to_release.push(status.info_hash.clone()),
            Hold::Leave if held && errored => to_clear.push(status.info_hash.clone()),
            Hold::Leave => {}
        }
    }

    if hand_resumed {
        state.mark_dirty();
    }

    work.in_flight = in_flight;

    // How many torrents are on their way into each target: being copied in,
    // or copied and still being uploaded by rclone.
    let mut on_their_way = vec![0usize; targets.len()];
    for torrent in state.torrents.values() {
        let path = match torrent.archive_state {
            Some(ArchiveState::Archiving) => torrent.moving_to.as_deref(),
            Some(ArchiveState::Syncing) => torrent.options.save_path.as_deref(),
            _ => None,
        };
        if let Some(index) = path
            .and_then(|path| archive::target_of(path, targets))
            .and_then(index_of)
        {
            on_their_way[index] += 1;
        }
    }
    let copies_full = |queued: usize| moving_count + queued >= limits.moves;
    // Targets that something is waiting to go to, in this pass: what decides
    // whether a failed upload stays at the back of the queue.
    let mut wanting = vec![false; targets.len()];

    // ------------------------------------------------------------- moves
    // Every torrent a label wants archived gets a move, or a note saying what
    // it is waiting for: "nothing happens" is not something to leave somebody
    // to work out from the source.
    let moving_name = statuses
        .iter()
        .find(|status| {
            status.moving_storage
                || state
                    .torrents
                    .get(&status.info_hash)
                    .is_some_and(|torrent| torrent.moving_to.is_some())
        })
        .map(|status| status.name.clone());
    let mut notes: Vec<(String, String)> = Vec::new();
    // Biggest first: when the limits leave room for only some of them, the
    // ones that free the most local disk go first. The rest keep their order.
    let mut by_size: Vec<&redeluge_libtorrent::TorrentStatus> = statuses.iter().collect();
    by_size.sort_by_key(|status| std::cmp::Reverse(status.total_wanted.max(status.total_done)));
    for status in by_size {
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        let options = labels.options(&torrent.options.label);
        // Switched on with no target: the one way to set the rule up that
        // would otherwise do nothing at all, silently.
        if options.is_some_and(|options| {
            options.apply_archive && options.archive_target.trim().is_empty()
        }) {
            notes.push((
                status.info_hash.clone(),
                format!(
                    "not archived: label {} has Archive on but no target chosen",
                    torrent.options.label
                ),
            ));
            continue;
        }
        let Some((name, hours)) = options.and_then(|options| options.archive_rule()) else {
            // Its label does not archive. On an archive, it either stays —
            // said out loud — or, if the label asks, comes back.
            let Some(here) = archive::target_of(&status.save_path, targets) else {
                continue;
            };
            let label_name = if torrent.options.label.is_empty() {
                "(none)".to_owned()
            } else {
                torrent.options.label.clone()
            };
            let Some(home) = options.and_then(|options| options.restore_to(download)) else {
                notes.push((
                    status.info_hash.clone(),
                    format!(
                        "on {}: label {label_name} does not archive, so it stays there",
                        here.name
                    ),
                ));
                continue;
            };
            let note = if !online[index_of(here).unwrap_or(0)] {
                Some(format!("waiting to come back: {} is offline", here.name))
            } else if status.moving_storage || torrent.moving_to.is_some() {
                None
            } else if copies_full(work.moves.len()) {
                Some(format!(
                    "queued to come back: {} cop{} at a time",
                    limits.moves,
                    if limits.moves == 1 { "y" } else { "ies" }
                ))
            } else {
                work.moves.push(RuleMove {
                    id: status.info_hash.clone(),
                    name: status.name.clone(),
                    host: torrent.options.label.clone(),
                    from: status.save_path.clone(),
                    to: home.clone(),
                    size: status.total_wanted.max(status.total_done),
                    which: rule::ARCHIVE,
                    target_name: None,
                    to_archive: false,
                    hold: false,
                    detail: format!("label {label_name} brings archived torrents back to {home}"),
                });
                None
            };
            if let Some(note) = note {
                notes.push((status.info_hash.clone(), note));
            }
            continue;
        };
        let Some(target) = targets.iter().find(|target| target.name == name) else {
            notes.push((
                status.info_hash.clone(),
                format!(
                    "label {} archives to {name}, which is not a target in Preferences, Archive",
                    torrent.options.label
                ),
            ));
            continue;
        };
        if archive::is_under(&status.save_path, &target.path) {
            continue;
        }
        let up = online[index_of(target).unwrap_or(0)];
        let finished = tracker::finished_at(status.completed_time, status.added_time, false);
        let idle = archive::idle_seconds(
            status.time_since_download,
            status.time_since_upload,
            finished,
            now,
        );
        let wanted = hours * 3600.0;

        let verdict = archive::decide(&archive::Candidate {
            target: &target.name,
            online: up,
            finished: status.is_finished && status.has_metadata,
            errored: status.error.is_some(),
            banned: state.banned.contains(&status.info_hash),
            source_offline: state.on_offline_archive(&status.save_path),
            idle,
            wanted,
            moving: status.moving_storage || torrent.moving_to.is_some(),
            queue_busy: copies_full(work.moves.len()),
            moving_name: moving_name.as_deref(),
            target_full: (target.max_uploads > 0)
                .then(|| target.max_uploads.min(64) as usize)
                .or(limits.per_target)
                .filter(|limit| on_their_way[index_of(target).unwrap_or(0)] >= *limit),
        });
        let waiting = match verdict {
            archive::Verdict::Move => {
                on_their_way[index_of(target).unwrap_or(0)] += 1;
                wanting[index_of(target).unwrap_or(0)] = true;
                work.moves.push(RuleMove {
                    id: status.info_hash.clone(),
                    name: status.name.clone(),
                    host: torrent.options.label.clone(),
                    from: status.save_path.clone(),
                    to: target.path.clone(),
                    size: status.total_wanted.max(status.total_done),
                    which: rule::ARCHIVE,
                    target_name: Some(target.name.clone()),
                    to_archive: true,
                    hold: !target.rc_url.is_empty(),
                    detail: format!(
                        "label {} archives quiet torrents to {}",
                        torrent.options.label, target.name
                    ),
                });
                None
            }
            archive::Verdict::Moving => None,
            archive::Verdict::Wait(note) => {
                if note.starts_with("queued") {
                    wanting[index_of(target).unwrap_or(0)] = true;
                }
                Some(note)
            }
        };
        if let Some(note) = waiting {
            notes.push((status.info_hash.clone(), note));
        }
    }
    for torrent in state.torrents.values_mut() {
        torrent.archive_note.clear();
    }
    for (id, note) in notes {
        if let Some(torrent) = state.torrents.get_mut(&id) {
            torrent.archive_note = note;
        }
    }
    for torrent in state.torrents.values_mut() {
        if torrent.options.archive_upload_held {
            torrent.archive_note =
                "paused while rclone uploads it; it resumes when the upload is done".to_owned();
        }
    }

    // ------------------------------------------------------ failed uploads
    // At the back of rclone's queue while anything else is going to the same
    // target, and brought forward once nothing is: one file that keeps
    // failing must neither block the others nor be retried in a loop.
    for (index, id, files) in failed_uploads {
        let others_waiting = on_their_way[index] > 0 || wanting[index];
        let target = &targets[index];
        for item in &files {
            if let Some(expiry) = archive::reschedule(item, others_waiting) {
                work.reschedule
                    .push((target.rc_url.clone(), item.id, expiry));
            }
        }
        let tries = files.iter().map(|item| item.tries).max().unwrap_or(0);
        if let Some(torrent) = state.torrents.get_mut(&id) {
            torrent.archive_note = if others_waiting {
                format!(
                    "the upload to {} failed ({tries} tr{}); it waits at the back of the queue and is tried again when nothing else is going to {}",
                    target.name,
                    if tries == 1 { "y" } else { "ies" },
                    target.name
                )
            } else {
                format!(
                    "the upload to {} failed ({tries} tr{}); nothing else is waiting, so rclone tries it again on its own schedule",
                    target.name,
                    if tries == 1 { "y" } else { "ies" }
                )
            };
        }
    }

    // ------------------------------------------------------- upload holds
    for (id, name) in to_hold {
        let change = FlagChange::new()
            .set_to(flags::PAUSED, true)
            .set_to(flags::AUTO_MANAGED, false);
        if state.session.set_flags(&id, change).is_err() {
            continue;
        }
        if let Some(torrent) = state.torrents.get_mut(&id) {
            if !torrent.options.archive_paused {
                torrent.options.archive_was_managed = torrent.options.auto_managed;
            }
            torrent.options.archive_upload_held = true;
            torrent.options.paused = true;
            torrent.options.auto_managed = false;
        }
        state.mark_dirty();
        work.paused.push((
            id,
            name,
            "rclone is uploading it; seeding now would restart the upload".to_owned(),
        ));
    }
    for (id, name) in to_unhold {
        let still_offline = state
            .torrents
            .get(&id)
            .is_some_and(|torrent| torrent.options.archive_paused);
        if let Some(torrent) = state.torrents.get_mut(&id) {
            torrent.options.archive_upload_held = false;
            torrent.archive_note.clear();
        }
        state.mark_dirty();
        // The offline hold, if there is one, keeps it paused and lets it go.
        if still_offline {
            continue;
        }
        let managed = state
            .torrents
            .get(&id)
            .map(|torrent| torrent.options.archive_was_managed)
            .unwrap_or(true);
        let change = FlagChange::new()
            .set_to(flags::PAUSED, false)
            .set_to(flags::AUTO_MANAGED, managed);
        if state.session.set_flags(&id, change).is_ok() {
            if let Some(torrent) = state.torrents.get_mut(&id) {
                torrent.options.paused = false;
                torrent.options.auto_managed = managed;
            }
            work.uploaded.push((id, name));
        }
    }

    // ---------------------------------------------------- holds and releases
    for id in to_clear {
        let _ = state.session.clear_error(&id);
    }

    for (id, name, up) in to_pause {
        // Auto-management off, or the queue starts it again within a minute.
        let change = FlagChange::new()
            .set_to(flags::PAUSED, true)
            .set_to(flags::AUTO_MANAGED, false);
        if state.session.set_flags(&id, change).is_err() {
            continue;
        }
        // Paused first, then the error cleared: the other order lets it start
        // for a moment and fail again on the same mount.
        let _ = state.session.clear_error(&id);
        if let Some(torrent) = state.torrents.get_mut(&id) {
            if !torrent.options.archive_paused {
                torrent.options.archive_was_managed = torrent.options.auto_managed;
            }
            torrent.options.archive_paused = true;
            torrent.options.paused = true;
            torrent.options.auto_managed = false;
            torrent.archive_state = Some(ArchiveState::Offline);
            // While the target is down it waits for the target. When the
            // target answers and it still failed, it waits a while.
            torrent.archive_retry_at = if up { now + archive::RETRY_AFTER } else { 0.0 };
        }
        state.mark_dirty();
        work.paused.push((
            id,
            name,
            if up {
                "it failed on its archive; trying again in five minutes".to_owned()
            } else {
                "its archive is offline".to_owned()
            },
        ));
    }

    for id in to_release {
        let managed = state
            .torrents
            .get(&id)
            .map(|torrent| torrent.options.archive_was_managed)
            .unwrap_or(true);
        let change = FlagChange::new()
            .set_to(flags::PAUSED, false)
            .set_to(flags::AUTO_MANAGED, managed);
        if state.session.set_flags(&id, change).is_ok() {
            let mut name = String::new();
            if let Some(torrent) = state.torrents.get_mut(&id) {
                name = torrent.options.name.clone().unwrap_or_default();
                torrent.options.archive_paused = false;
                torrent.options.paused = false;
                torrent.options.auto_managed = managed;
                torrent.archive_retry_at = 0.0;
                if torrent.archive_state == Some(ArchiveState::Offline) {
                    torrent.archive_state = Some(ArchiveState::Archived);
                }
            }
            state.mark_dirty();
            work.released.push((id, name));
        }
    }

    work
}

// ------------------------------------------------------- downloads that stall

/// Throws away the downloads of a label that never start.
///
/// A torrent that has been trying for hours and has not got a single byte is
/// not slow, it is dead: a magnet nobody is seeding, a `.torrent` for content
/// that has left the swarm, a private tracker that has stopped answering for
/// it. It sits in the list looking exactly like one that is merely between
/// peers, and the only way to tell is to remember when it was added.
///
/// So the rule is per label, off until somebody turns it on by name, and the
/// state it acts on is deliberately narrow — [`decide_stuck_removals`] says
/// what it will not take. It is the second rule in the daemon that deletes
/// files nobody pressed a button for, and like the first it is written to be
/// boring.
///
/// A minute between passes, the same as the tracker rules, and for the same
/// reason: the delay is in hours, so anything more eager is only work.
async fn remove_stuck_downloads(core: Arc<Core>) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;

        let labels = label::Settings::from_config(setting(&core, "label").await.as_ref());
        let trackers =
            tracker::Settings::from_config(setting(&core, "tracker").await.as_ref()).sane();
        let global = stuck::Settings::from_config(setting(&core, "stuck").await.as_ref()).rule();
        // Nothing configured is the normal case, and what is behind this check
        // is a status sweep of the whole library. The clocks are kept by that
        // same sweep, so when nothing is watching there is nothing to keep.
        if global.is_none() && !labels.any_stuck_rule() && !trackers.any_stuck_rule() {
            continue;
        }

        let now = now();
        let removals = match core
            .manager
            .with(move |state| decide_stuck_removals(state, &labels, &trackers, global))
            .await
        {
            Ok(removals) => removals,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };

        for removal in removals {
            let who = if removal.scope.is_empty() {
                "this daemon".to_owned()
            } else {
                removal.scope.clone()
            };
            let how_long = describe_delay(removal.hours);

            match removal.action {
                stuck::Action::Remove => {
                    remove_for_rule(
                        &core,
                        &removal.id,
                        &removal.name,
                        removal.with_data,
                        removal.rule,
                        format!(
                            "{who} takes downloads that have done nothing {how_long}, {}",
                            if removal.with_data {
                                "with their files"
                            } else {
                                "keeping their files"
                            }
                        ),
                        now,
                    )
                    .await;
                }
                stuck::Action::Pause => pause_stuck(&core, &removal, &who, &how_long, now).await,
            }
        }
    }
}

/// A torrent a label's rule has given up on.
struct StuckRemoval {
    id: String,
    /// Carried with the id because after a removal there is nothing left to
    /// look the name up in, and the history has to say what went.
    name: String,
    /// The label whose rule took it, or empty for the daemon's own rule. The
    /// history line says which, because "why did that go" has two answers now.
    scope: String,
    /// Which rule, for the history: a label's, a tracker's or the daemon's.
    rule: &'static str,
    hours: f64,
    action: stuck::Action,
    /// The label to file it under when pausing. Empty to leave it alone.
    label_as: String,
    with_data: bool,
}

/// One pass over the library: which downloads have stopped getting anywhere.
///
/// Every torrent is measured, and which rule measures it is the most specific
/// one that exists: its label's, if that label has one, otherwise the global
/// rule. A label with the rule off falls through to the global one; the way a
/// label opts out of deletion is `never_remove`, which turns a removal into a
/// pause, and that is the only exemption.
///
/// What this will not take, each for a reason:
///
/// * A torrent that got **further along than the rule allows**. The ceiling
///   defaults to nothing at all, so out of the box this is still only about
///   downloads that never started.
/// * A **paused** torrent, including one the queue is holding back. Somebody
///   paused it, or the daemon did, and neither is the torrent failing.
/// * A **finished** one. A torrent whose files are all deselected is finished
///   with nothing downloaded, and it is finished on purpose.
/// * One that is **checking** or **moving**. Neither has had a chance to
///   download yet, and removing a torrent out from under libtorrent's own file
///   handling is how half of it ends up in each place.
/// * One whose clock has not been set yet, which is every torrent on the first
///   pass after a start. `stuck.rs` says why that direction is the safe one.
///
/// The marks are updated here as well, because the decision and the clock have
/// to be taken from the same status: reading them in two passes would let a
/// byte arrive between the two and be counted in neither.
fn decide_stuck_removals(
    state: &mut crate::manager::SessionState,
    labels: &label::Settings,
    trackers: &tracker::Settings,
    global: Option<stuck::Rule>,
) -> Vec<StuckRemoval> {
    use redeluge_libtorrent::TorrentState as LtState;

    let mut out = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    // Which tracker domains are answering at all. A tracker that is down is
    // the reason nothing is arriving, and the torrents behind it are not the
    // thing that is broken: see `held_back_by`.
    let health = tracker_health(state);

    for status in state.session.all_torrent_status() {
        let Some(torrent) = state.torrents.get(&status.info_hash) else {
            continue;
        };
        let label = torrent.options.label.clone();
        let name = torrent.display_name(&status);
        seen.insert(status.info_hash.clone());

        // The clock, whether or not any rule is watching it: a rule turned on
        // this afternoon should not find every torrent already overdue.
        let mark = stuck::mark_for(
            status.total_done,
            status.active_time,
            state.progress_marks.get(&status.info_hash),
        );

        // The most specific rule: the label's, the tracker's, the daemon's.
        let host = if trackers.any_stuck_rule() {
            let list = state.tracker_list(&status, false);
            crate::torrent::tracker_host(&crate::torrent::current_tracker(
                &status.current_tracker,
                &list,
            ))
        } else {
            String::new()
        };
        let (mut rule, scope, by_rule) = match labels
            .options(&label)
            .and_then(|options| options.stuck_rule())
        {
            Some(own) => (Some(own), label.clone(), rule::LABEL),
            None => match trackers
                .options(&host)
                .and_then(tracker::Options::stuck_rule)
            {
                Some(own) => (Some(own), host.clone(), rule::TRACKER),
                None => (global.clone(), String::new(), rule::STUCK),
            },
        };

        // The label's protection outranks this rule as well — including the
        // daemon-wide one, which knows nothing about labels. Pausing rather
        // than skipping: the torrent really has stopped getting anywhere, and
        // a paused torrent can be looked at, where a deleted one cannot.
        if labels.never_removes(&label) {
            if let Some(rule) = rule.as_mut() {
                if rule.action == stuck::Action::Remove {
                    rule.action = stuck::Action::Pause;
                }
            }
        }

        let takeable = !status.is_finished
            && !status.is_paused
            && !status.moving_storage
            && !matches!(
                status.state,
                LtState::CheckingFiles | LtState::CheckingResumeData
            );

        if let (Some(rule), true) = (&rule, takeable) {
            if stuck::is_stuck(
                status.progress,
                status.active_time,
                state.progress_marks.get(&status.info_hash),
                rule,
            ) && (!rule.dead_only
                || stuck::swarm_is_empty(status.num_complete, status.num_incomplete))
            {
                // The interlock. Everything else here asks "is this torrent
                // getting anywhere"; this asks "is there anything it could be
                // getting anywhere through". A tracker outage looks exactly
                // like a dead swarm from the inside, and without this a
                // tracker down for an afternoon takes the library with it.
                match held_back_by(&status, state, &health) {
                    Some(reason) => {
                        tracing::debug!(torrent = %status.info_hash, %reason,
                            "a stuck rule is due but held back");
                    }
                    None => out.push(StuckRemoval {
                        id: status.info_hash.clone(),
                        name,
                        scope,
                        rule: by_rule,
                        hours: rule.seconds() / 3600.0,
                        action: rule.action,
                        label_as: rule.label.clone(),
                        with_data: rule.remove_data,
                    }),
                }
            }
        }

        state.progress_marks.insert(status.info_hash, mark);
    }

    // A torrent removed while this map was not looking would sit here for
    // ever. `forget` covers the ordinary removal; this covers every other way
    // one can leave.
    state.progress_marks.retain(|id, _| seen.contains(id));

    out
}

/// Stops a download that is getting nowhere, and files it where it can be seen.
///
/// The gentle half of the rule, and the one it defaults to. Nothing is deleted
/// and nothing is hidden: the torrent stops, keeps whatever it had, and lands
/// in a label if the rule names one. It is not reconsidered while it stays
/// paused: the sweep never takes a paused torrent.
async fn pause_stuck(core: &Core, stopped: &StuckRemoval, who: &str, how_long: &str, at: f64) {
    use redeluge_libtorrent::{flags, FlagChange};

    let id = stopped.id.clone();
    // The flag matters as much as the pause: libtorrent's queue resumes an
    // auto-managed torrent it finds paused, so pausing without clearing it
    // does nothing at all. The idle rule learned this first.
    let paused = core
        .manager
        .with(move |state| {
            let change = FlagChange::new()
                .set_to(flags::PAUSED, true)
                .set_to(flags::AUTO_MANAGED, false);
            let outcome = state.session.set_flags(&id, change);
            if outcome.is_ok() {
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.options.paused = true;
                    torrent.options.auto_managed = false;
                }
                state.mark_dirty();
            }
            outcome
        })
        .await;

    match paused {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(torrent = %stopped.id, error = %err,
                "could not pause a download that is getting nowhere");
            return;
        }
        Err(err) => {
            tracing::warn!(error = %err, "the torrent manager is not answering");
            return;
        }
    }

    let mut filed = String::new();
    if !stopped.label_as.is_empty() {
        match core.assign_label(&stopped.id, &stopped.label_as).await {
            Ok(()) => filed = format!(" and put in {}", stopped.label_as),
            Err(err) => tracing::warn!(torrent = %stopped.id, label = %stopped.label_as,
                error = %err.message, "could not label a download it paused"),
        }
    }

    tracing::info!(torrent = %stopped.id, rule = %who, "paused: it was getting nowhere");
    record(
        core,
        Action::new(stopped.rule, did::PAUSED, at)
            .torrent(&stopped.id, &stopped.name)
            .detail(format!(
                "{who} stops downloads that have done nothing {how_long}{filed}"
            )),
    );
}

/// One word per tracker domain: whether it is answering.
///
/// The same arithmetic the sidebar colours its rows with, so the rule and the
/// interface cannot disagree about which tracker is down.
fn tracker_health(
    state: &mut crate::manager::SessionState,
) -> std::collections::BTreeMap<String, String> {
    tracker_totals(state)
        .into_iter()
        .map(|(host, totals)| (host, totals.health().to_owned()))
        .collect()
}

/// The same sweep, undivided: what every tracker domain adds up to.
///
/// The rules want the one word and nothing else; a message about an outage
/// wants the count of torrents behind it and the sentence the tracker refused
/// with, and neither survives being reduced to a colour.
fn tracker_totals(
    state: &mut crate::manager::SessionState,
) -> std::collections::BTreeMap<String, crate::trackerinfo::Totals> {
    let session_paused = state.session_paused;
    let rows: Vec<crate::trackerinfo::Row> = state
        .session
        .all_torrent_status()
        .into_iter()
        .filter_map(|status| {
            let torrent = state.torrents.get(&status.info_hash)?;
            let trackers = state
                .session
                .trackers(&status.info_hash)
                .unwrap_or_default();
            Some(crate::trackerinfo::Row {
                state: torrent.state(&status, session_paused),
                current: crate::torrent::current_tracker(&status.current_tracker, &trackers),
                trackers,
                tracker_status: torrent.tracker_status.clone(),
                size: status.total_wanted,
                downloaded: status.all_time_download,
                uploaded: status.all_time_upload,
                seeds: i64::from(status.num_complete),
                peers: i64::from(status.num_incomplete),
                next_announce: status.next_announce,
            })
        })
        .collect();

    crate::trackerinfo::by_domain(&rows)
}

/// Why this torrent is not being acted on, though its rule says it is due.
///
/// One reason so far, and it is the important one: a tracker that is failing
/// every announce is why no bytes are arriving, and the torrents behind it are
/// not the thing that is broken. A five hour outage with a four hour rule
/// would otherwise be a library-wide deletion, and the rule would have been
/// working exactly as written.
///
/// Not a setting. An interlock somebody can switch off is an interlock that
/// will be off on the day it was needed.
fn held_back_by(
    status: &redeluge_libtorrent::TorrentStatus,
    state: &mut crate::manager::SessionState,
    health: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let trackers = state.tracker_list(status, false);
    let announced = crate::torrent::current_tracker(&status.current_tracker, &trackers);
    let host = crate::torrent::tracker_host(&announced);
    if host.is_empty() {
        return None;
    }
    (health.get(&host).map(String::as_str) == Some("down"))
        .then(|| format!("{host} is not answering"))
}

/// A delay as the clause that finishes the sentence the history keeps.
///
/// A clause rather than a number, because the two cases do not take the same
/// preposition: a rule with no delay is not waiting *for* anything, it takes a
/// torrent that has never moved a byte since it started.
fn describe_delay(hours: f64) -> String {
    if hours <= 0.0 {
        return "since they started".to_owned();
    }
    if (hours - 1.0).abs() < f64::EPSILON {
        return "for an hour".to_owned();
    }
    format!("for {} hours", trim_number(hours))
}

/// A number without the trailing zeroes a float prints, so a history line says
/// `4 hours` rather than `4 hours` spelled `4.000000000000001`.
fn trim_number(value: f64) -> String {
    let text = format!("{value:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    text.to_owned()
}

/// Free space on the filesystem a path is on, or would be created on.
///
/// The destination of a move usually does not exist yet, and `statvfs` on a
/// path that is not there answers nothing at all. What is being asked is which
/// filesystem the files will land on, and the nearest directory that does
/// exist is on it.
pub(crate) fn free_space_at(path: &Path) -> i64 {
    match nearest_existing(path) {
        Some(existing) => crate::core::free_space(&existing.to_string_lossy()),
        None => -1,
    }
}

/// Whether a move between these two is a rename rather than a copy.
///
/// The case somebody runs into first: the rule points at a subdirectory of
/// where the files already are, nothing is written, and refusing it for want
/// of a spare copy's worth of room would be nonsense. The opposite case is the
/// one the rule exists for, and it looks identical from the path alone: that
/// subdirectory is a mount point for another disk.
pub(crate) fn on_the_same_filesystem(source: &Path, destination: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let device = |path: &Path| {
            nearest_existing(path)
                .and_then(|existing| std::fs::metadata(existing).ok())
                .map(|meta| meta.dev())
        };
        match (device(source), device(destination)) {
            (Some(one), Some(other)) => one == other,
            // Unknown is not "the same": the answer only ever waives the space
            // check, so being wrong has to cost a refused move, not a full disk.
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (source, destination);
        false
    }
}

/// The path itself, or the nearest of its parents that exists.
fn nearest_existing(path: &Path) -> Option<&Path> {
    let mut current = path;
    loop {
        if current.exists() {
            return Some(current);
        }
        current = current.parent()?;
        if current.as_os_str().is_empty() {
            return None;
        }
    }
}

// ----------------------------------------------------------- notifications

/// Posts a message somewhere when a torrent finishes, arrives or breaks.
///
/// Driven by the same event stream every client subscribes to, so there is one
/// idea of what "finished" means rather than a second one written for this.
/// Sends what the rules did on their own, read from the activity history
/// every few seconds: every rule already writes there, so none of them has to
/// know about notifications.
async fn announce_rule_actions(core: Arc<Core>) {
    let mut seen = core.manager.activity().count();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let now_count = core.manager.activity().count();
        if now_count == seen {
            continue;
        }
        let actions = core.manager.activity().since(seen);
        seen = now_count;

        let settings =
            webhook::Settings::from_config(setting(&core, "webhook").await.as_ref()).sane();
        if !settings.enabled
            || !settings.wants(webhook::Trigger::Rule)
            || settings.usable().next().is_none()
        {
            continue;
        }
        for action in actions {
            // The label and tracker, for a destination that filters on them,
            // while the torrent is still there to ask.
            let id = action.torrent_id.clone();
            let (label, tracker) = core
                .manager
                .with(move |state| {
                    let label = state
                        .torrents
                        .get(&id)
                        .map(|torrent| torrent.options.label.clone())
                        .unwrap_or_default();
                    let tracker = state
                        .session
                        .torrent_status(&id)
                        .map(|status| crate::torrent::tracker_host(&status.current_tracker))
                        .unwrap_or_default();
                    (label, tracker)
                })
                .await
                .unwrap_or_default();
            let notice = webhook::Notice {
                torrent_id: action.torrent_id.clone(),
                name: action.name.clone(),
                label,
                tracker,
                message: format!("{} {}: {}", action.rule, action.did, action.detail),
                ..webhook::Notice::default()
            };
            tokio::spawn(deliver(settings.clone(), webhook::Trigger::Rule, notice));
        }
    }
}

async fn announce_torrents(core: Arc<Core>) {
    use tokio::sync::broadcast::error::RecvError;

    let mut events = core.manager.subscribe();
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            // The stream is bounded and this task is slow by nature, so
            // falling behind is possible. Missing a message is not worth
            // stopping for; not knowing it happened would be.
            Err(RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "notifications fell behind the event stream");
                continue;
            }
            Err(RecvError::Closed) => return,
        };

        let (trigger, id) = match &event {
            Event::TorrentFinished { torrent_id } => {
                (webhook::Trigger::Finished, torrent_id.clone())
            }
            // Only torrents that arrived while running. `from_state` is the
            // restore at startup, which would otherwise announce the whole
            // session every time the daemon restarts.
            Event::TorrentAdded {
                torrent_id,
                from_state,
            } if !from_state => (webhook::Trigger::Added, torrent_id.clone()),
            Event::TorrentStateChanged { torrent_id, state } if state == "Error" => {
                (webhook::Trigger::Error, torrent_id.clone())
            }
            // A torrent that is downloading again is one whose next completion
            // is news again, whatever was announced about the last one.
            Event::TorrentStateChanged { torrent_id, state } if state == "Downloading" => {
                let id = torrent_id.clone();
                let _ = core.manager.spawn(move |state| {
                    if let Some(torrent) = state.torrents.get_mut(&id) {
                        if torrent.options.announced_finished {
                            torrent.options.announced_finished = false;
                            state.mark_dirty();
                        }
                    }
                });
                continue;
            }
            _ => continue,
        };

        let settings =
            webhook::Settings::from_config(setting(&core, "webhook").await.as_ref()).sane();
        if !settings.enabled || !settings.wants(trigger) || settings.usable().next().is_none() {
            continue;
        }

        let Some(notice) = describe(&core, &id, trigger).await else {
            continue;
        };
        // Sending is a network round trip per destination, with retries. On
        // this task it would hold up every event behind it.
        tokio::spawn(deliver(settings, trigger, notice));
    }
}

/// What has been said about each tracker domain, and how many sweeps have
/// disagreed with it since: the whole memory the outage messages keep.
type TrackerNews = std::collections::HashMap<String, (bool, u8)>;

/// Whether this domain's health is news, and which way it went.
///
/// `Some(true)` is a tracker that has stopped answering, `Some(false)` one that
/// is answering again, and nothing at all is the usual answer.
///
/// A domain nobody has said anything about counts as up, so the first message
/// anybody gets is about a tracker that is down — including one that was
/// already down when the daemon started, which is the case somebody most wants
/// to hear about.
fn tracker_news(reported: &mut TrackerNews, host: &str, health: &str) -> Option<bool> {
    /// How many sweeps in a row a domain has to have changed its mind before
    /// the change is worth a message. One sweep is a single dropped announce
    /// away from crying wolf, and a tracker that misses one announce has not
    /// gone anywhere.
    const CONFIRM: u8 = 2;

    let down = match health {
        "down" => true,
        "ok" | "warning" => false,
        // Listed and never tried, or every torrent on it is paused. Nothing
        // has been confirmed either way, so nothing has changed and the run of
        // disagreeing sweeps is left where it was.
        _ => return None,
    };

    let seen = reported.entry(host.to_owned()).or_insert((false, 0));
    if seen.0 == down {
        seen.1 = 0;
        return None;
    }
    seen.1 += 1;
    if seen.1 < CONFIRM {
        return None;
    }
    *seen = (down, 0);
    Some(down)
}

/// Says when a tracker stops answering, and again when it starts.
///
/// Not driven by the event stream, because there is no event: a tracker going
/// away is the absence of one. It is a sweep of the same arithmetic the
/// sidebar colours its rows with, so a message and a red row cannot disagree
/// about which tracker is down.
async fn watch_tracker_health(core: Arc<Core>) {
    // Per domain: what was last reported, and how many sweeps have disagreed
    // with it since.
    let mut reported: TrackerNews = std::collections::HashMap::new();

    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;

        let settings =
            webhook::Settings::from_config(setting(&core, "webhook").await.as_ref()).sane();
        if !settings.enabled
            || !settings.wants(webhook::Trigger::TrackerDown)
            || settings.usable().next().is_none()
        {
            // Nothing watched is nothing remembered. Switching this on is not
            // a reason to hear about an outage that started while it was off,
            // and behind the check is a status sweep of the whole library.
            reported.clear();
            continue;
        }

        let totals = match core.manager.with(tracker_totals).await {
            Ok(totals) => totals,
            Err(err) => {
                tracing::warn!(error = %err, "the torrent manager is not answering");
                continue;
            }
        };

        for (host, domain) in &totals {
            let Some(down) = tracker_news(&mut reported, host, domain.health()) else {
                continue;
            };

            let trigger = if down {
                webhook::Trigger::TrackerDown
            } else {
                webhook::Trigger::TrackerUp
            };
            let notice = webhook::Notice {
                name: host.clone(),
                tracker: host.clone(),
                torrents: domain.torrents,
                // Only the failure has a sentence to carry; a tracker that is
                // answering has said nothing worth repeating.
                message: if down {
                    domain.message.clone()
                } else {
                    String::new()
                },
                ..webhook::Notice::default()
            };

            let what = if down {
                "stopped answering"
            } else {
                "is answering again"
            };
            tracing::info!(tracker = %host, torrents = domain.torrents, "a tracker {what}");
            tokio::spawn(deliver(settings.clone(), trigger, notice));
        }

        // A domain whose last torrent was removed is not a tracker that came
        // back, and the next one to use that host starts from nothing said.
        reported.retain(|host, _| totals.contains_key(host));
    }
}

/// Gathers what a message is written from, or nothing if there is no message.
///
/// Also where a completion that is not one gets dropped. libtorrent posts
/// `torrent_finished` after re-checking a torrent that was already complete,
/// which happens to every finished torrent at startup: without this, restarting
/// the daemon would announce the entire library.
///
/// Two guards rather than one, because each covers the other's hole. The flag
/// on the torrent is exact but starts false, so it says nothing about torrents
/// that finished before this feature existed. The age of the completion covers
/// those, and is the weaker rule: a restart moments after a torrent finished
/// would pass it. Together they leave nothing.
async fn describe(core: &Core, id: &str, trigger: webhook::Trigger) -> Option<webhook::Notice> {
    /// How recently a torrent must have completed for the completion to be
    /// news. Minutes rather than seconds because a re-check of a large torrent
    /// takes a while to reach the alert, and the times being compared are the
    /// completion's, not the check's.
    const FRESH: f64 = 300.0;

    let id = id.to_owned();
    let now = now();

    core.manager
        .with(move |state| {
            let status = state.session.torrent_status(&id).ok()?;
            if !state.torrents.contains_key(&id) {
                return None;
            }
            let trackers = state.tracker_list(&status, false);
            let torrent = state.torrents.get(&id)?;

            if trigger == webhook::Trigger::Finished {
                let stale = status.completed_time > 0 && now - status.completed_time as f64 > FRESH;
                if stale || torrent.options.announced_finished {
                    return None;
                }
            }

            let current = crate::torrent::current_tracker(&status.current_tracker, &trackers);

            let notice = webhook::Notice {
                torrent_id: id.clone(),
                name: torrent.display_name(&status),
                size: status.total_wanted,
                save_path: status.save_path.clone(),
                label: torrent.options.label.clone(),
                tracker: crate::torrent::tracker_host(&current),
                ratio: torrent.ratio(&status),
                // A count of the tracker's torrents means nothing to an event
                // about one of them.
                torrents: 0,
                message: match trigger {
                    webhook::Trigger::Error => torrent.message(),
                    _ => String::new(),
                },
            };

            // Marked as announced here rather than after the POST: the flag
            // means the message was written, not that it arrived. A send that
            // fails is reported in the log and not repeated, which is better
            // than a destination that comes back and gets the backlog.
            if trigger == webhook::Trigger::Finished {
                if let Some(torrent) = state.torrents.get_mut(&id) {
                    torrent.options.announced_finished = true;
                }
                state.mark_dirty();
            }

            Some(notice)
        })
        .await
        .ok()
        .flatten()
}

/// Sends one notice to every destination, and says how it went.
///
/// Returns what to show in the interface after a test: the first thing that
/// went wrong, or how many destinations took it.
async fn deliver(
    settings: webhook::Settings,
    trigger: webhook::Trigger,
    notice: webhook::Notice,
) -> String {
    let mut sent = 0usize;
    let mut total = 0usize;
    let mut first_failure = None;

    for endpoint in settings.usable() {
        if !endpoint.accepts(trigger, &notice) {
            continue;
        }
        total += 1;
        let Some(delivery) = webhook::delivery(endpoint, trigger, &notice) else {
            continue;
        };

        match post(&delivery, settings.try_times, settings.timeout).await {
            Ok(()) => {
                sent += 1;
                tracing::info!(
                    kind = %endpoint.kind,
                    event = trigger.as_str(),
                    torrent = %notice.torrent_id,
                    "sent a notification"
                );
            }
            Err(err) => {
                // The host only: a Discord URL carries its token in the path.
                let host = endpoint
                    .url
                    .split_once("://")
                    .map_or("", |(_, rest)| rest)
                    .split(['/', '?'])
                    .next()
                    .unwrap_or_default();
                tracing::warn!(kind = %endpoint.kind, host, error = %err,
                    "could not send a notification");
                first_failure.get_or_insert(format!("{}: {err}", endpoint.kind));
            }
        }
    }

    match first_failure {
        Some(err) => err,
        None if total == 0 => "no destination is set up".to_owned(),
        None => format!("sent to {sent} of {total}"),
    }
}

/// One POST, retried, with the body a service actually rejects reported.
async fn post(delivery: &webhook::Delivery, tries: u32, timeout: u64) -> Result<(), String> {
    let mut last = String::new();
    // Serialised here rather than through reqwest's `json`, which this build
    // does not carry: the client is compiled without its default features so
    // the daemon pulls in one TLS stack and nothing else.
    let body = match serde_json::to_vec(&delivery.body) {
        Ok(body) => body,
        Err(err) => return Err(err.to_string()),
    };

    for attempt in 1..=tries.max(1) {
        let mut request = http_client()
            .post(&delivery.url)
            .timeout(Duration::from_secs(timeout));
        for (name, value) in &delivery.headers {
            request = request.header(name, value);
        }

        match request.body(body.clone()).send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                // The status alone is rarely enough: Discord answers 400 with
                // a body saying which field it did not like.
                let body = response.text().await.unwrap_or_default();
                let body: String = body.chars().take(200).collect();
                last = if body.trim().is_empty() {
                    format!("the server answered {status}")
                } else {
                    format!("the server answered {status}: {}", body.trim())
                };
                // A refusal is not going to become an acceptance.
                if status.is_client_error() {
                    return Err(last);
                }
            }
            Err(err) => last = err.to_string(),
        }

        if attempt < tries.max(1) {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    Err(last)
}

/// Sends the sample message when somebody presses Send Test.
///
/// The button writes `test: true` into the settings and this clears it, rather
/// than an RPC method of its own: the method list is the frozen contract, and
/// a button is not worth breaking it for.
async fn watch_for_a_test_message(core: Arc<Core>) {
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;

        let settings =
            webhook::Settings::from_config(setting(&core, "webhook").await.as_ref()).sane();
        if !settings.test {
            continue;
        }

        // Cleared first, so a destination that takes thirty seconds to fail
        // cannot send a second copy in the meantime.
        record_test(&core, false, "sending...").await;
        let outcome = deliver(settings, webhook::Trigger::Test, webhook::Notice::sample()).await;
        tracing::info!(outcome, "sent the test notification");
        record_test(&core, false, &outcome).await;
    }
}

/// Writes the test flag and its result back into the settings.
async fn record_test(core: &Core, test: bool, outcome: &str) {
    let mut config = core.config.lock().await;
    let Some(Json::Object(mut stored)) = config.get("webhook").cloned() else {
        return;
    };
    stored.insert("test".to_owned(), Json::Bool(test));
    stored.insert("last_test".to_owned(), Json::String(outcome.to_owned()));
    if let Err(err) = config.set("webhook", Json::Object(stored)) {
        tracing::warn!(error = %err, "could not record the test notification");
    }
}

// ---------------------------------------------------------------- auto add

/// Scans the watched directories and adds what has finished arriving.
async fn watch_directories(core: Arc<Core>) {
    let mut settled = autoadd::Settled::default();
    let mut interval = 5u64;

    loop {
        tokio::time::sleep(Duration::from_secs(interval.clamp(1, 3600))).await;

        let settings = autoadd::Settings::from_config(setting(&core, "autoadd").await.as_ref());
        interval = settings.interval;
        if settings.active().next().is_none() {
            continue;
        }

        for directory in settings.active() {
            let scan = if directory.recursive {
                autoadd::scan_deep
            } else {
                autoadd::scan
            };
            let found = match scan(Path::new(&directory.path)) {
                Ok(found) => found,
                Err(err) => {
                    tracing::warn!(path = %directory.path, error = %err,
                        "could not read a watched directory");
                    continue;
                }
            };

            for (path, kind) in settled.ready(&found) {
                settled.forget(&path);
                let added = match kind {
                    autoadd::Kind::Torrent => add_torrent_file(&core, directory, &path).await,
                    autoadd::Kind::Magnet => add_magnet_file(&core, directory, &path).await,
                };

                if added {
                    let disposal = autoadd::disposal(directory, &path);
                    if let Err(err) = autoadd::dispose(&disposal, &path) {
                        // The torrent is added either way. Saying so matters
                        // because the file will be picked up again on the next
                        // scan and refused as a duplicate.
                        tracing::warn!(dir = %directory.path, error = %err,
                            "could not dispose of a file after adding it");
                    }
                }
            }
        }
    }
}

/// Adds one `.torrent`. True if it is now the daemon's problem rather than the
/// directory's.
async fn add_torrent_file(core: &Core, directory: &autoadd::WatchDir, path: &Path) -> bool {
    let dump = match std::fs::read(path) {
        Ok(dump) => dump,
        Err(err) => {
            tracing::warn!(dir = %directory.path, error = %err,
                "could not read a torrent file");
            return false;
        }
    };

    let mut options = directory.options(core.torrent_defaults().await);
    options.filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let save_path = options.save_path.clone().unwrap_or_default();

    match core
        .add(AddTorrent::from_file(dump, save_path), options)
        .await
    {
        Ok(id) => {
            let id = id.as_str().unwrap_or_default();
            tracing::info!(torrent = %id, dir = %directory.path, "added from a watched directory");
            record(
                core,
                Action::new(rule::WATCH, did::ADDED, now())
                    .torrent(id, "")
                    .detail(format!("from {}", directory.path)),
            );
            true
        }
        // Refused for good, so dealt with: disposed of like an added file
        // rather than left to be refused again on every scan.
        Err(err) if crate::core::is_banned_refusal(&err) => {
            tracing::info!(dir = %directory.path, reason = %err.message,
                "a watched directory had a banned torrent; not added");
            true
        }
        Err(err) => {
            tracing::warn!(dir = %directory.path, error = %err.message,
                "could not add a torrent from a watched directory");
            false
        }
    }
}

/// Adds every magnet link in a `.magnet` file.
///
/// True when every link is dealt with, and the file can be disposed of. When
/// some failed, the file is rewritten with only those, so they are tried again
/// on the next scan and the ones that worked are not re-added.
async fn add_magnet_file(core: &Core, directory: &autoadd::WatchDir, path: &Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(dir = %directory.path, error = %err,
                "could not read a magnet file");
            return false;
        }
    };

    let links = autoadd::magnet_links(&text);
    if links.is_empty() {
        tracing::warn!(dir = %directory.path, "no magnet links in a file, leaving it alone");
        return false;
    }

    let mut failed = Vec::new();
    for link in &links {
        let mut options = directory.options(core.torrent_defaults().await);
        options.magnet = Some(link.clone());
        let save_path = options.save_path.clone().unwrap_or_default();

        match core
            .add(AddTorrent::from_magnet(link.clone(), save_path), options)
            .await
        {
            Ok(id) => {
                let id = id.as_str().unwrap_or_default();
                tracing::info!(torrent = %id, dir = %directory.path,
                    "added a magnet from a watched directory");
                record(
                    core,
                    Action::new(rule::WATCH, did::ADDED, now())
                        .torrent(id, "")
                        .detail(format!("magnet from {}", directory.path)),
                );
            }
            // Refused for good, or already here: dealt with either way.
            Err(err) if crate::core::is_banned_refusal(&err) => {
                tracing::info!(dir = %directory.path, reason = %err.message,
                    "a watched directory had a banned magnet; not added");
            }
            Err(err) if err.message.contains("already") => {}
            Err(err) => {
                tracing::warn!(dir = %directory.path, error = %err.message,
                    "could not add a magnet from a watched directory; trying it again next scan");
                failed.push(link.as_str());
            }
        }
    }

    if failed.is_empty() {
        return true;
    }
    if failed.len() < links.len() {
        let mut rest = failed.join("\n");
        rest.push('\n');
        if let Err(err) = std::fs::write(path, rest) {
            tracing::warn!(dir = %directory.path, error = %err,
                "could not rewrite a magnet file with the links still to add");
        }
    }
    false
}

// --------------------------------------------------------------- scheduler

/// Applies the schedule, on the hour.
async fn follow_schedule(core: Arc<Core>) {
    let mut current: Option<scheduler::State> = None;

    loop {
        let settings = scheduler::Settings::from_config(setting(&core, "scheduler").await.as_ref());
        let (weekday, hour) = local_weekday_and_hour();
        let state = settings.state_at(weekday, hour);

        // Applying only on a change keeps this from fighting a client that
        // sets a rate limit by hand within the same hour.
        if current != Some(state) {
            tracing::info!(state = state.as_str(), "the schedule changed");
            // Only on a change, which is the same condition the rule itself
            // uses: an entry an hour, every hour, would bury everything else.
            record(
                &core,
                Action::new(rule::SCHEDULE, did::CHANGED, now())
                    // In the words of the schedule's own legend, not the
                    // plugin's colour names.
                    .detail(match state {
                        scheduler::State::Full => "the schedule switched to full speed",
                        scheduler::State::Slow => "the schedule switched to slow",
                        scheduler::State::Stopped => "the schedule stopped transfers",
                    }),
            );
            apply_schedule(&core, state).await;
            current = Some(state);
        }

        // Woken on the hour, which is when the grid can change by itself, but
        // also every minute in between, because someone who just edited the
        // grid expects it to mean something before the hour is out. Both are
        // cheap: nothing happens unless the state actually differs.
        let wait = seconds_to_the_next_hour().min(60);
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

async fn apply_schedule(core: &Core, state: scheduler::State) {
    match state {
        scheduler::State::Full => {
            core.apply_config().await;
            set_paused(core, false).await;
        }
        // `apply_config` lays the reduced limits over the configured ones
        // whenever the hour is a slow one.
        scheduler::State::Slow => {
            core.apply_config().await;
            set_paused(core, false).await;
        }
        scheduler::State::Stopped => set_paused(core, true).await,
    }
}

/// The schedule's reduced limits, as libtorrent settings.
pub(crate) fn slow_limits(settings: &scheduler::Settings) -> Vec<Setting> {
    vec![
        Setting::int("active_limit", settings.low_active),
        Setting::int("active_downloads", settings.low_active_down),
        Setting::int("active_seeds", settings.low_active_up),
        Setting::int("download_rate_limit", kib_to_bytes(settings.low_down)),
        Setting::int("upload_rate_limit", kib_to_bytes(settings.low_up)),
    ]
}

async fn set_paused(core: &Core, paused: bool) {
    if let Err(err) = core.set_session_paused(paused).await {
        tracing::error!(error = %err, paused, "could not change the session pause state");
    }
}

/// Deluge's rate limits are KiB/s and libtorrent's are bytes per second, and
/// Deluge spells "no limit" as -1 where libtorrent spells it 0.
fn kib_to_bytes(rate: f64) -> i64 {
    if rate < 0.0 {
        0
    } else {
        (rate * 1024.0) as i64
    }
}

/// The local weekday, Monday as 0, and the hour.
pub(crate) fn local_weekday_and_hour() -> (usize, usize) {
    let now = jiff::Zoned::now();
    (
        now.weekday().to_monday_zero_offset() as usize,
        now.hour() as usize,
    )
}

fn seconds_to_the_next_hour() -> u64 {
    let now = jiff::Zoned::now();
    let past = now.minute() as u64 * 60 + now.second() as u64;
    // Never zero: waking exactly on the hour twice would apply the same state
    // twice and, worse, spin if the clock reads the same second again.
    3600u64.saturating_sub(past).max(1)
}

// --------------------------------------------------------------- block list

/// Keeps the IP filter loaded and up to date.
async fn maintain_blocklist(core: Arc<Core>) {
    // The cached copy first, so a daemon that starts without a network still
    // filters with whatever it had.
    let settings = blocklist::Settings::from_config(setting(&core, "blocklist").await.as_ref());
    if settings.enabled {
        let cache = blocklist::Settings::cache_path(&core.config_dir);
        if cache.is_file() {
            match std::fs::read(&cache) {
                Ok(bytes) => install(&core, &settings, &bytes).await,
                Err(err) => tracing::warn!(error = %err, "could not read the cached block list"),
            }
        }
    }

    // What the installed filter was built from, so a changed URL or a changed
    // whitelist takes effect at the next check rather than at the next refetch.
    let mut installed_from = settings.url.clone();
    let mut installed_whitelist = settings.whitelisted.clone();
    let mut was_enabled = settings.enabled;

    loop {
        // Checked every minute rather than hourly: the download itself is
        // still governed by `check_after_days`, but a setting someone just
        // changed should not sit unread for an hour.
        tokio::time::sleep(Duration::from_secs(60)).await;
        let settings = blocklist::Settings::from_config(setting(&core, "blocklist").await.as_ref());

        if !settings.enabled {
            // Turning it off has to put the filter back, or the last list
            // stays in force until a restart.
            if was_enabled {
                let outcome = core
                    .manager
                    .with(|state| state.session.clear_ip_filter())
                    .await;
                match outcome {
                    Ok(Ok(())) => tracing::info!("the block list is off, cleared the IP filter"),
                    Ok(Err(err)) => tracing::warn!(error = %err, "could not clear the IP filter"),
                    Err(err) => {
                        tracing::warn!(error = %err, "the torrent manager is not answering")
                    }
                }
                was_enabled = false;
            }
            continue;
        }
        was_enabled = true;

        let url_changed = settings.url != installed_from;
        let whitelist_changed = settings.whitelisted != installed_whitelist;

        // A changed whitelist needs no download: the cached list is still the
        // right list, only the rules over the top of it have moved.
        if whitelist_changed && !url_changed {
            let cache = blocklist::Settings::cache_path(&core.config_dir);
            if let Ok(bytes) = std::fs::read(&cache) {
                tracing::info!("the whitelist changed, reinstalling the block list");
                install(&core, &settings, &bytes).await;
            }
            installed_whitelist = settings.whitelisted.clone();
            continue;
        }

        if settings.url.is_empty() {
            continue;
        }
        if !url_changed && !settings.is_stale(now()) {
            continue;
        }
        if url_changed {
            tracing::info!("the block list URL changed, fetching it");
        }

        match download(&settings).await {
            Ok(bytes) => {
                let cache = blocklist::Settings::cache_path(&core.config_dir);
                if let Err(err) = std::fs::write(&cache, &bytes) {
                    tracing::warn!(error = %err, "could not cache the block list");
                }
                install(&core, &settings, &bytes).await;
                installed_from = settings.url.clone();
                installed_whitelist = settings.whitelisted.clone();
            }
            // Not the URL: iblocklist's carries an account name and a pin.
            Err(err) => tracing::warn!(error = %err, "could not download the block list"),
        }
    }
}

/// Fetches every list, retrying each as the configuration says, and makes one
/// of them.
async fn download(settings: &blocklist::Settings) -> Result<Vec<u8>, blocklist::Error> {
    let mut lists = Vec::new();
    for url in settings.urls() {
        lists.push(download_one(settings, &url).await?);
    }
    blocklist::merge(&lists)
}

async fn download_one(
    settings: &blocklist::Settings,
    url: &str,
) -> Result<Vec<u8>, blocklist::Error> {
    let mut last = String::from("no attempt was made");
    for attempt in 1..=settings.try_times.max(1) {
        match http_client()
            .get(url)
            .timeout(Duration::from_secs(settings.timeout))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                return response
                    .bytes()
                    .await
                    .map(|body| body.to_vec())
                    .map_err(|err| blocklist::Error::Download(err.to_string()));
            }
            Ok(response) => last = format!("the server answered {}", response.status()),
            Err(err) => last = err.to_string(),
        }
        tracing::warn!(attempt, error = %last, "block list download failed");
    }
    Err(blocklist::Error::Download(last))
}

/// Parses a list and installs it as the IP filter.
async fn install(core: &Core, settings: &blocklist::Settings, bytes: &[u8]) {
    let plain = match blocklist::decompress(bytes) {
        Ok(plain) => plain,
        Err(err) => {
            tracing::error!(error = %err, "could not unpack the block list");
            return;
        }
    };
    let text = match String::from_utf8(plain) {
        Ok(text) => text,
        // Latin-1 is what these lists are when they are not UTF-8, and only
        // the names are affected, so the ranges are still readable.
        Err(err) => err.as_bytes().iter().map(|&b| b as char).collect(),
    };

    let (format, import) = match blocklist::parse(&text) {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::error!(error = %err, "could not read the block list");
            return;
        }
    };

    let count = import.ranges.len();
    let rules = blocklist::rules(&import.ranges, &settings.whitelisted);
    let outcome = core
        .manager
        .with(move |state| state.session.set_ip_filter(&rules))
        .await;

    match outcome {
        Ok(Ok(())) => {
            tracing::info!(
                format = format.as_str(),
                ranges = count,
                skipped = import.skipped,
                whitelisted = settings.whitelisted.len(),
                "installed the block list"
            );
            record_import(core, count as i64).await;
        }
        Ok(Err(err)) => tracing::error!(error = %err, "libtorrent refused the block list"),
        Err(err) => tracing::error!(error = %err, "the torrent manager is not answering"),
    }
}

/// Writes back what the import produced, so staleness survives a restart.
async fn record_import(core: &Core, ranges: i64) {
    let mut config = core.config.lock().await;
    let Some(Json::Object(mut stored)) = config.get("blocklist").cloned() else {
        return;
    };
    stored.insert("last_update".to_owned(), Json::from(now()));
    stored.insert("list_size".to_owned(), Json::from(ranges));
    if let Err(err) = config.set("blocklist", Json::Object(stored)) {
        tracing::warn!(error = %err, "could not record the block list import");
    }
}

#[cfg(test)]
mod tests {

    // ------------------------------------------------ removal decisions

    /// A torrent that finished an hour ago, announcing to one tracker.
    fn finished() -> redeluge_libtorrent::TorrentStatus {
        redeluge_libtorrent::TorrentStatus {
            info_hash: "a".repeat(40),
            name: "test".to_owned(),
            save_path: "/downloads".to_owned(),
            state: redeluge_libtorrent::TorrentState::Seeding,
            progress: 1.0,
            flags: 0,
            download_rate: 0,
            upload_rate: 0,
            download_payload_rate: 0,
            upload_payload_rate: 0,
            num_peers: 0,
            num_seeds: 0,
            num_complete: 0,
            num_incomplete: 0,
            connect_candidates: 0,
            total_done: 100,
            total_wanted: 100,
            total_wanted_done: 100,
            total_payload_download: 100,
            total_payload_upload: 0,
            all_time_download: 100,
            all_time_upload: 0,
            active_time: 3600,
            seeding_time: 3600,
            time_since_download: 3600,
            time_since_upload: 0,
            added_time: 1_700_000_000,
            completed_time: 1_700_000_000,
            finished_time: 3600,
            last_seen_complete: 0,
            next_announce: 0,
            distributed_copies: 0.0,
            queue_position: 0,
            seed_rank: 0,
            storage_mode: 0,
            is_finished: true,
            is_seeding: true,
            is_paused: false,
            has_metadata: true,
            moving_storage: false,
            current_tracker: "udp://tracker.example.org:6969/announce".to_owned(),
            error: None,
            error_file: None,
            num_pieces: 1,
            piece_length: 100,
            total_size: 100,
            num_files: 1,
        }
    }

    fn rule(json: serde_json::Value) -> tracker::Options {
        serde_json::from_value::<tracker::Options>(json)
            .expect("options")
            .sane()
    }

    const NOW: f64 = 1_700_000_000.0 + 7200.0;

    #[test]
    fn a_finished_torrent_goes_once_its_delay_is_up_and_keeps_its_files_if_asked() {
        let status = finished();
        let done = tracker::finished_at(status.completed_time, status.added_time, true);
        let soon = rule(serde_json::json!({"auto_remove": true, "remove_after_hours": 1.0}));
        assert!(matches!(
            removal_due(&soon, &status, done, None, NOW),
            Some((false, Why::Finished))
        ));
        let later = rule(serde_json::json!({"auto_remove": true, "remove_after_hours": 5.0}));
        assert!(removal_due(&later, &status, done, None, NOW).is_none());
    }

    #[test]
    fn a_download_whose_tracker_is_down_goes_with_or_without_its_files() {
        let mut status = finished();
        status.is_finished = false;
        status.is_seeding = false;
        let down = Some(1_700_000_000.0);
        let with = rule(serde_json::json!({"remove_when_down": true, "remove_down_hours": 1.0}));
        assert!(matches!(
            removal_due(&with, &status, 0.0, down, NOW),
            Some((true, Why::TrackerDown))
        ));
        let keep = rule(serde_json::json!({
            "remove_when_down": true, "remove_down_hours": 1.0, "remove_down_data": false
        }));
        assert!(matches!(
            removal_due(&keep, &status, 0.0, down, NOW),
            Some((false, Why::TrackerDown))
        ));
        // A tracker that answers is not down.
        assert!(removal_due(&with, &status, 0.0, None, NOW).is_none());
    }

    #[test]
    fn a_label_can_remove_like_a_tracker_unless_it_says_never() {
        let options: label::Options = serde_json::from_value(serde_json::json!({
            "auto_remove": true, "remove_after_hours": 1.0, "remove_data": true
        }))
        .expect("label options");
        let removal = options.removal_rule().expect("a rule");
        let status = finished();
        let done = tracker::finished_at(status.completed_time, status.added_time, true);
        assert!(matches!(
            removal_due(&removal, &status, done, None, NOW),
            Some((true, Why::Finished))
        ));

        let protected = label::Options {
            never_remove: true,
            ..options
        };
        assert!(protected.removal_rule().is_none());
    }

    #[test]
    fn a_labels_seed_time_pauses_or_removes() {
        let pause: label::Options = serde_json::from_value(serde_json::json!({
            "apply_seed_time": true, "seed_hours": 2.0
        }))
        .expect("label options");
        assert_eq!(pause.seed_limit(), Some((7200, None)));

        let remove = label::Options {
            seed_action: "remove".into(),
            seed_remove_data: true,
            ..pause.clone()
        };
        assert_eq!(remove.seed_limit(), Some((7200, Some(true))));

        let off = label::Options {
            apply_seed_time: false,
            ..pause
        };
        assert_eq!(off.seed_limit(), None);
    }
    use super::*;

    /// Feeds one domain a run of health words and collects what got said.
    fn sweeps(words: &[&str]) -> Vec<Option<bool>> {
        let mut reported = TrackerNews::new();
        words
            .iter()
            .map(|word| tracker_news(&mut reported, "tracker.example.com", word))
            .collect()
    }

    #[test]
    fn a_tracker_has_to_stay_down_before_anybody_is_told() {
        // The first failing sweep says nothing: one dropped announce is not an
        // outage. The second is, and the sweeps after it are the same outage,
        // not another one.
        assert_eq!(
            sweeps(&["down", "down", "down", "down"]),
            vec![None, Some(true), None, None]
        );
    }

    #[test]
    fn a_tracker_that_answers_again_is_news_once() {
        assert_eq!(
            sweeps(&["down", "down", "ok", "ok", "ok"]),
            vec![None, Some(true), None, Some(false), None]
        );
    }

    #[test]
    fn one_failing_announce_among_working_ones_is_not_an_outage() {
        // Down is failing everywhere and working nowhere; warning is a tracker
        // that is answering somebody, and nobody needs waking for it.
        assert_eq!(sweeps(&["ok", "warning", "warning", "ok"]), vec![None; 4]);
    }

    #[test]
    fn a_tracker_that_flaps_is_not_a_message_a_minute() {
        // Alternating answers never hold for two sweeps, so nothing is sent at
        // all: a message every minute about a tracker that cannot make up its
        // mind is a message people stop reading.
        assert_eq!(sweeps(&["down", "ok", "down", "ok", "down"]), vec![None; 5]);
    }

    #[test]
    fn a_tracker_nothing_is_known_about_changes_nothing() {
        // Added and not yet announced, or every torrent on it paused. It is
        // not evidence that the tracker came back, and it does not interrupt
        // the run of sweeps that says it went away.
        assert_eq!(
            sweeps(&["down", "unknown", "down"]),
            vec![None, None, Some(true)]
        );
    }

    #[test]
    fn a_rate_limit_of_minus_one_becomes_libtorrents_zero() {
        // Passing -1 through would be a limit of minus one byte per second,
        // which libtorrent normalises to something nobody asked for.
        assert_eq!(kib_to_bytes(-1.0), 0);
        assert_eq!(kib_to_bytes(0.0), 0);
        assert_eq!(kib_to_bytes(50.0), 51_200);
    }

    #[test]
    fn the_next_hour_is_never_now() {
        // A zero wait would spin, and would apply the same state twice.
        let wait = seconds_to_the_next_hour();
        assert!((1..=3600).contains(&wait), "{wait}");
    }

    #[test]
    fn the_local_weekday_and_hour_are_in_range() {
        let (weekday, hour) = local_weekday_and_hour();
        assert!(weekday < scheduler::DAYS);
        assert!(hour < scheduler::HOURS);
    }

    #[test]
    fn a_delay_reads_as_words_in_the_history() {
        // The line has to say what the rule was, because after a removal the
        // rule is the only thing left explaining the gap in the list. Each
        // answer has to finish the sentence it is dropped into: "... have done
        // nothing {}, with their files".
        assert_eq!(describe_delay(0.0), "since they started");
        assert_eq!(describe_delay(1.0), "for an hour");
        assert_eq!(describe_delay(4.0), "for 4 hours");
        // A float that came back from JSON, rather than `4.000000000000001`.
        assert_eq!(describe_delay(0.5), "for 0.5 hours");
    }
}
